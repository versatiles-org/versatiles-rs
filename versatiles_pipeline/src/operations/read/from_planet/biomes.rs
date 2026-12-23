//! What grows where: the biomes of the planet by temperature and moisture, as in
//! a Whittaker diagram, and their textures.

use super::{
	colors::{Color, mix, rgb},
	noise::{Fractal, smoothstep, visibility},
};

/// Crowns and gaps in a canopy, from 120 m down to a few meters.
const CANOPY: Fractal = Fractal {
	stream: 30,
	frequency: 53_000.0,
	gain: 0.8,
	octaves: 5,
};

/// Single trees and bushes in open land, about 25 m apart.
const TREES: Fractal = Fractal {
	stream: 31,
	frequency: 250_000.0,
	gain: 0.5,
	octaves: 2,
};

/// Dunes, about 1.5 km apart, with smaller ones on them.
const DUNES: Fractal = Fractal {
	stream: 32,
	frequency: 4200.0,
	gain: 0.45,
	octaves: 5,
};

/// Ponds in wet and cold plains, up to 2 km wide.
const PONDS: Fractal = Fractal {
	stream: 33,
	frequency: 3000.0,
	gain: 0.55,
	octaves: 6,
};

/// Direction across the dunes, which wind blows into long parallel ridges.
const WIND: [f64; 3] = [0.36, 0.48, 0.8];

const POND: Color = rgb(0x2f4a55);
const TREE: Color = rgb(0x2c4320);

/// How a biome looks from above. All shares are in 0..=1.
#[derive(Clone, Copy, Debug)]
pub struct Biome {
	pub color: Color,
	/// How much of the ground trees cover.
	trees: f64,
	/// How much of it dunes cover.
	dunes: f64,
	/// How much of it ponds may cover.
	ponds: f64,
	/// How much of the soil is bare, and shows the colour of the rock below.
	pub bare: f64,
}

const fn biome(color: u32, trees: f64, dunes: f64, ponds: f64, bare: f64) -> Biome {
	Biome {
		color: rgb(color),
		trees,
		dunes,
		ponds,
		bare,
	}
}

/// Annual mean temperature in °C of the rows of [`BIOMES`].
const TEMPERATURES: [f64; 5] = [-13.0, -4.0, 4.0, 14.0, 25.0];

/// The biomes, by row from cold to hot, and by column from dry to wet.
const BIOMES: [[Biome; 4]; 5] = [
	// Polar desert, bare except for lichen.
	[
		biome(0x8d8a80, 0.0, 0.0, 0.0, 0.8),
		biome(0x8d8a80, 0.0, 0.0, 0.0, 0.8),
		biome(0x86867a, 0.0, 0.0, 0.2, 0.7),
		biome(0x86867a, 0.0, 0.0, 0.3, 0.7),
	],
	// Cold desert, dry tundra, tundra, bog.
	[
		biome(0x938769, 0.0, 0.0, 0.0, 0.6),
		biome(0x86805d, 0.0, 0.0, 0.1, 0.3),
		biome(0x6f7049, 0.0, 0.0, 0.6, 0.1),
		biome(0x5d6442, 0.1, 0.0, 1.0, 0.0),
	],
	// Cold steppe, prairie, and two kinds of taiga.
	[
		biome(0xa08e63, 0.0, 0.1, 0.0, 0.4),
		biome(0x87834f, 0.1, 0.0, 0.0, 0.1),
		biome(0x40573a, 0.8, 0.0, 0.2, 0.0),
		biome(0x30472d, 1.0, 0.0, 0.5, 0.0),
	],
	// Semi-desert, grassland, woodland, temperate forest.
	[
		biome(0xb89e6d, 0.0, 0.3, 0.0, 0.6),
		biome(0x999353, 0.1, 0.0, 0.0, 0.1),
		biome(0x62773a, 0.5, 0.0, 0.0, 0.0),
		biome(0x3d5b2b, 1.0, 0.0, 0.0, 0.0),
	],
	// Desert, savanna, dry forest, rainforest.
	[
		biome(0xd6b683, 0.0, 1.0, 0.0, 0.8),
		biome(0xb29c5c, 0.3, 0.0, 0.0, 0.2),
		biome(0x687b38, 0.6, 0.0, 0.0, 0.0),
		biome(0x274a20, 1.0, 0.0, 0.0, 0.0),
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
		ponds: number(a.ponds, b.ponds),
		bare: number(a.bare, b.bare),
	}
}

impl Biome {
	/// Draws what grows and lies here on ground of the colour `ground`.
	///
	/// Every texture is 0 on average, so the biome keeps its colour at zoom
	/// levels too low to show it.
	pub fn draw(&self, seed: u64, position: [f64; 3], pixel: f64, steepness: f64, ground: Color) -> Color {
		let mut color = ground;
		let flat = 1.0 - smoothstep((steepness - 0.05) / 0.15);

		let dunes = self.dunes * flat;
		if dunes > 0.01 {
			// Squeezing space along the wind stretches the ridges across it.
			let along: f64 = (0..3).map(|i| position[i] * WIND[i]).sum();
			let squeezed = [0, 1, 2].map(|i| position[i] - 0.75 * along * WIND[i]);
			let (ridges, _) = DUNES.ridged(seed, squeezed, pixel);
			color = color.map(|v| v * (1.0 + 0.4 * dunes * ridges));
		}

		if self.trees > 0.01 {
			let canopy = CANOPY.smooth(seed, position, pixel);
			color = color.map(|v| v * (1.0 + 0.2 * self.trees * canopy));
			// Trees stand out only where they do not touch.
			let open = 4.0 * self.trees * (1.0 - self.trees);
			let visible = open * visibility(1.0 / TREES.frequency, pixel);
			if visible > 0.01 {
				let tree = smoothstep((TREES.smooth(seed, position, pixel) + 0.6 * self.trees - 0.35) / 0.12);
				color = mix(color, TREE, 0.75 * visible * tree);
			}
		}

		let ponds = self.ponds * (1.0 - smoothstep((steepness - 0.01) / 0.03));
		if ponds > 0.01 {
			let water = smoothstep((PONDS.smooth(seed, position, pixel) + 0.25 * ponds - 0.5) / 0.04);
			color = mix(color, POND, water);
		}
		color
	}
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
			let drawn = biome.draw(1, [0.6, 0.0, 0.8], 1e-2, 0.0, biome.color);
			assert_eq!(drawn, biome.color);
		}
	}
}
