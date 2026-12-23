//! A grid of cells over the whole sphere: the six faces of a cube, blown up.

use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};

#[derive(Clone, Copy, Debug)]
pub struct Globe {
	/// Cells along the edge of a face.
	size: u32,
}

/// Where a position is in the grid.
#[derive(Clone, Copy, Debug)]
pub struct Place {
	pub cell: u32,
	/// Position in the cell, in 0..1.
	pub inside: (f64, f64),
}

impl Globe {
	pub fn new(size: u32) -> Self {
		Self { size }
	}

	/// Number of cells.
	pub fn len(self) -> u32 {
		6 * self.size * self.size
	}

	/// Width of a cell in planet radii. Those at the corners of a face are smaller.
	pub fn cell_width(self) -> f64 {
		FRAC_PI_2 / f64::from(self.size)
	}

	/// Position on the unit sphere of a point in a cell, which may be outside of 0..1.
	pub fn position(self, cell: u32, inside: (f64, f64)) -> [f64; 3] {
		let row = cell / self.size;
		let (face, y, x) = (row / self.size, row % self.size, cell % self.size);
		let tangent = |index: u32, inside: f64| ((f64::from(index) + inside) * self.cell_width() - FRAC_PI_4).tan();
		let axis = (face / 2) as usize;
		let mut position = [0.0; 3];
		position[axis] = if face % 2 == 0 { 1.0 } else { -1.0 };
		position[(axis + 1) % 3] = tangent(x, inside.0);
		position[(axis + 2) % 3] = tangent(y, inside.1);
		normalize(position)
	}

	/// The cell that contains a position, which need not have length 1.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to the cells of a face before the cast"
	)]
	pub fn locate(self, position: [f64; 3]) -> Place {
		let size = position.map(f64::abs);
		let axis = if size[0] >= size[1] && size[0] >= size[2] {
			0
		} else if size[1] >= size[2] {
			1
		} else {
			2
		};
		let along = |i: usize| {
			let angle = (position[(axis + i) % 3] / size[axis]).atan() + FRAC_PI_4;
			(angle / self.cell_width()).clamp(0.0, f64::from(self.size) - 1e-9)
		};
		let (x, y) = (along(1), along(2));
		let face = 2 * axis as u32 + u32::from(position[axis] < 0.0);
		Place {
			cell: (face * self.size + y as u32) * self.size + x as u32,
			inside: (x.fract(), y.fract()),
		}
	}

	/// The cell a few steps away. Beyond the edge of a face, it is the one that
	/// is there on the next face.
	pub fn step(self, cell: u32, dx: i32, dy: i32) -> u32 {
		let (x, y) = (cell % self.size, cell / self.size % self.size);
		let stays = |v: u32, d: i32| v.checked_add_signed(d).is_some_and(|v| v < self.size);
		if stays(x, dx) && stays(y, dy) {
			return cell
				.wrapping_add_signed(dx)
				.wrapping_add_signed(dy * self.size.cast_signed());
		}
		self
			.locate(self.position(cell, (0.5 + f64::from(dx), 0.5 + f64::from(dy))))
			.cell
	}

	/// The eight cells around a cell. At a corner of the cube, some are the same.
	pub fn neighbors(self, cell: u32) -> [u32; 8] {
		[(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)].map(|(dx, dy)| self.step(cell, dx, dy))
	}
}

pub fn normalize(v: [f64; 3]) -> [f64; 3] {
	let length = v.iter().map(|v| v * v).sum::<f64>().sqrt();
	v.map(|v| v / length)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_cell_is_found_at_its_position() {
		let globe = Globe::new(16);
		for cell in 0..globe.len() {
			let place = globe.locate(globe.position(cell, (0.3, 0.8)));
			assert_eq!(place.cell, cell);
			assert!((place.inside.0 - 0.3).abs() < 1e-9 && (place.inside.1 - 0.8).abs() < 1e-9);
		}
	}

	#[test]
	fn neighbors_are_close_even_across_the_edges_of_the_cube() {
		let globe = Globe::new(16);
		for cell in 0..globe.len() {
			let here = globe.position(cell, (0.5, 0.5));
			for neighbor in globe.neighbors(cell) {
				let there = globe.position(neighbor, (0.5, 0.5));
				let distance = (0..3).map(|i| (here[i] - there[i]).powi(2)).sum::<f64>().sqrt();
				assert!(distance < 1.7 * globe.cell_width(), "{cell} and {neighbor}: {distance}");
			}
		}
	}
}
