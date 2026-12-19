//! The unit `raster_mask` takes `buffer` and `blur` in.

use anyhow::{Result, bail};

/// The unit of `buffer` and `blur`: a distance on the ground, or pixels of
/// the tiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaskUnit {
	/// Meters on the ground.
	#[default]
	Meters,
	/// Kilometers on the ground.
	Kilometers,
	/// International miles on the ground, of 1609.344 m.
	Miles,
	/// Pixels of the tiles, the same at every latitude and zoom level.
	Pixels,
}

impl MaskUnit {
	/// The accepted VPL spellings, in the order they should be listed.
	///
	/// The single source of truth for what `unit=` accepts, rendered by
	/// `VPLDecode` into the reference and the TypeScript bindings. Kept in step
	/// with [`TryFrom<&str>`] by a test.
	#[must_use]
	pub fn variants() -> &'static [&'static str] {
		&["meters", "km", "miles", "px"]
	}

	/// How many meters on the ground one of the unit is, or `None` for pixels,
	/// whose size depends on the zoom level.
	#[must_use]
	pub fn meters(self) -> Option<f64> {
		match self {
			MaskUnit::Meters => Some(1.0),
			MaskUnit::Kilometers => Some(1000.0),
			MaskUnit::Miles => Some(1609.344),
			MaskUnit::Pixels => None,
		}
	}
}

impl TryFrom<&str> for MaskUnit {
	type Error = anyhow::Error;

	fn try_from(value: &str) -> Result<Self> {
		match value {
			"meters" => Ok(MaskUnit::Meters),
			"km" => Ok(MaskUnit::Kilometers),
			"miles" => Ok(MaskUnit::Miles),
			"px" => Ok(MaskUnit::Pixels),
			other => bail!(
				"Unknown unit '{other}'; expected one of {}",
				MaskUnit::variants().join(", ")
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn variants_match_try_from() {
		for name in MaskUnit::variants() {
			assert!(MaskUnit::try_from(*name).is_ok(), "{name}");
		}
		assert!(MaskUnit::try_from("feet").is_err());
	}

	#[test]
	fn units_on_the_ground_know_their_meters() {
		assert_eq!(MaskUnit::default(), MaskUnit::Meters);
		assert_eq!(MaskUnit::Kilometers.meters(), Some(1000.0));
		assert_eq!(MaskUnit::Miles.meters(), Some(1609.344));
		assert_eq!(MaskUnit::Pixels.meters(), None);
	}
}
