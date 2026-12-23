//! Trees, seen from above: clumps and clearings from afar, single crowns with
//! their shadows from nearby.

use super::{
	colors::{Color, mix, rgb},
	noise::{Fractal, scattered, smoothstep, visibility},
	terrain::PLANET_RADIUS,
};

/// Clumps and clearings, from 60 km down to 120 m. If they all had about the same
/// size, a savanna would look like the fur of a leopard.
/// Finer ones would let a tree and its shadow disagree about whether it exists.
const CLUMPS: Fractal = Fractal {
	stream: 30,
	frequency: 100.0,
	gain: 0.88,
	octaves: 10,
};

/// Tells the crowns apart from the noises of the planet.
const CROWNS: u64 = 31;

/// There is at most one tree per cube of this size, in planet radii: 9 m.
const CELL: f64 = 9.0 / PLANET_RADIUS;

/// Radius of the smallest and of the largest crown, in cells.
const RADIUS: (f64, f64) = (0.4, 0.95);

/// How far a tree throws its shadow, in cells.
const SHADOW: f64 = 0.6;

const CROWN: Color = rgb(0x35491f);

/// Share of the ground below crowns if a share `density` of all cells has a tree.
fn cover(density: f64) -> f64 {
	// Mean volume of a crown in cells. Crowns are placed independently of each
	// other, so the share they leave free falls exponentially.
	1.0 - (-1.55 * density).exp()
}

/// Draws trees on ground of the colour `average`, which includes them already.
///
/// `density` is the share, in 0..=1, of all places for a tree that have one, and
/// `sun` the direction to the sun along the ground.
pub fn draw(seed: u64, position: [f64; 3], pixel: f64, density: f64, sun: [f64; 3], average: Color) -> Color {
	if density <= 0.01 {
		return average;
	}
	// In a forest, all that is seen are the crowns.
	let crown = mix(CROWN, average, density);
	let mean = cover(density);
	let open = [0, 1, 2].map(|i| ((average[i] - mean * crown[i]) / (1.0 - mean)).clamp(0.0, 235.0));

	let clumps = CLUMPS.smooth(seed, position, pixel);
	let density = (density + 0.9 * density.sqrt() * (1.1 - density) * clumps).clamp(0.0, 1.0);

	let visible = visibility(1.5 * CELL, pixel);
	let from_afar = mix(open, crown, cover(density));
	if visible <= 0.0 {
		return from_afar;
	}
	mix(
		from_afar,
		nearby(seed, position, pixel, density, sun, open, crown),
		visible,
	)
}

/// The colour if single trees are visible.
fn nearby(seed: u64, position: [f64; 3], pixel: f64, density: f64, sun: [f64; 3], open: Color, crown: Color) -> Color {
	let place = position.map(|v| v / CELL);
	let blur = pixel / CELL;
	let tree = highest(seed, place, density, blur);
	// Below the trees, the ground is in the shadow of those towards the sun.
	let towards_sun = [0, 1, 2].map(|i| place[i] + SHADOW * sun[i]);
	let shadow = if tree.share < 1.0 {
		highest(seed, towards_sun, density, blur).share
	} else {
		0.0
	};
	let ground = open.map(|v| v * (1.0 - 0.45 * shadow));
	// A crown is a dome, bright on the side of the sun.
	let facing: f64 = (0..3).map(|i| tree.from_center[i] * sun[i]).sum();
	let light = 1.0 + 0.4 * facing + 0.25 * (tree.shade - 0.5);
	mix(ground, crown.map(|v| v * light), tree.share)
}

struct Tree {
	/// How much of the pixel it covers, in 0..=1.
	share: f64,
	/// Position relative to the middle of the crown, in radii of the crown.
	from_center: [f64; 3],
	/// How bright its leaves are, in 0..=1.
	shade: f64,
}

/// The tree with the highest crown at `place`, which is in cells.
fn highest(seed: u64, place: [f64; 3], density: f64, blur: f64) -> Tree {
	let mut top = f64::MIN;
	let mut tree = Tree {
		share: 0.0,
		from_center: [0.0; 3],
		shade: 0.5,
	};
	scattered(seed, CROWNS, place, |offset, [exists, size, shade]| {
		// Fades in with the density, so that no crown is cut off where it changes.
		let grown = smoothstep((density - exists) / 0.08);
		if grown <= 0.0 {
			return;
		}
		let radius = grown * (RADIUS.0 + (RADIUS.1 - RADIUS.0) * size);
		let distance = offset.iter().map(|v| v * v).sum::<f64>().sqrt();
		let share = ((radius - distance) / blur + 0.5).clamp(0.0, 1.0);
		if share > 0.0 && radius - distance > top {
			top = radius - distance;
			tree = Tree {
				share,
				from_center: offset.map(|v| v / radius.max(distance)),
				shade,
			};
		}
	});
	tree
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Mean colour of `draw` along a line of 20 km.
	fn mean(density: f64, pixel: f64, average: Color) -> Color {
		let mut sum = [0.0; 3];
		for i in 0..20_000 {
			let position = [0.6, f64::from(i) * 1.6e-7, 0.8];
			let color = draw(1, position, pixel, density, [0.0, 0.6, 0.8], average);
			sum = [0, 1, 2].map(|i| sum[i] + color[i] / 20_000.0);
		}
		sum
	}

	#[test]
	fn far_trees_have_the_average_colour() {
		let average = [120.0, 130.0, 70.0];
		for density in [0.0, 0.1, 0.5, 1.0] {
			let color = mean(density, 1e-2, average);
			assert!(
				(0..3).all(|i| (color[i] - average[i]).abs() < 1.0),
				"{density}: {color:?}"
			);
		}
	}

	#[test]
	fn single_trees_are_about_as_bright_as_a_forest_from_afar() {
		let average = [120.0, 130.0, 70.0];
		for density in [0.1, 0.5, 1.0] {
			let near = mean(density, 1e-7, average);
			assert!(
				(0..3).all(|i| (near[i] - average[i]).abs() < 20.0),
				"{density}: {near:?}"
			);
		}
	}
}
