use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use imageproc::image::{DynamicImage, RgbImage, RgbaImage};
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata};
use versatiles_core::{TileBBox, TileCoord, TileFormat, TileJSON, TileSchema, TileStream, WORLD_SIZE};
use versatiles_derive::context;

use super::{
	color_ramp::{SlopeRamp, SlopeUnit},
	encoding::{DemEncoding, resolve_encoding},
	neighbourhood::{Border, Neighbourhood},
};
use crate::{PipelineFactory, vpl::VPLNode};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Colours DEM tiles by how steep the terrain is.
///
/// Each pixel takes the colour of its slope, the angle between the ground and
/// the horizontal, whichever way the slope faces. The slope is measured over
/// the pixel and its eight neighbours, as Horn's method does, with the size of
/// a pixel on the ground corrected for latitude. Unlike `dem_hillshade`, it is
/// not exaggerated at low zoom, so a slope of 30° is 30°. At low zoom a pixel
/// spans kilometers, though, and averages a mountainside with the valley below
/// it, so steep terrain only shows as steep at a zoom where a pixel is a few
/// tens of meters across.
///
/// The ramp is a list of stops, `slope:colour`, ascending by slope in `unit`:
/// degrees from 0 to 90, or percent, where 100 % is 45° and a cliff is
/// unbounded. Between two stops the colour is interpolated linearly, and
/// outside the ramp it is the colour of the nearest end. A colour is `RRGGBB`
/// or, translucent, `RRGGBBAA`; a ramp with a translucent stop gives RGBA
/// tiles, and one without gives RGB tiles. A JPEG source becomes PNG when the
/// ramp is translucent.
///
/// Instead of stops, `ramp` takes the name of a ready-made ramp. Its stops are
/// in degrees whatever `unit` says, so a name gives the same picture in either
/// unit:
///
/// - `default`, the default: matplotlib's `magma`, a heat gradient from black on
///   flat ground over purple, pink and peach to cream at 90°. The stops follow a
///   square root, so gentle slopes get more of the ramp and cliffs still stand
///   out: `0:000004,1.4:1c1044,5.6:4f127b,12.7:812581,22.5:b5367a,35.2:e55064,50.6:fb8761,68.9:fec287,90:fcfdbf`.
///
/// To lay slope classes over a map, leave the gentle slopes transparent, as in
/// this ramp for steepness classes from 30°:
///
/// ```vpl
/// dem_slope ramp="0:00000000,29.9:00000000,30:ffff00,35:ff8000,40:ff0000,45:800080"
/// ```
///
/// The slopes at a tile's edge are computed with the pixels of the adjacent
/// tiles, so there are no seams. The tiles are read in chunks, as by
/// `dem_hillshade`. Where there is no neighbour, at the poles or the edge of the
/// data, the edge pixels are repeated, which makes the outermost pixels flatter.
struct Args {
	/// Unit the stops of `ramp` are in, which a ramp name ignores. Defaults to `degree`.
	#[vpl(default = "degree")]
	unit: Option<SlopeUnit>,
	/// Colour stops, as `slope:colour,…`, or a ramp name. Defaults to `default`.
	#[vpl(default = "default")]
	ramp: Option<SlopeRamp>,
	/// DEM encoding of the source. Defaults to the encoding its tile schema implies.
	encoding: Option<DemEncoding>,
}

/// The gradient, rise per run on the ground, at each pixel of a tile of
/// `size` px at `coord`, from its heights with a border, `(size + 2)²` values
/// row by row.
///
/// Horn's 3×3 window, the one `dem_hillshade` takes from MapLibre, but over the
/// true size of a pixel: the Mercator size shrunk by the cosine of its latitude,
/// and without MapLibre's exaggeration or 8-bit clamp.
#[expect(
	clippy::many_single_char_names,
	reason = "`a` to `i` are the 3×3 window as `dem_hillshade` names it, which makes the two easy to compare"
)]
fn gradients(grid: &[f32], size: u32, coord: &TileCoord) -> Vec<f64> {
	let side = size as usize + 2;
	let at = |x: usize, y: usize| f64::from(grid[y * side + x]);

	let tiles = f64::from(1u32 << coord.level);
	let pixel_meters = WORLD_SIZE / tiles / f64::from(size);
	let [_, lat_top] = TileCoord::coord_to_geo(coord.level, f64::from(coord.x), f64::from(coord.y));
	let [_, lat_bottom] = TileCoord::coord_to_geo(coord.level, f64::from(coord.x), f64::from(coord.y) + 1.0);

	let mut gradients = Vec::with_capacity(size as usize * size as usize);
	for py in 0..size as usize {
		let lat = lat_top + (lat_bottom - lat_top) * ((py as f64 + 0.5) / f64::from(size));
		let run = 8.0 * pixel_meters * lat.to_radians().cos();
		for px in 0..size as usize {
			let (x, y) = (px + 1, py + 1);
			let (a, b, c) = (at(x - 1, y - 1), at(x, y - 1), at(x + 1, y - 1));
			let (d, f) = (at(x - 1, y), at(x + 1, y));
			let (g, h, i) = (at(x - 1, y + 1), at(x, y + 1), at(x + 1, y + 1));
			let dx = ((c + 2.0 * f + i) - (a + 2.0 * d + g)) / run;
			let dy = ((g + 2.0 * h + i) - (a + 2.0 * b + c)) / run;
			gradients.push(dx.hypot(dy));
		}
	}
	gradients
}

/// The tile of `size` px at `coord`: the colour of each pixel's slope.
fn draw(grid: &[f32], size: u32, coord: &TileCoord, ramp: &SlopeRamp, unit: SlopeUnit) -> DynamicImage {
	let colors = gradients(grid, size, coord)
		.into_iter()
		.map(|gradient| ramp.color_at(gradient, unit));
	if ramp.is_opaque() {
		let bytes = colors.flat_map(|[r, g, b, _]| [r, g, b]).collect();
		DynamicImage::ImageRgb8(RgbImage::from_raw(size, size, bytes).expect("three bytes per pixel"))
	} else {
		let bytes = colors.flatten().collect();
		DynamicImage::ImageRgba8(RgbaImage::from_raw(size, size, bytes).expect("four bytes per pixel"))
	}
}

struct Operation {
	tiles: Neighbourhood,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	unit: SlopeUnit,
	ramp: SlopeRamp,
}

impl std::fmt::Debug for Operation {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("dem_slope")
			.field("unit", &self.unit)
			.field("ramp", &self.ramp)
			.field("encoding", &self.tiles.encoding())
			.finish_non_exhaustive()
	}
}

impl Operation {
	#[context("Building dem_slope operation in VPL node {:?}", vpl_node.name)]
	async fn build(vpl_node: VPLNode, source: Box<dyn TileSource>, factory: &PipelineFactory) -> Result<Operation> {
		let args = Args::from_vpl_node(&vpl_node)?;
		let encoding = resolve_encoding(args.encoding, source.tilejson().tile_schema.as_ref())?;
		let unit = args.unit.unwrap_or(SlopeUnit::Degree);
		let ramp = match args.ramp {
			Some(ramp) => ramp,
			None => SlopeRamp::try_from("default")?,
		};

		let opaque = ramp.is_opaque();
		let mut metadata = source.metadata().clone();
		if *metadata.tile_format() == TileFormat::JPG && !opaque {
			metadata.set_tile_format(TileFormat::PNG);
		}
		let mut tilejson = source.tilejson().clone();
		tilejson.tile_schema = Some(if opaque {
			TileSchema::RasterRGB
		} else {
			TileSchema::RasterRGBA
		});
		metadata.update_tilejson(&mut tilejson);

		let format = *metadata.tile_format();
		let drawn = ramp.clone();
		let draw = Box::new(move |grid: &[f32], size: u32, coord: &TileCoord| {
			Tile::from_image(draw(grid, size, coord, &drawn, unit), format).map(Some)
		});
		let tiles = Neighbourhood::new(
			"dem_slope",
			source,
			encoding,
			Border::WINDOW_3X3,
			factory.runtime(),
			draw,
		)
		.await?;

		Ok(Operation {
			tiles,
			metadata,
			tilejson,
			unit,
			ramp,
		})
	}
}

#[async_trait]
impl TileSource for Operation {
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_processor("dem_slope", self.tiles.source().source_type())
	}

	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		self.tiles.tile(*coord).await
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		Ok(self.tiles.tile_stream(bbox))
	}

	/// The source's: every tile it has is coloured, flat ground included.
	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		self.tiles.source().tile_coord_stream(bbox).await
	}
}

crate::operations::macros::define_transform_factory!("dem_slope", Args, Operation, requires: Raster);

#[cfg(test)]
mod tests {
	use imageproc::image::RgbImage;
	use versatiles_core::TilePyramid;

	use super::*;
	use crate::{factory::OperationFactoryTrait, helpers::dummy_image_source::DummyImageSource};

	/// Zoom 15 at the equator: a pixel of 4.777 m, and a latitude correction
	/// within a hair of 1.
	const LEVEL: u8 = 15;
	const ORIGIN: u32 = 1 << 14;

	/// The size of a pixel on the ground at `LEVEL` on the equator, in meters.
	fn pixel_meters() -> f64 {
		WORLD_SIZE / f64::from(1u32 << LEVEL) / 256.0
	}

	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "test values fit 24 bits, and each byte is masked out of them"
	)]
	fn encode(encoding: DemEncoding, meters: f64) -> [u8; 3] {
		let raw = match encoding {
			DemEncoding::Mapbox => ((meters + 10000.0) * 10.0).round(),
			DemEncoding::Terrarium => ((meters + 32768.0) * 256.0).round(),
		} as u32;
		[(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
	}

	/// A source whose tiles together are one surface, `meters(x, y)` at the
	/// global pixel `(x, y)` counted from the northwest corner of tile
	/// `ORIGIN, ORIGIN`, over the 3 × 3 tiles around it.
	fn surface(
		encoding: DemEncoding,
		meters: impl Fn(f64, f64) -> f64 + Send + Sync + 'static,
	) -> Result<DummyImageSource> {
		let bbox = TileBBox::from_min_and_max(LEVEL, ORIGIN - 1, ORIGIN - 1, ORIGIN + 1, ORIGIN + 1)?;
		let pyramid = TilePyramid::from_tile_coords(bbox.iter_coords());
		let mut source = DummyImageSource::new(
			move |coord| {
				let mut image = RgbImage::new(256, 256);
				let (ox, oy) = (
					(f64::from(coord.x) - f64::from(ORIGIN)) * 256.0,
					(f64::from(coord.y) - f64::from(ORIGIN)) * 256.0,
				);
				for (x, y, pixel) in image.enumerate_pixels_mut() {
					pixel.0 = encode(encoding, meters(ox + f64::from(x), oy + f64::from(y)));
				}
				Tile::from_image(DynamicImage::ImageRgb8(image), TileFormat::PNG).ok()
			},
			TileFormat::PNG,
			Some(pyramid),
		)?;
		source.tilejson_mut().tile_schema = Some(super::super::encoding::to_tile_schema(encoding));
		Ok(source)
	}

	/// A plane that rises `gradient` meters per meter of ground, `dx` east
	/// and `dy` south of it.
	fn plane(gradient: f64, [dx, dy]: [f64; 2]) -> Result<DummyImageSource> {
		let rise = gradient * pixel_meters() / dx.hypot(dy);
		surface(DemEncoding::Terrarium, move |x, y| (x * dx + y * dy) * rise)
	}

	async fn slope(source: Result<DummyImageSource>, vpl: &str) -> Result<Operation> {
		Operation::build(
			VPLNode::try_from_str(vpl)?,
			Box::new(source?),
			&PipelineFactory::new_dummy(),
		)
		.await
	}

	async fn image(op: &Operation, x: u32, y: u32) -> Result<RgbaImage> {
		let tile = op.tile(&TileCoord::new(LEVEL, x, y)?).await?.expect("a tile");
		Ok(tile.into_image()?.to_rgba8())
	}

	async fn center_pixel(op: &Operation) -> Result<[u8; 4]> {
		Ok(image(op, ORIGIN, ORIGIN).await?.get_pixel(128, 128).0)
	}

	fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
		for k in 0..4 {
			assert!(
				actual[k].abs_diff(expected[k]) <= 1,
				"{actual:?}, expected {expected:?}"
			);
		}
	}

	#[test]
	fn factory_docs_name_the_parameters() {
		let docs = Factory {}.docs();
		for name in ["unit", "ramp", "encoding"] {
			assert!(docs.contains(name), "{name} missing from {docs}");
		}
	}

	/// The reference describes each named ramp with its stops, so a ramp added
	/// to the table without a description, or changed without its stops, fails
	/// here.
	#[test]
	fn factory_docs_list_every_named_ramp_with_its_stops() {
		let docs = Factory {}.docs();
		for (name, stops) in crate::operations::named_slope_ramps() {
			assert!(docs.contains(&format!("`{name}`")), "`{name}` missing from the docs");
			assert!(
				docs.contains(&format!("`{stops}`")),
				"the stops of `{name}` differ from the docs"
			);
		}
	}

	/// The defaults declared for forms (#306) are the ones an unset field gets.
	#[test]
	fn the_declared_defaults_are_the_ones_in_use() {
		let declared = |name: &str| {
			Args::field_metadata()
				.into_iter()
				.find(|field| field.name == name)
				.and_then(|field| field.default)
				.unwrap_or_else(|| panic!("{name} declares a default"))
		};
		assert_eq!(
			SlopeRamp::try_from(declared("ramp").as_str()).unwrap(),
			SlopeRamp::try_from("default").unwrap()
		);
		assert_eq!(
			SlopeUnit::try_from(declared("unit").as_str()).unwrap(),
			SlopeUnit::Degree
		);
	}

	#[tokio::test]
	async fn flat_terrain_takes_the_colour_of_no_slope() -> Result<()> {
		let op = slope(surface(DemEncoding::Mapbox, |_, _| 123.0), "dem_slope").await?;
		let image = image(&op, ORIGIN, ORIGIN).await?;
		assert!(image.pixels().all(|p| p.0 == [0, 0, 4, 255]));
		Ok(())
	}

	/// A plane of 30°, read in degrees and in percent: 30 of 90, and 57.7 of 100.
	#[rstest::rstest]
	#[case::degree("unit=degree ramp=\"0:000000,90:ffffff\"", 85)]
	#[case::percent("unit=percent ramp=\"0:000000,100:ffffff\"", 147)]
	#[tokio::test]
	async fn a_known_slope_gives_its_colour_in_either_unit(#[case] args: &str, #[case] grey: u8) -> Result<()> {
		let op = slope(
			plane(30f64.to_radians().tan(), [1.0, 0.0]),
			&format!("dem_slope {args}"),
		)
		.await?;
		assert_close(center_pixel(&op).await?, [grey, grey, grey, 255]);
		Ok(())
	}

	/// The default ramp, `magma`, on slopes of its stops.
	#[rstest::rstest]
	#[case(5.6, [0x4f, 0x12, 0x7b, 255])]
	#[case(22.5, [0xb5, 0x36, 0x7a, 255])]
	#[case(68.9, [0xfe, 0xc2, 0x87, 255])]
	#[tokio::test]
	async fn the_default_ramp_is_magma(#[case] degrees: f64, #[case] expected: [u8; 4]) -> Result<()> {
		let op = slope(plane(degrees.to_radians().tan(), [1.0, 0.0]), "dem_slope").await?;
		assert_close(center_pixel(&op).await?, expected);
		Ok(())
	}

	/// Only the steepness counts, not the direction a slope faces.
	#[tokio::test]
	async fn slopes_facing_any_way_are_coloured_alike() -> Result<()> {
		let vpl = "dem_slope ramp=\"0:000000,90:ffffff\"";
		let east = center_pixel(&slope(plane(0.4, [1.0, 0.0]), vpl).await?).await?;
		for direction in [[-1.0, 0.0], [0.0, 1.0], [0.0, -1.0], [3.0, 4.0], [-1.0, 1.0]] {
			let other = center_pixel(&slope(plane(0.4, direction), vpl).await?).await?;
			assert_close(other, east);
		}
		Ok(())
	}

	/// A slope at a tile's edge is measured with the pixels of the adjacent
	/// tile, so a plane has one colour throughout, along every border between
	/// two tiles. The outer edge of the data repeats its pixels and is flatter.
	#[tokio::test]
	async fn there_are_no_seams_across_tile_borders() -> Result<()> {
		let op = slope(plane(0.5, [3.0, 2.0]), "dem_slope ramp=\"0:000000,90:ffffff\"").await?;
		let expected = center_pixel(&op).await?;
		let center = image(&op, ORIGIN, ORIGIN).await?;
		for i in [0, 1, 128, 254, 255] {
			for (x, y) in [(i, 0), (i, 255), (0, i), (255, i)] {
				assert_close(center.get_pixel(x, y).0, expected);
			}
		}
		for (x, y, px, py) in [
			(ORIGIN - 1, ORIGIN, 255, 128),
			(ORIGIN + 1, ORIGIN, 0, 128),
			(ORIGIN, ORIGIN - 1, 128, 255),
			(ORIGIN, ORIGIN + 1, 128, 0),
		] {
			assert_close(image(&op, x, y).await?.get_pixel(px, py).0, expected);
		}
		Ok(())
	}

	/// Heights rising by one ground pixel per pixel, a slope of 45°.
	fn rising_45(size: u32, coord: &TileCoord) -> Vec<f32> {
		let side = size + 2;
		let [_, lat] = TileCoord::coord_to_geo(coord.level, f64::from(coord.x) + 0.5, f64::from(coord.y) + 0.5);
		let pixel = WORLD_SIZE / f64::from(1u32 << coord.level) / f64::from(size) * lat.to_radians().cos();
		#[expect(clippy::cast_possible_truncation, reason = "test heights fit an f32")]
		(0..side * side).map(|i| (f64::from(i % side) * pixel) as f32).collect()
	}

	/// The same slope on the ground is the same slope at any zoom and
	/// latitude: no exaggeration at low zoom, as `dem_hillshade` has, and a
	/// pixel at 60° covering half the ground it covers at the equator.
	#[rstest::rstest]
	#[case::equator_at_zoom_15(15, 16384, 16384)]
	#[case::equator_at_zoom_5(5, 16, 16)]
	#[case::sixty_degrees_north_at_zoom_12(12, 2048, 1189)]
	fn a_slope_is_the_same_at_every_zoom_and_latitude(#[case] level: u8, #[case] x: u32, #[case] y: u32) -> Result<()> {
		let coord = TileCoord::new(level, x, y)?;
		let gradient = gradients(&rising_45(8, &coord), 8, &coord)[4 * 8 + 4];
		assert!((gradient - 1.0).abs() < 0.01, "{gradient}");
		Ok(())
	}

	/// Alike within the 0.1 m steps of Mapbox heights, which shift a slope
	/// measured over 38 m by up to about 0.6°, 3 of 255 on this ramp.
	#[tokio::test]
	async fn both_encodings_colour_alike() -> Result<()> {
		let vpl = "dem_slope ramp=\"0:000000,60:ffffff\"";
		let meters = |x: f64, y: f64| (x * 0.05).sin() * 30.0 + y;
		let mapbox = slope(surface(DemEncoding::Mapbox, meters), vpl).await?;
		let terrarium = slope(surface(DemEncoding::Terrarium, meters), vpl).await?;
		let (a, b) = (
			image(&mapbox, ORIGIN, ORIGIN).await?,
			image(&terrarium, ORIGIN, ORIGIN).await?,
		);
		let worst = a
			.pixels()
			.zip(b.pixels())
			.flat_map(|(pa, pb)| (0..4).map(move |k| pa.0[k].abs_diff(pb.0[k])))
			.max();
		assert!(worst.is_some_and(|worst| worst <= 3), "off by {worst:?}");
		Ok(())
	}

	#[tokio::test]
	async fn the_stream_gives_the_tiles_one_at_a_time_would() -> Result<()> {
		let meters = |x: f64, y: f64| (x * 0.05).sin() * 300.0 + y;
		let op = slope(surface(DemEncoding::Mapbox, meters), "dem_slope").await?;
		let fresh = slope(surface(DemEncoding::Mapbox, meters), "dem_slope").await?;
		let bbox = TileBBox::from_min_and_max(LEVEL, ORIGIN - 1, ORIGIN - 1, ORIGIN + 1, ORIGIN + 1)?;
		let streamed = op.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(streamed.len(), 9);
		for (coord, tile) in streamed {
			let single = fresh.tile(&coord).await?.expect("a tile").into_image()?;
			assert_eq!(tile.into_image()?.as_bytes(), single.as_bytes(), "tile {coord:?}");
		}
		Ok(())
	}

	/// The ramp decides RGB or RGBA and whether a JPEG source stays JPEG, as in
	/// `dem_colorize`.
	#[rstest::rstest]
	#[case("dem_slope", TileSchema::RasterRGB, TileFormat::JPG, true)]
	#[case("dem_slope ramp=\"0:204060\"", TileSchema::RasterRGB, TileFormat::JPG, true)]
	#[case("dem_slope ramp=\"0:20406080\"", TileSchema::RasterRGBA, TileFormat::PNG, false)]
	#[tokio::test]
	async fn the_ramp_decides_rgb_or_rgba_and_whether_jpeg_stays(
		#[case] vpl: &str,
		#[case] schema: TileSchema,
		#[case] format: TileFormat,
		#[case] rgb: bool,
	) -> Result<()> {
		let source = DummyImageSource::from_color(&[1, 134, 160], 256, TileFormat::JPG, None)?;
		let vpl = format!("{vpl} encoding=mapbox");
		let op = Operation::build(
			VPLNode::try_from_str(&vpl)?,
			Box::new(source),
			&PipelineFactory::new_dummy(),
		)
		.await?;
		assert_eq!(op.tilejson().tile_schema, Some(schema));
		assert_eq!(*op.metadata().tile_format(), format);

		let tile = op.tile(&TileCoord::new(3, 2, 1)?).await?.expect("a tile");
		assert_eq!(matches!(tile.into_image()?, DynamicImage::ImageRgb8(_)), rgb);
		Ok(())
	}

	/// Refused where the value is decoded, so `check` says so too, without
	/// building anything.
	#[rstest::rstest]
	#[case("ramp=\"30:000000,10:FFFFFF\"", "ascend by slope")]
	#[case("ramp=alpine", "slope:colour")]
	#[case("unit=degrees", "degree, percent")]
	#[tokio::test]
	async fn bad_arguments_are_refused_by_check_and_build_alike(#[case] args: &str, #[case] reason: &str) {
		let factory = PipelineFactory::new_dummy();
		let vpl = format!("from_debug format=png | meta_update schema=\"dem/mapbox\" | dem_slope {args}");
		let error = factory.operation_from_vpl(&vpl).await.unwrap_err();
		assert!(format!("{error:#}").contains(reason), "{error:#}");

		let problems = factory.check(&crate::vpl::parse_vpl(&vpl).unwrap());
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert!(problems[0].message.contains(reason), "{problems:?}");
	}

	#[tokio::test]
	async fn a_source_that_is_not_mapbox_or_terrarium_is_refused() {
		let factory = PipelineFactory::new_dummy();
		for vpl in [
			"from_debug format=png | dem_slope",
			"from_debug format=png | meta_update schema=\"dem/versatiles\" | dem_slope",
		] {
			let error = factory.operation_from_vpl(vpl).await.unwrap_err();
			assert!(format!("{error:#}").contains("encoding"), "{vpl}: {error:#}");
		}
	}
}
