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

/// How far from its trunk the shadow of a broadleaf crown is, in radii of the
/// crown, and at most in cells. Less than two, or there would be a gap.
const SHADOW: (f64, f64) = (1.25, 0.95);

/// Radius of a trunk, in radii of the crown.
const TRUNK: f64 = 0.09;

/// Height of the sun: how much of its light goes along the ground, and down.
const SUN: (f64, f64) = (0.77, 0.64);

/// Radius of the smallest and of the largest conifer, in cells. They are narrower.
const CONIFER_RADIUS: (f64, f64) = (0.33, 0.58);

/// How far below or above the ground the middle of a conifer's cell may be, in
/// cells. It is a cone and not a ball, so it is as wide wherever that is.
const CONIFER_DEPTH: f64 = 0.8;

/// Length of a conifer's shadow, in radii.
const CONIFER_SHADOW: f64 = 2.3;

/// Tiers of branches on a conifer.
const TIERS: f64 = 3.6;

/// Colour of needles relative to that of leaves: a bit darker and more blue.
const NEEDLES: [f64; 3] = [0.86, 0.96, 0.95];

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
	/// The share of conifers among them, in 0..=1.
	pub conifers: f64,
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
		(
			open,
			Self {
				density,
				crown,
				conifers: 0.0,
			},
		)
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
		let tree = self.highest(seed, place, blur, sun, here, &mut woods_at);
		// Below the trees, the ground is in the shadow of those towards the sun.
		let shadow = if tree.share < 1.0 {
			self.shadow(seed, place, blur, sun, here, &mut woods_at)
		} else {
			0.0
		};
		let ground = open.map(|v| v * (1.0 - 0.45 * shadow));
		let light = tree.light + 0.2 * (tree.shade - 0.5);
		// Bunches of leaves are bright on the side of the sun, too, and between them it
		// is dark.
		let leaves = |towards_sun: f64| {
			let place = [0, 1, 2].map(|i| tree.leaves[i] + towards_sun * sun[i]);
			LEAVES.smooth(seed, place, blur)
		};
		let light = if tree.share > 0.0 {
			let bunch = leaves(0.0);
			light * (1.0 + tree.texture * (bunch - leaves(0.1) + 0.27 * bunch)).clamp(0.45, 1.6)
		} else {
			light
		};
		let nearby = mix(ground, tree.crown.map(|v| v * light), tree.share);
		mix(from_afar, nearby, visible)
	}

	/// Calls `visit` for every tree whose trunk is less than a cell from `place`,
	/// which is in cells. With `here`, these are the woods at all the trunks.
	fn visit(
		&mut self,
		seed: u64,
		place: [f64; 3],
		here: Option<Woods>,
		woods_at: &mut impl FnMut([f64; 3]) -> Woods,
		mut visit: impl FnMut(&Plant),
	) {
		let up = normalize(place);
		scattered(seed, CROWNS, place, |offset, [exists, size, shade], id| {
			let depth = dot(offset, up);
			let along = [0, 1, 2].map(|i| offset[i] - depth * up[i]);
			let mut plant = Plant {
				id,
				offset,
				along,
				distance: dot(along, along).sqrt(),
				depth,
				grown: 1.0,
				size,
				shade,
				is_conifer: false,
				crown: CROWN,
			};
			// To look up the woods is slow, so only where the tree could matter.
			let may_be_conifer = depth.abs() < CONIFER_DEPTH;
			if plant.radius() <= 0.0 && !may_be_conifer {
				return;
			}
			let woods = here.unwrap_or_else(|| {
				*self.trunks.entry(id).or_insert_with(|| {
					let trunk = [0, 1, 2].map(|i| (place[i] - offset[i]) * CELL);
					woods_at(normalize(trunk))
				})
			});
			// Where trees get rare, they are smaller.
			plant.grown = smoothstep((woods.density - exists) / 0.08);
			// Another random number, from the digits that hardly change the shade.
			plant.is_conifer = (shade * 997.0).fract() < woods.conifers;
			if plant.grown <= 0.0 || (plant.is_conifer && !may_be_conifer) {
				return;
			}
			plant.crown = woods.crown;
			visit(&plant);
		});
	}

	/// The tree with the highest crown at `place`, which is in cells.
	fn highest(
		&mut self,
		seed: u64,
		place: [f64; 3],
		blur: f64,
		sun: [f64; 3],
		here: Option<Woods>,
		woods_at: &mut impl FnMut([f64; 3]) -> Woods,
	) -> Tree {
		let mut top = f64::MIN;
		let mut tree = Tree {
			share: 0.0,
			light: 1.0,
			texture: 0.0,
			shade: 0.5,
			leaves: [0.0; 3],
			crown: CROWN,
		};
		self.visit(seed, place, here, woods_at, |plant| {
			let (inside, height) = if plant.is_conifer {
				let inside = plant.cone(seed, blur);
				(inside, 1.7 * inside)
			} else {
				let inside = plant.dome(seed, blur, plant.along);
				(inside, inside)
			};
			let share = (inside / blur + 0.5).clamp(0.0, 1.0);
			if share <= 0.0 || height <= top {
				return;
			}
			top = height;
			let shift = plant.shift();
			let crown = tint(plant.crown, shift[0] / 4095.0 - 0.5);
			tree = Tree {
				share,
				light: plant.light(sun, inside, blur),
				texture: if plant.is_conifer { 0.25 } else { 0.55 },
				shade: plant.shade,
				leaves: [0, 1, 2].map(|i| plant.offset[i] + shift[i]),
				crown: if plant.is_conifer {
					[0, 1, 2].map(|i| crown[i] * NEEDLES[i])
				} else {
					crown
				},
			};
		});
		tree
	}

	/// How much of the ground at `place`, which is in cells, is in the shadow of
	/// a tree, in 0..=1.
	fn shadow(
		&mut self,
		seed: u64,
		place: [f64; 3],
		blur: f64,
		sun: [f64; 3],
		here: Option<Woods>,
		woods_at: &mut impl FnMut([f64; 3]) -> Woods,
	) -> f64 {
		let mut shadow: f64 = 0.0;
		// Every step finds the trees at least 0.6 cells around it, so together they
		// find all whose shadow may reach this place.
		for step in [0.3, 0.6, 0.95] {
			let towards_sun = [0, 1, 2].map(|i| place[i] + step * sun[i]);
			self.visit(seed, towards_sun, here, woods_at, |plant| {
				// How far from the trunk this place is, away from the sun and aside.
				let to_sun = dot(plant.along, sun);
				let away = step - to_sun;
				let aside = [0, 1, 2].map(|i| plant.along[i] - to_sun * sun[i]);
				let radius = plant.radius();
				let inside = if plant.is_conifer {
					// The shadow of a cone is a triangle.
					let behind = away / (CONIFER_SHADOW * radius);
					if !(0.0..=1.0).contains(&behind) {
						return;
					}
					radius * (1.0 - behind) - dot(aside, aside).sqrt()
				} else {
					let length = (SHADOW.0 * radius).min(SHADOW.1);
					let from_crown = [0, 1, 2].map(|i| aside[i] + (length - away) * sun[i]);
					let crown = plant.dome(seed, blur, from_crown);
					if (0.0..=length).contains(&away) {
						crown.max(TRUNK * radius - dot(aside, aside).sqrt())
					} else {
						crown
					}
				};
				shadow = shadow.max((inside / blur + 0.5).clamp(0.0, 1.0));
			});
		}
		shadow
	}
}

/// A tree near a place. All lengths are in cells.
struct Plant {
	id: u64,
	/// The way from the middle of its crown to the place.
	offset: [f64; 3],
	/// The same, but only along the ground.
	along: [f64; 3],
	/// Length of `along`.
	distance: f64,
	/// How far the middle of its crown is below or above the ground.
	depth: f64,
	/// How much of its full size it has, in 0..=1.
	grown: f64,
	/// Its size among trees of its kind, in 0..=1.
	size: f64,
	/// How bright its leaves are, in 0..=1.
	shade: f64,
	is_conifer: bool,
	crown: Color,
}

impl Plant {
	/// Radius of the crown without its branches.
	fn radius(&self) -> f64 {
		let (smallest, largest) = if self.is_conifer { CONIFER_RADIUS } else { RADIUS };
		let radius = self.grown * (smallest + (largest - smallest) * self.size);
		if self.is_conifer {
			radius
		} else {
			// The ground cuts through a ball.
			(radius * radius - self.depth * self.depth).max(0.0).sqrt()
		}
	}

	/// Where in the noises its own piece begins.
	fn shift(&self) -> [f64; 3] {
		[0, 21, 42].map(|bit| ((self.id >> bit) & 0xfff) as f64)
	}

	/// How far a place is inside of the crown of a broadleaf tree. `away` is the way
	/// there from the middle of the crown along the ground.
	fn dome(&self, seed: u64, blur: f64, away: [f64; 3]) -> f64 {
		let (radius, distance) = (self.radius(), dot(away, away).sqrt());
		if radius <= 0.0 || distance > 1.5 * radius + blur {
			return -1.0;
		}
		let shift = self.shift();
		// Small trees have small branches.
		let from_trunk = [0, 1, 2].map(|i| away[i] / self.grown + shift[i]);
		let branches = 1.0 + 0.3 * BRANCHES.smooth(seed, from_trunk, blur / self.grown);
		// No crown may reach further than to the next cell.
		let furthest = (1.0 - self.depth * self.depth).max(0.0).sqrt();
		(radius * branches).min(furthest) - distance
	}

	/// How much light falls on the crown at the place, relative to flat ground.
	/// `inside` is how far it is inside of the crown.
	fn light(&self, sun: [f64; 3], inside: f64, blur: f64) -> f64 {
		// From 0 in the middle to 1 at the edge, wherever the branches end.
		let out = self.distance / (self.distance + inside.max(0.0)).max(1e-9);
		// The way the surface leans towards the sun.
		let lean = dot(self.along, sun) / self.distance.max(1e-9);
		if self.is_conifer {
			// All of a cone is equally steep, except for the blunt tip.
			let lean = 0.87 * lean * (out / 0.1).min(1.0);
			let direct = (lean * SUN.0 + 0.5 * SUN.1).max(0.0);
			// Its branches grow in tiers, each in the shade of the one above.
			let tier = (TIERS * out).fract();
			let visible = visibility(self.radius() / TIERS, blur);
			(0.62 + 1.02 * soft(direct)) * (1.12 - 0.24 * out) * (1.0 + 0.4 * (tier - 0.5) * visible)
		} else {
			let up = (1.0 - out * out).max(0.0).sqrt();
			let direct = (out * lean * SUN.0 + up * SUN.1).max(0.0);
			0.58 + 0.66 * soft(direct)
		}
	}

	/// How far the place is inside of the crown of a conifer.
	fn cone(&self, seed: u64, blur: f64) -> f64 {
		let distance = self.distance;
		if distance > 1.5 * self.radius() + blur {
			return -1.0;
		}
		// Branches grow straight away from the trunk, so only the direction counts.
		let (shift, near) = (self.shift(), distance.max(1e-3));
		let direction = [0, 1, 2].map(|i| 1.6 * self.along[i] / near + shift[i]);
		let branches = 1.0 + 0.45 * BRANCHES.smooth(seed, direction, 1.6 * blur / near);
		self.radius() * branches - distance
	}
}

/// Leaves point in all directions and let light through, so a crown has no bright
/// spot where it faces the sun, as smooth plastic has.
fn soft(direct: f64) -> f64 {
	1.05 * direct * (1.0 - 0.3 * direct * direct)
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
	a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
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
	/// How much light its side gets here, relative to flat ground.
	light: f64,
	/// How strong the light and shade of its leaves are.
	texture: f64,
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

	fn draw(position: [f64; 3], pixel: f64, density: f64, conifers: f64, average: Color) -> Color {
		let woods = |position, pixel| {
			let (open, woods) = Woods::split(1, position, pixel, density, average);
			(open, Woods { conifers, ..woods })
		};
		let (open, afar) = woods(position, pixel);
		Forest::default().draw(1, position, pixel, SUN, open, &afar, |trunk| woods(trunk, 1e-6).1)
	}

	/// Mean colour of `draw` along a line of 20 km.
	fn mean(density: f64, conifers: f64, pixel: f64, average: Color) -> Color {
		let mut sum = [0.0; 3];
		for i in 0..20_000 {
			let position = [0.6, f64::from(i) * 1.6e-7, 0.8];
			let color = draw(position, pixel, density, conifers, average);
			sum = [0, 1, 2].map(|i| sum[i] + color[i] / 20_000.0);
		}
		sum
	}

	#[test]
	fn far_trees_have_the_average_colour() {
		let average = [120.0, 130.0, 70.0];
		for density in [0.0, 0.1, 0.5, 1.0] {
			let color = mean(density, 0.5, 1e-2, average);
			assert!(
				(0..3).all(|i| (color[i] - average[i]).abs() < 1.0),
				"{density}: {color:?}"
			);
		}
	}

	#[test]
	fn single_trees_are_about_as_bright_as_a_forest_from_afar() {
		let average = [120.0, 130.0, 70.0];
		for (density, conifers) in [(0.1, 0.0), (0.5, 0.0), (1.0, 0.0), (0.1, 1.0), (0.5, 1.0), (1.0, 1.0)] {
			let near = mean(density, conifers, 1e-7, average);
			assert!(
				(0..3).all(|i| (near[i] - average[i]).abs() < 25.0),
				"{density}, {conifers}: {near:?}"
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
			conifers: 0.0,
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
