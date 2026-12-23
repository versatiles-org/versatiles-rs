//! What the planet looks like from above: its climate, and the colours of what
//! grows there.

use super::noise::{Fractal, smoothstep};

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
	gain: 0.85,
	octaves: 16,
};

/// Colours of the land by temperature, with the coldest first. Each row has the
/// annual mean in °C, and the colours from the driest to the wettest climate.
const LAND: [(f64, [Color; 4]); 5] = [
	(-14.0, [rgb(0x8d8a80), rgb(0x8d8a80), rgb(0x8a8980), rgb(0x8a8980)]),
	(-4.0, [rgb(0x8b8068), rgb(0x7f7a5e), rgb(0x6d7152), rgb(0x636b4e)]),
	(4.0, [rgb(0x94845f), rgb(0x75754e), rgb(0x43573a), rgb(0x344a2d)]),
	(14.0, [rgb(0xb59c6e), rgb(0x8f8a56), rgb(0x586c38), rgb(0x3d5a2c)]),
	(26.0, [rgb(0xd3b17e), rgb(0xb39a5e), rgb(0x5f7336), rgb(0x2a4c22)]),
];

const ROCK: Color = rgb(0x7a7064);
const SAND: Color = rgb(0xcdbd93);
// Not quite white, so that sunlit slopes can be brighter.
const SNOW: Color = rgb(0xe6ebf0);
const SEA_ICE: Color = rgb(0xcfdde7);

/// Colours of the sea by depth in meters.
const SEA: [(f64, Color); 5] = [
	(0.0, rgb(0x5b9a98)),
	(25.0, rgb(0x33788a)),
	(150.0, rgb(0x1c4f73)),
	(2000.0, rgb(0x10305a)),
	(6000.0, rgb(0x0a2145)),
];

/// Red, green and blue, in 0..=255.
type Color = [f64; 3];

const fn rgb(hex: u32) -> Color {
	[
		((hex >> 16) & 0xff) as f64,
		((hex >> 8) & 0xff) as f64,
		(hex & 0xff) as f64,
	]
}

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
	/// How far inland it is: 0 at the coast, about 0.5 inside a large continent.
	pub continent: f64,
	/// Rise to the east and to the north, in meters per meter.
	pub slope: (f64, f64),
}

/// Colour of the ground in the light of the sun.
pub fn color(seed: u64, ground: &Ground) -> [u8; 3] {
	let Ground {
		position,
		pixel,
		height,
		continent,
		slope: (east, north),
		..
	} = *ground;
	let weather = WEATHER.smooth(seed, position, pixel);
	let sea_temperature = sea_temperature(position[2], weather);
	let vegetation = VEGETATION.smooth(seed, position, pixel);
	let ice_edge = 4.0 * ICE.smooth(seed, position, pixel);

	// Water hides the shape of its ground, and ice hides it completely.
	let mut visible = 1.0;
	let color = if height < 0.0 {
		let water = gradient(&SEA, -height, mix);
		let ice = smoothstep((-9.0 - sea_temperature + ice_edge) / 0.15);
		visible = 0.5 * (height / 40.0).exp() * (1.0 - ice);
		mix(water, SEA_ICE, ice)
	} else {
		// The air cools by 6.5 °C per 1000 m.
		let temperature = sea_temperature - 0.0065 * height;
		let rain = RAIN.smooth(seed, position, pixel);
		let moisture = moisture(position[2], weather, rain, continent) + 0.14 * vegetation;
		// Steep enough to give the groves an edge, and 0 on average.
		let groves = smoothstep(0.6 * GROVES.smooth(seed, position, pixel) + 0.5) - 0.5;
		let moisture = moisture + 0.13 * groves;
		let steepness = east.hypot(north);

		let plants = gradient(&LAND, temperature + 1.5 * vegetation, |a, b, t| {
			[0, 1, 2, 3].map(|i| mix(a[i], b[i], t))
		});
		let column = moisture.clamp(0.0, 1.0) * 3.0;
		let left = if column < 1.0 {
			0
		} else if column < 2.0 {
			1
		} else {
			2
		};
		let land = mix(plants[left], plants[left + 1], column - left as f64);
		let land = land.map(|v| v * (1.0 + 0.10 * vegetation - 0.12 * groves));

		let beach = smoothstep(1.0 - height / 5.0) * smoothstep(1.0 - steepness / 0.1);
		let land = mix(land, SAND, 0.8 * beach);
		let land = mix(land, ROCK, smoothstep((steepness - 0.45) / 0.5));
		// Snow slides off what is steep.
		let snow = smoothstep((-9.0 - temperature + ice_edge) / 1.0);
		mix(land, SNOW, snow * (1.0 - smoothstep((steepness - 0.8) / 0.6)))
	};

	let light = 1.0 + visible * (sunlight(ground) - 1.0);
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 0..=255 before the cast"
	)]
	color.map(|v| (v * light).round().clamp(0.0, 255.0) as u8)
}

/// Annual mean temperature at sea level in °C, by the sine of the latitude.
fn sea_temperature(sin_lat: f64, weather: f64) -> f64 {
	28.0 - 52.0 * sin_lat.abs().powf(3.5) + 8.0 * weather
}

/// From 0 for a desert to 1 for a rainforest.
fn moisture(sin_lat: f64, weather: f64, rain: f64, continent: f64) -> f64 {
	// Air rises and rains at the equator and at 60°, and sinks and is dry at 30°
	// and at the poles.
	let latitude = sin_lat.clamp(-1.0, 1.0).asin() + 0.15 * weather;
	let belts = (6.0 * latitude).cos();
	0.55 + 0.32 * belts + 0.7 * rain - 0.5 * continent.max(0.0)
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

fn mix(a: Color, b: Color, t: f64) -> Color {
	[0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

/// Interpolates `stops`, which ascend by their first value, and holds their ends.
fn gradient<T: Copy>(stops: &[(f64, T)], value: f64, mix: impl Fn(T, T, f64) -> T) -> T {
	let after = stops.partition_point(|(v, _)| *v <= value);
	if after == 0 {
		return stops[0].1;
	}
	let (v0, a) = stops[after - 1];
	match stops.get(after) {
		Some(&(v1, b)) => mix(a, b, (value - v0) / (v1 - v0)),
		None => a,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
				continent: 0.1,
				slope: (0.0, 0.0),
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
			continent: 0.1,
			slope,
		};
		assert!((sunlight(&ground((0.0, 0.0))) - 1.0).abs() < 1e-9);
		// Rises to the south-east, so it faces north-west.
		assert!(sunlight(&ground((0.3, -0.3))) > 1.1);
		assert!(sunlight(&ground((-0.3, 0.3))) < 0.9);
	}
}
