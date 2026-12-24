//! Coasts: cliffs where waves gnaw at hard rock, beaches where they leave sand.

use super::{
	noise::{Fractal, smoothstep},
	terrain::{Landform, PLANET_RADIUS, upwind},
};

/// Where currents carry sand away or leave it, from 200 km down to 3 km.
const CURRENTS: Fractal = Fractal {
	stream: 60,
	frequency: 200.0,
	gain: 0.6,
	octaves: 7,
};

/// Ground above this many meters has nothing to do with the sea.
const HIGHEST: f64 = 400.0;

/// Up to this many meters above and below the sea, a beach flattens the ground.
const BEACH: f64 = 7.0;

/// The coast at a place next to the sea.
#[derive(Clone, Copy, Debug, Default)]
pub struct Coast {
	/// How much it is a cliff, in 0..=1.
	pub cliff: f64,
	/// How much it is a beach, in 0..=1.
	pub beach: f64,
	/// How strong the waves are, in 0..=1.
	pub waves: f64,
}

/// How well a coast withstands the sea, from about -1 for sand to 1 for a cliff.
/// `hardness` is that of its rock, in 0..=1.
pub fn resistance(seed: u64, position: [f64; 3], pixel: f64, hardness: f64, landform: &Landform) -> f64 {
	let hills = (landform.hills / 400.0 + landform.crags / 35.0).min(1.0);
	1.5 * (hardness - 0.6) + 0.7 * (hills - 0.5) + 1.3 * CURRENTS.smooth(seed, position, pixel)
}

impl Coast {
	/// `slope` is the gradient of the landform's height, in meters per planet radius.
	pub fn new(position: [f64; 3], landform: &Landform, slope: [f64; 3]) -> Self {
		let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
		// Waves come with the wind, so they hit the coasts that face it. Around 30°,
		// there is hardly any.
		let wind = upwind(position).map(|v| v / 0.05);
		let wind = wind.map(|v| v / dot(wind, wind).sqrt().max(1.0));
		let steepness = dot(slope, slope).sqrt();
		let towards_land = slope.map(|v| v / (steepness + 0.005 * PLANET_RADIUS));
		let exposure = -dot(wind, towards_land);

		let value = landform.coast + 0.5 * exposure;
		Self {
			cliff: smoothstep((value - 0.05) / 0.5),
			beach: smoothstep((0.15 - value) / 0.5),
			waves: (0.45 + 0.55 * exposure).clamp(0.0, 1.0),
		}
	}
}

/// Raises or flattens the ground next to the sea. It never moves the shore.
pub fn shape(position: [f64; 3], pixel: f64, landform: &Landform, slope: [f64; 3], height: f64) -> f64 {
	let visible = 1.0 - smoothstep((pixel * PLANET_RADIUS - 100.0) / 300.0);
	if visible <= 0.0 || !(-BEACH..HIGHEST).contains(&height) {
		return height;
	}
	let Coast { cliff, beach, .. } = Coast::new(position, landform, slope);

	let flattened = height * (height.abs() / BEACH).min(1.0);
	let flat = height + 0.85 * visible * beach * (flattened - height);

	let top = visible * cliff * (15.0 + 0.1 * landform.hills + landform.crags).min(80.0);
	if top < 0.1 || height <= 0.0 {
		return flat;
	}
	// About 20 m wide, however flat the land is.
	let steepness = (0..3).map(|i| slope[i] * slope[i]).sum::<f64>().sqrt() / PLANET_RADIUS;
	let rise = smoothstep(height / (0.15 + 18.0 * steepness));
	// Behind its edge, the land takes on its usual height again.
	flat + top * rise * (1.0 - smoothstep(height / (5.0 * top)))
}

/// Whether the sea may matter for ground of this height, in pixels of this size.
pub fn is_near(height: f64, pixel: f64) -> bool {
	// Beaches are too narrow to be seen in larger pixels, and cliffs even more so.
	pixel * PLANET_RADIUS < 1000.0 && height.abs() < 3.0 * HIGHEST
}

#[cfg(test)]
mod tests {
	use super::*;

	fn landform(coast: f64) -> Landform {
		Landform {
			height: 0.0,
			hills: 200.0,
			crags: 0.0,
			continent: 0.0,
			rain_shadow: 0.0,
			cut: 0.0,
			buried: 0.0,
			drowned: 0.0,
			dunes: 0.0,
			coast,
		}
	}

	/// At the equator, where the wind comes from the east.
	const EQUATOR: [f64; 3] = [1.0, 0.0, 0.0];
	const PIXEL: f64 = 1e-6;

	/// Rises by 3 % to the west if `sign` is -1, so that it faces the wind.
	fn slope(sign: f64) -> [f64; 3] {
		[0.0, sign * 0.03 * PLANET_RADIUS, 0.0]
	}

	#[test]
	fn the_shore_stays_and_higher_ground_stays_higher() {
		for coast in [-1.0, -0.2, 0.0, 0.2, 1.0] {
			let mut last = f64::MIN;
			for i in -200..5000 {
				let height = f64::from(i) * 0.1;
				let shaped = shape(EQUATOR, PIXEL, &landform(coast), slope(1.0), height);
				assert_eq!(shaped < 0.0, height < 0.0, "{height} m became {shaped} m");
				assert!(shaped >= last - 1e-9, "{shaped} m is below {last} m at {height} m");
				last = shaped;
			}
			assert!((last - 499.9).abs() < 1e-9);
		}
	}

	#[test]
	fn cliffs_rise_quickly_and_beaches_slowly() {
		let at = |coast, height| shape(EQUATOR, PIXEL, &landform(coast), slope(1.0), height);
		assert!(at(1.0, 3.0) > 20.0);
		assert!(at(-1.0, 2.0) < 1.0);
	}

	#[test]
	fn waves_hit_the_coast_that_faces_the_wind() {
		let coast = |sign| Coast::new(EQUATOR, &landform(0.1), slope(sign));
		let (windward, lee) = (coast(-1.0), coast(1.0));
		assert!(windward.waves > 0.8 && lee.waves < 0.2);
		assert!(windward.cliff > lee.cliff && windward.beach < lee.beach);
	}
}
