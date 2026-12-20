//! Raster mask pipeline operation.
//!
//! This operation applies a polygonal mask from GeoJSON to raster tiles.
//! Pixels outside the polygon become transparent.
//!
//! The mask must be in EPSG:4326 lon/lat degrees, longitude first; reprojection
//! is not performed. Coordinates outside that range are refused, as is a GeoJSON
//! `crs` member naming another projection — but a mask written lat,lon is in
//! range and cannot be detected, and masks the wrong part of the world.
//!
//! # Example
//!
//! ```text
//! from_container file=./tiles.versatiles | raster_mask geojson=./germany.geojson buffer=1000 blur=500 blur_function=cosine
//! ```

pub(crate) mod blur_function;
pub(crate) mod mask_geometry;
pub(crate) mod mask_unit;

use anyhow::{Result, bail};
use blur_function::BlurFunction;
use mask_geometry::{MaskGeometry, TileClassification, read_mask_polygons, wrapped_across_the_antimeridian};
use mask_unit::MaskUnit;
use versatiles_container::{Tile, TileSource, TileSourceMetadata};
use versatiles_core::{EARTH_RADIUS, MAX_ZOOM_LEVEL, TileBBox, TileCoord, TileFormat, TilePyramid, WORLD_SIZE};
use versatiles_derive::context;
use versatiles_image::DynamicImage;

use crate::{
	PipelineFactory,
	helpers::{by_zoom::DistanceByZoom, location::FileLocation, source_tile_size::source_tile_size},
	operations::transform::TileTransform,
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Makes raster pixels outside a GeoJSON polygon transparent.
///
/// With `invert=true` the pixels inside it become transparent instead, which
/// cuts a hole into the map:
///
/// ```vpl
/// from_container filename="satellite.versatiles" | raster_mask geojson="city.geojson" invert=true
/// ```
///
/// The buffer always grows what stays visible, so inverted, a positive buffer
/// shrinks the hole and a negative one widens it. The blur band stays where it
/// is, its ramp reversed.
///
/// The mask is not reprojected: coordinates outside the WGS84 range are refused,
/// as is a `crs` member naming another projection. A mask written lat,lon is in
/// range and cannot be detected — it masks the wrong part of the world.
///
/// Overlapping polygons in the GeoJSON are merged first, so an area covered
/// twice stays inside.
///
/// The map continues across the 180° meridian, and so does the mask. Polygons
/// cut there, as most global datasets are, are no edge of it where they meet,
/// and a buffer or blur reaches across it.
///
/// `buffer` and `blur` are given in `unit`. `meters`, `km` and `miles` are
/// distances on the ground. Web Mercator stretches the map towards the poles,
/// so there such a distance covers more pixels than at the equator: twice as
/// many at 60°. `px` are pixels of the tiles, the same at every latitude and
/// every zoom level. A fade over the 8 pixels inside a coast is the same at
/// every zoom level, too:
///
/// ```vpl
/// from_container filename="satellite.versatiles" | raster_mask geojson="land.geojson" buffer=-4 blur=4 unit=px
/// ```
///
/// A distance on the ground looks different at every zoom level: a fade that
/// looks right at one is invisible or far too wide at another. So `buffer` and
/// `blur` take a list per zoom level as well as a single number, written as
/// `quality` in `raster_format`, where each `zoom:value` applies from that zoom
/// level upwards:
///
/// ```vpl
/// from_container filename="satellite.versatiles" | raster_mask geojson="land.geojson" buffer="0:-2,8:1.5,11:4" blur="0:2,8:1.5,11:4" unit=km
/// ```
///
/// Below the first zoom level of a list, the value is `0`. All zoom levels
/// share one copy of the geometry.
struct Args {
	/// Path or URL of a GeoJSON file holding a Polygon or MultiPolygon, in
	/// EPSG:4326 lon/lat degrees.
	#[vpl(accepts = "geojson, json")]
	geojson: FileLocation,
	/// How far to grow the mask, or shrink it if negative, in `unit`, also per zoom level. Defaults to `0`.
	#[vpl(default = "0")]
	buffer: Option<DistanceByZoom>,
	/// Width of the soft transition at the mask edge, in `unit`, also per zoom level. Defaults to `0`.
	#[vpl(default = "0")]
	blur: Option<DistanceByZoom>,
	/// Unit of `buffer` and `blur`: a distance on the ground, or pixels of the tiles. Defaults to `meters`.
	#[vpl(default = "meters")]
	unit: Option<MaskUnit>,
	/// Falloff curve across the `blur` band. Defaults to `linear`.
	#[vpl(default = "linear")]
	blur_function: Option<BlurFunction>,
	/// Whether to keep what lies outside the polygon instead of what lies inside. Defaults to `false`.
	#[vpl(default = "false")]
	invert: Option<bool>,
}

#[derive(Debug)]
struct Operation {
	/// One mask per zoom level, from 0 to `MAX_ZOOM_LEVEL`, each with the
	/// buffer and blur of its level. They share one copy of the geometry.
	masks: Vec<MaskGeometry>,
	/// The source pyramid clipped to the mask, so tiles entirely outside it are
	/// never requested. Computed in `build` because it needs the source's
	/// pyramid, which is async to obtain.
	tile_pyramid: TilePyramid,
	/// Whether the tiles hold heights, going by the tile schema of the source.
	elevation: bool,
}

impl Operation {
	#[context("Building raster_mask operation in VPL node {:?}", vpl_node.name)]
	async fn build_transform(
		vpl_node: VPLNode,
		source: &dyn TileSource,
		factory: &PipelineFactory,
	) -> Result<Operation> {
		let args = Args::from_vpl_node(&vpl_node)?;

		// Validate source format is raster
		let metadata = source.metadata().clone();
		if !matches!(
			metadata.tile_format(),
			TileFormat::AVIF | TileFormat::JPG | TileFormat::PNG | TileFormat::WEBP
		) {
			bail!(
				"raster_mask requires a raster tile source, but got format: {:?}",
				metadata.tile_format()
			);
		}

		// Parse blur function
		let blur_function = args.blur_function.unwrap_or_default();

		// A relative path is resolved against the VPL file.
		let geojson = args.geojson.read_all(factory).await?;

		// A pixel is a length in Web Mercator meters that halves with every
		// zoom level, and it depends on the size of the tiles.
		let unit = args.unit.unwrap_or_default();
		let tile_size = match unit.meters() {
			Some(_) => None,
			None => Some(source_tile_size(source).await?.context(
				"unit=px needs the tile size of the source, which it does not declare and which could not be measured on a tile",
			)?),
		};

		// The buffer and the blur of each zoom level, in the meters of the mask.
		let pixel = |level: u8, tile_size: u16| WORLD_SIZE / f64::from(1u32 << level) / f64::from(tile_size);
		let edges: Vec<(f64, f64)> = (0..=MAX_ZOOM_LEVEL)
			.map(|level| {
				// What one of the unit is in the meters of the mask: on the
				// ground, or in Web Mercator for pixels.
				let factor = match (unit.meters(), tile_size) {
					(Some(meters), _) => meters,
					(None, Some(size)) => pixel(level, size.size()),
					(None, None) => unreachable!("the tile size is known for pixels"),
				};
				let at = |value: Option<&DistanceByZoom>| value.and_then(|v| v.at(level)).unwrap_or(0.0) * factor;
				(at(args.buffer.as_ref()), at(args.blur.as_ref()))
			})
			.collect();

		// How far across the antimeridian the edge of the mask can still matter at
		// any zoom level, in Web Mercator meters: the buffer and the blur, on the
		// ground up to their scale at the edge of the map, and the pixel of
		// antialiasing. Where the tile size isn't known, it is taken as 256, the
		// smallest common one, which gives the widest pixel.
		let ground_scale = if unit.meters().is_some() {
			(WORLD_SIZE / 2.0 / EARTH_RADIUS).cosh()
		} else {
			1.0
		};
		let antialiasing_tile_size = tile_size.map_or(256, |size| size.size());
		let reach = (0..=MAX_ZOOM_LEVEL)
			.zip(&edges)
			.map(|(level, &(buffer, blur))| {
				(buffer.abs() + blur.max(0.0)) * ground_scale + pixel(level, antialiasing_tile_size)
			})
			.fold(0.0, f64::max);

		let polygons =
			read_mask_polygons(geojson.as_slice()).with_context(|| format!("reading the mask {}", args.geojson))?;
		let mask = MaskGeometry::from_mercator(
			wrapped_across_the_antimeridian(polygons, reach),
			0.0,
			0.0,
			blur_function,
		)?
		.inverted(args.invert.unwrap_or(false))
		.measured_on_ground(unit.meters().is_some());
		let masks: Vec<MaskGeometry> = edges
			.iter()
			.map(|&(buffer, blur)| mask.with_edge(buffer, blur))
			.collect();

		// Clip tile_pyramid to the ground the mask can still tint — the polygon plus the
		// reach of its buffer and blur at each level — so that tiles it cannot touch
		// are never requested from the source. Inverted, it reaches everywhere but
		// the polygon, and the tiles it covers are dropped as they come.
		let mut tile_pyramid = source.tile_pyramid().await?.as_ref().clone();
		for (level, mask) in (0..=MAX_ZOOM_LEVEL).zip(&masks) {
			if let Some(geo_bbox) = mask.geo_bbox() {
				let bbox = TileBBox::from_geo_bbox(level, &geo_bbox)?;
				tile_pyramid.level_mut(level).intersect_bbox(&bbox)?;
			}
		}

		let operation = Operation {
			masks,
			tile_pyramid,
			elevation: source
				.tilejson()
				.tile_schema
				.as_ref()
				.is_some_and(versatiles_core::TileSchema::is_elevation),
		};
		Ok(operation)
	}
}

impl TileTransform for Operation {
	const TAG: &'static str = "raster_mask";

	fn update_metadata(&self, metadata: &mut TileSourceMetadata) {
		metadata.set_tile_pyramid(self.tile_pyramid.clone());
	}

	fn run(&self, coord: &TileCoord, tile: Tile) -> Result<Option<Tile>> {
		let tile_bbox = coord.to_mercator_bbox();
		let mask = &self.masks[usize::from(coord.level)];

		match mask.classify_tile(tile_bbox) {
			TileClassification::FullyInside => Ok(Some(tile)),
			TileClassification::FullyOutside => Ok(None),
			TileClassification::Partial => {
				// Process using hierarchical subdivision for efficiency
				let format = tile.format();
				// The masked tile is a new tile. It keeps the quality the old
				// one carried, and heights are not encoded with loss by default:
				// this used to hand a lossless elevation tile on as one to be
				// encoded at the encoder's own quality.
				let quality = tile.format_quality().or(self.elevation.then_some(100));

				let image = tile.into_image()?;
				let (width, height) = (image.width(), image.height());
				let mut rgba = image.into_rgba8();

				// Compute alpha values using the hierarchical method (R-tree accelerated)
				let alpha_grid = mask.compute_alpha_grid(tile_bbox, width, height);

				for py in 0..height {
					for px in 0..width {
						let mask_alpha = alpha_grid[(py * width + px) as usize];
						let pixel = rgba.get_pixel_mut(px, py);
						// Multiply existing alpha with mask alpha
						#[expect(
							clippy::cast_possible_truncation,
							reason = "the product divided by 255 is back in 0..=255"
						)]
						{
							pixel[3] = ((u16::from(pixel[3]) * u16::from(mask_alpha)) / 255) as u8;
						}
					}
				}

				let mut tile = Tile::from_image(DynamicImage::ImageRgba8(rgba), format)?;
				tile.set_format_quality(quality);
				Ok(Some(tile))
			}
		}
	}
}

crate::operations::macros::define_transform_factory!("raster_mask", Args, Operation, requires: Raster, per_tile);

#[cfg(test)]
mod tests {
	use assert_fs::prelude::*;
	use versatiles_core::TileCoord;

	use super::*;
	use crate::{PipelineFactory, factory::OperationFactoryTrait};

	fn create_test_geojson() -> assert_fs::NamedTempFile {
		let file = assert_fs::NamedTempFile::new("test.geojson").unwrap();
		file
			.write_str(
				r#"{
				"type": "FeatureCollection",
				"features": [{
					"type": "Feature",
					"geometry": {
						"type": "Polygon",
						"coordinates": [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]]
					},
					"properties": {}
				}]
			}"#,
			)
			.unwrap();
		file
	}

	// ─────────────────────── reference tests ───────────────────────
	//
	// These pin the alpha grid itself, which nothing did before: the tests above
	// assert only that a tile came back, and pass just as happily if the mask
	// returns nothing at all.
	//
	// They exist so `compute_alpha_grid` can be rewritten — scanline filling,
	// clipping the edge set per tile, computing distances only near the boundary
	// (see #251) — and the pixels can be shown not to have moved.
	//
	// The expectations are rendered as text rather than stored as a blob so a
	// reviewer can see the shape, and a failure shows *where* it changed rather
	// than that a hash differs.

	/// A geometry built to break the things a scanline rewrite gets wrong:
	/// a notch so a row crosses the boundary four times instead of two, an
	/// interior ring, and a second detached polygon.
	fn reference_geojson() -> assert_fs::NamedTempFile {
		let file = assert_fs::NamedTempFile::new("reference.geojson").unwrap();
		file
			.write_str(
				r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"reference"},
				"geometry":{"type":"MultiPolygon","coordinates":[
				[[[2,2],[18,2],[18,18],[12,18],[12,9],[8,9],[8,18],[2,18],[2,2]],
				 [[5,5],[9,5],[9,7],[5,7],[5,5]]],
				[[[20,12],[24,12],[24,16],[20,16],[20,12]]]]}}]}"#,
			)
			.unwrap();
		file
	}

	/// One character per `step`×`step` block of the alpha grid, by mean value.
	fn render(alpha: &[u8], width: u32, step: usize) -> String {
		// No space in the ramp: trailing whitespace in a raw string is silently
		// eaten by editors and formatters, which would corrupt the expectations.
		const RAMP: &[u8] = b".:-=+*#%@";
		let width = width as usize;
		let height = alpha.len() / width;
		let mut out = String::new();
		for by in (0..height).step_by(step) {
			for bx in (0..width).step_by(step) {
				let mut sum = 0usize;
				let mut n = 0usize;
				for y in by..(by + step).min(height) {
					for x in bx..(bx + step).min(width) {
						sum += alpha[y * width + x] as usize;
						n += 1;
					}
				}
				let mean = sum / n.max(1);
				out.push(RAMP[mean * (RAMP.len() - 1) / 255] as char);
			}
			out.push('\n');
		}
		out
	}

	/// Counts that a coarse rendering cannot see: how many pixels are fully
	/// transparent, fully opaque, and somewhere in between.
	// clippy suggests the `bytecount` crate; a whole dependency to count 65k
	// bytes once per test is not a trade worth making.
	#[expect(
		clippy::naive_bytecount,
		reason = "counts two different byte values; adding a bytecount dependency is not worth it"
	)]
	fn tally(alpha: &[u8]) -> (usize, usize, usize) {
		let clear = alpha.iter().filter(|&&a| a == 0).count();
		let solid = alpha.iter().filter(|&&a| a == 255).count();
		(clear, solid, alpha.len() - clear - solid)
	}

	fn reference_mask(buffer: f64, blur: f64) -> MaskGeometry {
		let file = reference_geojson();
		MaskGeometry::from_geojson(
			&std::fs::read(file.path()).unwrap(),
			buffer,
			blur,
			BlurFunction::default(),
		)
		.unwrap()
	}

	#[test]
	fn the_reference_shape_is_unchanged() {
		// The whole geometry in one tile: the notch as a gap between two arms
		// (rows 3-9), the island on the right (rows 4-7), the interior ring
		// (rows 11-12), the southern edge (row 14).
		let mask = reference_mask(0.0, 0.0);
		let coord = TileCoord::new(4, 8, 7).unwrap();
		let alpha = mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);

		assert_eq!(
			render(&alpha, 256, 16),
			concat!(
				"................\n",
				"................\n",
				"................\n",
				".+%%%*..=%%%#...\n",
				".+@@@*..=@@@#.=+\n",
				".+@@@*..=@@@#.#@\n",
				".+@@@*..=@@@#.#@\n",
				".+@@@*..=@@@#.-=\n",
				".+@@@*..=@@@#...\n",
				".+@@@#==*@@@#...\n",
				".+@%%%%@@@@@#...\n",
				".+@+..+@@@@@#...\n",
				".+@#++#@@@@@#...\n",
				".+@@@@@@@@@@#...\n",
				".-++++++++++=...\n",
				"................\n",
			)
		);
		// The rendering averages 16x16 blocks, so it cannot see a handful of
		// changed pixels along an edge. These counts can.
		assert_eq!(tally(&alpha), (35259, 27914, 2363), "(clear, solid, partial)");
	}

	#[test]
	fn a_tile_well_inside_is_fully_opaque() {
		let mask = reference_mask(0.0, 0.0);
		let coord = TileCoord::from_geo(15.0, 15.0, 8).unwrap();
		let alpha = mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
		assert_eq!(tally(&alpha), (0, 65536, 0));
	}

	#[test]
	fn a_tile_inside_the_interior_ring_is_fully_transparent() {
		// The case a scanline fill gets wrong by counting the hole's edges as
		// entries rather than exits.
		let mask = reference_mask(0.0, 0.0);
		let coord = TileCoord::from_geo(7.0, 6.0, 9).unwrap();
		let alpha = mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
		assert_eq!(tally(&alpha), (65536, 0, 0));
	}

	#[test]
	fn a_tile_beyond_the_mask_is_fully_transparent() {
		let mask = reference_mask(0.0, 0.0);
		let coord = TileCoord::from_geo(30.0, 30.0, 6).unwrap();
		let alpha = mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
		assert_eq!(tally(&alpha), (65536, 0, 0));
	}

	#[test]
	fn blur_widens_the_transition_band() {
		let coord = TileCoord::new(4, 8, 7).unwrap();
		let sharp = reference_mask(0.0, 0.0).compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
		let blurred = reference_mask(0.0, 60_000.0).compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);

		// Without blur the only partial pixels are the one-pixel antialiasing
		// band; with it, the transition is many pixels wide.
		assert_eq!(tally(&sharp).2, 2363);
		assert_eq!(tally(&blurred).2, 14336);
	}

	#[test]
	fn a_positive_buffer_grows_the_covered_area() {
		let coord = TileCoord::new(4, 8, 7).unwrap();
		let plain = reference_mask(0.0, 0.0).compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
		let grown = reference_mask(80_000.0, 0.0).compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);

		let (plain_clear, plain_solid, _) = tally(&plain);
		let (grown_clear, grown_solid, _) = tally(&grown);
		assert!(grown_solid > plain_solid, "{grown_solid} should exceed {plain_solid}");
		assert!(grown_clear < plain_clear, "{grown_clear} should be under {plain_clear}");
	}

	/// Inverting swaps opaque and transparent, the blur band included.
	#[test]
	fn inverting_gives_the_complement() {
		let coord = TileCoord::new(4, 8, 7).unwrap();
		for blur in [0.0, 60_000.0] {
			let plain = reference_mask(0.0, blur).compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
			let inverted = reference_mask(0.0, blur)
				.inverted(true)
				.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256);
			let (clear, solid, partial) = tally(&plain);
			assert_eq!(tally(&inverted), (solid, clear, partial), "blur={blur}");
			for (i, (a, b)) in plain.iter().zip(&inverted).enumerate() {
				assert!(
					(i32::from(*a) + i32::from(*b) - 255).abs() <= 1,
					"pixel {i}: {a} + {b}, blur={blur}"
				);
			}
		}
	}

	/// The buffer grows what is kept, inverted too, so there it shrinks the hole.
	#[test]
	fn a_positive_buffer_shrinks_the_inverted_hole() {
		let coord = TileCoord::new(4, 8, 7).unwrap();
		let alpha = |buffer: f64| {
			let mask = reference_mask(buffer, 0.0).inverted(true);
			tally(&mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256))
		};
		let (plain_clear, plain_solid, _) = alpha(0.0);
		let (grown_clear, grown_solid, _) = alpha(80_000.0);
		let (shrunk_clear, shrunk_solid, _) = alpha(-80_000.0);
		assert!(
			grown_solid > plain_solid && grown_clear < plain_clear,
			"{grown_solid} {grown_clear}"
		);
		assert!(
			shrunk_solid < plain_solid && shrunk_clear > plain_clear,
			"{shrunk_solid} {shrunk_clear}"
		);
	}

	#[test]
	fn an_inverted_mask_keeps_the_world_and_drops_the_inside() {
		let mask = reference_mask(0.0, 0.0).inverted(true);
		let classify = |lon: f64, lat: f64, z: u8| {
			let coord = TileCoord::from_geo(lon, lat, z).unwrap();
			mask.classify_tile(coord.to_mercator_bbox())
		};
		assert_eq!(classify(-120.0, 40.0, 6), TileClassification::FullyInside, "far away");
		assert_eq!(
			classify(7.0, 6.0, 9),
			TileClassification::FullyInside,
			"in the interior ring"
		);
		assert_eq!(classify(15.0, 15.0, 8), TileClassification::FullyOutside, "well inside");
		assert!(mask.geo_bbox().is_none(), "nothing to clip the pyramid to");
	}

	/// A mask from the polygons given as GeoJSON `coordinates`, one feature each.
	fn mask_of(polygons: &[&str], blur: f64) -> MaskGeometry {
		let features = polygons
			.iter()
			.map(|c| {
				format!(r#"{{"type":"Feature","properties":{{}},"geometry":{{"type":"Polygon","coordinates":{c}}}}}"#)
			})
			.collect::<Vec<_>>()
			.join(",");
		let geojson = format!(r#"{{"type":"FeatureCollection","features":[{features}]}}"#);
		MaskGeometry::from_geojson(geojson.as_bytes(), 0.0, blur, BlurFunction::default()).unwrap()
	}

	/// The tally of the z8 tile at `lon`, `lat`.
	fn tally_at(mask: &MaskGeometry, lon: f64, lat: f64) -> (usize, usize, usize) {
		let coord = TileCoord::from_geo(lon, lat, 8).unwrap();
		tally(&mask.compute_alpha_grid(coord.to_mercator_bbox(), 256, 256))
	}

	/// Two squares, 0°–10° and 5°–15°, overlapping from 5° to 10°.
	const OVERLAPPING_SQUARES: [&str; 2] = [
		"[[[0,0],[10,0],[10,10],[0,10],[0,0]]]",
		"[[[5,5],[15,5],[15,15],[5,15],[5,5]]]",
	];

	#[test]
	fn overlapping_polygons_cover_their_overlap() {
		let mask = mask_of(&OVERLAPPING_SQUARES, 0.0);
		assert_eq!(tally_at(&mask, 2.5, 2.5), (0, 65536, 0), "first square only");
		assert_eq!(tally_at(&mask, 7.5, 7.5), (0, 65536, 0), "both squares");
		assert_eq!(tally_at(&mask, 12.5, 12.5), (0, 65536, 0), "second square only");
		assert_eq!(tally_at(&mask, 18.0, 18.0), (65536, 0, 0), "neither");
	}

	#[test]
	fn blur_leaves_no_seam_where_overlapping_polygons_meet() {
		// Each tile is covered by one square only and lies within the blur of an
		// edge of the other square that is inside the first, but more than the
		// blur away from the edge of both together.
		let mask = mask_of(&OVERLAPPING_SQUARES, 150_000.0);
		assert_eq!(tally_at(&mask, 7.5, 11.5), (0, 65536, 0), "above the first square");
		assert_eq!(tally_at(&mask, 3.5, 7.5), (0, 65536, 0), "left of the second square");
	}

	#[test]
	fn a_hole_wound_like_its_exterior_stays_a_hole() {
		// Both rings counterclockwise, against RFC 7946.
		let mask = mask_of(
			&["[[[0,0],[10,0],[10,10],[0,10],[0,0]],[[4,4],[6,4],[6,6],[4,6],[4,4]]]"],
			0.0,
		);
		assert_eq!(tally_at(&mask, 5.0, 5.0), (65536, 0, 0), "the hole");
		assert_eq!(tally_at(&mask, 2.5, 2.5), (0, 65536, 0), "around the hole");
	}

	#[test]
	fn an_island_in_a_lake_stays_opaque() {
		let mask = mask_of(
			&[
				"[[[0,0],[20,0],[20,20],[0,20],[0,0]],[[5,5],[5,15],[15,15],[15,5],[5,5]]]",
				"[[[8,8],[12,8],[12,12],[8,12],[8,8]]]",
			],
			0.0,
		);
		assert_eq!(tally_at(&mask, 10.0, 10.0), (0, 65536, 0), "the island");
		assert_eq!(tally_at(&mask, 6.5, 6.5), (65536, 0, 0), "the lake");
		assert_eq!(tally_at(&mask, 2.5, 2.5), (0, 65536, 0), "the land around the lake");
	}

	#[test]
	fn test_factory_tag_name() {
		let factory = Factory {};
		assert_eq!(factory.tag_name(), "raster_mask");
	}

	#[test]
	fn test_factory_docs() {
		let factory = Factory {};
		let docs = factory.docs();
		assert!(docs.contains("geojson"));
		assert!(docs.contains("buffer"));
		assert!(docs.contains("blur"));
	}

	#[tokio::test]
	async fn test_raster_mask_basic() -> Result<()> {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_debug format=png | raster_mask geojson='{geojson_path}'"))
			.await?;

		// Get a tile that should be affected
		let coord = TileCoord::new(2, 2, 1)?;
		let stream = op.tile_stream(coord.to_tile_bbox()).await?;
		let tiles: Vec<_> = stream.to_vec().await;

		// Should have tiles (some may be filtered if outside mask)
		// The exact count depends on the mask geometry
		assert!(tiles.len() <= 1);

		Ok(())
	}

	#[tokio::test]
	async fn the_mask_can_come_from_a_url() -> Result<()> {
		let geojson = std::fs::read(create_test_geojson().path())?;
		let base = crate::helpers::test_server::serve_files(vec![("/mask.geojson", geojson)]).await;
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_debug format=png | raster_mask geojson=\"{base}/mask.geojson\""
			))
			.await?;

		// The mask covers 0–10° lon/lat, so the pyramid is clipped to it.
		let pyramid = op.tile_pyramid().await?;
		let level = pyramid.level_bbox(4);
		assert!(level.count_tiles() < 4, "got {level:?}");
		Ok(())
	}

	#[tokio::test]
	async fn test_raster_mask_with_buffer() -> Result<()> {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=png | raster_mask geojson='{geojson_path}' buffer=1000"
			))
			.await?;

		let coord = TileCoord::new(2, 2, 1)?;
		let stream = op.tile_stream(coord.to_tile_bbox()).await?;
		let _tiles: Vec<_> = stream.to_vec().await;

		Ok(())
	}

	#[tokio::test]
	async fn test_raster_mask_with_blur() -> Result<()> {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=png | raster_mask geojson='{geojson_path}' blur=500 blur_function=cosine"
			))
			.await?;

		let coord = TileCoord::new(2, 2, 1)?;
		let stream = op.tile_stream(coord.to_tile_bbox()).await?;
		let _tiles: Vec<_> = stream.to_vec().await;

		Ok(())
	}

	/// End to end: a tile that lies outside the polygon but inside the blur ramp has to
	/// come out of the pipeline, translucent.
	///
	/// Two separate shortcuts used to delete such tiles — the pyramid was clipped to the
	/// bare polygon bounds, and `classify_tile` called anything outside the polygon
	/// `FullyOutside` — and both leave the same artefact: tile-sized rectangles of full
	/// transparency stepping along the mask edge instead of a smooth falloff.
	#[tokio::test]
	async fn a_tile_in_the_blur_band_comes_out_translucent() -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=png | raster_mask geojson='{geojson_path}' blur=300000"
			))
			.await?;

		// ~1.5° east of the square's edge: outside it, but well inside a 300 km ramp.
		let coord = TileCoord::from_geo(11.5, 5.0, 8)?;
		let tiles: Vec<_> = op.tile_stream(coord.to_tile_bbox()).await?.to_vec().await;
		assert_eq!(tiles.len(), 1, "a tile in the blur band must not be dropped");

		let alpha_max = tiles
			.into_iter()
			.next()
			.unwrap()
			.1
			.into_image()?
			.into_rgba8()
			.pixels()
			.map(|p| p.0[3])
			.max()
			.unwrap();
		assert!(
			alpha_max > 0 && alpha_max < 255,
			"expected a translucent tile, got {alpha_max}"
		);

		Ok(())
	}

	/// A tile the mask cuts through is a new tile. For elevation tiles it has
	/// to be encoded without loss; it used to get the encoder's own quality.
	#[rstest::rstest]
	#[case("meta_update schema=\"dem/mapbox\" | ", Some(100))]
	#[case("", None)]
	#[tokio::test]
	async fn a_masked_elevation_tile_is_encoded_without_loss(
		#[case] schema: &str,
		#[case] expected_quality: Option<u8>,
	) -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let geojson_path = geojson_file.path().display();
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=webp | {schema}raster_mask geojson='{geojson_path}'"
			))
			.await?;

		// At level 4 a tile is 22.5° wide: the one east of the meridian holds
		// the square and a lot more, so the mask cuts through it.
		let bbox = versatiles_core::TileBBox::new_full(4)?;
		let tiles = op.tile_stream(bbox).await?.to_vec().await;
		let cut: Vec<_> = tiles.iter().filter(|(_, tile)| !tile.has_blob()).collect();
		assert!(!cut.is_empty(), "the mask should cut through a tile");
		for (coord, tile) in cut {
			assert_eq!(tile.format_quality(), expected_quality, "{coord:?}");
		}
		Ok(())
	}

	/// End to end: inverted, the pyramid is the source's, the tiles inside the
	/// polygon are gone and the ones far away come through untouched.
	#[tokio::test]
	async fn an_inverted_mask_cuts_a_hole() -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let geojson_path = geojson_file.path().display();
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_debug format=png | raster_mask geojson='{geojson_path}' invert=true"
			))
			.await?;
		assert_eq!(op.tile_pyramid().await?.level_bbox(6).count_tiles(), 4096);

		let inside = TileCoord::from_geo(5.0, 5.0, 7)?;
		let tiles = op.tile_stream(inside.to_tile_bbox()).await?.to_vec().await;
		assert_eq!(tiles.len(), 0, "a tile inside the polygon is dropped");

		let far = TileCoord::from_geo(-100.0, 40.0, 6)?;
		let pixels = |tiles: Vec<(TileCoord, Tile)>| -> Result<Vec<u8>> {
			assert_eq!(tiles.len(), 1);
			Ok(tiles
				.into_iter()
				.next()
				.unwrap()
				.1
				.into_image()?
				.into_rgba8()
				.into_raw())
		};
		let masked = pixels(op.tile_stream(far.to_tile_bbox()).await?.to_vec().await)?;
		let source = PipelineFactory::new_dummy()
			.operation_from_vpl("from_debug format=png")
			.await?;
		let original = pixels(source.tile_stream(far.to_tile_bbox()).await?.to_vec().await)?;
		assert!(masked == original, "a tile far away comes through untouched");
		Ok(())
	}

	/// The pixels of the tile at `coord`, or `None` if the pipeline drops it.
	async fn pixels_at(vpl: &str, coord: TileCoord) -> Result<Option<Vec<u8>>> {
		let op = PipelineFactory::new_dummy().operation_from_vpl(vpl).await?;
		let tiles = op.tile_stream(coord.to_tile_bbox()).await?.to_vec().await;
		tiles
			.into_iter()
			.next()
			.map(|(_, tile)| Ok(tile.into_image()?.into_rgba8().into_raw()))
			.transpose()
	}

	/// The issue's "done when" (#352): one mask with values per zoom level
	/// gives the tiles of one mask per zoom range, each with plain numbers.
	#[tokio::test]
	async fn values_per_zoom_give_the_tiles_of_one_mask_per_zoom_range() -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let path = geojson_file.path().display();
		let source = "from_debug format=png | raster_mask";
		let per_zoom = format!("{source} geojson='{path}' buffer=\"0:-100000,6:200000\" blur=\"0:150000,6:50000\"");
		let low = format!("{source} geojson='{path}' buffer=-100000 blur=150000");
		let high = format!("{source} geojson='{path}' buffer=200000 blur=50000");

		// On the eastern edge of the square, and beyond it, at both ranges.
		let mut compared = 0;
		for level in [4, 5, 6, 8] {
			for lon in [9.5, 10.5, 12.0] {
				let coord = TileCoord::from_geo(lon, 5.0, level)?;
				let expected = if level < 6 { &low } else { &high };
				let tile = pixels_at(&per_zoom, coord).await?;
				assert!(tile == pixels_at(expected, coord).await?, "{coord:?}");
				compared += usize::from(tile.is_some());
			}
		}
		assert!(compared >= 8, "too few tiles came out to compare: {compared}");
		Ok(())
	}

	/// The pyramid is clipped at each level to the reach of that level's
	/// buffer and blur.
	#[tokio::test]
	async fn the_pyramid_is_clipped_per_zoom_level() -> Result<()> {
		let geojson_file = create_test_geojson();
		let path = geojson_file.path().display();
		let pyramid = |buffer: &str| {
			let vpl = format!("from_debug format=png | raster_mask geojson='{path}' buffer={buffer}");
			async move {
				let op = PipelineFactory::new_dummy().operation_from_vpl(&vpl).await?;
				anyhow::Ok(op.tile_pyramid().await?.as_ref().clone())
			}
		};
		let per_zoom = pyramid("\"0:0,7:2000000\"").await?;
		let narrow = pyramid("0").await?;
		let wide = pyramid("2000000").await?;
		for level in 0..=10 {
			let expected = if level < 7 { &narrow } else { &wide };
			assert_eq!(per_zoom.level_bbox(level), expected.level_bbox(level), "level {level}");
		}
		assert_ne!(
			narrow.level_bbox(8),
			wide.level_bbox(8),
			"the buffers should reach differently far"
		);
		Ok(())
	}

	#[rstest::rstest]
	#[case("blur=2 unit=km", "blur=2000")]
	#[case("blur=1 unit=miles", "blur=1609.344")]
	#[case(
		"buffer=-3 blur=\"0:1,6:2\" unit=km",
		"buffer=-3000 blur=\"0:1000,6:2000\" unit=meters"
	)]
	#[tokio::test]
	async fn km_and_miles_are_meters_on_the_ground(#[case] given: &str, #[case] meters: &str) -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let path = geojson_file.path().display();
		let vpl = |args: &str| format!("from_debug format=png | raster_mask geojson='{path}' {args}");
		for level in [5, 7] {
			let coord = TileCoord::from_geo(10.0, 5.0, level)?;
			let tile = pixels_at(&vpl(given), coord).await?;
			assert!(tile.is_some(), "{coord:?}");
			assert!(tile == pixels_at(&vpl(meters), coord).await?, "{coord:?}");
		}
		Ok(())
	}

	/// With `unit=px`, a blur is the same number of pixels at every zoom level:
	/// the ramp across the square's eastern edge is `2 × blur` pixels wide.
	#[tokio::test]
	async fn pixels_are_the_same_at_every_zoom_level() -> Result<()> {
		let geojson_file = create_test_geojson(); // a square spanning lon/lat 0..10
		let path = geojson_file.path().display();
		// An opaque source, so that every translucent pixel is the mask's.
		let vpl = format!("from_color color=FF0000 format=png | raster_mask geojson='{path}' blur=8 unit=px");
		for level in [7, 9, 12] {
			let coord = TileCoord::from_geo(10.0, 5.0, level)?;
			let op = PipelineFactory::new_dummy().operation_from_vpl(&vpl).await?;
			let tiles = op.tile_stream(coord.to_tile_bbox()).await?.to_vec().await;
			let image = tiles.into_iter().next().expect("a tile").1.into_image()?.into_rgba8();
			let partial = image.pixels().filter(|p| p.0[3] > 0 && p.0[3] < 255).count();
			let per_row = partial as f64 / f64::from(image.height());
			assert!(
				(14.0..=17.0).contains(&per_row),
				"level {level}: {per_row} partial pixels per row"
			);
		}
		Ok(())
	}

	/// A GeoJSON file with one polygon per `[west, south, east, north]`.
	fn rectangles(boxes: &[[f64; 4]]) -> assert_fs::NamedTempFile {
		let polygons: Vec<String> = boxes
			.iter()
			.map(|[w, s, e, n]| format!("[[[{w},{s}],[{e},{s}],[{e},{n}],[{w},{n}],[{w},{s}]]]"))
			.collect();
		let file = assert_fs::NamedTempFile::new("rectangles.geojson").unwrap();
		file
			.write_str(&format!(
				r#"{{"type": "MultiPolygon", "coordinates": [{}]}}"#,
				polygons.join(",")
			))
			.unwrap();
		file
	}

	/// The alpha of every pixel of the tile at `lon`, `lat` and `level`, masked
	/// by `mask` with `args` from an opaque source, row by row; `None` if the
	/// tile is dropped.
	async fn alpha_at(
		mask: &assert_fs::NamedTempFile,
		args: &str,
		lon: f64,
		lat: f64,
		level: u8,
	) -> Result<Option<Vec<u8>>> {
		let vpl = format!(
			"from_color color=FF0000 format=png | raster_mask geojson='{}' {args}",
			mask.path().display()
		);
		let pixels = pixels_at(&vpl, TileCoord::from_geo(lon, lat, level)?).await?;
		Ok(pixels.map(|rgba| rgba.as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect()))
	}

	/// Land cut at ±180°, as OSM's is, continues across the meridian: it is no
	/// edge, with or without a buffer or blur, and not even the pixel of
	/// antialiasing fades it (#355).
	#[rstest::rstest]
	#[case::no_blur("")]
	#[case::blur_in_pixels("blur=8 unit=px")]
	#[case::blur_in_meters("blur=100000")]
	#[case::negative_buffer("buffer=-4 blur=4 unit=px")]
	#[tokio::test]
	async fn rectangles_that_meet_at_the_antimeridian_leave_no_seam(#[case] args: &str) -> Result<()> {
		let mask = rectangles(&[[150.0, -40.0, 180.0, 40.0], [-180.0, -40.0, -150.0, 40.0]]);
		for level in [4, 9] {
			for lon in [179.99, -179.99] {
				let alpha = alpha_at(&mask, args, lon, 10.0, level).await?.expect("a tile");
				let width = alpha.len().isqrt();
				let lowest = alpha
					.iter()
					.enumerate()
					.min_by_key(|(_, a)| **a)
					.map(|(i, a)| (i % width, i / width, *a));
				assert!(
					alpha.iter().all(|&a| a == 255),
					"{args}: level {level}, {lon}°, width {width}, lowest (col, row, alpha) {lowest:?}"
				);
			}
		}
		Ok(())
	}

	/// A rectangle that ends at 180°, with nothing on the other side, still
	/// fades out there, and the outer half of its fade continues on the other
	/// side, where it used to be cut off.
	#[tokio::test]
	async fn a_rectangle_that_ends_at_the_antimeridian_fades_out_across_it() -> Result<()> {
		let mask = rectangles(&[[150.0, -40.0, 180.0, 40.0]]);
		let args = "blur=8 unit=px";
		let east = alpha_at(&mask, args, 179.99, 10.0, 4).await?.expect("a tile");
		let west = alpha_at(&mask, args, -179.99, 10.0, 4).await?.expect("a tile");
		let width = east.len().isqrt();
		let row = width * width / 2;
		// Half a pixel inside and half a pixel outside of the edge at 180°.
		assert!(
			(120..=150).contains(&east[row + width - 1]),
			"{}",
			east[row + width - 1]
		);
		assert!((105..=135).contains(&west[row]), "{}", west[row]);
		assert!(west[row] < east[row + width - 1] && west[row + 4] < west[row]);
		assert_eq!(west[row + 12], 0, "the fade ends 8 pixels past the edge");
		Ok(())
	}

	#[tokio::test]
	async fn a_bad_list_is_refused() {
		let geojson_file = create_test_geojson();
		let path = geojson_file.path().display();
		for value in ["\"0:abc\"", "\"40:5\"", "NaN"] {
			let vpl = format!("from_debug format=png | raster_mask geojson='{path}' blur={value}");
			let result = PipelineFactory::new_dummy().operation_from_vpl(&vpl).await;
			assert!(result.is_err(), "{value}");
		}
	}

	#[tokio::test]
	async fn test_raster_mask_invalid_format() {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		// MVT is vector, not raster
		let result = factory
			.operation_from_vpl(&format!("from_debug format=mvt | raster_mask geojson='{geojson_path}'"))
			.await;

		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_source_type() -> Result<()> {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_debug format=png | raster_mask geojson='{geojson_path}'"))
			.await?;

		let source_type = op.source_type();
		assert!(source_type.to_string().contains("raster_mask"));

		Ok(())
	}

	#[tokio::test]
	async fn test_metadata_passthrough() -> Result<()> {
		let geojson_file = create_test_geojson();
		let geojson_path = geojson_file.path().display();

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_debug format=png | raster_mask geojson='{geojson_path}'"))
			.await?;

		// Metadata should be passed through from source
		let metadata = op.metadata();
		assert_eq!(*metadata.tile_format(), TileFormat::PNG);

		Ok(())
	}
}
