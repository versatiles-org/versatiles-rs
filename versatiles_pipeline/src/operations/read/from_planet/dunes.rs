//! Dunes: waves of sand with a long slope towards the wind, a sharp crest, and a
//! steep side behind it.

use std::f64::consts::TAU;

use super::{
	biomes::biome_at,
	grids::Spot,
	noise::{CELL, Fractal, smoothstep, stripes, visibility},
	surface,
	terrain::{Landform, PLANET_RADIUS},
};

/// Where in a desert the sand has piled up, from 200 km down to 3 km.
const FIELDS: Fractal = Fractal {
	stream: 34,
	frequency: 120.0,
	gain: 0.55,
	octaves: 7,
};

/// Turns the wind from region to region.
const TURNS: Fractal = Fractal {
	stream: 33,
	frequency: 25.0,
	gain: 0.5,
	octaves: 3,
};

/// How far [`Dunes::bends`] move a crest.
const BEND: f64 = 0.75;

/// How far the lowest dunes are ahead of the highest ones. A small dune wanders
/// faster, so the low ends of a crest run ahead, and it becomes a crescent.
const AHEAD: f64 = 0.35;

/// The dunes of one size.
struct Dunes {
	/// Distance between their crests in meters.
	distance: f64,
	/// Their height in meters.
	height: f64,
	/// By how much the wind that has formed them came from another direction, in radians.
	angle: f64,
	/// Makes some dunes higher than others.
	sizes: Fractal,
	/// Bends the crests, with the wind and across it.
	bends: [Fractal; 2],
}

impl Dunes {
	/// Uses `stream` and the next two for its noise.
	const fn new(distance: f64, height: f64, angle: f64, stream: u64) -> Self {
		// Relative to the distance of the crests, so that dunes of all sizes have the same shapes.
		let per_radius = PLANET_RADIUS / distance;
		Self {
			distance,
			height,
			angle,
			sizes: winding(stream, 0.4 * per_radius),
			bends: [
				winding(stream + 1, 0.3 * per_radius),
				winding(stream + 2, 0.3 * per_radius),
			],
		}
	}
}

const fn winding(stream: u64, frequency: f64) -> Fractal {
	Fractal {
		stream,
		frequency,
		gain: 0.45,
		octaves: 3,
	}
}

/// Main direction of the wind, across the crests of the dunes.
const WIND: [f64; 3] = [0.36, 0.48, 0.8];

/// Large dunes, smaller ones on their backs, and those on these.
const DUNES: [Dunes; 3] = [
	Dunes::new(1300.0, 75.0, 0.0, 37),
	Dunes::new(190.0, 7.0, 0.5, 42),
	Dunes::new(33.0, 0.8, 0.2, 45),
];

/// Waves per cell of noise, so crests are a few times as long as they are apart.
const WAVES: f64 = 2.6;

/// The share of a dune in front of its crest.
const BACK: f64 = 0.8;

/// How high a dune is on average, relative to its crest.
const MEAN: f64 = 0.46;

/// Pixels larger than this, in planet radii, show no dunes.
const TOO_LARGE: f64 = 650.0 / PLANET_RADIUS;

/// How much of the ground dunes cover, in 0..=1.
pub fn cover(seed: u64, position: [f64; 3], pixel: f64, landform: &Landform) -> f64 {
	if pixel > TOO_LARGE || landform.height <= 0.0 {
		return 0.0;
	}
	let temperature = surface::temperature(seed, position, pixel, landform.height);
	let moisture = surface::climate(seed, position, pixel, landform);
	let desert = biome_at(temperature, moisture, 0.8).dunes;
	if desert <= 0.0 {
		return 0.0;
	}
	let field = smoothstep(2.0 * FIELDS.smooth(seed, position, pixel) + 0.65);
	// Sand piles up on plains, but neither at the shore nor where a river is.
	let plain = 1.0 - smoothstep((landform.hills - 300.0) / 150.0 + landform.crags / 15.0);
	let dry = smoothstep((landform.height - 3.0) / 15.0) * (1.0 - smoothstep(landform.cut / 15.0));
	// Dunes are either there or not, with a narrow edge.
	smoothstep(2.2 * desert * field * plain * dry - 0.3)
}

/// Height of the dunes in meters, where they cover the share `cover` of the ground.
///
/// A sketch has only the largest of them.
pub fn height(spot: Spot, cover: f64) -> f64 {
	let Spot {
		seed, position, pixel, ..
	} = spot;
	if cover <= 0.0 || pixel > TOO_LARGE {
		return 0.0;
	}
	// The noise of a sketch is so fine that crests would look torn.
	let spot = spot.without_texture();
	let turn = 1.6 * spot.smooth(&TURNS);
	let sizes = if spot.is_sketch() { 1 } else { DUNES.len() };
	DUNES
		.iter()
		.take(sizes)
		.zip(0u64..)
		.map(|(dunes, index)| {
			let Dunes { height, angle, .. } = dunes;
			let wavelength = dunes.distance / PLANET_RADIUS;
			let visible = visibility(wavelength, pixel);
			if visible <= 0.0 {
				return MEAN * height * cover;
			}
			let seed = seed ^ (0x6475_6e65 + index);
			let place = position.map(|v| v / wavelength);
			let size = spot.smooth(&dunes.sizes);
			let [bend, aside] = [0, 1].map(|i| spot.smooth(&dunes.bends[i]));
			let (forward, sideways) = wind(position, turn + angle);
			let shift = BEND * bend + AHEAD * size;
			let place = [0, 1, 2].map(|i| (place[i] + shift * forward[i] + BEND * aside * sideways[i]) / WAVES);
			let (sin, cos) = stripes(seed, place, forward.map(|v| v * WAVES / CELL));
			let size = (1.0 + 1.3 * size).clamp(0.15, 1.4);
			// Where waves cancel each other out, a crest ends or splits.
			let whole = smoothstep((sin * sin + cos * cos).sqrt() / 0.6);
			let shape = profile(sin.atan2(cos) / TAU + 0.5) * size;
			// Little sand makes small dunes.
			(MEAN + (shape - MEAN) * whole * visible) * height * cover
		})
		.sum()
}

/// Height of a dune at a share of the way from its foot to the next, in 0..=1.
fn profile(way: f64) -> f64 {
	if way < BACK {
		let way = way / BACK;
		0.35 * way + 0.65 * smoothstep(way)
	} else {
		// Sand slides down at the same angle everywhere, and piles up at the foot.
		let left = (1.0 - way) / (1.0 - BACK);
		left * left.sqrt().sqrt()
	}
}

/// Unit vectors along the ground with the wind, turned by an angle, and across it.
fn wind(up: [f64; 3], angle: f64) -> ([f64; 3], [f64; 3]) {
	let rise: f64 = (0..3).map(|i| up[i] * WIND[i]).sum();
	let along = [0, 1, 2].map(|i| WIND[i] - rise * up[i]);
	let length = along.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-9);
	let along = along.map(|v| v / length);
	let aside = [
		up[1] * along[2] - up[2] * along[1],
		up[2] * along[0] - up[0] * along[2],
		up[0] * along[1] - up[1] * along[0],
	];
	let (sin, cos) = angle.sin_cos();
	(
		[0, 1, 2].map(|i| cos * along[i] + sin * aside[i]),
		[0, 1, 2].map(|i| cos * aside[i] - sin * along[i]),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_dune_is_steeper_behind_its_crest() {
		assert!(profile(0.0).abs() < 1e-9 && profile(1.0).abs() < 1e-9);
		assert!((profile(BACK) - 1.0).abs() < 1e-9);
		let mean = (0..1000).map(|i| profile(f64::from(i) / 1000.0)).sum::<f64>() / 1000.0;
		assert!((mean - MEAN).abs() < 0.05, "the mean is {mean}");
	}

	/// Walks with the wind over many dunes.
	#[test]
	fn dunes_rise_slowly_and_are_hardly_ever_steeper_than_sand_can_lie() {
		const STEP: f64 = 5.0;
		let mut position = [0.6, 0.0, 0.8];
		let mut last = height(Spot::anywhere(1, position, 1e-7), 1.0);
		let (mut up, mut too_steep) = (0, 0);
		for _ in 0..8000 {
			let (along, _) = wind(position, 1.6 * TURNS.smooth(1, position, 1e-7));
			position = super::super::globe::normalize([0, 1, 2].map(|i| position[i] + along[i] * STEP / PLANET_RADIUS));
			let now = height(Spot::anywhere(1, position, 1e-7), 1.0);
			assert!((0.0..200.0).contains(&now), "{now} m");
			up += u32::from(now > last);
			// Loose sand slides at 34°.
			too_steep += u32::from((now - last).abs() / STEP > 0.67);
			last = now;
		}
		assert!(up > 4500, "only {up} of 8000 steps go up");
		assert!(too_steep < 80, "{too_steep} of 8000 steps are too steep");
	}

	#[test]
	fn no_dunes_without_sand_or_from_far_away() {
		assert!(height(Spot::anywhere(1, [0.6, 0.0, 0.8], 1e-6), 0.0).abs() < 1e-9);
		assert!(height(Spot::anywhere(1, [0.6, 0.0, 0.8], 1e-3), 1.0).abs() < 1e-9);
	}
}
