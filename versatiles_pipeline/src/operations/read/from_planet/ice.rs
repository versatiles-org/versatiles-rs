//! Ice on the sea: a solid sheet around the poles, and floes that broke off it.

use super::{
	colors::{Color, mix, rgb},
	grids::Spot,
	noise::{Fractal, scattered, smoothstep, visibility},
	terrain::PLANET_RADIUS,
};

/// Bends the cracks, which otherwise would be straight and look like a honeycomb.
/// From 6 km down to a few meters.
const BENDS: [Fractal; 3] = [bend(27), bend(28), bend(29)];

/// How far [`BENDS`] move a crack, in planet radii.
const BEND: f64 = 1.6e-4;

const fn bend(stream: u64) -> Fractal {
	Fractal {
		stream,
		frequency: 1000.0,
		gain: 0.53,
		octaves: 12,
	}
}

/// Snow drifts on the ice, from 1 km down to a few meters.
const DRIFTS: Fractal = Fractal {
	stream: 25,
	frequency: 6000.0,
	gain: 0.55,
	octaves: 9,
};

/// Drifts the floes together in some places and apart in others, and opens the
/// sheet along some of its cracks only.
const DRIFT: Fractal = Fractal {
	stream: 26,
	frequency: 90.0,
	gain: 0.7,
	octaves: 7,
};

/// Sizes of floes in planet radii, and the share of the sea they cover right at
/// the edge of the sheet.
const FLOES: [(u64, f64, f64); 4] = [
	(70, 13_000.0 / PLANET_RADIUS, 0.2),
	(71, 4000.0 / PLANET_RADIUS, 0.3),
	(72, 1100.0 / PLANET_RADIUS, 0.3),
	(73, 260.0 / PLANET_RADIUS, 0.25),
];

/// How many °C warmer than the edge of the sheet the last floes melt.
const MELTED: f64 = 1.3;

const SHEET: Color = rgb(0xd3e0e9);
const FLOE: Color = rgb(0xdfe8ee);
/// Thin ice on a crack that has frozen over again.
const THIN: Color = rgb(0x7fa3b8);

/// The width in °C to blend an edge over that follows the temperature, so that it
/// is about two pixels wide. Close to the ground, temperature hardly changes from
/// pixel to pixel, and any fixed width would become fog.
pub fn edge_width(pixel_meters: f64) -> f64 {
	(6e-5 * pixel_meters).clamp(1e-5, 0.15)
}

/// Draws ice on `water`. `frost` is how many °C it is too cold for open water.
/// Returns the share of the ice as well.
pub fn draw(spot: Spot, frost: f64, water: Color) -> (Color, f64) {
	if frost <= -MELTED {
		return (water, 0.0);
	}
	let Spot {
		seed, position, pixel, ..
	} = spot;
	let sheet = smoothstep(frost / edge_width(pixel * PLANET_RADIUS) + 0.5);
	let drift = spot.smooth(&DRIFT);
	let snow = 1.0 + 0.05 * spot.smooth(&DRIFTS);
	let bent = [0, 1, 2].map(|i| position[i] + BEND * spot.smooth(&BENDS[i]));

	let mut color = water;
	let mut share = 0.0;
	if sheet < 1.0 {
		let near = (1.0 + frost / MELTED).clamp(0.0, 1.0) * smoothstep(1.4 * drift + 0.6);
		for (stream, size, most) in FLOES {
			let exists = most * near;
			let visible = visibility(size, pixel);
			let floe = if visible > 0.0 {
				let floe = floe_at(seed, stream, bent, size);
				// What is left of the floes gets smaller on the way.
				let gap = 0.04 + 0.22 * (1.0 - near);
				let covered = ((floe.to_edge - gap) * size / pixel + 0.5).clamp(0.0, 1.0);
				if floe.number < exists { covered } else { 0.0 }
			} else {
				0.0
			};
			// From far away, they only tint the sea, and faintly, or it would look foggy.
			let afar = 0.25 * exists;
			let floe = afar + (floe - afar) * visible;
			color = mix(color, FLOE.map(|v| v * snow), floe);
			share += (1.0 - share) * floe;
		}
	}
	if sheet > 0.0 {
		let mut ice = SHEET.map(|v| v * (snow + 0.03 * drift));
		// Close to its edge, the sheet cracks.
		let cracked = (1.0 - frost).max(0.0) * smoothstep(1.8 * drift);
		for (stream, size, _) in FLOES.into_iter().take(3) {
			let visible = visibility(size / 3.0, pixel);
			if cracked <= 0.01 || visible <= 0.0 {
				break;
			}
			// Only some of the cracks are open.
			let floe = floe_at(seed, stream, bent, size);
			let width = 0.035 * cracked * floe.gap;
			let crack = ((width - floe.to_edge) * size / pixel + 0.5).clamp(0.0, 1.0);
			let crack = crack * visible * (2.0 * width * size / pixel).min(1.0);
			ice = mix(ice, mix(THIN, water, cracked), crack);
		}
		color = mix(color, ice, sheet);
		share += (1.0 - share) * sheet;
	}
	(color, share)
}

/// The floe a position would be on if ice covered everything.
struct Floe {
	/// Distance to the next floe, in sizes of a floe.
	to_edge: f64,
	/// Random number of the floe, in 0..=1.
	number: f64,
	/// How wide the crack to the next floe is, in 0..=1.
	gap: f64,
}

/// Floes are the areas closest to one of many scattered points, so they are
/// angular and fit together.
fn floe_at(seed: u64, stream: u64, position: [f64; 3], size: f64) -> Floe {
	let far = ([1.0, 0.0, 0.0], 1.0, 0.0);
	let (mut first, mut second) = (far, far);
	scattered(seed, stream, position.map(|v| v / size), |way, [number, ..], _| {
		let distance = way.iter().map(|v| v * v).sum::<f64>().sqrt();
		if distance < first.1 {
			second = first;
			first = (way, distance, number);
		} else if distance < second.1 {
			second = (way, distance, number);
		}
	});
	let between = (0..3).map(|i| (first.0[i] - second.0[i]).powi(2)).sum::<f64>().sqrt();
	Floe {
		to_edge: (second.1 * second.1 - first.1 * first.1) / (2.0 * between.max(1e-6)),
		number: first.2,
		// The same from both sides of the crack.
		gap: smoothstep(1.6 * (first.2 - second.2).abs()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const WATER: Color = [20.0, 60.0, 100.0];

	/// The shares of ice along a line of 100 km.
	fn shares(frost: f64) -> Vec<f64> {
		(0..5000)
			.map(|i| draw(Spot::anywhere(1, [0.6, f64::from(i) * 3e-6, 0.8], 1e-6), frost, WATER).1)
			.collect()
	}

	fn mean(frost: f64) -> f64 {
		shares(frost).iter().sum::<f64>() / 5000.0
	}

	#[test]
	fn ice_gets_rare_towards_warmer_water() {
		assert!(mean(0.5) > 0.99);
		assert!(mean(-0.05) < 0.9);
		assert!(mean(-0.05) > mean(-0.7));
		assert!(mean(-2.0) < 1e-9);
	}

	#[test]
	fn ice_has_clear_edges_from_nearby() {
		let shares = shares(-0.1);
		let blurred = shares.iter().filter(|s| (0.1..0.9).contains(*s)).count();
		assert!(blurred < shares.len() / 10, "{blurred} of {} are blurred", shares.len());
	}
}
