//! Trees, seen from above: clumps and clearings from afar, single crowns with
//! their shadows from nearby.

use std::collections::HashMap;

use super::{
	colors::{Color, mix, rgb},
	globe::normalize,
	noise::{Fractal, scattered, smoothstep, visibility},
	terrain::PLANET_RADIUS,
};

/// Clumps and clearings, from 60 km down to 120 m. If they all had about the same
/// size, a savanna would look like the fur of a leopard.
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

/// Branches that reach out of a crown and gaps between them, from 4 m down to 25 cm.
/// This and [`LEAVES`] are in cells instead of planet radii, and every tree has its
/// own piece of them.
const BRANCHES: Fractal = Fractal {
	stream: 35,
	frequency: 2.2,
	gain: 0.6,
	octaves: 5,
};

/// Bunches of leaves on a crown, from 2 m down to 15 cm.
const LEAVES: Fractal = Fractal {
	stream: 36,
	frequency: 4.0,
	gain: 0.75,
	octaves: 5,
};

/// How far a tree throws its shadow, in cells.
const SHADOW: f64 = 0.6;

const CROWN: Color = rgb(0x35491f);

/// Share of the ground below crowns if a share `density` of all cells has a tree.
fn cover(density: f64) -> f64 {
	// Mean volume of a crown in cells. Crowns are placed independently of each
	// other, so the share they leave free falls exponentially.
	1.0 - (-1.55 * density).exp()
}

/// The trees at a place, as seen from afar.
#[derive(Clone, Copy, Debug, Default)]
pub struct Woods {
	/// The share, in 0..=1, of all places for a tree that have one.
	pub density: f64,
	pub crown: Color,
}

impl Woods {
	/// Splits the colour `average` of a biome into the ground and its trees, whose
	/// mean density is `density`.
	pub fn split(seed: u64, position: [f64; 3], pixel: f64, density: f64, average: Color) -> (Color, Self) {
		if density <= 0.01 {
			return (average, Self::default());
		}
		// In a forest, all that is seen are the crowns.
		let crown = mix(CROWN, average, density);
		let mean = cover(density);
		let open = [0, 1, 2].map(|i| ((average[i] - mean * crown[i]) / (1.0 - mean)).clamp(0.0, 235.0));

		let clumps = CLUMPS.smooth(seed, position, pixel);
		let density = (density + 0.9 * density.sqrt() * (1.1 - density) * clumps).clamp(0.0, 1.0);
		(open, Self { density, crown })
	}

	/// The colour of the ground `open` with these trees on it.
	pub fn over(&self, open: Color) -> Color {
		mix(open, self.crown, cover(self.density))
	}
}

/// In pixels larger than this, crowns are dots, and nobody sees whether one is cut
/// off. So the slow look at every trunk is not worth it. In planet radii: 3 m.
const DOTS: f64 = 3.0 / PLANET_RADIUS;

/// Whether pixels of this size show single trees.
pub fn are_visible(pixel: f64) -> bool {
	visibility(1.5 * CELL, pixel) > 0.0
}

/// The single trees of a tile.
///
/// Whether a tree grows depends on the ground at its trunk alone. If every pixel
/// decided for itself, crowns would be cut off at the edge of a forest or a river.
#[derive(Debug, Default)]
pub struct Forest {
	/// The woods at the trunks of the trees seen so far.
	trunks: HashMap<u64, Woods>,
}

impl Forest {
	/// Draws the trees around `position` on the ground `open`. From afar, there are
	/// the trees `woods`. `sun` is the direction to the sun along the ground, and
	/// `woods_at` looks up what grows at a position.
	#[expect(clippy::too_many_arguments, reason = "each is a different property of the pixel")]
	pub fn draw(
		&mut self,
		seed: u64,
		position: [f64; 3],
		pixel: f64,
		sun: [f64; 3],
		open: Color,
		woods: &Woods,
		mut woods_at: impl FnMut([f64; 3]) -> Woods,
	) -> Color {
		let visible = visibility(1.5 * CELL, pixel);
		let from_afar = woods.over(open);
		if visible <= 0.0 {
			return from_afar;
		}
		let here = (pixel > DOTS).then_some(*woods);
		let place = position.map(|v| v / CELL);
		let blur = pixel / CELL;
		let tree = self.highest(seed, place, blur, here, &mut woods_at);
		// Below the trees, the ground is in the shadow of those towards the sun.
		let towards_sun = [0, 1, 2].map(|i| place[i] + SHADOW * sun[i]);
		let shadow = if tree.share < 1.0 {
			self.highest(seed, towards_sun, blur, here, &mut woods_at).share
		} else {
			0.0
		};
		let ground = open.map(|v| v * (1.0 - 0.45 * shadow));
		// A crown is a dome, bright on the side of the sun.
		let facing: f64 = (0..3).map(|i| tree.from_center[i] * sun[i]).sum();
		let light = 1.0 + 0.35 * facing + 0.25 * (tree.shade - 0.5);
		// So are the bunches of leaves on it, and between them it is dark.
		let leaves = |towards_sun: f64| {
			let place = [0, 1, 2].map(|i| tree.leaves[i] + towards_sun * sun[i]);
			LEAVES.smooth(seed, place, blur)
		};
		let light = if tree.share > 0.0 {
			let bunch = leaves(0.0);
			light * (1.0 + 0.55 * (bunch - leaves(0.1)) + 0.15 * bunch).clamp(0.45, 1.6)
		} else {
			light
		};
		let nearby = mix(ground, tree.crown.map(|v| v * light), tree.share);
		mix(from_afar, nearby, visible)
	}

	/// The tree with the highest crown at `place`, which is in cells. With `here`,
	/// these are the woods at all the trunks.
	fn highest(
		&mut self,
		seed: u64,
		place: [f64; 3],
		blur: f64,
		here: Option<Woods>,
		woods_at: &mut impl FnMut([f64; 3]) -> Woods,
	) -> Tree {
		let mut top = f64::MIN;
		let mut tree = Tree {
			share: 0.0,
			from_center: [0.0; 3],
			shade: 0.5,
			leaves: [0.0; 3],
			crown: CROWN,
		};
		scattered(seed, CROWNS, place, |offset, [exists, size, shade], id| {
			let largest = RADIUS.0 + (RADIUS.1 - RADIUS.0) * size;
			let distance = offset.iter().map(|v| v * v).sum::<f64>().sqrt();
			if distance >= (1.5 * largest).min(1.0) + blur / 2.0 {
				return;
			}
			let woods = here.unwrap_or_else(|| {
				*self.trunks.entry(id).or_insert_with(|| {
					let trunk = [0, 1, 2].map(|i| (place[i] - offset[i]) * CELL);
					woods_at(normalize(trunk))
				})
			});
			// Where trees get rare, they are smaller.
			let grown = smoothstep((woods.density - exists) / 0.08);
			if grown <= 0.0 {
				return;
			}
			let shift = [0, 21, 42].map(|bit| ((id >> bit) & 0xfff) as f64);
			let leaves = [0, 1, 2].map(|i| offset[i] + shift[i]);
			// Small trees have small branches.
			let from_trunk = [0, 1, 2].map(|i| offset[i] / grown + shift[i]);
			let branches = 1.0 + 0.3 * BRANCHES.smooth(seed, from_trunk, blur / grown);
			// No crown may reach further than to the next cell.
			let radius = grown * (largest * branches).min(1.0);
			let share = ((radius - distance) / blur + 0.5).clamp(0.0, 1.0);
			if share > 0.0 && radius - distance > top {
				top = radius - distance;
				tree = Tree {
					share,
					from_center: offset.map(|v| v / radius.max(distance)),
					shade,
					leaves,
					crown: tint(woods.crown, shift[0] / 4095.0 - 0.5),
				};
			}
		});
		tree
	}
}

/// Makes a crown more yellow or more blue, by `warmth` in -0.5..=0.5.
fn tint([r, g, b]: Color, warmth: f64) -> Color {
	[
		r * (1.0 + 0.22 * warmth),
		g * (1.0 + 0.06 * warmth),
		b * (1.0 - 0.15 * warmth),
	]
}

struct Tree {
	/// How much of the pixel it covers, in 0..=1.
	share: f64,
	/// Position relative to the middle of the crown, in radii of the crown.
	from_center: [f64; 3],
	/// How bright its leaves are, in 0..=1.
	shade: f64,
	/// Where in [`LEAVES`] its leaves are.
	leaves: [f64; 3],
	crown: Color,
}

#[cfg(test)]
mod tests {
	use super::*;

	const SUN: [f64; 3] = [0.0, 0.6, 0.8];

	fn draw(position: [f64; 3], pixel: f64, density: f64, average: Color) -> Color {
		let woods = |position, pixel| Woods::split(1, position, pixel, density, average);
		let (open, afar) = woods(position, pixel);
		Forest::default().draw(1, position, pixel, SUN, open, &afar, |trunk| woods(trunk, 1e-6).1)
	}

	/// Mean colour of `draw` along a line of 20 km.
	fn mean(density: f64, pixel: f64, average: Color) -> Color {
		let mut sum = [0.0; 3];
		for i in 0..20_000 {
			let position = [0.6, f64::from(i) * 1.6e-7, 0.8];
			let color = draw(position, pixel, density, average);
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

	/// Trees grow on one side of a line only, but their crowns reach across it.
	#[test]
	fn crowns_are_not_cut_off_where_the_forest_ends() {
		let edge = 0.1;
		let crown = [0.0, 100.0, 0.0];
		let woods_at = |trunk: [f64; 3]| Woods {
			density: if trunk[1] < edge { 1.0 } else { 0.0 },
			crown,
		};
		let mut forest = Forest::default();
		let mut covered = |meters: f64| {
			(0..500)
				.filter(|i| {
					let y = edge + meters / PLANET_RADIUS;
					let (sin, cos) = (f64::from(*i) * 1e-6).sin_cos();
					let radius = (1.0 - y * y).sqrt();
					let position = [radius * cos, y, radius * sin];
					let open = [200.0; 3];
					let color = forest.draw(1, position, 1e-8, SUN, open, &Woods::default(), woods_at);
					color[0] < 50.0
				})
				.count()
		};
		assert!(covered(-20.0) > 300);
		let across = covered(2.0);
		assert!((50..450).contains(&across), "{across} of 500 places are below a crown");
		assert_eq!(covered(20.0), 0);
	}
}
