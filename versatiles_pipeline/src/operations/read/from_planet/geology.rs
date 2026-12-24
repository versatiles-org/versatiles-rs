//! The rock below the ground, which shows where it is steep or nothing grows.

use std::f64::consts::TAU;

use super::{
	colors::{Color, mix, rgb},
	noise::{Fractal, smoothstep},
};

/// Which rock is where, in provinces of some 1000 km with rugged borders.
const PROVINCES: Fractal = Fractal {
	stream: 40,
	frequency: 3.5,
	gain: 0.55,
	octaves: 20,
};

/// Bends the layers of sediments a little.
const FOLDS: Fractal = Fractal {
	stream: 41,
	frequency: 800.0,
	gain: 0.5,
	octaves: 5,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rock {
	/// Colour of a cliff.
	pub cliff: Color,
	/// Colour of the sand and gravel it decays to.
	pub soil: Color,
	/// How clearly it is layered, in 0..=1.
	layers: f64,
	/// How well it withstands the waves of the sea, in 0..=1.
	pub hardness: f64,
}

const fn rock(cliff: u32, soil: u32, layers: f64, hardness: f64) -> Rock {
	Rock {
		cliff: rgb(cliff),
		soil: rgb(soil),
		layers,
		hardness,
	}
}

/// The rocks by the value of [`PROVINCES`] below which they are found.
const ROCKS: [(f64, Rock); 5] = [
	// Basalt, dark and without layers.
	(-0.36, rock(0x4f4a47, 0x6e655c, 0.2, 0.9)),
	// Granite.
	(-0.08, rock(0x857c73, 0xc4ae8b, 0.0, 1.0)),
	// Yellow sandstone.
	(0.14, rock(0x9a8160, 0xd9b984, 0.7, 0.3)),
	// Red sandstone, coloured by iron.
	(0.38, rock(0x8f4e30, 0xb26a3e, 1.0, 0.5)),
	// Limestone.
	(f64::INFINITY, rock(0xb5aa94, 0xd8cbb0, 0.6, 0.7)),
];

/// The rock at a position on the unit sphere.
pub fn rock_at(seed: u64, position: [f64; 3], pixel: f64) -> Rock {
	/// Width of the border between two rocks.
	const BORDER: f64 = 0.12;
	let value = PROVINCES.smooth(seed, position, pixel);
	let index = ROCKS.partition_point(|(limit, _)| *limit <= value);
	let (limit, a) = ROCKS[index];
	let Some((_, b)) = ROCKS.get(index + 1) else {
		return a;
	};
	let t = smoothstep((value - limit) / BORDER + 1.0);
	Rock {
		cliff: mix(a.cliff, b.cliff, t),
		soil: mix(a.soil, b.soil, t),
		layers: a.layers + (b.layers - a.layers) * t,
		hardness: a.hardness + (b.hardness - a.hardness) * t,
	}
}

impl Rock {
	/// Colour of a cliff at `height`, with the layers it cuts through.
	///
	/// `rise` is how many meters the ground rises within a pixel. Layers thinner
	/// than that cannot be drawn.
	pub fn cliff_at(&self, seed: u64, position: [f64; 3], pixel: f64, height: f64, rise: f64) -> Color {
		if self.layers <= 0.01 || rise > 60.0 {
			return self.cliff;
		}
		let height = height + 60.0 * FOLDS.smooth(seed, position, pixel);
		// Thicknesses without a common multiple, so the pattern does not repeat.
		let bands: f64 = [(130.0, 0.5), (47.0, 0.3), (19.0, 0.2)]
			.iter()
			.map(|(thickness, strength)| {
				let visible = smoothstep(2.0 - 4.0 * rise / thickness);
				strength * visible * (TAU * height / thickness).sin()
			})
			.sum();
		self.cliff.map(|v| v * (1.0 + 0.3 * self.layers * bands))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_rock_is_found_somewhere() {
		let mut found = [false; 5];
		for i in 0..4000 {
			let z = 1.0 - (2.0 * f64::from(i) + 1.0) / 4000.0;
			let (sin, cos) = (f64::from(i) * 2.399_963).sin_cos();
			let r = (1.0 - z * z).sqrt();
			let rock = rock_at(1, [r * cos, r * sin, z], 1e-2);
			for (index, (_, candidate)) in ROCKS.iter().enumerate() {
				found[index] |= rock == *candidate;
			}
		}
		assert_eq!(found, [true; 5]);
	}

	#[test]
	fn layers_too_thin_for_the_pixels_are_left_out() {
		let sandstone = ROCKS[3].1;
		let cliff = |rise| sandstone.cliff_at(1, [0.6, 0.0, 0.8], 1e-6, 30.0, rise);
		assert_eq!(cliff(100.0), sandstone.cliff);
		assert_ne!(cliff(1.0), sandstone.cliff);
	}
}
