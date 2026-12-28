//! First pass: scan the sources, write opaque tiles, note translucent ones.
//!
//! Several sources are scanned at the same time, but the result is that of
//! scanning them one after another: of several opaque tiles at a coordinate, the
//! one of the first source is written. So a tile is written at once only if no
//! earlier source that is still being scanned may have one there. Otherwise it is
//! held back until that source is done, which for adjacent scenes concerns only
//! the tiles near their common border.
//!
//! What waits in memory is bounded, however many sources there are:
//! - The bytes read ahead: the sources share the budget that one alone would have,
//!   see [`TilesRuntime::with_shared_read_memory`].
//! - The tiles held back: a source that holds back more than its part of
//!   [`HELD_BYTES`] is read on only when an earlier source is done. The first of
//!   the sources never waits, so there is always one that goes on.
//! - MBTiles are read into memory as a whole, so only one is scanned at a time.

use std::{
	collections::{BTreeMap, HashMap, HashSet},
	num::NonZeroU32,
	sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use tokio::{
	sync::{Semaphore, watch},
	task::{JoinSet, spawn, spawn_blocking},
};
use versatiles_container::{SharedTileSource, SourceType, Tile, TileSink, TilesRuntime, open_tile_sink};
use versatiles_core::{Blob, ConcurrencyLimits, TileBBox, TileCoord, TileJSON, TileStream};
use versatiles_pipeline::TileQuality;

use super::{
	AssembleConfig,
	tiles::{holds_elevation, validate_encoding, validate_source_elevation, validate_source_format, write_opaque_blob},
};

/// How many sources are scanned at the same time, and opened ahead. Local ones
/// need only a few to keep all cores busy; for remote ones it is what hides the
/// latency.
const SOURCES_AT_ONCE: u32 = 8;

/// How many bytes of encoded tiles all sources together may hold back.
const HELD_BYTES: u64 = 256 * 1024 * 1024;

/// Results collected during the first pass (source scanning).
pub(super) struct FirstPassResult {
	pub(super) config: AssembleConfig,
	pub(super) tilejson: TileJSON,
	pub(super) tile_dim: u64,
	/// The `Box` inside the `Arc` is load-bearing, not redundant: both passes
	/// share the sink, and [`TileSink::finish`] then consumes it as
	/// `self: Box<Self>`. Recovering that owned `Box` needs
	/// `Arc::try_unwrap`, which requires a `Sized` payload — so a plain
	/// `Arc<dyn TileSink>` cannot be finished at all.
	pub(super) sink: Arc<Box<dyn TileSink>>,
	pub(super) translucent_map: HashMap<TileCoord, Vec<usize>>,
	pub(super) done: HashSet<TileCoord>,
}

/// Stream every source once: write opaque tiles directly, record translucent coords.
pub(super) async fn scan_sources(
	output: &str,
	paths: &[String],
	quality: &TileQuality,
	lossless: bool,
	min_zoom: Option<u8>,
	max_zoom: Option<u8>,
	runtime: &TilesRuntime,
) -> Result<FirstPassResult> {
	let mut tilejson: Option<TileJSON> = None;
	let mut tile_dim: u64 = 256;
	let mut scanner: Option<Arc<Scanner>> = None;
	let mut translucent_map: HashMap<TileCoord, Vec<usize>> = HashMap::new();

	let progress = runtime.create_progress("pass 1/2: scanning sources", paths.len() as u64);

	let at_once = u32::try_from(paths.len()).unwrap_or(u32::MAX).min(SOURCES_AT_ONCE);
	let at_once = NonZeroU32::new(at_once).context("no sources found")?;
	let shared = runtime.with_shared_read_memory(at_once);
	// Opened ahead, but handed on in order: the first source sets the format, and
	// a scan has to know the area of every source before it.
	let mut sources = stream::iter(paths)
		.map(|path| {
			let (path, runtime) = (path.clone(), shared.clone());
			let task = spawn(async move { open_source(&path, min_zoom, max_zoom, &runtime).await });
			async move { task.await.context("the task opening a container panicked").flatten() }
		})
		.buffered(at_once.get() as usize)
		.zip(stream::iter(paths).enumerate());

	let mbtiles = Arc::new(Semaphore::new(1));
	let mut scans: JoinSet<Result<(usize, Vec<TileCoord>)>> = JoinSet::new();
	let mut finish = |scan: Result<Result<(usize, Vec<TileCoord>)>, tokio::task::JoinError>| -> Result<()> {
		let (source, translucent) = scan.context("the task scanning a source panicked")??;
		for coord in translucent {
			translucent_map.entry(coord).or_default().push(source);
		}
		progress.inc(1);
		Ok(())
	};

	while let Some((opened, (index, path))) = sources.next().await {
		let (reader, area) = opened?;
		let metadata = reader.metadata();
		let reader_tilejson = reader.tilejson();

		// First source: discover format and open sink
		let elevation = holds_elevation(reader_tilejson);
		if let Some(scanner) = &scanner {
			validate_source_format(path, metadata, &scanner.config)?;
			validate_source_elevation(path, elevation, &scanner.config)?;
		} else {
			let cfg = AssembleConfig {
				quality: quality.clone(),
				lossless,
				tile_format: *metadata.tile_format(),
				tile_compression: *metadata.tile_compression(),
				elevation,
			};
			validate_encoding(cfg.tile_format, cfg.lossless, cfg.elevation)?;
			let (described, size) = describe_output(path, &reader, &cfg).await?;
			tilejson = Some(described);
			tile_dim = size;
			let sink = open_tile_sink(output, cfg.tile_format, cfg.tile_compression, runtime).await?;
			let held_bytes = HELD_BYTES / u64::from(at_once.get());
			scanner = Some(Arc::new(Scanner::new(cfg, Arc::new(sink), held_bytes)));
		}
		let scanner = scanner.as_ref().expect("scanner initialized on first iteration");

		tilejson
			.as_mut()
			.expect("tilejson initialized on first iteration")
			.merge(reader_tilejson)?;

		if area.is_empty() {
			progress.inc(1);
			continue;
		}

		let whole = if holds_mbtiles(&reader.source_type()) {
			Some(Arc::clone(&mbtiles).acquire_owned().await?)
		} else {
			None
		};
		while scans.len() >= at_once.get() as usize {
			finish(scans.join_next().await.expect("scans are running"))?;
		}
		let unfinished = scanner.order.start(index, area.clone());
		let scanner = Arc::clone(scanner);
		let path = path.clone();
		scans.spawn(async move {
			let translucent = scanner.scan(&reader, area, unfinished.source).await;
			drop((whole, unfinished));
			Ok((
				index,
				translucent.with_context(|| format!("Failed to scan container: {path}"))?,
			))
		});
	}
	while let Some(scan) = scans.join_next().await {
		finish(scan)?;
	}

	progress.finish();

	let scanner = scanner.expect("scanner initialized on first iteration");
	let Ok(scanner) = Arc::try_unwrap(scanner) else {
		bail!("the scanner still has references");
	};

	Ok(FirstPassResult {
		config: scanner.config,
		tilejson: tilejson.expect("tilejson initialized on first iteration"),
		tile_dim,
		sink: scanner.sink,
		translucent_map,
		done: std::mem::take(&mut scanner.order.state.lock().expect("poisoned mutex").done),
	})
}

/// The TileJSON of the output, as far as the first source at `path` sets it, and
/// the size of the tiles in pixels.
async fn describe_output(path: &str, reader: &SharedTileSource, cfg: &AssembleConfig) -> Result<(TileJSON, u64)> {
	// Sources written before their producers declared `tile_size` carry
	// none, and copying that gap forward means the assembled container is
	// missing it too — which is how
	// <https://tiles.versatiles.org/tiles/satellite/tiles.json> ended up
	// with no `tile_size`. `TilesConvertReader` already backfills this for
	// `versatiles convert` (issue #247); assemble is the other raster
	// producer and needs the same treatment.
	//
	// It matters twice over. Besides the metadata, `tile_dim` feeds the
	// memory budget in `prepare_batches`: falling back to 256 for a source
	// of 512 px tiles underestimates the bytes per tile fourfold, so
	// batches grow about four times larger than `max_buffer_size` intends.
	//
	// One tile read, once, and only when the source declares nothing.
	// `measure_tile_size` is raster-only and returns `None` rather than
	// failing, so a source whose tiles will not decode still assembles —
	// exactly as before, just without the improvement.
	let reader_tilejson = reader.tilejson();
	let mut tile_size = reader_tilejson.tile_size;
	if tile_size.is_none() {
		tile_size = reader.measure_tile_size().await?;
		if let Some(size) = tile_size {
			log::debug!(
				"source '{path}' declared no tile_size; measured {} px from a tile",
				size.size()
			);
		}
	}

	let tile_dim = tile_size.map_or(256, |ts| u64::from(ts.size()));
	let tilejson = TileJSON {
		tile_format: Some(cfg.tile_format),
		tile_type: Some(cfg.tile_format.to_type()),
		tile_schema: reader_tilejson.tile_schema.clone(),
		tile_size,
		..TileJSON::default()
	};
	Ok((tilejson, tile_dim))
}

/// Opens the container at `path`, and returns it with the boxes to read from it.
async fn open_source(
	path: &str,
	min_zoom: Option<u8>,
	max_zoom: Option<u8>,
	runtime: &TilesRuntime,
) -> Result<(SharedTileSource, Vec<TileBBox>)> {
	let open = async {
		let reader = runtime.reader_from_str(path).await?;
		// Get pyramid and clip to zoom range
		let mut pyramid = reader.tile_pyramid().await?.as_ref().clone();
		if let Some(min) = min_zoom {
			pyramid.set_level_min(min);
		}
		if let Some(max) = max_zoom {
			pyramid.set_level_max(max);
		}
		let area = pyramid.to_iter_bboxes().filter(|bbox| !bbox.is_empty()).collect();
		anyhow::Ok((reader, area))
	};
	open.await.with_context(|| format!("Failed to open container: {path}"))
}

/// Whether tiles of `source` come from MBTiles, directly or through a pipeline.
fn holds_mbtiles(source: &SourceType) -> bool {
	match source {
		SourceType::Container { name, .. } => name == "mbtiles",
		SourceType::Processor { input, .. } => holds_mbtiles(input),
		SourceType::Composite { inputs, .. } => inputs.iter().any(|input| holds_mbtiles(input)),
	}
}

/// Decides which source an opaque tile is taken from, as if they were scanned one
/// after another.
struct ScanOrder {
	state: Mutex<ScanState>,
	/// Changes whenever a source is done.
	finished: watch::Sender<()>,
}

#[derive(Default)]
struct ScanState {
	/// The coordinates whose opaque tile is written.
	done: HashSet<TileCoord>,
	/// The boxes read from each source that is being scanned.
	unfinished: BTreeMap<usize, Vec<TileBBox>>,
}

/// What to do with an opaque tile.
#[derive(Debug, PartialEq)]
enum Claim {
	/// Write it, and no other at its coordinate.
	Write,
	/// Drop it: a tile of an earlier source is written.
	Drop,
	/// Ask again later: an earlier source may still have one.
	Wait,
}

impl ScanOrder {
	fn new() -> Self {
		Self {
			state: Mutex::default(),
			finished: watch::Sender::new(()),
		}
	}

	/// Notes that `source` is being scanned, until the result is dropped. Sources
	/// have to be started in their order.
	fn start(self: &Arc<Self>, source: usize, area: Vec<TileBBox>) -> Unfinished {
		self
			.state
			.lock()
			.expect("poisoned mutex")
			.unfinished
			.insert(source, area);
		Unfinished {
			order: Arc::clone(self),
			source,
		}
	}

	fn is_done(&self, coord: &TileCoord) -> bool {
		self.state.lock().expect("poisoned mutex").done.contains(coord)
	}

	/// Asks whether `source` may write its opaque tile at `coord`.
	fn claim(&self, source: usize, coord: &TileCoord) -> Claim {
		let mut state = self.state.lock().expect("poisoned mutex");
		if state.done.contains(coord) {
			return Claim::Drop;
		}
		let covers = |bbox: &TileBBox| bbox.level() == coord.level && bbox.includes_coord(coord);
		if state
			.unfinished
			.range(..source)
			.any(|(_, area)| area.iter().any(covers))
		{
			return Claim::Wait;
		}
		state.done.insert(*coord);
		Claim::Write
	}
}

/// A source that is being scanned. Dropping it is what ends that, so that others
/// never wait for a scan that failed.
struct Unfinished {
	order: Arc<ScanOrder>,
	source: usize,
}

impl Drop for Unfinished {
	fn drop(&mut self) {
		if let Ok(mut state) = self.order.state.lock() {
			state.unfinished.remove(&self.source);
		}
		self.order.finished.send_replace(());
	}
}

/// What was found out about one tile.
enum Classified {
	/// Already done, empty, or otherwise nothing to write.
	Skip,
	/// Opaque and encoded, ready for the sink.
	Opaque(Blob),
	/// Needs compositing in pass 2.
	Translucent,
}

/// What the scans of all sources share.
struct Scanner {
	config: AssembleConfig,
	sink: Arc<Box<dyn TileSink>>,
	order: Arc<ScanOrder>,
	/// How many bytes one source may hold back.
	held_bytes: u64,
	/// Limits the tiles decoded at once, over all sources.
	cpu: Arc<Semaphore>,
}

impl Scanner {
	fn new(config: AssembleConfig, sink: Arc<Box<dyn TileSink>>, held_bytes: u64) -> Self {
		Self {
			config,
			sink,
			order: Arc::new(ScanOrder::new()),
			held_bytes,
			cpu: Arc::new(Semaphore::new(ConcurrencyLimits::default().cpu_bound)),
		}
	}
	/// Scans `reader`, the source with the index `source`: writes its opaque
	/// tiles and returns the coordinates of the translucent ones.
	async fn scan(
		self: &Arc<Self>,
		reader: &SharedTileSource,
		area: Vec<TileBBox>,
		source: usize,
	) -> Result<Vec<TileCoord>> {
		let streams = futures::future::try_join_all(area.into_iter().map(|bbox| reader.tile_stream(bbox))).await?;
		let tiles = streams
			.into_iter()
			.reduce(TileStream::chain)
			.unwrap_or_else(TileStream::empty);
		self.scan_stream(tiles, source).await
	}

	async fn scan_stream(self: &Arc<Self>, tiles: TileStream<'static, Tile>, source: usize) -> Result<Vec<TileCoord>> {
		let mut translucent: Vec<TileCoord> = Vec::new();
		let mut held = Held::new(source, &self.order);
		let mut tiles = tiles
			.inner
			.map(|(coord, tile)| {
				let scanner = Arc::clone(self);
				// Spawned, so that it goes on while this source waits for an earlier
				// one: it would keep its permit from the others otherwise.
				let task = spawn(async move { scanner.classify(coord, tile).await });
				async move { (coord, task.await) }
			})
			.buffer_unordered(ConcurrencyLimits::default().cpu_bound * 2);

		while let Some((coord, classified)) = tiles.next().await {
			let classified = classified
				.context("the task checking a tile panicked")
				.flatten()
				.with_context(|| format!("Failed to process tile at {coord:?}"))?;
			match classified {
				Classified::Skip => {}
				Classified::Translucent => translucent.push(coord),
				Classified::Opaque(blob) => match self.order.claim(source, &coord) {
					Claim::Write => self.sink.write_tile(&coord, &blob).await?,
					Claim::Drop => {}
					Claim::Wait => {
						held.push(coord, blob);
						if held.bytes > self.held_bytes {
							held.write_until(self.held_bytes, &self.sink).await?;
						}
					}
				},
			}
		}
		held.write_until(0, &self.sink).await?;

		Ok(translucent)
	}

	/// Checks and encodes one tile on the blocking pool.
	async fn classify(self: Arc<Self>, coord: TileCoord, mut tile: Tile) -> Result<Classified> {
		let _permit = Arc::clone(&self.cpu).acquire_owned().await?;
		let task = spawn_blocking(move || {
			if self.order.is_done(&coord) || tile.is_empty()? {
				Ok(Classified::Skip)
			} else if tile.is_opaque()? {
				Ok(Classified::Opaque(write_opaque_blob(tile, &self.config)?))
			} else {
				Ok(Classified::Translucent)
			}
		});
		task.await.context("checking a tile panicked")?
	}
}

/// The opaque tiles of a source that an earlier one may still have, too.
struct Held<'a> {
	source: usize,
	order: &'a ScanOrder,
	/// Notices every source that was done since the tiles were last checked.
	finished: watch::Receiver<()>,
	tiles: Vec<(TileCoord, Blob)>,
	bytes: u64,
}

impl<'a> Held<'a> {
	fn new(source: usize, order: &'a ScanOrder) -> Self {
		Self {
			source,
			order,
			finished: order.finished.subscribe(),
			tiles: Vec::new(),
			bytes: 0,
		}
	}

	fn push(&mut self, coord: TileCoord, blob: Blob) {
		self.bytes += blob.len();
		self.tiles.push((coord, blob));
	}

	/// Writes or drops the tiles whose earlier sources are done, and waits for
	/// more of them until at most `bytes` are left.
	async fn write_until(&mut self, bytes: u64, sink: &Arc<Box<dyn TileSink>>) -> Result<()> {
		loop {
			// Before the tiles are checked, so that no change is missed.
			self.finished.mark_unchanged();
			for (coord, blob) in std::mem::take(&mut self.tiles) {
				match self.order.claim(self.source, &coord) {
					Claim::Wait => {
						self.tiles.push((coord, blob));
						continue;
					}
					Claim::Write => sink.write_tile(&coord, &blob).await?,
					Claim::Drop => {}
				}
				self.bytes -= blob.len();
			}
			if self.tiles.is_empty() || (bytes > 0 && self.bytes <= bytes) {
				return Ok(());
			}
			self.finished.changed().await?;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};

	use rstest::rstest;
	use tempfile::TempDir;
	use versatiles_container::{MockReader, MockReaderProfile, TileSource};
	use versatiles_core::{TileCompression, TileFormat};
	use versatiles_image::{DynamicImage, ImageBuffer};
	use versatiles_pipeline::QualityByZoom;

	use super::*;

	fn tc(level: u8, x: u32, y: u32) -> TileCoord {
		TileCoord { level, x, y }
	}

	fn opaque_rgb_tile() -> Tile {
		let data = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 128, 128, 128];
		let img = DynamicImage::ImageRgb8(ImageBuffer::from_vec(2, 2, data).unwrap());
		Tile::from_image(img, TileFormat::PNG).unwrap()
	}

	fn translucent_rgba_tile(alpha: u8) -> Tile {
		let data = vec![
			255, 0, 0, alpha, 0, 255, 0, alpha, 0, 0, 255, alpha, 128, 128, 128, alpha,
		];
		let img = DynamicImage::ImageRgba8(ImageBuffer::from_vec(2, 2, data).unwrap());
		Tile::from_image(img, TileFormat::PNG).unwrap()
	}

	fn assemble_config() -> AssembleConfig {
		AssembleConfig {
			quality: png_quality(),
			lossless: false,
			tile_format: TileFormat::PNG,
			tile_compression: versatiles_core::TileCompression::Uncompressed,
			elevation: false,
		}
	}

	// Build sink that we can observe from outside via a shared counter.
	#[expect(
		clippy::type_complexity,
		reason = "a test helper returning the sink plus the two counters it writes into"
	)]
	fn make_observable_sink() -> (Arc<Box<dyn TileSink>>, Arc<AtomicUsize>, Arc<Mutex<Vec<TileCoord>>>) {
		let count = Arc::new(AtomicUsize::new(0));
		let coords: Arc<Mutex<Vec<TileCoord>>> = Arc::new(Mutex::new(Vec::new()));
		let count2 = Arc::clone(&count);
		let coords2 = Arc::clone(&coords);

		struct ObsSink {
			count: Arc<AtomicUsize>,
			coords: Arc<Mutex<Vec<TileCoord>>>,
		}
		#[async_trait::async_trait]
		impl TileSink for ObsSink {
			async fn write_tile(&self, coord: &TileCoord, _blob: &Blob) -> Result<()> {
				self.count.fetch_add(1, Ordering::SeqCst);
				self.coords.lock().unwrap().push(*coord);
				Ok(())
			}
			async fn finish(self: Box<Self>, _: &TileJSON, _: &TilesRuntime) -> Result<()> {
				Ok(())
			}
		}

		let sink = Arc::new(Box::new(ObsSink {
			count: count2,
			coords: coords2,
		}) as Box<dyn TileSink>);
		(sink, count, coords)
	}

	fn scanner_for(sink: Arc<Box<dyn TileSink>>) -> Arc<Scanner> {
		Arc::new(Scanner::new(assemble_config(), sink, HELD_BYTES))
	}

	// ─── scan_stream ───

	#[tokio::test]
	async fn classify_opaque_tiles_are_written_to_sink() {
		let stream = TileStream::from_vec(vec![(tc(0, 0, 0), opaque_rgb_tile()), (tc(1, 0, 0), opaque_rgb_tile())]);
		let (sink, count, coords) = make_observable_sink();
		let scanner = scanner_for(sink);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 2, "two opaque tiles should be written");
		assert!(translucent.is_empty(), "no translucent tiles expected");
		let written = coords.lock().unwrap().clone();
		assert!(written.contains(&tc(0, 0, 0)));
		assert!(written.contains(&tc(1, 0, 0)));
		// coords should be in done set
		assert!(scanner.order.is_done(&tc(0, 0, 0)));
		assert!(scanner.order.is_done(&tc(1, 0, 0)));
	}

	#[tokio::test]
	async fn classify_translucent_tiles_are_returned_not_written() {
		let stream = TileStream::from_vec(vec![(tc(0, 0, 0), translucent_rgba_tile(128))]);
		let (sink, count, _) = make_observable_sink();
		let scanner = scanner_for(sink);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 0, "translucent tile must not be written");
		assert_eq!(translucent, vec![tc(0, 0, 0)]);
	}

	#[tokio::test]
	async fn classify_empty_tiles_are_skipped() {
		// alpha=0 means fully transparent → is_empty() returns true
		let stream = TileStream::from_vec(vec![(tc(0, 0, 0), translucent_rgba_tile(0))]);
		let (sink, count, _) = make_observable_sink();
		let scanner = scanner_for(sink);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 0);
		assert!(translucent.is_empty(), "empty tile should be skipped entirely");
	}

	#[tokio::test]
	async fn classify_already_done_coords_are_skipped() {
		let coord = tc(0, 0, 0);
		let stream = TileStream::from_vec(vec![(coord, opaque_rgb_tile())]);
		let (sink, count, _) = make_observable_sink();
		let scanner = scanner_for(sink);
		assert_eq!(scanner.order.claim(0, &coord), Claim::Write);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 0, "already-done tile should be skipped");
		assert_eq!(translucent, Vec::<TileCoord>::new());
	}

	#[tokio::test]
	async fn classify_mixed_stream() {
		let stream = TileStream::from_vec(vec![
			(tc(0, 0, 0), opaque_rgb_tile()),
			(tc(1, 0, 0), translucent_rgba_tile(128)),
			(tc(2, 0, 0), translucent_rgba_tile(0)), // empty
			(tc(3, 0, 0), opaque_rgb_tile()),
		]);
		let (sink, count, _) = make_observable_sink();
		let scanner = scanner_for(sink);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 2, "two opaque tiles written");
		assert_eq!(translucent.len(), 1);
		assert!(translucent.contains(&tc(1, 0, 0)));
	}

	#[tokio::test]
	async fn classify_empty_stream_returns_empty() {
		let stream = TileStream::from_vec(vec![]);
		let (sink, count, _) = make_observable_sink();
		let scanner = scanner_for(sink);

		let translucent = scanner.scan_stream(stream, 0).await.unwrap();

		assert_eq!(count.load(Ordering::SeqCst), 0);
		assert_eq!(translucent, Vec::<TileCoord>::new());
	}

	// ─── scan_sources ───

	/// Write a small MockReader::Png versatiles file to a temp path and return (TempDir, path).
	async fn create_png_versatiles(runtime: &TilesRuntime) -> (TempDir, String) {
		let reader = MockReader::new_mock_profile(MockReaderProfile::Png).unwrap().boxed();
		let dir = TempDir::new().unwrap();
		let path = dir.path().join("src.versatiles").to_string_lossy().into_owned();
		runtime.write_to_str(Arc::from(reader), &path).await.unwrap();
		(dir, path)
	}

	fn png_quality() -> TileQuality {
		TileQuality::new(QualityByZoom::try_from("75").unwrap(), None).unwrap()
	}

	#[tokio::test]
	async fn scan_sources_no_sources_returns_error() {
		let runtime = TilesRuntime::default();
		let dir = TempDir::new().unwrap();
		let output = dir.path().join("out.versatiles").to_string_lossy().into_owned();
		let err = scan_sources(&output, &[], &png_quality(), false, None, None, &runtime)
			.await
			.err()
			.expect("expected an error");
		assert!(err.to_string().contains("no sources found"), "got: {err}");
	}

	/// The mock source declares no `tile_size`, so this also asserts the
	/// precondition: without the backfill the field would simply be `None`.
	#[tokio::test]
	async fn scan_sources_backfills_missing_tile_size() {
		let runtime = TilesRuntime::default();
		let (_src_dir, src_path) = create_png_versatiles(&runtime).await;

		// Precondition: the source really does not declare a tile size, so the
		// assertion below cannot pass by accident.
		let source = runtime.reader_from_str(&src_path).await.unwrap();
		assert_eq!(
			source.tilejson().tile_size,
			None,
			"the mock source is expected to declare no tile_size"
		);
		let measured = source.measure_tile_size().await.unwrap();
		drop(source);

		let out_dir = TempDir::new().unwrap();
		let output = out_dir.path().join("out.versatiles").to_string_lossy().into_owned();
		let result = scan_sources(&output, &[src_path], &png_quality(), false, None, None, &runtime)
			.await
			.unwrap();

		// A raster container must carry `tile_size`, measured from a tile when the
		// source declares none — the gap that left the published satellite
		// tiles.json without one.
		assert_eq!(
			result.tilejson.tile_size, measured,
			"assemble should backfill tile_size by measuring a tile"
		);
		assert!(
			result.tilejson.tile_size.is_some(),
			"raster output must declare a tile_size"
		);
	}

	#[tokio::test]
	async fn scan_sources_all_opaque_writes_to_done() {
		let runtime = TilesRuntime::default();
		let (_src_dir, src_path) = create_png_versatiles(&runtime).await;
		let out_dir = TempDir::new().unwrap();
		let output = out_dir.path().join("out.versatiles").to_string_lossy().into_owned();

		let result = scan_sources(&output, &[src_path], &png_quality(), false, None, None, &runtime)
			.await
			.unwrap();

		assert!(!result.done.is_empty(), "opaque tiles should all land in done");
		assert!(result.translucent_map.is_empty(), "no translucent tiles expected");
		assert_eq!(result.config.tile_format, TileFormat::PNG);
		assert_eq!(result.config.tile_compression, TileCompression::Uncompressed);
	}

	#[tokio::test]
	async fn scan_sources_zoom_filter_excludes_all_tiles() {
		let runtime = TilesRuntime::default();
		let (_src_dir, src_path) = create_png_versatiles(&runtime).await;
		let out_dir = TempDir::new().unwrap();
		let output = out_dir.path().join("out.versatiles").to_string_lossy().into_owned();

		// MockReader has tiles at levels 2–6; filter to levels 10–14 → no tiles stream
		let result = scan_sources(
			&output,
			&[src_path],
			&png_quality(),
			false,
			Some(10),
			Some(14),
			&runtime,
		)
		.await
		.unwrap();

		assert!(result.done.is_empty());
		assert!(result.translucent_map.is_empty());
	}

	// ─── the order of the sources ───

	fn row(level: u8, x_min: u32, x_max: u32) -> TileBBox {
		TileBBox::from_min_and_max(level, x_min, 0, x_max, 0).unwrap()
	}

	#[test]
	fn a_tile_waits_only_for_earlier_sources_that_may_have_it() {
		let order = Arc::new(ScanOrder::new());
		let first = order.start(0, vec![row(5, 0, 4), row(6, 0, 9)]);
		let second = order.start(1, vec![row(5, 3, 8)]);
		let _third = order.start(2, vec![row(5, 3, 12)]);

		assert_eq!(order.claim(0, &tc(5, 3, 0)), Claim::Write);
		assert_eq!(order.claim(1, &tc(5, 3, 0)), Claim::Drop, "it is written");
		assert_eq!(order.claim(1, &tc(5, 4, 0)), Claim::Wait, "source 0 covers it");
		assert_eq!(
			order.claim(1, &tc(5, 5, 0)),
			Claim::Write,
			"source 0 covers it at zoom 6 only"
		);
		assert_eq!(order.claim(2, &tc(5, 12, 0)), Claim::Write);

		drop(first);
		assert_eq!(order.claim(2, &tc(5, 4, 0)), Claim::Wait, "source 1 covers it as well");
		drop(second);
		assert_eq!(order.claim(2, &tc(5, 4, 0)), Claim::Write);
	}

	/// The colour of an opaque tile tells its source.
	fn tile_of(source: usize) -> Tile {
		let colour = u8::try_from(source).unwrap();
		let image = ImageBuffer::from_pixel(8, 8, versatiles_image::Rgb([colour, 0, 0]));
		Tile::from_image(DynamicImage::ImageRgb8(image), TileFormat::PNG).unwrap()
	}

	#[derive(Clone, Default)]
	struct Written(Arc<Mutex<BTreeMap<(u32, u32), Blob>>>);

	#[async_trait::async_trait]
	impl TileSink for Written {
		async fn write_tile(&self, coord: &TileCoord, blob: &Blob) -> Result<()> {
			let earlier = self.0.lock().unwrap().insert((coord.x, coord.y), blob.clone());
			assert!(earlier.is_none(), "{coord:?} was written twice");
			Ok(())
		}
		async fn finish(self: Box<Self>, _: &TileJSON, _: &TilesRuntime) -> Result<()> {
			Ok(())
		}
	}

	/// A later source that is read faster must not win, whether it may hold back
	/// all its tiles or has to stop for the earlier one after a few.
	#[rstest]
	#[case::room_for_all(HELD_BYTES)]
	#[case::room_for_a_few(300)]
	#[tokio::test(flavor = "multi_thread")]
	async fn the_first_source_wins_even_if_it_is_the_slowest(#[case] held_bytes: u64) {
		let written = Written::default();
		let sink: Arc<Box<dyn TileSink>> = Arc::new(Box::new(written.clone()));
		let scanner = Arc::new(Scanner::new(assemble_config(), sink, held_bytes));

		// Source 0 covers x = 0..40, but has only every second tile.
		let first = scanner.order.start(0, vec![row(6, 0, 39)]);
		let second = scanner.order.start(1, vec![row(6, 20, 59)]);
		let tiles = (20..60).map(|x| (tc(6, x, 0), tile_of(1))).collect();
		let later = spawn({
			let scanner = Arc::clone(&scanner);
			async move {
				let result = scanner.scan_stream(TileStream::from_vec(tiles), 1).await;
				drop(second);
				result
			}
		});
		// Time for the second source to do all it can without the first.
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		assert!(!later.is_finished());
		assert!(written.0.lock().unwrap().keys().all(|(x, _)| *x >= 40));

		let tiles = (0..40).step_by(2).map(|x| (tc(6, x, 0), tile_of(0))).collect();
		scanner.scan_stream(TileStream::from_vec(tiles), 0).await.unwrap();
		drop(first);
		later.await.unwrap().unwrap();

		let written = written.0.lock().unwrap();
		let blob = |source: usize| tile_of(source).into_blob(&TileCompression::Uncompressed).unwrap();
		let expected: BTreeMap<(u32, u32), Blob> = (0..60)
			.filter(|x| *x >= 20 || x % 2 == 0)
			.map(|x| ((x, 0), blob(usize::from(x >= 40 || x % 2 == 1))))
			.collect();
		assert_eq!(*written, expected);
	}

	async fn write_source(dir: &TempDir, name: &str, tiles: Vec<(TileCoord, Blob)>) -> String {
		let runtime = TilesRuntime::new_silent();
		let path = dir.path().join(name).to_str().unwrap().to_owned();
		let sink = open_tile_sink(&path, TileFormat::PNG, TileCompression::Uncompressed, &runtime)
			.await
			.unwrap();
		for (coord, blob) in tiles {
			sink.write_tile(&coord, &blob).await.unwrap();
		}
		sink.finish(&TileJSON::default(), &runtime).await.unwrap();
		path
	}

	/// More sources than are scanned at once, all overlapping, of two formats of
	/// which one is scanned alone.
	#[tokio::test(flavor = "multi_thread")]
	async fn many_overlapping_sources_give_the_tiles_of_the_first_ones() {
		let dir = TempDir::new().unwrap();
		let compression = TileCompression::Uncompressed;
		let mut paths = Vec::new();
		for source in 0..30usize {
			let start = u32::try_from(source).unwrap();
			let mut tiles: Vec<(TileCoord, Blob)> = (start..start + 12)
				.map(|x| (tc(6, x, 1), tile_of(source).into_blob(&compression).unwrap()))
				.collect();
			let translucent = translucent_rgba_tile(128).into_blob(&compression).unwrap();
			tiles.push((tc(6, 60, 60), translucent));
			let extension = if source % 4 == 1 { "mbtiles" } else { "versatiles" };
			paths.push(write_source(&dir, &format!("{source}.{extension}"), tiles).await);
		}
		let output = dir.path().join("out.versatiles").to_str().unwrap().to_owned();
		let runtime = TilesRuntime::new_silent();
		let result = scan_sources(&output, &paths, &png_quality(), false, None, None, &runtime)
			.await
			.unwrap();

		assert_eq!(result.done.len(), 41);
		let mut sources = result.translucent_map[&tc(6, 60, 60)].clone();
		sources.sort_unstable();
		assert_eq!(sources, (0..30).collect::<Vec<_>>());

		let sink = Arc::try_unwrap(result.sink)
			.ok()
			.expect("no scan has the sink any more");
		sink.finish(&result.tilejson, &runtime).await.unwrap();
		let reader = runtime.reader_from_str(&output).await.unwrap();
		for x in 0..41 {
			let tile = reader.tile(&tc(6, x, 1)).await.unwrap().unwrap();
			let source = usize::try_from(x.saturating_sub(11)).unwrap();
			assert!(
				tile.into_blob(&compression).unwrap() == tile_of(source).into_blob(&compression).unwrap(),
				"x = {x} is not from source {source}"
			);
		}
	}

	/// The later sources wait for the broken one, and must not do so for ever.
	#[tokio::test(flavor = "multi_thread")]
	async fn an_error_names_the_source_and_ends_the_scan() {
		let dir = TempDir::new().unwrap();
		let blob = tile_of(1).into_blob(&TileCompression::Uncompressed).unwrap();
		let output = dir.path().join("out.versatiles").to_str().unwrap().to_owned();
		let runtime = TilesRuntime::new_silent();
		let mut paths = vec![write_source(&dir, "broken.versatiles", vec![(tc(6, 1, 1), Blob::from("no image"))]).await];
		for source in 1..12 {
			paths.push(write_source(&dir, &format!("{source}.versatiles"), vec![(tc(6, 1, 1), blob.clone())]).await);
		}
		let run = async |paths: &[String]| {
			let result = scan_sources(&output, paths, &png_quality(), false, None, None, &runtime).await;
			format!("{:#}", result.err().expect("the scan has to fail"))
		};
		let error = run(&paths).await;
		assert!(
			error.contains("broken.versatiles") && error.contains("Failed to process tile"),
			"got: {error}"
		);

		paths[0] = dir.path().join("missing.versatiles").to_str().unwrap().to_owned();
		let error = run(&paths).await;
		assert!(
			error.contains("Failed to open container") && error.contains("missing.versatiles"),
			"got: {error}"
		);
	}
}
