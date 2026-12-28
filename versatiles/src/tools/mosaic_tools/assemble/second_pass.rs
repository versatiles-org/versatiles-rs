//! Second pass: composite the translucent tiles, encode and write them.
//!
//! Only tiles at the same coordinate depend on each other. So the sources are
//! read as one stream, in order and several ahead, and every coordinate is
//! composited and encoded on its own as soon as its tiles have arrived. Small
//! sources, of which each has only a few translucent tiles, keep all cores busy
//! that way.
//!
//! What waits in memory is bounded in three ways:
//! - Coordinates between their first tile and the written result, which may each
//!   hold a decoded tile: as many as fit into `--max-buffer-size`.
//! - Tiles that were read ahead, undecoded: [`ConcurrencyLimits::io_bound`].
//! - Tiles that wait for others at their coordinate to be composited, undecoded:
//!   [`ConcurrencyLimits::cpu_bound`].

use std::{collections::HashMap, pin::pin, sync::Arc};

use anyhow::{Context, Result};
use futures::{Stream, StreamExt, TryStreamExt, stream};
use tokio::task::{JoinSet, spawn, spawn_blocking};
use versatiles_container::{Tile, TileSink, TilesRuntime};
use versatiles_core::{Blob, ConcurrencyLimits, TileCoord};

use super::{
	AssembleConfig,
	pipeline::TileBatch,
	tiles::{composite_two_tiles, encode_tile},
};

/// How many sources are opened ahead. Opening one takes longer than reading a
/// tile, and a small source has only a few.
const SOURCES_AHEAD: usize = 8;

/// What the second pass read at a coordinate from one of its sources.
struct ReadTile {
	coord: TileCoord,
	/// How many sources are read at `coord`.
	sources: usize,
	/// `None` if the source has no such tile after all.
	tile: Option<Tile>,
	/// Whether this is the last tile of its source in the batch.
	ends_source: bool,
}

/// A coordinate between its first tile and the written result.
struct Pending {
	/// The tiles that are not composited yet, in the order of their sources.
	tiles: Vec<Tile>,
	/// How many sources are still to be read here.
	to_come: usize,
	/// Whether a task is compositing the tiles that came before `tiles`.
	busy: bool,
}

/// How a task ended.
enum Done {
	/// More tiles are to come at this coordinate, or came in the meantime.
	Composited(TileCoord, Tile),
	Written(TileCoord),
}

/// Composites the tiles of `batches`, encodes them and writes them to `sink`.
///
/// `max_pending` is the limit the batches were packed for.
pub(super) async fn composite_batches(
	batches: &[TileBatch],
	max_pending: usize,
	paths: &[String],
	config: &AssembleConfig,
	sink: &Arc<Box<dyn TileSink>>,
	runtime: &TilesRuntime,
) -> Result<()> {
	let source_reads: u64 = batches.iter().map(|batch| batch.sources().len() as u64).sum();
	let progress = runtime.create_progress("pass 2/2: compositing tiles", source_reads);

	let limits = ConcurrencyLimits::default();
	let reads = read_tiles(batches, paths, runtime, limits.io_bound);
	let mut compositor = Compositor::new(config, sink, max_pending, limits.cpu_bound);
	let result = compositor.run(reads, || progress.inc(1)).await;
	// After an error, nothing may be written any more once this returns.
	compositor.tasks.shutdown().await;
	result?;

	log::debug!("at most {} tiles were in memory at once", compositor.most_pending);
	progress.finish();
	Ok(())
}

/// Reads the tiles of `batches`, one source after the other.
///
/// Sources are opened and tiles are read ahead, but the order stays: tiles at
/// one coordinate come in the order of their sources.
fn read_tiles<'a>(
	batches: &'a [TileBatch],
	paths: &'a [String],
	runtime: &'a TilesRuntime,
	concurrency: usize,
) -> impl Stream<Item = Result<ReadTile>> + 'a {
	stream::iter(batches.iter().flat_map(TileBatch::reads_by_source))
		.map(move |(source, coords)| {
			let path = paths[source].clone();
			let runtime = runtime.clone();
			// Spawned, as the header and the index are decompressed here.
			let reader = spawn(async move { runtime.reader_from_str(&path).await });
			async move {
				let reader = reader.await.context("the task opening a container panicked")?;
				let reader = reader.with_context(|| format!("Failed to open container: {}", paths[source]))?;
				anyhow::Ok((reader, source, coords))
			}
		})
		.buffered(SOURCES_AHEAD)
		.map_ok(move |(reader, source, coords)| {
			let count = coords.len();
			stream::iter(coords.into_iter().enumerate().map(move |(index, (coord, sources))| {
				let reader = Arc::clone(&reader);
				anyhow::Ok(async move {
					let tile = spawn(async move { reader.tile(&coord).await })
						.await
						.context("the task reading a tile panicked")?
						.with_context(|| format!("Failed to read tile {coord:?} from {}", paths[source]))?;
					Ok(ReadTile {
						coord,
						sources,
						tile,
						ends_source: index + 1 == count,
					})
				})
			}))
		})
		.try_flatten()
		.try_buffered(concurrency)
}

/// Hands the tiles that were read to tasks that composite, encode and write them.
struct Compositor {
	config: Arc<AssembleConfig>,
	sink: Arc<Box<dyn TileSink>>,
	/// How many coordinates may be pending at once.
	max_pending: usize,
	/// How many tasks run at once, and how many tiles may wait for them.
	concurrency: usize,
	pending: HashMap<TileCoord, Pending>,
	/// How many tiles wait at coordinates that are busy.
	queued: usize,
	tasks: JoinSet<Result<Done>>,
	most_pending: usize,
}

impl Compositor {
	fn new(config: &AssembleConfig, sink: &Arc<Box<dyn TileSink>>, max_pending: usize, concurrency: usize) -> Self {
		Self {
			config: Arc::new(config.clone()),
			sink: Arc::clone(sink),
			max_pending,
			concurrency,
			pending: HashMap::new(),
			queued: 0,
			tasks: JoinSet::new(),
			most_pending: 0,
		}
	}

	async fn run(&mut self, reads: impl Stream<Item = Result<ReadTile>>, source_done: impl Fn()) -> Result<()> {
		let mut reads = pin!(reads.fuse());
		// A tile that was read, but whose coordinate has no room yet.
		let mut held: Option<ReadTile> = None;
		loop {
			// Room is certain to come: the batches are packed so that, at any
			// source, those coordinates fit that it lies between the first and the
			// last source of. All others have their tiles, and end without
			// another read. Going on without a task to wait for is only a
			// safeguard, as a limit that is exceeded beats a run that hangs.
			if let Some(read) = held.take_if(|read| self.has_room_for(read) || self.tasks.is_empty()) {
				self.add(read);
			}
			tokio::select! {
				biased;
				Some(done) = self.tasks.join_next(), if !self.tasks.is_empty() => {
					self.finish(done.context("the task compositing a tile panicked")??);
				}
				Some(read) = reads.next(), if held.is_none() && self.can_take_more() => {
					let read = read?;
					if read.ends_source {
						source_done();
					}
					held = Some(read);
				}
				else => return Ok(()),
			}
		}
	}

	fn has_room_for(&self, read: &ReadTile) -> bool {
		self.pending.len() < self.max_pending || self.pending.contains_key(&read.coord)
	}

	fn can_take_more(&self) -> bool {
		self.tasks.len() < self.concurrency && self.queued < self.concurrency
	}

	/// Takes a tile that was read.
	fn add(&mut self, read: ReadTile) {
		let pending = self.pending.entry(read.coord).or_insert_with(|| Pending {
			tiles: Vec::new(),
			to_come: read.sources,
			busy: false,
		});
		pending.to_come -= 1;
		if let Some(tile) = read.tile {
			pending.tiles.push(tile);
			self.queued += usize::from(pending.busy);
		}
		self.most_pending = self.most_pending.max(self.pending.len());
		self.work_on(read.coord);
	}

	/// Takes the result of a task.
	fn finish(&mut self, done: Done) {
		match done {
			Done::Written(coord) => {
				self.pending.remove(&coord);
			}
			Done::Composited(coord, tile) => {
				let pending = self.pending.get_mut(&coord).expect("a busy coordinate is pending");
				self.queued -= pending.tiles.len();
				pending.busy = false;
				pending.tiles.insert(0, tile);
				self.work_on(coord);
			}
		}
	}

	/// Starts a task for `coord`, if there is something to do for it now.
	fn work_on(&mut self, coord: TileCoord) {
		let pending = self.pending.get_mut(&coord).expect("the coordinate is pending");
		let is_complete = pending.to_come == 0;
		if pending.busy || (pending.tiles.len() < 2 && !is_complete) {
			return;
		}
		if pending.tiles.is_empty() {
			self.pending.remove(&coord);
			return;
		}
		pending.busy = true;
		let tiles = std::mem::take(&mut pending.tiles);
		let (config, sink) = (Arc::clone(&self.config), Arc::clone(&self.sink));
		self.tasks.spawn(async move {
			let result = spawn_blocking(move || composite(coord, tiles, is_complete, &config)).await;
			match result.context("compositing a tile panicked")?? {
				Composite::Tile(tile) => Ok(Done::Composited(coord, tile)),
				Composite::Blob(blob) => {
					sink.write_tile(&coord, &blob).await?;
					Ok(Done::Written(coord))
				}
			}
		});
	}
}

enum Composite {
	/// Still to be composited with others, so not encoded.
	Tile(Tile),
	/// Ready to be written.
	Blob(Blob),
}

/// Composites `tiles`, the first one on top, and encodes the result if no more
/// are to come. It is CPU-bound, so it runs on the blocking pool.
fn composite(coord: TileCoord, tiles: Vec<Tile>, is_complete: bool, config: &AssembleConfig) -> Result<Composite> {
	let result = tiles
		.into_iter()
		.map(Ok)
		.reduce(|top, base| composite_two_tiles(base?, top?, config.tile_format, config.elevation))
		.expect("a task gets at least one tile")
		.and_then(|tile| {
			Ok(if is_complete {
				Composite::Blob(encode_tile(coord, tile, config)?.1)
			} else {
				Composite::Tile(tile)
			})
		});
	result.with_context(|| format!("Failed to process tile at {coord:?}"))
}

#[cfg(test)]
mod tests {
	use std::{
		collections::{BTreeMap, HashSet},
		sync::Mutex,
	};

	use rstest::rstest;
	use tempfile::TempDir;
	use versatiles_container::open_tile_sink;
	use versatiles_core::{TileCompression, TileFormat, TileJSON};
	use versatiles_image::{DynamicImage, ImageBuffer};
	use versatiles_pipeline::{QualityByZoom, TileQuality};

	use super::{super::pipeline::prepare_batches, *};

	const SIZE: u32 = 8;

	fn config() -> AssembleConfig {
		AssembleConfig {
			quality: TileQuality::new(QualityByZoom::try_from("75").unwrap(), None).unwrap(),
			lossless: false,
			tile_format: TileFormat::PNG,
			tile_compression: TileCompression::Uncompressed,
			elevation: false,
		}
	}

	/// A translucent tile with a colour and opacity of its own, so that a wrong
	/// order of compositing shows in the result.
	fn tile(source: usize, coord: &TileCoord) -> Tile {
		let seed = u32::try_from(source).unwrap() * 37 + coord.x * 11 + coord.y * 5;
		let image = ImageBuffer::from_fn(SIZE, SIZE, |x, y| {
			let channel = |factor: u32| u8::try_from((seed * factor + x * 9 + y * 3) % 256).unwrap();
			versatiles_image::Rgba([channel(3), channel(7), channel(13), 30 + channel(1) / 2])
		});
		Tile::from_image(DynamicImage::ImageRgba8(image), TileFormat::PNG).unwrap()
	}

	/// The coordinates each source has tiles at: neighbours overlap, some
	/// coordinates have one source, and one has all of them.
	fn coords_of(source: usize) -> Vec<TileCoord> {
		let x = u32::try_from(source).unwrap();
		let mut coords: Vec<TileCoord> = (x * 2..x * 2 + 5).map(|x| TileCoord::new(6, x, 3).unwrap()).collect();
		coords.push(TileCoord::new(6, 0, 0).unwrap());
		coords
	}

	async fn write_source(dir: &TempDir, source: usize) -> String {
		let runtime = TilesRuntime::default();
		let path = dir.path().join(format!("{source}.versatiles"));
		let path = path.to_str().unwrap().to_owned();
		let compression = TileCompression::Uncompressed;
		let sink = open_tile_sink(&path, TileFormat::PNG, compression, &runtime)
			.await
			.unwrap();
		for coord in coords_of(source) {
			let blob = tile(source, &coord).into_blob(&compression).unwrap();
			sink.write_tile(&coord, &blob).await.unwrap();
		}
		sink.finish(&TileJSON::default(), &runtime).await.unwrap();
		path
	}

	fn sources_of(sources: usize) -> HashMap<TileCoord, Vec<usize>> {
		let mut map: HashMap<TileCoord, Vec<usize>> = HashMap::new();
		for source in 0..sources {
			for coord in coords_of(source) {
				map.entry(coord).or_default().push(source);
			}
		}
		map
	}

	#[derive(Clone, Default)]
	struct MemorySink(Arc<Mutex<BTreeMap<(u32, u32), Blob>>>);

	#[async_trait::async_trait]
	impl TileSink for MemorySink {
		async fn write_tile(&self, coord: &TileCoord, blob: &Blob) -> Result<()> {
			let earlier = self.0.lock().unwrap().insert((coord.x, coord.y), blob.clone());
			assert!(earlier.is_none(), "{coord:?} was written twice");
			Ok(())
		}
		async fn finish(self: Box<Self>, _: &TileJSON, _: &TilesRuntime) -> Result<()> {
			Ok(())
		}
	}

	fn memory_sink() -> (MemorySink, Arc<Box<dyn TileSink>>) {
		let sink = MemorySink::default();
		(sink.clone(), Arc::new(Box::new(sink)))
	}

	/// The result is that of compositing one source after the other, and no more
	/// tiles are in memory than allowed, however tight the limit is.
	#[rstest]
	#[case::one_tile(1)]
	#[case::few_tiles(4)]
	#[case::no_limit(usize::MAX)]
	#[tokio::test(flavor = "multi_thread")]
	async fn tiles_are_composited_in_the_order_of_the_sources(
		#[case] max_tiles: usize,
		#[values(1, 2, 16)] concurrency: usize,
	) {
		const SOURCES: usize = 20;
		let dir = TempDir::new().unwrap();
		let mut paths = Vec::new();
		for source in 0..SOURCES {
			paths.push(write_source(&dir, source).await);
		}
		let map = sources_of(SOURCES);
		let expected: BTreeMap<(u32, u32), Blob> = map
			.iter()
			.map(|(coord, sources)| {
				let tiles = sources.iter().map(|source| tile(*source, coord));
				let result = tiles.reduce(|top, base| composite_two_tiles(base, top, TileFormat::PNG, false).unwrap());
				let blob = result.unwrap().into_blob(&TileCompression::Uncompressed).unwrap();
				((coord.x, coord.y), blob)
			})
			.collect();

		let batches = prepare_batches(map, HashSet::new(), max_tiles);
		assert_eq!(batches.len() > 1, max_tiles < 5, "{} batches", batches.len());
		let (written, sink) = memory_sink();
		let runtime = TilesRuntime::default();
		let mut compositor = Compositor::new(&config(), &sink, max_tiles, concurrency);
		compositor
			.run(read_tiles(&batches, &paths, &runtime, concurrency), || {})
			.await
			.unwrap();

		assert!(compositor.pending.is_empty() && compositor.queued == 0);
		assert!(compositor.most_pending <= max_tiles);
		assert!(*written.0.lock().unwrap() == expected, "other tiles than expected");
	}

	#[tokio::test]
	async fn nothing_to_composite_is_no_error() {
		let (written, sink) = memory_sink();
		composite_batches(&[], 1, &[], &config(), &sink, &TilesRuntime::default())
			.await
			.unwrap();
		assert!(written.0.lock().unwrap().is_empty());
	}

	/// A source that was changed since the first pass must not hold up the others.
	#[tokio::test]
	async fn a_tile_that_is_gone_is_left_out() {
		let dir = TempDir::new().unwrap();
		let paths = [write_source(&dir, 0).await, write_source(&dir, 1).await];
		let mut map = sources_of(2);
		let (gone, partly_gone) = (TileCoord::new(6, 9, 9).unwrap(), TileCoord::new(6, 0, 3).unwrap());
		map.insert(gone, vec![0, 1]);
		// Only source 0 has it.
		map.insert(partly_gone, vec![0, 1]);
		let count = map.len();

		let batches = prepare_batches(map, HashSet::new(), usize::MAX);
		let (written, sink) = memory_sink();
		composite_batches(&batches, usize::MAX, &paths, &config(), &sink, &TilesRuntime::default())
			.await
			.unwrap();
		let written = written.0.lock().unwrap();
		assert_eq!(written.len(), count - 1);
		assert!(written.contains_key(&(0, 3)) && !written.contains_key(&(9, 9)));
	}

	#[tokio::test]
	async fn an_error_names_the_source_or_the_tile() {
		let dir = TempDir::new().unwrap();
		let runtime = TilesRuntime::default();
		let run = async |paths: &[String]| {
			let batches = prepare_batches(sources_of(2), HashSet::new(), usize::MAX);
			let (_, sink) = memory_sink();
			let result = composite_batches(&batches, usize::MAX, paths, &config(), &sink, &runtime).await;
			assert_eq!(Arc::strong_count(&sink), 1, "a task still has the sink");
			format!("{:#}", result.unwrap_err())
		};

		let good = write_source(&dir, 0).await;
		let missing = dir.path().join("missing.versatiles").to_str().unwrap().to_owned();
		let error = run(&[good.clone(), missing]).await;
		assert!(error.contains("missing.versatiles"), "got: {error}");

		// Tiles that are no images.
		let broken = dir.path().join("broken.versatiles").to_str().unwrap().to_owned();
		let sink = open_tile_sink(&broken, TileFormat::PNG, TileCompression::Uncompressed, &runtime)
			.await
			.unwrap();
		for coord in coords_of(1) {
			sink.write_tile(&coord, &Blob::from("no image")).await.unwrap();
		}
		sink.finish(&TileJSON::default(), &runtime).await.unwrap();
		let error = run(&[good, broken]).await;
		assert!(error.contains("Failed to process tile at"), "got: {error}");
	}
}
