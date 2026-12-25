//! Filling gaps: every tile the source lacks is created from the nearest tile
//! it has at a lower zoom level.
//!
//! Three questions are kept apart here, because they cost very different
//! amounts:
//!
//! - *Where can a tile be created at all?* Answered once, when the operation is
//!   built, as a [`FillRegion`] ([`FillOverscale::fill`]).
//! - *Which tile would it be created from, and would it be empty?* Answered
//!   from the source's index and from [`Mask`]s, without scaling anything
//!   ([`FillOverscale::resolve`]).
//! - *What does it look like?* Only asked for tiles that passed the first two.

use std::{
	collections::{HashMap, HashSet},
	fmt::Debug,
	sync::{Arc, Mutex},
};

use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt, stream};
use moka::{future::Cache, policy::EvictionPolicy};
use versatiles_container::{SharedTileSource, SourceType, Tile, TileSource, TileSourceMetadata, TilesRuntime};
use versatiles_core::{
	ConcurrencyLimits, MAX_ZOOM_LEVEL, SharedWork, TileBBox, TileCoord, TileCover, TileFormat, TileJSON, TilePyramid,
	TileSchema, TileStream,
};
use versatiles_image::DynamicImage;

use super::{mask::Mask, region::FillRegion, scale::Scaling};
use crate::helpers::tile_boxes::boxes_covering;

/// A request for more tiles than this along one edge is answered box by box,
/// so that what has to be remembered about a box stays small.
const MAX_BOX_SIZE: u32 = 256;

/// How many tiles of the source's lowest levels are looked at when the
/// operation is built, to cut the area tiles are created in down to where
/// those tiles have content.
const MAX_MASKED_TILES: u64 = 64;

/// How many tiles are created from one source tile in one go. Small, because
/// every one of them is a decoded image until something encodes it.
const TILES_PER_TASK: usize = 16;

/// Source tiles are read in blocks of this many along one edge. Three such
/// blocks are held at a time, which has to fit into [`ENCODED_BYTES`]:
/// a tile dropped from there is read again.
const SOURCE_BLOCK_SIZE: u32 = 16;

/// How many blocks of source tiles are read at once.
const SOURCE_BLOCKS_READING: usize = 4;

/// Encoded tiles kept between their mask and their image, in bytes.
const ENCODED_BYTES: u64 = 256 * 1024 * 1024;

/// Creates every tile its source lacks, up to `level_max`, from the nearest
/// tile the source has at a lower zoom level. Tiles the source has are passed
/// on untouched.
#[derive(Clone)]
pub struct FillOverscale {
	/// The operation's VPL tag, for log lines and errors.
	name: &'static str,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	source: SharedTileSource,
	/// The tiles the source has.
	native: Arc<TilePyramid>,
	/// Where a tile may be created. Decided when the operation is built;
	/// whether a tile there really has content is decided per tile.
	fill: Arc<FillRegion>,
	/// The source's lowest level. Nothing is created at or below it.
	level_min: u8,
	/// The highest level tiles are created at.
	level_max: u8,
	scaling: Scaling,
	/// Decoded source tiles, for scaling. `None` is a tile the source lacks.
	images: Cache<TileCoord, Option<Arc<DynamicImage>>>,
	/// Where source tiles have content. `None` is a tile the source lacks.
	masks: Cache<TileCoord, Option<Arc<Mask>>>,
	/// Opaque source tiles whose mask was settled without decoding them, as
	/// read, until [`image`](Self::image) takes them. Without it, a tile was
	/// read once for its mask and again for its image.
	encoded: Cache<TileCoord, Arc<Tile>>,
	/// Which requests wait for which entry of `images` and `masks`, so that
	/// reading one stops once all of them are cancelled, and only then (#265).
	shared_images: Arc<SharedWork<TileCoord>>,
	shared_masks: Arc<SharedWork<TileCoord>>,
	/// Where a tile that could not be read or created inside a stream is
	/// reported: a stream cannot carry the error, and a conversion has to fail
	/// on it rather than write a container with holes.
	runtime: TilesRuntime,
}

impl Debug for FillOverscale {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("FillOverscale")
			.field("metadata", &self.metadata)
			.field("source", &self.source)
			.field("level_min", &self.level_min)
			.field("level_max", &self.level_max)
			.field("scaling", &self.scaling)
			.finish_non_exhaustive()
	}
}

/// A tile of the source as it is kept: with its mask, and with what its image
/// can be had from without reading it again.
struct SourceTile {
	mask: Mask,
	content: SourceContent,
}

enum SourceContent {
	/// Not decoded, as its header or the metadata settled the mask.
	Encoded(Tile),
	Decoded(DynamicImage),
}

impl SourceTile {
	/// Decodes `tile` only if whether it is opaque is still open.
	fn new(mut tile: Tile, never_transparent: bool) -> Result<Self> {
		if never_transparent || tile.is_opaque()? {
			return Ok(Self {
				mask: Mask::Full,
				content: SourceContent::Encoded(tile),
			});
		}
		let image = tile.into_image()?;
		Ok(Self {
			mask: Mask::from_image(&image),
			content: SourceContent::Decoded(image),
		})
	}
}

impl FillOverscale {
	/// `level_max` defaults to the source's highest level.
	pub async fn new(source: Box<dyn TileSource>, level_max: Option<u8>, runtime: TilesRuntime) -> Result<Self> {
		Self::build("raster_overscale", source, level_max, None, runtime).await
	}

	/// The operation behind `dem_overscale`: the tiles are heights in the
	/// encoding `schema` names, whatever the source's own tile schema says.
	pub async fn for_elevation(
		source: Box<dyn TileSource>,
		level_max: Option<u8>,
		schema: TileSchema,
		runtime: TilesRuntime,
	) -> Result<Self> {
		Self::build("dem_overscale", source, level_max, Some(schema), runtime).await
	}

	async fn build(
		name: &'static str,
		source: Box<dyn TileSource>,
		level_max: Option<u8>,
		schema: Option<TileSchema>,
		runtime: TilesRuntime,
	) -> Result<Self> {
		let source: SharedTileSource = Arc::from(source);
		let native = source.tile_pyramid().await?;
		let level_min = native.level_min().context("source pyramid is empty")?;
		let level_top = native.level_max().context("source pyramid is empty")?;
		let level_max = level_max.unwrap_or(level_top).min(MAX_ZOOM_LEVEL);
		let mut tilejson = source.tilejson().clone();
		if let Some(schema) = schema {
			tilejson.tile_schema = Some(schema);
		}
		let scaling = Scaling::for_source(&tilejson)?;

		let mut operation = Self {
			name,
			metadata: source.metadata().clone(),
			tilejson,
			source,
			native,
			fill: Arc::new(FillRegion::empty()),
			level_min,
			level_max,
			scaling,
			runtime,
			images: Cache::builder()
				.max_capacity(512 * 1024 * 1024)
				.weigher(|_, image: &Option<Arc<DynamicImage>>| {
					// A missing tile costs a cache entry, not nothing: weighed at
					// 8 bytes, 512 MB of them were 67 million entries.
					image.as_ref().map_or(256, |image| image.width() * image.height() * 4)
				})
				.build(),
			masks: Cache::builder()
				.max_capacity(64 * 1024 * 1024)
				.weigher(|_, mask: &Option<Arc<Mask>>| 256 + mask.as_ref().map_or(0, |mask| mask.weight()))
				.build(),
			// LRU, not moka's default TinyLFU: every entry is read once, so
			// TinyLFU would turn new ones away in favour of older ones.
			encoded: Cache::builder()
				.max_capacity(ENCODED_BYTES)
				.eviction_policy(EvictionPolicy::lru())
				.weigher(|_, tile: &Arc<Tile>| u32::try_from(tile.estimated_heap_size()).unwrap_or(u32::MAX))
				.build(),
			shared_images: Arc::default(),
			shared_masks: Arc::default(),
		};

		// Bounds the source declares are where its data is. Without them, the
		// pyramid has to say.
		let bounds = operation.tilejson.bounds.or_else(|| operation.native.geo_extent());
		// Bounds without an area select a tile or none, depending on whether
		// they happen to lie on a tile edge. Either way they are not where the
		// data is.
		if let Some(bounds) = &bounds {
			ensure!(
				bounds.x_min < bounds.x_max && bounds.y_min < bounds.y_max,
				"the bounds of the source, {:?}, have no area, so they do not say where tiles are to be created; \
				 set them with `meta_update bounds=…` in front",
				bounds.as_array()
			);
		}
		let content = operation.content_of_lowest_levels().await?;
		let fill = FillRegion::new(&operation.native, &content, bounds.as_ref(), level_min, level_max)?;

		let (advertised, created) = fill.advertised(&operation.native)?;
		operation.fill = Arc::new(fill);
		operation.metadata.set_tile_pyramid(advertised);
		operation.metadata.update_tilejson(&mut operation.tilejson);

		// Where tiles are created follows from the source's metadata, not from
		// a parameter, so say what was read from it.
		log::info!(
			"{name}: creating {} from levels {level_min}-{level_top}, scaled as {}, inside {}{}",
			describe_created(&created, level_top),
			match scaling {
				Scaling::Color => "color",
				Scaling::Elevation => "elevation",
			},
			bounds.map_or_else(|| "no bounds".to_string(), |b| format!("{:?}", b.as_array())),
			match (content.first(), content.last()) {
				(Some((first, _)), Some((last, _))) =>
					format!(", cut to where the tiles of levels {first}-{last} have content"),
				_ => String::new(),
			}
		);

		Ok(operation)
	}

	/// For the lowest levels of the source, the area in which their tiles have
	/// content, each as tiles of the level at which one tile is one pixel.
	///
	/// One tile at level 0 covers the world, whatever it shows. Taken as it
	/// is, it would have tiles created all over the world from a source that
	/// holds one city, nearly all of them transparent. Its mask says where the
	/// city is, to the pixel, and a pixel is one tile several levels up. The
	/// same holds for the few tiles of the levels above it.
	///
	/// Stops at the first level whose tiles are all opaque: its tiles count in
	/// full, and nothing above it changes that. It stops as well once
	/// [`MAX_MASKED_TILES`] tiles have been looked at; by then the tiles are
	/// small, and the area they cover is close to the area of their content.
	async fn content_of_lowest_levels(&self) -> Result<Vec<(u8, TileCover)>> {
		let mut content = Vec::new();
		if self.never_transparent() {
			return Ok(content);
		}

		let mut budget = MAX_MASKED_TILES;
		let level_top = self.native.level_max().unwrap_or(self.level_min);
		for level in self.level_min..=level_top {
			let tiles = self.native.level_ref(level);
			if tiles.is_empty() {
				continue;
			}
			let Some(rest) = budget.checked_sub(tiles.count_tiles()) else {
				break;
			};
			budget = rest;

			let coords: Vec<TileCoord> = tiles.iter_coords().collect();
			self.read_ahead(coords.clone()).await?;
			let mut masks = Vec::new();
			for coord in &coords {
				if let Some(mask) = self.mask(*coord).await? {
					masks.push((*coord, mask));
				}
			}
			if masks.len() == coords.len() && masks.iter().all(|(_, mask)| **mask == Mask::Full) {
				break;
			}

			// The level at which one tile is one pixel of the finest mask. A
			// mask of an odd size does not map onto tiles, and counts as full.
			let pixel_depth = |mask: &Mask| match mask {
				Mask::Bits { width, height, .. } if width == height && width.is_power_of_two() => Some(width.ilog2()),
				_ => None,
			};
			let depth = masks
				.iter()
				.filter_map(|(_, mask)| pixel_depth(mask))
				.max()
				.unwrap_or(0);
			let pixel_level = u8::try_from(u32::from(level) + depth)
				.unwrap_or(MAX_ZOOM_LEVEL)
				.min(MAX_ZOOM_LEVEL);

			let mut cover = TileCover::new_empty(pixel_level)?;
			for (coord, mask) in masks {
				match &*mask {
					Mask::Bits { .. } if pixel_depth(&mask).is_none() => Mask::Full.add_content_to(coord, &mut cover)?,
					mask => mask.add_content_to(coord, &mut cover)?,
				}
			}
			content.push((level, cover));
		}
		Ok(content)
	}

	/// The source whose gaps this fills.
	pub fn source(&self) -> &SharedTileSource {
		&self.source
	}

	/// The tile at `coord`, and whether it is one the source has (`true`) or
	/// one created here (`false`).
	///
	/// `from_stacked_raster` blends created tiles in but emits a tile only
	/// where one of its sources has a tile of its own, so it has to know.
	pub async fn tile_with_origin(&self, coord: &TileCoord) -> Result<Option<(Tile, bool)>> {
		if self.native.includes_coord(coord)
			&& let Some(tile) = self.source.tile(coord).await?
		{
			return Ok(Some((tile, true)));
		}
		if !self.creates_in(&coord.to_tile_bbox()) {
			return Ok(None);
		}
		Ok(self.create(*coord).await?.map(|tile| (tile, false)))
	}

	/// A source whose tiles cannot be transparent needs no look at what they
	/// show: one in a format that cannot store transparency, or one whose
	/// metadata says its tiles are `rgb`. A tile is still read once before it
	/// is used as a source, to settle that it exists.
	///
	/// The schema can be taken at its word. A source that declares none is
	/// given `rgba` if its format can store transparency, so `rgb` is either
	/// a statement of the source or a format that makes it true. Should the
	/// statement be wrong, the price is transparent tiles that get created
	/// where they could have been left out.
	fn never_transparent(&self) -> bool {
		*self.metadata.tile_format() == TileFormat::JPG || self.tilejson.tile_schema == Some(TileSchema::RasterRGB)
	}

	/// Whether any tile in `bbox` may have to be created.
	fn creates_in(&self, bbox: &TileBBox) -> bool {
		self.fill.intersects_bbox(bbox)
	}

	/// The decoded tile of the source at `coord`, or `None` if it has none.
	async fn image(&self, coord: TileCoord) -> Result<Option<Arc<DynamicImage>>> {
		// Shared between every tile made from this one, so read under the
		// token of all requests waiting for it rather than that of the one
		// that started the read (#265).
		self
			.shared_images
			.run(coord, || {
				self.images.try_get_with(coord, async {
					let tile = match self.encoded.remove(&coord).await {
						Some(tile) => Some(Arc::try_unwrap(tile).unwrap_or_else(|tile| (*tile).clone())),
						None => self.source.tile(&coord).await?,
					};
					tile.map(|tile| tile.into_image().map(Arc::new)).transpose()
				})
			})
			.await
	}

	/// Where the tile of the source at `coord` has content, or `None` if the
	/// source has no such tile.
	///
	/// Reads the tile, which also settles whether it exists: an index can
	/// promise a tile that then does not come. It is decoded only if its
	/// header leaves the question open.
	async fn mask(&self, coord: TileCoord) -> Result<Option<Arc<Mask>>> {
		// Shared like `image`, and read under the same kind of token.
		self
			.shared_masks
			.run(coord, || {
				self.masks.try_get_with(coord, async {
					if let Some(image) = self.images.get(&coord).await {
						return Ok(image.map(|image| Arc::new(Mask::from_image(&image))));
					}
					let Some(tile) = self.source.tile(&coord).await? else {
						return Ok(None);
					};
					let tile = SourceTile::new(tile, self.never_transparent())?;
					Ok(Some(self.keep(coord, tile).await))
				})
			})
			.await
	}

	/// Keeps the content of a source tile for its image, which is likely
	/// wanted next, and returns its mask.
	async fn keep(&self, coord: TileCoord, tile: SourceTile) -> Arc<Mask> {
		match tile.content {
			SourceContent::Encoded(tile) => self.encoded.insert(coord, Arc::new(tile)).await,
			SourceContent::Decoded(image) => self.images.insert(coord, Some(Arc::new(image))).await,
		}
		Arc::new(tile.mask)
	}

	/// Reads the source tiles `wanted`, all of one level, in as few requests
	/// as their arrangement allows, and keeps them for [`mask`](Self::mask)
	/// and [`image`](Self::image) (#358).
	///
	/// Only a head start: a tile that does not arrive or cannot be used is
	/// left to those two, which read it by itself and say what is wrong.
	async fn read_ahead(&self, wanted: Vec<TileCoord>) -> Result<()> {
		if wanted.len() < 2 {
			return Ok(());
		}
		let mut blocks: HashMap<(u32, u32), Vec<TileCoord>> = HashMap::new();
		for coord in wanted {
			let block = (coord.x / SOURCE_BLOCK_SIZE, coord.y / SOURCE_BLOCK_SIZE);
			blocks.entry(block).or_default().push(coord);
		}
		let mut boxes = Vec::new();
		for coords in blocks.into_values() {
			boxes.extend(boxes_covering(&coords)?);
		}
		stream::iter(boxes.into_iter().map(Ok))
			.try_for_each_concurrent(SOURCE_BLOCKS_READING, |bbox| self.read_box(bbox))
			.await
	}

	/// Reads the source tiles in `bbox` with one request to the source.
	async fn read_box(&self, bbox: TileBBox) -> Result<()> {
		let never_transparent = self.never_transparent();
		let mut tiles = self
			.source
			.tile_stream(bbox)
			.await?
			.map_parallel_try(move |_, tile| SourceTile::new(tile, never_transparent));
		while let Some((coord, tile)) = tiles.next().await {
			if let Ok(tile) = tile {
				let mask = self.keep(coord, tile).await;
				self.masks.insert(coord, Some(mask)).await;
			}
		}
		Ok(())
	}

	/// Cuts the area of `coord` out of the source tile at `source_coord` and
	/// scales it up to a tile.
	fn scale(&self, image: &DynamicImage, source_coord: TileCoord, coord: TileCoord) -> Result<Tile> {
		self
			.scaling
			.tile(image, source_coord, coord, *self.metadata.tile_format())
	}

	/// Creates the tile at `coord` from the nearest tile the source has below
	/// it, or returns `None` if there is none or it has no content there.
	async fn create(&self, coord: TileCoord) -> Result<Option<Tile>> {
		let region = coord.to_tile_bbox();
		let mut source_coord = coord;
		while source_coord.level > self.level_min {
			source_coord = source_coord.to_level_decreased()?;
			if !self.native.includes_coord(&source_coord) {
				continue;
			}

			// Either way a tile is read once: a translucent one is decoded for
			// its mask, and an opaque one is kept for its image.
			let Some(mask) = self.mask(source_coord).await? else {
				continue;
			};
			if !mask.has_content(source_coord, &region) {
				return Ok(None);
			}
			let Some(image) = self.image(source_coord).await? else {
				continue;
			};
			return self.scale(&image, source_coord, coord).map(Some);
		}
		Ok(None)
	}

	/// Decides, for every tile in `bbox` that is not in `natives`, which source
	/// tile it is created from. Tiles that would be empty are left out.
	///
	/// Works upward one level at a time, on whole boxes of tiles: what is still
	/// open is scaled to the level below, and where the source has a tile
	/// there, its mask settles everything above it. A level the source has
	/// nothing at in this area is skipped without looking at a single tile, so
	/// a box far from any data is settled by one mask.
	async fn resolve(&self, bbox: TileBBox, natives: &HashSet<TileCoord>) -> Result<Vec<(TileCoord, TileCoord)>> {
		let mut plan = Vec::new();
		if !self.creates_in(&bbox) {
			return Ok(plan);
		}
		let level = bbox.level();
		let fill = &self.fill;

		// What still needs a source, as boxes of tiles at `level`.
		let mut open: Vec<TileBBox> = if natives.is_empty() {
			vec![bbox]
		} else {
			bbox
				.iter_coords()
				.filter(|coord| !natives.contains(coord) && fill.includes_coord(coord))
				.map(|coord| coord.to_tile_bbox())
				.collect()
		};

		for source_level in (self.level_min..level).rev() {
			if open.is_empty() {
				break;
			}
			let cover = self.native.level_ref(source_level);
			if cover.is_empty() || !cover.intersects_bbox(&bbox.at_level(source_level)) {
				continue;
			}

			let mut still_open = Vec::new();
			let mut candidates: Vec<(TileCoord, TileBBox)> = Vec::new();
			for region in open {
				let cells = region.at_level(source_level);
				if !cover.intersects_bbox(&cells) {
					still_open.push(region);
					continue;
				}
				let single = cells.count_tiles() == 1;
				for cell in cells.iter_coords() {
					let part = if single {
						region
					} else {
						cell.to_tile_bbox().at_level(level).intersection_bbox(&region)?
					};
					if part.is_empty() {
						continue;
					}
					if cover.includes_coord(&cell) {
						candidates.push((cell, part));
					} else {
						still_open.push(part);
					}
				}
			}

			let cells: HashSet<TileCoord> = candidates.iter().map(|(cell, _)| *cell).collect();
			let unread = cells
				.iter()
				.filter(|&cell| !self.masks.contains_key(cell) && !self.images.contains_key(cell))
				.copied()
				.collect();
			self.read_ahead(unread).await?;
			let masks: HashMap<TileCoord, Option<Arc<Mask>>> = stream::iter(cells)
				.map(|cell| async move { self.mask(cell).await.map(|mask| (cell, mask)) })
				.buffer_unordered(ConcurrencyLimits::default().io_bound)
				.try_collect()
				.await?;

			for (cell, part) in candidates {
				let Some(Some(mask)) = masks.get(&cell) else {
					still_open.push(part);
					continue;
				};
				if !mask.has_content(cell, &part) {
					continue;
				}
				let full = **mask == Mask::Full;
				for coord in part.iter_coords() {
					if natives.contains(&coord) || !fill.includes_coord(&coord) {
						continue;
					}
					if full || mask.has_content(cell, &coord.to_tile_bbox()) {
						plan.push((coord, cell));
					}
				}
			}
			open = still_open;
		}

		Ok(plan)
	}

	/// The tiles of the source in `bbox`.
	async fn native_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		if self.native.intersects_bbox(&bbox) {
			self.source.tile_stream(bbox).await
		} else {
			Ok(TileStream::empty())
		}
	}

	/// The tiles in `bbox`: first those the source has, then those created.
	///
	/// Which tiles the source has is taken from what its stream hands out, not
	/// from its index: a source can list a tile it then does not deliver, and
	/// that tile is a gap like any other.
	async fn box_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		let arrived = Arc::new(Mutex::new(HashSet::new()));
		let recorder = Arc::clone(&arrived);
		let natives = self.native_stream(bbox).await?.inspect(move |coord, _| {
			recorder.lock().expect("poisoned mutex").insert(coord);
		});

		// In parts that are created from one block of source tiles each, so that
		// the tiles read for their masks are still there for their images. One
		// part is read while the one before it is created.
		let this = self.clone();
		let size = self.part_size(&bbox);
		let created = stream::once(async move {
			let natives = std::mem::take(&mut *arrived.lock().expect("poisoned mutex"));
			let natives = Arc::new(natives);
			let parts: Vec<TileBBox> = bbox.iter_grid(size).collect();
			stream::iter(parts)
				.map(move |part| {
					let this = this.clone();
					let natives = Arc::clone(&natives);
					async move {
						match this.created_stream(part, &natives).await {
							Ok(stream) => stream.inner,
							Err(error) => {
								this
									.runtime
									.record_error(&format!("{} creating tiles in {part:?}", this.name), &error);
								TileStream::empty().inner
							}
						}
					}
				})
				.buffered(2)
				.flatten()
		})
		.flatten();

		Ok(TileStream::from_stream(Box::pin(natives.inner.chain(created))))
	}

	/// How large the parts of `bbox` are, along one edge, that are created from
	/// one block of source tiles, at the highest level the source has there.
	fn part_size(&self, bbox: &TileBBox) -> u32 {
		let level = bbox.level();
		(self.level_min..level)
			.rev()
			.find(|&below| self.native.level_ref(below).intersects_bbox(&bbox.at_level(below)))
			.and_then(|below| 1u32.checked_shl(u32::from(level - below)))
			.map_or(MAX_BOX_SIZE, |scale| {
				scale.saturating_mul(SOURCE_BLOCK_SIZE).min(MAX_BOX_SIZE)
			})
	}

	/// The tiles that have to be created in `bbox`, given the ones the source
	/// delivered, or any others that are not wanted.
	pub async fn created_stream(
		&self,
		bbox: TileBBox,
		natives: &HashSet<TileCoord>,
	) -> Result<TileStream<'static, Tile>> {
		let mut by_source: HashMap<TileCoord, Vec<TileCoord>> = HashMap::new();
		for (coord, source_coord) in self.resolve(bbox, natives).await? {
			by_source.entry(source_coord).or_default().push(coord);
		}
		// Masks are kept longer than tiles, so a tile may have to come again.
		let mut unread: HashMap<u8, Vec<TileCoord>> = HashMap::new();
		for coord in by_source.keys() {
			if !self.images.contains_key(coord) && !self.encoded.contains_key(coord) {
				unread.entry(coord.level).or_default().push(*coord);
			}
		}
		for coords in unread.into_values() {
			self.read_ahead(coords).await?;
		}
		let tasks: Vec<(TileCoord, Vec<TileCoord>)> = by_source
			.into_iter()
			.flat_map(|(source_coord, coords)| {
				coords
					.chunks(TILES_PER_TASK)
					.map(|chunk| (source_coord, chunk.to_vec()))
					.collect::<Vec<_>>()
			})
			.collect();

		let this = self.clone();
		let tiles = stream::iter(tasks)
			.map(move |(source_coord, coords)| {
				let this = this.clone();
				async move {
					let runtime = this.runtime.clone();
					let name = this.name;
					let image = match this.image(source_coord).await {
						Ok(Some(image)) => image,
						Ok(None) => return Vec::new(),
						Err(error) => {
							this.runtime.record_error(
								&format!("{} reading tile {}", this.name, source_coord.to_json()),
								&error,
							);
							return Vec::new();
						}
					};
					let scaled = versatiles_core::stage::spawn_blocking(move || {
						coords
							.into_iter()
							.filter_map(|coord| match this.scale(&image, source_coord, coord) {
								Ok(tile) => Some((coord, tile)),
								Err(error) => {
									this
										.runtime
										.record_error(&format!("{} creating tile {}", this.name, coord.to_json()), &error);
									None
								}
							})
							.collect::<Vec<_>>()
					});
					scaled.await.unwrap_or_else(|error| {
						runtime.record_error(
							&format!("{} creating tiles from {}", name, source_coord.to_json()),
							&anyhow!("the task failed: {error}"),
						);
						Vec::new()
					})
				}
			})
			.buffer_unordered(ConcurrencyLimits::default().cpu_bound)
			.flat_map(stream::iter);

		Ok(TileStream::from_stream(Box::pin(tiles)))
	}

	/// The coordinates of the tiles in `bbox`: those the source lists, and
	/// those that would be created.
	async fn box_coords(&self, bbox: TileBBox) -> Result<Vec<(TileCoord, ())>> {
		let mut natives = HashSet::new();
		if self.native.intersects_bbox(&bbox) {
			let mut stream = self.source.tile_coord_stream(bbox).await?;
			while let Some((coord, ())) = stream.next().await {
				natives.insert(coord);
			}
		}
		let created = self.resolve(bbox, &natives).await?;
		Ok(natives
			.into_iter()
			.chain(created.into_iter().map(|(coord, _)| coord))
			.map(|coord| (coord, ()))
			.collect())
	}
}

#[async_trait]
impl TileSource for FillOverscale {
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_processor(self.name, self.source.source_type())
	}

	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		Ok(self.tile_with_origin(coord).await?.map(|(tile, _)| tile))
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("{}::tile_stream {bbox:?}", self.name);

		if !self.creates_in(&bbox) {
			return self.native_stream(bbox).await;
		}
		if bbox.width() <= MAX_BOX_SIZE && bbox.height() <= MAX_BOX_SIZE {
			return self.box_stream(bbox).await;
		}

		// One box after the other: each is settled before the next is begun.
		let this = self.clone();
		let boxes: Vec<TileBBox> = bbox.iter_grid(MAX_BOX_SIZE).collect();
		let tiles = stream::iter(boxes)
			.then(move |cell| {
				let this = this.clone();
				async move {
					match this.box_stream(cell).await {
						Ok(stream) => stream.inner,
						Err(error) => {
							this
								.runtime
								.record_error(&format!("{} reading tiles in {cell:?}", this.name), &error);
							TileStream::empty().inner
						}
					}
				}
			})
			.flatten();
		Ok(TileStream::from_stream(Box::pin(tiles)))
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		if !self.creates_in(&bbox) {
			return if self.native.intersects_bbox(&bbox) {
				self.source.tile_coord_stream(bbox).await
			} else {
				Ok(TileStream::empty())
			};
		}

		let this = self.clone();
		let boxes: Vec<TileBBox> = bbox.iter_grid(MAX_BOX_SIZE).collect();
		let coords = stream::iter(boxes)
			.then(move |cell| {
				let this = this.clone();
				async move {
					match this.box_coords(cell).await {
						Ok(coords) => coords,
						Err(error) => {
							this
								.runtime
								.record_error(&format!("{} listing tiles in {cell:?}", this.name), &error);
							Vec::new()
						}
					}
				}
			})
			.flat_map(stream::iter);
		Ok(TileStream::from_stream(Box::pin(coords)))
	}
}

/// What the log line says is created, from the count per level that
/// [`FillRegion::advertised`] gives: the levels above `level_top`, the
/// source's highest, apart from the holes below it, which the source has
/// nearly all tiles of. "Up to", because whether a tile is created is decided
/// by the tile below it, and an empty one creates nothing.
fn describe_created(created: &[(u8, u64)], level_top: u8) -> String {
	let part = |above: bool, what: &str| {
		let levels: Vec<(u8, u64)> = created
			.iter()
			.copied()
			.filter(|&(level, count)| (level > level_top) == above && count > 0)
			.collect();
		let total: u64 = levels.iter().map(|&(_, count)| count).sum();
		(total > 0).then(|| {
			let levels: Vec<u8> = levels.iter().map(|&(level, _)| level).collect();
			format!("up to {} {what} at {}", group_digits(total), describe_levels(&levels))
		})
	};
	let parts: Vec<String> = [part(true, "tiles"), part(false, "missing tiles")]
		.into_iter()
		.flatten()
		.collect();
	if parts.is_empty() {
		String::from("no tiles")
	} else {
		parts.join(" and ")
	}
}

/// `levels`, sorted, as "level 5", "levels 5-7", or "levels 3, 5-7".
fn describe_levels(levels: &[u8]) -> String {
	let mut runs: Vec<(u8, u8)> = Vec::new();
	for &level in levels {
		match runs.last_mut() {
			Some((_, last)) if last.checked_add(1) == Some(level) => *last = level,
			_ => runs.push((level, level)),
		}
	}
	let text = runs
		.iter()
		.map(|&(first, last)| {
			if first == last {
				first.to_string()
			} else {
				format!("{first}-{last}")
			}
		})
		.collect::<Vec<_>>()
		.join(", ");
	if levels.len() == 1 {
		format!("level {text}")
	} else {
		format!("levels {text}")
	}
}

/// `value` with an underscore between groups of three digits, as the
/// converter's tile count limit writes it.
fn group_digits(value: u64) -> String {
	let digits = value.to_string();
	let mut out = String::with_capacity(digits.len() * 4 / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push('_');
		}
		out.push(c);
	}
	out
}

#[cfg(test)]
#[expect(clippy::cast_possible_truncation, reason = "test data is built from literal values")]
mod tests {
	use versatiles_container::Traversal;
	use versatiles_core::{GeoBBox, TileCompression};
	use versatiles_image::DynamicImageTraitConvert;

	use super::*;

	// --- a source that says exactly what it has, and counts what is read ---

	#[derive(Debug)]
	struct TestSource {
		tiles: HashMap<TileCoord, Tile>,
		metadata: TileSourceMetadata,
		tilejson: TileJSON,
		reads: Arc<Mutex<HashMap<TileCoord, u32>>>,
		/// Calls of `tile` and `tile_stream`.
		requests: Arc<std::sync::atomic::AtomicUsize>,
	}

	impl TestSource {
		/// Tiles as a container hands them out: encoded, not decoded.
		fn new(format: TileFormat, tiles: Vec<(TileCoord, DynamicImage)>, bounds: Option<GeoBBox>) -> Self {
			let pyramid = TilePyramid::from_tile_coords(tiles.iter().map(|(coord, _)| *coord));
			let tiles = tiles
				.into_iter()
				.map(|(coord, image)| {
					let blob = image.to_blob(format, None, None).unwrap();
					(coord, Tile::from_blob(blob, TileCompression::Uncompressed, format))
				})
				.collect();
			let metadata = TileSourceMetadata::new(format, TileCompression::Uncompressed, Traversal::ANY, Some(pyramid));
			let mut tilejson = TileJSON {
				bounds,
				..TileJSON::default()
			};
			metadata.update_tilejson(&mut tilejson);
			Self {
				tiles,
				metadata,
				tilejson,
				reads: Arc::new(Mutex::new(HashMap::new())),
				requests: Arc::default(),
			}
		}

		fn read(&self, coord: &TileCoord) -> Option<Tile> {
			let tile = self.tiles.get(coord)?;
			*self.reads.lock().unwrap().entry(*coord).or_default() += 1;
			Some(tile.clone())
		}
	}

	#[async_trait]
	impl TileSource for TestSource {
		fn source_type(&self) -> Arc<SourceType> {
			SourceType::new_container("test source", "test")
		}

		fn metadata(&self) -> &TileSourceMetadata {
			&self.metadata
		}

		fn tilejson(&self) -> &TileJSON {
			&self.tilejson
		}

		async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
			self.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			Ok(self.read(coord))
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			self.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			let coords: Vec<TileCoord> = self.tiles.keys().filter(|c| c.level == bbox.level()).copied().collect();
			Ok(TileStream::from_vec(
				coords
					.into_iter()
					.filter(|coord| bbox.includes_coord(coord))
					.filter_map(|coord| self.read(&coord).map(|tile| (coord, tile)))
					.collect(),
			))
		}

		async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
			Ok(TileStream::from_vec(
				self
					.tiles
					.keys()
					.filter(|coord| coord.level == bbox.level() && bbox.includes_coord(coord))
					.map(|coord| (*coord, ()))
					.collect(),
			))
		}
	}

	fn coord(level: u8, x: u32, y: u32) -> TileCoord {
		TileCoord::new(level, x, y).unwrap()
	}

	/// An opaque 8×8 tile with a gradient of its own, so that both the tile an
	/// upscale came from and the region cut out of it show.
	fn opaque(c: TileCoord) -> DynamicImage {
		let (level, x, y) = (u32::from(c.level), c.x, c.y);
		DynamicImage::from_fn(8, 8, |px, py| {
			[
				(level * 37 + px * 9) as u8,
				(x * 29 + py * 11) as u8,
				(y * 31 + px + py) as u8,
			]
		})
	}

	/// Like [`opaque`], but with content only in the pixels `x0..=x1`, `y0..=y1`.
	fn partial(c: TileCoord, [x0, y0, x1, y1]: [u32; 4]) -> DynamicImage {
		let (level, x, y) = (u32::from(c.level), c.x, c.y);
		DynamicImage::from_fn(8, 8, |px, py| {
			let inside = (x0..=x1).contains(&px) && (y0..=y1).contains(&py);
			[
				(level * 37 + px * 9) as u8,
				(x * 29 + py * 11) as u8,
				(y * 31 + px + py) as u8,
				if inside { 255 } else { 0 },
			]
		})
	}

	fn level_tiles(level: u8, x: std::ops::RangeInclusive<u32>, y: std::ops::RangeInclusive<u32>) -> Vec<TileCoord> {
		x.flat_map(|x| y.clone().map(move |y| coord(level, x, y))).collect()
	}

	/// Opaque, worldwide to level 2, one region at level 3 and a smaller one
	/// inside it at level 4: the shape of imagery with aerial photos on top.
	fn satellite_like() -> TestSource {
		let mut coords = Vec::new();
		coords.extend(level_tiles(0, 0..=0, 0..=0));
		coords.extend(level_tiles(1, 0..=1, 0..=1));
		coords.extend(level_tiles(2, 0..=3, 0..=3));
		coords.extend(level_tiles(3, 2..=3, 2..=3));
		coords.extend(level_tiles(4, 4..=5, 4..=5));
		TestSource::new(
			TileFormat::PNG,
			coords.into_iter().map(|c| (c, opaque(c))).collect(),
			None,
		)
	}

	/// One small place, at every level from 0 to 3, on transparent ground: the
	/// tile `3/5/2` is all content, and each tile below it has content exactly
	/// where that tile lies. With `bounds`, or with the bounds of its pyramid.
	fn single_place(bounds: Option<GeoBBox>) -> TestSource {
		TestSource::new(
			TileFormat::PNG,
			vec![
				(coord(0, 0, 0), partial(coord(0, 0, 0), [5, 2, 5, 2])),
				(coord(1, 1, 0), partial(coord(1, 1, 0), [2, 4, 3, 5])),
				(coord(2, 2, 1), partial(coord(2, 2, 1), [4, 0, 7, 3])),
				(coord(3, 5, 2), opaque(coord(3, 5, 2))),
			],
			bounds,
		)
	}

	fn world() -> GeoBBox {
		GeoBBox::new(-180.0, -85.051_128_779_806_59, 180.0, 85.051_128_779_806_59).unwrap()
	}

	async fn fill(source: TestSource, level_max: Option<u8>) -> FillOverscale {
		FillOverscale::new(Box::new(source), level_max, TilesRuntime::new_silent())
			.await
			.unwrap()
	}

	async fn sorted_coords<T: Send + 'static>(stream: TileStream<'static, T>) -> Vec<(u8, u32, u32)> {
		let mut coords: Vec<_> = stream
			.to_vec()
			.await
			.into_iter()
			.map(|(c, _)| (c.level, c.x, c.y))
			.collect();
		coords.sort_unstable();
		coords
	}

	/// What scaling the area of `coord` out of the source's tile at `from` gives.
	fn expected(source: &TestSource, from: TileCoord, coord: TileCoord) -> DynamicImage {
		let image = source.tiles[&from].clone().into_image().unwrap();
		Scaling::Color.extract(&image, from, coord).unwrap()
	}

	// --- tiles the source has ---

	#[tokio::test]
	async fn a_tile_the_source_has_is_passed_on_with_its_bytes() -> Result<()> {
		let source = satellite_like();
		let original = source.tiles[&coord(4, 4, 5)].clone();
		let op = fill(source, None).await;

		let tile = op.tile(&coord(4, 4, 5)).await?.unwrap();
		assert!(tile.has_blob() && !tile.has_content(), "passed on, not decoded");
		assert_eq!(
			tile.into_blob(&TileCompression::Uncompressed)?,
			original.into_blob(&TileCompression::Uncompressed)?
		);
		Ok(())
	}

	// --- tiles that are created ---

	#[rstest::rstest]
	// Next to the tiles at level 4, inside the region of level 3.
	#[case(coord(4, 6, 6), coord(3, 3, 3))]
	// Outside that region: level 3 has nothing here, level 2 has.
	#[case(coord(4, 15, 0), coord(2, 3, 0))]
	// A gap at level 3 itself.
	#[case(coord(3, 7, 7), coord(2, 3, 3))]
	#[tokio::test]
	async fn a_missing_tile_is_created_from_the_nearest_level_below(
		#[case] missing: TileCoord,
		#[case] from: TileCoord,
	) -> Result<()> {
		let source = satellite_like();
		let image = expected(&source, from, missing);
		let op = fill(source, None).await;

		let tile = op.tile(&missing).await?.expect("the gap should be filled");
		assert!(!tile.has_blob(), "created, so not encoded yet");
		assert_eq!(tile.into_image()?.as_bytes(), image.as_bytes());
		Ok(())
	}

	#[tokio::test]
	async fn every_level_is_complete_up_to_the_highest_of_the_source() -> Result<()> {
		let op = fill(satellite_like(), None).await;
		let pyramid = op.metadata().tile_pyramid().unwrap();

		for (level, count) in [(0u8, 1usize), (1, 4), (2, 16), (3, 64), (4, 256), (5, 0)] {
			let bbox = TileBBox::new_full(level)?;
			let tiles = sorted_coords(op.tile_stream(bbox).await?).await;
			let coords = sorted_coords(op.tile_coord_stream(bbox).await?).await;
			assert_eq!(tiles.len(), count, "tiles at level {level}");
			assert_eq!(tiles, coords, "tile and coordinate stream at level {level}");
			assert_eq!(
				pyramid.level_ref(level).count_tiles(),
				count as u64,
				"pyramid at level {level}"
			);
		}
		assert_eq!(op.tilejson().zoom_max(), Some(4));
		Ok(())
	}

	#[tokio::test]
	async fn level_max_can_go_beyond_the_source() -> Result<()> {
		let op = fill(satellite_like(), Some(6)).await;

		assert_eq!(op.metadata().tile_pyramid().unwrap().level_max(), Some(6));
		let bbox = TileBBox::from_min_and_max(6, 10, 10, 13, 13)?;
		assert_eq!(op.tile_stream(bbox).await?.to_vec().await.len(), 16);
		assert!(op.tile(&coord(7, 0, 0)).await?.is_none());
		Ok(())
	}

	/// Below the highest level of the source, `level_max` stops the creating
	/// and nothing else: the tiles the source has above it are still there.
	#[tokio::test]
	async fn level_max_below_the_source_keeps_its_tiles() -> Result<()> {
		let op = fill(satellite_like(), Some(3)).await;

		assert!(op.tile(&coord(3, 7, 7)).await?.is_some(), "created at level 3");
		assert!(
			op.tile(&coord(4, 4, 4)).await?.is_some(),
			"the source's tile at level 4"
		);
		assert!(op.tile(&coord(4, 6, 6)).await?.is_none(), "nothing created at level 4");

		let tiles = sorted_coords(op.tile_stream(TileBBox::new_full(4)?).await?).await;
		assert_eq!(tiles, [(4, 4, 4), (4, 4, 5), (4, 5, 4), (4, 5, 5)]);
		Ok(())
	}

	/// Three levels above an 8 pixel tile, a tile is one pixel; beyond that it
	/// is a part of one, and comes out in a single color.
	#[tokio::test]
	async fn far_above_its_source_a_tile_is_one_color() -> Result<()> {
		let source = TestSource::new(TileFormat::PNG, vec![(coord(0, 0, 0), opaque(coord(0, 0, 0)))], None);
		let op = fill(source, Some(12)).await;

		let image = op.tile(&coord(12, 2500, 1300)).await?.unwrap().into_image()?;
		let first = &image.as_bytes()[0..3];
		assert!(image.as_bytes().chunks(3).all(|pixel| pixel == first));
		Ok(())
	}

	/// A source that says its tiles are `rgb` is taken at its word: no tile
	/// is looked at when the operation is built. Without that statement a
	/// PNG source could be transparent, and its lowest tile is read.
	#[rstest::rstest]
	#[case(Some(TileSchema::RasterRGB), 0)]
	#[case(None, 1)]
	#[tokio::test]
	async fn a_source_declared_rgb_is_not_checked_for_transparency(
		#[case] schema: Option<TileSchema>,
		#[case] reads_when_built: u32,
	) {
		let mut source = satellite_like();
		if schema.is_some() {
			source.tilejson.tile_schema = schema;
		}
		let reads = Arc::clone(&source.reads);
		let op = fill(source, None).await;
		assert_eq!(reads.lock().unwrap().values().sum::<u32>(), reads_when_built);
		assert!(op.tile(&coord(4, 15, 0)).await.unwrap().is_some());
	}

	// --- where nothing is created ---

	/// #329: bounds that lie on no tile edge used to cost memory that doubled
	/// with every level, and level 30 did not fit. Now the operation is built
	/// at once, and still creates nothing outside them.
	#[tokio::test]
	async fn crooked_bounds_reach_level_30() -> Result<()> {
		let bounds = GeoBBox::new(-180.0, -56.7, 180.0, 83.77)?;
		let source = TestSource::new(
			TileFormat::PNG,
			vec![(coord(0, 0, 0), opaque(coord(0, 0, 0)))],
			Some(bounds),
		);
		let op = fill(source, Some(30)).await;

		let reach = TileBBox::from_geo_bbox(30, &bounds)?;
		let pyramid = op.metadata().tile_pyramid().unwrap();
		assert_eq!(pyramid.level_ref(30).count_tiles(), reach.count_tiles());
		let (x, y) = (reach.x_min()?, reach.y_max()?);
		assert!(op.tile(&coord(30, x, y)).await?.is_some());
		assert!(op.tile(&coord(30, x, y + 1)).await?.is_none());
		Ok(())
	}

	/// The pyramid of this source is one tile per level, and its lowest one is
	/// the whole world. Its bounds are derived from the highest level, which
	/// keeps tiles from being created anywhere else.
	#[tokio::test]
	async fn nothing_is_created_outside_the_bounds() -> Result<()> {
		let op = fill(single_place(None), Some(5)).await;
		let pyramid = op.metadata().tile_pyramid().unwrap();

		assert_eq!(pyramid.level_ref(4).count_tiles(), 4);
		assert_eq!(pyramid.level_ref(5).count_tiles(), 16);
		assert_eq!(op.tile_stream(TileBBox::new_full(5)?).await?.to_vec().await.len(), 16);
		assert!(op.tile(&coord(5, 0, 0)).await?.is_none());
		assert!(op.tile(&coord(5, 20, 8)).await?.is_some());
		Ok(())
	}

	/// O7: a source tile that cannot be read used to cost the tiles created
	/// from it a line in the log, and the conversion still exited with 0.
	#[tokio::test]
	async fn a_source_tile_that_cannot_be_read_is_reported_to_the_runtime() -> Result<()> {
		let mut source = TestSource::new(
			TileFormat::PNG,
			vec![
				(coord(0, 0, 0), opaque(coord(0, 0, 0))),
				(coord(1, 0, 0), opaque(coord(1, 0, 0))),
			],
			Some(world()),
		);
		let garbage = versatiles_core::Blob::from(b"not an image".to_vec());
		source.tiles.insert(
			coord(1, 0, 0),
			Tile::from_blob(garbage, TileCompression::Uncompressed, TileFormat::PNG),
		);

		// What `convert` does: errors on record make it fail once the stream
		// has drained.
		let runtime = TilesRuntime::new_silent();
		runtime.set_abort_on_error(true);
		let op = FillOverscale::new(Box::new(source), Some(2), runtime.clone()).await?;

		// Which tiles still arrive is not the point: the stream is not whole,
		// and that is on record.
		let tiles = op.tile_stream(TileBBox::new_full(2)?).await?.to_vec().await;
		assert!(tiles.len() < 16);
		assert!(runtime.error_count() > 0);
		assert!(runtime.had_errors(), "a conversion has to fail on this");

		// Asked for by itself, as the server does, such a tile is an error.
		assert!(op.tile(&coord(2, 0, 0)).await.is_err());
		assert!(op.tile(&coord(2, 3, 3)).await?.is_some());
		Ok(())
	}

	/// Bounds without an area used to fail deep in the tile arithmetic when they
	/// lay on a tile edge ("x_min (1) must be <= x_max (0)"), and to select a
	/// single tile when they did not.
	#[rstest::rstest]
	#[case::a_point_on_a_tile_edge([0.0, 0.0, 0.0, 0.0])]
	#[case::a_point_inside_a_tile([13.4, 52.5, 13.4, 52.5])]
	#[case::a_line([13.0, 52.5, 14.0, 52.5])]
	#[tokio::test]
	async fn bounds_without_an_area_are_refused(#[case] bounds: [f64; 4]) {
		let [x_min, y_min, x_max, y_max] = bounds;
		let source = single_place(Some(GeoBBox::new(x_min, y_min, x_max, y_max).unwrap()));

		let error = FillOverscale::new(Box::new(source), Some(5), TilesRuntime::new_silent())
			.await
			.err()
			.unwrap();
		let error = format!("{error:#}");
		assert!(error.contains("have no area"), "{error}");
		assert!(error.contains("meta_update bounds="), "{error}");
	}

	/// With bounds that say "the whole world", the transparency has to do it:
	/// the tile at level 0 has content in one pixel, and that is where tiles
	/// are created.
	#[tokio::test]
	async fn nothing_is_created_where_the_source_is_transparent() -> Result<()> {
		let source = single_place(Some(world()));
		let reads = Arc::clone(&source.reads);
		let op = fill(source, Some(5)).await;

		// The pyramid is cut to the content already.
		let pyramid = op.metadata().tile_pyramid().unwrap();
		assert_eq!(pyramid.level_ref(5).count_tiles(), 16);

		for level in 1..=5u8 {
			let bbox = TileBBox::new_full(level)?;
			let tiles = sorted_coords(op.tile_stream(bbox).await?).await;
			let coords = sorted_coords(op.tile_coord_stream(bbox).await?).await;
			assert_eq!(tiles, coords, "level {level}");
			// Exactly the tiles over `3/5/2`, or the one that contains it.
			let shift = i32::from(level) - 3;
			let expected = if shift <= 0 { 1 } else { 1usize << (2 * shift) };
			assert_eq!(tiles.len(), expected, "level {level}");
		}

		// Far away, and right next to the content.
		for missing in [coord(5, 0, 31), coord(4, 12, 4), coord(4, 9, 4)] {
			assert!(op.tile(&missing).await?.is_none(), "{missing:?}");
		}

		// Through all of that, the world tile was read once, when the
		// operation was built: what it shows is remembered as a mask.
		assert_eq!(reads.lock().unwrap()[&coord(0, 0, 0)], 1);
		Ok(())
	}

	/// A stream reads each source tile once, opaque or not, though its mask
	/// is settled before its image is wanted. An opaque tile used to be read
	/// once for each.
	#[rstest::rstest]
	#[case::opaque_png(TileFormat::PNG, false)]
	#[case::jpeg(TileFormat::JPG, false)]
	#[case::translucent_png(TileFormat::PNG, true)]
	#[tokio::test]
	async fn a_stream_reads_each_source_tile_once(#[case] format: TileFormat, #[case] translucent: bool) -> Result<()> {
		let tiles = level_tiles(6, 0..=7, 0..=7)
			.into_iter()
			.map(|c| {
				(
					c,
					if translucent {
						partial(c, [0, 0, 7, 3])
					} else {
						opaque(c)
					},
				)
			})
			.collect();
		let source = TestSource::new(format, tiles, None);
		let reads = Arc::clone(&source.reads);
		let op = fill(source, Some(8)).await;

		let created = op.tile_stream(TileBBox::from_min_and_max(8, 0, 0, 31, 31)?).await?;
		// Translucent tiles have content in their upper half only.
		assert_eq!(created.to_vec().await.len(), if translucent { 512 } else { 1024 });
		let reads = reads.lock().unwrap();
		assert_eq!(reads.len(), 64, "every source tile is used");
		assert!(reads.values().all(|&n| n == 1), "{reads:?}");
		Ok(())
	}

	/// The source tiles behind a box are read together (#358): each used to
	/// be a request of its own.
	#[rstest::rstest]
	#[case::one_block(8, 1)]
	#[case::four_blocks(32, 4)]
	#[tokio::test]
	async fn a_stream_reads_its_source_tiles_together(#[case] size: u32, #[case] requests: usize) -> Result<()> {
		let tiles = level_tiles(6, 0..=size - 1, 0..=size - 1);
		let source = TestSource::new(
			TileFormat::PNG,
			tiles.into_iter().map(|c| (c, opaque(c))).collect(),
			None,
		);
		let (reads, counter) = (Arc::clone(&source.reads), Arc::clone(&source.requests));
		let op = fill(source, Some(7)).await;
		reads.lock().unwrap().clear();
		let before = counter.load(std::sync::atomic::Ordering::SeqCst);
		// What building it read is forgotten, or it would not be read again.
		op.masks.invalidate_all();
		op.images.invalidate_all();
		op.encoded.invalidate_all();

		let last = size * 2 - 1;
		let created = op.tile_stream(TileBBox::from_min_and_max(7, 0, 0, last, last)?).await?;
		assert_eq!(created.to_vec().await.len(), (size * size * 4) as usize);
		assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst) - before, requests);
		assert!(reads.lock().unwrap().values().all(|&n| n == 1));
		Ok(())
	}

	/// Counts how often a file is read.
	#[derive(Debug)]
	struct CountingReader {
		inner: versatiles_core::io::DataReader,
		reads: Arc<std::sync::atomic::AtomicUsize>,
	}

	#[async_trait]
	impl versatiles_core::io::DataReaderTrait for CountingReader {
		async fn read_range(&self, range: &versatiles_core::ByteRange) -> Result<versatiles_core::Blob> {
			self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			self.inner.read_range(range).await
		}
		async fn read_all(&self) -> Result<versatiles_core::Blob> {
			self.inner.read_all().await
		}
		fn name(&self) -> &str {
			"counting"
		}
	}

	/// Open sea: 256 tiles stored as one in a PMTiles file. Creating the level
	/// above them in small boxes, as `dem_contour` asks for it, reads that one
	/// tile once; it used to be read for each of the 256 (#358).
	#[tokio::test]
	async fn parents_that_are_all_the_same_tile_are_read_once() -> Result<()> {
		use versatiles_container::{PMTilesReader, PMTilesWriter, TilesWriter};

		let sea = DynamicImage::from_fn(8, 8, |_, _| [1u8, 134, 160]);
		let tiles = level_tiles(6, 0..=15, 0..=15);
		let source = TestSource::new(
			TileFormat::PNG,
			tiles.into_iter().map(|c| (c, sea.clone())).collect(),
			None,
		);
		let file = assert_fs::NamedTempFile::new("sea.pmtiles")?;
		PMTilesWriter::write_to_path(&source, file.path(), TilesRuntime::new_silent()).await?;

		let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counting = CountingReader {
			inner: versatiles_core::io::DataReaderFile::open(file.path())?,
			reads: Arc::clone(&reads),
		};
		let source = PMTilesReader::open_data(Box::new(counting), TilesRuntime::new_silent()).await?;
		let opening = reads.load(std::sync::atomic::Ordering::SeqCst);

		let op = FillOverscale::new(Box::new(source), Some(7), TilesRuntime::new_silent()).await?;
		let mut created = 0;
		for part in TileBBox::from_min_and_max(7, 0, 0, 31, 31)?.iter_grid(8) {
			created += op.tile_stream(part).await?.to_vec().await.len();
		}
		assert_eq!(created, 1024);
		assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst) - opening, 1);
		Ok(())
	}

	/// A tile that is transparent in the source is a tile the source has.
	#[tokio::test]
	async fn a_transparent_tile_of_the_source_is_passed_on() -> Result<()> {
		let empty = partial(coord(1, 0, 0), [9, 9, 9, 9]);
		// With the bounds of its pyramid, this source would end at the area of
		// its one tile at level 1.
		let source = TestSource::new(
			TileFormat::PNG,
			vec![(coord(0, 0, 0), opaque(coord(0, 0, 0))), (coord(1, 0, 0), empty)],
			Some(world()),
		);
		let reads = Arc::clone(&source.reads);
		let op = fill(source, Some(2)).await;

		assert!(op.tile(&coord(1, 0, 0)).await?.is_some());
		// And nothing is created from it: it is the nearest tile below, and
		// it is empty there.
		assert!(op.tile(&coord(2, 0, 0)).await?.is_none());

		// Asking again does not read it again: its mask is remembered.
		let before = reads.lock().unwrap()[&coord(1, 0, 0)];
		for missing in [coord(2, 0, 0), coord(2, 1, 0), coord(2, 0, 1), coord(2, 1, 1)] {
			assert!(op.tile(&missing).await?.is_none(), "{missing:?}");
		}
		assert_eq!(op.tile_stream(TileBBox::new_full(2)?).await?.to_vec().await.len(), 12);
		assert_eq!(reads.lock().unwrap()[&coord(1, 0, 0)], before);
		// Next to it, the world tile is the nearest.
		assert!(op.tile(&coord(2, 2, 0)).await?.is_some());
		Ok(())
	}

	// --- behind a stack of sources ---

	/// The setup the operation is meant for: imagery of the whole world at
	/// low levels, and of one region at high levels on top, blended by
	/// `from_stacked_raster`. Where only the world layer has anything, the
	/// stack emits no tile above that layer's own levels.
	#[tokio::test]
	async fn behind_a_stack_it_fills_what_the_stack_leaves_out() -> Result<()> {
		use versatiles_image::DynamicImageTraitOperation;

		let factory = crate::PipelineFactory::new_dummy();
		let stack = r"from_stacked_raster auto_overscale=true [
			from_color color=FF0000 format=png tile_size=256 | filter level_max=5 bbox=[10,10,40,40],
			from_color color=0000FF format=png tile_size=256 | filter level_max=2
		]";
		let color_at = async |vpl: String, level: u8, x: u32, y: u32| -> Result<Option<Vec<u8>>> {
			let op = factory.operation_from_vpl(&vpl).await?;
			let mut tiles = op.tile_stream(coord(level, x, y).to_tile_bbox()).await?.to_vec().await;
			Ok(tiles.pop().map(|(_, tile)| tile.into_image().unwrap().average_color()))
		};
		// At level 5, inside the region and far away from it.
		let inside = (5, 18, 13);
		let outside = (5, 3, 28);

		// The stack by itself: the region, and a hole everywhere else.
		assert_eq!(
			color_at(stack.to_string(), inside.0, inside.1, inside.2).await?,
			Some(vec![255, 0, 0])
		);
		assert_eq!(
			color_at(stack.to_string(), outside.0, outside.1, outside.2).await?,
			None
		);

		// With the operation behind it: the region as it was, the world layer
		// scaled up around it.
		let filled = format!("{stack} | raster_overscale");
		assert_eq!(
			color_at(filled.clone(), inside.0, inside.1, inside.2).await?,
			Some(vec![255, 0, 0])
		);
		assert_eq!(
			color_at(filled.clone(), outside.0, outside.1, outside.2).await?,
			Some(vec![0, 0, 255])
		);

		let op = factory.operation_from_vpl(&filled).await?;
		for level in 3..=5u8 {
			let bbox = TileBBox::new_full(level)?;
			let count = 1usize << (2 * level);
			assert_eq!(op.tile_stream(bbox).await?.to_vec().await.len(), count, "level {level}");
			assert_eq!(
				op.tile_coord_stream(bbox).await?.to_vec().await.len(),
				count,
				"level {level}"
			);
		}
		Ok(())
	}

	// --- a source that lists tiles it does not deliver ---

	/// `DummyImageSource` reports every coordinate of its pyramid, and this
	/// one hands out nothing at level 2.
	#[tokio::test]
	async fn a_tile_that_was_listed_but_not_delivered_is_created() -> Result<()> {
		use crate::helpers::dummy_image_source::DummyImageSource;

		let source = DummyImageSource::new(
			|c| (c.level != 2).then(|| Tile::from_image(opaque(*c), TileFormat::PNG).unwrap()),
			TileFormat::PNG,
			Some(TilePyramid::new_full_up_to(2)),
		)?;
		let op = FillOverscale::new(Box::new(source), None, TilesRuntime::new_silent()).await?;

		let tiles = op.tile_stream(TileBBox::new_full(2)?).await?.to_vec().await;
		assert_eq!(tiles.len(), 16);
		assert!(op.tile(&coord(2, 3, 3)).await?.is_some());
		Ok(())
	}

	// --- what the log line says ---

	/// The issue's case: Mapterhorn with levels 0-12 complete, up to level 14.
	#[test]
	fn a_complete_source_is_described_by_the_levels_above_it() {
		let mut created: Vec<(u8, u64)> = (1..=12).map(|level| (level, 0)).collect();
		created.extend([(13, 1 << 26), (14, 1 << 28)]);
		assert_eq!(
			describe_created(&created, 12),
			"up to 335_544_320 tiles at levels 13-14"
		);
	}

	#[test]
	fn holes_are_described_apart_from_the_levels_above() {
		let created = [(1, 0), (2, 0), (3, 60), (4, 0), (5, 2), (6, 1_144), (7, 4_096)];
		assert_eq!(
			describe_created(&created, 6),
			"up to 4_096 tiles at level 7 and up to 1_206 missing tiles at levels 3, 5-6"
		);
	}

	#[test]
	fn holes_alone_and_nothing_at_all_are_described() {
		assert_eq!(
			describe_created(&[(1, 0), (2, 5)], 4),
			"up to 5 missing tiles at level 2"
		);
		assert_eq!(describe_created(&[(1, 0), (2, 0)], 2), "no tiles");
		assert_eq!(describe_created(&[], 0), "no tiles");
	}

	#[test]
	fn digits_are_grouped_by_three() {
		assert_eq!(group_digits(0), "0");
		assert_eq!(group_digits(999), "999");
		assert_eq!(group_digits(1_000), "1_000");
		assert_eq!(group_digits(335_544_320), "335_544_320");
	}
}
