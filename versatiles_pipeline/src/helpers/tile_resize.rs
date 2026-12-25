use std::{fmt::Debug, sync::Arc};

use anyhow::{Result, anyhow, bail, ensure};
use imageproc::image::DynamicImage;
use moka::{future::Cache, policy::EvictionPolicy};
use versatiles_container::{SharedTileSource, Tile, TileSource, TileSourceMetadata, TilesRuntime};
use versatiles_core::{MAX_ZOOM_LEVEL, TileBBox, TileCoord, TileJSON, TilePyramid, TileStream};
use versatiles_image::GenericImage;

use super::source_tile_size::source_tile_size;

pub type ScaleDownFn = Arc<dyn Fn(&DynamicImage) -> Result<DynamicImage> + Send + Sync>;

#[derive(Clone)]
pub struct TileResizeCore {
	pub source: SharedTileSource,
	pub metadata: TileSourceMetadata,
	pub tilejson: TileJSON,
	source_tile_size: u32,
	cache: Arc<Cache<TileCoord, Option<Arc<DynamicImage>>>>,
	scale_down_fn: ScaleDownFn,
	runtime: TilesRuntime,
	/// Whether the tiles this creates must be encoded without loss.
	///
	/// Set for elevation tiles: a lossy encoder changes the low bits of a
	/// channel, and there those are heights. Without it, a resized tile in WebP
	/// was encoded at the default quality.
	pub lossless: bool,
}

/// Decoded source tiles the cache may hold, in bytes.
const CACHE_BYTES: u64 = 512 * 1024 * 1024;

/// The cache of decoded source tiles; `None` is a tile the source lacks.
///
/// LRU, not moka's default TinyLFU. When a split stream reaches a new source
/// tile, the tiles it finished with have been read twice, the new one not yet:
/// once the cache is full, TinyLFU turned the new one away, and the next row
/// read it again.
fn source_cache(bytes: u64) -> Cache<TileCoord, Option<Arc<DynamicImage>>> {
	Cache::builder()
		.max_capacity(bytes)
		.eviction_policy(EvictionPolicy::lru())
		.weigher(|_k: &TileCoord, v: &Option<Arc<DynamicImage>>| -> u32 {
			v.as_ref().map_or(8, |image| image.width() * image.height() * 4)
		})
		.build()
}

impl Debug for TileResizeCore {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TileResizeCore")
			.field("metadata", &self.metadata)
			.field("tilejson", &self.tilejson)
			.field("source_tile_size", &self.source_tile_size)
			.field("cache", &"<moka::future::Cache>")
			.finish()
	}
}

impl TileResizeCore {
	pub async fn new(
		source: Box<dyn TileSource>,
		tartile_size: u32,
		scale_down_fn: ScaleDownFn,
		runtime: TilesRuntime,
	) -> Result<Self> {
		ensure!(
			tartile_size == 256 || tartile_size == 512,
			"target tile_size must be 256 or 512"
		);

		let source_tile_size = source_tile_size(source.as_ref())
			.await?
			.map(|size| u32::from(size.size()))
			.ok_or_else(|| {
				anyhow!(
					"the source declares no tile size, and none could be measured: resizing needs square tiles of 256 or 512 px"
				)
			})?;
		ensure!(
			source_tile_size != tartile_size,
			"source tile_size ({source_tile_size}) must differ from target ({tartile_size})"
		);

		let source_pyramid = source
			.metadata()
			.tile_pyramid()
			.ok_or_else(|| anyhow!("source tile_pyramid not set"))?;
		let mut output_pyramid = TilePyramid::new_empty();

		let source_max = source_pyramid
			.level_max()
			.ok_or_else(|| anyhow!("source has no zoom levels"))?;

		match tartile_size {
			256 => {
				// 512→256: split
				ensure!(
					source_tile_size == 512,
					"source tile_size must be 512 for 256 target (only 512→256 split supported)"
				);
				ensure!(
					source_max < MAX_ZOOM_LEVEL,
					"source max zoom level ({source_max}) must be below {MAX_ZOOM_LEVEL} for 512→256 conversion"
				);

				for level in 0..=source_max {
					let bbox = source_pyramid.level_bbox(level);
					if !bbox.is_empty() {
						if level == 0 {
							output_pyramid.set_level_bbox(TileBBox::new_full(0)?);
						}
						output_pyramid.set_level_bbox(bbox.leveled_up());
					}
				}
			}
			512 => {
				// 256→512: merge
				ensure!(
					source_tile_size == 256,
					"source tile_size must be 256 for 512 target (only 256→512 merge supported)"
				);
				ensure!(
					source_max >= 1,
					"source must have zoom levels >= 1 for 256→512 merge (need children to merge)"
				);

				for level in 1..=source_max {
					let bbox = source_pyramid.level_bbox(level);
					if !bbox.is_empty() {
						output_pyramid.set_level_bbox(bbox.leveled_down());
					}
				}
			}
			_ => bail!("target tile_size must be 256 or 512, got {tartile_size}"),
		}

		let mut metadata = source.metadata().clone();
		metadata.set_tile_pyramid(output_pyramid);

		let mut tilejson = source.tilejson().clone();
		tilejson.set_tile_size(tartile_size)?;
		metadata.update_tilejson(&mut tilejson);

		let cache = source_cache(CACHE_BYTES);

		Ok(Self {
			source: Arc::from(source),
			metadata,
			tilejson,
			source_tile_size,
			cache: Arc::new(cache),
			scale_down_fn,
			runtime,
			lossless: false,
		})
	}

	/// Replaces the cache with one of `bytes`, so that a test can fill it.
	#[cfg(test)]
	fn with_cache_bytes(mut self, bytes: u64) -> Self {
		self.cache = Arc::new(source_cache(bytes));
		self
	}

	/// The decoded source tile at `coord`, read once for all the tiles that
	/// need it: the two tiles of a row that split it ask at the same time.
	async fn fetch_source_tile(&self, coord: &TileCoord) -> Result<Option<Arc<DynamicImage>>> {
		self
			.cache
			.try_get_with(*coord, async {
				self
					.source
					.tile(coord)
					.await?
					.map(|t| t.into_image().map(Arc::new))
					.transpose()
			})
			.await
			.map_err(|e| anyhow!("{e:#}"))
	}

	async fn process_split_tile(&self, coord_dst: TileCoord) -> Result<Option<DynamicImage>> {
		if coord_dst.level == 0 {
			let source_coord = TileCoord::new(0, 0, 0)?;
			return self
				.fetch_source_tile(&source_coord)
				.await?
				.map(|image| (self.scale_down_fn)(&image))
				.transpose();
		}

		let source_coord = TileCoord::new(coord_dst.level - 1, coord_dst.x / 2, coord_dst.y / 2)?;
		if let Some(image) = self.fetch_source_tile(&source_coord).await? {
			let qx = coord_dst.x % 2;
			let qy = coord_dst.y % 2;
			return Ok(Some(image.crop_imm(qx * 256, qy * 256, 256, 256)));
		}
		Ok(None)
	}

	async fn process_merge_tile(&self, coord_dst: TileCoord) -> Result<Option<DynamicImage>> {
		let child_level = coord_dst.level + 1;
		let base_x = coord_dst.x * 2;
		let base_y = coord_dst.y * 2;

		let offsets: [(u32, u32); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];
		let mut children: Vec<(u32, u32, Option<DynamicImage>)> = Vec::with_capacity(4);

		for (dx, dy) in offsets {
			let child_coord = TileCoord::new(child_level, base_x + dx, base_y + dy)?;
			let child_image = self
				.source
				.tile(&child_coord)
				.await?
				.map(Tile::into_image)
				.transpose()?;
			children.push((dx, dy, child_image));
		}

		if children.iter().all(|(_, _, img)| img.is_none()) {
			return Ok(None);
		}

		let mut canvas = DynamicImage::new_rgba8(512, 512);
		for (dx, dy, child_image) in &children {
			if let Some(img) = child_image {
				canvas.copy_from(img, dx * 256, dy * 256)?;
			}
		}

		Ok(Some(canvas))
	}

	pub async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		let bbox = self.metadata.intersection_bbox(&bbox);
		if bbox.is_empty() {
			return Ok(TileStream::empty());
		}

		let is_split = self.source_tile_size == 512;
		let mut coords = std::collections::HashSet::new();

		if is_split {
			// 512→256: each source tile at (level-1, x, y) produces up to 4
			// output tiles at (level, 2x..2x+1, 2y..2y+1), plus level 0 special case.
			if bbox.level() == 0 {
				// Level 0 output exists if source has (0,0,0)
				let mut stream = self.source.tile_coord_stream(TileBBox::new_full(0)?).await?;
				if stream.next().await.is_some() {
					coords.insert(TileCoord::new(0, 0, 0)?);
				}
			} else {
				let source_bbox = bbox.leveled_down();
				let mut stream = self.source.tile_coord_stream(source_bbox).await?;
				while let Some((src_coord, _)) = stream.next().await {
					// Each source coord produces up to 4 children
					for dy in 0..2u32 {
						for dx in 0..2u32 {
							let child = TileCoord::new(src_coord.level + 1, src_coord.x * 2 + dx, src_coord.y * 2 + dy)?;
							if bbox.includes_coord(&child) {
								coords.insert(child);
							}
						}
					}
				}
			}
		} else {
			// 256→512: each source tile at (level+1, x, y) contributes to
			// output tile at (level, x/2, y/2). An output tile exists if any
			// of its 4 children exist.
			let source_bbox = bbox.leveled_up();
			let mut stream = self.source.tile_coord_stream(source_bbox).await?;
			while let Some((src_coord, _)) = stream.next().await {
				let parent = src_coord.to_level_decreased()?;
				if bbox.includes_coord(&parent) {
					coords.insert(parent);
				}
			}
		}

		let vec: Vec<(TileCoord, ())> = coords.into_iter().map(|c| (c, ())).collect();
		Ok(TileStream::from_vec(vec))
	}

	pub fn tile_stream(&self, bbox_dst: TileBBox) -> Result<TileStream<'static, Tile>> {
		if let Some(pyramid) = self.metadata.tile_pyramid()
			&& !pyramid.intersects_bbox(&bbox_dst)
		{
			return Ok(TileStream::empty());
		}

		let self_arc = Arc::new(self.clone());
		let tile_format = *self.metadata.tile_format();
		let is_split = self.source_tile_size == 512;

		let stream = TileStream::from_bbox_async_parallel(bbox_dst, move |coord_dst| {
			let self_arc = self_arc.clone();
			async move {
				let result = if is_split {
					self_arc.process_split_tile(coord_dst).await
				} else {
					self_arc.process_merge_tile(coord_dst).await
				};

				let tile = result.and_then(|image| image.map(|image| Tile::from_image(image, tile_format)).transpose());
				match tile {
					Ok(tile) => tile.map(|mut tile| {
						if self_arc.lossless {
							tile.set_format_quality(Some(100));
						}
						(coord_dst, tile)
					}),
					Err(error) => {
						self_arc
							.runtime
							.record_error(&format!("resizing tile {}", coord_dst.to_json()), &error);
						None
					}
				}
			}
		});

		Ok(stream)
	}
}

#[cfg(test)]
#[expect(clippy::cast_possible_truncation, reason = "test data is built from literal values")]
mod tests {
	use std::sync::atomic::{AtomicU32, Ordering};

	use versatiles_core::{TileFormat, TilePyramid};
	use versatiles_image::{
		DynamicImage,
		traits::{DynamicImageTraitConvert, DynamicImageTraitOperation},
	};

	use super::*;
	use crate::helpers::dummy_image_source::DummyImageSource;

	fn make_source_512() -> DummyImageSource {
		let image = DynamicImage::from_fn(512, 512, |x, y| [x as u8, y as u8, 0u8]);
		let pyramid = TilePyramid::new_full_up_to(4);
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid)).unwrap();
		source.tilejson_mut().set_tile_size(512).unwrap();
		source
	}

	fn make_source_256() -> DummyImageSource {
		let image = DynamicImage::from_fn(256, 256, |x, y| [x as u8, y as u8, 128u8]);
		let pyramid = TilePyramid::new_full_up_to(4);
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid)).unwrap();
		source.tilejson_mut().set_tile_size(256).unwrap();
		source
	}

	fn scale_down_fn() -> ScaleDownFn {
		Arc::new(|img: &DynamicImage| img.scaled_down(2))
	}

	/// Splitting reads each source tile once, though four tiles in two rows
	/// need it and the stream needs four times more than the cache holds.
	/// With moka's default policy this read 448 tiles of 256.
	#[tokio::test]
	async fn a_split_reads_each_source_tile_once() -> Result<()> {
		static READS: AtomicU32 = AtomicU32::new(0);
		let source_bbox = TileBBox::from_min_and_max(8, 0, 0, 31, 7)?;
		let mut source = DummyImageSource::new(
			|_| {
				READS.fetch_add(1, Ordering::Relaxed);
				let image = DynamicImage::from_fn(512, 512, |x, _| [x as u8, 0, 0]);
				Tile::from_image(image, TileFormat::PNG).ok()
			},
			TileFormat::PNG,
			Some(TilePyramid::from_tile_coords(source_bbox.iter_coords())),
		)?;
		source.tilejson_mut().set_tile_size(512)?;
		// Room for two rows of source tiles.
		let core = TileResizeCore::new(Box::new(source), 256, scale_down_fn(), TilesRuntime::new_silent())
			.await?
			.with_cache_bytes(2 * 32 * 512 * 512 * 4);

		let tiles = core.tile_stream(source_bbox.leveled_up())?.to_vec().await;
		assert_eq!(tiles.len() as u64, 4 * source_bbox.count_tiles());
		assert_eq!(u64::from(READS.load(Ordering::Relaxed)), source_bbox.count_tiles());
		Ok(())
	}

	/// A source need not declare its tile size.
	#[tokio::test]
	async fn an_undeclared_tile_size_is_measured() -> anyhow::Result<()> {
		let source = |size| {
			let image = DynamicImage::from_fn(size, size, |_, _| [128u8, 0, 0]);
			let source =
				DummyImageSource::from_image(image, TileFormat::PNG, Some(TilePyramid::new_full_up_to(2))).unwrap();
			assert_eq!(source.tilejson().tile_size, None);
			Box::new(source)
		};
		for (from, to) in [(256, 512), (512, 256)] {
			let core = TileResizeCore::new(source(from), to, scale_down_fn(), TilesRuntime::new_silent()).await?;
			assert_eq!(usize::try_from(core.source_tile_size)?, from);
		}

		let error = TileResizeCore::new(source(128), 512, scale_down_fn(), TilesRuntime::new_silent())
			.await
			.unwrap_err();
		assert!(
			error.to_string().contains("needs square tiles of 256 or 512 px"),
			"{error}"
		);
		Ok(())
	}

	#[tokio::test]
	async fn test_new_split_source_must_be_512() {
		let source = make_source_256();
		let result = TileResizeCore::new(Box::new(source), 256, scale_down_fn(), TilesRuntime::new_silent()).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_new_merge_source_must_be_256() {
		let source = make_source_512();
		let result = TileResizeCore::new(Box::new(source), 512, scale_down_fn(), TilesRuntime::new_silent()).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_new_merge_needs_at_least_level_1() {
		let image = DynamicImage::from_fn(256, 256, |_, _| [0u8, 0, 0]);
		let pyramid = TilePyramid::new_full_up_to(0);
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid)).unwrap();
		source.tilejson_mut().set_tile_size(256).unwrap();
		let result = TileResizeCore::new(Box::new(source), 512, scale_down_fn(), TilesRuntime::new_silent()).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_new_empty_source_errors() {
		let image = DynamicImage::from_fn(512, 512, |_, _| [0u8, 0, 0]);
		let pyramid = TilePyramid::new_empty();
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid)).unwrap();
		source.tilejson_mut().set_tile_size(512).unwrap();
		let result = TileResizeCore::new(Box::new(source), 256, scale_down_fn(), TilesRuntime::new_silent()).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_tile_coord_stream_split_level0() -> anyhow::Result<()> {
		let core = TileResizeCore::new(
			Box::new(make_source_512()),
			256,
			scale_down_fn(),
			TilesRuntime::new_silent(),
		)
		.await?;
		let bbox = TileBBox::new_full(0)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_eq!(coords.len(), 1);
		assert_eq!(coords[0].0.level, 0);
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_coord_stream_split_nonzero_level() -> anyhow::Result<()> {
		let core = TileResizeCore::new(
			Box::new(make_source_512()),
			256,
			scale_down_fn(),
			TilesRuntime::new_silent(),
		)
		.await?;
		let bbox = TileBBox::new_full(1)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_ne!(coords, []);
		assert!(coords.iter().all(|(c, _)| c.level == 1));
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_coord_stream_merge() -> anyhow::Result<()> {
		let core = TileResizeCore::new(
			Box::new(make_source_256()),
			512,
			scale_down_fn(),
			TilesRuntime::new_silent(),
		)
		.await?;
		let bbox = TileBBox::new_full(0)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_ne!(coords, []);
		assert!(coords.iter().all(|(c, _)| c.level == 0));
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_coord_stream_empty_bbox() -> anyhow::Result<()> {
		let core = TileResizeCore::new(
			Box::new(make_source_512()),
			256,
			scale_down_fn(),
			TilesRuntime::new_silent(),
		)
		.await?;
		let bbox = TileBBox::from_min_and_max(20, 1000, 1000, 1000, 1000)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_eq!(coords, []);
		Ok(())
	}
}
