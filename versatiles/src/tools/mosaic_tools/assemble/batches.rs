//! Between the passes: pack the translucent tiles into batches that fit in memory.

use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
};

use versatiles_core::TileCoord;

/// The sources contributing to one tile, sorted ascending and deduped.
///
/// The order is load-bearing, not cosmetic. The second pass composites sources
/// in ascending index order, so [`first_source`](Self::first_source) and
/// [`last_source`](Self::last_source) are the steps at which the tile enters
/// and leaves the buffer, which the packer sorts by.
///
/// [`SourceIndices::new`] is the only way to build one, so the invariant cannot
/// be skipped at a call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceIndices(Vec<usize>);

impl SourceIndices {
	/// Sorts and dedupes `sources`, establishing the invariant.
	fn new(mut sources: Vec<usize>) -> Self {
		sources.sort_unstable();
		sources.dedup();
		Self(sources)
	}

	fn iter(&self) -> impl Iterator<Item = usize> + '_ {
		self.0.iter().copied()
	}

	#[cfg(test)]
	fn as_slice(&self) -> &[usize] {
		&self.0
	}

	/// The first source to contribute to this tile, and so the step at which
	/// it enters the compositing buffer.
	fn first_source(&self) -> usize {
		*self.0.first().expect("a translucent tile has at least one source")
	}

	/// The last source to contribute to this tile, and so the one after whose
	/// step the tile can be flushed from the compositing buffer.
	fn last_source(&self) -> usize {
		*self.0.last().expect("a translucent tile has at least one source")
	}

	/// Where `source` falls in the ascending processing order of `all`.
	///
	/// `all` must be the batch's own source list, which contains every source of
	/// every tile in it.
	#[cfg(test)]
	fn position_of(all: &[usize], source: usize) -> usize {
		all.binary_search(&source).expect("source present in batch")
	}
}

/// A batch of tiles, each annotated with the source indices that contribute to it.
///
/// Sources inside the batch are processed in ascending index order during the
/// second pass; tiles are flushed as soon as all of their sources have been
/// composited. `max_tiles_in_memory` reports the peak occupancy of the
/// compositing buffer under that schedule, so the packer can keep the peak
/// bounded by `max_buffer_size / tile_bytes`.
pub(super) struct TileBatch {
	tiles: Vec<(TileCoord, SourceIndices)>,
}

impl TileBatch {
	fn new() -> Self {
		Self { tiles: Vec::new() }
	}

	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.tiles.len()
	}

	#[cfg(test)]
	pub(super) fn tiles(&self) -> &[(TileCoord, SourceIndices)] {
		&self.tiles
	}

	fn push(&mut self, coord: TileCoord, sources: SourceIndices) {
		self.tiles.push((coord, sources));
	}

	/// All unique source indices used in this batch, sorted ascending.
	pub(super) fn sources(&self) -> Vec<usize> {
		let set: BTreeSet<usize> = self.tiles.iter().flat_map(|(_, s)| s.iter()).collect();
		set.into_iter().collect()
	}

	/// What to read from each source, in ascending order: the coordinates, each
	/// with the number of sources it is read from.
	pub(super) fn reads_by_source(&self) -> BTreeMap<usize, Vec<(TileCoord, usize)>> {
		let mut reads: BTreeMap<usize, Vec<(TileCoord, usize)>> = BTreeMap::new();
		for (coord, sources) in &self.tiles {
			for source in sources.iter() {
				reads.entry(source).or_default().push((*coord, sources.0.len()));
			}
		}
		reads
	}

	#[cfg(test)]
	pub(super) fn into_tiles(self) -> Vec<(TileCoord, SourceIndices)> {
		self.tiles
	}

	/// Peak number of tiles simultaneously held in the compositing buffer when
	/// sources are processed in ascending index order and each tile is flushed
	/// as soon as its last contributing source has been composited.
	///
	/// The packer keeps this within its limit as it builds a batch; the tests
	/// check the batches against it.
	#[cfg(test)]
	pub(super) fn max_tiles_in_memory(&self) -> usize {
		match self.tiles.len() {
			0 => return 0,
			1 => return 1,
			_ => {}
		}

		let sources = self.sources();
		let n = sources.len();
		// Split +1/-1 events into two unsigned vectors to avoid signed arithmetic:
		// `starts[i]` tiles come alive at step i; `ends[i]` tiles finish their last
		// source at step i and are flushed before step i+1.
		let mut starts = vec![0usize; n];
		let mut ends = vec![0usize; n];
		for (_, srcs) in &self.tiles {
			let positions = srcs.iter().map(|s| SourceIndices::position_of(&sources, s));
			let (first, last) = positions.fold((usize::MAX, 0usize), |(lo, hi), p| (lo.min(p), hi.max(p)));
			starts[first] += 1;
			ends[last] += 1;
		}

		let mut peak = 0usize;
		let mut running = 0usize;
		for i in 0..n {
			running += starts[i];
			if running > peak {
				peak = running;
			}
			running -= ends[i];
		}
		peak
	}
}

/// How many decoded tiles fit into `max_buffer_size` bytes, where 0 is no limit.
pub(super) fn tiles_in_buffer(max_buffer_size: u64, tile_dim: u64) -> usize {
	if max_buffer_size == 0 {
		return usize::MAX;
	}
	usize::try_from((max_buffer_size / (tile_dim * tile_dim * 4)).max(1)).unwrap_or(usize::MAX)
}

/// Prune already-done coords and pack the remaining translucent tiles into batches.
///
/// Sources are composited in ascending order, so a tile sits in the buffer from
/// the step of its first source to the step of its last: a closed interval.
/// The tiles are sorted by that interval and swept once. A batch takes the next
/// tile as long as the tiles in the buffer at that tile's first step, itself
/// included, stay within `max_tiles`, see [`tiles_in_buffer`].
///
/// That bound is the batch's peak, `max_tiles_in_memory`: the most intervals
/// that cover one point are those covering some interval's start, and taking
/// tiles in the order of their start changes the count only at the new start.
/// So the peak is checked exactly, in O(n log n) for n tiles, and tiles that
/// leave the buffer early make room for more, as tiles flush as soon as their
/// last source has been composited.
pub(super) fn prepare_batches(
	mut translucent_map: HashMap<TileCoord, Vec<usize>>,
	done: HashSet<TileCoord>,
	max_tiles: usize,
) -> Vec<TileBatch> {
	translucent_map.retain(|coord, _| !done.contains(coord));
	drop(done);

	if translucent_map.is_empty() {
		return vec![];
	}

	let total_tiles = translucent_map.len();

	let mut pool: Vec<(TileCoord, SourceIndices)> = translucent_map
		.into_iter()
		.map(|(c, s)| (c, SourceIndices::new(s)))
		.collect();
	// By interval, then by place, which keeps the output stable across runs and
	// the reads of one source in a batch close together.
	pool.sort_unstable_by_key(|(coord, sources)| {
		(
			sources.first_source(),
			sources.last_source(),
			coord.level,
			coord.y,
			coord.x,
		)
	});

	let mut batches: Vec<TileBatch> = Vec::new();
	let mut batch = TileBatch::new();
	// The last sources of the tiles in the buffer, the earliest on top.
	let mut leaving: BinaryHeap<Reverse<usize>> = BinaryHeap::new();

	for (coord, sources) in pool {
		let first = sources.first_source();
		// Tiles whose last source comes before this tile's first have been flushed.
		while leaving.peek().is_some_and(|Reverse(last)| *last < first) {
			leaving.pop();
		}
		if leaving.len() >= max_tiles {
			batches.push(std::mem::replace(&mut batch, TileBatch::new()));
			leaving.clear();
		}
		leaving.push(Reverse(sources.last_source()));
		batch.push(coord, sources);
	}
	batches.push(batch);

	let total_source_opens: usize = batches.iter().map(|b| b.sources().len()).sum();
	log::debug!(
		"partitioned {} tiles into {} batches ({} total source-opens)",
		total_tiles,
		batches.len(),
		total_source_opens
	);

	batches
}

#[cfg(test)]
mod tests {
	use super::*;

	fn tc(level: u8, x: u32, y: u32) -> TileCoord {
		TileCoord { level, x, y }
	}

	fn make_translucent_map(entries: &[(TileCoord, &[usize])]) -> HashMap<TileCoord, Vec<usize>> {
		entries.iter().map(|(c, s)| (*c, s.to_vec())).collect()
	}

	fn batch_of(entries: &[(TileCoord, &[usize])]) -> TileBatch {
		let mut batch = TileBatch::new();
		for (c, s) in entries {
			batch.push(*c, SourceIndices::new(s.to_vec()));
		}
		batch
	}

	// ─── TileBatch::max_tiles_in_memory ───

	#[test]
	fn max_tiles_in_memory_empty() {
		assert_eq!(TileBatch::new().max_tiles_in_memory(), 0);
	}

	#[test]
	fn max_tiles_in_memory_single_tile() {
		let batch = batch_of(&[(tc(0, 0, 0), &[0, 1, 2])]);
		assert_eq!(batch.max_tiles_in_memory(), 1);
	}

	#[test]
	fn max_tiles_in_memory_disjoint_sources() {
		// Three tiles with disjoint sources processed sequentially: each flushes
		// before the next one is loaded, so the peak is 1, not 3.
		let batch = batch_of(&[(tc(0, 0, 0), &[0]), (tc(0, 1, 0), &[1]), (tc(0, 2, 0), &[2])]);
		assert_eq!(batch.max_tiles_in_memory(), 1);
	}

	#[test]
	fn max_tiles_in_memory_overlapping_span() {
		// Both tiles span sources 0..=2, so both are alive for every step.
		let batch = batch_of(&[(tc(0, 0, 0), &[0, 2]), (tc(0, 1, 0), &[0, 2])]);
		assert_eq!(batch.max_tiles_in_memory(), 2);
	}

	#[test]
	fn max_tiles_in_memory_staggered_intervals() {
		// Timeline sources=[0,1,2,3]; tiles cover [0,1], [1,2], [2,3].
		// Peak is 2 at step 1 (tiles 0 and 1 overlapping) and step 2 (tiles 1 and 2).
		let batch = batch_of(&[(tc(0, 0, 0), &[0, 1]), (tc(0, 1, 0), &[1, 2]), (tc(0, 2, 0), &[2, 3])]);
		assert_eq!(batch.max_tiles_in_memory(), 2);
	}

	#[test]
	fn max_tiles_in_memory_sparse_source_indices() {
		// Actual source indices 0 and 100 are not positions — `max_tiles_in_memory`
		// uses their positions in the sorted source list.
		let batch = batch_of(&[(tc(0, 0, 0), &[0, 100]), (tc(0, 1, 0), &[50])]);
		// Timeline positions: {0, 50, 100} → positions (0, 2). Tile 0 spans 0..=2,
		// tile 1 at position 1. Peak at step 1 = 2.
		assert_eq!(batch.max_tiles_in_memory(), 2);
	}

	// ─── prepare_batches: packing density ───

	#[test]
	fn prepare_batches_packs_disjoint_tiles_densely() {
		// Ten tiles whose sources are all distinct — the old fixed-size packer would
		// produce `ceil(10 / batch_size)` batches. Because each tile flushes as its
		// sole source finishes, the new packer fits them all in a single batch.
		let entries: Vec<(TileCoord, &[usize])> = (0..10).map(|i| (tc(0, i, 0), &[0][..])).collect();
		// Give each tile its own source index.
		let map: HashMap<TileCoord, Vec<usize>> = entries.iter().enumerate().map(|(i, (c, _))| (*c, vec![i])).collect();

		// batch_size=2, but per-tile peak is 1 → all 10 fit in one batch.
		let max_buffer = 256 * 256 * 4 * 2;
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(max_buffer, 256));
		assert_eq!(batches.len(), 1, "disjoint tiles should pack into a single batch");
		assert_eq!(batches[0].len(), 10);
		assert_eq!(batches[0].max_tiles_in_memory(), 1);
	}

	#[test]
	fn prepare_batches_respects_peak_under_overlap() {
		// Five tiles all covering source 0 — peak must equal batch size.
		let map = make_translucent_map(&[
			(tc(0, 0, 0), &[0]),
			(tc(0, 1, 0), &[0]),
			(tc(0, 2, 0), &[0]),
			(tc(0, 3, 0), &[0]),
			(tc(0, 4, 0), &[0]),
		]);
		// batch_size=2 → expect peak ≤ 2 in every batch.
		let max_buffer = 256 * 256 * 4 * 2;
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(max_buffer, 256));
		let total: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total, 5);
		for batch in &batches {
			assert!(batch.max_tiles_in_memory() <= 2);
		}
	}

	#[test]
	fn prepare_batches_returns_none_when_empty() {
		let map = HashMap::new();
		let done = HashSet::new();
		assert!(prepare_batches(map, done, tiles_in_buffer(1_000_000, 256)).is_empty());
	}

	#[test]
	fn prepare_batches_returns_none_when_all_done() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0, 1]), (tc(1, 0, 0), &[1, 2])]);
		let done: HashSet<TileCoord> = [tc(0, 0, 0), tc(1, 0, 0)].into_iter().collect();
		assert!(prepare_batches(map, done, tiles_in_buffer(1_000_000, 256)).is_empty());
	}

	#[test]
	fn prepare_batches_prunes_done_coords() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[1]), (tc(2, 0, 0), &[2])]);
		let done: HashSet<TileCoord> = [tc(0, 0, 0)].into_iter().collect();
		let batches = prepare_batches(map, done, tiles_in_buffer(0, 256));
		let total_tiles: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total_tiles, 2);
	}

	#[test]
	fn prepare_batches_unlimited_buffer_single_batch() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[1]), (tc(2, 0, 0), &[2])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(0, 256));
		// max_buffer_size=0 means unlimited → single batch
		assert_eq!(batches.len(), 1);
		// Each tile has disjoint sources so the peak is 1: tiles flush as their sole source
		// finishes, even though the batch holds all 3.
		assert_eq!(batches[0].len(), 3);
	}

	#[test]
	fn prepare_batches_respects_buffer_size() {
		// tile_dim=256, so each tile = 256*256*4 = 262144 bytes
		// max_buffer_size=300000 → batch_size=1. Three tiles of one source are in
		// the buffer together, so each needs a batch of its own.
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[0]), (tc(1, 1, 0), &[0])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(300_000, 256));
		assert_eq!(batches.len(), 3);
		for batch in &batches {
			assert_eq!(batch.len(), 1);
		}
	}

	/// Tiles of different sources follow each other through the buffer, so a
	/// buffer of one tile takes them all in one batch.
	#[test]
	fn prepare_batches_fits_tiles_that_follow_each_other_into_one_tile() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[1]), (tc(1, 1, 0), &[2])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(300_000, 256));
		assert_eq!(batches.len(), 1);
		assert_eq!(batches[0].max_tiles_in_memory(), 1);
	}

	/// A batch ends at the tile that would overfill the buffer, and only there.
	#[test]
	fn prepare_batches_cuts_where_the_buffer_would_overflow() {
		let map = make_translucent_map(&[
			(tc(1, 0, 0), &[0, 2]),
			(tc(1, 1, 0), &[1, 3]),
			(tc(1, 0, 1), &[2, 4]),
			(tc(1, 1, 1), &[5]),
		]);
		// Room for two tiles: the third starts at source 2, where the first two
		// are still in the buffer. The fourth starts after the third has left.
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(256 * 256 * 4 * 2, 256));
		let coords: Vec<Vec<TileCoord>> = batches
			.iter()
			.map(|batch| batch.tiles().iter().map(|(coord, _)| *coord).collect())
			.collect();
		assert_eq!(coords, [vec![tc(1, 0, 0), tc(1, 1, 0)], vec![tc(1, 0, 1), tc(1, 1, 1)]]);
		for batch in &batches {
			assert!(batch.max_tiles_in_memory() <= 2);
		}
	}

	#[test]
	fn prepare_batches_preserves_source_indices() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0, 2]), (tc(1, 0, 0), &[1, 3])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(0, 256));
		let all_tiles: Vec<_> = batches.into_iter().flat_map(TileBatch::into_tiles).collect();
		assert_eq!(all_tiles.len(), 2);

		for (coord, sources) in &all_tiles {
			if *coord == tc(0, 0, 0) {
				assert_eq!(sources.as_slice(), [0, 2]);
			} else if *coord == tc(1, 0, 0) {
				assert_eq!(sources.as_slice(), [1, 3]);
			} else {
				panic!("unexpected coord: {coord:?}");
			}
		}
	}

	#[test]
	fn prepare_batches_all_tiles_present_after_batching() {
		let coords: Vec<TileCoord> = (0..20).map(|i| tc(0, i, 0)).collect();
		let mut map = HashMap::new();
		for (i, c) in coords.iter().enumerate() {
			map.insert(*c, vec![i % 3]);
		}
		// tile_dim=256, max_buffer_size=256*256*4*5 means peak memory ≤ 5 tiles.
		let max_buffer = 256 * 256 * 4 * 5;
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(max_buffer, 256));

		let total_tiles: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total_tiles, 20);

		for batch in &batches {
			let peak = batch.max_tiles_in_memory();
			assert!(peak <= 5, "batch peak is {peak}, expected <= 5");
		}
	}

	#[test]
	fn prepare_batches_single_tile() {
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(0, 256));
		assert_eq!(batches.len(), 1);
		assert_eq!(batches[0].len(), 1);
		assert_eq!(batches[0].tiles()[0].0, tc(0, 0, 0));
		assert_eq!(batches[0].tiles()[0].1.as_slice(), [0]);
	}

	#[test]
	fn prepare_batches_large_tile_dim() {
		// tile_dim=512, each tile = 512*512*4 = 1048576 bytes
		// max_buffer_size=2000000 → batch_size=1
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[0])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(2_000_000, 512));
		assert_eq!(batches.len(), 2);
	}

	#[test]
	fn prepare_batches_small_tile_dim() {
		// tile_dim=64, each tile = 64*64*4 = 16384 bytes
		// max_buffer_size=50000 → batch_size=3
		let map = make_translucent_map(&[
			(tc(0, 0, 0), &[0]),
			(tc(1, 0, 0), &[1]),
			(tc(2, 0, 0), &[2]),
			(tc(3, 0, 0), &[3]),
			(tc(3, 1, 0), &[3]),
			(tc(3, 2, 0), &[3]),
			(tc(3, 3, 0), &[3]),
		]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(50_000, 64));
		let total: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total, 7);
		for batch in &batches {
			assert!(batch.max_tiles_in_memory() <= 3);
		}
	}

	#[test]
	fn prepare_batches_partial_done_overlap() {
		// Some coords in done, some not
		let map = make_translucent_map(&[
			(tc(0, 0, 0), &[0]),
			(tc(0, 1, 0), &[0]),
			(tc(1, 0, 0), &[1]),
			(tc(1, 1, 0), &[1]),
		]);
		let done: HashSet<TileCoord> = [tc(0, 0, 0), tc(1, 1, 0)].into_iter().collect();
		let batches = prepare_batches(map, done, tiles_in_buffer(0, 256));
		let total: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total, 2);
	}

	#[test]
	fn prepare_batches_done_not_in_map_ignored() {
		// Done set has coords not in map — should not cause issues
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0])]);
		let done: HashSet<TileCoord> = [tc(5, 5, 5), tc(10, 10, 10)].into_iter().collect();
		let batches = prepare_batches(map, done, tiles_in_buffer(0, 256));
		assert_eq!(batches.len(), 1);
		assert_eq!(batches[0].len(), 1);
	}

	#[test]
	fn prepare_batches_many_sources_many_tiles() {
		// Larger scenario: 100 tiles across 10 sources
		let mut map = HashMap::new();
		for i in 0..100u32 {
			let sources = vec![(i % 10) as usize, ((i + 1) % 10) as usize];
			map.insert(tc(0, i, 0), sources);
		}
		// batch_size fits ~25 tiles
		let max_buffer = 256 * 256 * 4 * 25;
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(max_buffer, 256));

		let total: usize = batches.iter().map(TileBatch::len).sum();
		assert_eq!(total, 100);

		for batch in &batches {
			assert!(batch.max_tiles_in_memory() <= 25);
		}
	}

	#[test]
	fn prepare_batches_batch_size_equals_total() {
		// Exact boundary: batch_size == total_tiles
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(0, 1, 0), &[1]), (tc(0, 2, 0), &[2])]);
		// tile_dim=256, max_buffer_size = exactly 3 tiles
		let max_buffer = 256 * 256 * 4 * 3;
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(max_buffer, 256));
		assert_eq!(batches.len(), 1);
		assert_eq!(batches[0].len(), 3);
	}

	#[test]
	fn prepare_batches_sources_sorted_in_output() {
		// Source indices must be ascending for max_tiles_in_memory to work; `prepare_batches` sorts them.
		let map = make_translucent_map(&[(tc(0, 0, 0), &[3, 1, 2])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(0, 256));
		assert_eq!(batches[0].tiles()[0].1.as_slice(), [1, 2, 3]);
	}

	#[test]
	fn prepare_batches_max_buffer_one_byte() {
		// Absurdly small buffer → batch_size=1 (clamped to at least 1)
		let map = make_translucent_map(&[(tc(0, 0, 0), &[0]), (tc(1, 0, 0), &[0])]);
		let batches = prepare_batches(map, HashSet::new(), tiles_in_buffer(1, 256));
		// Both tiles are in the buffer together, so each gets its own batch
		assert_eq!(batches.len(), 2);
	}
}
