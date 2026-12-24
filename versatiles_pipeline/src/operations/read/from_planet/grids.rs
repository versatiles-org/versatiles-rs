//! The noises that colour a tile, with their broad octaves on a coarse grid.
//!
//! Close to the ground, most octaves of a noise hardly change from pixel to pixel.
//! Computing them at a few points and interpolating saves most of the noise. The grid
//! is aligned to the tile's edges and reaches beyond them, and which octaves are on it
//! depends on the zoom level alone. So adjacent tiles fit together.

use std::cell::OnceCell;

use super::{
	Projection,
	noise::{Fractal, Start},
};

/// Distance between grid points in pixels. Divides every tile size.
const STEP: u8 = 8;

/// Octaves are on the grid if they have at least this many grid points per wavelength.
const POINTS: f64 = 4.0;

/// Upper limit of [`Fractal::stream`] for the fractals on a grid.
const STREAMS: usize = 64;

/// The grids of a tile, one for every fractal, computed when first needed.
pub struct Grids {
	seed: u64,
	projection: Projection,
	/// Grid points per row, one of them to the left of the tile and two to the right.
	width: usize,
	by_stream: Vec<OnceCell<Grid>>,
	/// Weights of the four points around a pixel, by its distance from the second one.
	taps: [[f64; 4]; STEP as usize],
}

struct Grid {
	values: Vec<f64>,
	/// The first octave that is not on the grid.
	rest: Start,
}

impl Grids {
	pub fn new(seed: u64, projection: &Projection, tile_size: u32) -> Self {
		Self {
			seed,
			projection: *projection,
			width: tile_size as usize / usize::from(STEP) + 3,
			by_stream: (0..STREAMS).map(|_| OnceCell::new()).collect(),
			taps: std::array::from_fn(|pixel| weights((pixel as f64 + 0.5) / f64::from(STEP))),
		}
	}

	fn grid(&self, fractal: &Fractal) -> Grid {
		// Pixels are largest at the equator, so everywhere else there are even more points.
		let shortest = POINTS * f64::from(STEP) * self.projection.radians_per_pixel;
		let octaves = fractal.octaves_down_to(shortest);
		let offset = |index: usize| (index as f64 - 1.0) * f64::from(STEP);
		let mut values = Vec::new();
		if octaves > 0 {
			values.reserve_exact(self.width * self.width);
			let columns: Vec<(f64, f64)> = (0..self.width)
				.map(|i| self.projection.longitude(offset(i)).sin_cos())
				.collect();
			for j in 0..self.width {
				let latitude = self.projection.latitude(offset(j));
				values.extend(columns.iter().map(|(sin_lon, cos_lon)| {
					let position = [latitude.cos * cos_lon, latitude.cos * sin_lon, latitude.sin];
					fractal.broad(self.seed, position, octaves)
				}));
			}
		}
		Grid {
			values,
			rest: fractal.start(octaves),
		}
	}

	/// The value of the grid at a pixel of the tile.
	fn interpolate(&self, values: &[f64], (px, py): (usize, usize)) -> f64 {
		if values.is_empty() {
			return 0.0;
		}
		let split = |pixel: usize| (pixel / usize::from(STEP), &self.taps[pixel % usize::from(STEP)]);
		let ((i, across), (j, down)) = (split(px), split(py));
		(0..4)
			.map(|row| {
				let first = (j + row) * self.width + i;
				let points = &values[first..first + 4];
				down[row]
					* points
						.iter()
						.zip(across)
						.map(|(value, weight)| value * weight)
						.sum::<f64>()
			})
			.sum()
	}
}

/// Weights of four points in a row for a place between the second and the third, `t`
/// of the way: a Catmull-Rom spline, which goes through the points without a kink.
fn weights(t: f64) -> [f64; 4] {
	let (t2, t3) = (t * t, t * t * t);
	[
		-0.5 * t3 + t2 - 0.5 * t,
		1.5 * t3 - 2.5 * t2 + 1.0,
		-1.5 * t3 + 2.0 * t2 + 0.5 * t,
		0.5 * t3 - 0.5 * t2,
	]
}

/// A place where noises are looked up.
#[derive(Clone, Copy)]
pub struct Spot<'a> {
	pub seed: u64,
	/// Position on the unit sphere.
	pub position: [f64; 3],
	/// Size of a pixel in planet radii.
	pub pixel: f64,
	/// The grids of the tile it is in, and which pixel it is.
	grids: Option<(&'a Grids, (usize, usize))>,
}

impl<'a> Spot<'a> {
	/// Any place, where every octave is computed.
	pub fn anywhere(seed: u64, position: [f64; 3], pixel: f64) -> Self {
		Self {
			seed,
			position,
			pixel,
			grids: None,
		}
	}

	/// The pixel `at` of the tile that `grids` are for.
	pub fn in_tile(grids: &'a Grids, at: (usize, usize), position: [f64; 3], pixel: f64) -> Self {
		Self {
			seed: grids.seed,
			position,
			pixel,
			grids: Some((grids, at)),
		}
	}

	/// The value of [`Fractal::smooth`] here, or in a tile, one very close to it.
	pub fn smooth(&self, fractal: &Fractal) -> f64 {
		let Self {
			seed, position, pixel, ..
		} = *self;
		let on_grid = self
			.grids
			.and_then(|(grids, at)| Some((grids, at, grids.by_stream.get(usize::try_from(fractal.stream).ok()?)?)));
		let Some((grids, at, cell)) = on_grid else {
			return fractal.smooth(seed, position, pixel);
		};
		let grid = cell.get_or_init(|| grids.grid(fractal));
		grids.interpolate(&grid.values, at) + fractal.smooth_from(&grid.rest, seed, position, pixel)
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::TileCoord;

	use super::*;

	const FRACTAL: Fractal = Fractal {
		stream: 1,
		frequency: 3.5,
		gain: 0.6,
		octaves: 24,
	};

	/// The largest error at some pixels of a tile, among them those along its edges.
	fn error(level: u8, tile_size: u32) -> f64 {
		let scale = f64::from(level).exp2();
		let mut worst: f64 = 0.0;
		for (x, y) in [(0.33, 0.44), (0.71, 0.05), (0.02, 0.62)] {
			#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a tile index")]
			let coord = TileCoord::new(level, (x * scale) as u32, (y * scale) as u32).unwrap();
			let projection = Projection::new(&coord, tile_size);
			let grids = Grids::new(7, &projection, tile_size);
			for py in [0, 1, 77, tile_size - 1] {
				let latitude = projection.latitude(f64::from(py) + 0.5);
				for (px, x) in (0..tile_size).enumerate() {
					let (sin_lon, cos_lon) = projection.longitude(f64::from(x) + 0.5).sin_cos();
					let position = [latitude.cos * cos_lon, latitude.cos * sin_lon, latitude.sin];
					let spot = Spot::in_tile(&grids, (px, py as usize), position, latitude.pixel);
					let exact = FRACTAL.smooth(7, position, latitude.pixel);
					worst = worst.max((spot.smooth(&FRACTAL) - exact).abs());
				}
			}
		}
		worst
	}

	#[test]
	fn a_tile_has_the_same_noise_as_any_place() {
		for (level, tile_size) in [(0, 256), (2, 512), (6, 512), (10, 256), (14, 512), (19, 512)] {
			let error = error(level, tile_size);
			assert!(error < 0.01, "{error} off at level {level}");
		}
	}
}
