//! # from_stacked_raster operation
//!
//! Combines *multiple* raster tile sources by **alpha‑blending** the tiles for
//! each coordinate.
//!
//! * Sources are evaluated **in the order given** – earlier (first-listed)
//!   sources overlay later ones (the first source is the top/foreground).
//! * Every source **must** produce raster tiles in the *same* resolution.
//!
//! ## `auto_overscale`
//!
//! When enabled, each source is automatically wrapped with [`raster_overscale`](crate::operations::raster::raster_overscale)
//! so that a source missing a tile still contributes, via a tile created
//! from the nearest one it has at a lower zoom level. That holds at every
//! level: a source that ends at different levels in different places
//! contributes everywhere it has data at all.
//!
//! **"All overscaled → empty" policy:** a tile is emitted only where at
//! least one source has a tile of its own. Where every layer would be an
//! upscale, `tile_stream` emits nothing instead of blending N upscaled
//! tiles. This is intentional — a downstream `raster_overscale` on the
//! *blended* output is more efficient (it upscales one blended tile instead
//! of N individual tiles) and produces identical visual results.
//!
//! ## Per-tile code paths
//!
//! For each coordinate, sources are iterated front-to-back (first = foreground).
//! The outcome depends on how many sources produce a tile and their transparency:
//!
//! ### 1. No source has a tile → `None`
//! No output tile is emitted. No processing occurs.
//!
//! ### 2. No source has a tile of its own here → `None`
//! Even if sources deliver created tiles, nothing is emitted where no source
//! has a tile of its own. A downstream `raster_overscale` handles these
//! coordinates more efficiently. Where some source has one, the blend is
//! emitted — also when that tile ends up hidden beneath an opaque upscale.
//!
//! ### 3. Exactly one source has a tile (passthrough)
//! The tile passes through **without decoding or re-encoding** as long as
//! the source format matches the output format (the `change_format` call is
//! a no-op when format matches and no quality override is set).
//!
//! ### 4. First source tile is opaque (short-circuit)
//! When the first (foreground) tile is detected as opaque via `is_opaque()`,
//! iteration stops immediately — no further sources are fetched. The tile is
//! then passed through `change_format` (no-op if formats match).
//! Opacity detection uses fast paths (JPEG is always opaque; PNG/WebP check
//! the header before decoding).
//!
//! ### 5. Multiple sources, foreground is semi-transparent (blending)
//! Each subsequent source tile becomes the background. Blending works
//! bottom-up: the background tile's image is decoded, the accumulated
//! foreground is overlaid onto it via `overlay()`, and the result becomes
//! the new foreground. This **always decodes images** for the blend.
//! Iteration stops early if the accumulated result becomes opaque.
//! After blending, `change_format` re-encodes the tile into the output format.
//!
//! ### 6. Background tile is fully empty (transparent)
//! If a background tile's `is_empty()` returns true, it is skipped and the
//! existing foreground is kept without decoding the background.
//!
//! ## When re-encoding happens
//!
//! `change_format` is called on every output tile. It is a **no-op** when the
//! tile's current format already matches `tile_format` and no quality is
//! given — the encoded blob passes through untouched. Re-encoding only
//! happens when:
//! - The output `format` differs from the source format, or
//! - Blending occurred (the tile now holds a decoded image, not a blob).
//!
//! ## Elevation tiles
//!
//! Sources whose tile schema says their tiles hold heights are stacked only
//! with each other, and only if they share one schema; the result keeps it.
//! A tile that still has to be encoded then gets quality 100, so no height
//! is lost; a tile passed on as it is keeps its bytes.
//!
//! ## `tile_stream` flow
//!
//! 1. **Large bbox splitting** — a bbox larger than 32×32 is answered in
//!    cells of that size, and a cell is only set up when its turn is near.
//! 2. **Spatial filter** — per cell, sources whose pyramid doesn't intersect
//!    it are left out.
//! 3. **All-overscaled check** — if no remaining source has tiles of its own
//!    in the cell, it yields nothing. With sources that create tiles, the
//!    coordinates of the sources' own tiles are listed first, and only those
//!    are blended.
//! 4. **Per-tile dispatch** — each coordinate is processed in parallel via
//!    `tile`, then passed through `change_format`. A source that prefers to be
//!    read by block, such as an overview, is asked once for the whole cell, as
//!    soon as the first coordinate needs it. Cells are as small as its blocks.
//!
//! A stream cannot carry an error. A tile that fails is left out and
//! reported to the runtime, on which a conversion fails once the stream has
//! drained. A single tile asked for through `tile()` is answered with the
//! error itself.

use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, Mutex},
	vec,
};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use futures::{future::try_join_all, stream};
use tokio::sync::OnceCell;
use versatiles_container::{
	SharedTileSource, SourceType, Tile, TileSource, TileSourceMetadata, TilesRuntime, Traversal,
};
use versatiles_core::{TileBBox, TileCoord, TileFormat, TileJSON, TilePyramid, TileSchema, TileStream, TileType};
use versatiles_derive::context;
use versatiles_image::traits::DynamicImageTraitOperation;

use crate::{
	PipelineFactory,
	helpers::tile_format_subset::RasterTileFormat,
	operations::raster::raster_overscale::FillOverscale,
	vpl::{VPLNode, VPLPipeline},
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Blends several raster tile sources into one by alpha-compositing them.
///
/// Unlike `from_stacked`, which picks one source's tile whole, this composites
/// them pixel by pixel, so a translucent source lets the ones beneath it show
/// through.
///
/// With `auto_overscale=true`, a request that no source covers natively returns
/// an empty stream rather than a blank tile. Put a `raster_overscale` *after*
/// `from_stacked_raster` to fill those in — upscaling one blended tile is
/// cheaper than upscaling each source separately. It fills them up to the
/// highest level any of the sources has, from the nearest level below that
/// has a blended tile.
///
/// Elevation sources (tile schema `dem/…`) can be stacked with each other if
/// they all have the same schema; the result keeps it, and is encoded without
/// loss. They cannot be stacked with images, or written as `jpg` or `avif`.
struct Args {
	/// The sources to blend, with the first on top. All must provide raster
	/// tiles at the same resolution.
	sources: Vec<VPLPipeline>,

	/// Format to encode the blended tiles in. Defaults to the first source's.
	format: Option<RasterTileFormat>,

	/// Whether to wrap each source in `raster_overscale`. Defaults to `false`.
	#[vpl(default = "false")]
	auto_overscale: Option<bool>,
}

/// One layer of the stack.
#[derive(Clone, Debug)]
enum SourceEntry {
	/// A source as it is: every tile it delivers is one of its own.
	Plain(SharedTileSource),
	/// With `auto_overscale`: a source wrapped so that where it lacks a tile,
	/// one is created from the nearest tile it has at a lower zoom level.
	///
	/// At every level, not only above the source's highest. A source that
	/// ends at different levels in different places used to drop out of the
	/// stack wherever it had no tile of its own at the level asked for, and
	/// the layers beneath it showed through.
	Filled(Arc<FillOverscale>),
	/// One of the above, read in one go for all tiles of a cell.
	Block(Arc<LayerBlock>),
}

impl SourceEntry {
	/// The source as the stack sees it, created tiles included.
	fn source(&self) -> &dyn TileSource {
		match self {
			SourceEntry::Plain(source) => source.as_ref(),
			SourceEntry::Filled(fill) => fill.as_ref(),
			SourceEntry::Block(block) => block.entry.source(),
		}
	}

	/// The source underneath, with only the tiles it has itself.
	fn own(&self) -> &dyn TileSource {
		match self {
			SourceEntry::Plain(source) => source.as_ref(),
			SourceEntry::Filled(fill) => fill.source().as_ref(),
			SourceEntry::Block(block) => block.entry.own(),
		}
	}

	/// Whether this layer can deliver tiles its source does not have.
	fn creates_tiles(&self) -> bool {
		match self {
			SourceEntry::Plain(_) => false,
			SourceEntry::Filled(_) => true,
			SourceEntry::Block(block) => block.entry.creates_tiles(),
		}
	}

	/// The size of the blocks this layer is better read in, if it is.
	///
	/// An overview builds whole blocks. Asked for single tiles, it builds them
	/// again and again, and each request counts as one of a server, which may
	/// only read so much (`VERSATILES_OVERVIEW_REQUEST_TILES`).
	fn block_size(&self) -> Option<u32> {
		self.source().metadata().preferred_traversal()?.max_size().ok()
	}

	/// The tile at `coord`, and whether it is one of the source's own.
	async fn tile(&self, coord: &TileCoord) -> Result<Option<(Tile, bool)>> {
		match self {
			SourceEntry::Plain(source) => Ok(source.tile(coord).await?.map(|tile| (tile, true))),
			SourceEntry::Filled(fill) => fill.tile_with_origin(coord).await,
			SourceEntry::Block(block) => block.tile(coord).await,
		}
	}
}

/// The tiles of one layer in one cell, read in one go when the first of them
/// is asked for. A layer hidden in the whole cell is therefore never read.
#[derive(Debug)]
struct LayerBlock {
	entry: SourceEntry,
	bbox: TileBBox,
	/// [`CellPlan::native_coords`]: nothing is created anywhere else.
	native_coords: Option<Arc<HashSet<TileCoord>>>,
	/// The tiles not yet handed out, or why there are none. The error is kept,
	/// or every tile of the cell would try to read the block again.
	tiles: OnceCell<Result<Mutex<HashMap<TileCoord, Tile>>, String>>,
}

impl LayerBlock {
	/// Hands out the tile at `coord`, which works once: a cell asks for each
	/// of its coordinates once, and a decoded tile is too big to keep.
	async fn tile(&self, coord: &TileCoord) -> Result<Option<(Tile, bool)>> {
		let tiles = self
			.tiles
			.get_or_init(|| async { self.read().await.map(Mutex::new).map_err(|error| format!("{error:#}")) })
			.await;
		match tiles {
			// A layer that creates tiles comes with `native_coords`, which
			// settle whether a tile is emitted. Its own tiles need no mark.
			Ok(tiles) => Ok(tiles
				.lock()
				.expect("poisoned mutex")
				.remove(coord)
				.map(|tile| (tile, !self.entry.creates_tiles()))),
			Err(error) => bail!("{error}"),
		}
	}

	async fn read(&self) -> Result<HashMap<TileCoord, Tile>> {
		let own = self.entry.own();
		let mut tiles = HashMap::new();
		if own.tile_pyramid().await?.intersects_bbox(&self.bbox) {
			tiles.extend(own.tile_stream(self.bbox).await?.to_vec().await);
		}

		if let (SourceEntry::Filled(fill), Some(native_coords)) = (&self.entry, &self.native_coords) {
			let settled: HashSet<TileCoord> = self
				.bbox
				.iter_coords()
				.filter(|coord| tiles.contains_key(coord) || !native_coords.contains(coord))
				.collect();
			if u64::try_from(settled.len())? < self.bbox.count_tiles() {
				tiles.extend(fill.created_stream(self.bbox, &settled).await?.to_vec().await);
			}
		}
		Ok(tiles)
	}
}

/// [`TileSource`] implementation that overlays raster tiles "on the fly."
///
/// * Caches only metadata (`TileJSON`, `TileSourceMetadata`).
/// * Performs no disk I/O itself; all data come from the child pipelines.
#[derive(Debug)]
struct Operation {
	metadata: TileSourceMetadata,
	sources: Vec<SourceEntry>,
	source_types: Vec<Arc<SourceType>>,
	tilejson: TileJSON,
	/// Whether the tiles hold heights. A blended tile is a new tile, and has
	/// to be encoded without loss then.
	lossless: bool,
	/// Where a tile that could not be blended inside a stream is reported.
	runtime: TilesRuntime,
}

/// Fetches and blends tiles from all sources for a single coordinate.
///
/// Sources are processed in order (first source is foreground/top, later sources are background).
/// Returns `None` if no source produced a tile, or if every tile that went into the blend
/// was created by upscaling (no source has a tile of its own at this coordinate). The latter
/// enforces the "all overscaled → empty" policy at per-tile granularity.
///
/// The blend stops at the first layer that leaves it opaque, since nothing
/// beneath can show. A layer beneath may still be the one with a tile of its
/// own, and is then never asked. `has_own_tile` says what is known about the
/// coordinate beforehand, so that such a tile is emitted: without it, an
/// upscaled opaque layer on top turned every tile of the layers under it into
/// a hole.
///
/// # Arguments
/// * `coord` - The tile coordinate to fetch
/// * `entries` - The layers that can have a tile here, first on top
/// * `has_own_tile` - Whether some layer is known to have a tile of its own here
async fn tile(coord: TileCoord, entries: Vec<SourceEntry>, has_own_tile: bool) -> Result<Option<(TileCoord, Tile)>> {
	let mut tile = Option::<Tile>::None;
	let mut has_native = has_own_tile;

	for entry in &entries {
		if let Some((mut tile_bg, own)) = entry.tile(&coord).await? {
			has_native |= own;
			if let Some(mut tile_fg) = tile {
				if tile_bg.is_empty()? {
					tile_bg = tile_fg;
				} else {
					tile_bg.as_image_mut()?.overlay(tile_fg.as_image()?)?;
				}
			}
			tile = Some(tile_bg);
			if tile.as_mut().expect("just assigned Some above").is_opaque()? {
				break;
			}
		}
	}

	if !has_native {
		return Ok(None);
	}

	Ok(tile.map(|t| (coord, t)))
}

/// The order a stack of `sources` is cheapest to read in, if any of them has a
/// preference. `traversal` is what all of them can do; a preference that does
/// not fit into it is dropped.
fn preferred_traversal(sources: &[Box<dyn TileSource>], traversal: &Traversal) -> Option<Traversal> {
	sources
		.iter()
		.filter_map(|source| source.metadata().preferred_traversal().cloned())
		// Where two preferences do not go together, the upper layer's wins: it
		// is the one that is read everywhere.
		.reduce(|above, below| above.intersected(&below).unwrap_or(above))?
		.intersected(traversal)
		.ok()
}

/// The layers of the stack. With `fill_up_to`, each source is wrapped so that
/// it has a tile everywhere up to that level.
async fn source_entries(
	sources: Vec<Box<dyn TileSource>>,
	fill_up_to: Option<u8>,
	runtime: &TilesRuntime,
) -> Result<Vec<SourceEntry>> {
	let mut entries = Vec::with_capacity(sources.len());
	for source in sources {
		entries.push(if fill_up_to.is_some() {
			SourceEntry::Filled(Arc::new(FillOverscale::new(source, fill_up_to, runtime.clone()).await?))
		} else {
			SourceEntry::Plain(Arc::from(source))
		});
	}
	Ok(entries)
}

impl Operation {
	#[context("Failed to build from_stacked_raster operation in VPL node {:?}", vpl_node.name)]
	async fn build(vpl_node: VPLNode, factory: &PipelineFactory) -> Result<Box<dyn TileSource>> {
		let args = Args::from_vpl_node(&vpl_node)?;

		// Build sub-pipelines concurrently — for a stack of N SFTP sources this
		// is N parallel handshakes instead of N sequential, which dominates the
		// pre-tile-streaming time. `try_join_all` preserves input order, so the
		// stacking order (first source = foreground) is unchanged.
		let original_sources: Vec<Box<dyn TileSource>> =
			try_join_all((0..).zip(args.sources).map(|(i, s)| factory.build_source(s, i))).await?;
		let source_types: Vec<Arc<SourceType>> = original_sources.iter().map(|s| s.source_type()).collect();

		ensure!(!original_sources.is_empty(), "must have at least one source");

		let mut tilejson = TileJSON::merge_all(original_sources.iter().map(|s| s.tilejson()))?;

		let first_source_metadata = original_sources
			.first()
			.expect("already ensured non-empty sources")
			.metadata();
		let tile_format = args
			.format
			.map_or_else(|| *first_source_metadata.tile_format(), TileFormat::from);
		ensure!(
			tile_format.to_type() == TileType::Raster,
			"output format must be a raster format"
		);
		let tile_compression = *first_source_metadata.tile_compression();

		let mut pyramid = TilePyramid::new_empty();
		let mut traversal = Traversal::new_any();

		for source in &original_sources {
			let metadata = source.metadata();
			traversal.intersect(metadata.traversal())?;
			let src_pyramid = source.tile_pyramid().await?;
			pyramid.union(src_pyramid.as_ref());

			ensure!(
				metadata.tile_format().to_type() == TileType::Raster,
				"all sources must be raster tiles"
			);
		}

		// `merge_all` deliberately leaves the four `tile_*` fields alone, and
		// `update_tilejson` fills in every one of them except `tile_size` — so a
		// stack of sources that all declare their pixel size produced output that
		// declared none (issue #247). Stacking only composes if the sources agree
		// on that size, so disagreement is an error, not something to pick from.
		let mut tile_size = None;
		for source in &original_sources {
			let Some(size) = source.tilejson().tile_size else {
				continue;
			};
			match tile_size {
				None => tile_size = Some(size),
				Some(first) => ensure!(
					first == size,
					"all sources must have the same tile size, got {} and {}",
					first.size(),
					size.size()
				),
			}
		}

		// The tile schema is another field `merge_all` leaves alone, and one
		// `update_tilejson` would fill in with "an image". For elevation tiles
		// that is wrong in a way that matters: everything behind the stack
		// that protects heights — scaling them as heights, encoding them
		// without loss — goes by the schema. So a stack of elevation sources
		// says that it is one. Heights blended with colors, or with heights
		// in another encoding, are neither; that is refused.
		let schemas: Vec<Option<TileSchema>> = original_sources
			.iter()
			.map(|s| s.tilejson().tile_schema.clone())
			.collect();
		let elevation = schemas.iter().flatten().find(|schema| schema.is_elevation()).cloned();
		if let Some(elevation) = &elevation {
			ensure!(
				schemas.iter().all(|schema| schema.as_ref() == Some(elevation)),
				"cannot stack elevation tiles ('{elevation}') with tiles of another schema: the sources have {}",
				schemas
					.iter()
					.map(|schema| {
						schema
							.as_ref()
							.map_or_else(|| "none".to_string(), |schema| format!("'{schema}'"))
					})
					.collect::<Vec<_>>()
					.join(", ")
			);
			ensure!(
				tile_format.can_be_lossless(),
				"cannot stack elevation tiles ('{elevation}') as '{tile_format}': '{tile_format}' has no lossless encoding. Use format=webp or format=png"
			);
			tilejson.tile_schema = Some(elevation.clone());
		}

		let level_max = pyramid
			.level_max()
			.ok_or_else(|| anyhow::anyhow!("combined source pyramid is empty"))?;
		let preferred_traversal = preferred_traversal(&original_sources, &traversal);
		let mut metadata = TileSourceMetadata::new(tile_format, tile_compression, traversal, Some(pyramid));
		if let Some(preferred) = preferred_traversal {
			metadata.set_preferred_traversal(preferred);
		}
		metadata.update_tilejson(&mut tilejson);
		tilejson.tile_size = tile_size;

		let fill_up_to = args.auto_overscale.unwrap_or(false).then_some(level_max);
		let sources = source_entries(original_sources, fill_up_to, &factory.runtime()).await?;

		Ok(Box::new(Self {
			metadata,
			sources,
			source_types,
			tilejson,
			lossless: elevation.is_some(),
			runtime: factory.runtime(),
		}) as Box<dyn TileSource>)
	}
}

#[async_trait]
impl TileSource for Operation {
	/// Reader parameters (format, compression, pyramid) for the *blended* result.
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	/// Combined `TileJSON` derived from all sources.
	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_composite("from_stacked_raster", &self.source_types)
	}

	#[context("Failed to get stacked raster tile coord stream for bbox: {:?}", bbox)]
	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		// The tiles the sources have themselves: those are the coordinates a
		// tile is emitted at. A created tile is blended in, but never emitted
		// where nothing else is.
		let refs: Vec<&dyn TileSource> = self.sources.iter().map(SourceEntry::own).collect();
		super::gathering::union_tile_coord_streams(&refs, bbox).await
	}

	/// The blended tile at `coord`.
	///
	/// Not answered through the stream, as the default would: a stream cannot
	/// carry an error, and a tile that failed to blend would come back as a
	/// tile that is not there. A server has to answer it with a 500, not a 404.
	#[context("Failed to get stacked raster tile {:?}", coord)]
	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		let Some(plan) = CellPlan::new(&self.sources, coord.to_tile_bbox()).await? else {
			return Ok(None);
		};
		plan.tile(*coord, *self.metadata.tile_format(), self.lossless).await
	}

	/// Stream packed raster tiles intersecting `bbox`.
	#[context("Failed to get stacked raster tile stream for bbox: {:?}", bbox)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("from_stacked_raster::tile_stream {bbox:?}");

		let tile_format = *self.metadata.tile_format();
		let sources = self.sources.clone();
		let lossless = self.lossless;
		let runtime = self.runtime.clone();

		// Layers read by block hold a cell of decoded tiles in memory, so the
		// cells are then no bigger than the blocks.
		let cell_size = sources
			.iter()
			.filter_map(SourceEntry::block_size)
			.fold(MAX_BBOX_SIZE, u32::min);

		if bbox.width() <= cell_size && bbox.height() <= cell_size {
			return cell_stream(sources, bbox, tile_format, lossless, runtime).await;
		}

		// A big bbox is answered cell by cell, and a cell is only looked at
		// when its turn comes. Each cell remembers which of its coordinates
		// have a tile; set up for all cells at once, that was every
		// coordinate of the request in memory before the first tile — half a
		// gigabyte for one level at zoom 12, and four times that per level.
		let cells: Vec<TileBBox> = bbox.iter_grid(cell_size).collect();
		Ok(TileStream::from_streams_bounded(
			stream::iter(cells.into_iter().map(move |cell| {
				let sources = sources.clone();
				let runtime = runtime.clone();
				async move {
					match cell_stream(sources, cell, tile_format, lossless, runtime.clone()).await {
						Ok(stream) => stream,
						Err(error) => {
							runtime.record_error(&format!("from_stacked_raster reading tiles in {cell:?}"), &error);
							TileStream::empty()
						}
					}
				}
			})),
			CELLS_IN_ADVANCE,
		))
	}
}

/// A request for more tiles than this along one edge is answered in cells of
/// this size, or of the size of the blocks a layer prefers, if that is smaller.
const MAX_BBOX_SIZE: u32 = 32;

/// How many cells of a big request are set up ahead of the one being read.
const CELLS_IN_ADVANCE: usize = 4;

/// What is settled for a bbox before any of its tiles is blended.
struct CellPlan {
	/// The layers that can have a tile in the bbox, created ones included.
	entries: Vec<SourceEntry>,
	/// With layers that create tiles: the coordinates where some layer has a
	/// tile of its own. Everywhere else there is nothing to emit. Without such
	/// layers, whatever a layer delivers is its own.
	native_coords: Option<Arc<HashSet<TileCoord>>>,
}

impl CellPlan {
	/// `None` if no tile is emitted anywhere in `bbox`.
	async fn new(sources: &[SourceEntry], bbox: TileBBox) -> Result<Option<Self>> {
		let mut entries: Vec<SourceEntry> = Vec::new();
		let mut any_own = false;
		for entry in sources {
			if entry.source().tile_pyramid().await?.intersects_bbox(&bbox) {
				any_own |= entry.own().tile_pyramid().await?.intersects_bbox(&bbox);
				entries.push(entry.clone());
			}
		}

		// No layer has a tile of its own here: whatever could be blended would
		// be upscales only. A downstream `raster_overscale` on the blended
		// output handles these tiles more efficiently by upscaling one blended
		// tile instead of N individual tiles, producing identical results.
		if !any_own {
			return Ok(None);
		}

		// If any layer can deliver created tiles, pre-compute which coordinates
		// have a tile of some source's own, to avoid expensive blending work
		// for coordinates where everything would be an upscale.
		let native_coords = if entries.iter().any(SourceEntry::creates_tiles) {
			let mut native_coords = HashSet::new();
			for entry in &entries {
				let own = entry.own();
				if own.tile_pyramid().await?.intersects_bbox(&bbox) {
					let mut stream = own.tile_coord_stream(bbox).await?;
					while let Some((coord, ())) = stream.next().await {
						native_coords.insert(coord);
					}
				}
			}
			if native_coords.is_empty() {
				return Ok(None);
			}
			Some(Arc::new(native_coords))
		} else {
			None
		};

		Ok(Some(Self { entries, native_coords }))
	}

	/// Has the layers that prefer it read in one go for all of `bbox`, the bbox
	/// of this plan. Every tile can then be asked for once.
	///
	/// Not for a single tile: that is a request someone waits for, and an
	/// overview limits what it reads for one.
	fn read_by_block(&mut self, bbox: TileBBox) {
		for entry in &mut self.entries {
			if entry.block_size().is_some() {
				*entry = SourceEntry::Block(Arc::new(LayerBlock {
					entry: entry.clone(),
					bbox,
					native_coords: self.native_coords.clone(),
					tiles: OnceCell::new(),
				}));
			}
		}
	}

	/// The blended tile at `coord`, encoded as `tile_format`.
	async fn tile(&self, coord: TileCoord, tile_format: TileFormat, lossless: bool) -> Result<Option<Tile>> {
		let has_own_tile = match &self.native_coords {
			Some(coords) if !coords.contains(&coord) => return Ok(None),
			Some(_) => true,
			None => false,
		};
		let Some((_coord, mut tile)) = tile(coord, self.entries.clone(), has_own_tile).await? else {
			return Ok(None);
		};
		// Heights are encoded without loss wherever they still have to be
		// encoded: blended, created, or in another format. A tile passed on as
		// it is keeps its bytes.
		let passed_on = tile.has_blob() && tile.format() == tile_format;
		let quality = (lossless && !passed_on).then_some(100);
		tile.change_format(tile_format, quality, None)?;
		Ok(Some(tile))
	}
}

/// The blended tiles of one cell: a bbox of at most [`MAX_BBOX_SIZE`] tiles
/// along each edge.
async fn cell_stream(
	sources: Vec<SourceEntry>,
	bbox: TileBBox,
	tile_format: TileFormat,
	lossless: bool,
	runtime: TilesRuntime,
) -> Result<TileStream<'static, Tile>> {
	let Some(mut plan) = CellPlan::new(&sources, bbox).await? else {
		return Ok(TileStream::empty());
	};
	plan.read_by_block(bbox);

	// Bound per-coordinate concurrency by the tile budget: blending holds one
	// (decoded, potentially large) raster tile per source per in-flight coordinate.
	let concurrency = super::gathering::coord_concurrency(plan.entries.len());
	let plan = Arc::new(plan);
	Ok(TileStream::from_bbox_async_parallel_bounded(
		bbox,
		concurrency,
		move |coord| {
			let plan = Arc::clone(&plan);
			let runtime = runtime.clone();
			async move {
				// A stream cannot carry the error. It used to be a panic, which
				// the stream took for a tile that is not there.
				match plan.tile(coord, tile_format, lossless).await {
					Ok(tile) => tile.map(|tile| (coord, tile)),
					Err(error) => {
						runtime.record_error(&format!("from_stacked_raster tile {}", coord.to_json()), &error);
						None
					}
				}
			}
		},
	))
}

crate::operations::macros::define_read_factory!("from_stacked_raster", Args, Operation);

#[cfg(test)]
#[expect(clippy::cast_possible_truncation, reason = "test data is built from literal values")]
mod tests {
	use futures::future::BoxFuture;
	use pretty_assertions::assert_eq;
	use rstest::rstest;
	use versatiles_container::{DataLocation, TileSource, TraversalOrder};
	use versatiles_core::{Blob, TileCompression, TileCompression::Uncompressed, TileFormat, TilePyramid};
	use versatiles_image::{DynamicImage, DynamicImageTraitConvert};

	use super::*;
	use crate::helpers::{arrange_tiles, dummy_image_source::DummyImageSource};

	fn rgba_to_hex(rgba: &[u8]) -> String {
		use std::fmt::Write;
		rgba.iter().fold(String::new(), |mut acc, v| {
			write!(acc, "{v:02X}").unwrap();
			acc
		})
	}

	pub fn get_color(blob: &Blob) -> String {
		let image = DynamicImage::from_blob(blob, TileFormat::PNG).unwrap();
		let pixel = image.iter_pixels().next().unwrap();
		rgba_to_hex(pixel)
	}

	#[tokio::test]
	async fn test_operation_error() {
		let factory = PipelineFactory::new_dummy();
		let error = |command: &'static str| async {
			assert_eq!(
				factory
					.operation_from_vpl(command)
					.await
					.unwrap_err()
					.chain()
					.last()
					.unwrap()
					.to_string(),
				"must have at least one source"
			);
		};

		error("from_stacked_raster").await;
		error("from_stacked_raster [ ]").await;
	}

	#[tokio::test]
	async fn test_tile_size_carries_through_the_stack() -> Result<()> {
		// Issue #247: `merge_all` leaves the `tile_*` fields alone and
		// `update_tilejson` fills in all of them but `tile_size`, so a stack of
		// sources that each declared their size produced output that declared none.
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_stacked_raster [ from_color format=png tile_size=256, from_color format=png tile_size=256 ]",
			)
			.await?;
		assert_eq!(op.tilejson().tile_size.map(|s| s.size()), Some(256));

		// Stacking only composes when the sources agree on the pixel size, so a
		// mismatch is an error rather than a coin toss between the two.
		let err = factory
			.operation_from_vpl(
				"from_stacked_raster [ from_color format=png tile_size=256, from_color format=png tile_size=512 ]",
			)
			.await
			.unwrap_err();
		assert!(
			format!("{err:#}").contains("all sources must have the same tile size, got 256 and 512"),
			"unexpected message: {err:#}"
		);
		Ok(())
	}

	#[tokio::test]
	async fn test_tilejson() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl("from_stacked_raster [ from_container filename=07.png, from_container filename=F7.png ]")
			.await?;

		assert_eq!(
			result.tilejson().to_pretty_lines(100),
			[
				"{",
				"  \"bounds\": [-180, -85.051129, 180, 85.051129],",
				"  \"maxzoom\": 8,",
				"  \"minzoom\": 0,",
				"  \"name\": \"dummy raster source\",",
				"  \"tile_format\": \"image/png\",",
				"  \"tile_schema\": \"rgba\",",
				"  \"tile_type\": \"raster\",",
				"  \"tilejson\": \"3.0.0\"",
				"}"
			]
		);

		Ok(())
	}

	#[tokio::test]
	async fn test_operation_tile_stream() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster [
					from_container filename="00F7.png" | filter bbox=[-130,-20,20,70],
					from_container filename="FF07.png" | filter bbox=[-20,-70,130,20]
				]"#,
			)
			.await?;

		let bbox = TileBBox::new_full(3)?;
		let tiles = result.tile_stream(bbox).await?.to_vec().await;

		assert_eq!(
			arrange_tiles(tiles, |mut tile| {
				match get_color(tile.as_blob(&Uncompressed).unwrap()).as_str() {
					"0000FF77" => "🟦",
					"FFFF0077" => "🟨",
					"5858A6B6" => "🟩",
					e => panic!("{}", e),
				}
				.to_string()
			}),
			vec![
				"🟦 🟦 🟦 🟦 ❌ ❌",
				"🟦 🟦 🟦 🟦 ❌ ❌",
				"🟦 🟦 🟩 🟩 🟨 🟨",
				"🟦 🟦 🟩 🟩 🟨 🟨",
				"❌ ❌ 🟨 🟨 🟨 🟨",
				"❌ ❌ 🟨 🟨 🟨 🟨"
			]
		);

		assert_eq!(
			result.tilejson().to_pretty_lines(100),
			[
				"{",
				"  \"bounds\": [-130, -70, 130, 70],",
				"  \"maxzoom\": 8,",
				"  \"minzoom\": 0,",
				"  \"name\": \"dummy raster source\",",
				"  \"tile_format\": \"image/png\",",
				"  \"tile_schema\": \"rgba\",",
				"  \"tile_type\": \"raster\",",
				"  \"tilejson\": \"3.0.0\"",
				"}"
			]
		);

		Ok(())
	}

	#[tokio::test]
	async fn test_operation_parameters() -> Result<()> {
		let factory = PipelineFactory::new_dummy_reader(Box::new(
			|location: DataLocation,
			 _ssh_identity: Option<std::path::PathBuf>|
			 -> BoxFuture<Result<Box<dyn TileSource>>> {
				Box::pin(async move {
					let mut pyramide = TilePyramid::new_empty();
					let filename = location.to_string();
					for c in filename[0..filename.len() - 4].chars() {
						pyramide.insert_bbox(&TileBBox::new_full(c.to_digit(10).unwrap() as u8)?)?;
					}
					Ok(
						Box::new(DummyImageSource::from_color(&[0, 0, 0], 4, TileFormat::PNG, Some(pyramide)).unwrap())
							as Box<dyn TileSource>,
					)
				})
			},
		));

		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster [ from_container filename="12.png", from_container filename="23.png" ]"#,
			)
			.await?;

		let parameters = result.metadata();

		assert_eq!(*parameters.tile_format(), TileFormat::PNG);
		assert_eq!(*parameters.tile_compression(), TileCompression::Uncompressed);
		assert_eq!(
			format!("{}", parameters.tile_pyramid().unwrap()),
			"[TileQuadtree { level: 1, root: Full }, TileQuadtree { level: 2, root: Full }, TileQuadtree { level: 3, root: Full }]"
		);

		assert_eq!(
			result.tilejson().to_pretty_lines(100),
			[
				"{",
				"  \"bounds\": [-180, -85.051129, 180, 85.051129],",
				"  \"maxzoom\": 3,",
				"  \"minzoom\": 1,",
				"  \"name\": \"dummy raster source\",",
				"  \"tile_format\": \"image/png\",",
				"  \"tile_schema\": \"rgba\",",
				"  \"tile_type\": \"raster\",",
				"  \"tilejson\": \"3.0.0\"",
				"}"
			]
		);

		Ok(())
	}

	/// Tests tile blending with various layer configurations:
	/// - Single source (opaque and semi-transparent)
	/// - Two sources with transparent/semi-transparent/opaque foreground
	/// - Three sources with layered blending and short-circuit behavior
	#[rstest]
	#[case(&["FF0000FF"], "FF0000FF")] // single opaque red
	#[case(&["00FF0080"], "00FF0080")] // single semi-transparent green
	#[case(&["FF000000", "00FF00FF"], "00FF00FF")] // transparent over opaque
	#[case(&["FF000077", "00FF0077"], "A65800B6")] // semi-transparent blend
	#[case(&["FF0000FF", "00FF00FF"], "FF0000FF")] // opaque short-circuits
	#[case(&["FFFFFF80", "000000FF"], "808080FE")] // half-white over black
	#[case(&["FF000080", "00FF0080", "0000FFFF"], "7F3E3FFF")] // three-layer blend
	#[case(&["FF000080", "00FF00FF", "0000FFFF"], "7F7E00FF")] // middle opaque short-circuits
	#[tokio::test]
	async fn test_tile_multiple_layers(#[case] input: &[&str], #[case] expected: &str) {
		use versatiles_core::TileFormat::PNG;

		for s in input {
			assert_eq!(s.len(), 8);
		}

		let entries: Vec<SourceEntry> = input
			.iter()
			.map(|s| {
				// convert hex string to RGBA color
				let c: Vec<u8> = (0..4)
					.map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
					.collect();
				let source = DummyImageSource::from_color(&c, 4, PNG, None).unwrap();
				SourceEntry::Plain(Arc::new(source))
			})
			.collect();

		let coord = TileCoord::new(0, 0, 0).unwrap();
		let result = tile(coord, entries, false).await.unwrap();
		let color = result.unwrap().1.as_image().unwrap().average_color();
		assert_eq!(rgba_to_hex(&color), expected);
	}

	#[tokio::test]
	async fn test_reuses_original_blob_single_source() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let stacked = factory
			.operation_from_vpl("from_stacked_raster [ from_container filename=00F7.png ]")
			.await?;
		// Build the plain source to compare raw tiles
		let plain = factory.operation_from_vpl("from_container filename=00F7.png").await?;

		let bbox = TileBBox::new_full(3)?;
		let stacked_tiles = stacked.tile_stream(bbox).await?.to_vec().await;
		let plain_tiles = plain.tile_stream(bbox).await?.to_vec().await;

		// Convert to maps for easy lookup
		use std::collections::HashMap;
		let mut map_stacked: HashMap<_, _> = stacked_tiles.into_iter().collect();
		let map_plain: HashMap<_, _> = plain_tiles.into_iter().collect();

		// For every key present in the plain source, the stacked version must be byte-identical
		for (coord, mut tile_plain) in map_plain {
			if let Some(mut tile_stacked) = map_stacked.remove(&coord) {
				assert_eq!(
					tile_stacked.as_blob(&Uncompressed).unwrap(),
					tile_plain.as_blob(&Uncompressed).unwrap()
				);
			}
		}
		Ok(())
	}

	#[tokio::test]
	async fn test_reencodes_on_blend() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let stacked = factory
			.operation_from_vpl(
				"from_stacked_raster [ from_container filename=00F7.png, from_container filename=FF07.png ]",
			)
			.await?;
		let src1 = factory.operation_from_vpl("from_container filename=00F7.png").await?;
		let src2 = factory.operation_from_vpl("from_container filename=FF07.png").await?;

		let bbox = TileBBox::new_full(3)?;
		let coord = TileCoord::new(3, 2, 2)?; // a tile that lies in the overlap area in our dummy dataset

		let stacked_tile = stacked.tile_stream(bbox).await?.to_map().await.remove(&coord);
		let tile1 = src1.tile_stream(bbox).await?.to_map().await.remove(&coord);
		let tile2 = src2.tile_stream(bbox).await?.to_map().await.remove(&coord);

		if let Some(mut stacked_tile) = stacked_tile {
			// If both sources produced a tile here, blended output must differ from each single-source blob
			if let (Some(mut tile1), Some(mut tile2)) = (tile1, tile2) {
				assert_ne!(
					stacked_tile.as_blob(&Uncompressed).unwrap(),
					tile1.as_blob(&Uncompressed).unwrap()
				);
				assert_ne!(
					stacked_tile.as_blob(&Uncompressed).unwrap(),
					tile2.as_blob(&Uncompressed).unwrap()
				);
			}
		}
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_empty_sources_returns_none() {
		let entries: Vec<SourceEntry> = vec![];
		let coord = TileCoord::new(0, 0, 0).unwrap();
		let result = tile(coord, entries, false).await.unwrap();
		assert!(result.is_none());
	}

	// ============================================================================
	// Auto-overscale tests
	// ============================================================================

	#[rstest]
	#[case(&[true], false)] // all overscaled -> None
	#[case(&[true, true], false)] // all overscaled -> None
	#[case(&[false], true)] // single native source -> Some
	#[case(&[false, true], true)] // mixed (native + overscaled) -> Some
	#[case(&[true, false], true)] // mixed (overscaled + native) -> Some
	#[case(&[false, false], true)] // all native -> Some
	#[tokio::test]
	async fn test_tile_native_overscale_behavior(#[case] overscaled_flags: &[bool], #[case] expect_some: bool) {
		use versatiles_core::TileFormat::PNG;

		// Asked for at level 3. A source with tiles up to level 3 has one of
		// its own there; one that ends at level 2 has to create it.
		let mut entries: Vec<SourceEntry> = Vec::new();
		for (i, &is_overscaled) in overscaled_flags.iter().enumerate() {
			// Use semi-transparent for non-last sources to avoid short-circuiting
			let alpha = if i < overscaled_flags.len() - 1 { 128 } else { 255 };
			let pyramid = TilePyramid::new_full_up_to(if is_overscaled { 2 } else { 3 });
			let source = DummyImageSource::from_color(&[255, 0, 0, alpha], 4, PNG, Some(pyramid)).unwrap();
			let filled = FillOverscale::new(Box::new(source), Some(3), TilesRuntime::new_silent())
				.await
				.unwrap();
			entries.push(SourceEntry::Filled(Arc::new(filled)));
		}

		let coord = TileCoord::new(3, 0, 0).unwrap();
		let result = tile(coord, entries, false).await.unwrap();
		assert_eq!(result.is_some(), expect_some);
	}

	#[rstest]
	#[case("true")]
	#[case("false")]
	#[tokio::test]
	async fn test_auto_overscale_vpl(#[case] value: &str) -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(&format!(
				"from_stacked_raster auto_overscale={value} [ from_container filename=07.png ]"
			))
			.await?;
		assert_eq!(result.metadata().tile_format().to_type(), TileType::Raster);
		Ok(())
	}

	// ============================================================================
	// Additional coverage tests
	// ============================================================================

	#[tokio::test]
	async fn test_tile_with_empty_background() {
		use versatiles_core::TileFormat::PNG;

		// Create a source that produces empty (fully transparent) tiles
		let empty_source = DummyImageSource::from_color(&[0, 0, 0, 0], 4, PNG, None).unwrap();
		// Create a source that produces semi-transparent tiles
		let fg_source = DummyImageSource::from_color(&[255, 0, 0, 128], 4, PNG, None).unwrap();

		let entries = vec![
			SourceEntry::Plain(Arc::new(empty_source)),
			SourceEntry::Plain(Arc::new(fg_source)),
		];

		let coord = TileCoord::new(0, 0, 0).unwrap();
		let result = tile(coord, entries, false).await.unwrap();

		// Should return a tile (the foreground replaces the empty background)
		assert!(result.is_some());
		let color = result.unwrap().1.as_image().unwrap().average_color();
		// The foreground tile should be used when background is empty
		assert_eq!(rgba_to_hex(&color), "FF000080");
	}

	/// `format` is typed to the raster subset, so a non-raster value is refused
	/// while parsing the node — before any source is opened — and the message
	/// names what is accepted.
	#[tokio::test]
	async fn test_non_raster_output_format_error() {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl("from_stacked_raster format=pbf [ from_container filename=07.png ]")
			.await;

		assert!(result.is_err());
		let err_msg = result.unwrap_err().chain().last().unwrap().to_string();
		assert_eq!(
			err_msg,
			"In operation 'from_stacked_raster' the parameter 'format' has an invalid value: \
			 Invalid tile format 'pbf'; expected one of avif, jpg, png, webp"
		);
	}

	#[tokio::test]
	async fn test_non_raster_source_error() {
		use futures::future::BoxFuture;
		use versatiles_container::TileSourceMetadata;

		// Create a factory that returns a vector tile source
		let factory = PipelineFactory::new_dummy_reader(Box::new(
			|_location: DataLocation,
			 _ssh_identity: Option<std::path::PathBuf>|
			 -> BoxFuture<Result<Box<dyn TileSource>>> {
				Box::pin(async move {
					// Create a mock vector tile source with MVT format
					#[derive(Debug)]
					struct VectorDummySource {
						metadata: TileSourceMetadata,
						tilejson: TileJSON,
					}

					#[async_trait]
					impl TileSource for VectorDummySource {
						fn metadata(&self) -> &TileSourceMetadata {
							&self.metadata
						}
						fn tilejson(&self) -> &TileJSON {
							&self.tilejson
						}
						fn source_type(&self) -> Arc<SourceType> {
							SourceType::new_container("dummy_vector", "test")
						}
						async fn tile_stream(&self, _bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
							Ok(TileStream::empty())
						}
					}

					let pyramid = TilePyramid::new_full_up_to(8);
					let metadata = TileSourceMetadata::new(
						TileFormat::MVT, // Vector tile format
						TileCompression::Uncompressed,
						Traversal::new_any(),
						Some(pyramid),
					);
					let tilejson = TileJSON::default();

					Ok(Box::new(VectorDummySource { metadata, tilejson }) as Box<dyn TileSource>)
				})
			},
		));

		// Specify a raster output format to bypass the "output format must be raster" check
		// and trigger the "all sources must be raster tiles" check
		let result = factory
			.operation_from_vpl("from_stacked_raster format=png [ from_container filename=vector.mvt ]")
			.await;

		assert!(result.is_err());
		let err_msg = result.unwrap_err().chain().last().unwrap().to_string();
		assert_eq!(err_msg, "all sources must be raster tiles");
	}

	#[tokio::test]
	async fn test_source_type() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl("from_stacked_raster [ from_container filename=07.png, from_container filename=F7.png ]")
			.await?;

		let source_type = result.source_type();
		// Verify it's a composite source type
		assert!(source_type.to_string().contains("from_stacked_raster"));
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_stream_no_overlap() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		// Create a stacked raster with sources that have limited bbox
		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster [
					from_container filename="00F7.png" | filter bbox=[-180,-85,-90,0]
				]"#,
			)
			.await?;

		// Request a bbox that doesn't overlap with any source
		let bbox = TileBBox::from_min_and_max(3, 6, 0, 7, 1)?; // right side of the world
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Should return empty stream
		assert_eq!(tiles, []);
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_stream_all_overscaled() -> Result<()> {
		use futures::future::BoxFuture;

		// Create a factory where the source only has data up to level 2
		let factory = PipelineFactory::new_dummy_reader(Box::new(
			|_location: DataLocation,
			 _ssh_identity: Option<std::path::PathBuf>|
			 -> BoxFuture<Result<Box<dyn TileSource>>> {
				Box::pin(async move {
					let mut pyramid = TilePyramid::new_empty();
					pyramid.insert_bbox(&TileBBox::new_full(0)?)?;
					pyramid.insert_bbox(&TileBBox::new_full(1)?)?;
					pyramid.insert_bbox(&TileBBox::new_full(2)?)?;
					Ok(
						Box::new(DummyImageSource::from_color(&[255, 0, 0], 4, TileFormat::PNG, Some(pyramid)).unwrap())
							as Box<dyn TileSource>,
					)
				})
			},
		));

		let result = factory
			.operation_from_vpl("from_stacked_raster auto_overscale=true [ from_container filename=test.png ]")
			.await?;

		// Request at level 5, which is beyond the source's native level (2)
		// With auto_overscale, tiles would be synthetic, but there's only one source
		// so all tiles at level 5 are overscaled -> empty stream
		let bbox = TileBBox::new_full(5)?;
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Should return empty stream since all sources are overscaled at this level
		assert_eq!(tiles, []);
		Ok(())
	}

	#[tokio::test]
	async fn test_first_source_non_overscaled_optimization() -> Result<()> {
		use futures::future::BoxFuture;

		// Create two sources: first has data at all levels, second only at lower levels
		let factory = PipelineFactory::new_dummy_reader(Box::new(
			|location: DataLocation,
			 _ssh_identity: Option<std::path::PathBuf>|
			 -> BoxFuture<Result<Box<dyn TileSource>>> {
				Box::pin(async move {
					let mut pyramid = TilePyramid::new_empty();
					let filename = location.to_string();
					if filename.contains("full") {
						// Full source has all levels
						for level in 0..=4 {
							pyramid.insert_bbox(&TileBBox::new_full(level)?)?;
						}
					} else {
						// Limited source only has levels 0-2
						for level in 0..=2 {
							pyramid.insert_bbox(&TileBBox::new_full(level)?)?;
						}
					}
					let color = if filename.contains("full") {
						[255, 0, 0, 128]
					} else {
						[0, 255, 0, 128]
					};
					Ok(
						Box::new(DummyImageSource::from_color(&color, 4, TileFormat::PNG, Some(pyramid)).unwrap())
							as Box<dyn TileSource>,
					)
				})
			},
		));

		let result = factory
			.operation_from_vpl(
				r"from_stacked_raster auto_overscale=true [
					from_container filename=full.png,
					from_container filename=limited.png
				]",
			)
			.await?;

		// Request at level 4 where first source is native but second is overscaled
		// This should trigger the optimization path at line 270
		let bbox = TileBBox::from_min_and_max(4, 0, 0, 3, 3)?;
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Should return tiles (blended from first native + second overscaled)
		assert_ne!(tiles, []);
		Ok(())
	}

	#[tokio::test]
	async fn test_large_bbox_splitting() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster [
					from_container filename="00F7.png",
					from_container filename="FF07.png"
				]"#,
			)
			.await?;

		// Request a large bbox (> 32x32) to trigger the splitting logic at line 304
		let bbox = TileBBox::from_min_and_max(6, 0, 0, 63, 63)?; // 64x64 bbox
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Should still return tiles (the splitting is transparent to the caller)
		// The exact count depends on the source data overlap
		assert_ne!(tiles, []);
		Ok(())
	}

	#[tokio::test]
	async fn test_format_reencoding() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		// Request WEBP output format from PNG sources
		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster format=webp [
					from_container filename="00F7.png"
				]"#,
			)
			.await?;

		assert_eq!(*result.metadata().tile_format(), TileFormat::WEBP);

		let bbox = TileBBox::new_full(3)?;
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Verify tiles are in WEBP format
		for (_coord, tile) in &tiles {
			assert_eq!(tile.format(), TileFormat::WEBP);
		}

		Ok(())
	}

	#[tokio::test]
	async fn test_format_reencoding_with_blend() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		// Request JPG output format with multiple sources (requires blending + format change)
		let result = factory
			.operation_from_vpl(
				r#"from_stacked_raster format=jpg [
					from_container filename="00F7.png",
					from_container filename="FF07.png"
				]"#,
			)
			.await?;

		assert_eq!(*result.metadata().tile_format(), TileFormat::JPG);

		let bbox = TileBBox::new_full(3)?;
		let tiles: Vec<_> = result.tile_stream(bbox).await?.to_vec().await;

		// Verify tiles are in JPG format
		for (_coord, tile) in &tiles {
			assert_eq!(tile.format(), TileFormat::JPG);
		}

		Ok(())
	}

	#[tokio::test]
	async fn test_metadata_method() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl("from_stacked_raster [ from_container filename=07.png ]")
			.await?;

		let metadata = result.metadata();
		assert_eq!(*metadata.tile_format(), TileFormat::PNG);
		assert_eq!(*metadata.tile_compression(), TileCompression::Uncompressed);
		Ok(())
	}

	// ============================================================================
	// Auto-overscale integration tests
	//
	// These tests verify that layers with auto_overscale are correctly blended
	// by checking actual pixel colors across multiple source/level combinations.
	// ============================================================================

	/// Helper: build a from_stacked_raster operation from DummyImageSources with
	/// specified colors, zoom ranges, and auto_overscale setting, then collect tiles
	/// at a target zoom level and return the pixel color of the first tile.
	async fn auto_overscale_color_test(
		layers: &[(&[u8], u8)], // (RGBA color, max zoom level)
		request_level: u8,
	) -> Option<String> {
		let mut sources: Vec<SourceEntry> = Vec::new();
		let mut pyramid_raw = TilePyramid::new_empty();
		let mut traversal = Traversal::new_any();

		// Build original sources
		let mut original_sources: Vec<Box<dyn TileSource>> = Vec::new();
		for &(color, max_level) in layers {
			let mut src_pyramid = TilePyramid::new_empty();
			for level in 0..=max_level {
				src_pyramid.insert_bbox(&TileBBox::new_full(level).unwrap()).unwrap();
			}
			pyramid_raw.union(&src_pyramid);
			let source = DummyImageSource::from_color(color, 4, TileFormat::PNG, Some(src_pyramid)).unwrap();
			traversal.intersect(source.metadata().traversal()).unwrap();
			original_sources.push(Box::new(source));
		}

		let level_max = pyramid_raw.level_max().unwrap();

		// Wrap each source the way auto_overscale=true does
		for source in original_sources {
			let filled = FillOverscale::new(source, Some(level_max), TilesRuntime::new_silent())
				.await
				.unwrap();
			sources.push(SourceEntry::Filled(Arc::new(filled)));
		}

		let metadata = TileSourceMetadata::new(
			TileFormat::PNG,
			TileCompression::Uncompressed,
			traversal,
			Some(pyramid_raw),
		);
		let tilejson = TileJSON::default();

		let op = Operation {
			metadata,
			sources,
			source_types: vec![],
			tilejson,
			lossless: false,
			runtime: TilesRuntime::new_silent(),
		};

		let coord = TileCoord::new(request_level, 0, 0).unwrap();
		let result = op.tile_stream(coord.to_tile_bbox()).await.unwrap().to_vec().await;

		if result.is_empty() {
			return None;
		}
		let (_, mut tile) = result.into_iter().next().unwrap();
		let color = tile.as_image().unwrap().average_color();
		Some(rgba_to_hex(&color))
	}

	// Note on layer ordering in `tile()`:
	// - entries[0] is the TOP/foreground layer (overlaid on top of others)
	// - entries[N-1] is the BOTTOM/background layer
	// The function iterates entries in order; each new entry becomes the
	// background onto which the accumulated foreground is composited.

	/// Single source at native level — should return source color.
	#[tokio::test]
	async fn test_auto_overscale_single_source_native_level() {
		let color = auto_overscale_color_test(
			&[(&[255, 0, 0, 255], 3)], // red, max level 3
			3,
		)
		.await;
		assert_eq!(color.as_deref(), Some("FF0000FF"));
	}

	/// Single source at overscaled level — all overscaled, should return None.
	#[tokio::test]
	async fn test_auto_overscale_single_source_overscaled_level() {
		let color = auto_overscale_color_test(
			&[(&[255, 0, 0, 255], 3)], // red, max level 3
			5,
		)
		.await;
		assert_eq!(color, None);
	}

	/// Two sources both overscaled — should return None.
	#[tokio::test]
	async fn test_auto_overscale_all_overscaled_returns_none() {
		let color = auto_overscale_color_test(
			&[
				(&[255, 0, 0, 255], 2), // red, level 0-2
				(&[0, 255, 0, 255], 3), // green, level 0-3
			],
			5, // both overscaled at level 5
		)
		.await;
		assert_eq!(color, None);
	}

	/// Two semi-transparent sources, both native — should blend.
	/// entries[0] = semi-transparent foreground (top), entries[1] = opaque background (bottom).
	#[tokio::test]
	async fn test_auto_overscale_two_native_layers_blend() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 255, 0, 128], 5), // green semi-transparent foreground (top)
				(&[255, 0, 0, 255], 5), // red opaque background (bottom)
			],
			3,
		)
		.await;
		assert!(color.is_some());
		let c = color.unwrap();
		// Should be a blend of green over red, not pure red or pure green
		assert_ne!(c, "FF0000FF", "background should have been modified by foreground");
		assert_ne!(c, "00FF0080", "foreground should have been composited onto background");
	}

	/// Foreground (top layer, entries[0]) is native, background (bottom, entries[1]) is overscaled.
	/// The overscaled background should still be blended underneath the native foreground.
	/// BUG: The optimization path at line 270 uses tile() for the overscaled entries,
	///      but tile() returns None when has_native_tile is false, dropping the background.
	#[tokio::test]
	async fn test_auto_overscale_top_native_bottom_overscaled() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 0, 255, 128], 5), // blue semi-transparent foreground (top, native at level 5)
				(&[255, 0, 0, 255], 3), // red opaque background (bottom, overscaled at level 5)
			],
			5,
		)
		.await;
		// Foreground is native → tile should exist
		assert!(color.is_some(), "tile should exist because foreground is native");
		let c = color.unwrap();
		// Blue semi-transparent over red opaque should produce a blended color
		// If the bug exists, background is dropped and we get only semi-transparent blue "0000FF80"
		assert_ne!(c, "0000FF80", "overscaled background was not blended in");
	}

	/// Foreground (top, entries[0]) is overscaled, background (bottom, entries[1]) is native.
	/// The overscaled foreground should still be composited onto the native background.
	/// BUG: The optimization path streams from the first entry when it's the only native one.
	///      When entries[1] is native, the default path is used. But since entries[0] is
	///      overscaled and listed first in tile(), the result might still be correct
	///      IF the default path handles mixed native/overscaled correctly.
	#[tokio::test]
	async fn test_auto_overscale_top_overscaled_bottom_native() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 255, 0, 128], 3), // green semi-transparent foreground (top, overscaled at level 5)
				(&[255, 0, 0, 255], 5), // red opaque background (bottom, native at level 5)
			],
			5,
		)
		.await;
		// Background is native → tile should exist
		assert!(color.is_some(), "tile should exist because background is native");
		let c = color.unwrap();
		// Green semi-transparent over red opaque should produce a blended color
		// If the bug exists, the overscaled foreground is dropped → pure red
		assert_ne!(c, "FF0000FF", "overscaled foreground was not blended in");
	}

	/// Three layers at different zoom levels: bottom=native, middle=overscaled, top=overscaled.
	/// All three should be blended.
	#[tokio::test]
	async fn test_auto_overscale_three_layers_bottom_native() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 0, 255, 128], 2), // blue semi-transparent (top, overscaled at level 5)
				(&[0, 255, 0, 128], 3), // green semi-transparent (middle, overscaled at level 5)
				(&[255, 0, 0, 255], 5), // red opaque (bottom, native at level 5)
			],
			5,
		)
		.await;
		// Bottom source is native → should produce a tile
		assert!(color.is_some(), "tile should exist because bottom layer is native");
		let c = color.unwrap();
		// Pure red means overscaled layers were dropped
		assert_ne!(c, "FF0000FF", "overscaled layers were not blended in");
	}

	/// Three layers at different zoom levels: bottom=overscaled, middle=overscaled, top=native.
	/// All three should be blended.
	#[tokio::test]
	async fn test_auto_overscale_three_layers_top_native() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 0, 255, 128], 5), // blue semi-transparent (top, native at level 5)
				(&[0, 255, 0, 128], 3), // green semi-transparent (middle, overscaled at level 5)
				(&[255, 0, 0, 255], 2), // red opaque (bottom, overscaled at level 5)
			],
			5,
		)
		.await;
		// Top source is native → should produce a tile
		assert!(color.is_some(), "tile should exist because top layer is native");
		let c = color.unwrap();
		// Pure semi-transparent blue means overscaled layers were dropped
		assert_ne!(c, "0000FF80", "overscaled layers were not blended in");
	}

	/// Helper: build an Operation from SourceEntries and collect a single tile.
	/// Returns `(tile_from_operation, tile_from_first_source_alone)` for blob comparison.
	async fn tiles_for_blob_comparison(
		layers: &[(&[u8], u8)], // (RGBA color, max zoom level)
		request_level: u8,
	) -> (Tile, Tile) {
		let mut sources: Vec<SourceEntry> = Vec::new();
		let mut pyramid_raw = TilePyramid::new_empty();
		let mut traversal = Traversal::new_any();

		let mut original_sources: Vec<Box<dyn TileSource>> = Vec::new();
		for &(color, max_level) in layers {
			let mut src_pyramid = TilePyramid::new_empty();
			for level in 0..=max_level {
				src_pyramid.insert_bbox(&TileBBox::new_full(level).unwrap()).unwrap();
			}
			pyramid_raw.union(&src_pyramid);
			let source = DummyImageSource::from_color(color, 4, TileFormat::PNG, Some(src_pyramid)).unwrap();
			traversal.intersect(source.metadata().traversal()).unwrap();
			original_sources.push(Box::new(source));
		}

		let level_max = pyramid_raw.level_max().unwrap();

		// Build a standalone copy of the first source for comparison
		let first_color = layers[0].0;
		let first_max = layers[0].1;
		let mut first_pyramid = TilePyramid::new_empty();
		for level in 0..=first_max {
			first_pyramid.insert_bbox(&TileBBox::new_full(level).unwrap()).unwrap();
		}
		let first_source_standalone =
			DummyImageSource::from_color(first_color, 4, TileFormat::PNG, Some(first_pyramid)).unwrap();

		for source in original_sources {
			let filled = FillOverscale::new(source, Some(level_max), TilesRuntime::new_silent())
				.await
				.unwrap();
			sources.push(SourceEntry::Filled(Arc::new(filled)));
		}

		let metadata = TileSourceMetadata::new(
			TileFormat::PNG,
			TileCompression::Uncompressed,
			traversal,
			Some(pyramid_raw),
		);
		let tilejson = TileJSON::default();

		let op = Operation {
			metadata,
			sources,
			source_types: vec![],
			tilejson,
			lossless: false,
			runtime: TilesRuntime::new_silent(),
		};

		let coord = TileCoord::new(request_level, 0, 0).unwrap();
		let bbox = coord.to_tile_bbox();

		let mut op_tiles = op.tile_stream(bbox).await.unwrap().to_vec().await;
		assert_eq!(op_tiles.len(), 1, "expected exactly one tile");
		let (_, op_tile) = op_tiles.remove(0);

		let standalone_tile = first_source_standalone.tile(&coord).await.unwrap().unwrap();

		(op_tile, standalone_tile)
	}

	/// When the foreground (first source) is opaque (RGB, no alpha) and covers everything,
	/// the blob should be preserved byte-for-byte — no decode/blend/re-encode.
	#[tokio::test]
	async fn test_opaque_foreground_preserves_blob() {
		let (mut op_tile, mut standalone_tile) = tiles_for_blob_comparison(
			&[
				(&[255, 0, 0], 5),      // red opaque RGB foreground (native at level 3)
				(&[0, 255, 0, 128], 3), // green semi-transparent background (overscaled at level 3)
			],
			3,
		)
		.await;

		// The operation tile should be byte-identical to the standalone first source tile
		assert_eq!(
			op_tile.as_blob(&Uncompressed).unwrap(),
			standalone_tile.as_blob(&Uncompressed).unwrap(),
			"opaque foreground tile was re-encoded when it should have been preserved"
		);
	}

	/// When the foreground is semi-transparent (RGBA with alpha < 255), blending with
	/// background layers must happen, so the blob will differ from the standalone source.
	#[tokio::test]
	async fn test_semitransparent_foreground_triggers_reencoding() {
		let (mut op_tile, mut standalone_tile) = tiles_for_blob_comparison(
			&[
				(&[255, 0, 0, 128], 5), // red semi-transparent foreground (native at level 3)
				(&[0, 255, 0, 255], 3), // green opaque background (overscaled at level 3)
			],
			3,
		)
		.await;

		// The operation tile should differ because blending happened
		assert_ne!(
			op_tile.as_blob(&Uncompressed).unwrap(),
			standalone_tile.as_blob(&Uncompressed).unwrap(),
			"semi-transparent foreground tile was NOT re-encoded — blending didn't happen"
		);
	}

	/// When the foreground is opaque RGBA (all pixels alpha=255), the header reports HasAlpha
	/// but pixel scanning reveals full opacity. The blob should still be preserved.
	#[tokio::test]
	async fn test_opaque_rgba_foreground_preserves_blob() {
		let (mut op_tile, mut standalone_tile) = tiles_for_blob_comparison(
			&[
				(&[255, 0, 0, 255], 5), // red opaque RGBA foreground (native at level 3)
				(&[0, 255, 0, 128], 3), // green semi-transparent background (overscaled at level 3)
			],
			3,
		)
		.await;

		// Even though the format has an alpha channel, the tile is fully opaque,
		// so it should be preserved without re-encoding
		assert_eq!(
			op_tile.as_blob(&Uncompressed).unwrap(),
			standalone_tile.as_blob(&Uncompressed).unwrap(),
			"opaque RGBA foreground tile was re-encoded when it should have been preserved"
		);
	}

	/// An opaque upscaled layer on top ends the blend before the layer beneath,
	/// which has a tile of its own here, is asked. The tile is emitted all the
	/// same: the place has a tile, and what shows is the layer on top. This
	/// used to return nothing, in v5.0.0 too, which left a hole wherever a
	/// low-resolution opaque layer lay over a high-resolution one.
	#[tokio::test]
	async fn test_auto_overscale_opaque_overscaled_foreground() {
		let color = auto_overscale_color_test(
			&[
				(&[0, 255, 0, 255], 3), // green opaque foreground (top, overscaled at level 5)
				(&[255, 0, 0, 255], 5), // red opaque background (bottom, native at level 5)
			],
			5,
		)
		.await;
		assert_eq!(color, Some("00FF00FF".to_string()));
	}

	// ============================================================================
	// Boundary tests: native vs overscaled at exact transition levels
	// ============================================================================

	/// Single source: verify exact boundary between native and overscaled.
	#[rstest]
	#[case(3, 2, true)] // request below native_max → returns tile
	#[case(3, 3, true)] // request == native_max → returns tile
	#[case(3, 4, false)] // request == native_max + 1 → all overscaled, returns None
	#[case(3, 5, false)] // request > native_max + 1 → returns None
	#[tokio::test]
	async fn test_boundary_single_source(#[case] native_max: u8, #[case] request_level: u8, #[case] expect_tile: bool) {
		let result = auto_overscale_color_test(&[(&[255, 0, 0, 255], native_max)], request_level).await;
		assert_eq!(
			result.is_some(),
			expect_tile,
			"native_max={native_max}, request_level={request_level}"
		);
	}

	/// Two sources at different native levels: verify the transition where one
	/// becomes overscaled but the other is still native.
	#[rstest]
	#[case(3, true)] // both native → returns tile
	#[case(4, true)] // first overscaled (max=3), second still native (max=5) → returns tile
	#[case(5, true)] // first overscaled, second at boundary (max=5) → returns tile
	#[case(6, false)] // both overscaled → returns None
	#[tokio::test]
	async fn test_boundary_two_sources(#[case] request_level: u8, #[case] expect_tile: bool) {
		let result = auto_overscale_color_test(
			&[
				(&[255, 0, 0, 128], 3), // source A: native up to level 3
				(&[0, 255, 0, 255], 5), // source B: native up to level 5
			],
			request_level,
		)
		.await;
		assert_eq!(result.is_some(), expect_tile, "request_level={request_level}");
	}

	/// "All overscaled returns None" regardless of source count (1, 2, 3).
	#[rstest]
	#[case(1)]
	#[case(2)]
	#[case(3)]
	#[tokio::test]
	async fn test_all_overscaled_returns_none_any_count(#[case] source_count: usize) {
		// All sources have native data up to level 2; request at level 4.
		let layers: Vec<(&[u8], u8)> = (0..source_count).map(|_| (&[255, 0, 0, 128][..], 2u8)).collect();
		let result = auto_overscale_color_test(&layers, 4).await;
		assert_eq!(
			result, None,
			"expected None for {source_count} source(s) all overscaled"
		);
	}

	/// With 3 sources, having ANY single one native should produce a tile.
	#[rstest]
	#[case(0)] // only source 0 is native
	#[case(1)] // only source 1 is native
	#[case(2)] // only source 2 is native
	#[tokio::test]
	async fn test_mixed_any_native_produces_tile(#[case] native_index: usize) {
		let mut layers: Vec<(&[u8], u8)> = vec![
			(&[255, 0, 0, 128], 2), // overscaled at level 5
			(&[0, 255, 0, 128], 2), // overscaled at level 5
			(&[0, 0, 255, 255], 2), // overscaled at level 5
		];
		// Make exactly one source native at the request level
		layers[native_index].1 = 5;

		let result = auto_overscale_color_test(&layers, 5).await;
		assert!(result.is_some(), "expected tile when source {native_index} is native");
	}

	// ============================================================================
	// Big requests
	// ============================================================================

	/// A source that counts how often its coordinates are listed.
	#[derive(Debug)]
	struct CountingSource(DummyImageSource, Arc<std::sync::atomic::AtomicUsize>);

	#[async_trait]
	impl TileSource for CountingSource {
		fn source_type(&self) -> Arc<SourceType> {
			self.0.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			self.0.metadata()
		}

		fn tilejson(&self) -> &TileJSON {
			self.0.tilejson()
		}

		async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
			self.0.tile(coord).await
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			self.0.tile_stream(bbox).await
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			self.0.tile_coord_stream(bbox).await
		}
	}

	/// A whole level is answered cell by cell, and a cell is only set up when
	/// its turn is near. Setting up all of them first held every coordinate
	/// of the request in memory before the first tile: 486 MB for one level
	/// at zoom 12, where v5.0.0 needed 35 MB.
	#[tokio::test]
	async fn a_big_request_is_set_up_cell_by_cell() -> Result<()> {
		use std::sync::atomic::Ordering::Relaxed;

		let level = 8u8;
		let listed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let pyramid = TilePyramid::new_full_up_to(level);
		let source = DummyImageSource::from_color(&[255, 0, 0, 128], 4, TileFormat::PNG, Some(pyramid.clone()))?;
		let filled = FillOverscale::new(
			Box::new(CountingSource(source, Arc::clone(&listed))),
			Some(level),
			TilesRuntime::new_silent(),
		)
		.await?;

		let op = Operation {
			metadata: TileSourceMetadata::new(
				TileFormat::PNG,
				TileCompression::Uncompressed,
				Traversal::new_any(),
				Some(pyramid),
			),
			sources: vec![SourceEntry::Filled(Arc::new(filled))],
			source_types: vec![],
			tilejson: TileJSON::default(),
			lossless: false,
			runtime: TilesRuntime::new_silent(),
		};

		// 256 × 256 tiles: 64 cells.
		let bbox = TileBBox::new_full(level)?;
		let cells = bbox.iter_grid(MAX_BBOX_SIZE).count();
		assert_eq!(cells, 64);

		let mut stream = op.tile_stream(bbox).await?;
		assert_eq!(listed.load(Relaxed), 0, "nothing is set up before the stream is read");

		assert!(stream.next().await.is_some());
		let after_first_tile = listed.load(Relaxed);
		assert!(
			after_first_tile <= CELLS_IN_ADVANCE + 2,
			"{after_first_tile} of {cells} cells were set up for the first tile"
		);

		// And all of it still arrives.
		let mut count = 1;
		while stream.next().await.is_some() {
			count += 1;
		}
		assert_eq!(count, 256 * 256);
		assert_eq!(listed.load(Relaxed), cells);
		Ok(())
	}

	/// A source that fails to deliver one of its tiles.
	#[derive(Debug)]
	struct FailingSource(DummyImageSource, TileCoord);

	#[async_trait]
	impl TileSource for FailingSource {
		fn source_type(&self) -> Arc<SourceType> {
			self.0.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			self.0.metadata()
		}

		fn tilejson(&self) -> &TileJSON {
			self.0.tilejson()
		}

		async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
			anyhow::ensure!(*coord != self.1, "the disk is on fire");
			self.0.tile(coord).await
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			self.0.tile_stream(bbox).await
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			self.0.tile_coord_stream(bbox).await
		}
	}

	/// A tile that cannot be blended used to panic inside the stream, which
	/// took the panic for a tile that is not there: a line in the log, a hole
	/// in the output, and exit code 0.
	#[tokio::test]
	async fn a_tile_that_cannot_be_blended_is_reported_to_the_runtime() -> Result<()> {
		let level = 2u8;
		let broken = TileCoord::new(level, 1, 2)?;
		let pyramid = TilePyramid::new_full_up_to(level);
		let source = DummyImageSource::from_color(&[255, 0, 0, 128], 4, TileFormat::PNG, Some(pyramid.clone()))?;

		// What `convert` does: errors on record make it fail once the stream
		// has drained.
		let runtime = TilesRuntime::new_silent();
		runtime.set_abort_on_error(true);

		let op = Operation {
			metadata: TileSourceMetadata::new(
				TileFormat::PNG,
				TileCompression::Uncompressed,
				Traversal::new_any(),
				Some(pyramid),
			),
			sources: vec![SourceEntry::Plain(Arc::new(FailingSource(source, broken)))],
			source_types: vec![],
			tilejson: TileJSON::default(),
			lossless: false,
			runtime: runtime.clone(),
		};

		let tiles = op.tile_stream(TileBBox::new_full(level)?).await?.to_vec().await;
		assert_eq!(tiles.len(), 15, "the other tiles still arrive");
		assert_eq!(runtime.error_count(), 1);
		assert!(runtime.had_errors(), "a conversion has to fail on this");

		// Asked for by itself, as the server does, the tile is an error.
		assert!(op.tile(&broken).await.is_err());
		Ok(())
	}

	// ============================================================================
	// Layers that are read by block
	// ============================================================================

	/// A source that, like an overview, is cheap to read in blocks of 16×16 and
	/// refuses requests for single tiles. It notes the size of every block.
	#[derive(Debug)]
	struct BlockSource {
		inner: DummyImageSource,
		metadata: TileSourceMetadata,
		blocks: Arc<std::sync::Mutex<Vec<u64>>>,
	}

	impl BlockSource {
		fn new(color: &[u8], level: u8) -> Result<Self> {
			let pyramid = TilePyramid::new_full_up_to(level);
			let inner = DummyImageSource::from_color(color, 4, TileFormat::PNG, Some(pyramid))?;
			let mut metadata = inner.metadata().clone();
			metadata.set_preferred_traversal(Traversal::new(TraversalOrder::DepthFirst, 16, 16)?);
			Ok(Self {
				inner,
				metadata,
				blocks: Arc::default(),
			})
		}
	}

	#[async_trait]
	impl TileSource for BlockSource {
		fn source_type(&self) -> Arc<SourceType> {
			self.inner.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			&self.metadata
		}

		fn tilejson(&self) -> &TileJSON {
			self.inner.tilejson()
		}

		async fn tile(&self, _coord: &TileCoord) -> Result<Option<Tile>> {
			anyhow::bail!("asked for a single tile")
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			self.blocks.lock().unwrap().push(bbox.count_tiles());
			self.inner.tile_stream(bbox).await
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			self.inner.tile_coord_stream(bbox).await
		}
	}

	/// An overview used to be asked for one tile at a time. That rebuilt its
	/// blocks over and over, and fell under the limit for single requests, so
	/// converting a stack with an overview above 16,384 base tiles failed.
	///
	/// A layer that is hidden is still not read at all.
	#[rstest]
	#[case::translucent_on_top(128, vec![256; 4])]
	#[case::opaque_on_top(255, vec![])]
	#[tokio::test]
	async fn a_layer_that_prefers_blocks_is_read_by_block(
		#[case] alpha_on_top: u8,
		#[case] blocks_beneath: Vec<u64>,
	) -> Result<()> {
		let level = 5u8;
		let top = BlockSource::new(&[255, 0, 0, alpha_on_top], level)?;
		let bottom = BlockSource::new(&[0, 0, 255, 255], level)?;
		let (read_on_top, read_beneath) = (Arc::clone(&top.blocks), Arc::clone(&bottom.blocks));

		let runtime = TilesRuntime::new_silent();
		let op = Operation {
			metadata: top.metadata.clone(),
			sources: vec![SourceEntry::Plain(Arc::new(top)), SourceEntry::Plain(Arc::new(bottom))],
			source_types: vec![],
			tilejson: TileJSON::default(),
			lossless: false,
			runtime: runtime.clone(),
		};

		let tiles = op.tile_stream(TileBBox::new_full(level)?).await?.to_vec().await;
		assert_eq!(runtime.error_count(), 0);
		assert_eq!(tiles.len(), 32 * 32);
		assert_eq!(*read_on_top.lock().unwrap(), vec![256; 4]);
		assert_eq!(*read_beneath.lock().unwrap(), blocks_beneath);
		Ok(())
	}

	/// Read by block or one at a time, the tiles are the same: with gaps in the
	/// overview, with created tiles in those gaps, and next to a layer that is
	/// not read by block.
	#[rstest]
	#[case::as_they_are("")]
	#[case::with_created_tiles("auto_overscale=true")]
	#[tokio::test]
	async fn tiles_read_by_block_are_the_tiles_read_alone(#[case] args: &str) -> Result<()> {
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				r"from_stacked_raster {args} [
					from_color color=00FF0080 format=png tile_size=256 | filter level_min=4 level_max=4 bbox=[-170,-60,-10,60] | raster_overview,
					from_color color=FF000080 format=png tile_size=256 | filter level_max=5 bbox=[-60,-40,60,40],
					from_color color=0000FF format=png tile_size=256 | filter level_max=2
				]"
			))
			.await?;

		for level in 0..=5 {
			let mut streamed = op.tile_stream(TileBBox::new_full(level)?).await?.to_map().await;
			for coord in TileBBox::new_full(level)?.iter_coords() {
				let single = op.tile(&coord).await?.map(Tile::into_image).transpose()?;
				let streamed = streamed.remove(&coord).map(Tile::into_image).transpose()?;
				assert!(single == streamed, "{coord:?} differs");
			}
		}
		Ok(())
	}

	/// The order an overview is cheapest to read in gets through the stack.
	#[rstest]
	#[case::with_an_overview("| raster_overview", Some(Traversal::new(TraversalOrder::DepthFirst, 16, 16).unwrap()))]
	#[case::without_one("", None)]
	#[tokio::test]
	async fn a_stack_keeps_the_preferred_order(
		#[case] overview: &str,
		#[case] expected: Option<Traversal>,
	) -> Result<()> {
		let layer = "from_color color=FF0000 format=png tile_size=256 | filter level_max=3";
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_stacked_raster [ {layer}, {layer} {overview} ]"))
			.await?;
		assert_eq!(op.metadata().preferred_traversal(), expected.as_ref());
		assert!(op.metadata().traversal().is_any(), "it is only a preference");
		Ok(())
	}

	// ============================================================================
	// Layers with gaps
	// ============================================================================

	/// Half-transparent green everywhere to level 5; beneath it red, in the
	/// west to level 5 and in the east only to level 3; beneath that blue, to
	/// level 2.
	const THREE_LAYERS: &str = r"from_stacked_raster auto_overscale=true [
		from_color color=00FF0080 format=png tile_size=256 | filter level_max=5,
		from_stacked_raster [
			from_color color=FF0000 format=png tile_size=256 | filter level_max=5 bbox=[-170,-60,-10,60],
			from_color color=FF0000 format=png tile_size=256 | filter level_max=3 bbox=[10,-60,170,60]
		],
		from_color color=0000FF format=png tile_size=256 | filter level_max=2
	]";

	/// A layer used to be upscaled only above its own highest level. Where it
	/// had a gap below that, it dropped out, and the layer beneath it showed:
	/// in the east at level 5 the result was green over blue, though the red
	/// layer has that place at level 3.
	#[rstest]
	#[case::west_at_level_5(5, 8, 16)]
	#[case::east_at_level_3(3, 6, 4)]
	#[case::east_at_level_5(5, 24, 16)]
	#[tokio::test]
	async fn a_layer_with_a_gap_contributes_what_it_has_below(#[case] level: u8, #[case] x: u32, #[case] y: u32) {
		let factory = PipelineFactory::new_dummy();
		let op = factory.operation_from_vpl(THREE_LAYERS).await.unwrap();

		let bbox = TileCoord::new(level, x, y).unwrap().to_tile_bbox();
		let mut tiles = op.tile_stream(bbox).await.unwrap().to_vec().await;
		let color = tiles.pop().unwrap().1.into_image().unwrap().average_color();
		assert_eq!(color, [127, 128, 0], "green over red");
	}

	/// The coordinates listed are the ones a tile is emitted at: where some
	/// layer has a tile of its own, and nowhere else. Whichever way round the
	/// layers lie: with the low-resolution one on top, its upscale hides the
	/// region's own tiles, and they are emitted all the same.
	#[rstest]
	#[case::region_on_top(
		"from_color color=FF0000 format=png tile_size=256 | filter level_max=5 bbox=[10,10,40,40]",
		"from_color color=0000FF format=png tile_size=256 | filter level_max=2"
	)]
	#[case::world_on_top(
		"from_color color=0000FF format=png tile_size=256 | filter level_max=2",
		"from_color color=FF0000 format=png tile_size=256 | filter level_max=5 bbox=[10,10,40,40]"
	)]
	#[tokio::test]
	async fn coordinates_are_listed_where_tiles_are_emitted(#[case] top: &str, #[case] bottom: &str) -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_stacked_raster auto_overscale=true [ {top}, {bottom} ]"))
			.await?;

		for level in [2u8, 4, 5] {
			let bbox = TileBBox::new_full(level)?;
			let mut tiles: Vec<TileCoord> = op
				.tile_stream(bbox)
				.await?
				.to_vec()
				.await
				.into_iter()
				.map(|t| t.0)
				.collect();
			let mut coords: Vec<TileCoord> = op
				.tile_coord_stream(bbox)
				.await?
				.to_vec()
				.await
				.into_iter()
				.map(|t| t.0)
				.collect();
			tiles.sort_by_key(|c| (c.x, c.y));
			coords.sort_by_key(|c| (c.x, c.y));
			assert_eq!(tiles, coords, "level {level}");
			// At level 2 the whole world; above it only the region.
			let whole_level = 1usize << (2 * level);
			assert!(!tiles.is_empty(), "level {level}");
			assert_eq!(
				tiles.len() == whole_level,
				level == 2,
				"level {level}: {} tiles",
				tiles.len()
			);
		}
		Ok(())
	}

	/// A layer that is opaque and has a gap inside its own levels, over a
	/// layer with tiles of its own. In the gap the upper layer delivers an
	/// upscale of what it has below, which is opaque and ends the blend. The
	/// tile is emitted: the lower layer has one there.
	#[tokio::test]
	async fn an_opaque_layer_with_a_gap_does_not_leave_a_hole() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		// Red: everywhere to level 2, and in the west to level 4. Blue beneath:
		// everywhere to level 4.
		let op = factory
			.operation_from_vpl(
				r"from_stacked_raster auto_overscale=true [
					from_stacked_raster [
						from_color color=FF0000 format=png tile_size=256 | filter level_max=4 bbox=[-170,-60,-10,60],
						from_color color=FF0000 format=png tile_size=256 | filter level_max=2
					],
					from_color color=0000FF format=png tile_size=256 | filter level_max=4
				]",
			)
			.await?;

		for level in [3u8, 4] {
			let bbox = TileBBox::new_full(level)?;
			let tiles = op.tile_stream(bbox).await?.to_vec().await;
			assert_eq!(tiles.len(), 1 << (2 * level), "level {level}: every tile is there");
			assert_eq!(op.tile_coord_stream(bbox).await?.to_vec().await.len(), tiles.len());
			// Red everywhere: its own tiles in the west, upscaled in the east.
			for (coord, tile) in tiles {
				assert_eq!(tile.into_image()?.average_color(), [255, 0, 0], "{coord:?}");
			}
		}
		Ok(())
	}

	// ============================================================================
	// Elevation tiles
	// ============================================================================

	const HEIGHTS: &str = "from_color color=10203080 format=webp tile_size=256 | meta_update schema=\"dem/mapbox\"";

	/// A stack of elevation sources is an elevation source. It used to say
	/// `rgba`, and with that everything behind it treated heights as colors:
	/// `raster_overscale` scaled them channel by channel, `raster_format` and
	/// `convert` encoded them with loss.
	#[tokio::test]
	async fn a_stack_of_elevation_sources_keeps_the_schema() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_stacked_raster [ {HEIGHTS}, {HEIGHTS} ]"))
			.await?;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterDEMMapbox));

		// Two translucent layers are blended, which makes a new tile. It is
		// encoded without loss.
		let bbox = TileCoord::new(3, 2, 2)?.to_tile_bbox();
		let tile = op.tile_stream(bbox).await?.to_vec().await.remove(0).1;
		assert!(!tile.has_blob(), "blended, so not encoded yet");
		assert_eq!(tile.format_quality(), Some(100));

		// A single layer is passed on with its bytes: it is looked at, to see
		// whether anything beneath could show, but not encoded again.
		let op = factory
			.operation_from_vpl(&format!("from_stacked_raster [ {HEIGHTS} ]"))
			.await?;
		let tile = op.tile_stream(bbox).await?.to_vec().await.remove(0).1;
		assert!(tile.has_blob(), "passed on with its bytes");
		Ok(())
	}

	/// Heights blended with colors, or with heights in another encoding, are
	/// neither. And heights cannot go into a format without a lossless encoding.
	#[rstest]
	#[case::with_an_image(
		"from_color color=10203080 format=webp tile_size=256",
		"",
		"with tiles of another schema"
	)]
	#[case::with_another_encoding(
		"from_color color=10203080 format=webp tile_size=256 | meta_update schema=\"dem/terrarium\"",
		"",
		"with tiles of another schema"
	)]
	#[case::into_jpeg(HEIGHTS, "format=jpg", "has no lossless encoding")]
	#[tokio::test]
	async fn a_stack_refuses_what_would_spoil_elevation_tiles(
		#[case] other: &str,
		#[case] args: &str,
		#[case] reason: &str,
	) {
		let factory = PipelineFactory::new_dummy();
		let error = factory
			.operation_from_vpl(&format!("from_stacked_raster {args} [ {HEIGHTS}, {other} ]"))
			.await
			.unwrap_err();
		let message = format!("{error:#}");
		assert!(message.contains(reason), "{message}");
		assert!(message.contains("dem/mapbox"), "{message}");
	}

	/// An elevation schema this version does not know is treated like any other.
	#[tokio::test]
	async fn a_stack_keeps_an_elevation_schema_this_version_does_not_know() -> Result<()> {
		let future = "from_color color=10203080 format=webp tile_size=256 | meta_update schema=\"dem/future\"";
		let factory = PipelineFactory::new_dummy();

		let op = factory
			.operation_from_vpl(&format!("from_stacked_raster [ {future}, {future} ]"))
			.await?;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::try_from("dem/future")?));

		let error = factory
			.operation_from_vpl(&format!("from_stacked_raster [ {future}, {HEIGHTS} ]"))
			.await
			.unwrap_err();
		assert!(
			format!("{error:#}").contains("with tiles of another schema"),
			"{error:#}"
		);
		Ok(())
	}

	/// Images of different kinds still stack: an opaque format under one with
	/// transparency is the ordinary case.
	#[tokio::test]
	async fn images_with_and_without_alpha_still_stack() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_stacked_raster format=png [ from_color color=FF000080 format=png tile_size=256, from_color color=0000FF format=jpg tile_size=256 ]",
			)
			.await?;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterRGBA));
		Ok(())
	}

	/// Heights of that schema cannot be scaled, so a stack that would have to
	/// scale them says so; one that leaves its sources as they are does not.
	#[tokio::test]
	async fn an_elevation_schema_that_cannot_be_scaled_is_refused_with_auto_overscale() {
		let factory = PipelineFactory::new_dummy();
		let stack = |auto_overscale: bool| {
			format!(
				"from_stacked_raster auto_overscale={auto_overscale} [ from_color format=png tile_size=256 | meta_update schema=\"dem/versatiles\" ]"
			)
		};

		assert!(factory.operation_from_vpl(&stack(false)).await.is_ok());
		let error = factory.operation_from_vpl(&stack(true)).await.unwrap_err();
		assert!(format!("{error:#}").contains("dem/versatiles"), "{error:#}");
	}
}
