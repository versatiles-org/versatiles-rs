//! What the planet looks like from above: its climate, and what follows from it.

use std::f64::consts::FRAC_1_SQRT_2;

use super::{
	biomes::biome_at,
	colors::{Color, gradient, mix, rgb},
	geology::rock_at,
	noise::{Fractal, smoothstep, visibility},
	terrain::Landform,
	water::Water,
};

/// Bends the climate zones, which otherwise would follow the latitude exactly.
const WEATHER: Fractal = Fractal {
	stream: 20,
	frequency: 2.0,
	gain: 0.55,
	octaves: 5,
};

/// Makes some regions wetter than others.
const RAIN: Fractal = Fractal {
	stream: 21,
	frequency: 3.0,
	gain: 0.55,
	octaves: 6,
};

/// Patches of denser and sparser vegetation, from 100 km down to a few meters.
const VEGETATION: Fractal = Fractal {
	stream: 22,
	frequency: 60.0,
	gain: 0.78,
	octaves: 22,
};

/// Bays and tongues along the edges of the ice, from 600 km down to a few meters.
/// A low gain, since the frayed edge of a high one looks like a cloud.
const ICE: Fractal = Fractal {
	stream: 24,
	frequency: 10.0,
	gain: 0.5,
	octaves: 20,
};

/// Groves and clearings, from 3 km down to a few meters.
const GROVES: Fractal = Fractal {
	stream: 23,
	frequency: 2000.0,
	gain: 0.75,
	octaves: 16,
};

/// Icebergs, up to 10 km wide.
const ICEBERGS: Fractal = Fractal {
	stream: 25,
	frequency: 900.0,
	gain: 0.6,
	octaves: 10,
};

/// Crevasses in the ice, along the zero lines of this noise.
const CREVASSES: Fractal = Fractal {
	stream: 26,
	frequency: 1800.0,
	gain: 0.5,
	octaves: 6,
};

const RIVER: Color = rgb(0x3d6470);
const SAND: Color = rgb(0xcdbd93);
// Not quite white, so that sunlit slopes can be brighter.
const SNOW: Color = rgb(0xe6ebf0);
const SEA_ICE: Color = rgb(0xcfdde7);
const CREVASSE: Color = rgb(0x86abc4);

/// Colours of the sea by depth in meters.
const SEA: [(f64, Color); 5] = [
	(0.0, rgb(0x5b9a98)),
	(25.0, rgb(0x33788a)),
	(150.0, rgb(0x1c4f73)),
	(2000.0, rgb(0x10305a)),
	(6000.0, rgb(0x0a2145)),
];

/// The terrain at one pixel.
#[derive(Clone, Copy, Debug)]
pub struct Ground {
	/// Position on the unit sphere.
	pub position: [f64; 3],
	/// Size of a pixel in planet radii.
	pub pixel: f64,
	/// Size of a pixel in meters.
	pub pixel_meters: f64,
	/// Height in meters.
	pub height: f64,
	/// The large forms of the terrain here.
	pub landform: Landform,
	/// Rise to the east and to the north, in meters per meter.
	pub slope: (f64, f64),
	/// The river or lake here.
	pub water: Water,
}

/// Colour of the ground in the light of the sun.
pub fn color(seed: u64, ground: &Ground) -> [u8; 3] {
	let weather = WEATHER.smooth(seed, ground.position, ground.pixel);
	let sea_temperature = sea_temperature(ground.position[2], weather);
	let ice_edge = 4.0 * ICE.smooth(seed, ground.position, ground.pixel);

	let (color, visible) = if ground.height < 0.0 {
		sea(seed, ground, FREEZING - sea_temperature + ice_edge)
	} else {
		(land(seed, ground, weather, sea_temperature, ice_edge), 1.0)
	};

	let light = 1.0 + visible * (sunlight(ground) - 1.0);
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 0..=255 before the cast"
	)]
	color.map(|v| (v * light).round().clamp(0.0, 255.0) as u8)
}

/// Annual mean temperature in °C below which ice stays all year.
const FREEZING: f64 = -9.0;

/// Colour of the sea, and how much of the shape of its ground is visible.
/// `frost` is how many °C it is too cold for open water.
fn sea(seed: u64, ground: &Ground, frost: f64) -> (Color, f64) {
	let Ground {
		position,
		pixel,
		height,
		..
	} = *ground;
	let water = gradient(&SEA, -height);
	// Water hides the shape of its ground.
	let visible = 0.5 * (height / 40.0).exp();

	if frost <= 0.0 {
		// Icebergs break off the edge and get rare further away from it.
		let near = 1.0 + frost / 2.5;
		if near <= 0.0 {
			return (water, visible);
		}
		let bergs = smoothstep((ICEBERGS.smooth(seed, position, pixel) + 0.35 * near - 0.62) / 0.05);
		return (mix(water, SEA_ICE, bergs), visible * (1.0 - bergs));
	}
	let ice = smoothstep(frost / 0.15);
	// Close to its edge, the ice breaks up.
	let broken = (1.0 - frost / 2.0).max(0.0) * visibility(0.15 / CREVASSES.frequency, pixel);
	let mut shelf = SEA_ICE;
	if broken > 0.01 {
		let line = 1.0 - CREVASSES.smooth(seed, position, pixel).abs() / 0.05;
		shelf = mix(shelf, CREVASSE, broken * smoothstep(line));
	}
	(mix(water, shelf, ice), visible * (1.0 - ice))
}

fn land(seed: u64, ground: &Ground, weather: f64, sea_temperature: f64, ice_edge: f64) -> Color {
	let Ground {
		position,
		pixel,
		pixel_meters,
		height,
		landform,
		slope: (east, north),
		water,
	} = *ground;
	let steepness = east.hypot(north);

	// The air cools by 6.5 °C per 1000 m.
	let temperature = sea_temperature - 0.0065 * height;
	let snow = smoothstep((FREEZING - temperature + ice_edge) / 0.2);
	// Snow slides off what is steep.
	let snow = snow * (1.0 - smoothstep((steepness - 0.8) / 0.6));
	if snow >= 1.0 {
		return SNOW;
	}
	let water_color = if water.share > 0.0 {
		let open = if water.lake {
			gradient(&SEA, water.depth + 8.0)
		} else {
			RIVER
		};
		mix(open, SEA_ICE, snow)
	} else {
		RIVER
	};
	if water.share >= 1.0 {
		return water_color;
	}

	let vegetation = VEGETATION.smooth(seed, position, pixel);
	let groves = GROVES.smooth(seed, position, pixel);
	let rain = RAIN.smooth(seed, position, pixel);
	let climate = moisture(position[2], weather, rain, &landform);
	// Gullies collect water, and slopes facing the pole dry out more slowly.
	let gully = ((landform.height - height) / 60.0).clamp(-1.0, 1.0);
	let shade = (-north * position[2].signum()).clamp(-0.5, 0.5) * position[2].abs();
	let moisture = climate + 0.13 * vegetation + 0.08 * groves + 0.08 * gully + 0.25 * shade + 0.2 * water.green;

	// From far away, a pixel holds many patches, so their edges blur.
	let softness = (0.35 + 0.07 * (pixel_meters / 1000.0).log2()).clamp(0.12, 1.0);
	let biome = biome_at(temperature + 2.0 * vegetation, moisture, softness);
	let rock = rock_at(seed, position, pixel);

	let soil = mix(biome.color, rock.soil, 0.7 * biome.bare);
	let soil = soil.map(|v| v * (1.0 + 0.07 * vegetation + 0.05 * groves));
	let color = biome.draw(seed, position, pixel, steepness, to_sun(position), soil);

	let beach = smoothstep(1.0 - height / 5.0) * smoothstep(1.0 - steepness / 0.1);
	let color = mix(color, SAND, 0.8 * beach);

	// Roots hold the soil, so bare slopes show their rock first.
	let cliff = smoothstep((steepness - 0.55 + 0.3 * biome.bare) / 0.4);
	let color = if cliff > 0.0 {
		let rise = steepness * pixel_meters;
		mix(color, rock.cliff_at(seed, position, pixel, height, rise), cliff)
	} else {
		color
	};
	mix(mix(color, water_color, water.share), SNOW, snow)
}

/// Unit vector along the ground to the north-west, where the sun is.
fn to_sun([x, y, z]: [f64; 3]) -> [f64; 3] {
	let radius = x.hypot(y).max(1e-9);
	let east = [-y / radius, x / radius, 0.0];
	let north = [-z * x / radius, -z * y / radius, radius];
	[0, 1, 2].map(|i| (north[i] - east[i]) * FRAC_1_SQRT_2)
}

/// Annual mean temperature at sea level in °C, by the sine of the latitude.
fn sea_temperature(sin_lat: f64, weather: f64) -> f64 {
	28.0 - 52.0 * sin_lat.abs().powf(3.5) + 8.0 * weather
}

/// Moisture of the climate, from about 0 for a desert to 1 for a rainforest.
pub fn climate(seed: u64, position: [f64; 3], pixel: f64, landform: &Landform) -> f64 {
	let weather = WEATHER.smooth(seed, position, pixel);
	let rain = RAIN.smooth(seed, position, pixel);
	moisture(position[2], weather, rain, landform)
}

/// Whether flat ground of this height is covered by ice all year.
pub fn is_frozen(seed: u64, position: [f64; 3], pixel: f64, height: f64) -> bool {
	let weather = WEATHER.smooth(seed, position, pixel);
	let temperature = sea_temperature(position[2], weather) - 0.0065 * height;
	temperature < FREEZING + 4.0 * ICE.smooth(seed, position, pixel)
}

/// From 0 for a desert to 1 for a rainforest.
fn moisture(sin_lat: f64, weather: f64, rain: f64, landform: &Landform) -> f64 {
	// Air rises and rains at the equator and at 60°, and sinks and is dry at 30°
	// and at the poles.
	let latitude = sin_lat.clamp(-1.0, 1.0).asin() + 0.15 * weather;
	let belts = (6.0 * latitude).cos();
	0.55 + 0.32 * belts + 0.7 * rain - 0.5 * landform.continent.max(0.0) - 0.3 * landform.rain_shadow
}

/// Brightness of the ground relative to flat ground, with the sun in the north-west.
fn sunlight(ground: &Ground) -> f64 {
	// From far away, all slopes are gentle. Without exaggeration, no mountain
	// range would show at a low zoom level.
	let exaggeration = (ground.pixel_meters / 40.0).powf(0.45).max(1.0);
	let (east, north) = (ground.slope.0 * exaggeration, ground.slope.1 * exaggeration);
	let facing = (1.0 + (east - north) * 0.7) / (1.0 + east * east + north * north).sqrt();
	1.0 + 0.7 * (facing.clamp(0.2, 1.6) - 1.0)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A plain near a coast.
	fn flat(height: f64) -> Landform {
		Landform {
			height,
			hills: 0.0,
			crags: 0.0,
			continent: 0.1,
			rain_shadow: 0.0,
		}
	}

	/// Average colour of flat ground at a latitude, all around the planet.
	fn average(latitude: f64, height: f64) -> Color {
		let (sin, cos) = latitude.to_radians().sin_cos();
		let mut sum = [0.0; 3];
		for i in 0..360 {
			let (sin_lon, cos_lon) = f64::from(i).to_radians().sin_cos();
			let ground = Ground {
				position: [cos * cos_lon, cos * sin_lon, sin],
				pixel: 1e-3,
				pixel_meters: 6371.0,
				height,
				landform: flat(height),
				slope: (0.0, 0.0),
				water: Water::default(),
			};
			let color = color(1, &ground);
			for n in 0..3 {
				sum[n] += f64::from(color[n]) / 360.0;
			}
		}
		sum
	}

	#[test]
	fn climate_follows_latitude_and_height() {
		let [r, g, b] = average(0.0, 100.0);
		assert!(g > r && g > b, "the equator is green, not {r} {g} {b}");
		let [desert, ..] = average(28.0, 100.0);
		assert!(desert > r + 20.0, "the subtropics are drier than the equator");
		assert!(average(88.0, 100.0).iter().all(|v| *v > 200.0), "the poles are white");
		assert!(
			average(0.0, 7000.0).iter().all(|v| *v > 200.0),
			"high mountains are white"
		);
	}

	#[test]
	fn the_sea_is_blue_and_darker_where_it_is_deep() {
		let shallow = average(10.0, -10.0);
		let deep = average(10.0, -4000.0);
		assert!(deep[2] > deep[1] && deep[1] > deep[0]);
		assert!((0..3).all(|i| deep[i] < shallow[i]));
	}

	#[test]
	fn slopes_facing_north_west_are_bright() {
		let ground = |slope| Ground {
			position: [1.0, 0.0, 0.0],
			pixel: 1e-6,
			pixel_meters: 6.4,
			height: 100.0,
			landform: flat(100.0),
			slope,
			water: Water::default(),
		};
		assert!((sunlight(&ground((0.0, 0.0))) - 1.0).abs() < 1e-9);
		// Rises to the south-east, so it faces north-west.
		assert!(sunlight(&ground((0.3, -0.3))) > 1.1);
		assert!(sunlight(&ground((-0.3, 0.3))) < 0.9);
	}
}
