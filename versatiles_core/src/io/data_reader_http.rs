//! This module provides functionality for reading data from HTTP endpoints.
//!
//! # Overview
//!
//! The `DataReaderHttp` struct allows for reading data from HTTP and HTTPS URLs. It implements the
//! `DataReaderTrait` to provide asynchronous reading capabilities. The module ensures the URL has
//! a valid scheme (`http` or `https`) and uses the `reqwest` library to handle HTTP requests.
//!
//! # Examples
//!
//! ```rust,no_run
//! use versatiles_core::{io::{DataReaderHttp, DataReaderTrait}, Blob, ByteRange};
//! use anyhow::Result;
//! use reqwest::Url;
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//!     let url = Url::parse("https://example.com/data.bin").unwrap();
//!     let mut reader = DataReaderHttp::try_from(&url)?;
//!
//!     // Reading a range of data
//!     let range = ByteRange::new(0, 15);
//!     let partial_data = reader.read_range(&range).await?;
//!
//!     // Process the data
//!     println!("Read {} bytes", partial_data.len());
//!
//!     Ok(())
//! }
//! ```

use std::{
	fmt,
	path::PathBuf,
	str,
	sync::{Arc, LazyLock, OnceLock},
	time::Duration,
};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use dashmap::DashMap;
use percent_encoding::percent_decode_str;
use regex::{Regex, RegexBuilder};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use tokio::{
	sync::{OwnedSemaphorePermit, Semaphore},
	time::sleep,
};

use super::{
	DataReaderTrait, FileVersion, MissingHttpPassword, http_credentials,
	network_reader::{MIN_SPLIT, NetworkReader, RETRIES_BEFORE_SPLIT, RequestLimit, SmallerRangeWontHelp},
	retry::env_u64,
};
use crate::{Blob, ByteRange};

/// Ceiling on a whole-body read when `VERSATILES_MAX_HTTP_BODY_BYTES` is unset.
///
/// Only applies to `read_all`, where nothing in the request says how much is
/// expected — a range read is bounded by the range it asked for. 256 MiB is far
/// above the style sheets, sprites and TileJSON documents fetched this way, and
/// matches the decompression ceiling next door.
const DEFAULT_MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;

/// Why reading a response body stopped.
///
/// Separated from a plain error so the retry loop can tell the two apart: a
/// transport hiccup may be worth another attempt, a body that exceeds what was
/// asked for never is — the next attempt would fetch the same oversized body.
enum BodyError {
	Transport(reqwest::Error),
	TooLarge { limit: u64 },
}

/// The most [`read_body_limited`] reserves up front on the peer's word.
const MAX_PREALLOCATED_BODY: u64 = 16 * 1024 * 1024;

/// Read a response body, refusing to buffer more than `limit` bytes.
///
/// `Response::bytes()` buffers whatever the peer sends: a server answering a
/// 64 KiB range request with ten gigabytes is answered by allocating ten
/// gigabytes, and `Content-Length` is the peer's claim rather than a
/// constraint. Reading the stream chunk by chunk with a running total stops at
/// the limit instead of after it. Each chunk's size goes to `on_bytes`.
async fn read_body_limited(
	response: reqwest::Response,
	limit: u64,
	on_bytes: &(dyn Fn(u64) + Sync),
) -> std::result::Result<Vec<u8>, BodyError> {
	use futures::StreamExt;

	// Only as a starting size, and only when the peer's claim is plausible —
	// it is not trusted as a bound. Capped as well: `limit` is the range length
	// asked for, which itself comes from the file being read, so a crafted
	// index naming gigabytes would otherwise reserve them before a byte
	// arrives. Past the cap the vector grows as the data does.
	let mut body = match response.content_length() {
		Some(len) if len <= limit => Vec::with_capacity(usize::try_from(len.min(MAX_PREALLOCATED_BODY)).unwrap_or(0)),
		_ => Vec::new(),
	};

	let mut stream = response.bytes_stream();
	while let Some(chunk) = stream.next().await {
		let chunk = chunk.map_err(BodyError::Transport)?;
		if (body.len() as u64).saturating_add(chunk.len() as u64) > limit {
			return Err(BodyError::TooLarge { limit });
		}
		body.extend_from_slice(&chunk);
		on_bytes(chunk.len() as u64);
	}

	Ok(body)
}

/// Check that a `206` response describes the range that was asked for.
///
/// Only the header. How many bytes actually follow it is a separate question,
/// checked against `range.length` once the body has been read — the two used to
/// be conflated, and a short body passed for a complete one.
fn verify_content_range(response: &reqwest::Response, range: &ByteRange) -> Result<()> {
	let content_range = response
		.headers()
		.get("content-range")
		.ok_or_else(|| anyhow!("response is missing Content-Range header"))?
		.to_str()?;

	static RE_RANGE: LazyLock<Regex> = LazyLock::new(|| {
		RegexBuilder::new(r"^bytes (\d+)-(\d+)/\d+$")
			.case_insensitive(true)
			.build()
			.expect("valid regex literal")
	});

	let caps = RE_RANGE.captures(content_range).ok_or_else(|| {
		anyhow!("unexpected Content-Range format: '{content_range}', expected 'bytes <start>-<end>/<total>'")
	})?;
	let content_range_start: u64 = caps[1].parse()?;
	let content_range_end: u64 = caps[2].parse()?;

	if content_range_start != range.offset {
		bail!(
			"Content-Range start mismatch: expected {}, got {content_range_start}",
			range.offset
		);
	}

	let expected_end = range.last()?;
	if content_range_end != expected_end {
		bail!("Content-Range end mismatch: expected {expected_end}, got {content_range_end}");
	}

	Ok(())
}

/// Maximum number of HTTP requests allowed in flight, shared across all
/// readers pointing at the same host.
///
/// Caps the upstream burst when many `read_range` calls fan out concurrently
/// (e.g. via `buffer_unordered` in tile-chunk streaming) AND when multiple
/// `DataReaderHttp` instances point at the same origin (e.g. stacking many
/// PMTiles from one server). Prevents 429/503 responses from origins with
/// per-IP rate limits and keeps the adaptive [`RequestLimit`] splitter
/// from misinterpreting overload as oversize.
///
/// 8 is a conservative default chosen to work well with self-hosted origins
/// and modest CDNs. Cloud object stores (S3, R2, GCS) can sustain more — bump
/// per reader with [`DataReaderHttp::with_max_in_flight`] when known.
const DEFAULT_MAX_IN_FLIGHT: usize = 8;

/// Per-host semaphore registry. Two `DataReaderHttp` instances built from
/// URLs with the same host share the same `Semaphore` instance, so opening
/// many readers against one origin doesn't multiply the in-flight cap.
///
/// The semaphore for a host is created on first access with
/// `DEFAULT_MAX_IN_FLIGHT` permits. Subsequent readers for the same host
/// reuse it regardless of their individual configured cap — callers that
/// need to opt out can use [`DataReaderHttp::with_max_in_flight`], which
/// installs a private per-reader semaphore.
static HOST_SEMAPHORES: LazyLock<DashMap<String, Arc<Semaphore>>> = LazyLock::new(DashMap::new);

fn host_semaphore(url: &Url) -> Arc<Semaphore> {
	// Fall back to the full URL string if the URL somehow has no host. This
	// gives unique-per-URL isolation rather than crashing or sharing globally.
	let key = url.host_str().unwrap_or_else(|| url.as_str()).to_string();
	HOST_SEMAPHORES
		.entry(key)
		.or_insert_with(|| Arc::new(Semaphore::new(DEFAULT_MAX_IN_FLIGHT)))
		.clone()
}

/// A struct that provides reading capabilities from an HTTP(S) endpoint.
pub struct DataReaderHttp {
	client: Client,
	name: String,
	/// The URL as given, credentials included; only for [`DataReaderTrait::url`].
	given_url: Url,
	url: Url,
	username: Option<String>,
	/// The password written into the URL. Without one, [`Self::password`]
	/// looks one up for `username`.
	password: Option<String>,
	/// The `.netrc` file to look in, if reading it is enabled.
	netrc_file: Option<PathBuf>,
	/// What `netrc_file` has for `username`, read at the first request.
	netrc_password: OnceLock<Option<String>>,
	request_limit: RequestLimit,
	in_flight: Arc<Semaphore>,
	/// The version of the file the first range came from. All others have to
	/// come from the same one.
	version: OnceLock<FileVersion>,
}

impl fmt::Debug for DataReaderHttp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DataReaderHttp")
			.field("url", &self.url.as_str())
			.field("has_credentials", &self.username.is_some())
			.finish()
	}
}

impl TryFrom<&Url> for DataReaderHttp {
	type Error = anyhow::Error;

	fn try_from(url: &Url) -> Result<DataReaderHttp> {
		let given_url = url.clone();
		let mut url = url.clone();
		let username = if url.username().is_empty() {
			None
		} else {
			Some(percent_decode_str(url.username()).decode_utf8()?.into_owned())
		};

		let password: Option<String> = if let Some(p) = url.password() {
			Some(if let Ok(v) = percent_decode_str(p).decode_utf8() {
				v.into_owned()
			} else {
				bail!("failed to decode password");
			})
		} else {
			None
		};

		// Strip credentials from the URL before any logging or error messages
		url.set_username("").map_err(|_| anyhow!("failed to set username"))?;
		url.set_password(None).map_err(|_| anyhow!("failed to set password"))?;

		match url.scheme() {
			"http" | "https" => (),
			other => bail!("unsupported URL scheme '{other}' in '{url}', expected 'http' or 'https'"),
		}

		let client = super::build_http_client(|| {
			Client::builder()
				.user_agent(crate::io::user_agent())
				.connect_timeout(Duration::from_secs(30))
				// No overall timeout — large range reads (100+ MB) can take minutes.
				// Dead connections are caught by TCP keepalive and connect_timeout.
				.tcp_keepalive(Duration::from_secs(60))
				.use_rustls_tls()
		})?;

		let in_flight = host_semaphore(&url);
		Ok(DataReaderHttp {
			client,
			name: url.to_string(),
			given_url,
			url,
			netrc_file: if username.is_some() && password.is_none() {
				http_credentials::netrc_file()
			} else {
				None
			},
			username,
			password,
			netrc_password: OnceLock::new(),
			request_limit: RequestLimit::default(),
			in_flight,
			version: OnceLock::new(),
		})
	}
}

impl DataReaderHttp {
	fn apply_auth(&self, builder: RequestBuilder) -> RequestBuilder {
		if let Some(username) = &self.username {
			builder.basic_auth(username, self.password())
		} else {
			builder
		}
	}

	/// The password sent with the URL's user.
	///
	/// The one written into the URL, or else the one registered with
	/// [`set_http_password`](super::set_http_password) for this server and
	/// user, or else the one in `.netrc` if reading it is enabled and the URL
	/// may carry it. Looked up for every request, so a password registered or
	/// forgotten after the reader was made counts from the next request on. A
	/// URL with no user has none.
	fn password(&self) -> Option<String> {
		if let Some(password) = &self.password {
			return Some(password.clone());
		}
		let user = self.username.as_deref()?;
		if let Some(password) = http_credentials::stored_password(&self.url, user) {
			return Some(password);
		}
		if !http_credentials::may_carry_a_netrc_password(&self.url) {
			return None;
		}
		self.netrc_entry()
	}

	/// What `.netrc` has for the URL's user on its host, read once, whether or
	/// not the URL may carry it.
	fn netrc_entry(&self) -> Option<String> {
		let file = self.netrc_file.as_deref()?;
		let user = self.username.as_deref()?;
		self
			.netrc_password
			.get_or_init(|| http_credentials::netrc_password(file, self.url.host_str().unwrap_or_default(), user))
			.clone()
	}

	/// Why a server answered `401`, if the URL names a user and no password
	/// could be found for it.
	fn missing_password(&self, status: StatusCode) -> Option<MissingHttpPassword> {
		if status != StatusCode::UNAUTHORIZED || self.password().is_some() {
			return None;
		}
		let user = self.username.as_deref()?;
		let host = self.url.host_str().unwrap_or_default();
		Some(match &self.netrc_file {
			None => MissingHttpPassword::netrc_not_read(user),
			Some(file) if self.netrc_entry().is_some() => MissingHttpPassword::netrc_not_over_plain_http(user, file, host),
			Some(file) => MissingHttpPassword::no_netrc_entry(user, file, host),
		})
	}

	/// Override the maximum number of HTTP requests allowed in flight.
	///
	/// Values below 2 are clamped to 2 to keep the adaptive splitter (which
	/// fans out to two concurrent halves on oversize-range failure) from
	/// deadlocking.
	#[must_use]
	pub fn with_max_in_flight(mut self, n: usize) -> Self {
		self.in_flight = Arc::new(Semaphore::new(n.max(2)));
		self
	}
}

/// Whether the same request may succeed when it is sent again.
///
/// That is any failure of the connection, whenever it happens. reqwest reports
/// one that is dropped before the response as a request error, and one that is
/// dropped within the body as a decode error, so this names what is final
/// instead: a refused certificate, a request that cannot be built, and a
/// redirect that leads nowhere.
fn is_retryable_error(err: &reqwest::Error) -> bool {
	!(super::is_certificate_error(err) || err.is_builder() || err.is_redirect())
}

/// Whether `err` is an established connection that broke, which a server or
/// proxy that cuts off long transfers also causes.
fn is_dropped_connection(err: &reqwest::Error) -> bool {
	!err.is_connect() && !err.is_timeout()
}

/// Decides how often one range is read again before giving up on its size.
struct RangeRetries {
	max_retries: u32,
	/// Retries after a failure that a smaller range may avoid.
	before_split: u32,
	/// How often the connection was dropped.
	drops: u32,
	/// Whether the range is larger than the last size known to work.
	is_probe: bool,
	/// Whether a smaller range may avoid dropped connections.
	split_after_drops: bool,
}

impl RangeRetries {
	/// For a range of `length` bytes, read at most `max_retries` times more.
	fn new(length: u64, limit: &RequestLimit, max_retries: u32) -> Self {
		let is_probe = limit.is_probe(length);
		let split_after_drops = is_probe || length >= MIN_SPLIT;
		Self {
			max_retries,
			before_split: if split_after_drops {
				max_retries.min(RETRIES_BEFORE_SPLIT)
			} else {
				max_retries
			},
			drops: 0,
			is_probe,
			split_after_drops,
		}
	}

	/// Whether to try again after `err` ended attempt number `attempt`,
	/// counted from 0. Counts the dropped connections among the errors.
	fn after_error(&mut self, err: &reqwest::Error, attempt: u32) -> bool {
		if !is_retryable_error(err) || attempt >= self.max_retries {
			return false;
		}
		!is_dropped_connection(err) || self.after_drop()
	}

	/// Whether smaller ranges may succeed after `err` was the last failure.
	///
	/// A server that can't be reached doesn't know the size of the range. If it
	/// was split all the same, each half would get all retries again.
	fn may_split_after(&self, err: &reqwest::Error) -> bool {
		self.split_after_drops && is_retryable_error(err) && is_dropped_connection(err)
	}

	/// Counts a dropped connection, and tells whether to try again.
	fn after_drop(&mut self) -> bool {
		self.drops = self.drops.saturating_add(1);
		self.drops <= self.before_split
	}

	/// Whether to try again after a server error ended attempt `attempt`.
	fn after_server_error(&self, attempt: u32) -> bool {
		attempt
			< if self.is_probe {
				self.before_split
			} else {
				self.max_retries
			}
	}
}

/// Marks `error` as one that smaller ranges can't avoid, unless they `may_help`.
fn final_unless(may_help: bool, error: anyhow::Error) -> anyhow::Error {
	if may_help {
		error
	} else {
		error.context(SmallerRangeWontHelp)
	}
}

/// Describe a response whose status is not `206`, marking it when splitting the
/// range would meet the same answer.
///
/// Server errors stay splittable here: a server can genuinely fail on a large
/// response and manage a small one, and so can a proxy answering `413`. Whether
/// the size may be the cause is for the caller to tell.
/// Everything else here — a `200` from a server that ignores `Range`, a `404`,
/// a `416` for a range past the end of the file — is an answer about the
/// request rather than its size, and halving it just asks twice.
fn unexpected_status(
	range: &ByteRange,
	len: u64,
	url: &Url,
	status: StatusCode,
	total_attempts: u32,
	missing_password: Option<MissingHttpPassword>,
) -> anyhow::Error {
	if status.is_server_error() {
		return anyhow!(
			"could not read {range} ({len} bytes) from '{url}': server returned {status} — gave up after {total_attempts} attempts"
		);
	}

	let message = format!("could not read {range} ({len} bytes) from '{url}': expected HTTP 206, got {status}");
	let error = match missing_password {
		Some(cause) => anyhow::Error::new(cause).context(message),
		None => anyhow!(message),
	};
	if status == StatusCode::PAYLOAD_TOO_LARGE {
		error
	} else {
		error.context(SmallerRangeWontHelp)
	}
}

/// Render a `reqwest::Error` together with its full `source()` chain.
///
/// `reqwest::Error`'s Display reports the outer wrapper (e.g. "error sending
/// request for url (...)") but hides the underlying cause — connection reset,
/// TLS handshake timeout, DNS failure, etc. Walking the chain makes the actual
/// failure visible in retry/bail logs without bumping verbosity to `debug`.
fn describe_error(err: &reqwest::Error) -> String {
	use std::error::Error;
	let mut parts: Vec<String> = vec![err.to_string()];
	let mut src: Option<&dyn Error> = err.source();
	while let Some(s) = src {
		parts.push(s.to_string());
		src = s.source();
	}
	parts.join(" -> ")
}

impl DataReaderHttp {
	/// Waits until another request may be sent; it may run while this is held.
	async fn permit(&self) -> OwnedSemaphorePermit {
		Arc::clone(&self.in_flight)
			.acquire_owned()
			.await
			.expect("in-flight semaphore is never closed")
	}

	/// Refuses a range that comes from another version of the file than the
	/// ranges read before.
	///
	/// Marked, since each half would come from the new version too.
	fn check_version(&self, response: &reqwest::Response, range: &ByteRange) -> Result<()> {
		let version = FileVersion::of_response(response);
		// Compared before the range itself is verified: a file that became
		// shorter fails there as well, with a message that hides the cause.
		if let Some(change) = self.version.get().and_then(|first| first.change_to(&version)) {
			return Err(self.replaced(range, &change));
		}
		verify_content_range(response, range)?;
		// Set only now, by a response that is what was asked for. Another read
		// may have set it in the meantime, so it is compared again.
		let first = self.version.get_or_init(|| version.clone());
		match first.change_to(&version) {
			Some(change) => Err(self.replaced(range, &change)),
			None => Ok(()),
		}
	}

	fn replaced(&self, range: &ByteRange, change: &str) -> anyhow::Error {
		anyhow!(
			"could not read {range} from '{}': the file was replaced since it was opened ({change}), \
			 and has to be opened again",
			self.url
		)
		.context(SmallerRangeWontHelp)
	}

	/// Single-range read with retry/backoff, reporting each received chunk to `on_bytes`.
	async fn try_read_range_impl(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		// `last()` is checked: the range comes from a container header, and an
		// unchecked sum here panics in a debug build and asks for a wrapped byte
		// range in a release one. An empty range, which has no last byte, never
		// gets here: `network_read_range` answers it without a request.
		let request_range: String = format!("bytes={}-{}", range.offset, range.last()?);
		let policy = super::retry::policy();
		let max_retries = policy.max_retries;
		let total_attempts = max_retries.saturating_add(1);
		let url = &self.url;
		let len = range.length;
		let mut retries = RangeRetries::new(len, &self.request_limit, max_retries);

		for attempt in 0..=max_retries {
			let attempts = attempt.saturating_add(1);
			let attempt_label = format!("attempt {attempts}/{total_attempts}");

			if let Some(retry) = attempt.checked_sub(1) {
				let backoff = policy.backoff(retry);
				log::warn!("HTTP read {range} from '{url}': retrying ({attempt_label}, waiting {backoff:?})");
				sleep(backoff).await;
			}

			log::trace!("http: {range} {attempt_label}: sending request");

			// Acquire INSIDE the loop so retry backoff sleeps don't hold the permit,
			// and so a fatal failure releases the permit before bail!.
			let _permit = self.permit().await;

			let response = match self
				.apply_auth(self.client.get(self.url.clone()))
				.header("range", &request_range)
				.send()
				.await
			{
				Ok(r) => r,
				Err(e) if retries.after_error(&e, attempt) => {
					log::warn!(
						"HTTP read {range} from '{url}': {} ({attempt_label}), will retry",
						describe_error(&e)
					);
					continue;
				}
				// The certificate is refused again for each half.
				Err(e) if super::is_certificate_error(&e) => {
					return Err(
						anyhow!("could not read {range} from '{url}': {}", describe_error(&e)).context(SmallerRangeWontHelp),
					);
				}
				Err(e) => {
					let error = anyhow!(
						"could not read {range} ({len} bytes) from '{url}': {} — gave up after {attempts} attempts",
						describe_error(&e)
					);
					return Err(final_unless(retries.may_split_after(&e), error));
				}
			};

			let status = response.status();
			if status.is_server_error() && retries.after_server_error(attempt) {
				log::warn!("HTTP read {range} from '{url}': server returned {status} ({attempt_label}), will retry");
				continue;
			}

			if status != StatusCode::PARTIAL_CONTENT {
				let error = unexpected_status(range, len, url, status, attempts, self.missing_password(status));
				let may_split = !status.is_server_error() || self.request_limit.may_be_too_large(len);
				return Err(final_unless(may_split, error));
			}

			self.check_version(&response, range)?;

			// Bounded by the range that was asked for. `Content-Range` was checked
			// above, but that is only the header: nothing so far constrains how
			// many bytes actually follow it.
			let bytes = match read_body_limited(response, range.length, on_bytes).await {
				Ok(b) => b,
				Err(BodyError::Transport(e)) if retries.after_error(&e, attempt) => {
					log::warn!(
						"HTTP read {range} from '{url}': error reading body: {} ({attempt_label}), will retry",
						describe_error(&e)
					);
					continue;
				}
				Err(BodyError::Transport(e)) => {
					let error = anyhow!(
						"could not read {range} ({len} bytes) from '{url}': error reading body: {} — gave up after {attempts} attempts",
						describe_error(&e)
					);
					return Err(final_unless(retries.may_split_after(&e), error));
				}
				// Marked: a peer that sends more than it was asked for does so
				// again for each half, so splitting turns one oversized body into
				// several.
				Err(BodyError::TooLarge { limit }) => {
					return Err(
						anyhow!(
							"could not read {range} from '{url}': the response body is longer than the {limit} bytes requested"
						)
						.context(SmallerRangeWontHelp),
					);
				}
			};

			// A short body was previously concatenated into the result by
			// `split_and_read`, which turned a truncated response into a blob
			// that looked complete. The range was satisfied or it was not.
			if bytes.len() as u64 != range.length {
				// Marked for the same reason as an over-long body: the peer
				// answered promptly with the wrong thing, and asking twice for
				// halves gets two wrong answers instead of one.
				return Err(
					anyhow!(
						"could not read {range} from '{url}': expected {} bytes, the response body carried {}",
						range.length,
						bytes.len()
					)
					.context(SmallerRangeWontHelp),
				);
			}

			log::trace!("http: {range} {attempt_label}: read {} bytes ok", bytes.len());
			return Ok(Blob::from(bytes));
		}

		bail!("could not read {range} ({len} bytes) from '{url}' — gave up after {total_attempts} attempts")
	}
}

#[async_trait]
impl NetworkReader for DataReaderHttp {
	async fn try_read_range(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		self.try_read_range_impl(range, on_bytes).await
	}

	fn request_limit(&self) -> &RequestLimit {
		&self.request_limit
	}
}

#[async_trait]
impl DataReaderTrait for DataReaderHttp {
	async fn read_range(&self, range: &ByteRange) -> Result<Blob> {
		self.network_read_range(range, &|_| {}).await
	}

	/// Reports each chunk of the response body as it arrives.
	async fn read_range_with_progress(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		self.network_read_range(range, on_bytes).await
	}

	/// Reads all the data from the HTTP(S) endpoint.
	///
	/// # Returns
	///
	/// * A Result containing a Blob with all the data or an error.
	async fn read_all(&self) -> Result<Blob> {
		let policy = super::retry::policy();
		let max_retries = policy.max_retries;
		let total_attempts = max_retries.saturating_add(1);
		let url = &self.url;

		for attempt in 0..=max_retries {
			let attempts = attempt.saturating_add(1);
			let attempt_label = format!("attempt {attempts}/{total_attempts}");

			if let Some(retry) = attempt.checked_sub(1) {
				let backoff = policy.backoff(retry);
				log::warn!("HTTP read from '{url}': retrying ({attempt_label}, waiting {backoff:?})");
				sleep(backoff).await;
			}

			let _permit = self.permit().await;

			let response = match self.apply_auth(self.client.get(self.url.clone())).send().await {
				Ok(r) => r,
				Err(e) if is_retryable_error(&e) && attempt < max_retries => {
					log::warn!(
						"HTTP read from '{url}': {} ({attempt_label}), will retry",
						describe_error(&e)
					);
					continue;
				}
				Err(e) if super::is_certificate_error(&e) => {
					bail!("could not read from '{url}': {}", describe_error(&e))
				}
				Err(e) => bail!(
					"could not read from '{url}': {} — gave up after {attempts} attempts",
					describe_error(&e)
				),
			};

			let status = response.status();
			if status.is_server_error() && attempt < max_retries {
				log::warn!("HTTP read from '{url}': server returned {status} ({attempt_label}), will retry");
				continue;
			}

			if !status.is_success() {
				if status.is_server_error() {
					bail!("could not read from '{url}': server returned {status} — gave up after {total_attempts} attempts");
				}
				let message = format!("could not read from '{url}': server returned {status}");
				return Err(match self.missing_password(status) {
					Some(cause) => anyhow::Error::new(cause).context(message),
					None => anyhow!(message),
				});
			}

			let limit = env_u64("VERSATILES_MAX_HTTP_BODY_BYTES", DEFAULT_MAX_BODY_BYTES);
			let bytes = match read_body_limited(response, limit, &|_| {}).await {
				Ok(b) => b,
				Err(BodyError::Transport(e)) if is_retryable_error(&e) && attempt < max_retries => {
					log::warn!(
						"HTTP read from '{url}': error reading body: {} ({attempt_label}), will retry",
						describe_error(&e)
					);
					continue;
				}
				Err(BodyError::Transport(e)) => {
					bail!(
						"could not read from '{url}': error reading body: {} — gave up after {attempts} attempts",
						describe_error(&e)
					)
				}
				Err(BodyError::TooLarge { limit }) => bail!(
					"could not read from '{url}': the response body exceeds {limit} bytes \
					 (raise VERSATILES_MAX_HTTP_BODY_BYTES if that is expected)"
				),
			};

			return Ok(Blob::from(bytes));
		}

		bail!("could not read from '{url}' — gave up after {total_attempts} attempts")
	}

	/// Gets the name of the data source.
	///
	/// # Returns
	///
	/// * A string slice representing the name of the data source.
	fn name(&self) -> &str {
		&self.name
	}

	fn url(&self) -> Option<&Url> {
		Some(&self.given_url)
	}

	/// Asks for the first byte, once: a server that does not answer is not
	/// worth the retries a read gets.
	async fn file_version(&self) -> Result<Option<FileVersion>> {
		let _permit = self.permit().await;
		let request = self.client.get(self.url.clone()).header("range", "bytes=0-0");
		let response = self.apply_auth(request).send().await?;
		let status = response.status();
		if !status.is_success() {
			bail!("could not read from '{}': server returned {status}", self.url);
		}
		let version = FileVersion::of_response(&response);
		// What is read from here on has to be of the version reported here.
		if status == StatusCode::PARTIAL_CONTENT {
			self.version.get_or_init(|| version.clone());
		}
		Ok(Some(version))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The name is safe to print; the URL a relative file is resolved
	/// against keeps the credentials, so that file is read the same way.
	#[test]
	fn the_url_keeps_its_credentials_and_the_name_does_not() {
		let url = Url::parse("https://user:secret@example.org/pipelines/p.vpl").unwrap();
		let reader = DataReaderHttp::try_from(&url).unwrap();
		assert_eq!(reader.url(), Some(&url));
		assert!(!reader.name().contains("secret"), "got: {}", reader.name());
	}

	// Test the 'new' method for valid and invalid URLs
	#[test]
	fn new() {
		let valid_url = Url::parse("https://www.example.com").unwrap();
		let invalid_url = Url::parse("ftp://www.example.com").unwrap();

		// Test with a valid URL
		let data_reader_http = DataReaderHttp::try_from(&valid_url);
		assert!(data_reader_http.is_ok());

		// Test with an invalid URL
		let data_reader_http = DataReaderHttp::try_from(&invalid_url);
		assert!(data_reader_http.is_err());
	}

	async fn read_range_helper(url: &str, offset: u64, length: u64, expected: &str) -> Result<()> {
		let url = Url::parse(url).unwrap();
		let data_reader_http = DataReaderHttp::try_from(&url)?;

		// Define a range to read
		let range = ByteRange { offset, length };

		// Read the specified range from the URL
		let blob = data_reader_http.read_range(&range).await?;

		// Convert the resulting Blob to a string
		let result_text = str::from_utf8(blob.as_slice())?;

		// Check if the read range matches the expected text
		assert_eq!(result_text, expected);

		Ok(())
	}

	/// The only test that needs a real server, to check HTTPS. An answer that
	/// GitHub is down or busy still proves that the connection works.
	#[tokio::test]
	async fn read_range_git() {
		let result = read_range_helper(
			"https://raw.githubusercontent.com/versatiles-org/versatiles-rs/refs/heads/main/testdata/berlin.mbtiles",
			7,
			8,
			"format 3",
		)
		.await;
		if let Err(error) = result {
			let message = format!("{error:#}");
			let unavailable = message.contains("server returned 5") || message.contains("got 429");
			assert!(unavailable, "{message}");
		}
	}

	// Test the 'get_name' method
	#[test]
	fn get_name() -> Result<()> {
		let url = "https://www.example.com/";
		let data_reader_http = DataReaderHttp::try_from(&Url::parse(url).unwrap())?;

		// Check if the name matches the original URL
		assert_eq!(data_reader_http.name(), url);

		Ok(())
	}

	#[test]
	fn from_url_with_credentials() -> Result<()> {
		let url = Url::parse("https://user:p%40ss@example.com/data.bin").unwrap();
		let reader = DataReaderHttp::try_from(&url)?;

		assert_eq!(reader.username.as_deref(), Some("user"));
		assert_eq!(reader.password.as_deref(), Some("p@ss"));
		assert_eq!(reader.name(), "https://example.com/data.bin");
		assert_eq!(reader.url.username(), "");
		assert_eq!(reader.url.password(), None);

		Ok(())
	}

	#[test]
	fn from_url_without_credentials() -> Result<()> {
		let url = Url::parse("https://example.com/data.bin").unwrap();
		let reader = DataReaderHttp::try_from(&url)?;

		assert_eq!(reader.username, None);
		assert_eq!(reader.password, None);
		assert_eq!(reader.name(), "https://example.com/data.bin");

		Ok(())
	}

	#[test]
	fn debug_impl_hides_credentials() -> Result<()> {
		let with_creds = DataReaderHttp::try_from(&Url::parse("https://user:pass@example.com/").unwrap())?;
		let debug = format!("{with_creds:?}");
		assert!(debug.contains("has_credentials: true"));
		assert!(!debug.contains("pass"));

		let no_creds = DataReaderHttp::try_from(&Url::parse("https://example.com/").unwrap())?;
		let debug = format!("{no_creds:?}");
		assert!(debug.contains("has_credentials: false"));

		Ok(())
	}

	#[test]
	fn from_url_rejects_unsupported_scheme() {
		let url = Url::parse("ftp://example.com/").unwrap();
		let err = DataReaderHttp::try_from(&url).unwrap_err();
		assert!(err.to_string().contains("unsupported URL scheme"));
	}

	#[test]
	fn default_in_flight_cap() -> Result<()> {
		// Use a host unique to this test so other tests can't mutate its permits.
		let reader = DataReaderHttp::try_from(&Url::parse("https://default-cap-test.invalid/").unwrap())?;
		assert_eq!(reader.in_flight.available_permits(), DEFAULT_MAX_IN_FLIGHT);
		Ok(())
	}

	#[test]
	fn with_max_in_flight_overrides_cap() -> Result<()> {
		// Overriding installs a private semaphore; host-shared one is bypassed.
		let reader =
			DataReaderHttp::try_from(&Url::parse("https://override-cap-test.invalid/").unwrap())?.with_max_in_flight(8);
		assert_eq!(reader.in_flight.available_permits(), 8);
		Ok(())
	}

	#[test]
	fn with_max_in_flight_clamps_below_two() -> Result<()> {
		// split_and_read fans out to two halves; a cap of 1 would deadlock.
		let reader =
			DataReaderHttp::try_from(&Url::parse("https://clamp-low-test.invalid/").unwrap())?.with_max_in_flight(0);
		assert_eq!(reader.in_flight.available_permits(), 2);
		let reader =
			DataReaderHttp::try_from(&Url::parse("https://clamp-one-test.invalid/").unwrap())?.with_max_in_flight(1);
		assert_eq!(reader.in_flight.available_permits(), 2);
		Ok(())
	}

	#[test]
	fn semaphore_shared_across_readers_with_same_host() -> Result<()> {
		let r1 = DataReaderHttp::try_from(&Url::parse("https://shared-host-test.invalid/a.bin").unwrap())?;
		let r2 = DataReaderHttp::try_from(&Url::parse("https://shared-host-test.invalid/b.bin").unwrap())?;
		// Same Arc -> same underlying Semaphore instance.
		assert!(Arc::ptr_eq(&r1.in_flight, &r2.in_flight));
		Ok(())
	}

	#[test]
	fn semaphore_distinct_across_hosts() -> Result<()> {
		let r1 = DataReaderHttp::try_from(&Url::parse("https://host-a-test.invalid/").unwrap())?;
		let r2 = DataReaderHttp::try_from(&Url::parse("https://host-b-test.invalid/").unwrap())?;
		assert!(!Arc::ptr_eq(&r1.in_flight, &r2.in_flight));
		Ok(())
	}
}

#[cfg(test)]
mod body_limit_tests {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	use super::*;

	/// Answers exactly one request with a fixed response, then stops.
	///
	/// Written by hand rather than with a mock library because the point is to
	/// send a body that disagrees with the headers describing it, which a
	/// well-behaved HTTP server will not do.
	async fn serve_once(response: Vec<u8>) -> Url {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();

		tokio::spawn(async move {
			if let Ok((mut socket, _)) = listener.accept().await {
				let mut discard = [0u8; 2048];
				let _ = socket.read(&mut discard).await;
				let _ = socket.write_all(&response).await;
				let _ = socket.flush().await;
			}
		});

		Url::parse(&format!("http://{addr}/x")).unwrap()
	}

	fn partial_response(content_range: &str, body: &[u8]) -> Vec<u8> {
		let mut out = format!(
			"HTTP/1.1 206 Partial Content\r\nContent-Range: {content_range}\r\nContent-Length: {}\r\n\r\n",
			body.len()
		)
		.into_bytes();
		out.extend_from_slice(body);
		out
	}

	/// A large read reports the bytes as they arrive (#304), and together they
	/// add up to the range.
	#[tokio::test]
	async fn read_range_with_progress_reports_the_received_bytes() {
		let body: Vec<u8> = (0..100_000u32).map(|i| i.to_le_bytes()[0]).collect();
		let url = serve_once(partial_response("bytes 0-99999/200000", &body)).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let received = std::sync::atomic::AtomicU64::new(0);
		let reports = std::sync::atomic::AtomicU64::new(0);
		let blob = reader
			.read_range_with_progress(&ByteRange::new(0, 100_000), &|bytes| {
				received.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
				reports.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			})
			.await
			.unwrap();

		assert_eq!(blob.as_slice(), body.as_slice());
		assert_eq!(received.load(std::sync::atomic::Ordering::Relaxed), 100_000);
		assert!(reports.load(std::sync::atomic::Ordering::Relaxed) >= 1);
	}

	/// The `Content-Range` header was checked, but nothing constrained how many
	/// bytes followed it — so a server answering a small range request with a
	/// huge body was answered by buffering the whole thing.
	#[tokio::test]
	async fn a_body_longer_than_the_requested_range_is_refused() {
		let body = vec![b'x'; 5000];
		let url = serve_once(partial_response("bytes 0-9/100", &body)).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let error = reader
			.read_range(&ByteRange::new(0, 10))
			.await
			.expect_err("an over-long body must be refused");

		let message = format!("{error:#}");
		assert!(message.contains("longer than"), "unhelpful message: {message}");
	}

	/// A short body used to be concatenated into the result by `split_and_read`,
	/// which turned a truncated response into a blob that looked complete.
	#[tokio::test]
	async fn a_body_shorter_than_the_requested_range_is_refused() {
		let url = serve_once(partial_response("bytes 0-9/100", b"abc")).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let error = reader
			.read_range(&ByteRange::new(0, 10))
			.await
			.expect_err("a short body must be refused");

		let message = format!("{error:#}");
		assert!(
			message.contains("expected 10 bytes") && message.contains("carried 3"),
			"unhelpful message: {message}"
		);
	}

	/// A range from a crafted header whose end overflows is refused before a
	/// request is sent, instead of panicking or asking for a wrapped range.
	#[tokio::test]
	async fn a_range_whose_end_overflows_is_refused() {
		let url = Url::parse("http://127.0.0.1:9/x").unwrap();
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let error = reader
			.read_range(&ByteRange::new(u64::MAX - 1, 5))
			.await
			.expect_err("an overflowing range must be refused");

		let message = format!("{error:#}");
		assert!(message.contains("overflows u64"), "unhelpful message: {message}");
	}

	/// Serves ranges of `data`, but drops the connection of the first `drops`
	/// requests, after sending the first `sent` bytes of the response. Returns
	/// the lengths asked for.
	async fn serve_with_drops(data: Vec<u8>, drops: usize, sent: usize) -> (Url, Arc<std::sync::Mutex<Vec<usize>>>) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let lengths = Arc::new(std::sync::Mutex::new(Vec::new()));
		let log = Arc::clone(&lengths);

		tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let mut request = Vec::new();
				while !request.ends_with(b"\r\n\r\n") {
					let Ok(byte) = socket.read_u8().await else { break };
					request.push(byte);
				}
				let request = String::from_utf8(request).unwrap().to_lowercase();
				let range = request
					.lines()
					.find_map(|line| line.strip_prefix("range: bytes="))
					.and_then(|range| range.split_once('-'));
				let (mut response, length) = if let Some((first, last)) = range {
					let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
					let content_range = format!("bytes {first}-{last}/{}", data.len());
					(partial_response(&content_range, &data[first..=last]), last - first + 1)
				} else {
					let mut head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", data.len()).into_bytes();
					head.extend_from_slice(&data);
					(head, data.len())
				};
				let n = {
					let mut log = log.lock().unwrap();
					log.push(length);
					log.len()
				};
				if n <= drops {
					response.truncate(sent);
				}
				// One request per connection, whether dropped or not.
				let _ = socket.write_all(&response).await;
				let _ = socket.shutdown().await;
			}
		});

		(Url::parse(&format!("http://{addr}/x")).unwrap(), lengths)
	}

	/// A dropped connection says nothing about the size of the request, so the
	/// range is asked for again as it is, and so are all later ones (#357).
	#[rstest::rstest]
	#[case::before_the_response(0)]
	#[case::in_the_header(20)]
	#[case::in_the_body(2000)]
	#[tokio::test]
	async fn a_dropped_connection_does_not_shrink_requests(#[case] sent: usize) {
		let data = vec![7u8; 10_000];
		let (url, lengths) = serve_with_drops(data.clone(), 2, sent).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		for _ in 0..3 {
			let blob = reader.read_range(&ByteRange::new(0, 10_000)).await.unwrap();
			assert_eq!(blob.as_slice(), data.as_slice());
		}

		assert_eq!(*lengths.lock().unwrap(), vec![10_000; 5]);
		assert_eq!(reader.request_limit.max(), u64::MAX);
	}

	/// If the server can't be reached, the read fails after its retries. It was
	/// split into halves that each got all retries again, so that an outage took
	/// hours to be reported instead of half an hour.
	#[tokio::test]
	async fn an_unreachable_server_is_not_asked_for_smaller_ranges() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = Url::parse(&format!("http://{}/x", listener.local_addr().unwrap())).unwrap();
		drop(listener);
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let error = reader.read_range(&ByteRange::new(0, 10_000_000)).await.unwrap_err();
		let message = format!("{error:#}");
		assert!(message.contains("(10000000 bytes)"), "{message}");
		assert!(message.contains("gave up after 3 attempts"), "{message}");
		assert_eq!(reader.request_limit.max(), u64::MAX);
	}

	/// A server that drops every connection is asked for smaller ranges, but
	/// not without end.
	#[tokio::test]
	async fn a_small_range_is_not_split_when_every_connection_is_dropped() {
		let (url, lengths) = serve_with_drops(vec![7u8; 10_000], usize::MAX, 0).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		reader.read_range(&ByteRange::new(0, 10_000)).await.unwrap_err();
		assert_eq!(*lengths.lock().unwrap(), vec![10_000; 3]);
	}

	/// A server error for a size that was read before is an outage, so smaller
	/// ranges are only tried for one that was not.
	#[rstest::rstest]
	#[case::read_before(true)]
	#[case::never_read(false)]
	#[tokio::test]
	async fn a_server_error_splits_only_sizes_never_read(#[case] read_before: bool) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = Url::parse(&format!("http://{}/x", listener.local_addr().unwrap())).unwrap();
		tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let mut discard = [0u8; 2048];
				let _ = socket.read(&mut discard).await;
				let response = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
				let _ = socket.write_all(response.as_bytes()).await;
			}
		});
		let reader = DataReaderHttp::try_from(&url).unwrap();
		if read_before {
			reader.request_limit.succeeded(1_000_000);
		}
		reader.read_range(&ByteRange::new(0, 1_000_000)).await.unwrap_err();
		assert_eq!(reader.request_limit.max() == u64::MAX, read_before);
	}

	#[tokio::test]
	async fn read_all_is_retried_after_a_dropped_connection() {
		let data = vec![7u8; 10_000];
		let (url, _) = serve_with_drops(data.clone(), 2, 2000).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		assert_eq!(reader.read_all().await.unwrap().as_slice(), data.as_slice());
	}

	#[test]
	fn only_a_large_range_is_split_early_after_drops() {
		let retries_after_drops = |length, max_retries| {
			let mut retries = RangeRetries::new(length, &RequestLimit::default(), max_retries);
			(0..100).take_while(|_| retries.after_drop()).count()
		};
		assert_eq!(retries_after_drops(MIN_SPLIT, 32), 3);
		assert_eq!(retries_after_drops(MIN_SPLIT - 1, 32), 32);
		assert_eq!(retries_after_drops(u64::MAX, 1), 1);

		// A server error at a size not in doubt gets all retries.
		let retries = RangeRetries::new(u64::MAX, &RequestLimit::default(), 32);
		assert!(retries.after_server_error(31));
		assert!(!retries.after_server_error(32));
	}

	/// Serves these bodies one after the other, each as bytes 0-9 of a file
	/// with the given size and headers. Counts the requests.
	async fn serve_versions(versions: Vec<(u64, &'static str)>) -> (Url, Arc<std::sync::atomic::AtomicUsize>) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let requests = Arc::clone(&count);
		tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let mut request = vec![0u8; 4096];
				let _ = socket.read(&mut request).await;
				let n = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				let (size, headers) = versions[n.min(versions.len() - 1)];
				let response = format!(
					"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/{size}\r\nContent-Length: 10\r\n\
					 {headers}Connection: close\r\n\r\n0123456789"
				);
				let _ = socket.write_all(response.as_bytes()).await;
				let _ = socket.shutdown().await;
			}
		});
		(Url::parse(&format!("http://{addr}/x")).unwrap(), count)
	}

	/// The index of the old file says nothing about the bytes of the new one,
	/// so they used to be served as tiles (#360).
	#[tokio::test]
	async fn a_range_of_a_replaced_file_is_refused_at_once() {
		let (url, requests) = serve_versions(vec![(100, "ETag: \"a\"\r\n"), (120, "ETag: \"b\"\r\n")]).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		let range = ByteRange::new(0, 10);

		reader.read_range(&range).await.unwrap();
		for _ in 0..2 {
			let error = format!("{:#}", reader.read_range(&range).await.unwrap_err());
			assert!(error.contains("the file was replaced"), "unhelpful message: {error}");
			assert!(
				error.contains("size was 100 and is now 120"),
				"unhelpful message: {error}"
			);
		}
		// Neither retried nor split.
		assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 3);

		// Opened again, it reads the new file.
		let reader = DataReaderHttp::try_from(&url).unwrap();
		reader.read_range(&range).await.unwrap();
		reader.read_range(&range).await.unwrap();
	}

	/// The version a reader reports is the one its reads have to be of, so a
	/// file replaced between the two is noticed.
	#[tokio::test]
	async fn the_reported_version_is_the_one_that_is_read() {
		let (url, _) = serve_versions(vec![(100, ""), (120, "")]).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		let first = reader.file_version().await.unwrap().unwrap();
		assert!(reader.read_range(&ByteRange::new(0, 10)).await.is_err());

		let later = reader.file_version().await.unwrap().unwrap();
		assert_eq!(
			first.change_to(&later).as_deref(),
			Some("its size was 100 and is now 120")
		);
	}

	/// Servers that ignore `Range` still tell the version of a small file.
	#[tokio::test]
	async fn the_version_is_known_without_range_support() {
		let url = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".to_vec()).await;
		let version = DataReaderHttp::try_from(&url).unwrap().file_version().await;
		assert_eq!(version.unwrap().unwrap().size, Some(3));

		let url = serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
		assert!(DataReaderHttp::try_from(&url).unwrap().file_version().await.is_err());
	}

	/// A cache may turn a strong tag into a weak one.
	#[tokio::test]
	async fn a_weak_tag_is_the_same_version_as_the_strong_one() {
		let (url, _) = serve_versions(vec![(100, "ETag: \"a\"\r\n"), (100, "ETag: W/\"a\"\r\n")]).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		reader.read_range(&ByteRange::new(0, 10)).await.unwrap();
		reader.read_range(&ByteRange::new(0, 10)).await.unwrap();
	}

	/// The bytes of a range that does not start at 0 are the ones asked for.
	#[tokio::test]
	async fn a_range_in_the_middle_of_a_file_is_read() {
		let (url, lengths) = serve_with_drops(b"SQLite format 3 and more".to_vec(), 0, 0).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();
		let blob = reader.read_range(&ByteRange::new(7, 8)).await.unwrap();
		assert_eq!(blob.as_str(), "format 3");
		assert_eq!(*lengths.lock().unwrap(), [8]);
	}

	/// A server that ignores `Range` sends the start of the file, which must not
	/// be taken for the range. Only one request is answered, so asking again for
	/// smaller ranges would give another error.
	#[tokio::test]
	async fn a_server_that_ignores_ranges_is_refused_at_once() {
		let url = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec()).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let error = reader.read_range(&ByteRange::new(2, 5)).await.unwrap_err();
		let message = format!("{error:#}");
		assert!(message.contains("expected HTTP 206, got 200"), "{message}");
	}

	/// A response that matches what was asked for still reads normally.
	#[tokio::test]
	async fn a_body_matching_the_requested_range_is_accepted() {
		let url = serve_once(partial_response("bytes 0-9/100", b"0123456789")).await;
		let reader = DataReaderHttp::try_from(&url).unwrap();

		let blob = reader.read_range(&ByteRange::new(0, 10)).await.unwrap();
		assert_eq!(blob.as_slice(), b"0123456789");
	}
}

#[cfg(test)]
mod credential_tests {
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		sync::oneshot,
	};

	use super::*;
	use crate::io::set_http_password;

	/// Answers one request with `response`, and tells what its `Authorization`
	/// header was, if it had one.
	async fn serve_once(response: &'static str) -> (Url, oneshot::Receiver<Option<String>>) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let (sender, receiver) = oneshot::channel();

		tokio::spawn(async move {
			if let Ok((mut socket, _)) = listener.accept().await {
				let mut request = vec![0u8; 4096];
				let n = socket.read(&mut request).await.unwrap_or(0);
				let request = String::from_utf8_lossy(&request[..n]).into_owned();
				let authorization = request.lines().find_map(|line| {
					let (name, value) = line.split_once(':')?;
					name
						.eq_ignore_ascii_case("authorization")
						.then(|| value.trim().to_string())
				});
				let _ = sender.send(authorization);
				let _ = socket.write_all(response.as_bytes()).await;
				let _ = socket.flush().await;
			}
		});

		(Url::parse(&format!("http://{addr}/x")).unwrap(), receiver)
	}

	const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
	const UNAUTHORIZED: &str = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";

	/// `user:password` as Basic auth sends it.
	fn basic(credentials: &str) -> Option<String> {
		let (user, password) = credentials.split_once(':').unwrap();
		let request = Client::new()
			.get("http://127.0.0.1/")
			.basic_auth(user, (!password.is_empty()).then_some(password))
			.build()
			.unwrap();
		Some(request.headers()["authorization"].to_str().unwrap().to_string())
	}

	fn with_user(url: &Url, userinfo: &str) -> Url {
		Url::parse(&url.as_str().replacen("http://", &format!("http://{userinfo}@"), 1)).unwrap()
	}

	/// The `Authorization` header a reader for `url` sends.
	async fn sent_authorization(reader: &DataReaderHttp, receiver: oneshot::Receiver<Option<String>>) -> Option<String> {
		reader.read_all().await.unwrap();
		receiver.await.unwrap()
	}

	fn netrc(text: &str) -> (tempfile::TempDir, PathBuf) {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("netrc");
		std::fs::write(&file, text).unwrap();
		(dir, file)
	}

	/// The store belongs to the process and every server here is on 127.0.0.1,
	/// where a port can come round again, so each test has user names of its own.
	#[tokio::test]
	async fn a_registered_password_is_sent_to_its_server() {
		let (url, receiver) = serve_once(OK).await;
		set_http_password(&url, "reg-alice", "from-the-store").unwrap();

		let reader = DataReaderHttp::try_from(&with_user(&url, "reg-alice")).unwrap();
		assert_eq!(
			sent_authorization(&reader, receiver).await,
			basic("reg-alice:from-the-store")
		);
		assert!(!reader.name().contains("from-the-store"));
		assert!(!format!("{reader:?}").contains("from-the-store"));
	}

	#[tokio::test]
	async fn a_registered_password_is_not_sent_to_another_port_or_user() {
		let (registered, _) = serve_once(OK).await;
		set_http_password(&registered, "other-alice", "not-yours").unwrap();
		set_http_password(&registered, "other-bob", "not-yours").unwrap();

		let (url, receiver) = serve_once(OK).await;
		let reader = DataReaderHttp::try_from(&with_user(&url, "other-alice")).unwrap();
		assert_eq!(sent_authorization(&reader, receiver).await, basic("other-alice:"));

		let (url, receiver) = serve_once(OK).await;
		set_http_password(&url, "other-bob", "bobs").unwrap();
		let reader = DataReaderHttp::try_from(&with_user(&url, "other-alice")).unwrap();
		assert_eq!(sent_authorization(&reader, receiver).await, basic("other-alice:"));
	}

	#[tokio::test]
	async fn a_password_in_the_url_wins() {
		let (url, receiver) = serve_once(OK).await;
		set_http_password(&url, "wins-alice", "from-the-store").unwrap();
		let (_dir, file) = netrc("machine 127.0.0.1 login wins-alice password from-netrc\n");

		let mut reader = DataReaderHttp::try_from(&with_user(&url, "wins-alice:from-the-url")).unwrap();
		reader.netrc_file = Some(file);
		assert_eq!(
			sent_authorization(&reader, receiver).await,
			basic("wins-alice:from-the-url")
		);
	}

	#[tokio::test]
	async fn netrc_is_not_read_unless_enabled() {
		let (url, _) = serve_once(OK).await;
		let reader = DataReaderHttp::try_from(&with_user(&url, "plain-alice")).unwrap();
		// The tests never enable it, and `VERSATILES_HTTP_NETRC` is not set for them.
		assert_eq!(reader.netrc_file, None);
		assert_eq!(reader.password(), None);
	}

	#[tokio::test]
	async fn netrc_gives_the_password_of_the_urls_user() {
		let (_dir, file) = netrc(
			"machine 127.0.0.1 login netrc-bob password bobs\nmachine 127.0.0.1 login netrc-alice password alices\n",
		);

		let (url, receiver) = serve_once(OK).await;
		let mut reader = DataReaderHttp::try_from(&with_user(&url, "netrc-alice")).unwrap();
		reader.netrc_file = Some(file.clone());
		assert_eq!(sent_authorization(&reader, receiver).await, basic("netrc-alice:alices"));

		let (url, receiver) = serve_once(OK).await;
		let mut reader = DataReaderHttp::try_from(&with_user(&url, "netrc-carol")).unwrap();
		reader.netrc_file = Some(file.clone());
		assert_eq!(sent_authorization(&reader, receiver).await, basic("netrc-carol:"));

		// A URL with no user sends no credentials at all.
		let (url, receiver) = serve_once(OK).await;
		let mut reader = DataReaderHttp::try_from(&url).unwrap();
		reader.netrc_file = Some(file);
		assert_eq!(sent_authorization(&reader, receiver).await, None);
	}

	#[tokio::test]
	async fn the_store_comes_before_netrc() {
		let (_dir, file) = netrc("machine 127.0.0.1 login order-alice password from-netrc\n");
		let (url, receiver) = serve_once(OK).await;
		set_http_password(&url, "order-alice", "from-the-store").unwrap();

		let mut reader = DataReaderHttp::try_from(&with_user(&url, "order-alice")).unwrap();
		reader.netrc_file = Some(file);
		assert_eq!(
			sent_authorization(&reader, receiver).await,
			basic("order-alice:from-the-store")
		);
	}

	/// The message says what happened and nothing about a command line, since
	/// an application shows it too. The cause is there for a program to
	/// recognise and add what helps in its own terms.
	#[tokio::test]
	async fn a_401_without_a_password_says_so_and_can_be_recognised() {
		let (url, _) = serve_once(UNAUTHORIZED).await;
		let reader = DataReaderHttp::try_from(&with_user(&url, "hint-alice")).unwrap();
		let error = reader.read_all().await.unwrap_err();
		let message = format!("{error:#}");
		assert!(
			message.contains("401") && message.contains("names the user 'hint-alice' but gives no password"),
			"got: {message}"
		);
		assert!(
			!message.contains("--netrc") && !message.contains("NETRC"),
			"got: {message}"
		);
		let cause = error.downcast_ref::<MissingHttpPassword>().expect("the cause");
		assert!(!cause.netrc_was_read());

		// A range read says the same, and is still not split.
		let (url, _) = serve_once(UNAUTHORIZED).await;
		let reader = DataReaderHttp::try_from(&with_user(&url, "hint-alice")).unwrap();
		let error = reader.read_range(&ByteRange::new(0, 10)).await.unwrap_err();
		assert!(error.downcast_ref::<MissingHttpPassword>().is_some(), "got: {error:#}");
		assert!(error.downcast_ref::<SmallerRangeWontHelp>().is_some(), "got: {error:#}");
	}

	#[tokio::test]
	async fn a_401_with_netrc_enabled_names_the_entry_it_lacked() {
		let (_dir, file) = netrc("machine 127.0.0.1 login hintnetrc-bob password bobs\n");
		let (url, _) = serve_once(UNAUTHORIZED).await;
		let mut reader = DataReaderHttp::try_from(&with_user(&url, "hintnetrc-alice")).unwrap();
		reader.netrc_file = Some(file);
		let error = reader.read_all().await.unwrap_err();
		let message = format!("{error:#}");
		assert!(
			message.contains("'machine 127.0.0.1 login hintnetrc-alice'"),
			"got: {message}"
		);
		assert!(error.downcast_ref::<MissingHttpPassword>().unwrap().netrc_was_read());
	}

	/// Over plain http the password would cross the network for anyone to read,
	/// and a shared pipeline can name `http://` for a host `.netrc` has.
	#[test]
	fn netrc_is_not_sent_over_plain_http_to_another_machine() {
		let (_dir, file) = netrc("machine plain-http.invalid login plainhttp-alice password secret\n");

		let url = Url::parse("http://plainhttp-alice@plain-http.invalid/x.pmtiles").unwrap();
		let mut reader = DataReaderHttp::try_from(&url).unwrap();
		reader.netrc_file = Some(file.clone());
		assert_eq!(reader.password(), None);
		let hint = reader.missing_password(StatusCode::UNAUTHORIZED).unwrap().to_string();
		assert!(
			hint.contains("sent only over https") && hint.contains("https://plainhttp-alice@plain-http.invalid/"),
			"got: {hint}"
		);
		assert!(!hint.contains("secret"), "password leaked: {hint}");

		let url = Url::parse("https://plainhttp-alice@plain-http.invalid/x.pmtiles").unwrap();
		let mut reader = DataReaderHttp::try_from(&url).unwrap();
		reader.netrc_file = Some(file);
		assert_eq!(reader.password().as_deref(), Some("secret"));
	}

	#[tokio::test]
	async fn a_401_with_a_password_or_without_a_user_has_no_hint() {
		for userinfo in [Some("nohint-alice:wrong"), None] {
			let (url, _) = serve_once(UNAUTHORIZED).await;
			let url = userinfo.map_or(url.clone(), |userinfo| with_user(&url, userinfo));
			let reader = DataReaderHttp::try_from(&url).unwrap();
			let error = reader.read_all().await.unwrap_err();
			let message = format!("{error:#}");
			assert!(message.contains("401"), "got: {message}");
			assert!(error.downcast_ref::<MissingHttpPassword>().is_none(), "got: {message}");
			assert!(!message.contains("wrong"), "password leaked: {message}");
		}
	}
}
