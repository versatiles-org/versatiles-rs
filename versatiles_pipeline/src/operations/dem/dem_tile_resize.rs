use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata};
use versatiles_core::{TileBBox, TileJSON, TileSize, TileStream};
use versatiles_derive::context;

use super::encoding::{DemEncoding, resolve_encoding, to_tile_schema};
use crate::{PipelineFactory, helpers::tile_resize::TileResizeCore, vpl::VPLNode};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Converts DEM tiles between 256 and 512 pixels by splitting or merging them.
///
/// The counterpart to `raster_tile_resize` for elevation data: downscaling
/// averages the decoded 24-bit elevation rather than the R, G and B channels
/// separately, which for a DEM would mix the high byte of one pixel with the low
/// byte of another.
///
/// The zoom levels shift as in `raster_tile_resize`: splitting moves each tile
/// one level up, except level 0, which is downscaled; merging moves four tiles
/// one level down, so the source's level 0 is not used — level 0 of the result
/// is merged from the source's level 1.
pub struct Args {
	/// Target tile size in pixels, which must differ from the source's.
	pub tile_size: TileSize,
	/// DEM encoding of the source. Defaults to the encoding its tile schema implies.
	pub encoding: Option<DemEncoding>,
}

#[derive(Clone, Debug)]
pub struct Operation {
	core: TileResizeCore,
}

impl Operation {
	#[context("Building dem_tile_resize operation in VPL node {:?}", vpl_node.name)]
	async fn build(vpl_node: VPLNode, source: Box<dyn TileSource>, factory: &PipelineFactory) -> Result<Operation>
	where
		Self: Sized + TileSource,
	{
		let args = Args::from_vpl_node(&vpl_node)?;
		let tile_size = u32::from(args.tile_size.size());

		let encoding = resolve_encoding(args.encoding, source.tilejson().tile_schema.as_ref())?;

		let mut core = TileResizeCore::new(
			source,
			tile_size,
			Arc::new(super::dem_overview::dem_scale_down),
			factory.runtime(),
		)
		.await?;
		core.tilejson.tile_schema = Some(to_tile_schema(encoding));
		core.lossless = true;

		Ok(Self { core })
	}
}

#[async_trait]
impl TileSource for Operation {
	fn metadata(&self) -> &TileSourceMetadata {
		&self.core.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.core.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_processor("dem_tile_resize", self.core.source.as_ref().source_type())
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		self.core.tile_stream(bbox)
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		self.core.tile_coord_stream(bbox).await
	}
}

crate::operations::macros::define_transform_factory!("dem_tile_resize", Args, Operation, requires: Raster);

#[cfg(test)]
mod tests {
	use imageproc::image::{DynamicImage, GenericImageView, Rgb, RgbImage};
	use versatiles_core::{TileBBox, TileCoord, TileFormat, TilePyramid, TileSchema};

	use super::*;
	use crate::{factory::OperationFactoryTrait, helpers::dummy_image_source::DummyImageSource};

	fn raw_to_rgb(v: u32) -> Rgb<u8> {
		Rgb([((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8])
	}

	fn rgb_to_raw(r: u8, g: u8, b: u8) -> u32 {
		(u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
	}

	#[test]
	fn test_factory_tag_name() {
		let factory = Factory {};
		assert_eq!(factory.tag_name(), "dem_tile_resize");
	}

	#[test]
	fn test_factory_docs() {
		let factory = Factory {};
		let docs = factory.docs();
		assert!(docs.contains("tile_size"));
		assert!(docs.contains("encoding"));
	}

	#[tokio::test]
	async fn test_build_rejects_same_tile_size() {
		let source = DummyImageSource::from_color(&[128, 128, 128], 256, TileFormat::PNG, None).unwrap();
		let result = TileResizeCore::new(
			Box::new(source),
			256,
			Arc::new(super::super::dem_overview::dem_scale_down),
			versatiles_container::TilesRuntime::new_silent(),
		)
		.await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_build_fails_without_dem_schema() {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl("from_debug format=png | dem_tile_resize tile_size=256")
			.await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_build_with_encoding_override() -> Result<()> {
		let source = make_dem_512_source();
		let factory = PipelineFactory::new_dummy();
		let op = Operation::build(
			crate::vpl::VPLNode::try_from_str("dem_tile_resize tile_size=256 encoding=terrarium")?,
			Box::new(source),
			&factory,
		)
		.await?;
		assert!(op.source_type().to_string().contains("dem_tile_resize"));
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterDEMTerrarium));
		assert!(op.core.lossless, "resized elevation tiles must be encoded without loss");
		Ok(())
	}

	fn make_dem_512_source() -> DummyImageSource {
		let raw_val = 100_000u32;
		let px = raw_to_rgb(raw_val);
		let mut img = RgbImage::new(512, 512);
		for y in 0..512 {
			for x in 0..512 {
				img.put_pixel(x, y, px);
			}
		}
		let image = DynamicImage::ImageRgb8(img);
		let pyramid = TilePyramid::new_full_up_to(4);
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid)).unwrap();
		source.tilejson_mut().set_tile_size(512).unwrap();
		source.tilejson_mut().tile_schema = Some(TileSchema::RasterDEMMapbox);
		source
	}

	async fn make_op(source: DummyImageSource, tartile_size: u32) -> Result<Operation> {
		let core = TileResizeCore::new(
			Box::new(source),
			tartile_size,
			Arc::new(super::super::dem_overview::dem_scale_down),
			versatiles_container::TilesRuntime::new_silent(),
		)
		.await?;
		Ok(Operation { core })
	}

	#[tokio::test]
	async fn test_split_metadata() -> Result<()> {
		let mut op = make_op(make_dem_512_source(), 256).await?;
		op.core.tilejson.tile_schema = Some(TileSchema::RasterDEMMapbox);

		assert_eq!(op.tilejson().tile_size.unwrap().size(), 256);
		let pyramid = op.metadata().tile_pyramid().unwrap();
		assert!(!pyramid.level_ref(0).is_empty());
		assert!(!pyramid.level_ref(5).is_empty());
		Ok(())
	}

	#[tokio::test]
	async fn test_split_level0_dem_downscale() -> Result<()> {
		let op = make_op(make_dem_512_source(), 256).await?;

		let bbox = TileBBox::new_full(0)?;
		let tiles: Vec<_> = op.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(tiles.len(), 1);

		let (_coord, mut tile) = tiles.into_iter().next().unwrap();
		let image = tile.as_image()?;
		assert_eq!(image.width(), 256);
		assert_eq!(image.height(), 256);

		let px = image.get_pixel(0, 0);
		let raw = rgb_to_raw(px[0], px[1], px[2]);
		assert_eq!(raw, 100_000);
		Ok(())
	}

	#[tokio::test]
	async fn test_split_quadrants() -> Result<()> {
		let mut img = RgbImage::new(512, 512);
		for y in 0..512 {
			for x in 0..512 {
				let raw = match (x < 256, y < 256) {
					(true, true) => 50_000u32,
					(false, true) => 60_000,
					(true, false) => 70_000,
					(false, false) => 80_000,
				};
				img.put_pixel(x, y, raw_to_rgb(raw));
			}
		}
		let image = DynamicImage::ImageRgb8(img);
		let pyramid = TilePyramid::new_full_up_to(4);
		let mut source = DummyImageSource::from_image(image, TileFormat::PNG, Some(pyramid))?;
		source.tilejson_mut().set_tile_size(512)?;

		let op = make_op(source, 256).await?;

		let bbox = TileBBox::new_full(1)?;
		let tiles: Vec<_> = op.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(tiles.len(), 4);

		for (coord, mut tile) in tiles {
			let image = tile.as_image()?;
			assert_eq!(image.width(), 256);
			let px = image.get_pixel(128, 128);
			let raw = rgb_to_raw(px[0], px[1], px[2]);
			let expected = match (coord.x, coord.y) {
				(0, 0) => 50_000u32,
				(1, 0) => 60_000,
				(0, 1) => 70_000,
				(1, 1) => 80_000,
				_ => panic!("unexpected coord"),
			};
			assert_eq!(raw, expected, "wrong value at coord ({}, {})", coord.x, coord.y);
		}
		Ok(())
	}

	#[tokio::test]
	async fn test_merge_correctness() -> Result<()> {
		let tile_fn = move |coord: &TileCoord| -> Option<Tile> {
			let raw = match (coord.x % 2, coord.y % 2) {
				(0, 0) => 50_000u32,
				(1, 0) => 60_000,
				(0, 1) => 70_000,
				(1, 1) => 80_000,
				_ => unreachable!(),
			};
			let px = raw_to_rgb(raw);
			let mut img = RgbImage::new(256, 256);
			for y in 0..256 {
				for x in 0..256 {
					img.put_pixel(x, y, px);
				}
			}
			Some(Tile::from_image(DynamicImage::ImageRgb8(img), TileFormat::PNG).unwrap())
		};
		let pyramid = TilePyramid::new_full_up_to(8);
		let mut source = DummyImageSource::new(tile_fn, TileFormat::PNG, Some(pyramid))?;
		source.tilejson_mut().set_tile_size(256)?;

		let op = make_op(source, 512).await?;

		let bbox = TileBBox::new_full(0)?;
		let tiles: Vec<_> = op.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(tiles.len(), 1);

		let (_coord, mut tile) = tiles.into_iter().next().unwrap();
		let image = tile.as_image()?;
		assert_eq!(image.width(), 512);
		assert_eq!(image.height(), 512);

		let check = |x: u32, y: u32, expected_raw: u32| {
			let px = image.get_pixel(x, y);
			let raw = rgb_to_raw(px[0], px[1], px[2]);
			assert_eq!(raw, expected_raw, "wrong value at pixel ({x}, {y})");
		};
		check(10, 10, 50_000);
		check(266, 10, 60_000);
		check(10, 266, 70_000);
		check(266, 266, 80_000);

		Ok(())
	}

	#[tokio::test]
	async fn test_source_type() -> Result<()> {
		let op = make_op(make_dem_512_source(), 256).await?;
		assert!(op.source_type().to_string().contains("dem_tile_resize"));
		Ok(())
	}

	/// A resized tile is a new tile; in WebP it must not be encoded lossy.
	#[tokio::test]
	async fn resized_tiles_are_encoded_without_loss() -> Result<()> {
		use versatiles_core::TileCompression;
		use versatiles_image::DynamicImageTraitConvert;

		// Heights that differ from pixel to pixel, so that a lossy encoder
		// would have something to smooth.
		let mut img = RgbImage::new(512, 512);
		for (x, y, pixel) in img.enumerate_pixels_mut() {
			*pixel = raw_to_rgb(100_000 + x * 37 + y * 101 + (x * y) % 251);
		}
		let pyramid = TilePyramid::new_full_up_to(2);
		let mut source = DummyImageSource::from_image(DynamicImage::ImageRgb8(img), TileFormat::WEBP, Some(pyramid))?;
		source.tilejson_mut().set_tile_size(512)?;
		source.tilejson_mut().tile_schema = Some(TileSchema::RasterDEMMapbox);
		let op = make_op_lossless(source, 256).await?;

		let (coord, tile) = op.tile_stream(TileBBox::new_full(2)?).await?.to_vec().await.remove(0);
		let image = tile.clone().into_image()?.to_rgb8();
		let blob = tile.into_blob(&TileCompression::Uncompressed)?;
		let decoded = DynamicImage::from_blob(&blob, TileFormat::WEBP)?.to_rgb8();
		assert!(image.as_raw() == decoded.as_raw(), "heights of {coord:?} changed");
		Ok(())
	}

	/// What `build` sets up, for a source made by hand.
	async fn make_op_lossless(source: DummyImageSource, tartile_size: u32) -> Result<Operation> {
		let mut op = make_op(source, tartile_size).await?;
		op.core.lossless = true;
		Ok(op)
	}
}
