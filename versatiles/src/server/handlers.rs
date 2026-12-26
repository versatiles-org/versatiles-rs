//! HTTP handlers and small response helpers for the tile/static server.
//!
//! - `serve_tile` serves tiles from a single `ServerTileSource`.
//! - `serve_static` serves files from a list of `StaticSource`s.
//! - `ok_json` is a tiny helper used by the API routes.
//!
//! Tile and static responses carry a weak `ETag`, and a request whose
//! `If-None-Match` names it is answered with `304 Not Modified` (#279).
//!
//! Note: CORS headers are handled exclusively by the `CorsLayer`. Don't set
//! `Access-Control-Allow-Origin` here; that avoids header drift.

use std::{fmt::Write, sync::Arc};

use axum::{
	body::Body,
	extract::State,
	http::{HeaderMap, HeaderValue, Uri, header},
	response::Response,
};
use versatiles_core::{
	Blob, TileCompression,
	compression::{TargetCompression, optimize_compression},
};

use super::{
	encoding::get_encoding,
	sources::{ServerTileSource, SourceResponse, StaticSource, TileResponse},
	utils::Url,
};

/// Default `Cache-Control` for tiles and `tiles.json`: four weeks.
///
/// Right for a public, CDN-fronted tile server. Wrong for anything serving
/// tiles that change — tile URLs are stable, so a client answers from its own
/// cache and shows the previous edit. Override with `server.cache_control`.
/// Static files have their own default,
/// [`DEFAULT_STATIC_CACHE_CONTROL`](crate::config::DEFAULT_STATIC_CACHE_CONTROL).
pub const DEFAULT_CACHE_CONTROL: &str = "public, max-age=2419200, no-transform";

/// State for static file requests across multiple `StaticSource`s.
///
/// Each source carries its own `Cache-Control`, so there is none here.
#[derive(Clone)]
pub struct StaticHandlerState {
	pub sources: Arc<arc_swap::ArcSwap<Vec<StaticSource>>>,
	pub minimal_recompression: bool,
}

/// Core tile serving logic extracted for reuse in dynamic routing.
/// Takes an `Arc<ServerTileSource>` to support both static and dynamic routing.
///
/// `prefix` is what the request path starts with: the source's own prefix, or
/// that of an alias it is served under.
pub async fn serve_tile_from_source(
	path: Url,
	prefix: &Url,
	headers: HeaderMap,
	tile_source: Arc<ServerTileSource>,
	minimal_recompression: bool,
	cache_control: &str,
) -> Response<Body> {
	log::debug!("handle tile request: {path}");

	let mut target = get_encoding(&headers);
	if minimal_recompression {
		target.set_fast_compression();
	}

	let stripped_path = match path.strip_prefix(prefix) {
		Ok(p) => p,
		Err(err) => {
			// `/tiles/{id}` without the trailing slash lands here, which is a
			// request for something this source does not have — not a fault on our
			// side. Reported as such, and at debug level: a 500 with an ERROR line
			// per request let any client fill the log by dropping a slash.
			log::debug!(
				"path '{}' is not under the prefix '{}' of this tile source: {}",
				path,
				prefix,
				format_error_chain(&err)
			);
			return error_404();
		}
	};

	let response = tile_source.get_data(&stripped_path).await;

	match response {
		Ok(TileResponse::Data(result)) => {
			log::debug!("send response for tile request: {path}");
			ok_data(result, target, cache_control, headers.get(header::IF_NONE_MATCH)).await
		}
		Ok(TileResponse::Empty) => {
			log::debug!("send 204 for tile request: {path}");
			empty_tile(cache_control)
		}
		Ok(TileResponse::NotFound) => {
			log::debug!("send 404 for tile request: {path}");
			error_404()
		}
		Err(err) => {
			log::warn!(
				"send 500 for tile request: {path}. Error:\n{}",
				format_error_chain(&err)
			);
			error_500()
		}
	}
}

/// Static handler: tries each source in order until one returns data.
pub async fn serve_static(uri: Uri, headers: HeaderMap, State(state): State<StaticHandlerState>) -> Response<Body> {
	let mut url = Url::from(uri.path());
	log::debug!("handle static request: {url}");

	if url.is_dir() {
		url.push("index.html");
	}

	let mut target = get_encoding(&headers);
	if state.minimal_recompression {
		target.set_fast_compression();
	}

	// Load sources (lock-free!)
	let sources = state.sources.load();

	for source in sources.iter() {
		if let Some(result) = source.get_data(&url, &target).await {
			log::debug!("send response to static request: {url}");
			return ok_data(
				result,
				target,
				source.cache_control_for(&url),
				headers.get(header::IF_NONE_MATCH),
			)
			.await;
		}
	}
	log::debug!("send 404 to static request: {url}");
	error_404()
}

// --- small helpers -----------------------------------------------------------

fn format_error_chain(err: &anyhow::Error) -> String {
	let mut result = err.to_string();

	// Iterate through the error chain
	for (i, cause) in err.chain().skip(1).enumerate() {
		if i == 0 {
			result.push_str("\n  Caused by:");
		}
		write!(result, "\n    {cause}").expect("writing to string never fails");
	}

	result
}

fn error_with(status: u16, message: &str) -> Response<Body> {
	Response::builder()
		.status(status)
		.header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
		// Leave CORS to the middleware.
		.body(Body::from(message.as_bytes().to_vec()))
		.expect("failed to build error response")
}

pub fn error_404() -> Response<Body> {
	error_with(404, "Not Found")
}

/// The answer for a vector tile that holds no data: `204 No Content` (#281).
///
/// What most tile servers answer, and the only answer that keeps a browser's
/// console quiet: it prints a "Failed to load resource" line for every 404,
/// and no map library can suppress that.
///
/// It carries the `Cache-Control` of a tile, because it is one: as stable as
/// its neighbours, and worth as much to a cache in front of the server.
fn empty_tile(cache_control: &str) -> Response<Body> {
	Response::builder()
		.status(204)
		.header(header::CACHE_CONTROL, cache_control)
		.body(Body::empty())
		.expect("failed to build 204 response")
}

pub fn error_500() -> Response<Body> {
	error_with(500, "Internal Server Error")
}

/// The answer when a style has to wait too long for its turn.
#[cfg(feature = "styles")]
pub fn error_503() -> Response<Body> {
	let mut response = error_with(503, "Service overloaded, try later");
	response
		.headers_mut()
		.insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
	response
}

/// The answer to a client that holds these bytes already, with the headers a
/// 200 would have used to describe how long the copy stays fresh.
pub fn not_modified(etag: &str, cache_control: &str) -> Response<Body> {
	Response::builder()
		.status(304)
		.header(header::ETAG, etag)
		.header(header::CACHE_CONTROL, cache_control)
		.header(header::VARY, "accept-encoding")
		.body(Body::empty())
		.expect("failed to build 304 response")
}

/// A weak validator for a response, from the bytes as its source stores them.
///
/// Weak, because one tag stands for every encoding the server may send them
/// in: a gzip and a brotli response carry the same tag, which a strong
/// validator forbids. Caches keep the variants apart through
/// `Vary: accept-encoding` anyway. Taking the stored bytes rather than the
/// sent ones is what lets a match be answered before recompressing.
pub fn etag(blob: &Blob) -> String {
	format!("W/\"{:032x}\"", xxhash_rust::xxh3::xxh3_128(blob.as_slice()))
}

/// Whether an `If-None-Match` header names `etag`.
///
/// `If-None-Match` uses the weak comparison, so a `W/` prefix on either side
/// is ignored. `*` matches any current representation, which a response being
/// built always is.
pub fn if_none_match(header: Option<&HeaderValue>, etag: &str) -> bool {
	let Some(value) = header.and_then(|value| value.to_str().ok()) else {
		return false;
	};
	let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
	let etag = opaque(etag);
	value.split(',').any(|tag| tag.trim() == "*" || opaque(tag) == etag)
}

async fn ok_data(
	result: SourceResponse,
	target: TargetCompression,
	cache_control: &str,
	if_none_match_header: Option<&HeaderValue>,
) -> Response<Body> {
	let etag = etag(&result.blob);

	// Say so before spending any time on recompression.
	if if_none_match(if_none_match_header, &etag) {
		return not_modified(&etag, cache_control);
	}
	ok_tagged(result, target, cache_control, &etag).await
}

/// A 200 with `result` in an encoding the client accepts, and with `etag`.
pub async fn ok_tagged(
	result: SourceResponse,
	mut target: TargetCompression,
	cache_control: &str,
	etag: &str,
) -> Response<Body> {
	// Binary images are effectively incompressible; avoid recompression.
	if matches!(
		result.mime.as_str(),
		"image/png" | "image/jpeg" | "image/webp" | "image/avif"
	) {
		target.set_incompressible();
	}

	let mut response = Response::builder()
		.status(200)
		.header(header::CONTENT_TYPE, &result.mime)
		.header(header::CACHE_CONTROL, cache_control)
		.header(header::ETAG, etag)
		.header(header::VARY, "accept-encoding");

	log::trace!(
		"optimize_compression from {:?} with target {:?}",
		result.compression,
		target
	);

	// Compression runs on the blocking pool, not the async worker.
	//
	// Brotli at the quality `optimize_compression` selects is pure CPU with no
	// await inside it, and on a large asset it runs for seconds — repeated per
	// request, since nothing caches the result. On an async worker that blocks
	// the thread outright, so requests for one big asset stall every other
	// request the runtime is serving, tile requests included. The 15 s
	// `TimeoutLayer` cannot help: it cancels at await points, and the encoder
	// has none.
	//
	// Measured with sixteen concurrent `Accept-Encoding: br` requests for a
	// 12 MB file: an unrelated `GET /status` took 3.10 s before this change and
	// 0.01 s after. The CPU cost itself is unchanged — this stops one slow
	// response from becoming every response.
	let mime = result.mime;
	let source_compression = result.compression;
	let blob = result.blob;
	let target_debug = format!("{target:?}");

	let outcome = tokio::task::spawn_blocking(move || optimize_compression(blob, source_compression, &target)).await;

	let (blob, compression) = match outcome {
		Ok(Ok(pair)) => pair,
		Ok(Err(err)) => {
			log::error!(
				"Compression optimization failed for mime type '{mime}' (compression: {source_compression:?}, target: {target_debug}):\n{}",
				format_error_chain(&err)
			);
			return error_500();
		}
		Err(err) => {
			// The blocking task panicked or the runtime is shutting down.
			log::error!("Compression task failed for mime type '{mime}': {err}");
			return error_500();
		}
	};

	use TileCompression::{Brotli, Gzip, Uncompressed, Zstd};
	match compression {
		Uncompressed => {}
		Gzip => response = response.header(header::CONTENT_ENCODING, "gzip"),
		Brotli => response = response.header(header::CONTENT_ENCODING, "br"),
		Zstd => response = response.header(header::CONTENT_ENCODING, "zstd"),
	}

	log::trace!("send response with headers: {:?}", response.headers_ref());

	response
		.body(Body::from(blob.into_vec()))
		.expect("failed to build OK response")
}

/// Tiny JSON helper used by API routes.
pub async fn ok_json(message: &str) -> Response<Body> {
	ok_data(
		SourceResponse {
			blob: Blob::from(message),
			compression: TileCompression::Uncompressed,
			mime: String::from("application/json"),
		},
		TargetCompression::from_none(),
		// API responses keep the historical header; making them configurable is
		// a separate question from the tile cache lifetime.
		DEFAULT_CACHE_CONTROL,
		None,
	)
	.await
}

// --- tests -------------------------------------------------------------------
#[cfg(test)]
mod tests {
	use axum::http::header;

	use super::*;

	#[tokio::test]
	async fn ok_json_sets_expected_headers() {
		let resp = ok_json(r#"{"ok":true}"#).await;
		assert_eq!(resp.status(), 200);

		let headers = resp.headers();
		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/json");
		assert_eq!(
			headers.get(header::CACHE_CONTROL).unwrap(),
			"public, max-age=2419200, no-transform"
		);
		assert_eq!(headers.get(header::VARY).unwrap(), "accept-encoding");
		// No content-encoding for plain JSON
		assert!(headers.get(header::CONTENT_ENCODING).is_none());
	}

	/// The whole point of #222: the header must follow the configured value,
	/// not a constant. A server serving tiles that change needs a short one.
	#[tokio::test]
	async fn ok_data_uses_the_configured_cache_control() {
		for cache_control in ["no-cache", "public, max-age=60", "private, max-age=0, must-revalidate"] {
			let src = SourceResponse {
				blob: Blob::from("{}"),
				compression: TileCompression::Uncompressed,
				mime: "application/json".into(),
			};

			let resp = super::ok_data(src, TargetCompression::from_none(), cache_control, None).await;

			assert_eq!(
				resp.headers().get(header::CACHE_CONTROL).unwrap(),
				cache_control,
				"served header must be the configured one"
			);
		}
	}

	#[tokio::test]
	async fn ok_data_plain_text_gzip_when_allowed() {
		// Source is uncompressed text; client allows gzip
		let src = SourceResponse {
			blob: Blob::from("The quick brown fox jumps over the lazy dog"),
			compression: TileCompression::Uncompressed,
			mime: "text/plain".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Gzip);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		let headers = resp.headers();

		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain");
		assert_eq!(
			headers.get(header::CACHE_CONTROL).unwrap(),
			"public, max-age=2419200, no-transform"
		);
		assert_eq!(headers.get(header::VARY).unwrap(), "accept-encoding");

		// Expect gzip because requester allowed it and source was uncompressed text
		assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
	}

	fn text_source(text: &str) -> SourceResponse {
		SourceResponse {
			blob: Blob::from(text),
			compression: TileCompression::Uncompressed,
			mime: "text/plain".into(),
		}
	}

	/// The `ETag` of a 200 for `text`, as a client would store it.
	async fn etag_of(text: &str, target: TargetCompression) -> HeaderValue {
		let resp = super::ok_data(text_source(text), target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		resp.headers().get(header::ETAG).expect("a 200 carries an ETag").clone()
	}

	#[tokio::test]
	async fn etag_is_weak_and_follows_the_content() {
		let tag = etag_of("tile", TargetCompression::from_none()).await;
		assert!(tag.to_str().unwrap().starts_with("W/\""), "{tag:?}");
		assert_eq!(tag, etag_of("tile", TargetCompression::from_none()).await);
		assert_ne!(tag, etag_of("tile, changed", TargetCompression::from_none()).await);

		// One tag for every encoding of the same bytes — which is why it is weak.
		let mut gzip = TargetCompression::from_none();
		gzip.insert(TileCompression::Gzip);
		assert_eq!(tag, etag_of("tile", gzip).await);
	}

	#[tokio::test]
	async fn a_matching_if_none_match_gets_a_bare_304() {
		let tag = etag_of("tile", TargetCompression::from_none()).await;
		let opaque = tag.to_str().unwrap().trim_start_matches("W/").to_string();

		for header in [
			tag.to_str().unwrap().to_string(),
			// Weak comparison: the `W/` does not have to be repeated.
			opaque.clone(),
			format!("\"other\", {opaque}"),
			"*".to_string(),
		] {
			let value = HeaderValue::from_str(&header).unwrap();
			let resp = super::ok_data(
				text_source("tile"),
				TargetCompression::from_none(),
				"no-cache",
				Some(&value),
			)
			.await;
			assert_eq!(resp.status(), 304, "If-None-Match: {header}");

			let headers = resp.headers();
			assert_eq!(headers.get(header::ETAG), Some(&tag));
			assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-cache");
			assert_eq!(headers.get(header::VARY).unwrap(), "accept-encoding");
			assert!(headers.get(header::CONTENT_ENCODING).is_none());
			let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
			assert!(body.is_empty(), "a 304 has no body");
		}
	}

	#[tokio::test]
	async fn a_stale_if_none_match_gets_the_content() {
		let stale = etag_of("old tile", TargetCompression::from_none()).await;
		let resp = super::ok_data(
			text_source("new tile"),
			TargetCompression::from_none(),
			DEFAULT_CACHE_CONTROL,
			Some(&stale),
		)
		.await;
		assert_eq!(resp.status(), 200);
		let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
		assert_eq!(&body[..], b"new tile");
	}

	#[test]
	fn format_error_chain_single_error() {
		let err = anyhow::anyhow!("Simple error");
		let formatted = super::format_error_chain(&err);
		assert_eq!(formatted, "Simple error");
	}

	#[test]
	fn format_error_chain_with_context() {
		// Create a multi-level error chain
		let err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
		let err = anyhow::Error::from(err)
			.context("Failed to read configuration")
			.context("Server startup failed");
		let formatted = format_error_chain(&err);

		// Should contain main error and all causes
		assert!(formatted.contains("Server startup failed"));
		assert!(formatted.contains("Caused by:"));
		assert!(formatted.contains("Failed to read configuration"));
		assert!(formatted.contains("file not found"));

		// Should be multi-line
		assert!(formatted.lines().count() > 1);

		// Verify the format structure
		let lines: Vec<&str> = formatted.lines().collect();
		assert_eq!(lines[0], "Server startup failed");
		assert_eq!(lines[1], "  Caused by:");
		assert!(lines[2].starts_with("    "));
		assert!(lines[3].starts_with("    "));
	}

	#[tokio::test]
	async fn ok_data_png_is_not_recompressed() {
		// PNG should be treated as incompressible even if br is allowed
		let png_bytes = vec![137, 80, 78, 71, 13, 10, 26, 10]; // just a PNG signature; enough for header tests
		let src = SourceResponse {
			blob: Blob::from(png_bytes),
			compression: TileCompression::Uncompressed,
			mime: "image/png".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Brotli);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		let headers = resp.headers();

		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/png");
		assert_eq!(
			headers.get(header::CACHE_CONTROL).unwrap(),
			"public, max-age=2419200, no-transform"
		);
		assert_eq!(headers.get(header::VARY).unwrap(), "accept-encoding");

		// No content-encoding because we avoid recompressing images
		assert!(headers.get(header::CONTENT_ENCODING).is_none());
	}

	#[test]
	fn error_404_returns_correct_response() {
		let resp = error_404();
		assert_eq!(resp.status(), 404);
		let headers = resp.headers();
		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain; charset=utf-8");
	}

	#[tokio::test]
	async fn empty_tile_is_a_bare_204_with_the_tile_cache_control() {
		let resp = empty_tile("public, max-age=60");
		assert_eq!(resp.status(), 204);
		let headers = resp.headers();
		assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "public, max-age=60");
		assert!(headers.get(header::CONTENT_TYPE).is_none());
		let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
		assert!(body.is_empty(), "a 204 has no body");
	}

	#[test]
	fn error_500_returns_correct_response() {
		let resp = error_500();
		assert_eq!(resp.status(), 500);
		let headers = resp.headers();
		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain; charset=utf-8");
	}

	#[tokio::test]
	async fn ok_data_brotli_when_allowed() {
		// Source is uncompressed text; client allows brotli
		let src = SourceResponse {
			blob: Blob::from("The quick brown fox jumps over the lazy dog"),
			compression: TileCompression::Uncompressed,
			mime: "text/plain".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Brotli);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		let headers = resp.headers();

		assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain");
		// Expect brotli because requester allowed it
		assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "br");
	}

	#[tokio::test]
	async fn ok_data_jpeg_is_not_recompressed() {
		let src = SourceResponse {
			blob: Blob::from(vec![0xFF, 0xD8, 0xFF]), // JPEG signature
			compression: TileCompression::Uncompressed,
			mime: "image/jpeg".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Gzip);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		// No content-encoding for incompressible images
		assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
	}

	#[tokio::test]
	async fn ok_data_webp_is_not_recompressed() {
		let src = SourceResponse {
			blob: Blob::from(vec![0x52, 0x49, 0x46, 0x46]), // RIFF header
			compression: TileCompression::Uncompressed,
			mime: "image/webp".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Gzip);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
	}

	#[tokio::test]
	async fn ok_data_avif_is_not_recompressed() {
		let src = SourceResponse {
			blob: Blob::from(vec![0x00, 0x00, 0x00]), // AVIF placeholder
			compression: TileCompression::Uncompressed,
			mime: "image/avif".into(),
		};
		let mut target = TargetCompression::from_none();
		target.insert(TileCompression::Brotli);

		let resp = super::ok_data(src, target, DEFAULT_CACHE_CONTROL, None).await;
		assert_eq!(resp.status(), 200);
		assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
	}

	#[test]
	fn static_handler_state_clone() {
		let state = StaticHandlerState {
			sources: Arc::new(arc_swap::ArcSwap::from_pointee(vec![])),
			minimal_recompression: true,
		};
		let cloned = state.clone();
		assert!(cloned.minimal_recompression);
	}
}
