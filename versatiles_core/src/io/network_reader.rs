use std::{
	fmt,
	sync::{Mutex, MutexGuard},
};

use anyhow::Result;
use async_trait::async_trait;

use super::DataReaderTrait;
use crate::{Blob, ByteRange};

/// Attached to an error that a smaller range would run into just the same.
///
/// Splitting exists for peers that reject a request because it is *large* — a
/// proxy with a response cap, a server that times out on a long transfer. It
/// does nothing for a peer that answered perfectly promptly with the wrong
/// thing: a `200` because it ignores `Range` headers, a `404`, a `416` for a
/// range past the end of the file. Halving such a request just asks the same
/// question twice, and recursion turns one mistake into a tree of them —
/// measured at 110 requests for a single bogus range out of a crafted
/// PMTiles header.
#[derive(Debug)]
pub(crate) struct SmallerRangeWontHelp;

impl fmt::Display for SmallerRangeWontHelp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("retrying with smaller ranges would not help")
	}
}

impl std::error::Error for SmallerRangeWontHelp {}

/// Whether splitting `error` into two half-sized reads is worth attempting.
///
/// `downcast_ref` rather than a walk over `chain()`: anyhow stores a context
/// value in a wrapper type, so the chain yields that wrapper and not the marker
/// itself, while `downcast_ref` looks through the context layers.
fn splitting_could_help(error: &anyhow::Error) -> bool {
	error.downcast_ref::<SmallerRangeWontHelp>().is_none()
}

/// How often a read is retried before a smaller range is tried instead, where
/// the size of the range may be what fails: a large range whose connection
/// keeps being dropped, or one larger than the last size known to work.
pub(crate) const RETRIES_BEFORE_SPLIT: u32 = 3;

/// Ranges smaller than this are not split because of a dropped connection or a
/// server error: their size is not what a server or proxy objects to.
pub(crate) const MIN_SPLIT: u64 = 64 * 1024;

/// Successful reads near the limit it takes to double it, at first.
const SUCCESSES_TO_GROW: u32 = 16;

/// The most successful reads it can come to take.
const MAX_SUCCESSES_TO_GROW: u32 = 4096;

/// The largest range a reader asks for in one request, learned from failures.
///
/// Lowered to half of a range that could not be read, and doubled again after
/// enough successful reads near the limit: a failure can also be an outage,
/// which must not slow down the rest of the run (#357). Each time a doubled
/// limit turns out too large, the next attempt takes twice as many reads,
/// until a size that failed works again.
#[derive(Debug)]
pub(crate) struct RequestLimit(Mutex<LimitState>);

#[derive(Debug)]
struct LimitState {
	/// Larger ranges are split without asking.
	max: u64,
	/// Up to this size, nothing speaks against the size of a range. Between
	/// this and `max`, a range tests whether the limit can grow.
	trusted: u64,
	/// The largest range that was ever read.
	proven: u64,
	/// The smallest size that failed and has not worked since.
	failed: u64,
	/// Successful reads near `max` since it last changed.
	successes: u32,
	/// How many of them it takes to double `max`.
	successes_to_grow: u32,
}

impl Default for RequestLimit {
	fn default() -> Self {
		Self::new(u64::MAX)
	}
}

impl RequestLimit {
	/// A limit that starts at `max` bytes.
	fn new(max: u64) -> Self {
		Self(Mutex::new(LimitState {
			max,
			trusted: max,
			proven: 0,
			failed: u64::MAX,
			successes: 0,
			successes_to_grow: SUCCESSES_TO_GROW,
		}))
	}

	fn state(&self) -> MutexGuard<'_, LimitState> {
		self.0.lock().expect("poisoned mutex")
	}

	/// The largest range to ask for, in bytes.
	pub(crate) fn max(&self) -> u64 {
		self.state().max
	}

	/// Whether a range of `length` bytes is larger than the last size known to
	/// work, so that a failure should soon lead to smaller ranges.
	pub(crate) fn is_probe(&self, length: u64) -> bool {
		length > self.state().trusted
	}

	/// Whether a server error may be caused by the size of a range of `length`
	/// bytes. If a range that large was read before, it is an outage instead.
	pub(crate) fn may_be_too_large(&self, length: u64) -> bool {
		let state = self.state();
		length > state.trusted || length > state.proven.max(MIN_SPLIT)
	}

	/// Notes that a range of `length` bytes could not be read. Returns the new
	/// limit if that lowers it.
	///
	/// Half of the range is only trusted if that size is small or was read
	/// before. Otherwise, each half would get all retries again, and an outage
	/// of the server would take hours to be reported.
	fn failed(&self, length: u64) -> Option<u64> {
		let mut state = self.state();
		let max = (length / 2).max(1);
		if max >= state.max {
			return None;
		}
		if length > state.trusted {
			state.successes_to_grow = state.successes_to_grow.saturating_mul(2).min(MAX_SUCCESSES_TO_GROW);
		}
		state.max = max;
		state.trusted = state.trusted.min(max).min(state.proven.max(MIN_SPLIT));
		state.failed = state.failed.min(length);
		state.successes = 0;
		Some(max)
	}

	/// Notes that a range of `length` bytes was read. Returns the new limit if
	/// that raises it.
	pub(crate) fn succeeded(&self, length: u64) -> Option<u64> {
		let mut state = self.state();
		state.proven = state.proven.max(length);
		// A range far below the limit says nothing about a larger one. One
		// above it was asked for before the limit was lowered.
		if state.max == u64::MAX || length > state.max || length <= state.max / 2 {
			return None;
		}
		state.trusted = state.trusted.max(length);
		if length >= state.failed {
			state.failed = u64::MAX;
			state.successes_to_grow = SUCCESSES_TO_GROW;
		}
		state.successes = state.successes.saturating_add(1);
		if state.successes < state.successes_to_grow {
			return None;
		}
		state.max = state.max.saturating_mul(2);
		state.successes = 0;
		Some(state.max)
	}
}

/// Trait for network-based data readers (HTTP, SFTP, cloud storage, etc.)
/// that need retry logic and adaptive range splitting.
///
/// Implementors provide `try_read_range` (single attempt with retries) and
/// `request_limit` (adaptive size limit). The default `network_read_range`
/// handles proactive splitting and learning from failures and successes.
#[async_trait]
pub(crate) trait NetworkReader: DataReaderTrait {
	/// Attempt to read the given range, with internal retry/backoff logic,
	/// reporting received bytes to `on_bytes` as
	/// [`DataReaderTrait::read_range_with_progress`] describes.
	async fn try_read_range(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob>;

	/// Returns the adaptive maximum request size.
	fn request_limit(&self) -> &RequestLimit;

	/// Reads a range with adaptive splitting.
	///
	/// Proactively splits ranges that exceed a learned size limit.
	/// On failure, splits the range in half and reads each half separately,
	/// recording the failure so future large ranges split proactively, until
	/// enough successful reads raise the limit again.
	/// Received bytes are reported to `on_bytes`.
	async fn network_read_range(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		log::trace!("network_read_range {range} ({} bytes)", range.length);
		// Short-circuit zero-length reads. HTTP `Range: bytes=N-(N-1)` is malformed
		// and conforming servers reject it with 400; SFTP would also reject. Empty
		// "ranges" appear in PMTiles when a directory section is absent.
		if range.length == 0 {
			return Ok(Blob::default());
		}

		// Proactive split: skip try_read_range entirely for ranges we know are too large
		if range.length > self.request_limit().max() && range.length > 1 {
			log::trace!(
				"proactively splitting range {range} ({} bytes) based on previous failures",
				range.length
			);
			return self.split_and_read(range, on_bytes).await;
		}

		match self.try_read_range(range, on_bytes).await {
			Ok(blob) => {
				if let Some(limit) = self.request_limit().succeeded(range.length) {
					log::debug!("'{}': raising the size limit of requests to {limit} bytes", self.name());
				}
				Ok(blob)
			}
			Err(e) if range.length <= 1 || !splitting_could_help(&e) => Err(e),
			Err(e) => {
				// Learn from failure: future ranges this large should split proactively
				if let Some(limit) = self.request_limit().failed(range.length) {
					log::warn!("lowering the size limit of requests to {limit} bytes for now: {e:#}");
				} else {
					log::debug!(
						"splitting failed range {range} ({} bytes) into two halves: {e:#}",
						range.length
					);
				}
				self.split_and_read(range, on_bytes).await
			}
		}
	}

	/// Splits a range in half and reads each half via `read_range_with_progress`
	/// (which may recurse back into `network_read_range`). The two halves are
	/// fetched concurrently so wall-clock stays near max(left, right)
	/// instead of left + right.
	#[expect(
		clippy::arithmetic_side_effects,
		reason = "checked once by `range.end()`: everything here stays at or under the end of the range"
	)]
	async fn split_and_read(&self, range: &ByteRange, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
		// One checked question up front: everything below stays at or under the
		// end of the range, so nothing else here can overflow.
		range.end()?;
		let mid = range.offset + range.length / 2;
		let left = ByteRange::new(range.offset, mid - range.offset);
		let right = ByteRange::new(mid, range.offset + range.length - mid);
		log::trace!("split_and_read {range} -> [{left}] + [{right}]");
		let (blob_left, blob_right) = futures::future::try_join(
			self.read_range_with_progress(&left, on_bytes),
			self.read_range_with_progress(&right, on_bytes),
		)
		.await?;
		let mut data = blob_left.into_vec();
		data.extend_from_slice(blob_right.as_slice());
		Ok(Blob::from(data))
	}
}

#[cfg(test)]
mod tests {
	use std::{
		fmt,
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering as AtomicOrdering},
		},
		time::Duration,
	};

	use super::*;

	#[derive(Default)]
	struct PeakState {
		in_flight: AtomicUsize,
		max_in_flight: AtomicUsize,
		max_request: RequestLimit,
	}

	struct PeakNetReader {
		state: Arc<PeakState>,
		delay: Duration,
	}

	impl fmt::Debug for PeakNetReader {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			f.debug_struct("PeakNetReader").finish()
		}
	}

	#[async_trait]
	impl DataReaderTrait for PeakNetReader {
		async fn read_range(&self, range: &ByteRange) -> Result<Blob> {
			self.network_read_range(range, &|_| {}).await
		}
		async fn read_all(&self) -> Result<Blob> {
			unreachable!("PeakNetReader only used for read_range")
		}
		fn name(&self) -> &str {
			"peak-net"
		}
	}

	#[async_trait]
	impl NetworkReader for PeakNetReader {
		async fn try_read_range(&self, range: &ByteRange, _on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
			let n = self.state.in_flight.fetch_add(1, AtomicOrdering::SeqCst) + 1;
			self.state.max_in_flight.fetch_max(n, AtomicOrdering::SeqCst);
			tokio::time::sleep(self.delay).await;
			self.state.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
			Ok(Blob::from(vec![0u8; usize::try_from(range.length).unwrap()]))
		}
		fn request_limit(&self) -> &RequestLimit {
			&self.state.max_request
		}
	}

	#[tokio::test]
	async fn zero_length_read_short_circuits() {
		let state = Arc::new(PeakState {
			in_flight: AtomicUsize::new(0),
			max_in_flight: AtomicUsize::new(0),
			max_request: RequestLimit::default(),
		});
		let reader = PeakNetReader {
			state: Arc::clone(&state),
			delay: Duration::from_millis(10),
		};
		let blob = reader
			.network_read_range(&ByteRange::new(4117, 0), &|_| {})
			.await
			.unwrap();
		assert_eq!(blob.len(), 0);
		// No call should have reached try_read_range — no malformed HTTP range sent.
		assert_eq!(state.max_in_flight.load(AtomicOrdering::SeqCst), 0);
	}

	/// A reader that always fails, counting how often it was asked.
	struct FailingReader {
		calls: AtomicUsize,
		max_request: RequestLimit,
		splittable: bool,
	}

	impl fmt::Debug for FailingReader {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			f.debug_struct("FailingReader").finish()
		}
	}

	#[async_trait]
	impl DataReaderTrait for FailingReader {
		async fn read_range(&self, range: &ByteRange) -> Result<Blob> {
			self.network_read_range(range, &|_| {}).await
		}
		async fn read_all(&self) -> Result<Blob> {
			unreachable!("FailingReader only used for read_range")
		}
		fn name(&self) -> &str {
			"failing"
		}
	}

	#[async_trait]
	impl NetworkReader for FailingReader {
		async fn try_read_range(&self, _range: &ByteRange, _on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
			self.calls.fetch_add(1, AtomicOrdering::SeqCst);
			let error = anyhow::anyhow!("nope");
			Err(if self.splittable {
				error
			} else {
				error.context(SmallerRangeWontHelp)
			})
		}
		fn request_limit(&self) -> &RequestLimit {
			&self.max_request
		}
	}

	/// An error that smaller ranges cannot fix is reported after one attempt.
	/// Before the marker existed, a crafted PMTiles header pointing at a range
	/// the server answers with `200` cost 110 requests before failing.
	#[tokio::test]
	async fn an_unfixable_error_is_not_split() {
		let reader = FailingReader {
			calls: AtomicUsize::new(0),
			max_request: RequestLimit::default(),
			splittable: false,
		};

		let result = reader.network_read_range(&ByteRange::new(0, 1 << 20), &|_| {}).await;

		assert!(result.is_err());
		assert_eq!(
			reader.calls.load(AtomicOrdering::SeqCst),
			1,
			"an unfixable error must not be retried in halves"
		);
	}

	/// A plain failure still splits — that is what the mechanism is for.
	#[tokio::test]
	async fn a_plain_error_still_splits() {
		let reader = FailingReader {
			calls: AtomicUsize::new(0),
			max_request: RequestLimit::default(),
			splittable: true,
		};

		let result = reader.network_read_range(&ByteRange::new(0, 64), &|_| {}).await;

		assert!(result.is_err());
		assert!(
			reader.calls.load(AtomicOrdering::SeqCst) > 1,
			"a size-related failure should still be retried in halves"
		);
	}

	/// A server that rejects requests above `max_length` until it is lifted.
	#[derive(Debug)]
	struct CappedReader {
		max_length: AtomicUsize,
		rejected: AtomicUsize,
		limit: RequestLimit,
	}

	#[async_trait]
	impl DataReaderTrait for CappedReader {
		async fn read_range(&self, range: &ByteRange) -> Result<Blob> {
			self.network_read_range(range, &|_| {}).await
		}
		async fn read_all(&self) -> Result<Blob> {
			unreachable!("CappedReader only used for read_range")
		}
		fn name(&self) -> &str {
			"capped"
		}
	}

	#[async_trait]
	impl NetworkReader for CappedReader {
		async fn try_read_range(&self, range: &ByteRange, _on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Blob> {
			let length = usize::try_from(range.length)?;
			if length > self.max_length.load(AtomicOrdering::SeqCst) {
				self.rejected.fetch_add(1, AtomicOrdering::SeqCst);
				anyhow::bail!("too large");
			}
			Ok(Blob::from(vec![0u8; length]))
		}
		fn request_limit(&self) -> &RequestLimit {
			&self.limit
		}
	}

	/// The limit is learned from a rejection, kept while the server goes on
	/// rejecting, and gone soon after it stops (#357).
	#[tokio::test]
	async fn the_limit_recovers_after_a_rejection() {
		let reader = CappedReader {
			max_length: AtomicUsize::new(1000),
			rejected: AtomicUsize::new(0),
			limit: RequestLimit::default(),
		};
		let range = ByteRange::new(0, 4096);

		for _ in 0..1000 {
			assert_eq!(reader.read_range(&range).await.unwrap().len(), 4096);
		}
		let rejected = reader.rejected.load(AtomicOrdering::SeqCst);
		assert!(
			rejected < 40,
			"{rejected} requests were rejected while learning the limit"
		);
		assert!(reader.limit.max() < 4096);

		reader.max_length.store(usize::MAX, AtomicOrdering::SeqCst);
		for _ in 0..3000 {
			reader.read_range(&range).await.unwrap();
		}
		assert!(reader.limit.max() >= 4096, "stuck at {}", reader.limit.max());
		assert_eq!(reader.rejected.load(AtomicOrdering::SeqCst), rejected);
	}

	#[test]
	fn the_limit_grows_only_on_reads_near_it() {
		let limit = RequestLimit::default();
		assert_eq!(limit.failed(2000), Some(1000));
		assert_eq!(
			limit.failed(2000),
			None,
			"a second failure of that size changes nothing"
		);
		for _ in 0..1000 {
			assert_eq!(limit.succeeded(500), None);
			assert_eq!(limit.succeeded(2000), None);
		}
		for _ in 1..SUCCESSES_TO_GROW {
			assert_eq!(limit.succeeded(1000), None);
		}
		assert_eq!(limit.succeeded(1000), Some(2000));
		assert!(!limit.is_probe(1000));
		assert!(limit.is_probe(1001));

		// Too large after all: the next attempt takes twice as many reads.
		assert_eq!(limit.failed(2000), Some(1000));
		for _ in 1..SUCCESSES_TO_GROW * 2 {
			assert_eq!(limit.succeeded(1000), None);
		}
		assert_eq!(limit.succeeded(1000), Some(2000));
	}

	/// Only a size that is large and was never read may be the cause of a
	/// server error, and after a failure its half is as much in doubt.
	#[test]
	fn a_size_that_was_read_before_is_not_too_large() {
		let limit = RequestLimit::default();
		assert!(!limit.may_be_too_large(MIN_SPLIT));
		assert!(limit.may_be_too_large(MIN_SPLIT + 1));

		limit.succeeded(1_000_000);
		assert!(!limit.may_be_too_large(1_000_000));
		assert!(limit.may_be_too_large(1_000_001));

		limit.failed(8_000_000);
		assert!(limit.is_probe(4_000_000));
		assert!(!limit.is_probe(1_000_000));
	}

	#[tokio::test]
	async fn split_and_read_runs_halves_concurrently() {
		let state = Arc::new(PeakState {
			in_flight: AtomicUsize::new(0),
			max_in_flight: AtomicUsize::new(0),
			// Force proactive split: any range > 10 bytes splits before issuing.
			max_request: RequestLimit::new(10),
		});
		let reader = PeakNetReader {
			state: Arc::clone(&state),
			delay: Duration::from_millis(40),
		};

		let blob = reader
			.network_read_range(&ByteRange::new(0, 100), &|_| {})
			.await
			.unwrap();

		assert_eq!(blob.len(), 100);
		let peak = state.max_in_flight.load(AtomicOrdering::SeqCst);
		assert!(peak >= 2, "expected concurrent split halves, saw peak {peak} in flight");
	}
}
