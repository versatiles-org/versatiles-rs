//! Extension trait for tile source traversal.
//!
//! This module provides [`TileSourceTraverseExt`], an extension trait that adds
//! traversal capabilities to any [`TileSource`] implementation.

use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
	time::Instant,
};

use anyhow::Result;
use futures::{StreamExt, future::BoxFuture, stream};
use versatiles_core::{TileBBox, TileCoord, TileStream};

use super::{
	ReadPlan, Traversal, TraversalTranslation, TraversalTranslationStep, progress_tracker::ProgressTracker,
	translate_traversals, translation_between,
};
use crate::{CacheType, Tile, TileSource, TileSourceMetadata, TilesRuntime, TraversalCache};

/// More tiles waiting in memory than this are worth a warning. At the 80 to
/// 125 kB measured for satellite and elevation tiles, they take about 10 GB.
const MAX_WAITING_TILES: u64 = 100_000;

/// Extension trait providing traversal with higher-rank trait bounds (HRTBs).
///
/// This trait is separate from [`TileSource`] to maintain object safety while
/// still supporting complex traversal scenarios that require HRTBs.
///
/// Automatically implemented for all types that implement [`TileSource`].
pub trait TileSourceTraverseExt: TileSource {
	/// Traverses all tiles according to a traversal plan, invoking a callback for each batch.
	///
	/// This method translates between the source's preferred traversal order and the desired
	/// write/consumption order, handling caching for `Push/Pop` phases as needed.
	///
	/// # Arguments
	///
	/// * `traversal_write` - Desired traversal order for consumption
	/// * `callback` - Async function called for each (bbox, stream) pair
	/// * `runtime` - Runtime configuration for caching and progress tracking
	fn traverse_all_tiles<'s, 'a, C>(
		&'s self,
		traversal_write: &'s Traversal,
		mut callback: C,
		runtime: TilesRuntime,
	) -> impl core::future::Future<Output = Result<()>> + Send + 'a
	where
		C: FnMut(TileBBox, TileStream<'a, Tile>) -> BoxFuture<'a, Result<()>> + Send + 'a,
		's: 'a,
	{
		async move {
			let phase = Instant::now();
			let tile_pyramid = self.tile_pyramid().await?;
			let traversal_read = choose_read_traversal(self.metadata(), traversal_write);
			let traversal_steps = translate_traversals(&tile_pyramid, traversal_read, traversal_write)?;
			log::trace!(
				"traverse: tile_pyramid + translate_traversals in {:.2}s ({} step(s))",
				phase.elapsed().as_secs_f32(),
				traversal_steps.len()
			);

			warn_if_many_tiles_wait(&traversal_steps, &runtime);

			use TraversalTranslationStep::{Pop, Push, Stream};

			// Use the bbox volume as the progress-bar maximum. The previous
			// implementation walked `tile_coord_stream` over the whole pyramid
			// up front — exact for sparse sources but over the network for
			// SFTP/HTTP backends it dominated startup (tens of seconds before
			// any tile was written). Block-index reads still happen during
			// streaming, where they overlap with the actual work and the
			// progress bar shows that progress to the user.
			let count: u64 = traversal_steps
				.iter()
				.filter_map(|step| match step {
					Push(bboxes_in, _) | Stream(bboxes_in, _) => Some(bboxes_in),
					Pop(_, _) => None,
				})
				.flatten()
				.map(TileBBox::count_tiles)
				.sum();
			log::trace!("traverse: estimated {count} tile(s) for progress");

			// Only the progress is kept here: if no source keeps the plan, its
			// memory is free again before the first tile is read.
			let read_progress = {
				let plan = ReadPlan::new(traversal_steps.iter().filter_map(|step| match step {
					Push(bboxes, _) | Stream(bboxes, _) => Some(bboxes.iter().copied()),
					Pop(_, _) => None,
				}));
				self.prepare(&plan).await?;
				plan.progress()
			};

			// Reads and writes are counted against this: a write box is padded to
			// the destination's block size, so it is clipped to the pyramid before
			// it is counted, as the read boxes are. Unclipped, the bar reached 100%
			// long before the end.
			let progress = runtime.create_progress("processing tiles", count);
			let tracker = Arc::new(ProgressTracker::new(progress));

			let cache = Arc::new(TraversalCache::<(TileCoord, Tile)>::new(runtime.cache_type())?);
			for step in traversal_steps {
				match step {
					Push(bboxes, index) => {
						log::trace!("Cache {bboxes:?} at index {index}");
						let limits = versatiles_core::ConcurrencyLimits::default();
						let read_operations = bboxes.iter().map(TileBBox::count_tiles).sum::<u64>();
						stream::iter(bboxes)
							.map(|bbox| {
								let tracker = tracker.clone();
								let c = cache.clone();
								async move {
									let tile_stream = self.tile_stream(bbox).await?.inspect(move |_, _| tracker.inc(1));
									buffer_encoded(&c, index, tile_stream).await
								}
							})
							.buffer_unordered(limits.io_bound) // I/O-bound: reading tiles from disk/network
							.collect::<Vec<_>>()
							.await
							.into_iter()
							.collect::<Result<Vec<_>>>()?;
						read_progress.finish_step();
						tracker.inc_read(read_operations);
					}
					Pop(index, bbox) => {
						log::trace!("Uncache {bbox:?} at index {index}");
						let inner = cache.take_stream(index, &runtime)?;
						let tracker2 = tracker.clone();
						let stream = TileStream::from_stream(inner).inspect(move |_, _| tracker2.inc(1));
						callback(bbox, stream).await?;
						tracker.inc_write(bbox.intersection_pyramid(&tile_pyramid).count_tiles());
					}
					Stream(bboxes, bbox) => {
						log::trace!("Stream {bbox:?}");
						let tracker2 = tracker.clone();
						let read_operations = bboxes.iter().map(TileBBox::count_tiles).sum::<u64>();
						// The sub-streams open lazily, inside the callback, so a
						// failure cannot be returned from there. The first one is
						// kept and returned once the callback is done, failing the
						// traversal as the buffered path above does.
						let failure: Arc<Mutex<Option<anyhow::Error>>> = Arc::default();
						let failure2 = failure.clone();
						let streams = stream::iter(bboxes).map(move |bbox| {
							let tracker = tracker2.clone();
							let failure = failure2.clone();
							async move {
								match self.tile_stream(bbox).await {
									Ok(stream) => stream.inspect(move |_, _| {
										tracker.inc(2);
									}),
									Err(error) => {
										failure
											.lock()
											.expect("poisoned mutex")
											.get_or_insert(error.context(format!("reading tiles in {bbox:?}")));
										TileStream::empty()
									}
								}
							}
						});
						callback(bbox, TileStream::from_streams(streams)).await?;
						if let Some(error) = failure.lock().expect("poisoned mutex").take() {
							return Err(error);
						}
						read_progress.finish_step();
						tracker.inc_read_write(read_operations, bbox.intersection_pyramid(&tile_pyramid).count_tiles());
					}
				}
			}

			tracker.finish();
			Ok(())
		}
	}
}

fn warn_if_many_tiles_wait(steps: &[TraversalTranslationStep], runtime: &TilesRuntime) {
	if let Some(warning) = waiting_warning(steps, runtime.cache_type()) {
		log::warn!("{warning}");
		runtime.events().warn(warning);
	}
}

/// The warning that too many tiles will wait in memory, if they will.
///
/// Nothing limits that memory, and a conversion can take days to run out of it.
fn waiting_warning(steps: &[TraversalTranslationStep], cache_type: &CacheType) -> Option<String> {
	let count = most_waiting_tiles(steps);
	(*cache_type == CacheType::InMemory && count > MAX_WAITING_TILES).then(|| {
		format!(
			"up to {count} tiles will wait in memory during this conversion, which can take many gigabytes. Use \
			 `--resume` or `--cache-dir` (in Node.js `resume` or `cacheDir`) to keep them on disk"
		)
	})
}

/// How many tiles wait at most for the rest of their block, if the source has
/// all of them.
fn most_waiting_tiles(steps: &[TraversalTranslationStep]) -> u64 {
	let mut waiting = HashMap::<usize, u64>::new();
	let (mut now, mut most) = (0u64, 0u64);
	for step in steps {
		match step {
			TraversalTranslationStep::Push(bboxes, index) => {
				let count = bboxes.iter().map(TileBBox::count_tiles).sum::<u64>();
				let entry = waiting.entry(*index).or_default();
				*entry = entry.saturating_add(count);
				now = now.saturating_add(count);
				most = most.max(now);
			}
			TraversalTranslationStep::Pop(index, _) => {
				now = now.saturating_sub(waiting.remove(index).unwrap_or(0));
			}
			TraversalTranslationStep::Stream(_, _) => {}
		}
	}
	most
}

/// Adds `tiles` to the entry `index` of `cache`, encoded.
///
/// Tiles wait there until a whole block of the destination is complete, up to
/// 256×256 of them per zoom level. An operation such as an overview delivers
/// them as pixels, which took gigabytes, in memory or on disk. The destination
/// encodes every tile as it is, so doing it here changes nothing but the time.
async fn buffer_encoded(
	cache: &TraversalCache<(TileCoord, Tile)>,
	index: usize,
	tiles: TileStream<'_, Tile>,
) -> Result<()> {
	// The cache takes tiles, not errors: the first error ends the stream, and
	// is returned once the cache is done with it.
	let mut failure = None;
	let encoded =
		tiles
			.map_parallel_try(|_coord, tile| tile.into_encoded())
			.inner
			.scan(&mut failure, |failure, (coord, tile)| {
				futures::future::ready(match tile {
					Ok(tile) => Some((coord, tile)),
					Err(error) => {
						**failure = Some(error);
						None
					}
				})
			});
	cache.append_stream(index, encoded).await?;
	failure.map_or(Ok(()), Err)
}

/// The order to read a source in, given what the destination requires.
///
/// A preference is honoured whenever it can feed the destination at all —
/// including by buffering, which is how a source handing out 16-tile blocks
/// depth-first feeds a writer that wants 256-tile blocks in any order.
///
/// When the destination insists on an order the preference cannot reach, the
/// source's own traversal is used instead. That is always allowed — a
/// preference never widens what a source can do — but it is worth saying out
/// loud, because a source states a preference precisely because every other
/// order makes it redo work.
fn choose_read_traversal<'a>(metadata: &'a TileSourceMetadata, write: &Traversal) -> &'a Traversal {
	let Some(preferred) = metadata.preferred_traversal() else {
		return metadata.traversal();
	};

	if translation_between(preferred, write) == TraversalTranslation::Impossible {
		log::warn!(
			"this source is built to be read {preferred:?}, but the destination requires {write:?}. It will be read \
			 in that order instead, which means rebuilding work it would otherwise have done once."
		);
		return metadata.traversal();
	}

	log::trace!("reading in the source's preferred order: {preferred:?}");
	preferred
}

// Blanket implementation: all TileSource implementors get traversal support
impl<T: TileSource + ?Sized> TileSourceTraverseExt for T {}

#[cfg(test)]
#[expect(
	clippy::too_many_arguments,
	reason = "rstest cases pass one argument per traversal parameter"
)]
mod tests {
	use std::sync::atomic::{AtomicU64, Ordering};

	use anyhow::Result;
	use async_trait::async_trait;
	use rstest::rstest;
	use versatiles_core::{Blob, TileCompression, TileFormat, TileJSON, TilePyramid};
	use versatiles_image::{DynamicImage, ImageBuffer, Rgba};

	use super::*;
	use crate::{SourceType, TileSourceMetadata, TilesRuntime, TraversalOrder};

	// -----------------------------------------------------------------
	// Choosing what order to read a source in.
	// -----------------------------------------------------------------

	fn metadata_preferring(preferred: Option<Traversal>, declared: Traversal) -> TileSourceMetadata {
		let mut metadata = TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, declared, None);
		if let Some(preferred) = preferred {
			metadata.set_preferred_traversal(preferred);
		}
		metadata
	}

	#[test]
	fn a_source_with_no_preference_is_read_the_way_it_declares() -> Result<()> {
		let declared = Traversal::new(TraversalOrder::AnyOrder, 1, 64)?;
		let metadata = metadata_preferring(None, declared.clone());

		let chosen = choose_read_traversal(&metadata, &Traversal::new(TraversalOrder::PMTiles, 1, 64)?);

		assert_eq!(chosen, &declared);
		Ok(())
	}

	/// A preference the destination can take directly is taken.
	#[test]
	fn a_reachable_preference_is_honoured() -> Result<()> {
		let preferred = Traversal::new(TraversalOrder::DepthFirst, 16, 16)?;
		let metadata = metadata_preferring(Some(preferred.clone()), Traversal::ANY);

		let chosen = choose_read_traversal(&metadata, &Traversal::ANY);

		assert_eq!(chosen, &preferred);
		Ok(())
	}

	/// Reachable *through buffering* still counts as reachable.
	///
	/// This is the case that matters in practice: an overview hands out 16-tile
	/// blocks depth-first and the `.versatiles` writer wants 256-tile blocks in
	/// any order. The two do not intersect directly — the sizes are disjoint —
	/// so a rule that only accepted a direct translation would throw the
	/// preference away on the single most common conversion there is.
	#[test]
	fn a_preference_reachable_only_by_buffering_is_still_honoured() -> Result<()> {
		let preferred = Traversal::new(TraversalOrder::DepthFirst, 16, 16)?;
		let metadata = metadata_preferring(Some(preferred.clone()), Traversal::ANY);
		let write = Traversal::new_any_size(256, 256)?;

		assert_eq!(
			translation_between(&preferred, &write),
			TraversalTranslation::Buffered,
			"the fixture should exercise the buffered path"
		);
		assert_eq!(choose_read_traversal(&metadata, &write), &preferred);
		Ok(())
	}

	/// A destination that insists on a different concrete order wins.
	///
	/// PMTiles needs Hilbert, which no preference can change; the source falls
	/// back to what it declared it can do, and pays for the reordering.
	#[test]
	fn an_unreachable_preference_gives_way_to_the_destination() -> Result<()> {
		let preferred = Traversal::new(TraversalOrder::DepthFirst, 16, 16)?;
		let metadata = metadata_preferring(Some(preferred.clone()), Traversal::ANY);
		let write = Traversal::new(TraversalOrder::PMTiles, 1, 64)?;

		assert_eq!(
			translation_between(&preferred, &write),
			TraversalTranslation::Impossible
		);
		assert_eq!(
			choose_read_traversal(&metadata, &write),
			&Traversal::ANY,
			"the declared traversal should be used when the preference cannot be met"
		);
		Ok(())
	}

	/// Read depth-first, the blocks of all zoom levels wait at the same time.
	/// Only then, and only if they are kept in memory, there is a warning.
	#[rstest]
	#[case::few_tiles(TraversalOrder::DepthFirst, 8, CacheType::InMemory, false)]
	#[case::many_tiles(TraversalOrder::DepthFirst, 10, CacheType::InMemory, true)]
	#[case::on_disk(TraversalOrder::DepthFirst, 10, CacheType::Disk("cache".into()), false)]
	#[case::no_waiting(TraversalOrder::AnyOrder, 10, CacheType::InMemory, false)]
	fn many_waiting_tiles_give_a_warning(
		#[case] order: TraversalOrder,
		#[case] max_level: u8,
		#[case] cache_type: CacheType,
		#[case] expected: bool,
	) -> Result<()> {
		let read = match order {
			TraversalOrder::DepthFirst => Traversal::new(order, 16, 16)?,
			_ => Traversal::ANY,
		};
		let steps = translate_traversals(
			&TilePyramid::new_full_up_to(max_level),
			&read,
			&Traversal::new_any_size(256, 256)?,
		)?;
		assert_eq!(waiting_warning(&steps, &cache_type).is_some(), expected);
		Ok(())
	}

	#[test]
	fn finished_blocks_do_not_count_as_waiting() -> Result<()> {
		use TraversalTranslationStep::{Pop, Push, Stream};
		let bbox = |size: u32| TileBBox::from_min_and_max(8, 0, 0, size - 1, size - 1);
		let steps = [
			Push(vec![bbox(2)?, bbox(4)?], 0),
			Push(vec![bbox(3)?], 1),
			Pop(0, bbox(4)?),
			Stream(vec![bbox(16)?], bbox(16)?),
			Push(vec![bbox(4)?], 2),
		];
		assert_eq!(most_waiting_tiles(&steps), 29);
		Ok(())
	}

	/// Test reader that produces tiles with predictable content.
	#[derive(Debug)]
	struct TestReader {
		metadata: TileSourceMetadata,
		tilejson: TileJSON,
		/// Optional delay in milliseconds before returning each tile.
		tile_delay_micros: u64,
		tile_pyramid: TilePyramid,
		/// Whether `tile_stream` fails.
		failing_streams: bool,
	}

	impl TestReader {
		fn new(traversal: Traversal, max_level: u8) -> Self {
			TestReader {
				metadata: TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, traversal, None),
				tile_pyramid: TilePyramid::new_full_up_to(max_level),
				tilejson: TileJSON::default(),
				tile_delay_micros: 0,
				failing_streams: false,
			}
		}

		fn with_level_range(traversal: Traversal, min_level: u8, max_level: u8) -> Self {
			use versatiles_core::GeoBBox;
			// Use full world bbox to get all tiles at each zoom level
			let bbox = GeoBBox::new(-180.0, -85.05, 180.0, 85.05).unwrap();
			TestReader {
				metadata: TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, traversal, None),
				tile_pyramid: TilePyramid::from_geo_bbox(min_level, max_level, &bbox).unwrap(),
				tilejson: TileJSON::default(),
				tile_delay_micros: 0,
				failing_streams: false,
			}
		}
	}

	async fn sleep_micros(micros: u64) {
		tokio::time::sleep(std::time::Duration::from_micros(micros)).await;
	}

	#[async_trait]
	impl TileSource for TestReader {
		fn source_type(&self) -> Arc<SourceType> {
			SourceType::new_container("test", "test://")
		}

		fn metadata(&self) -> &TileSourceMetadata {
			&self.metadata
		}

		fn tilejson(&self) -> &TileJSON {
			&self.tilejson
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			log::trace!("test_reader::tile_stream {bbox:?}");
			anyhow::ensure!(!self.failing_streams, "the disk is on fire");
			let compression = *self.metadata.tile_compression();
			let format = *self.metadata.tile_format();
			let delay_micros = self.tile_delay_micros;

			if delay_micros > 0 {
				// Use async stream with delay
				Ok(TileStream::from_bbox_async_parallel(bbox, move |coord| async move {
					sleep_micros(delay_micros).await;
					let data = format!("tile:{},{},{}", coord.level, coord.x, coord.y);
					Some((coord, Tile::from_blob(Blob::from(data), compression, format)))
				}))
			} else {
				// Fast path without delay
				Ok(TileStream::from_iter_coord(bbox.into_iter_coords(), move |coord| {
					let data = format!("tile:{},{},{}", coord.level, coord.x, coord.y);
					Some(Tile::from_blob(Blob::from(data), compression, format))
				}))
			}
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			log::trace!("test_reader::tile_coord_stream {bbox:?}");
			Ok(TileStream::from_iter_coord(bbox.into_iter_coords(), |_coord| Some(())))
		}

		async fn tile_pyramid(&self) -> Result<Arc<TilePyramid>> {
			Ok(Arc::new(self.tile_pyramid.clone()))
		}
	}

	#[tokio::test]
	async fn test_traverse_streaming_mode() -> Result<()> {
		// When source and write traversals are both ANY, tiles are streamed directly
		let reader = TestReader::new(Traversal::ANY, 2);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Level 0: 1, Level 1: 4, Level 2: 16 = 21 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 21);
		Ok(())
	}

	/// The progress total counts the read boxes; the writes are counted
	/// against it too. A write box is padded to the destination's block size,
	/// so unclipped it counted tiles outside the pyramid and the bar reached
	/// 100% early. Clipped, the writes add up to exactly the reads.
	#[test]
	fn clipped_write_boxes_count_what_the_reads_count() -> Result<()> {
		use TraversalTranslationStep::{Pop, Push, Stream};
		use versatiles_core::GeoBBox;

		let pyramid = TilePyramid::from_geo_bbox(3, 9, &GeoBBox::new(13.0, 52.0, 14.0, 53.0)?)?;
		let read = Traversal::new(TraversalOrder::DepthFirst, 1, 16)?;
		let write = Traversal::new_any_size(256, 256)?;
		let steps = translate_traversals(&pyramid, &read, &write)?;

		let (mut reads, mut writes, mut padded) = (0, 0, 0);
		for step in &steps {
			match step {
				Push(bboxes, _) => reads += bboxes.iter().map(TileBBox::count_tiles).sum::<u64>(),
				Pop(_, bbox) => {
					writes += bbox.intersection_pyramid(&pyramid).count_tiles();
					padded += bbox.count_tiles();
				}
				Stream(bboxes, bbox) => {
					reads += bboxes.iter().map(TileBBox::count_tiles).sum::<u64>();
					writes += bbox.intersection_pyramid(&pyramid).count_tiles();
					padded += bbox.count_tiles();
				}
			}
		}
		assert!(padded > reads, "the fixture should pad its write boxes");
		assert_eq!(writes, reads);
		Ok(())
	}

	/// The direct (streaming) path used to `unwrap()` a failing `tile_stream`,
	/// panicking where the buffered path returns the error.
	#[tokio::test]
	async fn a_failing_tile_stream_fails_the_streaming_traversal() {
		let mut reader = TestReader::new(Traversal::ANY, 2);
		reader.failing_streams = true;
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let error = reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|_bbox, stream| {
					Box::pin(async move {
						stream.to_vec().await;
						Ok(())
					})
				},
				runtime,
			)
			.await
			.unwrap_err();
		assert!(format!("{error:#}").contains("the disk is on fire"), "{error:#}");
	}

	#[tokio::test]
	async fn test_traverse_with_reordering() -> Result<()> {
		// DepthFirst source traversal to AnyOrder write traversal
		// This tests the traversal translation without needing caching
		let source_traversal = Traversal::new(super::super::TraversalOrder::DepthFirst, 1, 256)?;
		let write_traversal = Traversal::new(super::super::TraversalOrder::AnyOrder, 1, 256)?;

		let reader = TestReader::new(source_traversal, 2);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Levels 0-2: 1 + 4 + 16 = 21 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 21);
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_with_disk_cache() -> Result<()> {
		// Test traversal with disk-backed cache
		let source_traversal = Traversal::new(super::super::TraversalOrder::DepthFirst, 1, 256)?;
		let write_traversal = Traversal::new(super::super::TraversalOrder::AnyOrder, 1, 256)?;

		let reader = TestReader::new(source_traversal, 2);
		let temp_dir = tempfile::TempDir::new()?;
		let runtime = TilesRuntime::builder().with_disk_cache(temp_dir.path()).build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Levels 0-2: 1 + 4 + 16 = 21 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 21);
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_verifies_tile_content() -> Result<()> {
		let reader = TestReader::new(Traversal::ANY, 1);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let received_coords = Arc::new(std::sync::Mutex::new(Vec::new()));
		let coords_clone = received_coords.clone();

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|_bbox, stream| {
					let coords = coords_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						for (coord, tile) in tiles {
							// Verify tile data contains expected coord
							let blob = tile.into_blob(&TileCompression::Uncompressed)?;
							let data = String::from_utf8_lossy(blob.as_slice());
							let expected = format!("tile:{},{},{}", coord.level, coord.x, coord.y);
							assert_eq!(data, expected);
							coords.lock().unwrap().push(coord);
						}
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		let coords = received_coords.lock().unwrap();
		assert_eq!(coords.len(), 5); // 1 + 4 tiles
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_empty_pyramid() -> Result<()> {
		// Test with a very restricted pyramid (level 0 only, single tile)
		let reader = TestReader::new(Traversal::ANY, 0);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		assert_eq!(tile_count.load(Ordering::SeqCst), 1);
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_callback_receives_correct_bbox() -> Result<()> {
		let reader = TestReader::new(Traversal::ANY, 1);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let bboxes_received = Arc::new(std::sync::Mutex::new(Vec::new()));
		let bboxes_clone = bboxes_received.clone();

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|bbox, stream| {
					let bboxes = bboxes_clone.clone();
					Box::pin(async move {
						bboxes.lock().unwrap().push(bbox);
						stream.drain_and_count().await;
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		let bboxes = bboxes_received.lock().unwrap();
		// Should have received bboxes for levels 0 and 1
		assert!(!bboxes.is_empty());
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_push_pop_caching_path() -> Result<()> {
		// This test exercises the Push/Pop caching path by using:
		// - Read traversal: DepthFirst with small max_size (8)
		// - Write traversal: AnyOrder with larger min_size (16)
		// This forces tiles to be cached (Push) and then retrieved (Pop)
		let source_traversal = Traversal::new(TraversalOrder::DepthFirst, 1, 8)?;
		let write_traversal = Traversal::new(TraversalOrder::AnyOrder, 16, 16)?;

		// Use zoom levels 4-6 (need at least level 4 for 16x16 bboxes)
		let reader = TestReader::with_level_range(source_traversal, 4, 6);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Levels 4-6: 256 + 1024 + 4096 = 5376 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 5376);
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_push_pop_with_disk_cache() -> Result<()> {
		// Test Push/Pop path with disk-backed cache
		let source_traversal = Traversal::new(TraversalOrder::DepthFirst, 1, 8)?;
		let write_traversal = Traversal::new(TraversalOrder::AnyOrder, 16, 16)?;

		// Use zoom levels 4-5 (need at least level 4 for 16x16 bboxes)
		let reader = TestReader::with_level_range(source_traversal, 4, 5);
		let temp_dir = tempfile::TempDir::new()?;
		let runtime = TilesRuntime::builder().with_disk_cache(temp_dir.path()).build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Levels 4-5: 256 + 1024 = 1280 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 1280);
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_push_pop_verifies_tile_content() -> Result<()> {
		// Verify tiles retain correct content through Push/Pop caching
		let source_traversal = Traversal::new(TraversalOrder::DepthFirst, 1, 8)?;
		let write_traversal = Traversal::new(TraversalOrder::AnyOrder, 16, 16)?;

		// Use zoom levels 4-5 (need at least level 4 for 16x16 bboxes)
		let reader = TestReader::with_level_range(source_traversal, 4, 5);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let received_coords = Arc::new(std::sync::Mutex::new(Vec::new()));
		let coords_clone = received_coords.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let coords = coords_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						for (coord, tile) in tiles {
							// Verify tile data contains expected coord after caching
							let blob = tile.into_blob(&TileCompression::Uncompressed)?;
							let data = String::from_utf8_lossy(blob.as_slice());
							let expected = format!("tile:{},{},{}", coord.level, coord.x, coord.y);
							assert_eq!(data, expected, "Tile content mismatch after cache");
							coords.lock().unwrap().push(coord);
						}
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		let coords = received_coords.lock().unwrap();
		// Levels 4-5: 256 + 1024 = 1280 tiles
		assert_eq!(coords.len(), 1280);
		Ok(())
	}

	/// A source of tiles that are not encoded yet, as an overview delivers them.
	#[derive(Debug)]
	struct ImageReader {
		metadata: TileSourceMetadata,
		tilejson: TileJSON,
		alpha: u8,
	}

	impl ImageReader {
		fn new(format: TileFormat, alpha: u8) -> Result<Self> {
			let traversal = Traversal::new(TraversalOrder::DepthFirst, 1, 8)?;
			// Read depth-first, the four blocks of level 4 come between those of
			// level 5, so they have to wait for each other. Those of level 5
			// arrive together and are passed on without the buffer.
			let mut pyramid = TilePyramid::new_full_up_to(5);
			pyramid.set_level_min(4);
			Ok(Self {
				metadata: TileSourceMetadata::new(format, TileCompression::Uncompressed, traversal, Some(pyramid)),
				tilejson: TileJSON::default(),
				alpha,
			})
		}

		/// A tile with enough texture for a lossy encoder to lose some of it.
		/// Every second one is to be encoded without loss, as heights are.
		fn image_tile(coord: TileCoord, format: TileFormat, alpha: u8) -> Tile {
			let image = ImageBuffer::from_fn(16, 16, |x, y| {
				let value = |factor: u32| u8::try_from((x * factor + y * 7 + coord.x * 11 + coord.y * 13) % 256).unwrap();
				Rgba([value(31), value(57), value(91), alpha])
			});
			let mut tile = Tile::from_image(DynamicImage::ImageRgba8(image), format).unwrap();
			tile.set_format_quality(coord.x.is_multiple_of(2).then_some(100));
			tile
		}
	}

	#[async_trait]
	impl TileSource for ImageReader {
		fn source_type(&self) -> Arc<SourceType> {
			SourceType::new_container("test", "test://")
		}

		fn metadata(&self) -> &TileSourceMetadata {
			&self.metadata
		}

		fn tilejson(&self) -> &TileJSON {
			&self.tilejson
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			let (format, alpha) = (*self.metadata.tile_format(), self.alpha);
			let tiles = bbox.iter_coords().map(|c| (c, Self::image_tile(c, format, alpha)));
			Ok(TileStream::from_vec(tiles.collect()))
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			Ok(TileStream::from_vec(bbox.iter_coords().map(|c| (c, ())).collect()))
		}
	}

	/// Tiles wait for their block encoded. As pixels, those of one 256×256
	/// block of an overview took gigabytes, in memory or on disk.
	///
	/// Encoding them earlier must not change them: the bytes are the ones the
	/// writer would have got by encoding the tile itself.
	#[rstest]
	#[case::in_memory(false)]
	#[case::on_disk(true)]
	#[tokio::test]
	async fn tiles_are_buffered_encoded_and_unchanged(#[case] on_disk: bool) -> Result<()> {
		let temp_dir = tempfile::TempDir::new()?;
		let runtime = if on_disk {
			TilesRuntime::builder().with_disk_cache(temp_dir.path()).build()
		} else {
			TilesRuntime::builder().with_memory_cache().build()
		};

		let count = Arc::new(AtomicU64::new(0));
		let counter = count.clone();
		ImageReader::new(TileFormat::WEBP, 200)?
			.traverse_all_tiles(
				&Traversal::new(TraversalOrder::AnyOrder, 16, 16)?,
				|_bbox, stream| {
					let count = counter.clone();
					Box::pin(async move {
						for (coord, tile) in stream.to_vec().await {
							if coord.level == 4 {
								assert!(
									tile.has_blob() && !tile.has_content(),
									"{coord:?} was buffered as pixels"
								);
							}
							let expected = ImageReader::image_tile(coord, TileFormat::WEBP, 200);
							assert_eq!(
								tile.into_blob(&TileCompression::Uncompressed)?,
								expected.into_blob(&TileCompression::Uncompressed)?,
								"{coord:?} was changed"
							);
							count.fetch_add(1, Ordering::SeqCst);
						}
						Ok(())
					})
				},
				runtime,
			)
			.await?;
		assert_eq!(count.load(Ordering::SeqCst), 256 + 1024);
		Ok(())
	}

	/// A tile that cannot be encoded fails the traversal, with the reason.
	#[tokio::test]
	async fn a_tile_that_cannot_be_encoded_for_the_buffer_is_an_error() -> Result<()> {
		let result = ImageReader::new(TileFormat::JPG, 200)?
			.traverse_all_tiles(
				&Traversal::new(TraversalOrder::AnyOrder, 16, 16)?,
				|_bbox, stream| {
					Box::pin(async move {
						stream.to_vec().await;
						Ok(())
					})
				},
				TilesRuntime::new_silent(),
			)
			.await;
		let error = format!("{:#}", result.expect_err("a translucent tile is no JPEG"));
		assert!(error.contains("encoding 16x16 Rgba8 as JPG"), "{error}");
		Ok(())
	}

	#[tokio::test]
	async fn test_traverse_pmtiles_order_to_any() -> Result<()> {
		// Test PMTiles traversal order with Push/Pop
		let source_traversal = Traversal::new(TraversalOrder::PMTiles, 1, 8)?;
		let write_traversal = Traversal::new(TraversalOrder::AnyOrder, 16, 16)?;

		// Use zoom levels 4-5 (need at least level 4 for 16x16 bboxes)
		let reader = TestReader::with_level_range(source_traversal, 4, 5);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let tile_count = Arc::new(AtomicU64::new(0));
		let count_clone = tile_count.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|_bbox, stream| {
					let count = count_clone.clone();
					Box::pin(async move {
						let tiles = stream.to_vec().await;
						count.fetch_add(tiles.len() as u64, Ordering::SeqCst);
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		// Levels 4-5: 256 + 1024 = 1280 tiles
		assert_eq!(tile_count.load(Ordering::SeqCst), 1280);
		Ok(())
	}

	/// Test that verifies the callback receives bboxes in the correct write traversal order.
	/// Uses rstest to test multiple combinations of source and write traversal orders.
	///
	/// Note: Only compatible traversal combinations are tested. Converting between
	/// incompatible orders (e.g., DepthFirst to PMTiles) is not supported by the
	/// traversal translation system.
	#[rstest]
	#[case::any_to_depthfirst(TraversalOrder::AnyOrder, 1, 256, TraversalOrder::DepthFirst, 1, 256, 2)]
	#[case::any_to_pmtiles(TraversalOrder::AnyOrder, 1, 256, TraversalOrder::PMTiles, 1, 256, 2)]
	#[case::depthfirst_to_depthfirst(TraversalOrder::DepthFirst, 1, 256, TraversalOrder::DepthFirst, 1, 256, 3)]
	#[case::pmtiles_to_pmtiles(TraversalOrder::PMTiles, 1, 256, TraversalOrder::PMTiles, 1, 256, 3)]
	#[case::depthfirst_to_any(TraversalOrder::DepthFirst, 1, 64, TraversalOrder::AnyOrder, 1, 64, 3)]
	#[case::pmtiles_to_any(TraversalOrder::PMTiles, 1, 64, TraversalOrder::AnyOrder, 1, 64, 3)]
	#[tokio::test]
	async fn test_traverse_order_verification(
		#[case] source_order: TraversalOrder,
		#[case] source_min_size: u32,
		#[case] source_max_size: u32,
		#[case] write_order: TraversalOrder,
		#[case] write_min_size: u32,
		#[case] write_max_size: u32,
		#[case] max_level: u8,
	) -> Result<()> {
		let source_traversal = Traversal::new(source_order, source_min_size, source_max_size)?;
		let write_traversal = Traversal::new(write_order, write_min_size, write_max_size)?;

		let reader = TestReader::new(source_traversal, max_level);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let bboxes_received = Arc::new(std::sync::Mutex::new(Vec::new()));
		let bboxes_clone = bboxes_received.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|bbox, stream| {
					let bboxes = bboxes_clone.clone();
					Box::pin(async move {
						bboxes.lock().unwrap().push(bbox);
						stream.drain_and_count().await;
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		let bboxes = bboxes_received.lock().unwrap();

		// Verify we received some bboxes
		assert!(!bboxes.is_empty(), "Should receive at least one bbox");

		// Verify the order matches the write traversal order
		let write_size = write_traversal.max_size()?;
		assert!(
			write_order.verify_order(&bboxes, write_size),
			"Bboxes should be in {write_order:?} order, but received: {:?}",
			bboxes.iter().take(10).collect::<Vec<_>>()
		);

		Ok(())
	}

	/// Test order verification with Push/Pop caching path
	/// When read max_size < write min_size, the Push/Pop path is used
	#[rstest]
	#[case::depthfirst_cached_to_any(TraversalOrder::DepthFirst, 1, 8, TraversalOrder::AnyOrder, 16, 16, 4, 5)]
	#[case::pmtiles_cached_to_any(TraversalOrder::PMTiles, 1, 8, TraversalOrder::AnyOrder, 16, 16, 4, 5)]
	#[tokio::test]
	async fn test_traverse_order_with_push_pop_caching(
		#[case] source_order: TraversalOrder,
		#[case] source_min_size: u32,
		#[case] source_max_size: u32,
		#[case] write_order: TraversalOrder,
		#[case] write_min_size: u32,
		#[case] write_max_size: u32,
		#[case] min_level: u8,
		#[case] max_level: u8,
	) -> Result<()> {
		let source_traversal = Traversal::new(source_order, source_min_size, source_max_size)?;
		let write_traversal = Traversal::new(write_order, write_min_size, write_max_size)?;

		// Use level range to ensure write bbox sizes fit
		let reader = TestReader::with_level_range(source_traversal, min_level, max_level);
		let runtime = TilesRuntime::builder().with_memory_cache().build();

		let bboxes_received = Arc::new(std::sync::Mutex::new(Vec::new()));
		let bboxes_clone = bboxes_received.clone();

		reader
			.traverse_all_tiles(
				&write_traversal,
				|bbox, stream| {
					let bboxes = bboxes_clone.clone();
					Box::pin(async move {
						bboxes.lock().unwrap().push(bbox);
						stream.drain_and_count().await;
						Ok(())
					})
				},
				runtime,
			)
			.await?;

		let bboxes = bboxes_received.lock().unwrap();

		// Verify we received some bboxes
		assert!(!bboxes.is_empty(), "Should receive at least one bbox");

		// For AnyOrder write traversal, any order is valid
		// For other orders, verify the specific order
		if write_order != TraversalOrder::AnyOrder {
			let write_size = write_traversal.max_size()?;
			assert!(
				write_order.verify_order(&bboxes, write_size),
				"Bboxes should be in {write_order:?} order with Push/Pop caching"
			);
		}

		Ok(())
	}
}
