//! Rivers and lakes in a tile: their water, and the valleys around them.

use std::{
	collections::HashMap,
	rc::Rc,
	sync::{Arc, Mutex, Weak},
};

use super::{
	drainage::{Drainage, GRID_SIZE, MOUTH, Node},
	globe::normalize,
	noise::{Fractal, smoothstep},
	surface::frost,
	terrain::{COARSE_PIXEL, Landform, PLANET_RADIUS, Terrain},
};

/// Bends of the rivers and bays of the lakes, from 10 km down to 150 m.
const BENDS: [Fractal; 3] = [bend(50), bend(51), bend(52)];

/// How far [`BENDS`] move the water, in planet radii.
const BEND: f64 = 3.2e-4;

const fn bend(stream: u64) -> Fractal {
	Fractal {
		stream,
		frequency: 600.0,
		gain: 0.45,
		octaves: 7,
	}
}

/// Where [`BENDS`] move the position from that they move to `bent`.
pub fn unbend(seed: u64, bent: [f64; 3], pixel: f64) -> [f64; 3] {
	(0..4).fold(bent, |position, _| {
		normalize([0, 1, 2].map(|i| bent[i] - BEND * BENDS[i].smooth(seed, position, pixel)))
	})
}

/// Coves and headlands of the lakes, from 4 km down to 15 m.
const COVES: Fractal = Fractal {
	stream: 53,
	frequency: 1600.0,
	gain: 0.55,
	octaves: 9,
};

/// How far a valley reaches from its river, in cells.
const REACH: f64 = 0.8;

/// Lakes are less clear than the sea, so they look deeper by this many meters.
const MURKY: f64 = 8.0;

/// Straight pieces a curve of a river is drawn with.
const PIECES: u32 = 14;

/// The rivers and lakes of a planet, shared by all that show it.
pub fn drainage_of(terrain: &Terrain) -> Arc<Drainage> {
	static PLANETS: Mutex<Option<HashMap<u64, Weak<Drainage>>>> = Mutex::new(None);
	// Held while computing, so whoever wants the same planet meanwhile waits for it.
	let mut planets = PLANETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
	let planets = planets.get_or_insert_default();
	if let Some(drainage) = planets.get(&terrain.seed).and_then(Weak::upgrade) {
		return drainage;
	}
	planets.retain(|_, drainage| drainage.strong_count() > 0);
	let drainage = Arc::new(Drainage::new(terrain, GRID_SIZE));
	log::debug!(
		"from_planet: found rivers in {} and lakes in {} cells",
		drainage.rivers.len(),
		drainage.lakes.len()
	);
	planets.insert(terrain.seed, Arc::downgrade(&drainage));
	drainage
}

/// The water at a pixel, and the height of the ground or of the water on it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Surface {
	/// Height in meters.
	pub height: f64,
	pub water: Water,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Water {
	/// How much of the pixel is water, in 0..=1.
	pub share: f64,
	/// Depth in meters that the still part of the water has the colour of.
	pub depth: f64,
	/// From 0 for a river to 1 for a lake or the sea.
	pub still: f64,
	/// How much a river waters the land here, in 0..=1.
	pub green: f64,
}

/// A straight piece of a river.
#[derive(Clone, Copy, Debug)]
struct Piece {
	start: [f64; 3],
	way: [f64; 3],
	/// Height of the water at both ends, in meters.
	level: (f64, f64),
	/// Width at both ends, in planet radii.
	width: (f64, f64),
}

/// All the water that matters for the pixels in one cell.
#[derive(Debug)]
struct Around {
	rivers: Vec<Piece>,
	/// The level of the lakes in the cell and those around it, row by row.
	lakes: Option<[Option<f64>; 9]>,
}

/// The water near a position.
struct Nearby {
	around: Rc<Around>,
	/// The share of lakes, in 0..=1, and their level.
	lake: Option<(f64, f64)>,
	/// The position the bends move it to.
	bent: [f64; 3],
}

/// How a river limits the height of the ground at a place.
#[derive(Clone, Copy, Debug)]
struct Valley {
	distance: f64,
	level: f64,
	width: f64,
}

/// Finds the water for the pixels of one tile, and remembers what is around them.
pub struct WaterFinder<'a> {
	seed: u64,
	drainage: &'a Drainage,
	cells: HashMap<u32, Rc<Around>>,
	last: Option<(u32, Rc<Around>)>,
}

impl<'a> WaterFinder<'a> {
	pub fn new(seed: u64, drainage: &'a Drainage) -> Self {
		Self {
			seed,
			drainage,
			cells: HashMap::new(),
			last: None,
		}
	}

	fn around(&mut self, cell: u32) -> Rc<Around> {
		if let Some((last, around)) = &self.last
			&& *last == cell
		{
			return around.clone();
		}
		let drainage = self.drainage;
		let around = self
			.cells
			.entry(cell)
			.or_insert_with(|| Rc::new(Around::new(drainage, cell)))
			.clone();
		self.last = Some((cell, around.clone()));
		around
	}

	/// The water near a position. `None` if there is none.
	fn find(&mut self, position: [f64; 3], pixel: f64) -> Option<Nearby> {
		let globe = self.drainage.globe;
		// The bends reach less far than the margin that `Around` has.
		let around = self.around(globe.locate(position).cell);
		if around.rivers.is_empty() && around.lakes.is_none() {
			return None;
		}
		let bent = normalize([0, 1, 2].map(|i| position[i] + BEND * BENDS[i].smooth(self.seed, position, pixel)));
		let place = globe.locate(bent);
		let around = self.around(place.cell);
		let lake = around.lakes.as_ref().and_then(|lakes| lake_share(lakes, place.inside));
		let lake = lake.map(|(share, level)| {
			let coves = COVES.smooth(self.seed, position, pixel).clamp(-1.0, 1.0);
			(share + 0.7 * share * (1.0 - share) * coves, level)
		});
		Some(Nearby { around, lake, bent })
	}

	/// Shapes the large forms of the terrain: valleys along the rivers, and basins
	/// for the lakes.
	pub fn shape(&mut self, position: [f64; 3], pixel: f64, landform: &mut Landform) {
		if pixel > self.drainage.globe.cell_width() * 1.5 {
			return;
		}
		let Some(Nearby { around, lake, bent }) = self.find(position, pixel.max(COARSE_PIXEL)) else {
			return;
		};
		// Whoever looked for the way of the river saw one point per cell, so it may
		// lead through a bay. There it ends in the sea, instead of on a dam.
		let in_lake = lake.map_or(0.0, |(share, _)| smoothstep(share / 0.2));
		landform.drowned = smoothstep(-landform.height / 25.0) * (1.0 - in_lake);
		if let Some((share, level)) = lake {
			landform.height = shore(landform.height, share, level, 1.0);
		}
		let reach = REACH * self.drainage.globe.cell_width();
		// An ice sheet fills its valleys, and rivers come out at its edge.
		landform.buried = smoothstep(frost(self.seed, position, pixel, landform.height) / 0.6);
		if pixel > reach / 2.0 || landform.buried >= 1.0 {
			return;
		}
		let steepness = steepness(landform);
		// Rivers do not build banks across a lake or the sea.
		let flooded = 300.0 * lake.map_or(0.0, |(share, _)| smoothstep((share - 0.25) / 0.2)) + 1000.0 * landform.drowned;
		let mut blend = Blend::default();
		around
			.valleys(bent, reach, landform.drowned)
			.for_each(|valley| blend.add(&valley, reach));
		let Some(valley) = blend.valley() else {
			return;
		};
		let side = valley.side(reach);
		let lower = valley.floor() - 0.08 * side - flooded;
		let upper = valley.level + 2.0 + steepness * side;
		// Round where the valley begins, but not close to the river, or it would dig
		// a ditch along itself.
		let radius = (upper - valley.level).clamp(1.0, 80.0);
		let carved = smooth_min(landform.height.max(lower), upper, radius);
		landform.cut = (landform.height - carved) * (1.0 - landform.buried);
		landform.height -= landform.cut;
	}

	/// The water at a pixel whose ground, with all details, has the height `ground`.
	pub fn surface(&mut self, position: [f64; 3], pixel: f64, landform: &Landform, ground: f64) -> Surface {
		let mut surface = Surface {
			height: ground,
			water: Water::default(),
		};
		let cell_width = self.drainage.globe.cell_width();
		if pixel > cell_width * 1.5 {
			return surface;
		}
		let Some(Nearby { around, lake, bent }) = self.find(position, pixel) else {
			return surface;
		};
		let sloped = |ground| lake.map_or(ground, |(share, level)| shore(ground, share, level, 1.7));
		surface.height = sloped(ground);
		if let Some((share, level)) = lake
			&& share > SHORE
		{
			surface.water = Water {
				share: 1.0,
				depth: level - surface.height + MURKY,
				still: 1.0,
				green: 0.0,
			};
			surface.height = level;
			return surface;
		}

		let reach = REACH * cell_width;
		// From far away, rivers fade out before they get too costly to look for.
		let visible = (1.0 - smoothstep((pixel / reach - 0.25) / 0.25)) * (1.0 - landform.buried);
		if visible <= 0.0 {
			return surface;
		}
		let steepness = steepness(landform);
		let flooded = 300.0 * lake.map_or(0.0, |(share, _)| smoothstep((share - 0.25) / 0.2)) + 1000.0 * landform.drowned;
		let mut blend = Blend::default();
		let mut channel: Option<(f64, Valley)> = None;
		for valley in around.valleys(bent, reach, landform.drowned) {
			blend.add(&valley, reach);
			let size = (valley.width * PLANET_RADIUS / 60.0).min(1.0).sqrt();
			let damp = 1.0 - smoothstep(valley.distance / (500.0 / PLANET_RADIUS + 5.0 * valley.width));
			surface.water.green = surface.water.green.max(size * damp * (1.0 - landform.buried));

			// Never thinner than a pixel, but fainter instead.
			let drawn = valley.width.max(1.2 * pixel);
			let strength = visible * (valley.width / drawn).powf(0.45);
			let share = strength * ((drawn / 2.0 - valley.distance) / pixel + 0.5).clamp(0.0, 1.0);
			// In the middle of a river, several of its pieces overlap. Only with the
			// closest one, the water has no steps.
			let is_better = channel.map_or(share > 0.0, |(best, other)| {
				share > best + 1e-9 || (share > best - 1e-9 && valley.distance < other.distance)
			});
			if is_better {
				channel = Some((share, valley));
			}
		}
		if let Some(valley) = blend.valley() {
			let side = valley.side(reach);
			let bank = (valley.distance - valley.width / 2.0).max(0.0) * PLANET_RADIUS;
			let lower = valley.floor() + 0.3 - 0.16 * side - flooded;
			let upper = valley.level + 0.6 + 0.02 * bank + 1.7 * steepness * side;
			let eroded = valley.erode(landform.height, ground, reach);
			// On the floor of the sea, rivers matter no more.
			let eroded = eroded + (ground - eroded) * landform.drowned;
			// The lake comes last. To the river, the slope down to its shore would look
			// like a gully that is too deep, and it would fill it up to a wall.
			let shaped = sloped(eroded).max(lower).min(upper);
			surface.height += (shaped - surface.height) * (1.0 - landform.buried);
		}
		if let Some((share, valley)) = channel {
			// Close to sea level, its bed is below the sea. If it was level with it, tiny
			// differences would decide what is land.
			let bed = (valley.level - 1.0 + smoothstep(valley.level / 0.3)).max(-2.5);
			let level = bed.min(surface.height);
			// Below the water of a bay, a river has no bed. Its banks would be seen.
			let dry = 1.0 - smoothstep(-surface.height / 2.0);
			surface.height += (level - surface.height) * share * dry;
			// Where the river is below the sea, there is the sea.
			if valley.level > 0.0 {
				surface.water.share = share;
				// Its water mixes with that of a lake or the sea it flows into.
				// Where they meet, both have the colour of shallow water.
				let lake = lake.map_or(0.0, |(share, _)| smoothstep(share / SHORE));
				let sea = 1.0 - smoothstep(valley.level / 4.0);
				surface.water.still = lake.max(sea);
				surface.water.depth = if lake > sea { MURKY } else { 0.0 };
			}
		}
		surface
	}
}

impl Around {
	fn new(drainage: &Drainage, cell: u32) -> Self {
		let globe = drainage.globe;
		let mut nodes: Vec<u32> = Vec::new();
		for dy in -2..=2 {
			for dx in -2..=2 {
				let id = globe.step(cell, dx, dy);
				if drainage.rivers.contains_key(&id) && !nodes.contains(&id) {
					nodes.push(id);
				}
			}
		}
		let middle = globe.position(cell, (0.5, 0.5));
		// Half of the diagonal of a cell, and some more for the bends.
		let radius = (REACH + 0.71 + 0.15) * globe.cell_width();
		let mut rivers = Vec::new();
		for id in nodes {
			curves(drainage, id, |piece| {
				if piece.closest(middle).0 < radius {
					rivers.push(piece);
				}
			});
		}

		let mut lakes = [None; 9];
		for (index, (dx, dy)) in (-1..=1).flat_map(|dy| (-1..=1).map(move |dx| (dx, dy))).enumerate() {
			lakes[index] = drainage.lakes.get(&globe.step(cell, dx, dy)).copied().map(f64::from);
		}
		Self {
			rivers,
			lakes: lakes.iter().any(Option::is_some).then_some(lakes),
		}
	}

	fn valleys(&self, position: [f64; 3], reach: f64, drowned: f64) -> impl Iterator<Item = Valley> {
		self.rivers.iter().filter_map(move |piece| {
			let (distance, t) = piece.closest(position);
			let level = piece.level.0 + (piece.level.1 - piece.level.0) * t;
			(distance < reach).then_some(Valley {
				distance,
				level: level.min(level * (1.0 - drowned)),
				width: piece.width.0 + (piece.width.1 - piece.width.0) * t,
			})
		})
	}
}

/// The river through a node, as one curve from the middle of the way to every node
/// upstream to the middle of the way downstream. So all curves join smoothly, and
/// a tributary turns into the direction of its river.
fn curves(drainage: &Drainage, id: u32, mut draw: impl FnMut(Piece)) {
	let point = |node: &Node| Point {
		position: node.position.map(f64::from),
		level: f64::from(node.level),
		// About as wide as rivers on Earth with that much land upstream.
		width: 14.0 * f64::from(node.runoff).sqrt() / PLANET_RADIUS,
	};
	let node = &drainage.rivers[&id];
	let here = point(node);
	// Between two nodes, a river is as wide as at the upper one.
	let halfway = |from: Point, to: Point| Point {
		width: from.width,
		..from.towards(&to, 0.5)
	};
	let end = match (node.down, node.mouth) {
		(Some(down), _) => halfway(here, point(&drainage.rivers[&down])),
		(None, Some(mouth)) => Point {
			position: mouth.map(f64::from),
			level: f64::from(MOUTH),
			..here
		},
		(None, None) => here,
	};
	if node.up.is_empty() {
		let spring = Point {
			width: 0.15 * here.width,
			..here
		};
		draw(spring.piece(&end));
	}
	let in_lake = |id: &u32| drainage.lakes.contains_key(id);
	let mut ups: Vec<_> = node.up.iter().map(|id| (id, point(&drainage.rivers[id]))).collect();
	ups.sort_by(|a, b| b.1.width.total_cmp(&a.1.width).then(a.0.cmp(b.0)));
	let main = ups.first().map(|(_, from)| halfway(*from, here));
	for (index, (up, from)) in ups.into_iter().enumerate() {
		let start = halfway(from, here);
		if in_lake(up) && in_lake(&id) && node.down.as_ref().is_some_and(in_lake) {
			continue;
		}
		// The largest river keeps its course, and the others flow into it where it
		// bends. If all turned towards the end, they would run side by side. They do
		// not meet at one point, or it would look like a crossing of roads.
		let course = |t: f64| {
			let start = main.unwrap_or(start);
			let point = start.towards(&here, t).towards(&here.towards(&end, t), t);
			let level = if t < 0.5 {
				start.towards(&here, 2.0 * t).level
			} else {
				here.towards(&end, 2.0 * t - 1.0).level
			};
			Point { level, ..point }
		};
		let meeting = Point {
			width: start.width,
			..course([0.5, 0.5, 0.75, 0.62][index % 4])
		};
		let bend = start.towards(&here, 0.5);
		let mut last = start;
		for i in 1..=PIECES {
			let t = f64::from(i) / f64::from(PIECES);
			let next = if index == 0 {
				course(t)
			} else {
				Point {
					level: start.towards(&meeting, t).level,
					..start.towards(&bend, t).towards(&bend.towards(&meeting, t), t)
				}
			};
			draw(last.piece(&next));
			last = next;
		}
	}
}

#[derive(Clone, Copy, Debug)]
struct Point {
	position: [f64; 3],
	level: f64,
	width: f64,
}

impl Point {
	fn towards(&self, other: &Self, t: f64) -> Self {
		let between = |a: f64, b: f64| a + (b - a) * t;
		Self {
			position: [0, 1, 2].map(|i| between(self.position[i], other.position[i])),
			level: between(self.level, other.level),
			width: between(self.width, other.width),
		}
	}

	fn piece(&self, end: &Self) -> Piece {
		Piece {
			start: self.position,
			way: [0, 1, 2].map(|i| end.position[i] - self.position[i]),
			level: (self.level, end.level),
			width: (self.width, end.width),
		}
	}
}

impl Piece {
	/// Distance to a position, and where on the piece it is closest, in 0..=1.
	fn closest(&self, position: [f64; 3]) -> (f64, f64) {
		let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
		let to = [0, 1, 2].map(|i| position[i] - self.start[i]);
		let t = (dot(to, self.way) / dot(self.way, self.way).max(1e-30)).clamp(0.0, 1.0);
		let rest = [0, 1, 2].map(|i| to[i] - t * self.way[i]);
		(dot(rest, rest).sqrt(), t)
	}
}

/// Blends the pieces of the rivers around a place into one valley.
///
/// Every piece has its own level. If each limited the ground on its own, the sides
/// of a valley would have a step for every piece upstream.
#[derive(Default)]
struct Blend {
	weight: f64,
	level: f64,
	width: f64,
	nearest: Option<f64>,
}

impl Blend {
	fn add(&mut self, valley: &Valley, reach: f64) {
		/// Closer than this, in planet radii, all pieces count the same.
		const CLOSE: f64 = 30.0 / PLANET_RADIUS;
		// Nothing at the end of the valley, where pieces come and go.
		let fade = (1.0 - valley.distance / reach).max(1e-9);
		let near = CLOSE * CLOSE / (valley.distance * valley.distance + CLOSE * CLOSE);
		let weight = (fade * near) * (fade * near);
		self.weight += weight;
		self.level += weight * valley.level;
		self.width += weight * valley.width;
		self.nearest = Some(self.nearest.map_or(valley.distance, |d| d.min(valley.distance)));
	}

	fn valley(&self) -> Option<Valley> {
		self.nearest.map(|distance| Valley {
			distance,
			level: self.level / self.weight,
			width: self.width / self.weight,
		})
	}
}

impl Valley {
	/// Distance in meters from the flat ground along the river. It grows without
	/// limit towards the end of the valley, where the river must not matter anymore.
	fn side(&self, reach: f64) -> f64 {
		let flat = 2.0 * self.width + 100.0 / PLANET_RADIUS;
		(self.distance - flat).max(0.0) * PLANET_RADIUS / (1.0 - self.distance / reach).max(1e-9)
	}

	/// Height of `ground`, whose ridges and gullies go up and down from the large
	/// form `landform`. Gullies are never deeper than the river, since no water could
	/// have carved that, and both get smaller towards the bottom of the valley.
	fn erode(&self, landform: f64, ground: f64, reach: f64) -> f64 {
		let detail = ground - landform;
		let above = landform - self.level;
		let limit = if detail < 0.0 {
			(above - 0.5).max(0.01)
		} else {
			above.max(0.0) + 1.0
		};
		let limited = landform + detail.signum() * limit * (1.0 - (-detail.abs() / limit).exp());
		// Less and less towards the sea, or there would be a cliff where the level of
		// the valley reaches that of the sea.
		let by_level = smoothstep(self.level / 8.0);
		// But gullies in the land beside the mouth are still not deeper than the river.
		let by_level = if detail < 0.0 {
			by_level.max(smoothstep(above / 3.0))
		} else {
			by_level
		};
		let strength = (1.0 - smoothstep((self.distance / reach - 0.6) / 0.4)) * by_level;
		ground + (limited - ground) * strength
	}

	/// What to raise the ground to, in meters. In the sea there is no need to.
	fn floor(&self) -> f64 {
		self.level + 30.0 * self.level.min(0.0)
	}
}

/// How steep the sides of a valley are, in meters per meter.
fn steepness(landform: &Landform) -> f64 {
	0.02 + 0.07 * (landform.hills / 400.0) + 0.45 * (landform.crags / 35.0).min(1.0)
}

/// The share of a lake at its shore.
const SHORE: f64 = 0.42;

/// Lets the ground slope down to a lake and on below its water, so that the shore
/// is exactly where `share` is [`SHORE`]. If only the height decided, any hollow
/// near a lake would be a puddle. `freedom` is how far the ground may deviate.
fn shore(ground: f64, share: f64, level: f64, freedom: f64) -> f64 {
	if share > SHORE {
		// Shallow at the shore, however deep the hollow is.
		let inside = share - SHORE;
		return ground.clamp(level - 0.3 - 250.0 * inside, level - 0.3 - 40.0 * inside);
	}
	let away = SHORE - share;
	// Both limits vanish towards the end of the lake's influence.
	let lower = level + 0.3 + 20.0 * away - 80.0 * freedom * (0.15 - share).max(0.0) / share;
	let slope = 170.0 * freedom * away / share;
	smooth_min(ground.max(lower), level + 0.5 + slope, (0.5 * slope).clamp(0.1, 60.0)).max(lower)
}

/// The share of lakes at a place in the middle cell, blended between the middles
/// of the cells, and their level.
fn lake_share(lakes: &[Option<f64>; 9], inside: (f64, f64)) -> Option<(f64, f64)> {
	// The cell to the left or right, and how much of it.
	let split = |v: f64| if v < 0.5 { (0, 0.5 - v) } else { (2, v - 0.5) };
	let ((column, x), (row, y)) = (split(inside.0), split(inside.1));
	let (mut share, mut level) = (0.0, 0.0);
	for (index, weight) in [
		(4, (1.0 - x) * (1.0 - y)),
		(3 + column, x * (1.0 - y)),
		(3 * row + 1, (1.0 - x) * y),
		(3 * row + column, x * y),
	] {
		if let Some(lake) = lakes[index] {
			share += weight;
			level += weight * lake;
		}
	}
	(share > 0.0).then_some((share, level / share))
}

/// The smaller of two values, rounded where they differ by less than `radius`.
fn smooth_min(a: f64, b: f64, radius: f64) -> f64 {
	let overlap = (1.0 - (a - b).abs() / radius).max(0.0);
	a.min(b) - overlap * overlap * radius / 4.0
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_lake_has_one_shore_whatever_the_ground_is_like() {
		for freedom in [1.0, 1.7] {
			for ground in [-300.0, 95.0, 100.0, 105.0, 900.0] {
				for i in 1..100 {
					let share = f64::from(i) / 100.0;
					let height = shore(ground, share, 100.0, freedom);
					// Far from the lake, low ground may be low.
					if share > 0.15 {
						assert_eq!(height < 100.0, share > SHORE, "{ground} m at {share} became {height} m");
					}
				}
				let far = shore(ground, 1e-4, 100.0, freedom);
				assert!(
					(far - ground).abs() < 1.0,
					"{ground} m became {far} m far from the lake"
				);
			}
		}
	}

	#[test]
	fn valleys_have_no_cliff_at_sea_level() {
		let valley = |level: f64| Valley {
			distance: 1e-4,
			level,
			width: 1e-5,
		};
		for (landform, ground) in [(5.0, 45.0), (30.0, 5.0), (2.0, -20.0)] {
			for i in -20..200 {
				let level = f64::from(i) / 10.0;
				let step = valley(level + 0.1).erode(landform, ground, 1e-3) - valley(level).erode(landform, ground, 1e-3);
				assert!(step.abs() < 1.2, "a step of {step} m at a level of {level} m");
			}
		}
	}

	/// Along a river that falls quickly, the sides of its valley rise evenly, and
	/// not in a step for every piece of the river.
	#[test]
	fn valleys_have_no_terraces() {
		let meters = |v: f64| v / PLANET_RADIUS;
		let rivers = (0..12)
			.map(|i| {
				let start = f64::from(i);
				Piece {
					start: [1.0, 0.0, meters(400.0 * start)],
					way: [0.0, 0.0, meters(400.0)],
					level: (100.0 + 8.0 * start, 108.0 + 8.0 * start),
					width: (meters(50.0), meters(50.0)),
				}
			})
			.collect();
		let around = Around { rivers, lakes: None };
		let reach = meters(8000.0);
		let height = |distance: f64| {
			let mut blend = Blend::default();
			around
				.valleys([1.0, meters(distance), meters(900.0)], reach, 0.0)
				.for_each(|valley| blend.add(&valley, reach));
			let landform = 118.0 + 0.02 * distance;
			blend.valley().unwrap().erode(landform, landform + 20.0, reach)
		};
		for i in 3..30 {
			let distance = 100.0 * f64::from(i);
			let rise = height(distance + 100.0) - height(distance);
			assert!(
				(0.8..6.0).contains(&rise),
				"{rise} m per 100 m, {distance} m from the river"
			);
		}
	}

	/// If they all turned into the same direction before they meet, they would run
	/// side by side for kilometers.
	#[test]
	fn rivers_meet_at_an_angle() {
		let drainage = Drainage::new(&Terrain::new(42), 128);
		let is_lake = |id: &u32| drainage.lakes.contains_key(id);
		let (mut all, mut parallel) = (0, 0);
		for (id, node) in &drainage.rivers {
			if node.up.len() < 2 || node.down.is_none() || is_lake(id) || node.up.iter().any(is_lake) {
				continue;
			}
			let mut pieces = Vec::new();
			curves(&drainage, *id, |piece| pieces.push(piece));
			let mut rivers = pieces.chunks(PIECES as usize);
			let main = rivers.next().unwrap();
			for river in rivers {
				let middle = river[river.len() / 2].start;
				let distance = main
					.iter()
					.map(|piece| piece.closest(middle).0)
					.fold(f64::MAX, f64::min);
				all += 1;
				parallel += u32::from(distance < 0.08 * drainage.globe.cell_width());
			}
		}
		let share = f64::from(parallel) / f64::from(all);
		assert!(share < 0.1, "{share} of {all} rivers run along the one they flow into");
	}
}
