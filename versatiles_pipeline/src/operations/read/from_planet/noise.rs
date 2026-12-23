//! Gradient noise in three dimensions, and the fractal sums built from it.
//!
//! Everything here is a pure function of a seed and a position, so any tile can
//! be computed on its own and still fits the tiles around it.
//!
//! The positions are `f64`: on a unit sphere, `f32` resolves only about half a
//! meter of an Earth-sized planet, which shows as steps at high zoom levels.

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

	/// Calls `add` with the noise value and the visibility, in 0..=1, of every
	/// octave that pixels of size `pixel` can show.
	fn each_octave(&self, seed: u64, position: [f64; 3], pixel: f64, mut add: impl FnMut(f64, f64)) {
		let mut position = position.map(|v| v * self.frequency);
		let mut wavelength = 1.0 / self.frequency;
		for octave in 0..self.octaves {
			// From invisible at 2 pixels per wavelength to complete at 4.
			let visibility = smoothstep((wavelength / pixel).log2() - 1.0);
			if visibility <= 0.0 {
				break;
			}
			let seed = mix(seed ^ mix((self.stream << 32) | u64::from(octave)));
			add(noise(seed, position), visibility);
			position = rotate(position).map(|v| v * 2.0);
			wavelength *= 0.5;
		}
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

/// Perlin's gradient noise: smooth, about -1..=1, zero at every lattice point.
fn noise(seed: u64, position: [f64; 3]) -> f64 {
	let floor = position.map(f64::floor);
	let near = [0, 1, 2].map(|i| position[i] - floor[i]);
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a lattice index far below 2^63; its sign bits are only hashed"
	)]
	let cell = floor.map(|v| v as i64 as u64);
	let [u, v, w] = near.map(|t| t * t * t * (t * (t * 6.0 - 15.0) + 10.0));

	let corner = |dx: u8, dy: u8, dz: u8| {
		let hash = seed
			^ cell[0].wrapping_add(u64::from(dx)).wrapping_mul(0x9e37_79b9_7f4a_7c15)
			^ cell[1].wrapping_add(u64::from(dy)).wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
			^ cell[2].wrapping_add(u64::from(dz)).wrapping_mul(0x1656_67b1_9e37_79f9);
		gradient(
			mix(hash),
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
