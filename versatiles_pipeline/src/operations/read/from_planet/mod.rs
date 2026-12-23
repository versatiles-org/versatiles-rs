//! # Invented planet generator
//!
//! Computes DEM tiles of a planet that does not exist. No tile is stored and
//! none needs another: every pixel is a function of the seed, its position on
//! the sphere and the size of a pixel there. That gives the same height on
//! both sides of a tile edge, so there are no seams.

mod landforms;
mod noise;
mod terrain;

use std::{f64::consts::PI, sync::Arc};

use anyhow::{Context, Result};
use async_trait::async_trait;
use imageproc::image::RgbImage;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, Traversal};
use versatiles_core::{TileBBox, TileCompression, TileCoord, TileFormat, TileJSON, TilePyramid, TileSize, TileStream};
use versatiles_image::DynamicImage;

use self::{landforms::Landforms, terrain::Terrain};
use crate::{
	PipelineFactory,
	operations::dem::encoding::{DemEncoding, encode_elevation, to_tile_schema},
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Generates DEM tiles of an invented, Earth-sized planet.
///
/// The planet has continents, a sea floor, mountain ranges and hills, computed
/// from fractal noise when a tile is requested. It needs no data and covers the
/// whole world at every zoom level. The same `seed` always gives the same planet
/// within a version of VersaTiles; a new version may change it.
///
/// The tiles contain heights, not colours. To see the planet, shade them:
///
/// ```vpl
/// from_planet seed=42 | dem_hillshade ramp=default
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
	/// How elevation is packed into the RGB channels. Defaults to `mapbox`.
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

/// What it takes to draw a tile.
#[derive(Clone, Copy, Debug)]
struct Renderer {
	terrain: Terrain,
	encoding: DemEncoding,
	tile_size: u32,
}

impl Renderer {
	/// The heights of a tile in meters, row by row.
	fn elevations(&self, coord: &TileCoord) -> Vec<f64> {
		let size = self.tile_size;
		let projection = Projection::new(coord, size);
		let landforms = Landforms::new(&self.terrain, &projection, size);
		let columns: Vec<(f64, f64)> = (0..size)
			.map(|px| projection.longitude(f64::from(px) + 0.5).sin_cos())
			.collect();

		let mut elevations = Vec::with_capacity((size * size) as usize);
		for py in 0..size {
			let latitude = projection.latitude(f64::from(py) + 0.5);
			let row = landforms.row(py);
			elevations.extend(
				columns
					.iter()
					.zip(row)
					.map(|(&(sin_lon, cos_lon), (landform, right, down))| {
						let Latitude { sin, cos, pixel } = latitude;
						let (east, north) = (right / pixel, -down / pixel);
						let slope = [
							-sin_lon * east - sin * cos_lon * north,
							cos_lon * east - sin * sin_lon * north,
							cos * north,
						];
						self
							.terrain
							.elevation([cos * cos_lon, cos * sin_lon, sin], pixel, landform, slope)
					}),
			);
		}
		elevations
	}

	fn tile(&self, coord: &TileCoord) -> Result<Tile> {
		let pixels = self
			.elevations(coord)
			.into_iter()
			.flat_map(|meters| encode_elevation(meters, self.encoding))
			.collect();
		let image = RgbImage::from_raw(self.tile_size, self.tile_size, pixels)
			.context("the pixels of a planet tile do not fill it")?;
		let mut tile = Tile::from_image(DynamicImage::ImageRgb8(image), TileFormat::PNG)?;
		// Marked lossless, so that a `raster_format format=webp` behind this
		// operation keeps the heights intact.
		tile.set_format_quality(Some(100));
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
		let renderer = Renderer {
			terrain: Terrain::new(args.seed.unwrap_or(0)),
			encoding: args.encoding.unwrap_or(DemEncoding::Mapbox),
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
		tilejson.tile_schema = Some(to_tile_schema(renderer.encoding));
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
	use versatiles_core::{TileCompression::Uncompressed, TileSchema};

	use super::*;

	fn renderer(seed: u32) -> Renderer {
		Renderer {
			terrain: Terrain::new(seed),
			encoding: DemEncoding::Mapbox,
			tile_size: 256,
		}
	}

	fn elevations(seed: u32, level: u8, x: u32, y: u32) -> Vec<f64> {
		renderer(seed).elevations(&TileCoord::new(level, x, y).unwrap())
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
