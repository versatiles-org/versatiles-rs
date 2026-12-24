//! The large forms of the terrain for a whole tile, with their slope.
//!
//! At high zoom levels they change so little from pixel to pixel that computing
//! them on a coarse grid is enough, which saves most of the noise. The grid is
//! aligned to the tile's edges and reaches beyond them, so that two adjacent
//! tiles interpolate the same values along their common edge.

use std::ops::Range;

use super::{
	Projection, coast, dunes,
	geology::rock_at,
	grids::Spot,
	terrain::{COARSE_PIXEL, Landform, Terrain},
	water::WaterFinder,
};

/// Largest distance between grid points in pixels. Divides every tile size.
const MAX_STEP: u32 = 64;

/// The fields of a [`Landform`], in their order.
type Values = [f64; FIELDS];
const FIELDS: usize = 10;

/// Grid points outside of the tile on every side. Enough to interpolate the
/// pixels right next to the tile as well.
const MARGIN: u8 = 2;

pub struct Landforms {
	/// Rows of grid points. The first point is [`MARGIN`] steps outside of the tile.
	values: Vec<Values>,
	/// Grid points per row.
	width: usize,
	/// Pixels between grid points.
	step: u32,
}

impl Landforms {
	/// `coarse` is the pixel size that separates the landforms from their details, and
	/// `points` is how many grid points there are at least for a pixel of that size.
	/// With `water`, the rivers and lakes shape the land.
	pub fn new(
		terrain: &Terrain,
		projection: &Projection,
		tile_size: u32,
		coarse: f64,
		points: f64,
		mut water: Option<&mut WaterFinder>,
	) -> Self {
		// The finest forms are two of these pixels wide.
		let mut step = MAX_STEP;
		while step > 1 && f64::from(step) * projection.radians_per_pixel > coarse / points {
			step /= 2;
		}
		let width = (tile_size / step + 1) as usize + 2 * usize::from(MARGIN);
		// With one point per pixel, the points are the centers of the pixels.
		let shift = if step == 1 { 0.5 } else { 0.0 };
		let offset = |index: usize| (index as f64 - f64::from(MARGIN)) * f64::from(step) + shift;

		let columns: Vec<(f64, f64)> = (0..width).map(|i| projection.longitude(offset(i)).sin_cos()).collect();
		let mut values = Vec::with_capacity(width * width);
		for j in 0..width {
			let latitude = projection.latitude(offset(j));
			values.extend(columns.iter().map(|(sin_lon, cos_lon)| {
				let position = [latitude.cos * cos_lon, latitude.cos * sin_lon, latitude.sin];
				let mut landform = terrain.landform(position, if step == 1 { latitude.pixel } else { coarse });
				if let Some(water) = &mut water {
					water.shape(position, latitude.pixel, &mut landform);
				}
				if coast::is_near(landform.height, latitude.pixel) {
					let pixel = latitude.pixel.max(COARSE_PIXEL);
					let hardness = rock_at(Spot::anywhere(terrain.seed, position, pixel)).hardness;
					landform.coast = coast::resistance(terrain.seed, position, pixel, hardness, &landform);
				}
				landform.dunes = dunes::cover(terrain.seed, position, latitude.pixel, &landform);
				[
					landform.height,
					landform.hills,
					landform.crags,
					landform.continent,
					landform.rain_shadow,
					landform.cut,
					landform.buried,
					landform.coast,
					landform.drowned,
					landform.dunes,
				]
			}));
		}
		Self { values, width, step }
	}

	/// For the pixels `columns` of row `py`, the landform and the change of its
	/// height from one pixel to the next, to the right and down. Both may reach
	/// one pixel outside of the tile.
	pub fn row(&self, py: i32, columns: Range<i32>) -> Vec<(Landform, f64, f64)> {
		let step = f64::from(self.step);
		let (j, weights, slopes) = self.taps(py);
		let column = |i: usize, taps: &[f64; 4]| -> Values {
			let mut sum = [0.0; FIELDS];
			for (k, weight) in taps.iter().enumerate() {
				let value = &self.values[(j + k) * self.width + i];
				for n in 0..FIELDS {
					sum[n] += value[n] * weight;
				}
			}
			sum
		};
		let points: Vec<(Values, f64)> = (0..self.width)
			.map(|i| (column(i, &weights), column(i, &slopes)[0]))
			.collect();

		columns
			.map(|px| {
				let (i, weights, slopes) = self.taps(px);
				let mut sum = [0.0; FIELDS];
				let (mut right, mut down) = (0.0, 0.0);
				for k in 0..4 {
					let (value, slope) = &points[i + k];
					for n in 0..FIELDS {
						sum[n] += value[n] * weights[k];
					}
					right += value[0] * slopes[k];
					down += slope * weights[k];
				}
				let landform = Landform {
					height: sum[0],
					hills: sum[1].max(0.0),
					crags: sum[2].max(0.0),
					continent: sum[3],
					rain_shadow: sum[4],
					cut: sum[5],
					buried: sum[6].clamp(0.0, 1.0),
					coast: sum[7],
					drowned: sum[8].clamp(0.0, 1.0),
					dunes: sum[9].clamp(0.0, 1.0),
				};
				(landform, right / step, down / step)
			})
			.collect()
	}

	/// For a pixel, the first of the four grid points around it, their weights
	/// in a cubic B-spline, and in the derivative of that spline.
	///
	/// A B-spline smooths the values slightly, but its slope changes smoothly from
	/// one grid cell to the next. The gullies follow that slope, and with a spline
	/// through the values itself they would bend at every line of the grid.
	fn taps(&self, pixel: i32) -> (usize, [f64; 4], [f64; 4]) {
		let step = self.step.cast_signed();
		let first = usize::try_from(pixel.div_euclid(step) + i32::from(MARGIN) - 1)
			.expect("pixels are at most one outside of the tile");
		if self.step == 1 {
			return (first, [0.0, 1.0, 0.0, 0.0], [-0.5, 0.0, 0.5, 0.0]);
		}
		let t = (f64::from(pixel.rem_euclid(step)) + 0.5) / f64::from(self.step);
		let (t2, t3, rest) = (t * t, t * t * t, 1.0 - t);
		(
			first,
			[
				rest * rest * rest / 6.0,
				(3.0 * t3 - 6.0 * t2 + 4.0) / 6.0,
				(-3.0 * t3 + 3.0 * t2 + 3.0 * t + 1.0) / 6.0,
				t3 / 6.0,
			],
			[
				-rest * rest / 2.0,
				(3.0 * t2 - 4.0 * t) / 2.0,
				(-3.0 * t2 + 2.0 * t + 1.0) / 2.0,
				t2 / 2.0,
			],
		)
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::TileCoord;

	use super::*;

	/// What the grid gives is what the terrain is, at every distance between points.
	#[test]
	fn interpolation_is_close_to_the_terrain() {
		let terrain = Terrain::new(1);
		for (level, step) in [(8, 1), (11, 2), (12, 4), (15, 32)] {
			let scale = 1 << (level - 8);
			let coord = TileCoord::new(level, 85 * scale, 113 * scale).unwrap();
			let projection = Projection::new(&coord, 256);
			let landforms = Landforms::new(&terrain, &projection, 256, COARSE_PIXEL, 4.0, None);
			assert_eq!(landforms.step, step, "at level {level}");
			for py in [-1, 0, 77, 255, 256] {
				let latitude = projection.latitude(f64::from(py) + 0.5);
				for (px, (landform, ..)) in (-1..257).zip(landforms.row(py, -1..257)) {
					let (sin_lon, cos_lon) = projection.longitude(f64::from(px) + 0.5).sin_cos();
					let position = [latitude.cos * cos_lon, latitude.cos * sin_lon, latitude.sin];
					let exact = terrain.landform(position, latitude.pixel).height;
					let error = (landform.height - exact).abs();
					assert!(error < 10.0, "{error} m off at level {level}, pixel {px}, {py}");
				}
			}
		}
	}
}
