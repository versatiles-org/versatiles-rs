//! Grouping tiles into boxes, so that they are read with few requests.

use std::collections::HashMap;

use anyhow::Result;
use versatiles_core::{TileBBox, TileCoord};

/// Boxes that cover `coords` and nothing else: runs side by side in a row,
/// those of the same extent in neighbouring rows joined. The ring of a chunk
/// comes out as up to four boxes.
pub fn boxes_covering(coords: &[TileCoord]) -> Result<Vec<TileBBox>> {
	let mut sorted = coords.to_vec();
	sorted.sort_by_key(|coord| (coord.level, coord.y, coord.x));
	sorted.dedup();

	let mut boxes: Vec<(TileCoord, TileCoord)> = Vec::new();
	// The last box that has a given extent in x, which a run may extend.
	let mut open: HashMap<(u8, u32, u32), usize> = HashMap::new();
	for run in sorted.chunk_by(|a, b| a.level == b.level && a.y == b.y && a.x + 1 == b.x) {
		let (first, last) = (run[0], run[run.len() - 1]);
		let key = (first.level, first.x, last.x);
		match open.get(&key) {
			Some(&index) if boxes[index].1.y + 1 == last.y => boxes[index].1 = last,
			_ => {
				open.insert(key, boxes.len());
				boxes.push((first, last));
			}
		}
	}
	boxes
		.into_iter()
		.map(|(min, max)| TileBBox::from_min_and_max(min.level, min.x, min.y, max.x, max.y))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn boxes(coords: &[(u32, u32)]) -> Vec<[u32; 4]> {
		let coords: Vec<TileCoord> = coords.iter().map(|&(x, y)| TileCoord::new(5, x, y).unwrap()).collect();
		boxes_covering(&coords)
			.unwrap()
			.iter()
			.map(|b| {
				[
					b.x_min().unwrap(),
					b.y_min().unwrap(),
					b.x_max().unwrap(),
					b.y_max().unwrap(),
				]
			})
			.collect()
	}

	#[test]
	fn boxes_cover_the_tiles_and_nothing_else() {
		assert_eq!(boxes(&[]), [] as [[u32; 4]; 0]);
		assert_eq!(boxes(&[(3, 4), (3, 4)]), [[3, 4, 3, 4]]);
		assert_eq!(
			boxes(&[(1, 1), (0, 0), (1, 0), (0, 1)]),
			[[0, 0, 1, 1]],
			"a block is one box"
		);
		assert_eq!(boxes(&[(0, 0), (1, 0), (0, 1)]), [[0, 0, 1, 0], [0, 1, 0, 1]]);
		assert_eq!(
			boxes(&[(0, 0), (0, 2)]),
			[[0, 0, 0, 0], [0, 2, 0, 2]],
			"not across a gap"
		);
	}
}
