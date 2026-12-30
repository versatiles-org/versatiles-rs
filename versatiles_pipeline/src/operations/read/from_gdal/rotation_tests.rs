//! End-to-end tests that rotated and skewed rasters are drawn where their
//! geotransform puts them (#344).

use anyhow::Result;
use rstest::rstest;
use versatiles_core::TileCoord;
use versatiles_image::DynamicImageTraitConvert;

use crate::{
	PipelineFactory,
	operations::dem::encoding::{decode_elevation, from_tile_schema},
};

/// Half the width of the Web Mercator world, in metres.
const WORLD: f64 = 20_037_508.342_789_244;
const TILE_SIZE: usize = 512;
/// One tile at zoom 3.
const TILE_METERS: f64 = WORLD / 4.0;
/// The width of `gradient.tif` and `gradient.ecw`, whose red value is the column and whose green
/// value is the row of a pixel.
const RASTER_SIZE: f64 = 256.0;

/// Where the raster's pixels lie: one step along a row, and one down a column.
struct Axes {
	column: [f64; 2],
	row: [f64; 2],
}

impl Axes {
	/// Takes both steps in units of 10 km, which keeps the raster inside one tile at zoom 3.
	fn new(column: [f64; 2], row: [f64; 2]) -> Self {
		let scale = |[x, y]: [f64; 2]| [x * 10_000.0, y * 10_000.0];
		Self {
			column: scale(column),
			row: scale(row),
		}
	}

	/// The VPL argument that centres the raster in tile 3/4/3.
	fn geo_transform(&self) -> String {
		let origin = |i: usize| (TILE_METERS - RASTER_SIZE * (self.column[i] + self.row[i])) / 2.0;
		let ([cx, cy], [rx, ry]) = (self.column, self.row);
		format!("geo_transform='{},{cx},{rx},{},{cy},{ry}'", origin(0), origin(1))
	}

	/// The column and row of the raster at a pixel of tile 3/4/3.
	fn source_position(&self, x: usize, y: usize) -> (f64, f64) {
		// Distance from the centre of the tile, which is the centre of the raster.
		let meters = |pixel: usize| ((pixel as f64 + 0.5) / TILE_SIZE as f64 - 0.5) * TILE_METERS;
		let (dx, dy) = (meters(x), -meters(y));
		let ([cx, cy], [rx, ry]) = (self.column, self.row);
		let determinant = cx * ry - rx * cy;
		(
			RASTER_SIZE / 2.0 + (dx * ry - rx * dy) / determinant,
			RASTER_SIZE / 2.0 + (cx * dy - dx * cy) / determinant,
		)
	}
}

/// Every pixel of the tile shows the raster pixel that lies there, and the
/// tile is transparent outside the raster.
#[rstest]
#[case::north_up([1.0, 0.0], [0.0, -1.0])]
#[case::rotated_by_30_degrees([0.866, 0.5], [0.5, -0.866])]
#[case::quarter_turn([0.0, -1.0], [-1.0, 0.0])]
#[case::rows_skewed([1.0, 0.0], [0.4, -1.0])]
#[case::columns_skewed([1.0, 0.4], [0.0, -1.0])]
#[tokio::test(flavor = "multi_thread")]
async fn a_raster_is_drawn_where_its_transform_puts_it(
	#[case] column: [f64; 2],
	#[case] row: [f64; 2],
	#[values(
		("from_gdal_raster", "gradient.tif"),
		("from_gdal_raster", "gradient.ecw"),
		("from_gdal_dem", "gradient.tif")
	)]
	(operation, file): (&str, &str),
) -> Result<()> {
	let axes = Axes::new(column, row);
	let source = PipelineFactory::new_dummy()
		.operation_from_vpl(&format!(
			"{operation} filename='../testdata/{file}' crs=3857 {} tile_size={TILE_SIZE} level_min=3 level_max=3",
			axes.geo_transform()
		))
		.await?;
	let image = source
		.tile(&TileCoord::new(3, 4, 3)?)
		.await?
		.expect("the raster lies in this tile")
		.into_image()?;

	let mut checked = (0, 0);
	for (i, pixel) in image.iter_pixels().enumerate() {
		let (x, y) = (i % TILE_SIZE, i / TILE_SIZE);
		let (column, row) = axes.source_position(x, y);
		let distance_inside = [column, RASTER_SIZE - column, row, RASTER_SIZE - row]
			.into_iter()
			.fold(f64::INFINITY, f64::min);

		if distance_inside > 2.0 {
			checked.0 += 1;
			assert_eq!(pixel[3], 255, "({x},{y}) lies inside the raster");
			// The value of a pixel belongs to its centre.
			let expected = [column - 0.5, row - 0.5];
			let actual = if operation == "from_gdal_dem" {
				// A DEM reads the first band only.
				let encoding = from_tile_schema(source.tilejson().tile_schema.as_ref())?;
				[decode_elevation(encoding, [pixel[0], pixel[1], pixel[2]]), expected[1]]
			} else {
				[f64::from(pixel[0]), f64::from(pixel[1])]
			};
			assert!(
				(actual[0] - expected[0]).abs() < 1.5 && (actual[1] - expected[1]).abs() < 1.5,
				"({x},{y}) shows {actual:?} instead of {expected:?}"
			);
		} else if distance_inside < -2.0 {
			checked.1 += 1;
			assert_eq!(pixel[3], 0, "({x},{y}) lies outside the raster");
		}
	}
	assert!(checked.0 > 50_000 && checked.1 > 50_000, "{checked:?}");
	Ok(())
}
