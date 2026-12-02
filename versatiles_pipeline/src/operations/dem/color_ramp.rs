use anyhow::{Result, anyhow, bail, ensure};
use versatiles_image::color::HexColor;

/// The ramp `ramp=default` stands for: a hypsometric tint, light and muted so
/// that a hillshade on top of it stays legible. The coast lies just above 0,
/// because DEMs without bathymetry, such as Mapterhorn's, store the sea as
/// exactly 0 m.
pub const DEFAULT_RAMP: &str = "-11000:24507e,-200:8cb4d8,0:bcd8ec,\
	0.01:a8c896,300:cad6a2,800:e4dcae,1500:d6bf98,2500:bea58a,4000:e4e0dc,6000:ffffff";

/// Every name `ramp=` accepts, with the stops it stands for.
///
/// One table, read both by [`ColorRamp::try_from`] and by [`named_ramps`], so
/// the names an editor offers and the names that parse cannot differ. Each is
/// muted like `default`, so that a hillshade on top of it stays legible.
const NAMED_RAMPS: [(&str, &str); 4] = [
	("default", DEFAULT_RAMP),
	// Land only, for mountains: valley green, meadows, the treeline in brown,
	// rock grey, and snow from about 3800 m. Below sea level it holds the
	// valley green rather than turning blue.
	(
		"alpine",
		"0:a9c39a,500:c6d4a4,1000:dcd9a8,1500:cdbb8f,2000:b7a184,2500:a99c93,3000:cfcbc7,3800:f4f3f1,4500:ffffff",
	),
	// Sea only, light at the coast to dark in the deep sea, and transparent on
	// land, to stack under a ramp for the land. Sea level counts as sea, as in
	// `default`, for DEMs that store the sea as exactly 0 m.
	(
		"bathymetry",
		"-11000:0b2545,-6000:13315c,-4000:1d4e89,-2000:3a74b0,-500:6fa3d4,-200:9cc3e6,0:cfe3f3,0.01:cfe3f300",
	),
	// Black in the deep sea, dark grey at sea level, white from 4000 m.
	("grayscale", "-11000:000000,0:333333,4000:ffffff"),
];

/// Every name `ramp=` accepts in `dem_colorize` and `dem_hillshade`, with the
/// stops it stands for, `default` first.
///
/// For an editor offering the names as presets: choosing one writes the name,
/// and the stops show what it looks like and are where editing it starts.
#[must_use]
pub fn named_ramps() -> &'static [(&'static str, &'static str)] {
	&NAMED_RAMPS
}

/// The ramp `dem_slope`'s `ramp=default` stands for, in degrees: matplotlib's
/// `magma`, a heat gradient from black on flat ground over purple, pink and
/// peach to cream at 90°. Its nine stops lie at `90° × (i / 8)²`, rounded to a
/// tenth, so the colour follows the square root of the slope: gentle slopes,
/// the most common, get more of the ramp, and cliffs still differ from steep
/// meadows. Slopes in the Alps reach well past 45° at zoom 12.
pub const DEFAULT_SLOPE_RAMP: &str =
	"0:000004,1.4:1c1044,5.6:4f127b,12.7:812581,22.5:b5367a,35.2:e55064,50.6:fb8761,68.9:fec287,90:fcfdbf";

/// Every name `dem_slope`'s `ramp=` accepts, with the stops it stands for in
/// degrees. Read both by [`SlopeRamp::try_from`] and by [`named_slope_ramps`].
const NAMED_SLOPE_RAMPS: [(&str, &str); 1] = [("default", DEFAULT_SLOPE_RAMP)];

/// Every name `ramp=` accepts in `dem_slope`, with the stops it stands for in
/// degrees, `default` first.
///
/// For an editor offering the names as presets, like [`named_ramps`]. A named
/// ramp colours a slope the same whatever `unit` says, so its stops are always
/// in degrees.
#[must_use]
pub fn named_slope_ramps() -> &'static [(&'static str, &'static str)] {
	&NAMED_SLOPE_RAMPS
}

/// What the values of a ramp's stops are, for its error messages.
struct Quantity {
	/// As a stop names it: `elevation` in `elevation:colour`.
	name: &'static str,
	/// What a stop starts with, such as `an elevation in meters`.
	value: &'static str,
}

const ELEVATION: Quantity = Quantity {
	name: "elevation",
	value: "an elevation in meters",
};

const SLOPE: Quantity = Quantity {
	name: "slope",
	value: "a slope",
};

/// The stops of a ramp, ascending by value, at least one.
///
/// Between two stops the colour is interpolated linearly, and outside the
/// ramp it is the colour of the nearest end, as in MapLibre's `color-relief`
/// layer. MapLibre interpolates premultiplied colours, which keeps a fade to
/// a transparent stop from taking on that stop's hidden colour; so does this.
#[derive(Clone, Debug, PartialEq)]
struct Stops(Vec<Stop>);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Stop {
	value: f64,
	/// Premultiplied RGBA in 0..=1.
	color: [f64; 4],
}

impl Stops {
	/// Parses `value:colour,…`, judging each stop as a value of `quantity`.
	fn parse(text: &str, quantity: &Quantity) -> Result<Stops> {
		let Quantity { name, value: what } = quantity;
		let mut stops: Vec<Stop> = Vec::new();
		for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
			let (value, color) = part
				.split_once(':')
				.ok_or_else(|| anyhow!("stop '{part}' is not written as '{name}:colour'"))?;
			let value: f64 = value
				.trim()
				.parse()
				.map_err(|_| anyhow!("stop '{part}' does not start with {what}"))?;
			ensure!(value.is_finite(), "stop '{part}' needs a finite {name}");
			let color = HexColor::try_from(color.trim()).map_err(|e| anyhow!("stop '{part}': {e}"))?;
			if let Some(previous) = stops.last() {
				ensure!(
					value > previous.value,
					"the stops must ascend by {name}, but {value} follows {}",
					previous.value
				);
			}
			let channels = color.channels();
			let [r, g, b] = [0, 1, 2].map(|i| f64::from(channels[i]) / 255.0);
			let a = channels.get(3).map_or(1.0, |&a| f64::from(a) / 255.0);
			stops.push(Stop {
				value,
				color: [r * a, g * a, b * a, a],
			});
		}
		if stops.is_empty() {
			bail!("a colour ramp needs at least one '{name}:colour' stop");
		}
		Ok(Stops(stops))
	}

	fn is_opaque(&self) -> bool {
		self.0.iter().all(|stop| stop.color[3] >= 1.0)
	}

	fn premultiplied_at(&self, value: f64) -> [f64; 4] {
		let stops = &self.0;
		let after = stops.partition_point(|stop| stop.value <= value);
		match (after.checked_sub(1).map(|i| &stops[i]), stops.get(after)) {
			(Some(below), Some(above)) => {
				let t = (value - below.value) / (above.value - below.value);
				[0, 1, 2, 3].map(|k| below.color[k] + (above.color[k] - below.color[k]) * t)
			}
			(Some(end), None) | (None, Some(end)) => end.color,
			(None, None) => unreachable!("a ramp has at least one stop"),
		}
	}
}

/// Colours for elevations, as a list of `elevation:colour` stops, or the name
/// of one of the [`named_ramps`].
///
/// Carries the format of `ramp=` in its type, so that a bad stop is judged
/// where a value is decoded, including by `check` (#257).
///
/// Between two stops the colour is interpolated linearly, and outside the
/// ramp it is the colour of the nearest end, as in MapLibre's `color-relief`
/// layer. MapLibre interpolates premultiplied colours, which keeps a fade to
/// a transparent stop from taking on that stop's hidden colour; so does this.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorRamp {
	/// Ascending by elevation in meters.
	stops: Stops,
}

impl ColorRamp {
	/// Whether every colour the ramp gives is opaque. Since the ends hold
	/// outside it, that is whether every stop is.
	#[must_use]
	pub fn is_opaque(&self) -> bool {
		self.stops.is_opaque()
	}

	/// The colour for `meters`, as straight RGBA8.
	#[must_use]
	pub fn color_at(&self, meters: f64) -> [u8; 4] {
		unpremultiply(self.premultiplied_at(meters))
	}

	/// The colour for `meters`, as premultiplied RGBA in 0..=1, for drawing
	/// something over it before it is rounded to 8 bits.
	#[must_use]
	pub fn premultiplied_at(&self, meters: f64) -> [f64; 4] {
		self.stops.premultiplied_at(meters)
	}
}

impl TryFrom<&str> for ColorRamp {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		let text = NAMED_RAMPS
			.iter()
			.find(|(name, _)| *name == text.trim())
			.map_or(text, |(_, stops)| stops);
		Ok(ColorRamp {
			stops: Stops::parse(text, &ELEVATION)?,
		})
	}
}

/// How steep a slope is, as `dem_slope` reads the stops of its ramp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlopeUnit {
	/// The angle to the horizontal, from 0 to 90.
	Degree,
	/// The rise per run, times 100: 100 is 45°, and a cliff is unbounded.
	Percent,
}

impl SlopeUnit {
	/// The accepted VPL spellings, in the order they should be listed.
	///
	/// The single source of truth for what `unit=` accepts, rendered by
	/// `VPLDecode` into the reference and the TypeScript bindings. Kept in
	/// step with [`TryFrom<&str>`] by a test.
	#[must_use]
	pub fn variants() -> &'static [&'static str] {
		&["degree", "percent"]
	}
}

impl TryFrom<&str> for SlopeUnit {
	type Error = anyhow::Error;

	fn try_from(value: &str) -> Result<Self> {
		match value {
			"degree" => Ok(SlopeUnit::Degree),
			"percent" => Ok(SlopeUnit::Percent),
			other => bail!(
				"Unknown slope unit '{other}'; expected one of {}",
				SlopeUnit::variants().join(", ")
			),
		}
	}
}

/// Colours for slopes, as a list of `slope:colour` stops, or the name of one
/// of the [`named_slope_ramps`].
///
/// Stops that are written out are in the unit `dem_slope` is given; a named
/// ramp's are in degrees whatever that unit is, so that a name always gives
/// the same picture. Interpolated like a [`ColorRamp`].
#[derive(Clone, Debug, PartialEq)]
pub struct SlopeRamp {
	stops: Stops,
	/// Whether the stops are in degrees whatever the unit, as a named ramp's are.
	in_degrees: bool,
}

impl SlopeRamp {
	/// Whether every colour the ramp gives is opaque.
	#[must_use]
	pub fn is_opaque(&self) -> bool {
		self.stops.is_opaque()
	}

	/// The colour for a slope whose gradient, rise per run, is `gradient`,
	/// with written-out stops read in `unit`, as straight RGBA8.
	#[must_use]
	pub fn color_at(&self, gradient: f64, unit: SlopeUnit) -> [u8; 4] {
		let unit = if self.in_degrees { SlopeUnit::Degree } else { unit };
		let value = match unit {
			SlopeUnit::Degree => gradient.atan().to_degrees(),
			SlopeUnit::Percent => gradient * 100.0,
		};
		unpremultiply(self.stops.premultiplied_at(value))
	}
}

impl TryFrom<&str> for SlopeRamp {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		let named = NAMED_SLOPE_RAMPS.iter().find(|(name, _)| *name == text.trim());
		Ok(SlopeRamp {
			stops: Stops::parse(named.map_or(text, |(_, stops)| stops), &SLOPE)?,
			in_degrees: named.is_some(),
		})
	}
}

/// A premultiplied colour in 0..=1 as straight RGBA8.
fn unpremultiply([r, g, b, a]: [f64; 4]) -> [u8; 4] {
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 0..=255"
	)]
	let byte = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
	if a <= 0.0 {
		return [0, 0, 0, 0];
	}
	[byte(r / a), byte(g / a), byte(b / a), byte(a)]
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ramp(text: &str) -> ColorRamp {
		ColorRamp::try_from(text).unwrap()
	}

	#[test]
	fn interpolates_between_stops_and_holds_the_ends_outside() {
		let ramp = ramp("0:000000, 100:FF8000");
		assert_eq!(ramp.color_at(-50.0), [0, 0, 0, 255]);
		assert_eq!(ramp.color_at(0.0), [0, 0, 0, 255]);
		assert_eq!(ramp.color_at(50.0), [128, 64, 0, 255]);
		assert_eq!(ramp.color_at(100.0), [255, 128, 0, 255]);
		assert_eq!(ramp.color_at(9000.0), [255, 128, 0, 255]);
	}

	#[test]
	fn a_single_stop_colours_everything() {
		let ramp = ramp("0:123456");
		assert_eq!(ramp.color_at(-1e4), [0x12, 0x34, 0x56, 255]);
		assert_eq!(ramp.color_at(1e4), [0x12, 0x34, 0x56, 255]);
	}

	/// Halfway from transparent red to opaque blue is half-transparent blue,
	/// not purple: the red of a stop nobody sees does not bleed in.
	#[test]
	fn colours_are_interpolated_premultiplied() {
		let ramp = ramp("0:FF000000,100:0000FF");
		assert_eq!(ramp.color_at(50.0), [0, 0, 255, 128]);
		assert_eq!(ramp.color_at(-1.0), [0, 0, 0, 0]);
	}

	#[test]
	fn opacity_is_judged_by_value_not_by_spelling() {
		assert!(ramp("0:000000,1:FFFFFF").is_opaque());
		assert!(ramp("0:000000FF,1:#FFF").is_opaque());
		assert!(!ramp("0:000000,1:FFFFFFFE").is_opaque());
	}

	#[test]
	fn the_spellings_hex_colours_have_are_accepted() {
		assert_eq!(ramp("-10.5:#F00, 20:00FF00").color_at(-10.5), [255, 0, 0, 255]);
		assert_eq!(ramp(" 0 : 0000FF80 ,").color_at(0.0), [0, 0, 255, 128]);
	}

	#[test]
	fn default_stands_for_the_default_ramp() {
		assert_eq!(ramp("default"), ramp(DEFAULT_RAMP));
		assert!(ramp("default").is_opaque());
	}

	/// What an editor offers is what parses: each name gives the ramp its listed
	/// stops give.
	#[test]
	fn every_name_parses_to_the_ramp_of_its_stops() {
		let names: Vec<&str> = named_ramps().iter().map(|(name, _)| *name).collect();
		assert_eq!(names.first(), Some(&"default"));
		let mut unique = names.clone();
		unique.sort_unstable();
		unique.dedup();
		assert_eq!(unique.len(), names.len(), "a name is listed twice: {names:?}");

		for (name, stops) in named_ramps() {
			assert_eq!(ramp(name), ramp(stops), "{name}");
		}
	}

	#[test]
	fn bathymetry_leaves_the_land_transparent() {
		let bathymetry = ramp("bathymetry");
		assert_eq!(bathymetry.color_at(0.0)[3], 255, "sea level is sea");
		assert_eq!(bathymetry.color_at(100.0)[3], 0);
		assert!(!bathymetry.is_opaque());
		assert!(ramp("alpine").is_opaque());
		assert!(ramp("grayscale").is_opaque());
	}

	#[test]
	fn bad_ramps_are_refused_with_a_reason() {
		for (text, reason) in [
			("Default", "elevation:colour"),
			("", "at least one"),
			(" , ", "at least one"),
			("100", "elevation:colour"),
			("high:FFFFFF", "elevation in meters"),
			("NaN:FFFFFF", "finite"),
			("0:red", "hex digit"),
			("100:000000,0:FFFFFF", "ascend"),
			("0:000000,0:FFFFFF", "ascend"),
		] {
			let error = ColorRamp::try_from(text).unwrap_err().to_string();
			assert!(error.contains(reason), "{text:?}: {error}");
		}
	}

	fn slope_ramp(text: &str) -> SlopeRamp {
		SlopeRamp::try_from(text).unwrap()
	}

	/// The gradient of a slope of `degrees`.
	fn gradient(degrees: f64) -> f64 {
		degrees.to_radians().tan()
	}

	#[test]
	fn written_stops_are_read_in_the_unit_given() {
		let ramp = slope_ramp("0:000000,100:FF0000");
		// 45° is 100 %, the top of the ramp in percent but not in degrees.
		assert_eq!(ramp.color_at(1.0, SlopeUnit::Percent), [255, 0, 0, 255]);
		assert_eq!(ramp.color_at(1.0, SlopeUnit::Degree), [115, 0, 0, 255]);
		assert_eq!(ramp.color_at(0.0, SlopeUnit::Degree), [0, 0, 0, 255]);
	}

	/// A name gives the same colours whatever the unit, so its stops can be
	/// listed once, in degrees.
	#[test]
	fn a_named_ramp_is_in_degrees_whatever_the_unit() {
		let ramp = slope_ramp("default");
		for degrees in [0.0, 10.0, 22.5, 37.0, 60.0] {
			let g = gradient(degrees);
			assert_eq!(
				ramp.color_at(g, SlopeUnit::Degree),
				ramp.color_at(g, SlopeUnit::Percent)
			);
		}
	}

	/// `magma` from flat ground to 90°, its stops placed along a square root.
	#[test]
	fn the_default_slope_ramp_is_magma() {
		let ramp = slope_ramp("default");
		assert_eq!(ramp, slope_ramp(DEFAULT_SLOPE_RAMP).with_degrees());
		assert!(ramp.is_opaque());
		for (degrees, color) in [
			(0.0, [0x00, 0x00, 0x04]),
			(5.6, [0x4f, 0x12, 0x7b]),
			(22.5, [0xb5, 0x36, 0x7a]),
			(50.6, [0xfb, 0x87, 0x61]),
			(90.0, [0xfc, 0xfd, 0xbf]),
		] {
			let [r, g, b, _] = ramp.color_at(gradient(degrees), SlopeUnit::Degree);
			assert_eq!([r, g, b], color, "{degrees}°");
		}
	}

	#[test]
	fn every_slope_name_parses_to_the_ramp_of_its_stops() {
		assert_eq!(named_slope_ramps().first().map(|(name, _)| *name), Some("default"));
		for (name, stops) in named_slope_ramps() {
			assert_eq!(slope_ramp(name), slope_ramp(stops).with_degrees(), "{name}");
		}
	}

	#[test]
	fn bad_slope_ramps_are_refused_with_a_reason() {
		for (text, reason) in [
			("alpine", "slope:colour"),
			("", "at least one 'slope:colour'"),
			("steep:FFFFFF", "start with a slope"),
			("inf:FFFFFF", "finite slope"),
			("30:000000,10:FFFFFF", "ascend by slope"),
		] {
			let error = SlopeRamp::try_from(text).unwrap_err().to_string();
			assert!(error.contains(reason), "{text:?}: {error}");
		}
	}

	#[test]
	fn slope_unit_variants_match_try_from() {
		for variant in SlopeUnit::variants() {
			assert!(SlopeUnit::try_from(*variant).is_ok(), "{variant}");
		}
		assert!(SlopeUnit::try_from("degrees").is_err());
	}

	impl SlopeRamp {
		/// This ramp with its stops in degrees, as a name's are.
		fn with_degrees(self) -> SlopeRamp {
			SlopeRamp {
				in_degrees: true,
				..self
			}
		}
	}
}
