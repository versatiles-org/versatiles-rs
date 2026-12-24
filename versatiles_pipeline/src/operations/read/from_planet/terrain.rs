//! The heights of an invented planet: continents, sea floor, mountains and hills.

use super::{
	coast, dunes,
	grids::Spot,
	noise::{Fractal, Gullies, smoothstep},
};

/// Bends the continents, so that they do not look like blobs. A higher gain would
/// stretch some coasts into parallel streaks.
const WARP: [Fractal; 3] = [warp(1), warp(2), warp(3)];

const fn warp(stream: u64) -> Fractal {
	Fractal {
		stream,
		frequency: 1.7,
		gain: 0.38,
		octaves: 5,
	}
}

/// Where land and sea are. The hills refine the coastline further.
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

/// Valleys and gullies down the slopes, from 2.5 km apart down to 40 m.
const GULLIES: Gullies = Gullies {
	stream: 11,
	wavelength: 4e-4,
	strength: 1.6,
	octaves: 7,
};

/// Those that a sketch has.
const WIDE_GULLIES: Gullies = Gullies { octaves: 2, ..GULLIES };

/// Heights in meters where the last gullies are, and where they are as deep as on
/// land. Canyons run down the continental slopes, but the deep sea floor is a plain.
const GULLIES_FADE: (f64, f64) = (-3500.0, -2500.0);

/// Pixel size, in planet radii, that separates the large forms of the terrain
/// from its details. About 760 m, so the large forms are at least 1.5 km wide.
pub const COARSE_PIXEL: f64 = 1.2e-4;

/// In meters.
pub const PLANET_RADIUS: f64 = 6_371_000.0;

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
	pub seed: u64,
}

impl Terrain {
	pub fn new(seed: u32) -> Self {
		Self { seed: u64::from(seed) }
	}

	/// The large forms of the terrain at a position on the unit sphere, with only
	/// what pixels of size `pixel`, in planet radii, can show.
	///
	/// Pixels smaller than [`COARSE_PIXEL`] make no difference, so at high zoom
	/// levels the result can be interpolated between positions that far apart.
	pub fn landform(&self, position: [f64; 3], pixel: f64) -> Landform {
		let seed = self.seed;
		let pixel = pixel.max(COARSE_PIXEL);
		let warped = [0, 1, 2].map(|i| position[i] + 0.22 * WARP[i].smooth(seed, position, pixel));

		let continent = CONTINENTS.smooth(seed, warped, pixel) + LAND_BIAS;

		// Hills and mountains fade towards the deep sea, whose floor is covered by sediment.
		let above_sea_floor = smoothstep((continent + 0.25) / 0.3);

		let hilliness = smoothstep(HILLINESS.smooth(seed, position, pixel) + 0.5);
		let hills = (40.0 + 360.0 * hilliness) * (0.3 + 0.7 * above_sea_floor);

		// How much the mountain belts rise at `offset` from here.
		let belt_at = |offset: [f64; 3]| {
			let [warped, position] = [warped, position].map(|p| [0, 1, 2].map(|i| p[i] + offset[i]));
			smoothstep(1.0 - BELTS.smooth(seed, warped, pixel).abs() / 0.22)
				* smoothstep(BELT_STRENGTH.smooth(seed, position, pixel) * 1.5 + 0.6)
		};
		let here = belt_at([0.0; 3]);
		let rain_shadow = belt_at(upwind(position)) - here;
		let belt = here * (0.25 + 0.75 * above_sea_floor);
		let (mountains, crags) = if belt > 0.0 {
			let (ridges, ruggedness) = MOUNTAINS.ridged(seed, position, pixel);
			// The plateau below the ridges keeps the valleys above sea level.
			(belt * (1900.0 + 3200.0 * ridges), belt * (6.0 + 50.0 * ruggedness))
		} else {
			(0.0, 0.0)
		};

		Landform {
			height: profile(continent) + hills * HILLS.smooth(seed, position, pixel) + mountains,
			hills,
			crags,
			continent,
			rain_shadow,
			cut: 0.0,
			buried: 0.0,
			drowned: 0.0,
			coast: 0.0,
			dunes: 0.0,
		}
	}
}

/// Height in meters: the large forms and the details on them.
///
/// `slope` is the gradient of the landform's height, in meters per planet
/// radius, pointing uphill along the surface.
pub fn elevation(spot: Spot, landform: Landform, slope: [f64; 3]) -> f64 {
	let Spot {
		seed, position, pixel, ..
	} = spot;
	let coarse = spot.coarse();
	if pixel >= coarse * 2.0 {
		return landform.height;
	}
	// In a sketch at low zoom levels, the landforms lack the finer ridges and coasts.
	let ridges = if coarse > COARSE_PIXEL {
		let coast = profile(landform.continent + spot.detail(&CONTINENTS, coarse)) - profile(landform.continent);
		60.0 * landform.crags * spot.detail(&MOUNTAINS, coarse) + coast
	} else {
		0.0
	};
	let hills = landform.hills * spot.detail(&HILLS, coarse);
	let crags = landform.crags * spot.smooth(&CRAGS);
	let (deepest, full) = GULLIES_FADE;
	let mut gullied = smoothstep((landform.height - deepest) / (full - deepest));
	if spot.is_sketch() {
		// Under dunes, they can hardly be seen.
		gullied *= 1.0 - landform.dunes;
	}
	// They are slow to compute, and most of the planet is deep sea.
	let gullies = if gullied > 0.0 {
		let gullies = if spot.is_sketch() { WIDE_GULLIES } else { GULLIES };
		gullied * gullies.height(seed, position, pixel, slope.map(|v| v / PLANET_RADIUS))
	} else {
		0.0
	};
	// Sand fills hollows, and no water runs down on it.
	let rough = hills + crags + ridges + PLANET_RADIUS * gullies;
	let sand = dunes::height(spot, landform.dunes);
	let height = landform.height + rough * (1.0 - 0.85 * landform.dunes) + sand;
	coast::shape(position, pixel, &landform, slope, height)
}

/// The large forms of the terrain at one position.
#[derive(Clone, Copy, Debug)]
pub struct Landform {
	/// Height in meters.
	pub height: f64,
	/// How high the hills are here, in meters. Their large ones are in `height`.
	pub hills: f64,
	/// How high the crags are here, in meters.
	pub crags: f64,
	/// Below 0 in the sea, 0 at the coast, about 0.5 inside a large continent.
	pub continent: f64,
	/// From -1 on mountains the wind reaches first, to 1 behind mountains.
	pub rain_shadow: f64,
	/// How many meters a river has cut into the ground here.
	pub cut: f64,
	/// How much the rivers here are buried under an ice sheet, in 0..=1.
	pub buried: f64,
	/// How much of a river's course here lies in the sea, in 0..=1.
	pub drowned: f64,
	/// Next to the sea, how well the coast withstands it: see [`coast::resistance`].
	pub coast: f64,
	/// How much of the ground dunes cover, in 0..=1.
	pub dunes: f64,
}

/// The way to where the wind comes from, about 400 km long. As on Earth, it blows
/// from the east in the tropics and from the west beyond 30°.
pub fn upwind([x, y, z]: [f64; 3]) -> [f64; 3] {
	// cos(3 * latitude) towards the east. The sine of the latitude is `z`.
	let strength = 0.06 * (4.0 * (1.0 - z * z) - 3.0);
	[-y * strength, x * strength, 0.0]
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
			let heights: Vec<f64> = sphere(5000).map(|p| terrain.landform(p, 1e-3).height).collect();
			let land = heights.iter().filter(|h| **h > 0.0).count() as f64 / heights.len() as f64;
			let max = heights.iter().copied().fold(f64::MIN, f64::max);
			let min = heights.iter().copied().fold(f64::MAX, f64::min);
			assert!((0.1..0.6).contains(&land), "seed {seed}: {land} of the planet is land");
			assert!((3000.0..10000.0).contains(&max), "seed {seed}: highest point {max} m");
			assert!((-9900.0..-3000.0).contains(&min), "seed {seed}: lowest point {min} m");
		}
	}

	#[test]
	fn gullies_end_above_the_deep_sea_floor() {
		// The largest difference that a slope of 20 % makes at a height.
		let depth = |height| {
			sphere(200)
				.map(|position| {
					let landform = Landform {
						height,
						..Terrain::new(1).landform(position, COARSE_PIXEL)
					};
					let spot = Spot::anywhere(1, position, 1e-6);
					let slope = [0.0, 0.0, 0.2 * PLANET_RADIUS];
					(elevation(spot, landform, slope) - elevation(spot, landform, [0.0; 3])).abs()
				})
				.fold(0.0, f64::max)
		};
		assert!(depth(-3600.0) < 1e-9);
		assert!(depth(-2400.0) > 10.0);
		assert!((depth(-2400.0) - depth(-1000.0)).abs() < 1e-6);
		assert!(depth(-3000.0) < depth(-2400.0));
	}

	#[test]
	fn coarser_pixels_only_smooth_the_terrain() {
		let terrain = Terrain::new(1);
		let difference = sphere(2000)
			.map(|p| terrain.landform(p, 2e-4).height - terrain.landform(p, 4e-4).height)
			.sum::<f64>()
			/ 2000.0;
		assert!(difference.abs() < 5.0, "the average height moves by {difference} m");
	}
}
