//! # Invented planet generator
//!
//! Computes DEM or colour tiles of a planet that does not exist. No tile is stored and
//! none needs another: every pixel is a function of the seed, its position on
//! the sphere and the size of a pixel there. That gives the same height on
//! both sides of a tile edge, so there are no seams.
//!
//! The only exception are rivers and lakes, which are optional: see [`drainage`].

mod biomes;
mod coast;
mod colors;
mod drainage;
mod dunes;
mod geology;
mod globe;
mod grids;
mod ice;
mod landforms;
mod noise;
mod surface;
mod terrain;
mod trees;
mod water;

use std::{f64::consts::PI, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use imageproc::image::RgbImage;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, Traversal};
use versatiles_core::{
	TileBBox, TileCompression, TileCoord, TileFormat, TileJSON, TilePyramid, TileSchema, TileSize, TileStream,
	stage::spawn_blocking,
};
use versatiles_image::DynamicImage;

use self::{
	drainage::Drainage,
	grids::{Grids, Spot},
	landforms::Landforms,
	surface::Ground,
	terrain::{Landform, PLANET_RADIUS, Terrain},
	trees::Forest,
	water::{Surface, Water, WaterFinder, drainage_of},
};
use crate::{
	PipelineFactory,
	operations::dem::encoding::{DemEncoding, encode_elevation, to_tile_schema},
	vpl::VPLNode,
};

/// The encoder's default takes three times as long and makes these tiles only
/// 2 to 4 % smaller, which isn't worth it for tiles that are made up on request.
const PNG_EFFORT: u8 = 60;

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Generates satellite-like or elevation tiles of an invented, Earth-sized planet.
///
/// The planet has continents, a sea floor, mountain ranges and hills, computed
/// from fractal noise when a tile is requested. It needs no data and covers the
/// whole world at every zoom level. The same `seed` always gives the same planet
/// within a version of VersaTiles; a new version may change it.
///
/// By default, the tiles show the planet from above, sunlit from the
/// north-west. Its colours follow from a climate: it is colder towards the poles
/// and higher up, wet at the equator, dry around 30°, inside of continents and
/// behind mountains. Temperature and moisture decide what grows, from tundra and
/// taiga over savanna and dunes to rainforest. Where it is steep or bare, the rock
/// shows, such as red sandstone or dark basalt. Coasts are cliffs where the rock is
/// hard and faces the wind, and beaches where it is soft or sheltered.
///
/// ```vpl
/// from_planet seed=60
/// ```
///
/// With `output=dem`, they contain the heights of the same planet, for terrain or
/// for the `dem_*` operations:
///
/// ```vpl
/// from_planet seed=60 output=dem | dem_hillshade ramp=default
/// ```
///
/// Every zoom level can be generated, so set the highest one when converting to
/// a file, for example with `filter level_max=6`.
///
/// Set `rivers=true` to add rivers and lakes, with their valleys, to both outputs:
///
/// ```vpl
/// from_planet seed=60 rivers=true
/// ```
///
/// A river depends on all the land upstream, so the water of the whole planet is
/// computed once at startup. That takes about 35 seconds of processor time, spread
/// over all cores, and up to 400 MB of memory for each `seed`. Operations with the
/// same `seed` share the result.
///
/// Set it for all outputs of a planet or for none, or the heights will not match
/// the colours.
///
/// To test a server or a frontend, `fast=true` draws a sketch of the same planet
/// several times as fast. It has fewer details and no single trees, and its heights
/// differ a little.
///
/// ```vpl
/// from_planet fast=true
/// ```
struct Args {
	/// Number that selects the planet. Defaults to `60`.
	#[vpl(default = "60")]
	seed: Option<u32>,
	/// What the tiles show, colours or heights. Defaults to `rgb`.
	#[vpl(default = "rgb")]
	output: Option<PlanetOutput>,
	/// How elevation is packed into the RGB channels, for `output=dem`. Defaults to `mapbox`.
	#[vpl(default = "mapbox")]
	encoding: Option<DemEncoding>,
	/// Tile size in pixels. Defaults to `512`.
	#[vpl(default = "512")]
	tile_size: Option<TileSize>,
	/// Adds rivers and lakes, which costs time at startup and memory. Defaults to `false`.
	#[vpl(default = "false")]
	rivers: Option<bool>,
	/// Draws a simpler planet several times as fast, for tests. Defaults to `false`.
	#[vpl(default = "false")]
	fast: Option<bool>,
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
#[derive(Clone, Debug)]
struct Renderer {
	terrain: Terrain,
	drainage: Option<Arc<Drainage>>,
	style: Style,
	tile_size: u32,
	/// Leaves out what is slow to compute.
	fast: bool,
}

/// The terrain at the pixels of a tile, row by row.
struct Relief {
	/// Heights in meters.
	heights: Vec<f64>,
	/// The large forms, without the details that are in the heights.
	landforms: Vec<Landform>,
	/// Gradients of the heights of the large forms, in meters per planet radius.
	slopes: Vec<[f64; 3]>,
	/// Rivers and lakes. Empty if the planet has none.
	water: Vec<Water>,
	/// The fine noise. Empty if everything has its own.
	textures: Vec<f64>,
}

impl Renderer {
	fn water_finder(&self) -> Option<WaterFinder<'_>> {
		let drainage = self.drainage.as_ref()?;
		Some(WaterFinder::new(self.terrain.seed, drainage))
	}

	/// The ground at a position a few meters from `near`, always seen as closely as
	/// needed for a tree. So a tree is the same in every pixel and at every zoom level.
	fn survey(&self, mut water: Option<&mut WaterFinder>, position: [f64; 3], near: &Ground) -> Ground<'static> {
		const PIXEL: f64 = 4.0 / PLANET_RADIUS;
		let mut look = |position: [f64; 3]| {
			let mut landform = near.landform;
			landform.height += (0..3)
				.map(|i| near.landform_slope[i] * (position[i] - near.spot.position[i]))
				.sum::<f64>();
			let height = terrain::elevation(
				Spot::anywhere(self.terrain.seed, position, PIXEL),
				landform,
				near.landform_slope,
			);
			let surface = water.as_mut().map_or(
				Surface {
					height,
					..Surface::default()
				},
				|finder| finder.surface(position, PIXEL, &landform, height),
			);
			(landform, surface)
		};
		let [x, y, z] = position;
		let radius = x.hypot(y).max(1e-9);
		let east = [-y / radius, x / radius, 0.0];
		let north = [-z * x / radius, -z * y / radius, radius];
		let (landform, surface) = look(position);
		let mut rise = |way: [f64; 3]| {
			let (_, next) = look([0, 1, 2].map(|i| position[i] + PIXEL * way[i]));
			(next.height - surface.height) / (PIXEL * PLANET_RADIUS)
		};
		Ground {
			spot: Spot::anywhere(self.terrain.seed, position, PIXEL),
			pixel_meters: PIXEL * PLANET_RADIUS,
			height: surface.height,
			landform,
			landform_slope: near.landform_slope,
			slope: (rise(east), rise(north)),
			water: surface.water,
		}
	}

	/// The terrain of a tile and of the `border` pixels around it, 0 or 1.
	fn relief(&self, projection: &Projection, border: u8) -> Relief {
		let pixels = -i32::from(border)..self.tile_size.cast_signed() + i32::from(border);
		let mut water = self.water_finder();
		let grids = Grids::new(self.terrain.seed, projection, self.tile_size, self.fast);
		let points = if self.fast { 2.0 } else { 4.0 };
		let landforms = Landforms::new(
			&self.terrain,
			projection,
			self.tile_size,
			grids.coarse,
			points,
			water.as_mut(),
		);
		let columns: Vec<(f64, f64)> = pixels
			.clone()
			.map(|px| projection.longitude(f64::from(px) + 0.5).sin_cos())
			.collect();

		let mut relief = Relief {
			heights: Vec::with_capacity(columns.len() * columns.len()),
			landforms: Vec::with_capacity(columns.len() * columns.len()),
			slopes: Vec::with_capacity(columns.len() * columns.len()),
			water: Vec::new(),
			textures: Vec::new(),
		};
		for py in pixels.clone() {
			let latitude = projection.latitude(f64::from(py) + 0.5);
			let Latitude { sin, cos, pixel } = latitude;
			let row = landforms.row(py, pixels.clone());
			for ((px, &(sin_lon, cos_lon)), (landform, right, down)) in pixels.clone().zip(&columns).zip(row) {
				let (east, north) = (right / pixel, -down / pixel);
				let slope = [
					-sin_lon * east - sin * cos_lon * north,
					cos_lon * east - sin * sin_lon * north,
					cos * north,
				];
				let position = [cos * cos_lon, cos * sin_lon, sin];
				let texture = grids.texture(position, pixel);
				if self.fast {
					relief.textures.push(texture);
				}
				let spot = Spot::in_tile(&grids, (px, py), position, pixel, texture);
				let mut height = terrain::elevation(spot, landform, slope);
				if let Some(finder) = &mut water {
					let surface: Surface = finder.surface(position, pixel, &landform, height);
					height = surface.height;
					relief.water.push(surface.water);
				}
				relief.heights.push(height);
				relief.landforms.push(landform);
				relief.slopes.push(slope);
			}
		}
		relief
	}

	/// The colours of a tile, row by row.
	fn colors(&self, projection: &Projection) -> Vec<u8> {
		let size = self.tile_size as usize;
		// The slope of a pixel at the edge needs the height beyond the edge.
		let Relief {
			heights,
			landforms,
			slopes,
			water,
			textures,
		} = self.relief(projection, 1);
		let width = size + 2;
		let columns: Vec<(f64, f64)> = (0..size)
			.map(|px| projection.longitude(px as f64 + 0.5).sin_cos())
			.collect();

		let mut colors = Vec::with_capacity(size * size * 3);
		let mut forest = Forest::default();
		let mut finder = self.water_finder();
		let grids = Grids::new(self.terrain.seed, projection, self.tile_size, self.fast);
		for (y, py) in (0_i32..).zip(0..size) {
			let Latitude { sin, cos, pixel } = projection.latitude(py as f64 + 0.5);
			let pixel_meters = pixel * PLANET_RADIUS;
			for ((x, px), (sin_lon, cos_lon)) in (0_i32..).zip(0..size).zip(&columns) {
				let index = (py + 1) * width + px + 1;
				let position = [cos * cos_lon, cos * sin_lon, sin];
				let texture = textures.get(index).copied().unwrap_or_default();
				colors.extend(surface::color(
					&Ground {
						spot: Spot::in_tile(&grids, (x, y), position, pixel, texture),
						pixel_meters,
						height: heights[index],
						landform: landforms[index],
						landform_slope: slopes[index],
						water: water.get(index).copied().unwrap_or_default(),
						slope: (
							(heights[index + 1] - heights[index - 1]) / (2.0 * pixel_meters),
							(heights[index - width] - heights[index + width]) / (2.0 * pixel_meters),
						),
					},
					&mut forest,
					|position, near| self.survey(finder.as_mut(), position, near),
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
		tile.set_format_effort(Some(if self.fast { 0 } else { PNG_EFFORT }));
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
	async fn from_vpl_node(vpl_node: &VPLNode) -> Result<Self> {
		let args = Args::from_vpl_node(vpl_node)?;
		let (style, tile_schema) = match args.output.unwrap_or(PlanetOutput::Rgb) {
			PlanetOutput::Dem => {
				let encoding = args.encoding.unwrap_or(DemEncoding::Mapbox);
				(Style::Heights(encoding), to_tile_schema(encoding))
			}
			PlanetOutput::Rgb => {
				ensure!(
					args.encoding.is_none(),
					"'encoding' is for heights, but the output is 'rgb', the default; add 'output=dem' or remove 'encoding'"
				);
				(Style::Colors, TileSchema::RasterRGB)
			}
		};
		let terrain = Terrain::new(args.seed.unwrap_or(60));
		let drainage = if args.rivers.unwrap_or(false) {
			log::info!("from_planet: computing the rivers and lakes of the planet");
			Some(spawn_blocking(move || drainage_of(&terrain)).await?)
		} else {
			None
		};
		let renderer = Renderer {
			terrain,
			drainage,
			style,
			tile_size: u32::from(args.tile_size.map_or(512, |size| size.size())),
			fast: args.fast.unwrap_or(false),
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

	async fn build(vpl_node: VPLNode, _factory: &PipelineFactory) -> Result<Box<dyn TileSource>> {
		Operation::from_vpl_node(&vpl_node)
			.await
			.map(|op| Box::new(op) as Box<dyn TileSource>)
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
		let renderer = self.renderer.clone();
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
			drainage: None,
			style: Style::Heights(DemEncoding::Mapbox),
			tile_size: 256,
			fast: false,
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

	/// The tile at `level` with the middle of the widest river of a planet.
	fn river_tile(drainage: &Drainage, level: u8) -> TileCoord {
		let river = drainage
			.rivers
			.values()
			.filter(|node| node.down.is_some() && node.position[2].abs() < 0.8)
			.max_by(|a, b| a.runoff.total_cmp(&b.runoff))
			.unwrap();
		// Rivers cut the corners at their nodes, but always pass halfway between two.
		let below = &drainage.rivers[&river.down.unwrap()];
		let [x, y, z] = [0, 1, 2].map(|i| f64::from(river.position[i] + below.position[i]));
		let latitude = z.atan2(x.hypot(y)).to_degrees();
		TileCoord::from_geo(y.atan2(x).to_degrees(), latitude, level).unwrap()
	}

	#[test]
	fn rivers_are_drawn_without_seams() {
		let drainage = Drainage::coarse(42);
		let renderer = Renderer {
			drainage: Some(drainage.clone()),
			..renderer(42)
		};
		for level in [6, 9, 12] {
			let coord = river_tile(&drainage, level);
			let relief = |x: u32, border: u8| {
				let coord = TileCoord::new(level, x, coord.y).unwrap();
				renderer.relief(&Projection::new(&coord, 256), border)
			};
			let (left, right) = (relief(coord.x, 1), relief((coord.x + 1) % (1 << level), 0));
			assert!(
				left.water.iter().any(|water| water.share > 0.3),
				"no river at level {level}"
			);
			for y in 0..256 {
				let (border, inside) = ((y + 1) * 258 + 257, y * 256);
				assert!((left.heights[border] - right.heights[inside]).abs() < 1e-3);
				assert!((left.water[border].share - right.water[inside].share).abs() < 1e-3);
			}
		}
	}

	/// The slopes of a valley have gullies, but none is deeper than the river, or
	/// it would be a pond below sea level.
	#[test]
	fn rivers_do_not_leave_ponds_beside_them() {
		let drainage = Drainage::coarse(42);
		let dry = renderer(42);
		let wet = Renderer {
			drainage: Some(drainage.clone()),
			..renderer(42)
		};
		let mut rivers: Vec<_> = drainage
			.rivers
			.iter()
			.filter(|(id, node)| (1.0..30.0).contains(&node.level) && !drainage.lakes.contains_key(id))
			.collect();
		rivers.sort_by_key(|(id, _)| **id);
		let (mut land, mut ponds) = (0, 0);
		for (_, node) in rivers.iter().step_by(rivers.len() / 12) {
			let [x, y, z] = node.position.map(f64::from);
			let coord = TileCoord::from_geo(y.atan2(x).to_degrees(), z.asin().to_degrees(), 10).unwrap();
			let projection = Projection::new(&coord, 256);
			let (dry, wet) = (dry.relief(&projection, 0), wet.relief(&projection, 0));
			for (before, after) in dry.heights.iter().zip(&wet.heights) {
				if *before > 5.0 {
					land += 1;
					ponds += u32::from(*after < 0.0);
				}
			}
		}
		let share = f64::from(ponds) / f64::from(land);
		assert!(share < 0.001, "{share} of the land near rivers is below the sea");
	}

	/// Renderers of the same planet without and with coarse rivers and lakes.
	fn dry_and_wet(seed: u32) -> (Renderer, Renderer, Arc<Drainage>) {
		let drainage = Drainage::coarse(seed);
		let wet = Renderer {
			drainage: Some(drainage.clone()),
			..renderer(seed)
		};
		(renderer(seed), wet, drainage)
	}

	fn projection_at(position: [f32; 3], level: u8) -> Projection {
		let [x, y, z] = position.map(f64::from);
		let coord = TileCoord::from_geo(y.atan2(x).to_degrees(), z.asin().to_degrees(), level).unwrap();
		Projection::new(&coord, 256)
	}

	/// The way of a river may lead through a bay, but must not become a dam there.
	#[test]
	fn rivers_do_not_raise_land_from_the_sea() {
		let (dry, wet, drainage) = dry_and_wet(42);
		let mut rivers: Vec<_> = drainage
			.rivers
			.iter()
			.filter(|(_, node)| node.mouth.is_some())
			.collect();
		rivers.sort_by_key(|(id, _)| **id);
		let (mut sea, mut raised) = (0, 0);
		for (_, node) in rivers.iter().step_by(rivers.len() / 12) {
			let projection = projection_at(node.position, 9);
			let (dry, wet) = (dry.relief(&projection, 0), wet.relief(&projection, 0));
			for i in 0..wet.heights.len() {
				if dry.heights[i] < -40.0 && wet.water[i].still < 1.0 {
					sea += 1;
					raised += u32::from(wet.heights[i] > 0.0);
				}
			}
		}
		let share = f64::from(raised) / f64::from(sea);
		assert!(share < 0.001, "{share} of {sea} pixels of the sea became land");
	}

	/// The ground slopes down to a lake. A river nearby must not fill that slope up.
	#[test]
	fn lakes_have_no_walls_at_their_shores() {
		let (_, wet, drainage) = dry_and_wet(42);
		let mut outlets: Vec<_> = drainage
			.rivers
			.iter()
			.filter(|(id, node)| {
				drainage.lakes.contains_key(id) && node.down.is_some_and(|down| !drainage.lakes.contains_key(&down))
			})
			.collect();
		outlets.sort_by_key(|(id, _)| **id);
		let (mut shores, mut walls) = (0, 0);
		for (_, node) in outlets.iter().step_by((outlets.len() / 40).max(1)) {
			let below = &drainage.rivers[&node.down.unwrap()];
			let between = [0, 1, 2].map(|i| f32::midpoint(node.position[i], below.position[i]));
			let relief = wet.relief(&projection_at(between, 13), 0);
			for i in (0..256 * 255).filter(|i| i % 256 < 255) {
				for j in [i + 1, i + 256] {
					let (a, b) = (relief.water[i], relief.water[j]);
					let is_lake = |water: Water| water.share >= 1.0 && water.still >= 1.0;
					if is_lake(a) != is_lake(b) && a.share.min(b.share) <= 0.0 {
						shores += 1;
						walls += u32::from((relief.heights[i] - relief.heights[j]).abs() > 4.0);
					}
				}
			}
		}
		let share = f64::from(walls) / f64::from(shores);
		assert!(share < 0.02, "{share} of {shores} pixels at the shore are walls");
	}

	#[test]
	fn ice_sheets_bury_rivers_and_their_valleys() {
		let (mut frozen, mut checked) = (0, 0);
		for seed in [7, 42] {
			let drainage = Drainage::coarse(seed);
			let dry = renderer(seed);
			let wet = Renderer {
				drainage: Some(drainage.clone()),
				..renderer(seed)
			};
			for (id, node) in &drainage.rivers {
				let position = node.position.map(f64::from);
				let height = dry.terrain.landform(position, 1e-5).height;
				if height < 100.0
					|| surface::frost(dry.terrain.seed, position, 1e-5, height) < 1.0
					|| drainage
						.globe
						.neighbors(*id)
						.iter()
						.any(|n| drainage.lakes.contains_key(n))
					|| drainage.lakes.contains_key(id)
				{
					continue;
				}
				frozen += 1;
				let [x, y, z] = position;
				let coord = TileCoord::from_geo(y.atan2(x).to_degrees(), z.asin().to_degrees(), 14).unwrap();
				let projection = Projection::new(&coord, 256);
				let (dry, wet) = (dry.relief(&projection, 0), wet.relief(&projection, 0));
				for i in (0..256 * 256).step_by(997) {
					// The edge of the ice may be in the same tile.
					if wet.landforms[i].buried < 1.0 {
						continue;
					}
					checked += 1;
					assert!(wet.water[i].share < 1e-9, "a river on the ice in cell {id}");
					let change = (dry.heights[i] - wet.heights[i]).abs();
					assert!(change < 1.0, "a trench of {change} m in the ice in cell {id}");
				}
			}
		}
		assert!(checked > 100, "{frozen} frozen rivers, {checked} pixels");
	}

	#[tokio::test]
	async fn rivers_are_optional() -> Result<()> {
		for (vpl, expected) in [
			("from_planet", false),
			("from_planet rivers=false", false),
			("from_planet rivers=true", true),
		] {
			let node = crate::vpl::parse_vpl(vpl)?.pipeline.remove(0);
			let operation = Operation::from_vpl_node(&node).await?;
			assert_eq!(operation.renderer.drainage.is_some(), expected, "{vpl}");
		}
		Ok(())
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

		for vpl in ["from_planet output=rgb encoding=mapbox", "from_planet encoding=mapbox"] {
			let error = factory.operation_from_vpl(vpl).await.err().unwrap();
			assert!(
				format!("{error:?}").contains("add 'output=dem' or remove 'encoding'"),
				"{vpl}"
			);
		}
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

	/// The documentation and the viewer name it.
	#[tokio::test]
	async fn the_default_planet_is_60() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let mut tiles = Vec::new();
		for vpl in ["from_planet", "from_planet seed=60", "from_planet seed=0"] {
			let op = factory.operation_from_vpl(vpl).await?;
			let tile = op.tile(&TileCoord::new(1, 0, 0)?).await?.unwrap();
			tiles.push(tile.into_blob(&Uncompressed)?);
		}
		assert!(tiles[0] == tiles[1] && tiles[0] != tiles[2]);
		Ok(())
	}

	#[test]
	fn tiles_are_encoded_with_little_effort() -> Result<()> {
		use versatiles_image::traits::DynamicImageTraitConvert;
		for (fast, effort) in [(false, PNG_EFFORT), (true, 0)] {
			let mut tile = Renderer { fast, ..renderer(42) }.tile(&TileCoord::new(3, 1, 2)?)?;
			let expected = tile.as_image()?.to_blob(TileFormat::PNG, None, Some(effort))?;
			assert_eq!(tile.into_blob(&Uncompressed)?, expected);
		}
		Ok(())
	}

	/// The same planet at all zoom levels, only with other details.
	#[test]
	fn a_fast_planet_resembles_the_normal_one() {
		let normal = renderer(1);
		let fast = Renderer {
			fast: true,
			..renderer(1)
		};
		for (level, x, y) in [(0, 0, 0), (3, 2, 3), (6, 21, 28), (10, 340, 452), (15, 10880, 14470)] {
			let projection = Projection::new(&TileCoord::new(level, x, y).unwrap(), 256);
			let [normal, fast] = [&normal, &fast].map(|renderer| renderer.relief(&projection, 0).heights);
			let count = normal.len() as f64;
			let error = normal.iter().zip(&fast).map(|(a, b)| (a - b).abs()).sum::<f64>() / count;
			// At low levels, the slopes from the continents down to the deep sea are only a
			// few pixels wide, and their details are others.
			let (limit, land_limit) = if level < 6 { (800.0, 0.15) } else { (200.0, 0.1) };
			assert!(error > 0.0 && error < limit, "{error} m off at level {level}");
			let land = normal
				.iter()
				.zip(&fast)
				.filter(|(a, b)| (**a < 0.0) != (**b < 0.0))
				.count() as f64
				/ count;
			assert!(
				land < land_limit,
				"{land} of the pixels changed between land and sea at level {level}"
			);
		}
	}

	#[test]
	fn fast_tiles_have_no_seams() {
		let fast = Renderer {
			fast: true,
			..renderer(1)
		};
		for (level, x, y) in [(2, 1, 1), (6, 21, 28), (10, 340, 452), (15, 10880, 14470)] {
			// The border of one tile is the edge of the next.
			let relief = |x: u32, border: u8| {
				let projection = Projection::new(&TileCoord::new(level, x, y).unwrap(), 256);
				fast.relief(&projection, border).heights
			};
			let (left, right) = (relief(x, 1), relief(x + 1, 0));
			for row in 0..256 {
				let (beyond, edge) = (left[(row + 1) * 258 + 257], right[row * 256]);
				assert!(
					(beyond - edge).abs() < 1e-6,
					"{beyond} m is not {edge} m at level {level}"
				);
			}
		}
	}

	#[tokio::test]
	async fn builds_from_vpl() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		for (vpl, size, schema) in [
			("from_planet output=dem", 512, TileSchema::RasterDEMMapbox),
			(
				"from_planet seed=42 output=dem encoding=terrarium tile_size=256",
				256,
				TileSchema::RasterDEMTerrarium,
			),
			("from_planet output=dem fast=true", 512, TileSchema::RasterDEMMapbox),
			("from_planet output=rgb fast=true", 512, TileSchema::RasterRGB),
			("from_planet fast=true", 512, TileSchema::RasterRGB),
		] {
			let op = factory.operation_from_vpl(vpl).await?;
			let is_dem = schema != TileSchema::RasterRGB;
			assert_eq!(op.tilejson().tile_schema, Some(schema));
			assert_eq!(op.tilejson().tile_size.map(|s| s.size()), Some(size));

			let tile = op.tile(&TileCoord::new(3, 1, 2)?).await?.unwrap();
			assert_eq!(tile.format_quality(), is_dem.then_some(100));
			assert!(!tile.into_blob(&Uncompressed)?.is_empty());
		}
		Ok(())
	}
}
