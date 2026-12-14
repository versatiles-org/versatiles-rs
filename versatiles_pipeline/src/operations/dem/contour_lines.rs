//! Contour lines from the heights of a tile, for `dem_contour`.
//!
//! The heights are averaged onto the corners of the pixels, as
//! maplibre-contour does, and marching squares runs on the cells between the
//! corners. The corners have two advantages over the pixel centers. The
//! average takes the worst of the steps out of rounded heights, and a tile's
//! edge runs along corners, whose heights two adjacent tiles compute from the
//! same four pixels. So a line has a point exactly on the edge it crosses, and
//! it is the same point in both tiles.

use std::{collections::BTreeMap, ops::RangeInclusive};

use anyhow::{Result, ensure};
use geo::{Euclidean, Length, Simplify};
use geo_types::{Coord, LineString};

use super::neighbourhood::{Border, Missing};

/// How many pixels the lines run on beyond the edge of the tile, so that a
/// line drawn several pixels wide has no notch where two tiles meet. As in
/// maplibre-contour.
const BUFFER: u32 = 1;

/// The heights around a tile its contour lines take: a corner is the average
/// of the pixels on all sides of it.
///
/// A missing neighbour stays missing, and so does a transparent pixel, which has
/// no height. Standing in for it with the edge of the
/// tile would give a corner different heights in the two tiles that share it
/// along the edge of the data, and their lines would not meet there.
pub const BORDER: Border = Border {
	width: BUFFER + 1,
	missing: Missing::Nan,
};

/// How many times the lines of a tile may cross a cell, all heights together.
///
/// Ten times as many as around Mount Everest at zoom 12 with a line every 10 m,
/// and about as many as in the Himalaya at zoom 6 with one, where such a tile
/// would have 2 MB and nobody could tell its lines apart. A photograph read as
/// a DEM has a cliff at every pixel, with hundreds of lines on it, and would
/// take gigabytes of memory.
const MAX_SEGMENTS: u64 = 1 << 22;

/// No crossing: the end of a line, or one not yet linked.
const NONE: u32 = u32::MAX;

/// How lines are cleaned up, in pixels of the tile.
#[derive(Clone, Copy, Debug)]
pub struct Cleanup {
	/// How far a simplified line may stray from the original.
	pub simplify: f64,
	/// The length below which a ring that lies inside the tile is dropped.
	pub min_length: f64,
}

/// The heights at the corners of a tile's pixels, and `BUFFER` corners beyond
/// its edge on all sides. `NaN` where no pixel around a corner has a height.
pub struct CornerGrid {
	/// Pixels along one side of the tile.
	size: u32,
	/// Corners along one side of the grid.
	side: usize,
	heights: Vec<f64>,
}

/// The point where a line crosses from one cell into the next, on the side
/// between two corners: twice the index of the corner left of or above it,
/// plus one if that side runs down rather than across.
type Crossing = u32;

/// The crossings of one height while they are joined to lines, reused from
/// height to height.
struct Links {
	/// The crossing a line goes on to from each crossing, or `NONE`.
	next: Vec<Crossing>,
	/// Whether a line comes to a crossing from another.
	entered: Vec<bool>,
}

impl CornerGrid {
	/// The corners of a tile of `size` px from its heights with a [`BORDER`],
	/// row by row, each multiplied by `scale`.
	pub fn new(pixels: &[f32], size: u32, scale: f64) -> CornerGrid {
		let pixels_side = (size + 2 * BORDER.width) as usize;
		let side = pixels_side - 1;
		debug_assert_eq!(pixels.len(), pixels_side * pixels_side);

		let mut heights = Vec::with_capacity(side * side);
		for y in 0..side {
			for x in 0..side {
				let i = y * pixels_side + x;
				// In this order in every tile, so that two tiles sharing the
				// corner get the same height to the last bit.
				let around = [
					pixels[i],
					pixels[i + 1],
					pixels[i + pixels_side],
					pixels[i + pixels_side + 1],
				];
				let (mut sum, mut count) = (0.0, 0.0);
				for height in around.into_iter().filter(|height| !height.is_nan()) {
					sum += f64::from(height);
					count += 1.0;
				}
				// 0 / 0 is NaN, which is what a corner without pixels is.
				heights.push(sum / count * scale);
			}
		}
		CornerGrid { size, side, heights }
	}

	/// The contour lines at every multiple of `interval`, by that multiple, in
	/// pixels from the northwest corner of the tile. Higher ground lies to the
	/// right of every line.
	///
	/// A corner exactly as high as the line counts as above it.
	///
	/// # Errors
	///
	/// When there are more lines than [`MAX_SEGMENTS`] allows.
	pub fn contours(&self, interval: u32) -> Result<BTreeMap<i64, Vec<LineString<f64>>>> {
		let interval = f64::from(interval);
		// The highest multiple each corner reaches.
		let reached: Vec<i64> = self
			.heights
			.iter()
			.map(|&height| multiple_below(height, interval))
			.collect();

		// The corners of each cell, clockwise from the one in the northwest.
		let side = self.side;
		let cells = || {
			(0..side - 1).flat_map(move |y| {
				(y * side..(y + 1) * side - 1).map(move |corner| [corner, corner + 1, corner + side + 1, corner + side])
			})
		};
		let count: u64 = cells()
			.map(|corners| {
				let crossed = self.crossed(corners, &reached);
				(crossed.end() + 1).abs_diff(*crossed.start())
			})
			.sum();
		ensure!(
			count <= MAX_SEGMENTS,
			"a line every {interval} is too many for these heights: use larger 'intervals' at this zoom level, or check that this is a DEM and that 'encoding' is right"
		);

		let mut segments: BTreeMap<i64, Vec<(Crossing, Crossing)>> = BTreeMap::new();
		for corners in cells() {
			self.march(corners, interval, &reached, &mut segments);
		}

		let crossings = 2 * self.heights.len();
		let mut links = Links {
			next: vec![NONE; crossings],
			entered: vec![false; crossings],
		};
		let lines = segments
			.into_iter()
			.map(|(multiple, segments)| {
				let lines = self.join(&segments, height_of(multiple, interval), &mut links);
				(multiple, lines)
			})
			.collect();
		Ok(lines)
	}

	/// The multiples whose lines cross a cell: those its highest corner reaches
	/// and its lowest does not. None where a corner has no height.
	fn crossed(&self, corners: [usize; 4], reached: &[i64]) -> RangeInclusive<i64> {
		let [a, b, c, d] = corners.map(|i| reached[i]);
		let (lowest, highest) = (a.min(b).min(c).min(d), a.max(b).max(c).max(d));
		let known = corners.iter().all(|&i| !self.heights[i].is_nan());
		lowest + 1..=if known { highest } else { lowest }
	}

	/// Adds the segments that cross a cell, for every height that does.
	fn march(
		&self,
		corners: [usize; 4],
		interval: f64,
		reached: &[i64],
		segments: &mut BTreeMap<i64, Vec<(Crossing, Crossing)>>,
	) {
		let [top_left, top_right, _, bottom_left] = corners;
		// Clockwise like the corners: each side runs from its corner to the next.
		let sides = [
			crossing(top_left, false),
			crossing(top_right, true),
			crossing(bottom_left, false),
			crossing(top_left, true),
		];

		for multiple in self.crossed(corners, reached) {
			let above = corners.map(|i| reached[i] >= multiple);
			// Walking clockwise, a line enters the cell where the ground falls
			// below its height and leaves it where the ground rises again. The
			// next cell walks their common side the other way round, so the line
			// enters there where it leaves here.
			let falls = |i: usize| above[i] && !above[(i + 1) % 4];
			let rises = |i: usize| !above[i] && above[(i + 1) % 4];
			let lines = segments.entry(multiple).or_default();

			// On a saddle, with two opposite corners above, two lines cross the
			// cell. The average of the corners says whether the high corners are
			// connected through the middle. If so each line goes around a low
			// corner, which is the one after the side it enters by, and otherwise
			// around a high corner, the one before it.
			let saddle = above[0] == above[2] && above[1] == above[3];
			let step = if saddle {
				let center = corners.iter().map(|&i| self.heights[i]).sum::<f64>() / 4.0;
				if center >= height_of(multiple, interval) { 1 } else { 3 }
			} else {
				0
			};
			for enter in (0..4).filter(|&i| falls(i)) {
				let leave = if saddle {
					Some((enter + step) % 4)
				} else {
					(0..4).find(|&i| rises(i))
				};
				// A cell the line enters is one it leaves.
				if let Some(leave) = leave {
					lines.push((sides[enter], sides[leave]));
				}
			}
		}
	}

	/// Joins the segments at `height` to lines, and closes those that come back
	/// to their start.
	fn join(&self, segments: &[(Crossing, Crossing)], height: f64, links: &mut Links) -> Vec<LineString<f64>> {
		for &(from, to) in segments {
			links.next[from as usize] = to;
			links.entered[to as usize] = true;
		}

		let mut lines = Vec::new();
		let mut follow = |start: Crossing, next: &mut [Crossing]| {
			let mut line = vec![self.position(start, height)];
			let mut at = start;
			loop {
				let to = std::mem::replace(&mut next[at as usize], NONE);
				if to == NONE {
					break;
				}
				line.push(self.position(to, height));
				at = to;
			}
			if line.len() > 1 {
				lines.push(LineString(line));
			}
		};
		// The lines with a start first. What is left are rings, which can be
		// followed from anywhere.
		for &(from, _) in segments {
			if !links.entered[from as usize] {
				follow(from, &mut links.next);
			}
		}
		for &(from, _) in segments {
			follow(from, &mut links.next);
		}

		for &(_, to) in segments {
			links.entered[to as usize] = false;
		}
		lines
	}

	/// Where a line at `height` crosses a side, in pixels from the northwest
	/// corner of the tile.
	fn position(&self, crossing: Crossing, height: f64) -> Coord<f64> {
		let corner = (crossing / 2) as usize;
		let down = crossing % 2 == 1;
		let start = self.heights[corner];
		let end = self.heights[if down { corner + self.side } else { corner + 1 }];
		// Never 0 / 0: the height lies above one corner and not the other.
		let along = (height - start) / (end - start);
		let x = (corner % self.side) as f64 - f64::from(BUFFER);
		let y = (corner / self.side) as f64 - f64::from(BUFFER);
		if down {
			Coord { x, y: y + along }
		} else {
			Coord { x: x + along, y }
		}
	}

	/// Cleans up a line and scales it to whole tile units, `extent` of them
	/// along the tile. `None` if nothing is left of it.
	pub fn finish(&self, line: LineString<f64>, cleanup: Cleanup, extent: u32) -> Option<LineString<f64>> {
		let size = f64::from(self.size);
		let closed = line.is_closed();
		// Only a ring this tile alone has: if it dropped one that crosses into
		// the next tile, its other half would be left there.
		let inside = |c: &Coord<f64>| c.x > 0.0 && c.y > 0.0 && c.x < size && c.y < size;
		if closed && line.0.iter().all(inside) && Euclidean.length(&line) < cleanup.min_length {
			return None;
		}

		let scale = f64::from(extent) / size;
		let mut points: Vec<Coord<f64>> = simplify(line.0, size, cleanup.simplify)
			.into_iter()
			.map(|c| Coord {
				x: (c.x * scale).round(),
				y: (c.y * scale).round(),
			})
			.collect();
		points.dedup();
		// A ring of two points would be drawn there and back.
		(points.len() >= if closed { 4 } else { 2 }).then_some(LineString(points))
	}
}

/// The crossing on the side that starts at a corner, running down or across.
fn crossing(corner: usize, down: bool) -> Crossing {
	u32::try_from(2 * corner + usize::from(down)).expect("a tile has far fewer than 2³¹ corners")
}

fn height_of(multiple: i64, interval: f64) -> f64 {
	#[expect(clippy::cast_precision_loss, reason = "a height in meters or feet, far below 2⁵²")]
	let multiple = multiple as f64;
	multiple * interval
}

/// The highest multiple of `interval` that is not above `height`. The division
/// alone may round up to the next one.
fn multiple_below(height: f64, interval: f64) -> i64 {
	#[expect(
		clippy::cast_possible_truncation,
		reason = "a height in meters or feet; `NaN` becomes 0 and is never looked at"
	)]
	let multiple = (height / interval).floor() as i64;
	if height_of(multiple, interval) > height {
		multiple - 1
	} else {
		multiple
	}
}

/// Simplifies a line with Douglas and Peucker's algorithm, but keeps its points
/// on the edge of the tile.
///
/// The line goes on in the next tile, which simplifies it too, and sees other
/// parts of it. Without a common point on the edge the two would miss each other
/// there by up to twice the tolerance.
fn simplify(points: Vec<Coord<f64>>, size: f64, tolerance: f64) -> Vec<Coord<f64>> {
	if tolerance <= 0.0 {
		return points;
	}
	#[expect(
		clippy::float_cmp,
		reason = "a crossing on the edge of the tile lies on a row or column of corners, so exactly on it"
	)]
	let on_edge = |c: &Coord<f64>| c.x == 0.0 || c.y == 0.0 || c.x == size || c.y == size;

	let last = points.len() - 1;
	let mut simplified = vec![points[0]];
	let mut start = 0;
	for end in 1..=last {
		if end == last || on_edge(&points[end]) {
			let piece = LineString(points[start..=end].to_vec()).simplify(tolerance);
			simplified.extend(piece.0.into_iter().skip(1));
			start = end;
		}
	}
	simplified
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use geo::Distance;

	use super::*;

	const UNTOUCHED: Cleanup = Cleanup {
		simplify: 0.0,
		min_length: 0.0,
	};

	/// The corners of a tile of `size` px of a surface, `height(x, y)` at the
	/// center of the pixel that lies `x` right of and `y` below the tile's
	/// first.
	fn grid(size: u32, height: impl Fn(f64, f64) -> f64) -> CornerGrid {
		let side = size + 2 * BORDER.width;
		#[expect(clippy::cast_possible_truncation, reason = "test heights fit an f32")]
		let pixels: Vec<f32> = (0..side * side)
			.map(|i| {
				let x = f64::from(i % side) - f64::from(BORDER.width);
				let y = f64::from(i / side) - f64::from(BORDER.width);
				height(x, y) as f32
			})
			.collect();
		CornerGrid::new(&pixels, size, 1.0)
	}

	/// A grid with the given heights at its corners, whatever its pixels.
	fn corners<const N: usize>(heights: [[f64; N]; N]) -> CornerGrid {
		CornerGrid {
			size: u32::try_from(N).unwrap() - 1 - 2 * BUFFER,
			side: N,
			heights: heights.into_iter().flatten().collect(),
		}
	}

	/// Some hills, with slopes in all directions.
	fn hills(x: f64, y: f64) -> f64 {
		300.0 + 90.0 * (x / 7.0).sin() * (y / 5.0).cos() + 40.0 * ((x + 2.0 * y) / 11.0).sin()
	}

	/// A plane that rises 1 m per pixel to the east has straight lines running
	/// north to south, at the place where it reaches their height.
	#[test]
	fn a_slope_gives_straight_lines_at_their_heights() {
		// The pixel `x` covers `x` to `x + 1`, so its center lies at `x + 0.5`.
		let contours = grid(32, |x, _| x + 0.5).contours(10).unwrap();
		assert_eq!(contours.keys().copied().collect::<Vec<_>>(), [0, 1, 2, 3]);
		for (multiple, lines) in contours {
			assert_eq!(lines.len(), 1);
			assert_eq!(lines[0].0.len(), 35, "from a pixel above the tile to one below it");
			#[expect(clippy::cast_precision_loss, reason = "0 to 3")]
			let x = 10.0 * multiple as f64;
			assert!(lines[0].0.iter().all(|c| (c.x - x).abs() < 1e-9), "{:?}", lines[0]);
			// Higher ground to the right, which for a line going north is east.
			assert!(lines[0].0[0].y > lines[0].0[34].y);
		}
	}

	/// A cone has one ring per height, a circle around its tip.
	#[test]
	fn a_cone_gives_circles() {
		let contours = grid(64, |x, y| 100.0 - (x - 31.5).hypot(y - 31.5))
			.contours(10)
			.unwrap();
		assert_eq!(contours.keys().copied().max(), Some(9));
		for multiple in 7..=9 {
			let lines = &contours[&multiple];
			assert_eq!(lines.len(), 1);
			assert!(lines[0].is_closed());
			#[expect(clippy::cast_precision_loss, reason = "7 to 9")]
			let radius = 100.0 - 10.0 * multiple as f64;
			for c in &lines[0].0 {
				let distance = (c.x - 32.0).hypot(c.y - 32.0);
				assert!(
					(distance - radius).abs() < 0.1,
					"{distance} px from the tip, not {radius}"
				);
			}
		}
	}

	#[test]
	fn flat_ground_gives_no_lines() {
		assert!(grid(16, |_, _| 123.0).contours(10).unwrap().is_empty());
	}

	/// Ground exactly at the height of a line counts as above it. So a sea
	/// stored as 0 m has no line along the coast, but one around a hollow below
	/// sea level.
	#[test]
	fn ground_at_the_height_of_a_line_is_above_it() {
		assert!(grid(16, |_, _| 100.0).contours(10).unwrap().is_empty());
		let coast = grid(16, |x, _| (x - 8.0).max(0.0));
		assert!(coast.contours(100).unwrap().is_empty());
		let polder = grid(16, |x, y| if (x - 8.0).hypot(y - 8.0) < 4.0 { -3.0 } else { 0.0 });
		let contours = polder.contours(100).unwrap();
		assert_eq!(contours.keys().copied().collect::<Vec<_>>(), [0]);
		assert!(contours[&0][0].is_closed());
	}

	/// The multiple a height reaches is judged by the height of the line, not
	/// by a division that may round up to it.
	#[test]
	fn a_height_just_below_a_line_does_not_reach_it() {
		for multiple in [1i64, 3, 7, 49, 8848] {
			for interval in [1.0, 3.0, 10.0, 49.0] {
				let height = height_of(multiple, interval);
				assert_eq!(multiple_below(height, interval), multiple);
				assert_eq!(multiple_below(height.next_down(), interval), multiple - 1);
			}
		}
		assert_eq!(multiple_below(-0.1, 10.0), -1);
	}

	/// Two opposite corners above the line: the average of all four says
	/// whether they are connected.
	#[test]
	fn a_saddle_follows_the_height_of_its_middle() {
		let saddle = |high: f64| {
			corners([
				[high, 0.0, 0.0, 0.0],
				[0.0, high, 0.0, 0.0],
				[0.0, 0.0, high, 0.0],
				[0.0, 0.0, 0.0, high],
			])
		};
		// The middle of each cell on the diagonal lies at half of `high`.
		let connected = saddle(30.0).contours(10).unwrap();
		assert_eq!(connected[&1].len(), 2, "one line on either side of the ridge");
		assert!(connected[&1].iter().all(|line| !line.is_closed()));
		let separate = saddle(15.0).contours(10).unwrap();
		assert_eq!(
			separate[&1].iter().filter(|line| line.is_closed()).count(),
			2,
			"two peaks"
		);
		assert_eq!(separate[&1].len(), 4, "and the corners of the grid");
	}

	/// Whether two segments cross, rather than touch or share an end.
	fn cross([a, b]: [Coord<f64>; 2], [c, d]: [Coord<f64>; 2]) -> bool {
		let side = |p: Coord<f64>, q: Coord<f64>, r: Coord<f64>| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
		side(a, b, c) * side(a, b, d) < 0.0 && side(c, d, a) * side(c, d, b) < 0.0
	}

	/// On rough ground, many of whose cells are saddles, no line crosses
	/// another or itself, every crossing is passed once, and lines end only at
	/// the edge of the grid.
	#[test]
	fn no_lines_cross_on_rough_ground() {
		const SIZE: u32 = 24;
		// Noise, from a hash that looks random.
		let rough = grid(SIZE, |x, y| {
			let noise = (x * 12.9898 + y * 78.233).sin() * 43758.5453;
			100.0 + 40.0 * (noise - noise.floor())
		});
		let contours = rough.contours(5).unwrap();
		let segments: Vec<[Coord<f64>; 2]> = contours
			.values()
			.flatten()
			.flat_map(|line| line.0.windows(2).map(|w| [w[0], w[1]]).collect::<Vec<_>>())
			.collect();
		assert!(segments.len() > 1000, "only {} segments", segments.len());
		for (i, a) in segments.iter().enumerate() {
			for b in &segments[i + 1..] {
				assert!(!cross(*a, *b), "{a:?} crosses {b:?}");
			}
		}

		let (low, high) = (-f64::from(BUFFER), f64::from(SIZE + BUFFER));
		for line in contours.values().flatten().filter(|line| !line.is_closed()) {
			for end in [line.0[0], line.0[line.0.len() - 1]] {
				let at_edge = [end.x, end.y]
					.iter()
					.any(|v| (v - low).abs() < 1e-9 || (v - high).abs() < 1e-9);
				assert!(at_edge, "a line ends at {end:?}");
			}
		}
		for lines in contours.values() {
			let mut seen = HashSet::new();
			for line in lines {
				let points = if line.is_closed() { &line.0[1..] } else { &line.0[..] };
				for c in points {
					assert!(seen.insert((c.x.to_bits(), c.y.to_bits())), "{c:?} is passed twice");
				}
			}
		}
	}

	/// Where a tile's lines cross its right edge, or its left one, in tile
	/// units.
	fn edge_points(grid: &CornerGrid, x: f64, cleanup: Cleanup) -> Vec<(i64, String)> {
		let mut points: Vec<(i64, String)> = grid
			.contours(10)
			.unwrap()
			.into_iter()
			.flat_map(|(multiple, lines)| lines.into_iter().map(move |line| (multiple, line)))
			.filter_map(|(multiple, line)| Some((multiple, grid.finish(line, cleanup, 4096)?)))
			.flat_map(|(multiple, line)| line.0.into_iter().map(move |c| (multiple, c)))
			.filter(|(_, c)| (c.x - x).abs() < 1e-9 && (0.0..=4096.0).contains(&c.y))
			.map(|(multiple, c)| (multiple, format!("{}", c.y)))
			.collect();
		points.sort();
		points
	}

	/// Both tiles have the same points on the edge between them, however much
	/// the lines are simplified.
	#[rstest::rstest]
	#[case(0.0)]
	#[case(0.25)]
	#[case(2.0)]
	fn lines_meet_at_the_edge_of_the_tile(#[case] simplify: f64) {
		let cleanup = Cleanup {
			simplify,
			min_length: 16.0,
		};
		let west = grid(64, hills);
		let east = grid(64, |x, y| hills(x + 64.0, y));
		let (left, right) = (edge_points(&west, 4096.0, cleanup), edge_points(&east, 0.0, cleanup));
		assert!(left.len() > 10, "only {} lines cross the edge", left.len());
		assert_eq!(left, right);
	}

	/// The same where the two tiles have no neighbour below: the corner they
	/// share there is the average of the pixels there are.
	#[test]
	fn lines_meet_at_the_edge_of_the_data() {
		let cut = |x: f64, y: f64| if y < 64.0 { hills(x, y) } else { f64::NAN };
		let west = grid(64, cut);
		let east = grid(64, |x, y| cut(x + 64.0, y));
		let right = west.side * (64 + BUFFER as usize) + 64 + BUFFER as usize;
		let left = east.side * (64 + BUFFER as usize) + BUFFER as usize;
		assert!(west.heights[right].is_finite());
		assert_eq!(west.heights[right].to_bits(), east.heights[left].to_bits());
		assert_eq!(
			edge_points(&west, 4096.0, UNTOUCHED),
			edge_points(&east, 0.0, UNTOUCHED)
		);
		// Beyond the data there is nothing to draw.
		assert!(west.heights[west.side * (west.side - 1)..].iter().all(|h| h.is_nan()));
	}

	#[test]
	fn simplifying_drops_points_but_keeps_to_the_tolerance() {
		let hills = grid(64, hills);
		let lines: Vec<LineString<f64>> = hills.contours(10).unwrap().into_values().flatten().collect();
		let before: usize = lines.iter().map(|line| line.0.len()).sum();
		let mut after = 0;
		for line in lines {
			let simplified = LineString(simplify(line.0.clone(), 64.0, 0.25));
			after += simplified.0.len();
			assert_eq!(line.is_closed(), simplified.is_closed());
			for c in &line.0 {
				let distance = simplified
					.lines()
					.map(|segment| Euclidean.distance(*c, &segment))
					.fold(f64::INFINITY, f64::min);
				assert!(distance <= 0.25 + 1e-9, "{distance} px off");
			}
		}
		assert!(after * 3 < before, "{after} of {before} points left");
	}

	/// A short ring is dropped if the tile has all of it, and kept if it
	/// crosses into the next tile, which has the rest. A short open line is the
	/// end of one that goes on elsewhere.
	#[test]
	fn only_short_rings_inside_the_tile_are_dropped() {
		let cleanup = Cleanup {
			simplify: 0.0,
			min_length: 16.0,
		};
		let hill = |at: f64, radius: f64| grid(32, move |x, y| radius + 10.0 - (x - at).hypot(y - 15.5));
		let rings = |grid: &CornerGrid| -> usize {
			let lines = grid.contours(10).unwrap().remove(&1).unwrap_or_default();
			lines
				.into_iter()
				.filter_map(|line| grid.finish(line, cleanup, 4096))
				.count()
		};
		// A circle of 2 px radius is 12.6 px around, one of 4 px 25 px.
		assert_eq!(rings(&hill(15.5, 2.0)), 0);
		assert_eq!(rings(&hill(15.5, 4.0)), 1);
		assert_eq!(rings(&hill(-0.5, 2.0)), 1, "a ring around a point on the edge");
	}

	/// A photograph read as a DEM is refused rather than drawn, and steep
	/// terrain is not taken for one.
	#[test]
	fn a_tile_with_far_too_many_lines_is_refused() {
		let noise = |x: f64, y: f64| {
			let noise = (x * 12.9898 + y * 78.233).sin() * 43758.5453;
			noise - noise.floor()
		};
		let photograph = grid(256, |x, y| 65536.0 * noise(x, y) - 32768.0);
		let error = photograph.contours(100).unwrap_err().to_string();
		assert!(error.contains("a line every 100"), "{error}");
		assert!(error.contains("'encoding'"), "{error}");

		// Every pixel up to 100 m above or below the next, 10 m lines.
		let cliffs = grid(512, |x, y| 100.0 * noise(x, y));
		assert!(cliffs.contours(10).is_ok());
	}

	#[test]
	fn points_are_whole_tile_units() {
		let grid = grid(64, hills);
		for line in grid.contours(10).unwrap().into_values().flatten() {
			let line = grid.finish(line, UNTOUCHED, 4096).unwrap();
			assert!(line.0.iter().all(|c| c.x.fract() == 0.0 && c.y.fract() == 0.0));
			assert!(line.0.windows(2).all(|w| w[0] != w[1]), "a point is repeated");
		}
	}
}
