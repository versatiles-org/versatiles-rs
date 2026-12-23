//! What grows where: the biomes of the planet by temperature and moisture, as in
//! a Whittaker diagram, and their textures.

use std::f64::consts::TAU;

use super::{
	colors::{Color, mix, rgb},
	noise::{Fractal, smoothstep, visibility},
	trees,
};

/// Tufts, stones and bare spots, from 200 m down to a meter.
const GRAIN: Fractal = Fractal {
	stream: 32,
	frequency: 32_000.0,
	gain: 0.85,
	octaves: 8,
};

/// Bends the crests of the dunes, and lets them split and end.
const DUNE_WARP: Fractal = Fractal {
	stream: 33,
	frequency: 1500.0,
	gain: 0.55,
	octaves: 6,
};

/// Where in a desert the sand has piled up to dunes.
const DUNE_FIELDS: Fractal = Fractal {
	stream: 34,
	frequency: 120.0,
	gain: 0.6,
	octaves: 7,
};

/// Direction of the wind, across the crests of the dunes.
const WIND: [f64; 3] = [0.36, 0.48, 0.8];

/// How a biome looks from above. All shares are in 0..=1.
#[derive(Clone, Copy, Debug)]
pub struct Biome {
	pub color: Color,
	/// How densely trees stand, as in [`trees::draw`].
	trees: f64,
	/// How much of it dunes cover.
	dunes: f64,
	/// How much of the soil is bare, and shows the colour of the rock below.
	pub bare: f64,
}

const fn biome(color: u32, trees: f64, dunes: f64, bare: f64) -> Biome {
	Biome {
		color: rgb(color),
		trees,
		dunes,
		bare,
	}
}

/// Annual mean temperature in °C of the rows of [`BIOMES`].
const TEMPERATURES: [f64; 5] = [-13.0, -4.0, 4.0, 14.0, 25.0];

/// The biomes, by row from cold to hot, and by column from dry to wet.
const BIOMES: [[Biome; 4]; 5] = [
	// Polar desert, bare except for lichen.
	[
		biome(0x8d8a80, 0.0, 0.0, 0.8),
		biome(0x8d8a80, 0.0, 0.0, 0.8),
		biome(0x86867a, 0.0, 0.0, 0.7),
		biome(0x86867a, 0.0, 0.0, 0.7),
	],
	// Cold desert, dry tundra, tundra, bog.
	[
		biome(0x938769, 0.0, 0.0, 0.6),
		biome(0x86805d, 0.0, 0.0, 0.3),
		biome(0x6f7049, 0.0, 0.0, 0.1),
		biome(0x5d6442, 0.1, 0.0, 0.0),
	],
	// Cold steppe, prairie, and two kinds of taiga.
	[
		biome(0xa08e63, 0.0, 0.1, 0.4),
		biome(0x87834f, 0.1, 0.0, 0.1),
		biome(0x40573a, 0.8, 0.0, 0.0),
		biome(0x30472d, 1.0, 0.0, 0.0),
	],
	// Semi-desert, grassland, woodland, temperate forest.
	[
		biome(0xb89e6d, 0.0, 0.3, 0.6),
		biome(0x999353, 0.1, 0.0, 0.1),
		biome(0x62773a, 0.5, 0.0, 0.0),
		biome(0x3d5b2b, 1.0, 0.0, 0.0),
	],
	// Desert, savanna, dry forest, rainforest.
	[
		biome(0xccaf80, 0.0, 1.0, 0.8),
		biome(0xb29c5c, 0.12, 0.0, 0.2),
		biome(0x687b38, 0.6, 0.0, 0.0),
		biome(0x274a20, 1.0, 0.0, 0.0),
	],
];

/// The biome for a temperature in °C and a moisture in 0..=1.
///
/// Between two biomes, `softness` in 0..=1 is how much of the way from one to
/// the other is a transition. The rest of it belongs to the nearer one. So with
/// noise in the arguments, neighbours interlock in patches with clear edges
/// instead of blending into something in between.
pub fn biome_at(temperature: f64, moisture: f64, softness: f64) -> Biome {
	let row = TEMPERATURES.partition_point(|t| *t <= temperature).clamp(1, 4) - 1;
	let (low, high) = (TEMPERATURES[row], TEMPERATURES[row + 1]);
	let row_share = sharpen((temperature - low) / (high - low), softness);

	let moisture = moisture.clamp(0.0, 1.0) * 3.0;
	let column = [1.0, 2.0].iter().filter(|c| moisture >= **c).count();
	let column_share = sharpen(moisture - column as f64, softness);

	let across = |row: usize| blend(&BIOMES[row][column], &BIOMES[row][column + 1], column_share);
	blend(&across(row), &across(row + 1), row_share)
}

fn sharpen(share: f64, softness: f64) -> f64 {
	smoothstep((share - 0.5) / softness + 0.5)
}

fn blend(a: &Biome, b: &Biome, t: f64) -> Biome {
	let number = |a: f64, b: f64| a + (b - a) * t;
	Biome {
		color: mix(a.color, b.color, t),
		trees: number(a.trees, b.trees),
		dunes: number(a.dunes, b.dunes),
		bare: number(a.bare, b.bare),
	}
}

impl Biome {
	/// Draws what grows and lies here on ground of the colour `ground`, with `sun`
	/// as the direction to the sun along the ground.
	///
	/// Every texture is 0 on average, so the biome keeps its colour at zoom
	/// levels too low to show it.
	pub fn draw(
		&self,
		seed: u64,
		position: [f64; 3],
		pixel: f64,
		steepness: f64,
		sun: [f64; 3],
		ground: Color,
	) -> Color {
		let mut light = 1.0 + 0.07 * GRAIN.smooth(seed, position, pixel);
		let dunes = self.dunes * (1.0 - smoothstep((steepness - 0.08) / 0.2));
		if dunes > 0.01 {
			let field = smoothstep(1.5 * DUNE_FIELDS.smooth(seed, position, pixel) + 0.6);
			light += 0.3 * dunes * field * dune_light(seed, position, pixel);
		}
		trees::draw(seed, position, pixel, self.trees, sun, ground.map(|v| v * light))
	}
}

/// Light on dunes, around 0: a long slope towards the wind in the sun, and a
/// short one behind the crest in the shade.
fn dune_light(seed: u64, position: [f64; 3], pixel: f64) -> f64 {
	let along: f64 = (0..3).map(|i| position[i] * WIND[i]).sum();
	let bend = DUNE_WARP.smooth(seed, position, pixel);
	// Distance between two crests, in planet radii: 1.3 km, and 170 m for the
	// small dunes on the back of the large ones.
	[(2.0e-4, 1.0), (2.7e-5, 0.45)]
		.iter()
		.map(|(wavelength, strength)| {
			let phase = TAU * along / wavelength + 7.0 * bend * (2.0e-4 / wavelength).sqrt();
			strength * visibility(*wavelength, pixel) * (phase + 0.7 * phase.sin()).sin()
		})
		.sum()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn biomes_are_picked_by_temperature_and_moisture() {
		let color = |temperature, moisture| biome_at(temperature, moisture, 0.3).color;
		assert_eq!(color(30.0, 0.0), BIOMES[4][0].color);
		assert_eq!(color(30.0, 1.0), BIOMES[4][3].color);
		assert_eq!(color(-40.0, 0.0), BIOMES[0][0].color);
		// Close to a biome, there is nothing of its neighbours.
		assert_eq!(color(13.0, 0.37), BIOMES[3][1].color);
		assert_eq!(color(15.0, 0.63), BIOMES[3][2].color);
	}

	#[test]
	fn textures_vanish_when_seen_from_far_away() {
		for biome in BIOMES.iter().flatten() {
			let drawn = biome.draw(1, [0.6, 0.0, 0.8], 1e-2, 0.0, [0.0, 1.0, 0.0], biome.color);
			assert!((0..3).all(|i| (drawn[i] - biome.color[i]).abs() < 1.0));
		}
	}
}
