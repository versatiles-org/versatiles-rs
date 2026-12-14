//! Reading DEM tiles together with a border of heights from the tiles around
//! them, for the operations that need the pixels around a pixel:
//! `dem_contour`, `dem_hillshade` and `dem_slope`.
//!
//! What is drawn at a tile's edge needs the pixels of the adjacent tiles, or
//! the result shows seams. Reading the eight tiles around each one would read
//! everything nine times, so the tiles are read in chunks, several ahead of
//! the ones being drawn, and the edges of every tile are kept for the chunks
//! next to it.

use std::{
	collections::{HashMap, HashSet},
	ops::Range,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
};

use anyhow::{Result, anyhow, bail, ensure};
use futures::{StreamExt, future::try_join_all, stream};
use imageproc::image::DynamicImage;
use moka::{future::Cache, policy::EvictionPolicy};
use tokio::sync::{Semaphore, watch};
use versatiles_container::{Tile, TileSource, TilesRuntime};
use versatiles_core::{CancelToken, ConcurrencyLimits, SharedWork, TileBBox, TileCoord, TileSize, TileStream};
use versatiles_derive::context;

use super::encoding::{DemEncoding, decode_elevation};

/// Decoded heights the cache may hold, in bytes: the chunks held, with room
/// to spare.
const CACHE_BYTES: u64 = 512 * 1024 * 1024;

/// Edges of decoded tiles the cache may hold, in bytes per pixel of the
/// border's width: 8 KB a tile at 512 px.
const EDGES_BYTES: u64 = 64 * 1024 * 1024;

/// Tiles one side of a chunk spans at 256 px: 16 × 16 decoded tiles are
/// 64 MiB. Larger tiles get smaller chunks of the same size in bytes.
const CHUNK_TILES_AT_256: u32 = 16;

/// Chunks drawn at once in a stream.
const CHUNKS_DRAWING: usize = 2;

/// Chunks read ahead of the ones being drawn, so that reading and drawing
/// overlap. Without it, drawing waited for every chunk to arrive, and the
/// network for every chunk to be drawn (#310).
const CHUNKS_AHEAD: usize = 4;

/// Chunks whose heights are held at once, across all streams of the
/// operation: a consumer that opens many streams at once, such as a writer
/// buffering small blocks, would otherwise read more than the cache holds.
const CHUNKS_HELD: usize = CHUNKS_DRAWING + CHUNKS_AHEAD;

/// Draws the tile at a coordinate from its heights with a [`Border`],
/// `(size + 2 · width)²` values in meters, row by row, for a tile of `size` px.
/// `None` is a tile with nothing in it, which is left out.
pub type Draw = dyn Fn(&[f32], u32, &TileCoord) -> Result<Option<Tile>> + Send + Sync;

/// The heights a tile is drawn with beyond its own, on all four sides.
#[derive(Clone, Copy, Debug)]
pub struct Border {
	/// How many pixels wide it is.
	pub width: u32,
	/// What stands in for heights that are missing.
	pub missing: Missing,
}

/// What stands in for the heights of a neighbour that is missing, or that is
/// of another size and so does not fit, and for those of transparent pixels,
/// which is how `from_gdal_dem` and `dem_overview` mark that there is none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
	/// For a neighbour the nearest height of the tile itself, as MapLibre does
	/// before it can backfill. For a transparent pixel the height its colour
	/// stands for: its alpha is ignored.
	RepeatEdge,
	/// `NaN`, for an operation that tells what is there from what is not.
	Nan,
}

impl Border {
	/// What a 3×3 window around each pixel takes.
	pub const WINDOW_3X3: Border = Border {
		width: 1,
		missing: Missing::RepeatEdge,
	};
}

/// The heights of one source tile, in meters, row by row.
#[derive(Debug)]
struct Heights {
	size: u32,
	meters: Vec<f32>,
}

impl Heights {
	/// Transparent pixels get the height `missing` says.
	#[context("decoding the heights of tile {coord:?}")]
	fn decode(coord: TileCoord, tile: Tile, encoding: DemEncoding, missing: Missing) -> Result<Heights> {
		let image = tile.into_image()?;
		let (width, height) = (image.width(), image.height());
		ensure!(width == height, "a DEM tile must be square, not {width}x{height} px");
		#[expect(
			clippy::cast_possible_truncation,
			reason = "heights fit an f32 to well below a millimetre"
		)]
		let meters = match image {
			DynamicImage::ImageRgb8(image) => image.pixels().map(|p| decode_elevation(encoding, p.0) as f32).collect(),
			DynamicImage::ImageRgba8(image) => image
				.pixels()
				.map(|p| match (p.0, missing) {
					([_, _, _, 0], Missing::Nan) => f32::NAN,
					([r, g, b, _], _) => decode_elevation(encoding, [r, g, b]) as f32,
				})
				.collect(),
			_ => bail!("a DEM tile must be an RGB8 or RGBA8 image"),
		};
		Ok(Heights { size: width, meters })
	}

	fn at(&self, x: u32, y: u32) -> f32 {
		self.meters[(y * self.size + x) as usize]
	}

	/// The heights with a border taken from `neighbours`, row by row,
	/// `(size + 2 · width)²` of them. `neighbours[dy + 1][dx + 1]` is the tile
	/// `dx` across and `dy` down.
	fn with_border(&self, neighbours: &[[Option<Arc<Edges>>; 3]; 3], border: Border) -> Vec<f32> {
		let size = self.size;
		let width = border.width;
		let side = size + 2 * width;
		// Where row or column `g` of the bordered grid comes from: which tile
		// (0 before this one, 1 this one, 2 after it), and where in that tile.
		// A tile narrower than the border repeats its outermost pixel.
		let from = |g: u32| {
			if g < width {
				(0, (size + g).saturating_sub(width))
			} else if g < width + size {
				(1, g - width)
			} else {
				(2, (g - width - size).min(size - 1))
			}
		};
		// The pixel of this tile nearest to row or column `g`.
		let nearest = |g: u32| g.saturating_sub(width).min(size - 1);
		let mut grid = Vec::with_capacity(side as usize * side as usize);
		for gy in 0..side {
			let (ty, y) = from(gy);
			for gx in 0..side {
				let (tx, x) = from(gx);
				let neighbour = if (tx, ty) == (1, 1) {
					None
				} else {
					neighbours[ty][tx].as_deref().filter(|n| n.size == size)
				};
				grid.push(match neighbour {
					Some(n) => n.at(x, y),
					None if (tx, ty) == (1, 1) => self.at(x, y),
					None => match border.missing {
						Missing::RepeatEdge => self.at(nearest(gx), nearest(gy)),
						Missing::Nan => f32::NAN,
					},
				});
			}
		}
		grid
	}
}

/// The outermost heights of a tile, as deep as the border is wide: all that
/// drawing its neighbours takes from it, and for one pixel a 128th of its
/// heights at 512 px.
#[derive(Debug)]
struct Edges {
	size: u32,
	/// How many rows and columns of each edge are kept.
	depth: u32,
	top: Vec<f32>,
	bottom: Vec<f32>,
	left: Vec<f32>,
	right: Vec<f32>,
}

impl Edges {
	fn of(heights: &Heights, border: Border) -> Edges {
		let size = heights.size;
		let depth = border.width.min(size);
		// The heights of a block, row by row.
		let block = |xs: Range<u32>, ys: Range<u32>| -> Vec<f32> {
			ys.flat_map(|y| xs.clone().map(move |x| heights.at(x, y))).collect()
		};
		Edges {
			size,
			depth,
			top: block(0..size, 0..depth),
			bottom: block(0..size, size - depth..size),
			left: block(0..depth, 0..size),
			right: block(size - depth..size, 0..size),
		}
	}

	/// The height at `(x, y)`, which lies on the edge.
	fn at(&self, x: u32, y: u32) -> f32 {
		let Edges { size, depth, .. } = *self;
		let inner = size - depth;
		if y < depth {
			self.top[(y * size + x) as usize]
		} else if y >= inner {
			self.bottom[((y - inner) * size + x) as usize]
		} else if x < depth {
			self.left[(y * depth + x) as usize]
		} else {
			debug_assert!(x >= inner, "({x}, {y}) is not on the edge");
			self.right[(y * depth + x - inner) as usize]
		}
	}

	fn weight(&self) -> u32 {
		16 * self.size * self.depth + 64
	}
}

/// The coordinates around `coord`, `[dy + 1][dx + 1]`: wrapping around the
/// antimeridian, and `None` beyond the poles.
fn neighbour_coords(coord: &TileCoord) -> [[Option<TileCoord>; 3]; 3] {
	let count = i64::from(1u32 << coord.level);
	[-1i64, 0, 1].map(|dy| {
		[-1i64, 0, 1].map(|dx| {
			let y = i64::from(coord.y) + dy;
			let x = (i64::from(coord.x) + dx).rem_euclid(count);
			#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "within 0..count")]
			(0..count)
				.contains(&y)
				.then(|| TileCoord::new(coord.level, x as u32, y as u32).ok())
				.flatten()
		})
	})
}

/// A DEM source whose tiles are drawn from their heights and a border of
/// their neighbours' heights. Across the antimeridian the neighbour wraps
/// around; where there is none, at the poles or the edge of the data,
/// [`Border::missing`] says what stands in for it.
#[derive(Clone)]
pub struct Neighbourhood {
	inner: Arc<Inner>,
}

struct Inner {
	/// The operation's name, for its errors.
	name: &'static str,
	source: Box<dyn TileSource>,
	encoding: DemEncoding,
	border: Border,
	draw: Box<Draw>,
	/// The size of the source's tiles, declared or measured.
	tile_size: TileSize,
	/// Decoded source tiles; `None` is a tile the source lacks.
	heights: Cache<TileCoord, Option<Arc<Heights>>>,
	/// The edges of decoded source tiles, kept long after their heights, so
	/// that a chunk finds the edges of the chunks before it rather than reading
	/// them again; `None` is a tile the source lacks.
	edges: Cache<TileCoord, Option<Arc<Edges>>>,
	/// Which requests wait for which entry of `heights` (#265).
	shared: SharedWork<TileCoord>,
	/// Permits for the chunks whose heights are held, `CHUNKS_HELD` of them.
	chunks: Arc<Semaphore>,
	/// The chunks being read, by the cell of the chunk grid they lie in: a
	/// tile in one of them is waited for rather than read a second time.
	reading: Mutex<HashMap<(u8, u32, u32), Vec<ChunkRead>>>,
	/// Numbers the entries of `reading`.
	reads_started: AtomicU64,
	runtime: TilesRuntime,
}

/// A chunk being read, which those waiting for it watch.
struct ChunkRead {
	id: u64,
	bbox: TileBBox,
	done: watch::Receiver<()>,
}

/// Registers a chunk as being read, until it is dropped.
struct Reading {
	neighbourhood: Neighbourhood,
	cell: (u8, u32, u32),
	id: u64,
	_done: watch::Sender<()>,
}

impl Drop for Reading {
	fn drop(&mut self) {
		let mut reading = self.neighbourhood.inner.reading.lock().expect("poisoned mutex");
		if let Some(reads) = reading.get_mut(&self.cell) {
			reads.retain(|read| read.id != self.id);
			if reads.is_empty() {
				reading.remove(&self.cell);
			}
		}
	}
}

impl std::fmt::Debug for Neighbourhood {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Neighbourhood")
			.field("encoding", &self.inner.encoding)
			.field("tile_size", &self.inner.tile_size)
			.finish_non_exhaustive()
	}
}

impl Neighbourhood {
	/// Reads `source` as DEM tiles of `encoding` and draws each with `draw`,
	/// which gets the tile's heights with `border` around them. `name` is the
	/// operation's, for the errors it records.
	pub async fn new(
		name: &'static str,
		source: Box<dyn TileSource>,
		encoding: DemEncoding,
		border: Border,
		runtime: TilesRuntime,
		draw: Box<Draw>,
	) -> Result<Neighbourhood> {
		Self::with_cache(name, source, encoding, border, runtime, draw, CACHE_BYTES).await
	}

	/// As [`Neighbourhood::new`], with a cache of `cache_bytes`, so that a test
	/// can fill the cache without decoding half a gigabyte.
	async fn with_cache(
		name: &'static str,
		source: Box<dyn TileSource>,
		encoding: DemEncoding,
		border: Border,
		runtime: TilesRuntime,
		draw: Box<Draw>,
		cache_bytes: u64,
	) -> Result<Neighbourhood> {
		// The size of a chunk follows from the size of a tile, which a source
		// need not declare. Mapterhorn's planet does not, and its tiles of
		// 512 px were read in chunks meant for 256 px, four times as many bytes
		// as the cache was sized for.
		let tile_size = match source.tilejson().tile_size {
			Some(size) => size,
			None => source.measure_tile_size().await?.unwrap_or(TileSize::Size256),
		};

		// Both caches are LRU, not moka's default TinyLFU: a tile just read has
		// been used less often than the tiles of finished chunks, so TinyLFU
		// would turn it away once the cache is full, and its chunk would read it
		// again.
		Ok(Neighbourhood {
			inner: Arc::new(Inner {
				name,
				source,
				encoding,
				border,
				draw,
				tile_size,
				heights: Cache::builder()
					.max_capacity(cache_bytes)
					.eviction_policy(EvictionPolicy::lru())
					.weigher(|_, heights: &Option<Arc<Heights>>| {
						heights
							.as_ref()
							.map_or(256, |h| u32::try_from(h.meters.len() * 4).unwrap_or(u32::MAX))
					})
					.build(),
				edges: Cache::builder()
					.max_capacity(EDGES_BYTES * u64::from(border.width))
					.eviction_policy(EvictionPolicy::lru())
					.weigher(|_, edges: &Option<Arc<Edges>>| edges.as_ref().map_or(256, |e| e.weight()))
					.build(),
				shared: SharedWork::new(),
				chunks: Arc::new(Semaphore::new(CHUNKS_HELD)),
				reading: Mutex::default(),
				reads_started: AtomicU64::new(0),
				runtime,
			}),
		})
	}

	/// The DEM source the heights are read from.
	pub fn source(&self) -> &dyn TileSource {
		self.inner.source.as_ref()
	}

	/// The encoding the heights are decoded with.
	pub fn encoding(&self) -> DemEncoding {
		self.inner.encoding
	}

	/// The decoded heights of the source tile at `coord`, read once for all
	/// the tiles that need them.
	async fn heights(&self, coord: TileCoord) -> Result<Option<Arc<Heights>>> {
		let inner = &self.inner;
		inner
			.shared
			.run(coord, || {
				inner.heights.try_get_with(coord, async move {
					let Some(tile) = inner.source.tile(&coord).await? else {
						return Ok(None);
					};
					let (encoding, missing) = (inner.encoding, inner.border.missing);
					let heights =
						versatiles_core::stage::spawn_blocking(move || Heights::decode(coord, tile, encoding, missing))
							.await
							.map_err(|e| anyhow!("decoding task failed: {e}"))??;
					Ok(Some(Arc::new(heights)))
				})
			})
			.await
	}

	/// The edges of the source tile at `coord`.
	async fn edges(&self, coord: TileCoord) -> Result<Option<Arc<Edges>>> {
		if let Some(edges) = self.inner.edges.get(&coord).await {
			return Ok(edges);
		}
		let border = self.inner.border;
		let edges = self
			.heights(coord)
			.await?
			.map(|heights| Arc::new(Edges::of(&heights, border)));
		self.inner.edges.insert(coord, edges.clone()).await;
		Ok(edges)
	}

	/// The tile at `coord`, drawn from its heights and its neighbours' edges,
	/// or `None` where the source has no tile or there is nothing to draw.
	pub async fn tile(&self, coord: TileCoord) -> Result<Option<Tile>> {
		let Some(center) = self.heights(coord).await? else {
			return Ok(None);
		};
		// At zoom 0 the tile is its own neighbour across the antimeridian,
		// which the cache answers like any other.
		let coords: Vec<Option<TileCoord>> = neighbour_coords(&coord).into_iter().flatten().collect();
		let found = try_join_all(coords.iter().map(|c| async move {
			match c {
				Some(c) => self.edges(*c).await,
				None => Ok(None),
			}
		}))
		.await?;
		let mut neighbours: [[Option<Arc<Edges>>; 3]; 3] = Default::default();
		for (i, edges) in found.into_iter().enumerate() {
			neighbours[i / 3][i % 3] = edges;
		}

		let inner = Arc::clone(&self.inner);
		let tile = versatiles_core::stage::spawn_blocking(move || {
			let grid = center.with_border(&neighbours, inner.border);
			(inner.draw)(&grid, center.size, &coord)
		})
		.await
		.map_err(|e| anyhow!("drawing task failed: {e}"))??;
		Ok(tile)
	}

	/// The cell of the chunk grid `coord` lies in.
	fn cell(&self, coord: &TileCoord) -> (u8, u32, u32) {
		let side = self.chunk_tiles_per_side();
		(coord.level, coord.x / side, coord.y / side)
	}

	/// Registers `chunk` as being read, until the guard is dropped.
	fn start_reading(&self, chunk: TileBBox) -> Option<Reading> {
		let first = chunk.iter_coords().next()?;
		let cell = self.cell(&first);
		let id = self.inner.reads_started.fetch_add(1, Ordering::Relaxed);
		let (done, watched) = watch::channel(());
		let read = ChunkRead {
			id,
			bbox: chunk,
			done: watched,
		};
		self
			.inner
			.reading
			.lock()
			.expect("poisoned mutex")
			.entry(cell)
			.or_default()
			.push(read);
		Some(Reading {
			neighbourhood: self.clone(),
			cell,
			id,
			_done: done,
		})
	}

	/// What the chunks being read hold of `coords`, to wait for.
	fn reads_of(&self, coords: &[TileCoord]) -> Vec<watch::Receiver<()>> {
		let reading = self.inner.reading.lock().expect("poisoned mutex");
		let mut ids = HashSet::new();
		let mut found = Vec::new();
		for coord in coords {
			for read in reading.get(&self.cell(coord)).into_iter().flatten() {
				if read.bbox.includes_coord(coord) && ids.insert(read.id) {
					found.push(read.done.clone());
				}
			}
		}
		found
	}

	/// The tiles around `chunk` whose edges drawing it takes.
	fn ring(chunk: &TileBBox) -> Vec<TileCoord> {
		let mut ring = HashSet::new();
		for coord in chunk.iter_coords() {
			for neighbour in neighbour_coords(&coord).into_iter().flatten().flatten() {
				if !chunk.includes_coord(&neighbour) {
					ring.insert(neighbour);
				}
			}
		}
		ring.into_iter().collect()
	}

	/// Reads `chunk` with one request to the source and caches its heights and
	/// edges, then reads the edges of its ring, except those of the chunk read
	/// next, `next`, and of the chunks being read: drawing the chunk waits for
	/// those. The rest, typically a row along the bottom, is one request more.
	///
	/// `reading` registers the chunk as being read until this returns; it is
	/// taken before the task that runs this is spawned, so that the chunk
	/// before this one cannot miss it.
	async fn prefetch(&self, chunk: TileBBox, next: Option<TileBBox>, reading: Option<Reading>) -> Result<()> {
		let inner = &self.inner;
		let _reading = reading;

		if chunk.iter_coords().any(|coord| !inner.heights.contains_key(&coord)) {
			let (encoding, missing) = (inner.encoding, inner.border.missing);
			let mut decoded = inner
				.source
				.tile_stream(chunk)
				.await?
				.map_parallel_try(move |coord, tile| Heights::decode(coord, tile, encoding, missing));
			let mut arrived = HashSet::new();
			while let Some((coord, heights)) = decoded.next().await {
				arrived.insert(coord);
				if !inner.heights.contains_key(&coord) {
					let heights = Arc::new(heights?);
					let edges = Arc::new(Edges::of(&heights, inner.border));
					inner.edges.insert(coord, Some(edges)).await;
					inner.heights.insert(coord, Some(heights)).await;
				}
			}
			let absent: Vec<TileCoord> = chunk.iter_coords().filter(|coord| !arrived.contains(coord)).collect();
			for coord in absent {
				if !inner.heights.contains_key(&coord) {
					inner.heights.insert(coord, None).await;
					inner.edges.insert(coord, None).await;
				}
			}
		}

		let ring: Vec<TileCoord> = Self::ring(&chunk)
			.into_iter()
			.filter(|coord| !next.is_some_and(|next| next.includes_coord(coord)))
			.collect();
		self.read_edges(ring, false).await
	}

	/// Caches the edges of `coords`, reading those not cached yet in as few
	/// requests as their arrangement allows. A tile in a chunk being read is
	/// waited for if `wait` is set, and otherwise left to that chunk.
	async fn read_edges(&self, coords: Vec<TileCoord>, wait: bool) -> Result<()> {
		let inner = &self.inner;
		let mut wanted: Vec<TileCoord> = coords
			.into_iter()
			.filter(|coord| !inner.edges.contains_key(coord))
			.collect();
		let reads = self.reads_of(&wanted);
		if wait {
			for mut read in reads {
				// Errs once the read is over, which is what is waited for.
				let _ = read.changed().await;
			}
		} else if !reads.is_empty() {
			let reading = inner.reading.lock().expect("poisoned mutex");
			wanted.retain(|coord| {
				!reading
					.get(&self.cell(coord))
					.is_some_and(|reads| reads.iter().any(|read| read.bbox.includes_coord(coord)))
			});
		}

		let mut unread = Vec::new();
		for coord in wanted {
			if inner.edges.contains_key(&coord) {
				continue;
			}
			match inner.heights.get(&coord).await {
				Some(heights) => {
					let edges = heights.map(|heights| Arc::new(Edges::of(&heights, inner.border)));
					inner.edges.insert(coord, edges).await;
				}
				None => unread.push(coord),
			}
		}

		let (encoding, border) = (inner.encoding, inner.border);
		try_join_all(strips(&unread)?.into_iter().map(|strip| async move {
			let mut decoded = inner
				.source
				.tile_stream(strip)
				.await?
				.map_parallel_try(move |coord, tile| {
					Heights::decode(coord, tile, encoding, border.missing).map(|heights| Edges::of(&heights, border))
				});
			let mut arrived = HashSet::new();
			while let Some((coord, edges)) = decoded.next().await {
				arrived.insert(coord);
				inner.edges.insert(coord, Some(Arc::new(edges?))).await;
			}
			let absent: Vec<TileCoord> = strip.iter_coords().filter(|coord| !arrived.contains(coord)).collect();
			for coord in absent {
				inner.edges.insert(coord, None).await;
			}
			Ok::<_, anyhow::Error>(())
		}))
		.await?;
		Ok(())
	}

	/// The tiles of `chunk`, read already.
	async fn draw_chunk(&self, chunk: TileBBox) -> Vec<(TileCoord, Tile)> {
		let inner = &self.inner;
		let runtime = &inner.runtime;
		if let Err(error) = self.read_edges(Self::ring(&chunk), true).await {
			runtime.record_error(&format!("{} reading around {chunk:?}", inner.name), &error);
			return Vec::new();
		}
		let coords: Vec<TileCoord> = chunk.iter_coords().collect();
		let tiles = stream::iter(coords.clone())
			.map(|coord| async move { (coord, self.tile(coord).await) })
			.buffer_unordered(ConcurrencyLimits::default().cpu_bound)
			.filter_map(|(coord, result)| async move {
				match result {
					Ok(tile) => tile.map(|tile| (coord, tile)),
					Err(error) => {
						runtime.record_error(&format!("{} tile {}", inner.name, coord.to_json()), &error);
						None
					}
				}
			})
			.collect()
			.await;
		// Their neighbours take their edges, from the other cache. Left in this
		// one, they would look used more recently than the chunks read ahead,
		// and LRU would drop those instead.
		for coord in coords {
			inner.heights.invalidate(&coord).await;
		}
		tiles
	}

	/// Tiles one side of a chunk spans, smaller for larger tiles so that a
	/// chunk takes about the same memory.
	fn chunk_tiles_per_side(&self) -> u32 {
		let size = u32::from(self.inner.tile_size.size());
		(CHUNK_TILES_AT_256 * 256 / size.max(1)).clamp(4, CHUNK_TILES_AT_256)
	}

	/// The tiles of `bbox`. Reads up to `CHUNKS_AHEAD` chunks ahead of the
	/// `CHUNKS_DRAWING` being drawn, each in a task of its own so that it goes
	/// on while the stream waits for drawing.
	pub fn tile_stream(&self, bbox: TileBBox) -> TileStream<'static, Tile> {
		let chunks: Vec<TileBBox> = bbox.iter_grid(self.chunk_tiles_per_side()).collect();
		let jobs: Vec<(TileBBox, Option<TileBBox>)> = chunks
			.iter()
			.enumerate()
			.map(|(i, chunk)| (*chunk, chunks.get(i + 1).copied()))
			.collect();

		let reader = self.clone();
		let drawer = self.clone();
		let tiles = stream::iter(jobs)
			// One chunk after the other, so that a stream waiting for a permit
			// holds permits only of chunks before the one it waits for.
			.then(move |(chunk, next)| {
				let this = reader.clone();
				async move {
					let permit = Arc::clone(&this.inner.chunks).acquire_owned().await;
					let reading = this.start_reading(chunk);
					let read = versatiles_core::stage::spawn(
						CancelToken::current().scope(async move { this.prefetch(chunk, next, reading).await }),
					);
					(chunk, permit, read)
				}
			})
			.map(|(chunk, permit, read)| async move { (chunk, permit, read.await) })
			.buffered(CHUNKS_AHEAD)
			.map(move |(chunk, permit, read)| {
				let this = drawer.clone();
				async move {
					// Held until the chunk is drawn, so that its heights stay in
					// the cache until they are used. The semaphore is never closed.
					let Ok(_permit) = permit else {
						return Vec::new();
					};
					let error = match read {
						Ok(Ok(())) => return this.draw_chunk(chunk).await,
						Ok(Err(error)) => error,
						Err(error) => anyhow!("the reading task failed: {error}"),
					};
					this
						.inner
						.runtime
						.record_error(&format!("{} reading {chunk:?}", this.inner.name), &error);
					Vec::new()
				}
			})
			.buffer_unordered(CHUNKS_DRAWING)
			.flat_map(stream::iter);
		TileStream::from_stream(Box::pin(tiles))
	}
}

/// Boxes that cover `coords` and nothing else: runs side by side in a row,
/// then runs one above the other in a column for the rest. The ring of a
/// chunk comes out as up to four strips.
fn strips(coords: &[TileCoord]) -> Result<Vec<TileBBox>> {
	let mut sorted = coords.to_vec();
	sorted.sort_by_key(|coord| (coord.level, coord.y, coord.x));
	sorted.dedup();

	let mut strips = Vec::new();
	let mut single = Vec::new();
	for run in sorted.chunk_by(|a, b| a.level == b.level && a.y == b.y && a.x + 1 == b.x) {
		let (first, last) = (run[0], run[run.len() - 1]);
		if run.len() > 1 {
			strips.push(TileBBox::from_min_and_max(
				first.level,
				first.x,
				first.y,
				last.x,
				last.y,
			)?);
		} else {
			single.push(first);
		}
	}
	single.sort_by_key(|coord| (coord.level, coord.x, coord.y));
	for run in single.chunk_by(|a, b| a.level == b.level && a.x == b.x && a.y + 1 == b.y) {
		let (first, last) = (run[0], run[run.len() - 1]);
		strips.push(TileBBox::from_min_and_max(
			first.level,
			first.x,
			first.y,
			last.x,
			last.y,
		)?);
	}
	Ok(strips)
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicU32, Ordering};

	use async_trait::async_trait;
	use futures::TryStreamExt;
	use imageproc::image::{Rgb, RgbImage, Rgba, RgbaImage};
	use versatiles_container::{SourceType, TileSourceMetadata};
	use versatiles_core::{TileFormat, TileJSON, TilePyramid};

	use super::*;
	use crate::helpers::dummy_image_source::DummyImageSource;

	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "test values fit 24 bits, and each byte is masked out of them"
	)]
	fn terrarium(meters: f64) -> [u8; 3] {
		let raw = ((meters + 32768.0) * 256.0).round() as u32;
		[(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
	}

	/// Draws a blank tile of one pixel, for tests that look only at what is
	/// read.
	fn draw_nothing() -> Box<Draw> {
		Box::new(|_, _, _| Tile::from_image(DynamicImage::ImageRgb8(RgbImage::new(1, 1)), TileFormat::PNG).map(Some))
	}

	/// Tile side of the sources that count their reads, small so that a test
	/// can fill the cache cheaply.
	const COUNTED_SIZE: u32 = 64;

	/// Chunks along each side of the area of `Counted`.
	const COUNTED_CHUNKS: u32 = 4;

	/// What a `Counted` source has seen.
	#[derive(Debug)]
	struct Counts {
		/// Tiles handed out.
		reads: AtomicU32,
		/// Requests open now, and the most at once.
		open: AtomicU32,
		widest: AtomicU32,
	}

	impl Counts {
		const fn new() -> Self {
			Counts {
				reads: AtomicU32::new(0),
				open: AtomicU32::new(0),
				widest: AtomicU32::new(0),
			}
		}
	}

	/// A source of 4 × 4 chunks of tiles that counts what it is asked for.
	/// Each request takes a moment, as with a remote source.
	#[derive(Debug)]
	struct Counted {
		inner: DummyImageSource,
		counts: &'static Counts,
	}

	impl Counted {
		fn bbox() -> TileBBox {
			let side = COUNTED_CHUNKS * CHUNK_TILES_AT_256;
			TileBBox::from_min_and_max(8, 64, 64, 64 + side - 1, 64 + side - 1).unwrap()
		}

		/// A neighbourhood of this source, with a cache that holds the chunks
		/// held and one more: about 2.3 times less than they need together.
		async fn neighbourhood(counts: &'static Counts) -> Result<Neighbourhood> {
			let mut inner = DummyImageSource::new(
				move |coord| {
					counts.reads.fetch_add(1, Ordering::Relaxed);
					let mut image = RgbImage::new(COUNTED_SIZE, COUNTED_SIZE);
					for (x, y, pixel) in image.enumerate_pixels_mut() {
						pixel.0 = terrarium(f64::from(x + y + coord.x));
					}
					Tile::from_image(DynamicImage::ImageRgb8(image), TileFormat::PNG).ok()
				},
				TileFormat::PNG,
				Some(TilePyramid::from_tile_coords(Self::bbox().iter_coords())),
			)?;
			inner.tilejson_mut().tile_schema = Some(super::super::encoding::to_tile_schema(DemEncoding::Terrarium));

			let chunk_bytes = u64::from(CHUNK_TILES_AT_256 * CHUNK_TILES_AT_256 * COUNTED_SIZE * COUNTED_SIZE * 4);
			let neighbourhood = Neighbourhood::with_cache(
				"test",
				Box::new(Counted { inner, counts }),
				DemEncoding::Terrarium,
				Border::WINDOW_3X3,
				TilesRuntime::default(),
				draw_nothing(),
				chunk_bytes * (CHUNKS_HELD as u64 + 1),
			)
			.await?;
			// Building measures the tile size, which the source does not declare.
			counts.reads.store(0, Ordering::Relaxed);
			counts.widest.store(0, Ordering::Relaxed);
			Ok(neighbourhood)
		}
	}

	#[async_trait]
	impl TileSource for Counted {
		fn source_type(&self) -> Arc<SourceType> {
			self.inner.source_type()
		}
		fn metadata(&self) -> &TileSourceMetadata {
			self.inner.metadata()
		}
		fn tilejson(&self) -> &TileJSON {
			self.inner.tilejson()
		}
		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			let open = self.counts.open.fetch_add(1, Ordering::Relaxed) + 1;
			self.counts.widest.fetch_max(open, Ordering::Relaxed);
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			let tiles = self.inner.tile_stream(bbox).await?.to_vec().await;
			self.counts.open.fetch_sub(1, Ordering::Relaxed);
			Ok(TileStream::from_vec(tiles))
		}
	}

	/// A stream reads each tile once, and at most the row below each chunk a
	/// second time, ahead of the chunk below: along each of 3 rows of chunks,
	/// 17 + 18 + 18 + 17 tiles, cut off where the source ends. Fewer where the
	/// chunk below is being read already. Reading each chunk with its ring, as
	/// before #310, read 4,900 tiles.
	#[tokio::test]
	async fn a_stream_reads_each_tile_once_and_at_most_a_row_per_chunk_again() -> Result<()> {
		static COUNTS: Counts = Counts::new();
		let neighbourhood = Counted::neighbourhood(&COUNTS).await?;

		let tiles = neighbourhood.tile_stream(Counted::bbox()).to_vec().await;
		assert_eq!(tiles.len() as u64, Counted::bbox().count_tiles());
		let reads = COUNTS.reads.load(Ordering::Relaxed);
		assert!((64 * 64..=64 * 64 + 3 * 70).contains(&reads), "{reads} reads");
		Ok(())
	}

	/// Many streams at once, as a writer buffering small blocks opens them,
	/// read no more together than reading each chunk with its ring would, and
	/// their chunks still fit the cache. Before they shared the chunks held,
	/// such streams read about twice as much.
	#[tokio::test(flavor = "multi_thread")]
	async fn streams_opened_at_once_read_no_more_than_every_ring() -> Result<()> {
		static COUNTS: Counts = Counts::new();
		let neighbourhood = Counted::neighbourhood(&COUNTS).await?;

		let blocks: Vec<TileBBox> = Counted::bbox().iter_grid(CHUNK_TILES_AT_256).collect();
		let counts: Vec<usize> = stream::iter(blocks)
			.map(|block| {
				let neighbourhood = neighbourhood.clone();
				async move { Ok::<_, anyhow::Error>(neighbourhood.tile_stream(block).to_vec().await.len()) }
			})
			.buffer_unordered(16)
			.try_collect()
			.await?;
		assert_eq!(counts.iter().sum::<usize>() as u64, Counted::bbox().count_tiles());
		let reads = COUNTS.reads.load(Ordering::Relaxed);
		assert!((64 * 64..=70 * 70).contains(&reads), "{reads} reads");
		Ok(())
	}

	/// Chunks are read ahead of the ones being drawn, so that a remote source
	/// is read while the cores draw (#310). Before, two chunks were read and
	/// then drawn, one pair after the other.
	#[tokio::test(flavor = "multi_thread")]
	async fn chunks_are_read_ahead_of_drawing() -> Result<()> {
		static COUNTS: Counts = Counts::new();
		let neighbourhood = Counted::neighbourhood(&COUNTS).await?;

		neighbourhood.tile_stream(Counted::bbox()).to_vec().await;
		let widest = COUNTS.widest.load(Ordering::Relaxed);
		assert!(
			usize::try_from(widest)? >= CHUNKS_AHEAD,
			"at most {widest} requests at once"
		);
		Ok(())
	}

	/// A source that does not declare its tile size gets chunks for the size
	/// of its tiles, measured, not for 256 px: Mapterhorn's planet declares
	/// none, and its chunks of 512 px tiles were four times too large.
	#[rstest::rstest]
	#[case::declared_512(512, Some(512), 8)]
	#[case::measured_512(512, None, 8)]
	#[case::measured_256(256, None, 16)]
	#[tokio::test]
	async fn chunks_follow_the_size_of_the_tiles(
		#[case] size: u32,
		#[case] declared: Option<u32>,
		#[case] side: u32,
	) -> Result<()> {
		let mut source = DummyImageSource::new(
			move |_| Tile::from_image(DynamicImage::ImageRgb8(RgbImage::new(size, size)), TileFormat::PNG).ok(),
			TileFormat::PNG,
			Some(TilePyramid::new_full_up_to(2)),
		)?;
		if let Some(declared) = declared {
			source.tilejson_mut().set_tile_size(declared)?;
		} else {
			assert!(source.tilejson().tile_size.is_none());
		}
		let neighbourhood = Neighbourhood::new(
			"test",
			Box::new(source),
			DemEncoding::Terrarium,
			Border::WINDOW_3X3,
			TilesRuntime::default(),
			draw_nothing(),
		)
		.await?;
		assert_eq!(neighbourhood.chunk_tiles_per_side(), side);
		Ok(())
	}

	/// The ring of a chunk is read as its four sides, corners included.
	#[test]
	fn the_ring_of_a_chunk_comes_out_as_four_strips() -> Result<()> {
		let chunk = TileBBox::from_min_and_max(8, 16, 16, 31, 31)?;
		let mut strips: Vec<String> = strips(&Neighbourhood::ring(&chunk))?
			.into_iter()
			.map(|strip| {
				format!(
					"{}x{} at {},{}",
					strip.width(),
					strip.height(),
					strip.x_min().unwrap(),
					strip.y_min().unwrap()
				)
			})
			.collect();
		strips.sort();
		assert_eq!(
			strips,
			["18x1 at 15,15", "18x1 at 15,32", "1x16 at 15,16", "1x16 at 32,16"]
		);
		Ok(())
	}

	#[test]
	fn neighbours_wrap_around_the_antimeridian_and_stop_at_the_poles() -> Result<()> {
		let west_edge = neighbour_coords(&TileCoord::new(2, 0, 0)?);
		assert_eq!(west_edge[1][0], Some(TileCoord::new(2, 3, 0)?));
		assert_eq!(west_edge[0], [None, None, None]);
		assert_eq!(west_edge[2][2], Some(TileCoord::new(2, 1, 1)?));

		let world = neighbour_coords(&TileCoord::new(0, 0, 0)?);
		assert_eq!(world[1], [Some(TileCoord::new(0, 0, 0)?); 3]);
		Ok(())
	}

	/// The border comes from the neighbours where they exist, and repeats the
	/// tile's own edge where they do not.
	#[test]
	fn the_border_comes_from_the_neighbours_or_repeats_the_edge() {
		let heights = |base: f32| Heights {
			size: 2,
			meters: vec![base, base + 1.0, base + 2.0, base + 3.0],
		};
		let center = heights(0.0);
		let mut neighbours: [[Option<Arc<Edges>>; 3]; 3] = Default::default();
		neighbours[1][2] = Some(Arc::new(Edges::of(&heights(10.0), Border::WINDOW_3X3)));
		let grid = center.with_border(&neighbours, Border::WINDOW_3X3);
		#[rustfmt::skip]
		assert_eq!(grid, [
			0.0, 0.0, 1.0,  1.0,
			0.0, 0.0, 1.0, 10.0,
			2.0, 2.0, 3.0, 12.0,
			2.0, 2.0, 3.0,  3.0,
		]);
	}

	/// A border of any width holds the pixels that lie around the tile in the
	/// surface its neighbours are cut from, corners included.
	#[rstest::rstest]
	#[case(1)]
	#[case(2)]
	#[case(3)]
	#[case(4)]
	fn a_wider_border_continues_the_surface(#[case] width: u32) {
		const SIZE: u32 = 4;
		// The height at a pixel counted from 3 tiles up and left of the center.
		#[expect(clippy::cast_precision_loss, reason = "small test values")]
		let surface = |x: u32, y: u32| (100 * y + x) as f32;
		let tile = |tx: u32, ty: u32| Heights {
			size: SIZE,
			meters: (0..SIZE * SIZE)
				.map(|i| surface(tx * SIZE + i % SIZE, ty * SIZE + i / SIZE))
				.collect(),
		};
		let border = Border {
			width,
			missing: Missing::RepeatEdge,
		};
		let neighbours = [0, 1, 2].map(|ty| [0, 1, 2].map(|tx| Some(Arc::new(Edges::of(&tile(tx, ty), border)))));

		let grid = tile(1, 1).with_border(&neighbours, border);
		let side = SIZE + 2 * width;
		let expected: Vec<f32> = (0..side * side)
			.map(|i| surface(SIZE - width + i % side, SIZE - width + i / side))
			.collect();
		assert_eq!(grid, expected);
	}

	/// With [`Missing::Nan`], only the pixels of the neighbours there are have
	/// a height.
	#[test]
	fn a_missing_neighbour_can_be_left_missing() {
		let border = Border {
			width: 1,
			missing: Missing::Nan,
		};
		let pixel = |meters: f32| Heights {
			size: 1,
			meters: vec![meters],
		};
		let mut neighbours: [[Option<Arc<Edges>>; 3]; 3] = Default::default();
		neighbours[1][2] = Some(Arc::new(Edges::of(&pixel(3.0), border)));
		let grid = pixel(2.0).with_border(&neighbours, border);
		assert_eq!(grid[4..6], [2.0, 3.0]);
		assert_eq!(grid.iter().filter(|height| height.is_nan()).count(), 7);
	}

	/// A tile narrower than the border is no reason to panic: its outermost
	/// pixel is repeated.
	#[test]
	fn a_tile_narrower_than_the_border_repeats_its_pixels() {
		let border = Border {
			width: 2,
			missing: Missing::RepeatEdge,
		};
		let pixel = |meters: f32| Heights {
			size: 1,
			meters: vec![meters],
		};
		let mut neighbours: [[Option<Arc<Edges>>; 3]; 3] = Default::default();
		neighbours[1][0] = Some(Arc::new(Edges::of(&pixel(1.0), border)));
		neighbours[1][2] = Some(Arc::new(Edges::of(&pixel(3.0), border)));
		let grid = pixel(2.0).with_border(&neighbours, border);
		assert_eq!(grid.len(), 25);
		assert_eq!(grid[10..15], [1.0, 1.0, 2.0, 3.0, 3.0]);
	}

	#[test]
	fn heights_are_decoded_from_rgb_and_rgba() -> Result<()> {
		let rgb = Tile::from_image(
			DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb(terrarium(12.5)))),
			TileFormat::PNG,
		)?;
		let heights = Heights::decode(TileCoord::new(0, 0, 0)?, rgb, DemEncoding::Terrarium, Missing::Nan)?;
		assert_eq!(heights.meters, [12.5; 4]);

		let rgba = Tile::from_image(
			DynamicImage::ImageRgba8(DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb(terrarium(-3.0)))).to_rgba8()),
			TileFormat::PNG,
		)?;
		let heights = Heights::decode(TileCoord::new(0, 0, 0)?, rgba, DemEncoding::Terrarium, Missing::Nan)?;
		assert_eq!(heights.meters, [-3.0; 4]);
		Ok(())
	}

	/// A transparent pixel has a colour, but not necessarily a height. One that
	/// is only partly transparent has both.
	#[test]
	fn transparent_pixels_can_be_left_missing() -> Result<()> {
		let decode = |missing| -> Result<Vec<f32>> {
			let mut image = RgbaImage::new(2, 2);
			for (pixel, (meters, alpha)) in image.pixels_mut().zip([(1.0, 255), (2.0, 1), (3.0, 0), (4.0, 255)]) {
				let [r, g, b] = terrarium(meters);
				*pixel = Rgba([r, g, b, alpha]);
			}
			let tile = Tile::from_image(DynamicImage::ImageRgba8(image), TileFormat::PNG)?;
			Ok(Heights::decode(TileCoord::new(0, 0, 0)?, tile, DemEncoding::Terrarium, missing)?.meters)
		};
		assert_eq!(decode(Missing::RepeatEdge)?, [1.0, 2.0, 3.0, 4.0]);
		let meters = decode(Missing::Nan)?;
		assert!(meters[2].is_nan(), "{meters:?}");
		assert_eq!([meters[0], meters[1], meters[3]], [1.0, 2.0, 4.0]);
		Ok(())
	}
}
