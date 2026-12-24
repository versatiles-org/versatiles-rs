//! The noises that shape and colour a tile, with their broad octaves on a coarse grid.
//!
//! Close to the ground, most octaves of a noise hardly change from pixel to pixel.
//! Computing them at a few points and interpolating saves most of the noise. The grid
//! is aligned to the tile's edges and reaches beyond them, and which octaves are on it
//! depends on the zoom level alone. So adjacent tiles fit together.

use std::cell::{Cell, OnceCell};

use super::{
	Projection,
	noise::{Fractal, Start},
	terrain::COARSE_PIXEL,
};

/// Distance between grid points in pixels. Divides every tile size.
const STEP: u8 = 8;

/// Octaves are on the grid if they have at least this many grid points per wavelength.
const POINTS: f64 = 4.0;

/// Grid points outside of the tile on every side. Enough to interpolate the pixels
/// right next to the tile as well.
const MARGIN: u8 = 2;

/// Upper limit of [`Fractal::stream`] for the fractals on a grid.
const STREAMS: usize = 64;

/// The only fine noise of a sketch. Everything takes its details from here.
const TEXTURE: Fractal = Fractal {
	stream: 63,
	frequency: 1.0,
	gain: 0.62,
	octaves: 40,
};

/// Pixel size, in planet radii, that is fine enough for the shapes of continents: 130 km.
const CONTINENTAL: f64 = 0.02;

/// The grids of a tile, one for every fractal, computed when first needed.
pub struct Grids {
	seed: u64,
	projection: Projection,
	/// Grid points per row. The first is [`MARGIN`] steps outside of the tile.
	width: usize,
	by_stream: Vec<OnceCell<Grid>>,
	/// In a sketch, the first octave of [`TEXTURE`] that is not on a grid.
	texture: Option<Start>,
	/// Pixel size that separates the landforms from their details, in planet radii.
	pub coarse: f64,
	/// Weights of the four points around a pixel, by its distance from the second one.
	taps: [[f64; 4]; STEP as usize],
}

struct Grid {
	/// The row of pixels that `across` is for.
	row: Cell<Option<i32>>,
	/// The grid interpolated down to that row.
	across: Vec<Cell<f64>>,
	/// Only what pixels of this size cannot show is on it.
	coarse: f64,
	values: Vec<f64>,
	/// The first octave that is not on the grid.
	rest: Start,
}

impl Grids {
	/// A `sketch` looks similar, but is much faster to compute: all noises have the
	/// same octaves that are too fine for the grid.
	pub fn new(seed: u64, projection: &Projection, tile_size: u32, sketch: bool) -> Self {
		let shortest = Self::shortest(projection);
		// Landforms with this pixel size have waves of at least 32 pixels, as the grid has.
		// But at the lowest zoom levels, these are not enough for the continents.
		let coarse = (shortest / 2.0).min(CONTINENTAL.max(4.0 * projection.radians_per_pixel));
		Self {
			texture: sketch.then(|| TEXTURE.start(TEXTURE.octaves_down_to(shortest)).normalized()),
			coarse: if sketch { coarse.max(COARSE_PIXEL) } else { COARSE_PIXEL },
			seed,
			projection: *projection,
			width: tile_size as usize / usize::from(STEP) + 1 + 2 * usize::from(MARGIN),
			by_stream: (0..STREAMS).map(|_| OnceCell::new()).collect(),
			taps: std::array::from_fn(|pixel| weights((pixel as f64 + 0.5) / f64::from(STEP))),
		}
	}

	/// The shortest wavelength on a grid. Pixels are largest at the equator, so
	/// everywhere else there are even more points.
	fn shortest(projection: &Projection) -> f64 {
		POINTS * f64::from(STEP) * projection.radians_per_pixel
	}

	/// The fine noise of a sketch at a pixel, otherwise 0.
	pub fn texture(&self, position: [f64; 3], pixel: f64) -> f64 {
		self.texture.map_or(0.0, |start| {
			TEXTURE.detail_from(&start, self.seed, position, pixel, f64::INFINITY)
		})
	}

	fn grid(&self, fractal: &Fractal, coarse: f64) -> Grid {
		let octaves = fractal.octaves_down_to(Self::shortest(&self.projection));
		let offset = |index: usize| (index as f64 - f64::from(MARGIN)) * f64::from(STEP);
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
					fractal.broad(self.seed, position, octaves, coarse)
				}));
			}
		}
		Grid {
			row: Cell::new(None),
			across: vec![Cell::new(0.0); self.width],
			coarse,
			values,
			rest: fractal.start(octaves),
		}
	}

	/// The value of the grid at a pixel, which may be a few outside of the tile.
	fn interpolate(&self, grid: &Grid, (px, py): (i32, i32)) -> f64 {
		if grid.values.is_empty() {
			return 0.0;
		}
		// Pixels are asked for row by row, so most of the work is done once per row.
		if grid.row.get() != Some(py) {
			let (first, down) = self.taps(py);
			for (i, value) in grid.across.iter().enumerate() {
				value.set(
					(0..4)
						.map(|j| down[j] * grid.values[(first + j) * self.width + i])
						.sum(),
				);
			}
			grid.row.set(Some(py));
		}
		let (first, across) = self.taps(px);
		let points = &grid.across[first..first + 4];
		across[0] * points[0].get()
			+ across[1] * points[1].get()
			+ across[2] * points[2].get()
			+ across[3] * points[3].get()
	}

	/// The first of the four grid points around a pixel, and their weights.
	fn taps(&self, pixel: i32) -> (usize, &[f64; 4]) {
		let pixel =
			usize::try_from(pixel + i32::from(MARGIN * STEP)).expect("pixels are at most a grid step outside of the tile");
		(pixel / usize::from(STEP) - 1, &self.taps[pixel % usize::from(STEP)])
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
	grids: Option<(&'a Grids, (i32, i32))>,
	/// The fine noise of a sketch here, from [`Grids::texture`].
	texture: f64,
}

impl<'a> Spot<'a> {
	/// Any place, where every octave is computed.
	pub fn anywhere(seed: u64, position: [f64; 3], pixel: f64) -> Self {
		Self {
			seed,
			position,
			pixel,
			grids: None,
			texture: 0.0,
		}
	}

	/// The pixel `at` of the tile that `grids` are for. `texture` is from [`Grids::texture`].
	pub fn in_tile(grids: &'a Grids, at: (i32, i32), position: [f64; 3], pixel: f64, texture: f64) -> Self {
		Self {
			seed: grids.seed,
			position,
			pixel,
			grids: Some((grids, at)),
			texture,
		}
	}

	/// Whether this is a pixel of a sketch, where slow details are left out.
	pub fn is_sketch(&self) -> bool {
		self.grids.is_some_and(|(grids, _)| grids.texture.is_some())
	}

	/// In a sketch, the same pixel with only the noise that is on the grids.
	pub fn without_texture(self) -> Self {
		Self { texture: 0.0, ..self }
	}

	/// Pixel size that separates the landforms from their details, in planet radii.
	pub fn coarse(&self) -> f64 {
		self.grids.map_or(COARSE_PIXEL, |(grids, _)| grids.coarse)
	}

	/// The value of [`Fractal::smooth`] here, or in a tile, one very close to it.
	pub fn smooth(&self, fractal: &Fractal) -> f64 {
		self.detail(fractal, f64::INFINITY)
	}

	/// The same for [`Fractal::detail`]. `coarse` must not change within a tile.
	pub fn detail(&self, fractal: &Fractal, coarse: f64) -> f64 {
		let Self {
			seed, position, pixel, ..
		} = *self;
		let on_grid = self
			.grids
			.and_then(|(grids, at)| Some((grids, at, grids.by_stream.get(usize::try_from(fractal.stream).ok()?)?)));
		let Some((grids, at, cell)) = on_grid else {
			return fractal.detail(seed, position, pixel, coarse);
		};
		let grid = cell.get_or_init(|| grids.grid(fractal, coarse));
		debug_assert!(grid.coarse.total_cmp(&coarse).is_eq(), "one grid cannot hold both");
		let broad = grids.interpolate(grid, at);
		if grids.texture.is_some() {
			return broad + grid.rest.strength(fractal, pixel, coarse) * self.texture;
		}
		broad + fractal.detail_from(&grid.rest, seed, position, pixel, coarse)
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

	/// The largest errors of the noise and of its details at some pixels in a tile and next to it.
	fn errors(level: u8, tile_size: i32) -> (f64, f64) {
		const COARSE: f64 = 1e-3;
		let scale = f64::from(level).exp2();
		let mut worst: (f64, f64) = (0.0, 0.0);
		for (x, y) in [(0.33, 0.44), (0.71, 0.05), (0.02, 0.62)] {
			#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a tile index")]
			let coord = TileCoord::new(level, (x * scale) as u32, (y * scale) as u32).unwrap();
			let size = tile_size.cast_unsigned();
			let projection = Projection::new(&coord, size);
			let (whole, details) = (
				Grids::new(7, &projection, size, false),
				Grids::new(7, &projection, size, false),
			);
			for py in [-1, 0, 1, 77, tile_size - 1, tile_size] {
				let latitude = projection.latitude(f64::from(py) + 0.5);
				for px in -1..=tile_size {
					let (sin_lon, cos_lon) = projection.longitude(f64::from(px) + 0.5).sin_cos();
					let position = [latitude.cos * cos_lon, latitude.cos * sin_lon, latitude.sin];
					let pixel = latitude.pixel;
					let spot = |grids| Spot::in_tile(grids, (px, py), position, pixel, 0.0);
					let exact = FRACTAL.smooth(7, position, pixel);
					worst.0 = worst.0.max((spot(&whole).smooth(&FRACTAL) - exact).abs());
					let exact = FRACTAL.detail(7, position, pixel, COARSE);
					worst.1 = worst.1.max((spot(&details).detail(&FRACTAL, COARSE) - exact).abs());
				}
			}
		}
		worst
	}

	#[test]
	fn a_tile_has_the_same_noise_as_any_place() {
		for (level, tile_size) in [(0, 256), (2, 512), (6, 512), (10, 256), (14, 512), (19, 512)] {
			let (whole, details) = errors(level, tile_size);
			assert!(
				whole < 0.01 && details < 0.01,
				"{whole} and {details} off at level {level}"
			);
		}
	}
}
