//! What the planet looks like from above: its climate, and what follows from it.

use std::f64::consts::FRAC_1_SQRT_2;

use super::{
	biomes::{DESERT, biome_at},
	coast::Coast,
	colors::{Color, gradient, mix, rgb},
	geology::rock_at,
	ice,
	noise::{Fractal, smoothstep},
	terrain::Landform,
	trees::{Forest, Woods, are_visible},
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

const RIVER: Color = rgb(0x3d6470);
const SAND: Color = rgb(0xcdbd93);
/// How much the sand of a beach has the colour of the rock behind it.
const SOIL_IN_SAND: f64 = 0.35;
/// Foam of breaking waves.
const FOAM: Color = rgb(0xdfe9e8);
// Not quite white, so that sunlit slopes can be brighter.
const SNOW: Color = rgb(0xe6ebf0);
/// Debris of the frost on high mountains.
const STONES: Color = rgb(0x8d877c);
const SEA_ICE: Color = rgb(0xcfdde7);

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
	/// Gradient of the height of `landform`, in meters per planet radius.
	pub landform_slope: [f64; 3],
	/// Rise to the east and to the north, in meters per meter.
	pub slope: (f64, f64),
	/// The river or lake here.
	pub water: Water,
}

/// What is at a place, before the sun shines on it.
struct Look {
	/// Colour of the ground, or of the water or snow on it.
	color: Color,
	/// How much of the shape of the ground is visible.
	visible: f64,
	/// The trees above it.
	woods: Woods,
}

impl Look {
	fn new(seed: u64, ground: &Ground) -> Self {
		let weather = WEATHER.smooth(seed, ground.position, ground.pixel);
		let sea_temperature = sea_temperature(ground.position[2], weather);
		let ice_edge = 4.0 * ICE.smooth(seed, ground.position, ground.pixel);
		if ground.height < 0.0 {
			let (color, visible) = sea(seed, ground, FREEZING - sea_temperature + ice_edge);
			return Self {
				color,
				visible,
				woods: Woods::default(),
			};
		}
		let (color, woods) = land(seed, ground, weather, sea_temperature, ice_edge);
		Self {
			color,
			visible: 1.0,
			woods,
		}
	}

	/// The same in the light of the sun.
	fn lit(self, ground: &Ground) -> Self {
		let light = 1.0 + self.visible * (sunlight(ground) - 1.0);
		Self {
			color: self.color.map(|v| v * light),
			woods: Woods {
				crown: self.woods.crown.map(|v| v * light),
				..self.woods
			},
			..self
		}
	}
}

/// Colour of the ground and the trees on it, in the light of the sun.
///
/// `survey` finds the ground at the trunk of a tree next to the given one.
pub fn color(
	seed: u64,
	ground: &Ground,
	forest: &mut Forest,
	mut survey: impl FnMut([f64; 3], &Ground) -> Ground,
) -> [u8; 3] {
	let look = Look::new(seed, ground).lit(ground);
	// No tree reaches from the shore to deep water.
	let color = if are_visible(ground.pixel) && ground.height > -20.0 {
		let sun = to_sun(ground.position);
		let Ground { position, pixel, .. } = *ground;
		forest.draw(seed, position, pixel, sun, look.color, &look.woods, |trunk| {
			let ground = survey(trunk, ground);
			Look::new(seed, &ground).lit(&ground).woods
		})
	} else {
		look.woods.over(look.color)
	};
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 0..=255 before the cast"
	)]
	color.map(|v| v.round().clamp(0.0, 255.0) as u8)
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
	let water = shallows(seed, ground, gradient(&SEA, -height));
	// Water hides the shape of its ground.
	let visible = 0.5 * (height / 40.0).exp();

	let (color, ice) = ice::draw(seed, position, pixel, frost, water);
	(color, visible * (1.0 - ice))
}

/// About how many meters it is to the shore of the sea.
fn shore_distance(ground: &Ground) -> f64 {
	ground.height.abs() / ground.slope.0.hypot(ground.slope.1).max(1e-4)
}

/// Colour of the sea `water` with what is only seen next to the shore: the sand
/// below it, and the surf.
fn shallows(seed: u64, ground: &Ground, water: Color) -> Color {
	let Ground {
		position,
		pixel,
		pixel_meters,
		..
	} = *ground;
	let depth = -ground.height;
	let visible = 1.0 - smoothstep((pixel_meters - 5.0) / 15.0);
	// Where a river flows into the sea, its water is neither clear nor rough.
	let visible = visible * (1.0 - smoothstep(4.0 * ground.water.green));
	if depth > 8.0 || visible <= 0.0 {
		return water;
	}
	let Coast { beach, waves, .. } = Coast::new(position, &ground.landform, ground.landform_slope);
	let sand = mix(SAND, rock_at(seed, position, pixel).soil, SOIL_IN_SAND);
	let clear = 0.55 * visible * (0.3 + 0.7 * beach) * (1.0 - depth / 2.5).max(0.0);
	let water = mix(water, sand, clear);

	let noise = GROVES.smooth(seed, position, pixel);
	// Waves run up the shore, and before that they break where it gets shallow.
	let shore = shore_distance(ground);
	let wash = smoothstep((1.0 - shore / 14.0 + 2.0 * noise) / 0.7);
	let breakers = 1.0 - smoothstep((shore - 45.0 - 40.0 * noise).abs() / 6.0);
	let foam = wash.max(0.8 * breakers * smoothstep((3.0 * noise + 0.4) / 0.6));
	mix(water, FOAM, 0.7 * visible * waves * foam)
}

/// Colour of the land without its trees, and the trees.
fn land(seed: u64, ground: &Ground, weather: f64, sea_temperature: f64, ice_edge: f64) -> (Color, Woods) {
	let Ground {
		position,
		pixel,
		pixel_meters,
		height,
		landform,
		slope: (east, north),
		water,
		..
	} = *ground;
	let steepness = east.hypot(north);

	// The air cools by 6.5 °C per 1000 m.
	let temperature = sea_temperature - 0.0065 * height;
	// Ice sheets fill the valleys, so it does not matter how deep a river has cut.
	// Neither do the gullies in the sides of its valley, unlike those of mountains.
	let ice_height = if water.still >= 1.0 {
		height
	} else {
		let details = (landform.hills / 400.0 + landform.crags / 35.0).min(1.0) * (height - landform.height);
		landform.height + landform.cut + details
	};
	let frost = FREEZING - sea_temperature + 0.0065 * ice_height + ice_edge;
	// In the mountains, the snow line is no line. Snow stays in hollows and in the
	// shade, and is blown or slides off ridges and steep slopes.
	let rugged = (landform.hills / 500.0 + landform.crags / 25.0).min(1.0);
	let near = rugged * (1.0 - smoothstep((pixel_meters - 30.0) / 250.0));
	let hollow = ((landform.height - height) / 45.0).clamp(-1.0, 1.0);
	let shady = (-north * position[2].signum()).clamp(-0.7, 0.7);
	let gentle = (0.5 - steepness).clamp(-0.8, 0.5);
	let patches = GROVES.smooth(seed, position, pixel);
	let stays = near * (0.9 * hollow + 0.9 * shady + 2.2 * gentle + 0.9 * patches);
	let edge = (3.0 * ice::edge_width(pixel_meters)).min(0.2) + 0.25 * near;
	let snow = smoothstep((frost + stays) / edge);
	let snow = snow * (1.0 - smoothstep((steepness - 0.8) / 0.6));
	if snow >= 1.0 {
		return (SNOW, Woods::default());
	}
	let water_color = if water.share > 0.0 {
		let open = mix(RIVER, gradient(&SEA, water.depth), water.still);
		mix(open, mix(SNOW, SEA_ICE, water.still), snow)
	} else {
		RIVER
	};
	if water.share >= 1.0 {
		return (water_color, Woods::default());
	}

	let vegetation = VEGETATION.smooth(seed, position, pixel);
	let groves = patches;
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

	let sandy = mix(DESERT.color, rock.soil, 0.7 * DESERT.bare);
	let soil = mix(mix(biome.color, rock.soil, 0.7 * biome.bare), sandy, landform.dunes);
	let soil = soil.map(|v| v * (1.0 + 0.07 * vegetation + 0.05 * groves));
	let (color, woods) = biome.draw(seed, position, pixel, soil);

	let sand = if height < 12.0 {
		let Coast { beach, cliff, .. } = Coast::new(position, &landform, ground.landform_slope);
		let highest = (1.0 + 2.0 * beach) * (1.0 + 0.8 * vegetation).max(0.3);
		(0.3 + 0.7 * beach)
			* (1.0 - cliff)
			* smoothstep(1.5 * (1.0 - height / highest))
			* smoothstep(1.0 - steepness / 0.15)
	} else {
		0.0
	};
	// Waves keep the lowest sand wet and dark.
	let wet = 0.22 * smoothstep(1.0 - shore_distance(ground) / 25.0) * (1.0 - smoothstep((pixel_meters - 5.0) / 15.0));
	let grain = 1.0 + 0.05 * vegetation + 0.06 * groves;
	let color = mix(
		color,
		mix(SAND, rock.soil, SOIL_IN_SAND).map(|v| v * grain * (1.0 - wet)),
		sand,
	);

	// Roots hold the soil, so bare slopes show their rock first.
	// Dunes are steep without any.
	let cliff = smoothstep((steepness - 0.55 + 0.3 * biome.bare) / 0.4) * (1.0 - smoothstep(landform.dunes / 0.3));
	let color = if cliff > 0.0 {
		let rise = steepness * pixel_meters;
		mix(color, rock.cliff_at(seed, position, pixel, height, rise), cliff)
	} else {
		color
	};
	// Between the last plants and the snow, there are only stones.
	let stones = rugged * smoothstep(1.0 + (frost + 0.5 * stays) / 3.0);
	let color = mix(
		color,
		mix(STONES, rock.soil, 0.4).map(|v| v * (1.0 + 0.12 * groves)),
		0.85 * stones,
	);
	let color = mix(mix(color, water_color, water.share), SNOW, snow);
	// No tree grows on any of these.
	let free = (1.0 - landform.dunes)
		* (1.0 - sand)
		* (1.0 - cliff)
		* (1.0 - water.share)
		* (1.0 - snow)
		* (1.0 - smoothstep(2.0 * stones));
	let woods = Woods {
		density: woods.density * free,
		..woods
	};
	(color, woods)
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

/// Annual mean temperature in °C at a height in meters.
pub fn temperature(seed: u64, position: [f64; 3], pixel: f64, height: f64) -> f64 {
	sea_temperature(position[2], WEATHER.smooth(seed, position, pixel)) - 0.0065 * height
}

/// Moisture of the climate, from about 0 for a desert to 1 for a rainforest.
pub fn climate(seed: u64, position: [f64; 3], pixel: f64, landform: &Landform) -> f64 {
	let weather = WEATHER.smooth(seed, position, pixel);
	let rain = RAIN.smooth(seed, position, pixel);
	moisture(position[2], weather, rain, landform)
}

/// By how many °C flat ground of this height is cold enough to be covered by ice
/// all year.
pub fn frost(seed: u64, position: [f64; 3], pixel: f64, height: f64) -> f64 {
	let weather = WEATHER.smooth(seed, position, pixel);
	let temperature = sea_temperature(position[2], weather) - 0.0065 * height;
	FREEZING + 4.0 * ICE.smooth(seed, position, pixel) - temperature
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
			cut: 0.0,
			buried: 0.0,
			drowned: 0.0,
			dunes: 0.0,
			coast: 0.0,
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
				landform_slope: [0.0; 3],
				slope: (0.0, 0.0),
				water: Water::default(),
			};
			let color = color(1, &ground, &mut Forest::default(), |_, _| {
				unreachable!("no tree is visible")
			});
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
			landform_slope: [0.0; 3],
			slope,
			water: Water::default(),
		};
		assert!((sunlight(&ground((0.0, 0.0))) - 1.0).abs() < 1e-9);
		// Rises to the south-east, so it faces north-west.
		assert!(sunlight(&ground((0.3, -0.3))) > 1.1);
		assert!(sunlight(&ground((-0.3, 0.3))) < 0.9);
	}
}
