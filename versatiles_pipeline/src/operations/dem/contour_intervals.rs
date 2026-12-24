//! The heights `dem_contour` draws lines at, per zoom level.

use anyhow::{Context, Result, anyhow, bail, ensure};
use versatiles_core::MAX_ZOOM_LEVEL;

/// The intervals `dem_contour` uses when it is given none, in meters.
///
/// Chosen so that the lines stay legible where the ground is steep: on
/// Mapterhorn's 512 px tiles up to zoom 12, they lie on average at least 9 px
/// apart in the Alps and 5 px in the Himalaya. From there on, each step follows
/// from a tile showing half the ground of the one above it.
pub const DEFAULT_INTERVALS: &str = "4:1000/1000,9:500/1000,10:200/1000,12:100/500,13:50/250,14:20/100,15:10/50";

/// The vertical distances between contour lines per zoom level, such as
/// `9:500/1000,12:100/500`.
///
/// Each entry holds from its zoom level up to that of the next. The first
/// interval of an entry says where lines are drawn. The ones after it single
/// out some of these lines: a line's level is the index of the last interval
/// that divides its height, as in maplibre-contour.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContourIntervals(Vec<Entry>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
	/// The lowest zoom level the intervals are for.
	zoom: u8,
	/// At least one, each a multiple of the first.
	intervals: Vec<u32>,
}

impl ContourIntervals {
	/// The intervals at a zoom level, at least one, or `None` below the first
	/// level that has any.
	#[must_use]
	pub fn at(&self, zoom: u8) -> Option<&[u32]> {
		let entry = self.0.iter().rev().find(|entry| entry.zoom <= zoom)?;
		Some(&entry.intervals)
	}

	/// The lowest zoom level with intervals. All levels above have some, too.
	#[must_use]
	pub fn level_min(&self) -> u8 {
		self.0.first().map_or(0, |entry| entry.zoom)
	}

	/// Whether lines are at most major or minor, which is to say that no zoom
	/// level has more than two intervals.
	#[must_use]
	pub fn only_major_and_minor(&self) -> bool {
		self.0.iter().all(|entry| entry.intervals.len() <= 2)
	}
}

impl TryFrom<&str> for ContourIntervals {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		let mut entries: Vec<Entry> = Vec::new();
		for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
			// One message rather than a chain: an editor shows only the first.
			let entry = parse_entry(part, entries.is_empty()).map_err(|e| anyhow!("contour intervals '{part}': {e:#}"))?;
			if let Some(previous) = entries.last() {
				ensure!(
					entry.zoom > previous.zoom,
					"the zoom levels must ascend, but {} follows {}",
					entry.zoom,
					previous.zoom
				);
			}
			entries.push(entry);
		}
		ensure!(
			!entries.is_empty(),
			"contour intervals need at least one entry, such as '12:100/500'"
		);
		Ok(ContourIntervals(entries))
	}
}

/// Parses `zoom:minor/major`. The first entry may leave out its zoom level,
/// which then is 0.
fn parse_entry(text: &str, first: bool) -> Result<Entry> {
	let (zoom, intervals) = match text.split_once(':') {
		Some((zoom, intervals)) => {
			let zoom = zoom.trim();
			let zoom = zoom
				.parse()
				.ok()
				.filter(|zoom| *zoom <= MAX_ZOOM_LEVEL)
				.with_context(|| format!("'{zoom}' is not a zoom level between 0 and {MAX_ZOOM_LEVEL}"))?;
			(zoom, intervals)
		}
		None if first => (0, text),
		None => bail!("it needs a zoom level, as in '12:{text}'"),
	};
	ensure!(
		!intervals.contains(':'),
		"several intervals are separated by '/', as in '12:100/500'"
	);

	let intervals = intervals
		.split('/')
		.map(|interval| {
			let interval = interval.trim();
			interval
				.parse()
				.ok()
				.filter(|interval| *interval > 0)
				.with_context(|| format!("'{interval}' is not a whole number above 0"))
		})
		.collect::<Result<Vec<u32>>>()?;
	let minor = intervals[0];
	if let Some(major) = intervals.iter().find(|interval| !interval.is_multiple_of(minor)) {
		bail!("{major} is not a multiple of {minor}, so some of its lines would never be drawn");
	}
	ensure!(
		intervals.is_sorted(),
		"the intervals must go from the smallest to the largest"
	);
	Ok(Entry { zoom, intervals })
}

/// The unit of the heights `dem_contour` draws lines at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeightUnit {
	/// What a DEM stores.
	Meters,
	/// International feet, of 0.3048 m.
	Feet,
}

impl HeightUnit {
	/// The accepted VPL spellings, in the order they should be listed.
	///
	/// The single source of truth for what `unit=` accepts, rendered by
	/// `VPLDecode` into the reference and the TypeScript bindings. Kept in step
	/// with [`TryFrom<&str>`] by a test.
	#[must_use]
	pub fn variants() -> &'static [&'static str] {
		&["meters", "feet"]
	}

	/// How many of the unit a meter is.
	#[must_use]
	pub fn per_meter(self) -> f64 {
		match self {
			HeightUnit::Meters => 1.0,
			HeightUnit::Feet => 1.0 / 0.3048,
		}
	}
}

impl TryFrom<&str> for HeightUnit {
	type Error = anyhow::Error;

	fn try_from(value: &str) -> Result<Self> {
		match value {
			"meters" => Ok(HeightUnit::Meters),
			"feet" => Ok(HeightUnit::Feet),
			other => bail!(
				"Unknown height unit '{other}'; expected one of {}",
				HeightUnit::variants().join(", ")
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use rstest::rstest;

	use super::*;

	fn intervals(text: &str) -> ContourIntervals {
		ContourIntervals::try_from(text).unwrap()
	}

	#[test]
	fn an_entry_holds_up_to_the_next_one() {
		let intervals = intervals("4:1000/1000, 9:500/1000 ,12: 100 / 500");
		assert_eq!(intervals.level_min(), 4);
		assert_eq!(intervals.at(3), None);
		assert_eq!(intervals.at(4), Some(&[1000, 1000][..]));
		assert_eq!(intervals.at(8), Some(&[1000, 1000][..]));
		assert_eq!(intervals.at(9), Some(&[500, 1000][..]));
		assert_eq!(intervals.at(11), Some(&[500, 1000][..]));
		assert_eq!(intervals.at(12), Some(&[100, 500][..]));
		assert_eq!(intervals.at(30), Some(&[100, 500][..]));
	}

	/// One interval, or three and more, are as good as two.
	#[rstest]
	#[case("100", 0, &[100])]
	#[case("100/500", 0, &[100, 500])]
	#[case("100/500,14:20", 0, &[100, 500])]
	#[case("12:10/50/100", 12, &[10, 50, 100])]
	fn other_numbers_of_intervals(#[case] text: &str, #[case] zoom: u8, #[case] expected: &[u32]) {
		let intervals = intervals(text);
		assert_eq!(intervals.level_min(), zoom);
		assert_eq!(intervals.at(zoom), Some(expected));
	}

	#[test]
	fn the_default_has_major_lines_at_every_zoom_from_4() {
		let intervals = intervals(DEFAULT_INTERVALS);
		assert_eq!(intervals.level_min(), 4);
		for zoom in 4..=MAX_ZOOM_LEVEL {
			assert_eq!(intervals.at(zoom).unwrap().len(), 2, "at zoom {zoom}");
		}
	}

	#[rstest]
	#[case("", "at least one entry")]
	#[case(" , ", "at least one entry")]
	#[case("12:", "'' is not a whole number above 0")]
	#[case("12:0", "'0' is not a whole number above 0")]
	#[case("12:100/", "'' is not a whole number above 0")]
	#[case("12:0.5", "'0.5' is not a whole number above 0")]
	#[case("12:-100", "'-100' is not a whole number above 0")]
	#[case("31:100", "'31' is not a zoom level between 0 and 30")]
	#[case("z12:100", "'z12' is not a zoom level")]
	#[case("12:100:500", "separated by '/'")]
	#[case("12:100/250", "250 is not a multiple of 100")]
	#[case("12:100/1000/500", "from the smallest to the largest")]
	#[case("12:100,200", "needs a zoom level, as in '12:200'")]
	#[case("12:100,9:500", "must ascend, but 9 follows 12")]
	#[case("12:100,12:50", "must ascend, but 12 follows 12")]
	fn bad_intervals_are_refused_with_a_reason(#[case] text: &str, #[case] reason: &str) {
		let error = ContourIntervals::try_from(text).unwrap_err().to_string();
		assert!(error.contains(reason), "'{error}' should contain '{reason}'");
	}

	#[test]
	fn height_unit_variants_match_try_from() {
		for variant in HeightUnit::variants() {
			assert!(
				HeightUnit::try_from(*variant).is_ok(),
				"variant {variant:?} does not parse"
			);
		}
		assert!(HeightUnit::try_from("yards").is_err());
	}
}
