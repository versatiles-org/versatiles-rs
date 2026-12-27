//! Where the rain goes: the rivers and lakes of the whole planet.
//!
//! Unlike everything else about the planet, this cannot be computed for one tile
//! alone, since a river depends on all the land upstream. So it is worked out once,
//! on a coarse grid of cells, and only what tiles need of it is kept.

use std::{
	cmp::Reverse,
	collections::{BinaryHeap, HashMap},
	thread,
};

use super::{
	globe::{Globe, normalize},
	noise::random,
	surface,
	terrain::{COARSE_PIXEL, Terrain},
	water::unbend,
};

/// Cells along the edge of a cube face, about 10 km each. Twice as many need four
/// times the memory and the time.
pub const GRID_SIZE: u32 = 1024;

/// Runoff of a river's source, in cells full of rain.
const SOURCE: f32 = 3.0;

/// Basins below sea level with fewer cells are lakes instead of seas.
const SMALLEST_SEA: usize = 400;

/// Hollows with more cells than this drain instead of becoming a lake.
const LARGEST_LAKE: u32 = 600;

/// Hollows with fewer cells do not become a lake either, since it would show the
/// shape of the cells.
const SMALLEST_LAKE: u32 = 4;

/// Share of the hollows in a wet climate that are lakes. The others have been cut
/// open by their river.
const LAKES: f64 = 0.12;

/// Water level in meters of basins that reach down to the sea level. Their river
/// cannot drain them any further.
const LOWEST_LAKE: f32 = 2.0;

/// Fall of a river from cell to cell, at least, in meters.
const FALL: f32 = 0.1;

/// Height of a river where it ends, in meters. Below the sea, so that it widens
/// into a bay.
pub const MOUTH: f32 = -8.0;

/// Height of the ground in meters where a river has reached the sea, and not just a
/// puddle at the beach.
const SEA: f64 = -12.0;

const NONE: u32 = u32::MAX;

/// A point on a river, at the lowest place of its cell.
#[derive(Clone, Debug)]
pub struct Node {
	pub position: [f32; 3],
	/// Height of the water in meters.
	pub level: f32,
	/// Runoff of all the land upstream, in cells full of rain.
	pub runoff: f32,
	/// The cell the water flows to, unless that is the sea.
	pub down: Option<u32>,
	/// Where the river ends, if it flows into the sea from here.
	pub mouth: Option<[f32; 3]>,
	/// The cells with a river that flow into this one.
	pub up: Vec<u32>,
}

/// The rivers and lakes of a planet, by the cells they are in.
#[derive(Debug)]
pub struct Drainage {
	pub globe: Globe,
	pub rivers: HashMap<u32, Node>,
	/// Height of the water in meters.
	pub lakes: HashMap<u32, f32>,
}

/// The land in a cell.
#[derive(Clone, Copy, Debug, Default)]
struct Cell {
	/// Height of its lowest place in meters.
	height: f32,
	/// How much of the rain runs off, in 0..=1.
	runoff: f32,
	/// Which of the [`PLACES`] is the lowest.
	place: u8,
}

/// Places in a cell to look for the lowest one.
const PLACES: [(f64, f64); 4] = [(0.3, 0.2), (0.8, 0.3), (0.2, 0.7), (0.7, 0.8)];

impl Drainage {
	pub fn new(terrain: &Terrain, size: u32) -> Self {
		let globe = Globe::new(size);
		let cells = survey(terrain, globe);
		let mut flood = Flood::new(terrain.seed, globe, &cells);
		flood.join(globe, &cells);
		let mut drainage = flood.drain(terrain.seed, globe, &cells);
		drainage.end_at_the_sea(terrain, &flood);
		drainage
	}
}

#[cfg(test)]
impl Drainage {
	/// A coarse version of a planet. Tests that only look at it share one, since
	/// computing it takes most of their time.
	pub fn coarse(seed: u32) -> std::sync::Arc<Self> {
		use std::sync::{Arc, Mutex};
		static PLANETS: Mutex<Vec<(u32, Arc<Drainage>)>> = Mutex::new(Vec::new());
		// Held while computing, so other tests wait for it.
		let mut planets = PLANETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if let Some((_, drainage)) = planets.iter().find(|planet| planet.0 == seed) {
			return Arc::clone(drainage);
		}
		let drainage = Arc::new(Self::new(&Terrain::new(seed), 128));
		planets.push((seed, Arc::clone(&drainage)));
		drainage
	}
}

impl Drainage {
	/// Lets every river end at the first place where it meets the sea.
	///
	/// The flood only knows the lowest place of every cell. The way between two of
	/// them may lead through a bay, and across a headland behind it.
	#[expect(clippy::cast_possible_truncation, reason = "exact to half a meter")]
	fn end_at_the_sea(&mut self, terrain: &Terrain, flood: &Flood) {
		let is_sea = |id: u32| flood.down[id as usize] == NONE;
		for &id in flood.order.iter().rev() {
			let Some(node) = self.rivers.get(&id) else { continue };
			let Some(down) = node.down else { continue };
			// Any other water below sea level is a hollow inside of the land.
			let mut around = self.globe.neighbors(id).into_iter().chain(self.globe.neighbors(down));
			if self.lakes.contains_key(&id) || self.lakes.contains_key(&down) || !around.any(is_sea) {
				continue;
			}
			let mouth = self
				.way(node, down)
				.find(|place| is_open_sea(terrain, self.globe, *place))
				.or_else(|| {
					// On to the closest place in the cell of the sea.
					let distance = |place: &[f32; 3]| -> f32 { (0..3).map(|i| (place[i] - node.position[i]).powi(2)).sum() };
					(0..25u8)
						.filter(|_| is_sea(down))
						.map(|i| (f64::from(i % 5) / 4.0, f64::from(i / 5) / 4.0))
						.map(|inside| self.globe.position(down, inside).map(|v| v as f32))
						.filter(|place| is_open_sea(terrain, self.globe, *place))
						.min_by(|a, b| distance(a).total_cmp(&distance(b)))
				});
			if mouth.is_some() {
				self.end(id, mouth);
			}
		}
		// What flows into a cell of the sea, but met none on its way, ends there.
		for &id in flood.order.iter().filter(|id| is_sea(flood.down[**id as usize])) {
			if let Some(down) = self.rivers.get(&id).and_then(|node| node.down) {
				self.end(id, Some(self.rivers[&down].position));
			}
		}
	}

	/// Places on the way of a river from a node to the next one.
	fn way(&self, node: &Node, down: u32) -> impl Iterator<Item = [f32; 3]> + use<> {
		const STEPS: u8 = 16;
		// The lowest place of a cell of the sea may still be at the beach, since the
		// flood saw it less clearly. Then the river goes on a bit.
		let last = if self.rivers[&down].down.is_none() && self.rivers[&down].mouth.is_none() {
			STEPS + STEPS / 4
		} else {
			STEPS
		};
		let here = node.position;
		let next = self.rivers[&down].position;
		let above = node
			.up
			.iter()
			.map(|up| &self.rivers[up])
			.max_by(|a, b| a.runoff.total_cmp(&b.runoff))
			.map_or(here, |up| up.position);
		(1..=last).map(move |step| {
			let t = f32::from(step) / f32::from(STEPS);
			// In the first half, it still bends at the node.
			let bend = (0.5 - t).max(0.0).powi(2) / 2.0;
			[0, 1, 2].map(|i| here[i] + t * (next[i] - here[i]) + bend * (above[i] + next[i] - 2.0 * here[i]))
		})
	}

	/// Ends a river behind a node, and removes what is left of it without its water.
	fn end(&mut self, id: u32, mouth: Option<[f32; 3]>) {
		let Some(node) = self.rivers.get_mut(&id) else { return };
		node.mouth = mouth;
		let mut lost = node.runoff;
		let mut above = id;
		let mut next = node.down.take();
		while let Some(id) = next {
			let Some(node) = self.rivers.get_mut(&id) else { return };
			node.up.retain(|up| *up != above);
			node.runoff -= lost;
			next = node.down;
			let is_sea = next.is_none() && node.mouth.is_none();
			if node.up.is_empty() && (is_sea || node.runoff < SOURCE) {
				lost += node.runoff;
				self.rivers.remove(&id);
				above = id;
			} else {
				above = NONE;
			}
		}
	}
}

/// Whether a river that comes to this place has reached the sea, and not just a
/// hollow behind the beach.
fn is_open_sea(terrain: &Terrain, globe: Globe, place: [f32; 3]) -> bool {
	let middle = unbend(terrain.seed, place.map(f64::from), COARSE_PIXEL);
	let height = |position| terrain.landform(position, COARSE_PIXEL).height;
	if height(middle) >= SEA {
		return false;
	}
	// Follow the water in steps of an eighth of a cell, until it is half a cell away.
	let step = globe.cell_width() / 8.0;
	let [x, y, z] = middle;
	let east = normalize(if z.abs() < 0.9 { [-y, x, 0.0] } else { [0.0, -z, y] });
	let north = [
		y * east[2] - z * east[1],
		z * east[0] - x * east[2],
		x * east[1] - y * east[0],
	];
	let mut seen = vec![(0i32, 0i32)];
	let mut next = seen.clone();
	while let Some((column, row)) = next.pop() {
		if column * column + row * row >= 16 {
			return true;
		}
		for place in [
			(column + 1, row),
			(column - 1, row),
			(column, row + 1),
			(column, row - 1),
		] {
			if seen.contains(&place) {
				continue;
			}
			seen.push(place);
			let (right, up) = (f64::from(place.0) * step, f64::from(place.1) * step);
			if height(normalize(
				[0, 1, 2].map(|i| middle[i] + right * east[i] + up * north[i]),
			)) < 0.0
			{
				next.push(place);
			}
		}
	}
	false
}

/// Looks at the terrain in every cell, on all processors.
fn survey(terrain: &Terrain, globe: Globe) -> Vec<Cell> {
	let mut cells = vec![Cell::default(); globe.len() as usize];
	let workers = thread::available_parallelism().map_or(1, usize::from);
	// Many small pieces, since land takes longer than sea.
	let piece = 4096;
	let pieces = std::sync::Mutex::new(cells.chunks_mut(piece).enumerate());
	thread::scope(|scope| {
		for _ in 0..workers {
			scope.spawn(|| {
				loop {
					let next = pieces.lock().expect("no worker panics while it holds the lock").next();
					let Some((index, piece_cells)) = next else { break };
					for (offset, cell) in piece_cells.iter_mut().enumerate() {
						let id = u32::try_from(index * piece + offset).expect("cells are numbered by u32");
						*cell = look_at(terrain, globe, id);
					}
				}
			});
		}
	});
	cells
}

#[expect(
	clippy::cast_possible_truncation,
	reason = "heights and shares need no more than f32"
)]
fn look_at(terrain: &Terrain, globe: Globe, id: u32) -> Cell {
	let pixel = globe.cell_width() / 3.0;
	let mut lowest = Cell {
		height: f32::MAX,
		..Cell::default()
	};
	for (place, inside) in (0..).zip(PLACES) {
		let position = globe.position(id, inside);
		let landform = terrain.landform(position, pixel);
		if (landform.height as f32) < lowest.height {
			let runoff = if surface::frost(terrain.seed, position, pixel, landform.height) > 0.0 {
				0.002
			} else {
				let moisture = surface::climate(terrain.seed, position, pixel, &landform);
				(1.3 * (moisture - 0.15)).clamp(0.01, 1.0)
			};
			lowest = Cell {
				height: landform.height as f32,
				runoff: runoff as f32,
				place,
			};
		}
		if landform.height < -300.0 {
			break;
		}
	}
	lowest
}

/// The planet, flooded from the sea upwards.
struct Flood {
	/// Cells of land, each after the one its water flows to.
	order: Vec<u32>,
	/// The cell the water of a cell flows to, or [`NONE`] for the sea.
	down: Vec<u32>,
	/// Which of the hollows a cell is in, or [`NONE`].
	hollow: Vec<u32>,
	hollows: Vec<Hollow>,
}

/// Land that is lower than everything around it, and fills up until it spills over.
#[derive(Debug)]
struct Hollow {
	/// Height in meters where it spills over.
	rim: f32,
	/// Height in meters of its lowest cell.
	bottom: f32,
	cells: u32,
	/// Sum of the runoff of its cells.
	wetness: f32,
}

impl Flood {
	/// Lets the water rise from the sea. It reaches every cell along the way whose
	/// highest point is lowest, so in reverse, that is the way its rain takes.
	fn new(seed: u64, globe: Globe, cells: &[Cell]) -> Self {
		let sea = find_sea(globe, cells);
		let rough = roughen(seed, globe, cells);
		let mut reached = sea.clone();
		let mut flood = Self {
			order: Vec::new(),
			down: vec![NONE; cells.len()],
			hollow: vec![NONE; cells.len()],
			hollows: Vec::new(),
		};
		// Ordered by the height of the water, and below it by that of the ground, so
		// that the way out of a hollow follows its lowest places. The cell comes last,
		// so that the order is the same every time.
		let mut shore: BinaryHeap<Reverse<(i32, i32, u32)>> = (0..globe.len())
			.filter(|id| sea[*id as usize] && globe.neighbors(*id).iter().any(|n| !sea[*n as usize]))
			.map(|id| Reverse((0, 0, id)))
			.collect();
		while let Some(Reverse((key, _, id))) = shore.pop() {
			let water = height_of(key);
			for next in globe.neighbors(id) {
				let n = next as usize;
				if reached[n] {
					continue;
				}
				reached[n] = true;
				flood.down[n] = id;
				flood.order.push(next);
				let height = rough[n];
				if height < water {
					let hollow = flood.hollow[id as usize];
					let hollow = if hollow == NONE {
						flood.hollows.push(Hollow {
							rim: water,
							bottom: height,
							cells: 0,
							wetness: 0.0,
						});
						u32::try_from(flood.hollows.len() - 1).expect("there are fewer hollows than cells")
					} else {
						hollow
					};
					flood.hollow[n] = hollow;
					let hollow = &mut flood.hollows[hollow as usize];
					hollow.bottom = hollow.bottom.min(height);
					hollow.cells += 1;
					hollow.wetness += cells[n].runoff;
					shore.push(Reverse((key, key_of(height), next)));
				} else {
					shore.push(Reverse((key_of(height), 0, next)));
				}
			}
		}
		// Cells are pushed when they are reached, which is after the cell they flow to.
		flood
	}

	/// The runoff of all the land upstream of every cell.
	fn runoff(&self, cells: &[Cell]) -> Vec<f32> {
		let mut runoff: Vec<f32> = cells.iter().map(|cell| cell.runoff).collect();
		for &id in self.order.iter().rev() {
			let down = self.down[id as usize] as usize;
			runoff[down] += runoff[id as usize];
		}
		runoff
	}

	/// Lets every river flow into the largest one it touches, instead of beside it.
	fn join(&mut self, globe: Globe, cells: &[Cell]) {
		let runoff = self.runoff(cells);
		let mut rank = vec![NONE; cells.len()];
		for (index, id) in (0..).zip(&self.order) {
			rank[*id as usize] = index;
		}
		for &id in &self.order {
			let i = id as usize;
			let mut down = self.down[i] as usize;
			if runoff[i] < SOURCE || self.down[down] == NONE {
				continue;
			}
			for next in globe.neighbors(id) {
				let n = next as usize;
				// Only to cells the flood reached before, so no river runs in circles. Only
				// within a hollow or outside of all, so no lake gets another outlet.
				if rank[n] < rank[i]
					&& runoff[n] > runoff[down]
					&& self.hollow[n] == self.hollow[i]
					&& cells[n].height < cells[i].height + 20.0
				{
					down = n;
				}
			}
			self.down[i] = u32::try_from(down).expect("cells are numbered by u32");
		}
	}

	/// Collects the rain, and finds the height of the water in rivers and lakes.
	fn drain(&self, seed: u64, globe: Globe, cells: &[Cell]) -> Drainage {
		let runoff = self.runoff(cells);
		let is_full: Vec<bool> = (0..)
			.zip(&self.hollows)
			.map(|(index, hollow)| {
				let depth = hollow.rim - hollow.bottom;
				let wetness = f64::from((3.0 * hollow.wetness / hollow.cells as f32).min(1.0));
				(SMALLEST_LAKE..=LARGEST_LAKE).contains(&hollow.cells)
					&& (5.0..400.0).contains(&depth)
					&& random(seed, 60, index) < LAKES * wetness
			})
			.collect();
		let lake_at = |id: u32| {
			let index = self.hollow[id as usize] as usize;
			let hollow = self.hollows.get(index)?;
			if is_full[index] {
				Some(hollow.rim)
			} else {
				(hollow.cells >= SMALLEST_LAKE && cells[id as usize].height < LOWEST_LAKE).then_some(LOWEST_LAKE)
			}
		};

		// Down the rivers, the water never rises: where the land does, it cuts through.
		let mut level: Vec<f32> = cells.iter().map(|cell| cell.height).collect();
		for &id in self.order.iter().rev() {
			if let Some(lake) = lake_at(id) {
				level[id as usize] = lake;
			}
			if runoff[id as usize] >= SOURCE {
				let down = self.down[id as usize] as usize;
				level[down] = level[down].min(level[id as usize]);
			}
		}
		// Up the rivers, it never falls. What is lower than a lake downstream is part of it.
		let mut lakes = HashMap::new();
		for &id in &self.order {
			let down = self.down[id as usize];
			let below = if self.down[down as usize] == NONE {
				0.0
			} else {
				level[down as usize]
			};
			let own = &mut level[id as usize];
			if lake_at(id).is_some() {
				*own = own.max(below);
				lakes.insert(id, *own);
			} else if *own + 3.0 < below && lakes.contains_key(&down) {
				*own = below;
				lakes.insert(id, below);
			} else {
				*own = own.max(below + FALL);
			}
		}

		#[expect(clippy::cast_possible_truncation, reason = "exact to half a meter")]
		let node = |id: u32, level: f32, down: Option<u32>| Node {
			position: globe
				.position(id, PLACES[usize::from(cells[id as usize].place)])
				.map(|v| v as f32),
			level,
			runoff: runoff[id as usize],
			down,
			mouth: None,
			up: Vec::new(),
		};
		let mut rivers: HashMap<u32, Node> = HashMap::new();
		for &id in &self.order {
			if runoff[id as usize] < SOURCE {
				continue;
			}
			let down = self.down[id as usize];
			rivers.insert(id, node(id, level[id as usize], Some(down)));
			let below = rivers.entry(down).or_insert_with(|| node(down, MOUTH, None));
			below.up.push(id);
		}
		rivers.shrink_to_fit();
		lakes.shrink_to_fit();
		Drainage { globe, rivers, lakes }
	}
}

/// The heights of the cells, some moved up and some down. On an even slope, all
/// rivers would run side by side instead of joining.
#[expect(clippy::cast_possible_truncation, reason = "heights need no more than f32")]
fn roughen(seed: u64, globe: Globe, cells: &[Cell]) -> Vec<f32> {
	(0..)
		.zip(cells)
		.map(|(id, cell)| {
			if cell.height < 0.0 {
				return cell.height;
			}
			let around = globe.neighbors(id).map(|n| cells[n as usize].height.max(0.0));
			let highest = around.iter().copied().fold(cell.height, f32::max);
			let lowest = around.iter().copied().fold(cell.height, f32::min);
			let size = 15.0 + 0.6 * (highest - lowest);
			(cell.height + size * (random(seed, 61, id) as f32 - 0.5)).max(0.1)
		})
		.collect()
}

/// The cells below sea level, except for small basins inside of the land.
fn find_sea(globe: Globe, cells: &[Cell]) -> Vec<bool> {
	let mut sea = vec![false; cells.len()];
	let mut seen = vec![false; cells.len()];
	let mut basin = Vec::new();
	for start in 0..globe.len() {
		if seen[start as usize] || cells[start as usize].height >= 0.0 {
			continue;
		}
		basin.clear();
		basin.push(start);
		seen[start as usize] = true;
		let mut done = 0;
		while let Some(&id) = basin.get(done) {
			done += 1;
			for next in globe.neighbors(id) {
				if !seen[next as usize] && cells[next as usize].height < 0.0 {
					seen[next as usize] = true;
					basin.push(next);
				}
			}
		}
		if basin.len() >= SMALLEST_SEA.min(cells.len() / 100) {
			for id in &basin {
				sea[*id as usize] = true;
			}
		}
	}
	sea
}

/// Heights as whole numbers of 0.1 mm, which unlike floats have an order.
#[expect(clippy::cast_possible_truncation, reason = "no height is above 200 km")]
fn key_of(height: f32) -> i32 {
	(f64::from(height) * 1e4).round() as i32
}

#[expect(clippy::cast_possible_truncation, reason = "back to the precision it had")]
fn height_of(key: i32) -> f32 {
	(f64::from(key) / 1e4) as f32
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rivers_grow_and_never_rise_on_their_way_to_the_sea() {
		let drainage = Drainage::coarse(42);
		assert!(drainage.rivers.len() > 500, "{} rivers", drainage.rivers.len());
		for (id, node) in &drainage.rivers {
			assert_eq!(node.down.is_none(), node.mouth.is_some());
			let Some(down) = node.down else { continue };
			let below = &drainage.rivers[&down];
			assert!(below.level <= node.level, "the river rises behind cell {id}");
			assert!(below.runoff > node.runoff);
			assert!(below.up.contains(id));
		}
	}

	#[test]
	fn rivers_join_a_larger_one_beside_them() {
		let drainage = Drainage::coarse(42);
		let (mut all, mut apart) = (0, 0);
		for (id, node) in &drainage.rivers {
			let Some(down) = node.down else { continue };
			let largest = drainage
				.globe
				.neighbors(*id)
				.into_iter()
				.filter_map(|n| Some((n, drainage.rivers.get(&n)?)))
				.filter(|(n, other)| *n != down && other.down.is_some() && !node.up.contains(n))
				.map(|(_, other)| other.runoff)
				.fold(0.0, f32::max);
			all += 1;
			apart += u32::from(largest > drainage.rivers[&down].runoff);
		}
		let share = f64::from(apart) / f64::from(all);
		assert!(share < 0.05, "{share} of the rivers pass by a larger one");
	}

	/// The way of a river may cross a bay, and a headland behind it.
	#[test]
	fn rivers_end_where_they_meet_the_sea() {
		let terrain = Terrain::new(42);
		let drainage = Drainage::coarse(42);
		let height = |place: [f32; 3]| {
			let position = unbend(terrain.seed, place.map(f64::from), COARSE_PIXEL);
			terrain.landform(position, COARSE_PIXEL).height
		};
		let (mut mouths, mut dry, mut wet) = (0, 0, 0);
		for node in drainage.rivers.values() {
			let Some(mouth) = node.mouth else { continue };
			mouths += 1;
			dry += u32::from(height(mouth) > 0.0);
			// Between the last node and the mouth, there is only land.
			for step in 10..15u8 {
				let t = f32::from(step) / 16.0;
				let place = [0, 1, 2].map(|i| node.position[i] + t * (mouth[i] - node.position[i]));
				wet += u32::from(is_open_sea(&terrain, drainage.globe, place));
			}
		}
		assert!(mouths > 100 && dry * 7 < mouths, "{dry} of {mouths} mouths are on land");
		// Not none, since a small bay may be between two of the places that were tried.
		let places = 5 * mouths;
		assert!(
			wet * 10 < places,
			"{wet} of {places} places before a mouth are in the sea"
		);
	}

	#[test]
	fn every_river_reaches_the_sea() {
		let drainage = Drainage::coarse(42);
		for start in drainage.rivers.keys() {
			let mut id = *start;
			let mut steps = 0;
			while let Some(down) = drainage.rivers[&id].down {
				id = down;
				steps += 1;
				assert!(steps < 10_000, "the river from cell {start} runs in circles");
			}
		}
	}

	#[test]
	fn lakes_are_flat_and_drain_downhill() {
		let drainage = Drainage::coarse(42);
		assert!(!drainage.lakes.is_empty());
		for (id, level) in &drainage.lakes {
			if let Some(node) = drainage.rivers.get(id) {
				assert!((node.level - level).abs() < 1e-3);
			}
		}
	}

	/// On Earth, it is about 3 %.
	#[test]
	fn lakes_cover_a_small_part_of_the_land() {
		for seed in [7, 42] {
			let terrain = Terrain::new(seed);
			let drainage = Drainage::coarse(seed);
			let globe = drainage.globe;
			let land = (0..globe.len())
				.filter(|id| terrain.landform(globe.position(*id, (0.5, 0.5)), 1e-3).height > 0.0)
				.count();
			let share = drainage.lakes.len() as f64 / land as f64;
			assert!(
				(0.002..0.08).contains(&share),
				"seed {seed}: {share} of the land is lakes"
			);
		}
	}

	#[test]
	fn the_same_planet_has_the_same_rivers() {
		let [a, b] = [(); 2].map(|()| Drainage::new(&Terrain::new(42), 128));
		assert_eq!(a.rivers.len(), b.rivers.len());
		for (id, node) in &a.rivers {
			assert_eq!(node.down, b.rivers[id].down);
			assert!((node.level - b.rivers[id].level).abs() < 1e-9);
		}
	}
}
