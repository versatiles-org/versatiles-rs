//! The heights of an invented planet: continents, sea floor, mountains and hills.

use super::noise::{Fractal, smoothstep};

/// Bends the continents, so that they do not look like blobs.
const WARP: [Fractal; 3] = [warp(1), warp(2), warp(3)];

const fn warp(stream: u64) -> Fractal {
	Fractal {
		stream,
		frequency: 1.7,
		gain: 0.5,
		octaves: 5,
	}
}

/// Where land and sea are. All octaves, since they draw the coastline.
const CONTINENTS: Fractal = Fractal {
	stream: 4,
	frequency: 1.1,
	gain: 0.55,
	octaves: 30,
};

/// Mountain belts run along the zero lines of this noise.
const BELTS: Fractal = Fractal {
	stream: 5,
	frequency: 1.3,
	gain: 0.5,
	octaves: 5,
};

/// Interrupts the belts, which otherwise would form one closed net.
const BELT_STRENGTH: Fractal = Fractal {
	stream: 6,
	frequency: 2.3,
	gain: 0.5,
	octaves: 4,
};

/// The mountains themselves, with ridges from 500 km apart down to a few km.
const MOUNTAINS: Fractal = Fractal {
	stream: 7,
	frequency: 12.0,
	gain: 0.62,
	octaves: 9,
};

/// Slopes and gullies below the scale of the mountains.
const CRAGS: Fractal = Fractal {
	stream: 8,
	frequency: 6000.0,
	gain: 0.45,
	octaves: 20,
};

/// Rolling hills, everywhere on the planet.
const HILLS: Fractal = Fractal {
	stream: 9,
	frequency: 60.0,
	gain: 0.52,
	octaves: 26,
};

/// Makes some regions hillier than others.
const HILLINESS: Fractal = Fractal {
	stream: 10,
	frequency: 5.0,
	gain: 0.5,
	octaves: 4,
};

/// Moves the sea level against [`CONTINENTS`], for about a third of land.
const LAND_BIAS: f64 = -0.13;

/// Height in meters by the value of [`CONTINENTS`]: a deep sea floor, a steep
/// continental slope, a shallow shelf, lowlands and high plains. Earth has the
/// same two common heights, one for the sea floor and one for the land.
const PROFILE: [(f64, f64); 8] = [
	(-1.0, -5800.0),
	(-0.40, -4600.0),
	(-0.18, -3700.0),
	(-0.06, -180.0),
	(0.0, 0.0),
	(0.12, 220.0),
	(0.40, 750.0),
	(1.0, 1800.0),
];

/// A planet of the size of Earth, defined by its seed alone.
#[derive(Clone, Copy, Debug)]
pub struct Terrain {
	seed: u64,
}

impl Terrain {
	pub fn new(seed: u32) -> Self {
		Self { seed: u64::from(seed) }
	}

	/// Height in meters at a position on the unit sphere, with only the detail
	/// that pixels of size `pixel`, in planet radii, can show.
	pub fn elevation(&self, position: [f64; 3], pixel: f64) -> f64 {
		let seed = self.seed;
		let warped = [0, 1, 2].map(|i| position[i] + 0.22 * WARP[i].smooth(seed, position, pixel));

		let continent = CONTINENTS.smooth(seed, warped, pixel) + LAND_BIAS;
		let base = profile(continent);

		// Hills and mountains fade towards the deep sea, whose floor is covered by sediment.
		let above_sea_floor = smoothstep((continent + 0.25) / 0.3);

		let hilliness = smoothstep(HILLINESS.smooth(seed, position, pixel) + 0.5);
		let hills = HILLS.smooth(seed, position, pixel) * (40.0 + 360.0 * hilliness) * (0.3 + 0.7 * above_sea_floor);

		let belt = smoothstep(1.0 - BELTS.smooth(seed, warped, pixel).abs() / 0.22)
			* smoothstep(BELT_STRENGTH.smooth(seed, position, pixel) * 1.5 + 0.6)
			* (0.25 + 0.75 * above_sea_floor);
		let mountains = if belt > 0.0 {
			let (ridges, ruggedness) = MOUNTAINS.ridged(seed, position, pixel);
			let crags = CRAGS.smooth(seed, position, pixel) * (6.0 + 80.0 * ruggedness);
			// The plateau below the ridges keeps the valleys above sea level.
			belt * (1900.0 + 3200.0 * ridges + crags)
		} else {
			0.0
		};

		base + hills + mountains
	}
}

/// Interpolates [`PROFILE`] linearly, and holds its ends.
fn profile(value: f64) -> f64 {
	let after = PROFILE.partition_point(|(v, _)| *v <= value);
	if after == 0 {
		return PROFILE[0].1;
	}
	let (v0, h0) = PROFILE[after - 1];
	let Some((v1, h1)) = PROFILE.get(after) else {
		return h0;
	};
	h0 + (h1 - h0) * (value - v0) / (v1 - v0)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Points spread evenly over the sphere.
	fn sphere(count: u32) -> impl Iterator<Item = [f64; 3]> {
		(0..count).map(move |i| {
			let z = 1.0 - (2.0 * f64::from(i) + 1.0) / f64::from(count);
			let angle = f64::from(i) * 2.399_963_229_728_653;
			let r = (1.0 - z * z).sqrt();
			[r * angle.cos(), r * angle.sin(), z]
		})
	}

	#[test]
	fn profile_passes_through_its_points_and_holds_its_ends() {
		for (value, height) in PROFILE {
			assert!((profile(value) - height).abs() < 1e-9);
		}
		assert!((profile(-9.0) + 5800.0).abs() < 1e-9);
		assert!((profile(9.0) - 1800.0).abs() < 1e-9);
	}

	#[test]
	fn planets_resemble_earth() {
		for seed in 0..8 {
			let terrain = Terrain::new(seed);
			let heights: Vec<f64> = sphere(5000).map(|p| terrain.elevation(p, 1e-3)).collect();
			let land = heights.iter().filter(|h| **h > 0.0).count() as f64 / heights.len() as f64;
			let max = heights.iter().copied().fold(f64::MIN, f64::max);
			let min = heights.iter().copied().fold(f64::MAX, f64::min);
			assert!((0.1..0.6).contains(&land), "seed {seed}: {land} of the planet is land");
			assert!((3000.0..10000.0).contains(&max), "seed {seed}: highest point {max} m");
			assert!((-9900.0..-3000.0).contains(&min), "seed {seed}: lowest point {min} m");
		}
	}

	#[test]
	fn coarser_pixels_only_smooth_the_terrain() {
		let terrain = Terrain::new(1);
		let difference = sphere(2000)
			.map(|p| terrain.elevation(p, 1e-4) - terrain.elevation(p, 2e-4))
			.sum::<f64>()
			/ 2000.0;
		assert!(difference.abs() < 5.0, "the average height moves by {difference} m");
	}
}
