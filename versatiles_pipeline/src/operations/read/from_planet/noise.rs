//! Gradient noise in three dimensions, and the fractal sums built from it.
//!
//! Everything here is a pure function of a seed and a position, so any tile can
//! be computed on its own and still fits the tiles around it.
//!
//! The positions are `f64`: on a unit sphere, `f32` resolves only about half a
//! meter of an Earth-sized planet, which shows as steps at high zoom levels.

use std::f64::consts::TAU;

/// The mean of [`ridge`] over all positions, measured. Subtracting it keeps the
/// average height the same whether or not an octave is fine enough to be left out.
const RIDGE_MEAN: f64 = 0.52;

/// Shape of a fractal sum of noise octaves, each twice as fine as the one before.
#[derive(Clone, Copy, Debug)]
pub struct Fractal {
	/// Tells apart the fractals of one planet.
	pub stream: u64,
	/// Noise cells per planet radius in the first octave.
	pub frequency: f64,
	/// Amplitude of an octave relative to the one before.
	pub gain: f64,
	/// Upper limit of the number of octaves.
	pub octaves: u32,
}

impl Fractal {
	/// Sum of plain noise octaves, around zero. The first octave has amplitude 1.
	///
	/// Octaves too fine for pixels of size `pixel` fade out, so a lower zoom level
	/// shows a smoothed version of a higher one rather than aliased noise.
	pub fn smooth(&self, seed: u64, position: [f64; 3], pixel: f64) -> f64 {
		let mut sum = 0.0;
		let mut amplitude = 1.0;
		self.each_octave(seed, position, pixel, |value, visibility| {
			sum += value * amplitude * visibility;
			amplitude *= self.gain;
		});
		sum
	}

	/// Sum of ridged noise octaves, around zero. The first octave has amplitude 1.
	///
	/// Each octave is scaled by the heights of all those before, so ridges are
	/// rugged and valleys smooth. That scale, in 0..=1, is returned as well, for
	/// anything finer that is added to the ridges.
	pub fn ridged(&self, seed: u64, position: [f64; 3], pixel: f64) -> (f64, f64) {
		let mut sum = 0.0;
		let mut amplitude = 1.0;
		let mut weight = 1.0;
		self.each_octave(seed, position, pixel, |value, visibility| {
			let ridge = ridge(value);
			sum += (ridge - RIDGE_MEAN) * weight * amplitude * visibility;
			weight = (weight * ridge * 2.0).min(1.0);
			amplitude *= self.gain;
		});
		(sum, weight)
	}

	/// The part of [`smooth`](Self::smooth) that pixels of size `pixel` can show,
	/// but those of size `coarse` cannot.
	pub fn detail(&self, seed: u64, position: [f64; 3], pixel: f64, coarse: f64) -> f64 {
		let mut sum = 0.0;
		let mut frequency = self.frequency;
		let mut position = position.map(|v| v * frequency);
		let mut amplitude = 1.0;
		for octave in 0..self.octaves {
			let visible = visibility(1.0 / frequency, pixel);
			if visible <= 0.0 {
				break;
			}
			let share = visible - visibility(1.0 / frequency, coarse);
			if share > 0.0 {
				sum += noise(self.octave_seed(seed, octave), position) * amplitude * share;
			}
			position = rotate(position).map(|v| v * 2.0);
			frequency *= 2.0;
			amplitude *= self.gain;
		}
		sum
	}

	/// How many octaves have at least this wavelength, in planet radii.
	pub fn octaves_down_to(&self, wavelength: f64) -> u32 {
		(0..self.octaves)
			.find(|octave| 1.0 / (self.frequency * f64::from(*octave).exp2()) < wavelength)
			.unwrap_or(self.octaves)
	}

	/// The first `octaves` of [`detail`](Self::detail), for pixels that show all of them.
	pub fn broad(&self, seed: u64, position: [f64; 3], octaves: u32, coarse: f64) -> f64 {
		let mut sum = 0.0;
		let mut position = position.map(|v| v * self.frequency);
		let (mut wavelength, mut amplitude) = (1.0 / self.frequency, 1.0);
		for octave in 0..octaves {
			let share = 1.0 - visibility(wavelength, coarse);
			if share > 0.0 {
				sum += noise(self.octave_seed(seed, octave), position) * amplitude * share;
			}
			position = rotate(position).map(|v| v * 2.0);
			wavelength *= 0.5;
			amplitude *= self.gain;
		}
		sum
	}

	/// Where to continue after the first `octave` octaves.
	pub fn start(&self, octave: u32) -> Start {
		let mut axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]].map(|axis| axis.map(|v| v * self.frequency));
		let (mut wavelength, mut amplitude) = (1.0 / self.frequency, 1.0);
		for _ in 0..octave {
			axes = axes.map(|axis| rotate(axis).map(|v| v * 2.0));
			wavelength *= 0.5;
			amplitude *= self.gain;
		}
		Start {
			octave,
			axes,
			wavelength,
			amplitude,
		}
	}

	/// The part of [`detail`](Self::detail) that [`broad`](Self::broad) leaves out.
	pub fn detail_from(&self, start: &Start, seed: u64, position: [f64; 3], pixel: f64, coarse: f64) -> f64 {
		let mut sum = 0.0;
		let [x, y, z] = start.axes;
		let mut position = [0, 1, 2].map(|i| position[0] * x[i] + position[1] * y[i] + position[2] * z[i]);
		let (mut wavelength, mut amplitude) = (start.wavelength, start.amplitude);
		for octave in start.octave..self.octaves {
			let visible = visibility(wavelength, pixel);
			if visible <= 0.0 {
				break;
			}
			let share = visible - visibility(wavelength, coarse);
			if share > 0.0 {
				sum += noise(self.octave_seed(seed, octave), position) * amplitude * share;
			}
			position = rotate(position).map(|v| v * 2.0);
			wavelength *= 0.5;
			amplitude *= self.gain;
		}
		sum
	}

	fn octave_seed(&self, seed: u64, octave: u32) -> u64 {
		mix(seed ^ mix((self.stream << 32) | u64::from(octave)))
	}

	/// Calls `add` with the noise value and the visibility, in 0..=1, of every
	/// octave that pixels of size `pixel` can show.
	fn each_octave(&self, seed: u64, position: [f64; 3], pixel: f64, mut add: impl FnMut(f64, f64)) {
		let mut position = position.map(|v| v * self.frequency);
		let mut wavelength = 1.0 / self.frequency;
		for octave in 0..self.octaves {
			let visibility = visibility(wavelength, pixel);
			if visibility <= 0.0 {
				break;
			}
			add(noise(self.octave_seed(seed, octave), position), visibility);
			position = rotate(position).map(|v| v * 2.0);
			wavelength *= 0.5;
		}
	}
}

/// An octave of a [`Fractal`] to start with, see [`Fractal::start`].
#[derive(Clone, Copy, Debug)]
pub struct Start {
	octave: u32,
	/// Where the three axes of the planet point to in the lattice of the octave.
	axes: [[f64; 3]; 3],
	wavelength: f64,
	amplitude: f64,
}

/// Gullies that run down a slope, each octave branching off the one before.
///
/// This stands in for erosion, which is a process no tile could compute alone:
/// water has shaped terrain so that its small forms follow its large ones.
#[derive(Clone, Copy, Debug)]
pub struct Gullies {
	/// Tells them apart from the fractals of the planet.
	pub stream: u64,
	/// Distance between the gullies of the first octave, in planet radii.
	pub wavelength: f64,
	/// How steep the sides of a gully are, relative to the slope it runs down.
	pub strength: f64,
	/// Upper limit of the number of octaves.
	pub octaves: u32,
}

impl Gullies {
	/// Height to add at a position on the unit sphere, in planet radii, around zero.
	///
	/// `slope` is the gradient of the terrain there, pointing uphill along the
	/// surface. It must not depend on `pixel`, or the gullies would turn from
	/// one zoom level to the next.
	pub fn height(&self, seed: u64, position: [f64; 3], pixel: f64, mut slope: [f64; 3]) -> f64 {
		let mut sum = 0.0;
		let mut wavelength = self.wavelength;
		for octave in 0..self.octaves {
			let visibility = visibility(wavelength, pixel);
			let steepness = dot(slope, slope).sqrt();
			if visibility <= 0.0 || steepness < 1e-6 {
				break;
			}
			// Shorter than 1 on gentle slopes, which widens the gullies there. A unit
			// vector would turn abruptly around every summit and hollow, and draw a star.
			let across = cross(position, slope).map(|v| v / (steepness + GENTLE));
			let seed = mix(seed ^ mix((self.stream << 32) | u64::from(octave)));
			let (sin, cos) = stripes(seed, position.map(|v| v / (wavelength * CELL)), across);
			// Water cuts steep terrain deeper, but not without limit.
			let side = self.strength * steepness / (1.0 + steepness);
			sum += side * wavelength / TAU * cos * visibility;
			slope = [0, 1, 2].map(|i| slope[i] - across[i] * side * sin);
			wavelength *= 0.5;
		}
		sum
	}
}

/// Size of a noise cell of [`stripes`] in wavelengths, about how long a gully is.
pub const CELL: f64 = 1.6;

/// Below about this slope, gullies become wider and lose their direction.
const GENTLE: f64 = 0.04;

/// Sine and cosine of waves that proceed along the vector `across`, with
/// [`CELL`] waves per cell if its length is 1. Their phase is random and changes from cell to cell.
pub fn stripes(seed: u64, position: [f64; 3], across: [f64; 3]) -> (f64, f64) {
	let (cell, near) = split(position);
	let ease = near.map(fade);
	let mut sum = (0.0, 0.0);
	for corner in 0..8u8 {
		let offset = [corner & 1, (corner >> 1) & 1, corner >> 2];
		let weight: f64 = (0..3)
			.map(|i| if offset[i] == 1 { ease[i] } else { 1.0 - ease[i] })
			.product();
		let distance = dot([0, 1, 2].map(|i| near[i] - f64::from(offset[i])), across);
		let phase = (hash_corner(seed, cell, offset) >> 32) as f64 / f64::from(u32::MAX);
		let (sin, cos) = ((distance * CELL + phase) * TAU).sin_cos();
		sum.0 += weight * sin;
		sum.1 += weight * cos;
	}
	sum
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
	a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
	[
		a[1] * b[2] - a[2] * b[1],
		a[2] * b[0] - a[0] * b[2],
		a[0] * b[1] - a[1] * b[0],
	]
}

/// How much of a wave pixels of size `pixel` show: from nothing at 2 pixels per
/// wavelength to all of it at 4.
pub fn visibility(wavelength: f64, pixel: f64) -> f64 {
	let pixels = wavelength / pixel;
	// The logarithm is slow, and only one octave of a fractal needs it.
	if pixels >= 4.0 {
		1.0
	} else if pixels <= 2.0 {
		0.0
	} else {
		smoothstep(pixels.log2() - 1.0)
	}
}

/// A cubic ease from 0 at `t <= 0` to 1 at `t >= 1`.
pub fn smoothstep(t: f64) -> f64 {
	let t = t.clamp(0.0, 1.0);
	t * t * (3.0 - 2.0 * t)
}

/// Turns noise into a crest of height 1 where the noise is zero. The crest is
/// slightly rounded, since a sharp one is a visible line at high zoom levels.
fn ridge(value: f64) -> f64 {
	let crest = (1.0 - 1.6 * (value.hypot(0.03) - 0.03)).max(0.0);
	crest * crest
}

/// Turns the lattice of the next octave against this one. Otherwise the zeros
/// that gradient noise has at every lattice point would coincide.
fn rotate([x, y, z]: [f64; 3]) -> [f64; 3] {
	[
		0.8 * y + 0.6 * z,
		-0.8 * x + 0.36 * y - 0.48 * z,
		-0.6 * x - 0.48 * y + 0.64 * z,
	]
}

/// Finalizer of SplitMix64, which spreads every input bit over the output.
fn mix(value: u64) -> u64 {
	let value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
	let value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
	value ^ (value >> 31)
}

/// The lattice cell a position is in, and where in that cell it is.
fn split(position: [f64; 3]) -> ([u64; 3], [f64; 3]) {
	let floor = position.map(f64::floor);
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a lattice index far below 2^63; its sign bits are only hashed"
	)]
	let cell = floor.map(|v| v as i64 as u64);
	(cell, [0, 1, 2].map(|i| position[i] - floor[i]))
}

/// Random bits for the corner of a cell at `offset`.
fn hash_corner(seed: u64, cell: [u64; 3], offset: [u8; 3]) -> u64 {
	let [x, y, z] = [0, 1, 2].map(|i| cell[i].wrapping_add(u64::from(offset[i])));
	mix(
		seed
			^ x.wrapping_mul(0x9e37_79b9_7f4a_7c15)
			^ y.wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
			^ z.wrapping_mul(0x1656_67b1_9e37_79f9),
	)
}

/// Calls `visit` for one random point in each of the 27 cells around a position:
/// with the way from the point to the position, three random numbers in 0..=1 that
/// belong to the point, and its identity. So all points closer than 1 are visited.
pub fn scattered(seed: u64, stream: u64, position: [f64; 3], mut visit: impl FnMut([f64; 3], [f64; 3], u64)) {
	let seed = mix(seed ^ mix(stream << 32));
	let (cell, near) = split(position);
	let first = cell.map(|v| v.wrapping_sub(1));
	// Three random numbers of 21 bits.
	let numbers = |bits: u64| [0, 21, 42].map(|shift| ((bits >> shift) & 0x1f_ffff) as f64 / f64::from(0x1f_ffff));
	for index in 0..27u8 {
		let offset = [index % 3, index / 3 % 3, index / 9];
		let hash = hash_corner(seed, first, offset);
		let point = numbers(hash);
		let way = [0, 1, 2].map(|i| near[i] + 1.0 - f64::from(offset[i]) - point[i]);
		if dot(way, way) < 1.0 {
			visit(way, numbers(mix(hash)), hash);
		}
	}
}

/// A random number in 0..=1 for the thing number `index`.
pub fn random(seed: u64, stream: u64, index: u32) -> f64 {
	let hash = mix(seed ^ mix((stream << 32) | u64::from(index)));
	(hash >> 32) as f64 / f64::from(u32::MAX)
}

/// The ease of Perlin's noise, whose first two derivatives are 0 at both ends.
fn fade(t: f64) -> f64 {
	t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Perlin's gradient noise: smooth, about -1..=1, zero at every lattice point.
fn noise(seed: u64, position: [f64; 3]) -> f64 {
	let (cell, near) = split(position);
	let [u, v, w] = near.map(fade);
	let corner = |dx: u8, dy: u8, dz: u8| {
		gradient(
			hash_corner(seed, cell, [dx, dy, dz]),
			near[0] - f64::from(dx),
			near[1] - f64::from(dy),
			near[2] - f64::from(dz),
		)
	};
	let edge = |dy: u8, dz: u8| lerp(corner(0, dy, dz), corner(1, dy, dz), u);
	let face = |dz: u8| lerp(edge(0, dz), edge(1, dz), v);
	lerp(face(0), face(1), w)
}

/// Dot product of `(x, y, z)` with one of the 12 directions to the edges of a
/// cube, 4 of them twice, picked by the top bits of `hash`.
fn gradient(hash: u64, x: f64, y: f64, z: f64) -> f64 {
	let index = hash >> 60;
	let first = if index < 8 { x } else { y };
	let second = match index {
		0..4 => y,
		12 | 14 => x,
		_ => z,
	};
	(if index & 1 == 0 { first } else { -first }) + (if index & 2 == 0 { second } else { -second })
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
	a + (b - a) * t
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Positions spread over several lattice cells.
	fn positions() -> impl Iterator<Item = [f64; 3]> {
		(0..20_000).map(|i| {
			let i = f64::from(i);
			[
				(i * 0.754_877_666).fract() * 40.0 - 20.0,
				(i * 0.569_840_291).fract() * 40.0 - 20.0,
				(i * 0.438_579_021).fract() * 40.0 - 20.0,
			]
		})
	}

	#[test]
	fn noise_is_centered_and_bounded() {
		let values: Vec<f64> = positions().map(|p| noise(7, p)).collect();
		let mean = values.iter().sum::<f64>() / values.len() as f64;
		assert!(mean.abs() < 0.01, "mean {mean}");
		assert!(values.iter().all(|v| v.abs() <= 1.1));
		assert!(values.iter().any(|v| *v > 0.6) && values.iter().any(|v| *v < -0.6));
	}

	#[test]
	fn noise_is_continuous_across_cells() {
		for p in positions().take(1000) {
			let x = p[0].floor();
			let below = noise(7, [x - 1e-9, p[1], p[2]]);
			let above = noise(7, [x + 1e-9, p[1], p[2]]);
			assert!((below - above).abs() < 1e-6, "jump at {p:?}");
		}
	}

	#[test]
	fn ridge_mean_is_the_mean_of_ridges() {
		let mean = positions().map(|p| ridge(noise(7, p))).sum::<f64>() / 20_000.0;
		assert!((mean - RIDGE_MEAN).abs() < 0.02, "mean {mean}");
	}

	#[test]
	fn smooth_noise_is_its_coarse_part_and_its_detail() {
		let fractal = Fractal {
			stream: 1,
			frequency: 1.0,
			gain: 0.5,
			octaves: 30,
		};
		for p in positions().take(100) {
			let whole = fractal.smooth(7, p, 1e-3);
			let parts = fractal.smooth(7, p, 2.3e-2) + fractal.detail(7, p, 1e-3, 2.3e-2);
			assert!((whole - parts).abs() < 1e-9, "{whole} is not {parts}");
		}
	}

	#[test]
	fn gullies_run_downhill_and_leave_flat_ground_alone() {
		let gullies = Gullies {
			stream: 1,
			wavelength: 1e-3,
			strength: 1.0,
			octaves: 1,
		};
		let (mut along, mut across) = (0.0, 0.0);
		for i in 0..2000 {
			let y = f64::from(i) * 7.3e-3;
			let height = |dy: f64, dz: f64| gullies.height(7, [1.0, y + dy, dz], 1e-6, [0.0, 0.0, 0.5]);
			along += (height(0.0, 1e-4) - height(0.0, 0.0)).abs();
			across += (height(1e-4, 0.0) - height(0.0, 0.0)).abs();
		}
		assert!(across > 1.5 * along, "{across} across the slope, {along} along it");
		assert!(gullies.height(7, [1.0, 0.0, 0.0], 1e-6, [0.0; 3]).abs() < 1e-12);
	}

	#[test]
	fn visibility_is_exactly_the_ease_of_the_logarithm() {
		for i in 0..=8000 {
			let pixels = f64::from(i) / 1000.0;
			assert_eq!(
				visibility(pixels, 1.0),
				smoothstep(pixels.log2() - 1.0),
				"{pixels} pixels"
			);
		}
	}

	#[test]
	fn octaves_finer_than_the_pixels_are_left_out() {
		let fractal = Fractal {
			stream: 1,
			frequency: 1.0,
			gain: 0.5,
			octaves: 30,
		};
		let count = |pixel: f64| {
			let mut count = 0;
			fractal.each_octave(7, [0.3, 0.4, 0.5], pixel, |_, _| count += 1);
			count
		};
		assert_eq!(count(1.0), 0);
		assert_eq!(count(1.0 / 16.0), 3);
		assert_eq!(count(1.0 / 32.0), 4);
	}
}
