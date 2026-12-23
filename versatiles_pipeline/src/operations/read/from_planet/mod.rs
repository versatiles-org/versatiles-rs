//! # Invented planet generator
//!
//! Computes DEM or colour tiles of a planet that does not exist. No tile is stored and
//! none needs another: every pixel is a function of the seed, its position on
//! the sphere and the size of a pixel there. That gives the same height on
//! both sides of a tile edge, so there are no seams.

mod biomes;
mod colors;
mod geology;
mod landforms;
mod noise;
mod surface;
mod terrain;
mod trees;

use std::{f64::consts::PI, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use imageproc::image::RgbImage;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, Traversal};
use versatiles_core::{
	TileBBox, TileCompression, TileCoord, TileFormat, TileJSON, TilePyramid, TileSchema, TileSize, TileStream,
};
use versatiles_image::DynamicImage;

use self::{
	landforms::Landforms,
	surface::Ground,
	terrain::{Landform, PLANET_RADIUS, Terrain},
};
use crate::{
	PipelineFactory,
	operations::dem::encoding::{DemEncoding, encode_elevation, to_tile_schema},
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Generates elevation or satellite-like tiles of an invented, Earth-sized planet.
///
/// The planet has continents, a sea floor, mountain ranges and hills, computed
/// from fractal noise when a tile is requested. It needs no data and covers the
/// whole world at every zoom level. The same `seed` always gives the same planet
/// within a version of VersaTiles; a new version may change it.
///
/// By default, the tiles contain heights, for terrain or for the `dem_*`
/// operations:
///
/// ```vpl
/// from_planet seed=42 | dem_hillshade ramp=default
/// ```
///
/// With `output=rgb`, they show the same planet from above, sunlit from the
/// north-west. Its colours follow from a climate: it is colder towards the poles
/// and higher up, wet at the equator, dry around 30°, inside of continents and
/// behind mountains. Temperature and moisture decide what grows, from tundra and
/// taiga over savanna and dunes to rainforest. Where it is steep or bare, the rock
/// shows, such as red sandstone or dark basalt.
///
/// ```vpl
/// from_planet seed=42 output=rgb
/// ```
///
/// Every zoom level can be generated, so set the highest one when converting to
/// a file, for example with `filter level_max=6`.
///
/// Gullies run down the slopes, but no water is simulated, so there are no
/// rivers, and valleys may end in a hollow.
struct Args {
	/// Number that selects the planet. Defaults to `0`.
	#[vpl(default = "0")]
	seed: Option<u32>,
	/// What the tiles show, heights or colours. Defaults to `dem`.
	#[vpl(default = "dem")]
	output: Option<PlanetOutput>,
	/// How elevation is packed into the RGB channels, for `output=dem`. Defaults to `mapbox`.
	#[vpl(default = "mapbox")]
	encoding: Option<DemEncoding>,
	/// Tile size in pixels. Defaults to `512`.
	#[vpl(default = "512")]
	tile_size: Option<TileSize>,
}

/// Where the pixels of a tile are on the sphere. Pixel positions are measured
/// from the upper left corner of the tile and may lie outside of it.
#[derive(Clone, Copy, Debug)]
struct Projection {
	/// Position of the tile's corner on the map, in pixels.
	corner: (f64, f64),
	radians_per_pixel: f64,
}

/// A row of pixels: sine and cosine of its latitude, and the size of a pixel
/// there in planet radii.
#[derive(Clone, Copy, Debug)]
struct Latitude {
	sin: f64,
	cos: f64,
	pixel: f64,
}

impl Projection {
	fn new(coord: &TileCoord, tile_size: u32) -> Self {
		let size = f64::from(tile_size);
		Self {
			corner: (f64::from(coord.x) * size, f64::from(coord.y) * size),
			radians_per_pixel: 2.0 * PI / (size * f64::from(coord.level).exp2()),
		}
	}

	fn longitude(&self, x: f64) -> f64 {
		(self.corner.0 + x) * self.radians_per_pixel - PI
	}

	fn latitude(&self, y: f64) -> Latitude {
		let mercator_y = PI - (self.corner.1 + y) * self.radians_per_pixel;
		let cos = 1.0 / mercator_y.cosh();
		Latitude {
			sin: mercator_y.tanh(),
			cos,
			pixel: self.radians_per_pixel * cos,
		}
	}
}

/// What the pixels of a tile show, as VPL names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanetOutput {
	Dem,
	Rgb,
}

impl PlanetOutput {
	/// The accepted VPL spellings. Kept in step with [`TryFrom<&str>`] by
	/// `output_variants_match_try_from`.
	fn variants() -> &'static [&'static str] {
		&["dem", "rgb"]
	}
}

impl TryFrom<&str> for PlanetOutput {
	type Error = anyhow::Error;

	fn try_from(value: &str) -> Result<Self> {
		match value {
			"dem" => Ok(PlanetOutput::Dem),
			"rgb" => Ok(PlanetOutput::Rgb),
			other => bail!(
				"Unknown output '{other}'; expected one of {}",
				PlanetOutput::variants().join(", ")
			),
		}
	}
}

/// How to turn the terrain into pixels.
#[derive(Clone, Copy, Debug)]
enum Style {
	Heights(DemEncoding),
	Colors,
}

/// What it takes to draw a tile.
#[derive(Clone, Copy, Debug)]
struct Renderer {
	terrain: Terrain,
	style: Style,
	tile_size: u32,
}

/// The terrain at the pixels of a tile, row by row.
struct Relief {
	/// Heights in meters.
	heights: Vec<f64>,
	/// The large forms, without the details that are in the heights.
	landforms: Vec<Landform>,
}

impl Renderer {
	/// The terrain of a tile and of the `border` pixels around it, 0 or 1.
	fn relief(&self, projection: &Projection, border: u8) -> Relief {
		let pixels = -i32::from(border)..self.tile_size.cast_signed() + i32::from(border);
		let landforms = Landforms::new(&self.terrain, projection, self.tile_size);
		let columns: Vec<(f64, f64)> = pixels
			.clone()
			.map(|px| projection.longitude(f64::from(px) + 0.5).sin_cos())
			.collect();

		let mut relief = Relief {
			heights: Vec::with_capacity(columns.len() * columns.len()),
			landforms: Vec::with_capacity(columns.len() * columns.len()),
		};
		for py in pixels.clone() {
			let latitude = projection.latitude(f64::from(py) + 0.5);
			let Latitude { sin, cos, pixel } = latitude;
			let row = landforms.row(py, pixels.clone());
			for (&(sin_lon, cos_lon), (landform, right, down)) in columns.iter().zip(row) {
				let (east, north) = (right / pixel, -down / pixel);
				let slope = [
					-sin_lon * east - sin * cos_lon * north,
					cos_lon * east - sin * sin_lon * north,
					cos * north,
				];
				let position = [cos * cos_lon, cos * sin_lon, sin];
				relief
					.heights
					.push(self.terrain.elevation(position, pixel, landform, slope));
				relief.landforms.push(landform);
			}
		}
		relief
	}

	/// The colours of a tile, row by row.
	fn colors(&self, projection: &Projection) -> Vec<u8> {
		let size = self.tile_size as usize;
		// The slope of a pixel at the edge needs the height beyond the edge.
		let Relief { heights, landforms } = self.relief(projection, 1);
		let width = size + 2;
		let columns: Vec<(f64, f64)> = (0..size)
			.map(|px| projection.longitude(px as f64 + 0.5).sin_cos())
			.collect();

		let mut colors = Vec::with_capacity(size * size * 3);
		for py in 0..size {
			let Latitude { sin, cos, pixel } = projection.latitude(py as f64 + 0.5);
			let pixel_meters = pixel * PLANET_RADIUS;
			for (px, (sin_lon, cos_lon)) in columns.iter().enumerate() {
				let index = (py + 1) * width + px + 1;
				colors.extend(surface::color(
					self.terrain.seed,
					&Ground {
						position: [cos * cos_lon, cos * sin_lon, sin],
						pixel,
						pixel_meters,
						height: heights[index],
						landform: landforms[index],
						slope: (
							(heights[index + 1] - heights[index - 1]) / (2.0 * pixel_meters),
							(heights[index - width] - heights[index + width]) / (2.0 * pixel_meters),
						),
					},
				));
			}
		}
		colors
	}

	fn tile(&self, coord: &TileCoord) -> Result<Tile> {
		let projection = Projection::new(coord, self.tile_size);
		let pixels = match self.style {
			Style::Heights(encoding) => self
				.relief(&projection, 0)
				.heights
				.into_iter()
				.flat_map(|meters| encode_elevation(meters, encoding))
				.collect(),
			Style::Colors => self.colors(&projection),
		};
		let image = RgbImage::from_raw(self.tile_size, self.tile_size, pixels)
			.context("the pixels of a planet tile do not fill it")?;
		let mut tile = Tile::from_image(DynamicImage::ImageRgb8(image), TileFormat::PNG)?;
		if let Style::Heights(_) = self.style {
			// Marked lossless, so that a `raster_format format=webp` behind this
			// operation keeps the heights intact.
			tile.set_format_quality(Some(100));
		}
		Ok(tile)
	}
}

#[derive(Debug)]
struct Operation {
	renderer: Renderer,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
}

impl Operation {
	fn from_vpl_node(vpl_node: &VPLNode) -> Result<Self> {
		let args = Args::from_vpl_node(vpl_node)?;
		let (style, tile_schema) = match args.output.unwrap_or(PlanetOutput::Dem) {
			PlanetOutput::Dem => {
				let encoding = args.encoding.unwrap_or(DemEncoding::Mapbox);
				(Style::Heights(encoding), to_tile_schema(encoding))
			}
			PlanetOutput::Rgb => {
				ensure!(
					args.encoding.is_none(),
					"'encoding' is for heights and has no meaning with 'output=rgb'; remove one of them"
				);
				(Style::Colors, TileSchema::RasterRGB)
			}
		};
		let renderer = Renderer {
			terrain: Terrain::new(args.seed.unwrap_or(0)),
			style,
			tile_size: u32::from(args.tile_size.map_or(512, |size| size.size())),
		};

		let metadata = TileSourceMetadata::new(
			TileFormat::PNG,
			TileCompression::Uncompressed,
			Traversal::ANY,
			Some(TilePyramid::new_full()),
		);
		let mut tilejson = TileJSON::default();
		metadata.update_tilejson(&mut tilejson);
		tilejson.tile_schema = Some(tile_schema);
		tilejson.set_tile_size(renderer.tile_size)?;

		Ok(Self {
			renderer,
			metadata,
			tilejson,
		})
	}

	// `async` with nothing to await: the signature is fixed by
	// `define_read_factory!`, which awaits every operation's `build`.
	#[expect(
		clippy::unused_async,
		clippy::unused_async_trait_impl,
		reason = "the factory trait declares `build` async; this implementation has nothing to await"
	)]
	async fn build(vpl_node: VPLNode, _factory: &PipelineFactory) -> Result<Box<dyn TileSource>> {
		Operation::from_vpl_node(&vpl_node).map(|op| Box::new(op) as Box<dyn TileSource>)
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
		SourceType::new_container("invented planet", "planet")
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("from_planet::tile_stream {bbox:?}");
		let bbox = self.metadata.intersection_bbox(&bbox);
		let renderer = self.renderer;
		Ok(TileStream::from_bbox_parallel(bbox, move |coord| {
			Some(renderer.tile(&coord).expect("a full RGB image is a valid PNG tile"))
		}))
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		let bbox = self.metadata.intersection_bbox(&bbox);
		Ok(TileStream::from_iter_coord(bbox.into_iter_coords(), move |_coord| {
			Some(())
		}))
	}
}

crate::operations::macros::define_read_factory!("from_planet", Args, Operation);

#[cfg(test)]
mod tests {
	use versatiles_core::TileCompression::Uncompressed;

	use super::*;

	fn renderer(seed: u32) -> Renderer {
		Renderer {
			terrain: Terrain::new(seed),
			style: Style::Heights(DemEncoding::Mapbox),
			tile_size: 256,
		}
	}

	fn elevations(seed: u32, level: u8, x: u32, y: u32) -> Vec<f64> {
		let projection = Projection::new(&TileCoord::new(level, x, y).unwrap(), 256);
		renderer(seed).relief(&projection, 0).heights
	}

	/// The largest step between the pixels of two columns.
	fn largest_step(left: &[f64], left_column: usize, right: &[f64], right_column: usize) -> f64 {
		(0..256)
			.map(|y| (left[y * 256 + left_column] - right[y * 256 + right_column]).abs())
			.fold(0.0, f64::max)
	}

	#[test]
	fn the_seed_selects_the_planet() {
		assert_eq!(elevations(1, 3, 2, 3), elevations(1, 3, 2, 3));
		assert_ne!(elevations(1, 3, 2, 3), elevations(2, 3, 2, 3));
	}

	/// A step across a tile edge is no larger than those inside the tiles. The
	/// second case crosses the antimeridian.
	#[test]
	fn tiles_have_no_seams() {
		for (left_x, right_x) in [(16, 17), (31, 0)] {
			let left = elevations(1, 5, left_x, 12);
			let right = elevations(1, 5, right_x, 12);
			let inside = (0..255)
				.map(|x| largest_step(&left, x, &left, x + 1).max(largest_step(&right, x, &right, x + 1)))
				.fold(0.0, f64::max);
			let across = largest_step(&left, 255, &right, 0);
			assert!(across <= inside, "{across} m across the edge, {inside} m inside");
		}
	}

	/// The border of a tile is what the tile next to it shows there, at zoom
	/// levels with and without a coarse grid.
	#[test]
	fn borders_match_the_adjacent_tiles() {
		for level in [5, 13] {
			let relief = |x: u32, border: u8| {
				let coord = TileCoord::new(level, x, 12 << (level - 5)).unwrap();
				renderer(1).relief(&Projection::new(&coord, 256), border).heights
			};
			let x = 16 << (level - 5);
			let (left, right) = (relief(x, 1), relief(x + 1, 0));
			for y in 0..256 {
				let border = left[(y + 1) * 258 + 257];
				let inside = right[y * 256];
				assert!(
					(border - inside).abs() < 1e-3,
					"{border} is not {inside} at level {level}"
				);
			}
		}
	}

	#[test]
	fn output_variants_match_try_from() {
		assert!(
			PlanetOutput::variants()
				.iter()
				.all(|v| PlanetOutput::try_from(*v).is_ok())
		);
		assert!(PlanetOutput::try_from("RGB").is_err());
	}

	#[tokio::test]
	async fn rgb_output_is_declared_and_refuses_an_encoding() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl("from_planet output=rgb tile_size=256")
			.await?;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterRGB));
		let tile = op.tile(&TileCoord::new(3, 1, 2)?).await?.unwrap();
		assert_eq!(tile.format_quality(), None);

		let error = factory
			.operation_from_vpl("from_planet output=rgb encoding=mapbox")
			.await
			.err()
			.unwrap();
		assert!(format!("{error:?}").contains("has no meaning with 'output=rgb'"));
		Ok(())
	}

	/// The four tiles of the next zoom level show the same terrain.
	#[test]
	fn zoom_levels_agree() {
		let parent = elevations(1, 4, 5, 6);
		let child = elevations(1, 5, 10, 12);
		let mut sum = 0.0;
		for y in 0..128 {
			for x in 0..128 {
				let average = (child[2 * y * 256 + 2 * x]
					+ child[2 * y * 256 + 2 * x + 1]
					+ child[(2 * y + 1) * 256 + 2 * x]
					+ child[(2 * y + 1) * 256 + 2 * x + 1])
					/ 4.0;
				sum += (parent[y * 256 + x] - average).abs();
			}
		}
		let difference = sum / f64::from(128 * 128);
		assert!(difference < 60.0, "the levels differ by {difference} m on average");
	}

	#[test]
	fn every_tile_up_to_the_highest_level_is_finite() {
		for level in [0, 14, 30] {
			let last = u32::try_from((1u64 << level) - 1).unwrap();
			for (x, y) in [(0, 0), (last / 2, last / 3), (last, last)] {
				assert!(elevations(1, level, x, y).iter().all(|h| h.is_finite()));
			}
		}
	}

	#[tokio::test]
	async fn builds_from_vpl() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		for (vpl, size, schema) in [
			("from_planet", 512, TileSchema::RasterDEMMapbox),
			(
				"from_planet seed=42 encoding=terrarium tile_size=256",
				256,
				TileSchema::RasterDEMTerrarium,
			),
		] {
			let op = factory.operation_from_vpl(vpl).await?;
			assert_eq!(op.tilejson().tile_schema, Some(schema));
			assert_eq!(op.tilejson().tile_size.map(|s| s.size()), Some(size));

			let tile = op.tile(&TileCoord::new(3, 1, 2)?).await?.unwrap();
			assert_eq!(tile.format_quality(), Some(100));
			assert!(!tile.into_blob(&Uncompressed)?.is_empty());
		}
		Ok(())
	}
}
