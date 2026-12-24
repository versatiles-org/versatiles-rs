use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use geo_types::{Coord, Geometry, MultiLineString};
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata};
use versatiles_core::{
	TileBBox, TileCompression, TileCoord, TileFormat, TileJSON, TileSchema, TileStream, bounded_number,
};
use versatiles_derive::context;
use versatiles_geometry::{
	geo::{GeoFeature, GeoProperties, GeoValue},
	vector_tile::{VectorTile, VectorTileLayer},
};

use super::{
	contour_intervals::{ContourIntervals, DEFAULT_INTERVALS, HeightUnit},
	contour_lines::{BORDER, Cleanup, CornerGrid},
	encoding::{DemEncoding, resolve_encoding},
	neighbourhood::Neighbourhood,
};
use crate::{PipelineFactory, helpers::tilejson::set_single_vector_layer, vpl::VPLNode};

/// Units along one side of the vector tiles, the usual number.
const EXTENT: u32 = 4096;

/// The version of the MVT specification the layer follows.
const MVT_VERSION: u32 = 2;

bounded_number! {
	/// A length in pixels of a DEM tile.
	DemPixels: f64, at_least 0.0;
}

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Draws contour lines from DEM tiles, as vector tiles.
///
/// The tiles have one layer with one feature per height, which holds all the
/// lines at that height. Its properties are the ones maplibre-contour gives its
/// lines, so a style written for one works for the other: `ele` is the height
/// in `unit`, and `level` is 1 for major lines and 0 for the minor ones between
/// them.
///
/// `intervals` says at which heights lines are drawn at each zoom level, as a
/// list of `zoom:minor/major`. In `9:500/1000,12:100/500`, zoom 9 to 11 have a
/// line every 500 m, of which every second is major, and from zoom 12 on there
/// is one every 100 m, of which every fifth is major. Zoom levels below the
/// first in the list get no tiles. The default was chosen on steep ground at
/// global scale. On flat land its steps can be too large for any line at all,
/// so a map of a flat region wants smaller ones:
///
/// ```vpl
/// from_container filename="dem.versatiles" | dem_contour intervals="8:50/100,10:20/100,12:5/25"
/// ```
///
/// Intervals far too small for a zoom level, such as 10 m at zoom 6 in the
/// Himalaya, are an error rather than a tile of several megabytes.
///
/// There are tiles up to the highest zoom level of the DEM. To go on from there
/// with the finer intervals of higher levels, put `dem_overscale level_max=14`
/// in front.
///
/// With one interval, as in `12:100`, all lines have `level` 0. With more than
/// two, `level` is the index of the last one that divides the height. With
/// `unit=feet` the intervals are feet too, and have to be given, since the
/// default is meant for meters.
///
/// The heights are averaged over 2 × 2 pixels first, which softens the steps in
/// rounded heights, such as those of `dem_quantize`. The lines are then
/// simplified to within `simplify` pixels, which about halves the size of a
/// tile, and rings shorter than `min_length` are left out, since on flat land
/// they are mostly noise. Both are in pixels of the DEM tile, unlike the
/// tile-pixels of `from_geo`. A larger `simplify` gives smaller tiles, but can
/// make lines cross where they lie close together.
///
/// There is no line at a height of 0, unless `zero_line` asks for one. On land
/// near sea level it would wind around every dike and road, and it isn't the
/// coastline either: a height equal to that of a line counts as above it, so
/// where a DEM stores the sea as 0 m, the line only surrounds land below sea
/// level. The other lines below sea level are drawn as usual.
///
/// The tiles get the schema `versatiles/contours@1.0`, whose heights are in
/// meters and whose `level` is 0 or 1. With other names for the layer or the
/// properties, with `unit=feet`, or with more than two intervals, it is `other`.
///
/// Lines meet exactly at the edges of the tiles, and run on for one pixel
/// beyond them. Transparent pixels have no height, as in the tiles of
/// `from_gdal_dem`, so lines end where the data does. A tile without any lines
/// is left out. The tiles are read in chunks, as by `dem_hillshade`.
///
/// These MapLibre layers draw the major lines thicker and write their height on
/// them. Contour lines are jagged, and MapLibre leaves out a label where the
/// line bends too much below it. With the defaults of `symbol-spacing` and
/// `text-max-angle` about half of the labels or more go missing, so both are
/// set here. The font has to be one that the `glyphs` of the style offer:
///
/// ```json
/// [
///   {
///     "id": "contour-lines",
///     "type": "line",
///     "source": "contours",
///     "source-layer": "contours",
///     "paint": {
///       "line-color": "#8a4b1c",
///       "line-opacity": 0.6,
///       "line-width": ["case", [">=", ["get", "level"], 1], 1.3, 0.6]
///     }
///   },
///   {
///     "id": "contour-labels",
///     "type": "symbol",
///     "source": "contours",
///     "source-layer": "contours",
///     "filter": [">=", ["get", "level"], 1],
///     "layout": {
///       "symbol-placement": "line",
///       "symbol-spacing": ["step", ["zoom"], 100, 13, 250],
///       "text-field": ["concat", ["get", "ele"], " m"],
///       "text-font": ["noto_sans_bold"],
///       "text-max-angle": 70,
///       "text-padding": 20,
///       "text-size": 12
///     },
///     "paint": {
///       "text-color": "#6b3710",
///       "text-halo-color": "#ffffff",
///       "text-halo-width": 2
///     }
///   }
/// ]
/// ```
struct Args {
	/// Spacing. Defaults to `4:1000/1000,9:500/1000,10:200/1000,12:100/500,13:50/250,14:20/100,15:10/50`.
	#[vpl(default = "4:1000/1000,9:500/1000,10:200/1000,12:100/500,13:50/250,14:20/100,15:10/50")]
	intervals: Option<ContourIntervals>,
	/// Unit of `intervals` and of the heights in the tiles. Defaults to `meters`.
	#[vpl(default = "meters")]
	unit: Option<HeightUnit>,
	/// Whether to draw the line at a height of 0 too. Defaults to `false`.
	#[vpl(default = "false")]
	zero_line: Option<bool>,
	/// Layer the lines are in. Defaults to `contours`.
	#[vpl(default = "contours")]
	layer: Option<String>,
	/// Property that holds the height of a line. Defaults to `ele`.
	#[vpl(default = "ele")]
	elevation_key: Option<String>,
	/// Property that tells major lines from minor ones. Defaults to `level`.
	#[vpl(default = "level")]
	level_key: Option<String>,
	/// Distance in DEM pixels a simplified line may stray, `0` for none. Defaults to `0.25`.
	#[vpl(default = "0.25", step = "0.05")]
	simplify: Option<DemPixels>,
	/// Length in DEM pixels below which a closed line is dropped. Defaults to `16`.
	#[vpl(default = "16")]
	min_length: Option<DemPixels>,
	/// DEM encoding of the source. Defaults to the encoding its tile schema implies.
	encoding: Option<DemEncoding>,
}

/// What the lines are and how they are written, from the arguments.
#[derive(Clone, Debug)]
struct Style {
	intervals: ContourIntervals,
	unit: HeightUnit,
	zero_line: bool,
	layer: String,
	elevation_key: String,
	level_key: String,
	cleanup: Cleanup,
}

impl Style {
	fn new(args: Args) -> Result<Style> {
		let unit = args.unit.unwrap_or(HeightUnit::Meters);
		let intervals = if let Some(intervals) = args.intervals {
			intervals
		} else {
			ensure!(
				unit == HeightUnit::Meters,
				"'unit=feet' needs 'intervals' in feet, such as '12:500/2500', since the default is meant for meters"
			);
			ContourIntervals::try_from(DEFAULT_INTERVALS)?
		};
		let elevation_key = args.elevation_key.unwrap_or_else(|| String::from("ele"));
		let level_key = args.level_key.unwrap_or_else(|| String::from("level"));
		ensure!(
			elevation_key != level_key,
			"'elevation_key' and 'level_key' are both '{level_key}', but a property holds only one value"
		);
		Ok(Style {
			intervals,
			unit,
			zero_line: args.zero_line.unwrap_or(false),
			layer: args.layer.unwrap_or_else(|| String::from("contours")),
			elevation_key,
			level_key,
			cleanup: Cleanup {
				simplify: args.simplify.map_or(0.25, DemPixels::get),
				min_length: args.min_length.map_or(16.0, DemPixels::get),
			},
		})
	}

	/// The schema of the tiles: VersaTiles' own for contour lines, unless the
	/// names, the unit or the levels are not the ones it prescribes.
	fn schema(&self) -> TileSchema {
		if self.layer == "contours"
			&& self.elevation_key == "ele"
			&& self.level_key == "level"
			&& self.unit == HeightUnit::Meters
			&& self.intervals.only_major_and_minor()
		{
			TileSchema::VectorVersatilesContours1_0
		} else {
			TileSchema::VectorOther
		}
	}

	/// The lines of the tile of `size` px at zoom `level`, from its heights in
	/// meters with a [`BORDER`]. `None` if no line passes through the tile.
	fn draw(&self, pixels: &[f32], size: u32, level: u8) -> Result<Option<VectorTile>> {
		let Some(intervals) = self.intervals.at(level) else {
			return Ok(None);
		};
		let minor = intervals[0];
		let grid = CornerGrid::new(pixels, size, self.unit.per_meter());

		let mut features = Vec::new();
		let mut visible = false;
		for (multiple, lines) in grid.contours(minor)? {
			if multiple == 0 && !self.zero_line {
				continue;
			}
			let lines: Vec<_> = lines
				.into_iter()
				.filter_map(|line| grid.finish(line, self.cleanup, EXTENT))
				.collect();
			if lines.is_empty() {
				continue;
			}
			visible |= lines.iter().flat_map(|line| &line.0).any(in_tile);

			let height = multiple * i64::from(minor);
			let level = intervals
				.iter()
				.rposition(|interval| height % i64::from(*interval) == 0)
				.unwrap_or(0);
			let mut feature = GeoFeature::new(Geometry::MultiLineString(MultiLineString(lines)));
			feature.set_properties(GeoProperties::from(vec![
				(self.elevation_key.as_str(), GeoValue::from(height)),
				(self.level_key.as_str(), GeoValue::from(level)),
			]));
			features.push(feature);
		}
		// Lines beyond the edge only complete those that cross it.
		if !visible {
			return Ok(None);
		}
		let layer = VectorTileLayer::from_features(self.layer.clone(), features, EXTENT, MVT_VERSION)?;
		Ok(Some(VectorTile::new(vec![layer])))
	}
}

/// Whether a point lies in the tile, rather than beyond its edge.
fn in_tile(point: &Coord<f64>) -> bool {
	let extent = 0.0..=f64::from(EXTENT);
	extent.contains(&point.x) && extent.contains(&point.y)
}

struct Operation {
	tiles: Neighbourhood,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	style: Arc<Style>,
}

impl std::fmt::Debug for Operation {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("dem_contour")
			.field("style", &self.style)
			.field("encoding", &self.tiles.encoding())
			.finish_non_exhaustive()
	}
}

impl Operation {
	#[context("Building dem_contour operation in VPL node {:?}", vpl_node.name)]
	async fn build(vpl_node: VPLNode, source: Box<dyn TileSource>, factory: &PipelineFactory) -> Result<Operation> {
		let args = Args::from_vpl_node(&vpl_node)?;
		let encoding = resolve_encoding(args.encoding, source.tilejson().tile_schema.as_ref())?;
		let style = Arc::new(Style::new(args)?);

		// The pyramid loses the levels without intervals. Asked of the source
		// rather than its metadata, which may not have computed it yet.
		let mut pyramid = source.tile_pyramid().await?.as_ref().clone();
		let level_min = style.intervals.level_min();
		if let Some(source_max) = pyramid.level_max() {
			ensure!(
				source_max >= level_min,
				"there is nothing to draw: the first of the 'intervals' is for zoom {level_min}, but the source ends at zoom {source_max}"
			);
		}
		pyramid.set_level_min(level_min);

		let mut metadata = source.metadata().clone();
		metadata.set_tile_format(TileFormat::MVT);
		metadata.set_tile_compression(TileCompression::Uncompressed);

		let mut tilejson = source.tilejson().clone();
		// The number of pixels of the DEM tiles, which these have none of.
		tilejson.tile_size = None;
		// Set rather than left to be guessed from the layer, which doesn't tell
		// feet from meters.
		tilejson.tile_schema = Some(style.schema());
		let number = || String::from("Number");
		set_single_vector_layer(
			&mut tilejson,
			&style.layer,
			BTreeMap::from([
				(style.elevation_key.clone(), number()),
				(style.level_key.clone(), number()),
			]),
			pyramid.level_min().unwrap_or(level_min),
			pyramid.level_max().unwrap_or(level_min),
		);
		if let Some(level_min) = pyramid.level_min() {
			tilejson.set_zoom_min(level_min);
		}
		metadata.set_tile_pyramid(pyramid);
		metadata.update_tilejson(&mut tilejson);

		let drawn = Arc::clone(&style);
		let draw = Box::new(move |pixels: &[f32], size: u32, coord: &TileCoord| {
			let tile = drawn.draw(pixels, size, coord.level)?;
			tile.map(|tile| Tile::from_vector(tile, TileFormat::MVT)).transpose()
		});
		let tiles = Neighbourhood::new("dem_contour", source, encoding, BORDER, factory.runtime(), draw).await?;

		Ok(Operation {
			tiles,
			metadata,
			tilejson,
			style,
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
		SourceType::new_processor("dem_contour", self.tiles.source().source_type())
	}

	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		// Not read at all where there are no lines to draw.
		if self.style.intervals.at(coord.level).is_none() {
			return Ok(None);
		}
		self.tiles.tile(*coord).await
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		let bbox = self.metadata.intersection_bbox(&bbox);
		if bbox.is_empty() {
			return Ok(TileStream::empty());
		}
		Ok(self.tiles.tile_stream(bbox))
	}

	/// Which tiles have lines is only known once they are drawn, so this costs
	/// as much as [`tile_stream`](TileSource::tile_stream).
	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		Ok(self.tile_stream(bbox).await?.map(|_, _| ()))
	}
}

crate::operations::macros::define_transform_factory!("dem_contour", Args, Operation, requires: Raster);

#[cfg(test)]
mod tests {
	use imageproc::image::{DynamicImage, Rgba, RgbaImage};
	use rstest::rstest;
	use versatiles_container::testing::assert_stream_counts_agree;
	use versatiles_core::TilePyramid;

	use super::*;
	use crate::{factory::OperationFactoryTrait, helpers::dummy_image_source::DummyImageSource};

	const LEVEL: u8 = 12;
	const ORIGIN: u32 = 1 << 11;
	const SIZE: u32 = 64;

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

	/// The 3 × 3 tiles around `ORIGIN, ORIGIN` at `LEVEL`.
	fn block() -> TileBBox {
		TileBBox::from_min_and_max(LEVEL, ORIGIN - 1, ORIGIN - 1, ORIGIN + 1, ORIGIN + 1).unwrap()
	}

	/// A source whose tiles together are one surface, `meters(x, y)` at the
	/// global pixel `(x, y)` counted from the northwest corner of tile
	/// `ORIGIN, ORIGIN`, over [`block`]. A pixel with the height `NaN` is
	/// transparent black, as `dem_overview` leaves it.
	fn surface(encoding: DemEncoding, meters: fn(f64, f64) -> f64) -> Result<DummyImageSource> {
		let mut source = DummyImageSource::new(
			move |coord| {
				let mut image = RgbaImage::new(SIZE, SIZE);
				let offset = |tile: u32| (f64::from(tile) - f64::from(ORIGIN)) * f64::from(SIZE);
				for (x, y, pixel) in image.enumerate_pixels_mut() {
					let height = meters(offset(coord.x) + f64::from(x), offset(coord.y) + f64::from(y));
					if !height.is_nan() {
						let [r, g, b] = encode(encoding, height);
						*pixel = Rgba([r, g, b, 255]);
					}
				}
				Tile::from_image(DynamicImage::ImageRgba8(image), TileFormat::PNG).ok()
			},
			TileFormat::PNG,
			Some(TilePyramid::from_tile_coords(block().iter_coords())),
		)?;
		source.tilejson_mut().tile_schema = Some(super::super::encoding::to_tile_schema(encoding));
		Ok(source)
	}

	fn hills(x: f64, y: f64) -> f64 {
		800.0 + 300.0 * (x / 17.0).sin() * (y / 13.0).cos() + 150.0 * ((x + 2.0 * y) / 23.0).sin()
	}

	async fn contour(source: Result<DummyImageSource>, vpl: &str) -> Result<Operation> {
		Operation::build(
			VPLNode::try_from_str(vpl)?,
			Box::new(source?),
			&PipelineFactory::new_dummy(),
		)
		.await
	}

	async fn features(op: &Operation, x: u32, y: u32) -> Result<Vec<GeoFeature>> {
		let tile = op.tile(&TileCoord::new(LEVEL, x, y)?).await?.expect("a tile");
		let tile = tile.into_vector()?;
		assert_eq!(tile.layers.len(), 1);
		tile.layers[0].to_features()
	}

	/// The `ele` and `level` of each feature.
	fn heights(features: &[GeoFeature], keys: [&str; 2]) -> Vec<(String, String)> {
		let value = |feature: &GeoFeature, key: &str| feature.properties.get(key).expect(key).to_string();
		features
			.iter()
			.map(|feature| (value(feature, keys[0]), value(feature, keys[1])))
			.collect()
	}

	fn pairs(pairs: &[(i64, u8)]) -> Vec<(String, String)> {
		pairs
			.iter()
			.map(|(ele, level)| (ele.to_string(), level.to_string()))
			.collect()
	}

	/// All points of a feature's lines.
	fn points(feature: &GeoFeature) -> Vec<Coord<f64>> {
		use geo::CoordsIter;
		feature.geometry.coords_iter().collect()
	}

	#[test]
	fn factory_docs_name_the_parameters() {
		let docs = Factory {}.docs();
		for name in [
			"intervals",
			"unit",
			"zero_line",
			"layer",
			"elevation_key",
			"level_key",
			"simplify",
			"min_length",
			"encoding",
		] {
			assert!(docs.contains(name), "{name} missing from {docs}");
		}
	}

	/// The defaults declared for forms are the ones an unset field gets.
	#[test]
	fn the_declared_defaults_are_the_ones_in_use() -> Result<()> {
		let declared = |name: &str| {
			let fields = Args::field_metadata();
			let field = fields.into_iter().find(|field| field.name == name);
			field.and_then(|field| field.default).expect(name).clone()
		};
		let style = Style::new(Args::from_vpl_node(&VPLNode::try_from_str("dem_contour")?)?)?;
		assert_eq!(declared("intervals"), DEFAULT_INTERVALS);
		assert_eq!(style.intervals, ContourIntervals::try_from(DEFAULT_INTERVALS)?);
		assert_eq!(HeightUnit::try_from(declared("unit").as_str())?, style.unit);
		assert_eq!(declared("zero_line"), style.zero_line.to_string());
		assert_eq!(declared("layer"), style.layer);
		assert_eq!(declared("elevation_key"), style.elevation_key);
		assert_eq!(declared("level_key"), style.level_key);
		assert_eq!(declared("simplify"), style.cleanup.simplify.to_string());
		assert_eq!(declared("min_length"), style.cleanup.min_length.to_string());
		Ok(())
	}

	/// A plane that rises 10 m per pixel to the east, in both encodings: a
	/// straight line every 100 m, at the place where it reaches that height.
	#[rstest]
	#[case(DemEncoding::Mapbox)]
	#[case(DemEncoding::Terrarium)]
	#[tokio::test]
	async fn a_known_slope_gives_the_expected_lines(#[case] encoding: DemEncoding) -> Result<()> {
		// The pixel `x` covers `x` to `x + 1`, so its center lies at `x + 0.5`.
		let op = contour(surface(encoding, |x, _| 330.0 + 10.0 * (x + 0.5)), "dem_contour").await?;
		let features = features(&op, ORIGIN, ORIGIN).await?;
		assert_eq!(
			heights(&features, ["ele", "level"]),
			pairs(&[(400, 0), (500, 1), (600, 0), (700, 0), (800, 0), (900, 0)])
		);
		for (i, feature) in features.iter().enumerate() {
			// 400 m at 7 px of 64, and 10 px further for each 100 m more.
			let x = (7.0 + 10.0 * f64::from(u32::try_from(i)?)) * 64.0;
			let points = points(feature);
			assert_eq!(points.len(), 4, "its ends, and where it crosses the edges: {points:?}");
			assert!(points.iter().all(|c| (c.x - x).abs() < 1.5), "{points:?} at {x}");
		}
		Ok(())
	}

	/// Transparent pixels have no height, whatever height their colour stands
	/// for: the lines end there, and none run along the edge of the data.
	#[rstest]
	#[case(DemEncoding::Mapbox)]
	#[case(DemEncoding::Terrarium)]
	#[tokio::test]
	async fn lines_end_where_the_data_does(#[case] encoding: DemEncoding) -> Result<()> {
		let slope = |x: f64, y: f64| if y < 32.0 { 330.0 + 10.0 * (x + 0.5) } else { f64::NAN };
		let op = contour(surface(encoding, slope), "dem_contour").await?;
		let features = features(&op, ORIGIN, ORIGIN).await?;
		assert_eq!(
			heights(&features, ["ele", "level"]),
			pairs(&[(400, 0), (500, 1), (600, 0), (700, 0), (800, 0), (900, 0)])
		);
		for feature in &features {
			let end = points(feature).iter().map(|c| c.y).fold(f64::MIN, f64::max);
			assert!((end - 32.0 * 64.0).abs() < 1.5, "a line ends at {end}");
		}

		// There is a tile to the south, but nothing in it.
		let south = TileCoord::new(LEVEL, ORIGIN, ORIGIN + 1)?;
		assert!(op.tile(&south).await?.is_none());
		Ok(())
	}

	#[rstest]
	// One interval: no major lines.
	#[case("intervals=200", &[(400, 0), (600, 0), (800, 0)])]
	// The same one twice: major lines only.
	#[case("intervals=\"200/200\"", &[(400, 1), (600, 1), (800, 1)])]
	// The last interval that divides the height counts.
	#[case("intervals=\"100/200/400\"", &[(400, 2), (500, 0), (600, 1), (700, 0), (800, 2), (900, 0)])]
	// Those for the zoom level, which is 12.
	#[case("intervals=\"4:100,11:500/1000,13:10\"", &[(500, 0)])]
	// 330 to 970 m are 1083 to 3182 ft.
	#[case("intervals=\"500/1000\" unit=feet", &[(1500, 0), (2000, 1), (2500, 0), (3000, 1)])]
	#[tokio::test]
	async fn the_intervals_decide_heights_and_levels(#[case] args: &str, #[case] expected: &[(i64, u8)]) -> Result<()> {
		let source = surface(DemEncoding::Terrarium, |x, _| 330.0 + 10.0 * (x + 0.5));
		let op = contour(source, &format!("dem_contour {args}")).await?;
		let features = features(&op, ORIGIN, ORIGIN).await?;
		assert_eq!(heights(&features, ["ele", "level"]), pairs(expected));
		Ok(())
	}

	/// Only the line at 0 is left out by default, not those below sea level.
	#[rstest]
	#[case("intervals=\"100/200\"", &[(-300, 0), (-200, 1), (-100, 0), (100, 0), (200, 1), (300, 0)])]
	#[case("intervals=\"100/200\" zero_line=true", &[(-300, 0), (-200, 1), (-100, 0), (0, 1), (100, 0), (200, 1), (300, 0)])]
	#[case("intervals=\"500/1000\" unit=feet", &[(-1000, 1), (-500, 0), (500, 0), (1000, 1)])]
	#[tokio::test]
	async fn the_line_at_zero_is_optional(#[case] args: &str, #[case] expected: &[(i64, u8)]) -> Result<()> {
		// From -320 to 320 m, which is 1050 ft.
		let source = surface(DemEncoding::Terrarium, |x, _| 10.0 * (x + 0.5) - 320.0);
		let op = contour(source, &format!("dem_contour {args}")).await?;
		let features = features(&op, ORIGIN, ORIGIN).await?;
		assert_eq!(heights(&features, ["ele", "level"]), pairs(expected));
		Ok(())
	}

	/// Where the line at 0 is the only one there is no tile, and neither stream
	/// mentions one.
	#[tokio::test]
	async fn the_line_at_zero_alone_makes_no_tile() -> Result<()> {
		let polder = || {
			surface(DemEncoding::Mapbox, |x, y| {
				if (x - 32.0).hypot(y - 32.0) < 20.0 { -3.0 } else { 2.0 }
			})
		};
		let op = contour(polder(), "dem_contour").await?;
		assert!(op.tile(&TileCoord::new(LEVEL, ORIGIN, ORIGIN)?).await?.is_none());
		assert_eq!(op.tile_stream(block()).await?.to_vec().await.len(), 0);
		assert_stream_counts_agree(&op, block()).await?;

		let op = contour(polder(), "dem_contour zero_line=true").await?;
		assert_eq!(op.tile_stream(block()).await?.to_vec().await.len(), 1);
		Ok(())
	}

	#[tokio::test]
	async fn layer_and_properties_can_be_renamed() -> Result<()> {
		let op = contour(
			surface(DemEncoding::Terrarium, hills),
			"dem_contour layer=lines elevation_key=height level_key=major",
		)
		.await?;
		let layers = &op.tilejson().vector_layers;
		assert_eq!(layers.layer_ids(), ["lines"]);
		let fields: Vec<&String> = layers.find("lines").unwrap().fields.keys().collect();
		assert_eq!(fields, ["height", "major"]);

		let tile = op.tile(&TileCoord::new(LEVEL, ORIGIN, ORIGIN)?).await?.expect("a tile");
		let tile = tile.into_vector()?;
		assert_eq!(tile.layers[0].name, "lines");
		assert_ne!(heights(&tile.layers[0].to_features()?, ["height", "major"]).len(), 0);
		Ok(())
	}

	/// The points of a tile's lines on one of its edges, with their height:
	/// `value(point)` is `at` there.
	fn on_edge(features: &[GeoFeature], at: f64, along: fn(&Coord<f64>) -> [f64; 2]) -> Vec<String> {
		let mut found = Vec::new();
		for feature in features {
			let ele = feature.properties.get("ele").unwrap().to_string();
			for c in points(feature) {
				let [across, along] = along(&c);
				#[expect(clippy::float_cmp, reason = "coordinates are whole numbers")]
				if across == at && (0.0..=f64::from(EXTENT)).contains(&along) {
					found.push(format!("{ele} m at {along}"));
				}
			}
		}
		found.sort();
		found.dedup();
		found
	}

	/// Through the whole operation, with the neighbours read from the source:
	/// lines go on in the next tile at the very point they leave this one, in
	/// both directions.
	#[rstest]
	#[case("dem_contour")]
	#[case("dem_contour simplify=2")]
	#[case("dem_contour intervals=20 simplify=0 min_length=0")]
	#[tokio::test]
	async fn lines_continue_across_tile_borders(#[case] vpl: &str) -> Result<()> {
		let op = contour(surface(DemEncoding::Terrarium, hills), vpl).await?;
		let center = features(&op, ORIGIN, ORIGIN).await?;
		let east = features(&op, ORIGIN + 1, ORIGIN).await?;
		let south = features(&op, ORIGIN, ORIGIN + 1).await?;
		let extent = f64::from(EXTENT);

		let leaving = on_edge(&center, extent, |c| [c.x, c.y]);
		assert_ne!(leaving.len(), 0);
		assert_eq!(leaving, on_edge(&east, 0.0, |c| [c.x, c.y]));

		let leaving = on_edge(&center, extent, |c| [c.y, c.x]);
		assert_ne!(leaving.len(), 0);
		assert_eq!(leaving, on_edge(&south, 0.0, |c| [c.y, c.x]));
		Ok(())
	}

	/// Flat ground has no lines, so there is no tile, and neither stream
	/// mentions one.
	#[tokio::test]
	async fn a_tile_without_lines_is_left_out() -> Result<()> {
		let op = contour(surface(DemEncoding::Mapbox, |_, _| 123.0), "dem_contour").await?;
		assert!(op.tile(&TileCoord::new(LEVEL, ORIGIN, ORIGIN)?).await?.is_none());
		assert_eq!(op.tile_stream(block()).await?.to_vec().await.len(), 0);
		assert_stream_counts_agree(&op, block()).await?;

		// A hill in the middle tile alone.
		let hill = |x: f64, y: f64| (500.0 - 20.0 * (x - 32.0).hypot(y - 32.0)).max(0.0);
		let op = contour(surface(DemEncoding::Mapbox, hill), "dem_contour").await?;
		let tiles = op.tile_stream(block()).await?.to_vec().await;
		assert_eq!(tiles.len(), 1);
		assert_eq!(tiles[0].0, TileCoord::new(LEVEL, ORIGIN, ORIGIN)?);
		assert_stream_counts_agree(&op, block()).await?;
		Ok(())
	}

	/// A line that only runs through the pixel beyond the edge is the
	/// neighbour's, and no reason for a tile.
	#[tokio::test]
	async fn a_line_beyond_the_edge_makes_no_tile() -> Result<()> {
		// Rises through 100 m half a pixel east of the tile.
		let op = contour(
			surface(DemEncoding::Mapbox, |x, _| if x < 64.5 { 0.0 } else { 150.0 }),
			"dem_contour",
		)
		.await?;
		assert!(op.tile(&TileCoord::new(LEVEL, ORIGIN, ORIGIN)?).await?.is_none());
		assert!(op.tile(&TileCoord::new(LEVEL, ORIGIN + 1, ORIGIN)?).await?.is_some());
		Ok(())
	}

	#[tokio::test]
	async fn the_stream_gives_the_tiles_one_at_a_time_would() -> Result<()> {
		let op = contour(surface(DemEncoding::Terrarium, hills), "dem_contour").await?;
		let tiles = op.tile_stream(block()).await?.to_vec().await;
		assert_eq!(tiles.len(), 9);
		for (coord, tile) in tiles {
			let single = op.tile(&coord).await?.expect("a tile");
			assert_eq!(
				tile.into_blob(&TileCompression::Uncompressed)?,
				single.into_blob(&TileCompression::Uncompressed)?
			);
		}
		Ok(())
	}

	/// The metadata describes vector tiles, whatever the source was.
	#[tokio::test]
	async fn the_result_is_described_as_vector_tiles() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=png | filter level_max=13 | meta_update schema=\"dem/terrarium\" | dem_contour",
			)
			.await?;
		assert_eq!(*op.metadata().tile_format(), TileFormat::MVT);
		let tilejson = op.tilejson();
		assert_eq!(tilejson.tile_format, Some(TileFormat::MVT));
		assert_eq!(tilejson.tile_schema, Some(TileSchema::VectorVersatilesContours1_0));
		assert!(tilejson.tile_size.is_none());
		assert_eq!((tilejson.zoom_min(), tilejson.zoom_max()), (Some(4), Some(13)));
		let layer = tilejson.vector_layers.find("contours").expect("the layer");
		assert_eq!((layer.minzoom, layer.maxzoom), (Some(4), Some(13)));
		for key in ["ele", "level"] {
			assert_eq!(layer.fields.get(key).map(String::as_str), Some("Number"));
		}

		// The default starts at zoom 4, and below it there is nothing.
		assert_eq!(op.tile_pyramid().await?.level_min(), Some(4));
		let world = TileBBox::new_full(3)?;
		assert_eq!(op.tile_stream(world).await?.to_vec().await.len(), 0);
		assert_eq!(op.tile_coord_stream(world).await?.drain_and_count().await, 0);
		assert!(op.tile(&TileCoord::new(3, 1, 1)?).await?.is_none());
		Ok(())
	}

	/// Only tiles that follow the schema for contour lines declare it.
	#[rstest]
	#[case("", "versatiles/contours@1.0")]
	#[case("intervals=\"12:100\"", "versatiles/contours@1.0")]
	#[case("layer=lines", "other")]
	#[case("elevation_key=height", "other")]
	#[case("level_key=major", "other")]
	#[case("unit=feet intervals=\"12:500/2500\"", "other")]
	#[case("intervals=\"12:10/50/100\"", "other")]
	#[tokio::test]
	async fn the_schema_is_declared_if_the_tiles_follow_it(#[case] args: &str, #[case] schema: &str) -> Result<()> {
		let op = contour(surface(DemEncoding::Terrarium, hills), &format!("dem_contour {args}")).await?;
		let declared = op.tilejson().tile_schema.as_ref().map(TileSchema::as_str);
		assert_eq!(declared, Some(schema));
		Ok(())
	}

	#[rstest]
	#[case("unit=feet", "needs 'intervals' in feet")]
	#[case("level_key=ele", "both 'ele'")]
	#[case("intervals=\"13:100\"", "for zoom 13, but the source ends at zoom 12")]
	#[tokio::test]
	async fn arguments_that_make_no_sense_together_are_refused(#[case] args: &str, #[case] reason: &str) {
		let error = contour(surface(DemEncoding::Terrarium, hills), &format!("dem_contour {args}"))
			.await
			.unwrap_err();
		assert!(format!("{error:#}").contains(reason), "{error:#}");
	}

	#[rstest]
	#[case("intervals=\"12:100:500\"", "separated by '/'")]
	#[case("intervals=\"12:100/250\"", "250 is not a multiple of 100")]
	#[case("unit=yards", "yards")]
	#[case("simplify=-1", "must be at least 0")]
	#[case("min_length=-1", "must be at least 0")]
	#[tokio::test]
	async fn bad_arguments_are_refused_by_check_and_build_alike(#[case] args: &str, #[case] reason: &str) {
		let factory = PipelineFactory::new_dummy();
		let vpl = format!("from_debug format=png | meta_update schema=\"dem/mapbox\" | dem_contour {args}");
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
			"from_debug format=png | dem_contour",
			"from_debug format=png | meta_update schema=\"dem/versatiles\" | dem_contour",
			"from_debug format=mvt | dem_contour encoding=terrarium",
		] {
			let error = factory.operation_from_vpl(vpl).await.unwrap_err();
			let error = format!("{error:#}");
			assert!(error.contains("encoding") || error.contains("raster"), "{vpl}: {error}");
		}
	}
}
