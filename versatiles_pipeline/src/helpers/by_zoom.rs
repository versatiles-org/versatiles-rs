//! Values that depend on the zoom level, in the notation of `quality=`.
//!
//! `quality="70,14:50,15:20"` in `raster_format` was the first parameter to
//! take one. The notation is parsed here, so that every parameter taking it
//! reads it the same way, and [`ByZoom`] carries it for any kind of value.

use anyhow::{Result, ensure};
use versatiles_core::{Bounds, NumberBounds};

/// How many zoom levels a per-zoom list holds: 0 to 31.
pub const LEVELS: usize = 32;

/// Parses a per-zoom list such as `70,14:50,15:20` into one entry per level.
///
/// Each `zoom:value` applies from that zoom level upwards, until a later entry
/// takes over. A value without a zoom applies from the zoom after the previous
/// one, which for the first value is zoom 0, so a plain number applies to every
/// level. Levels below the first value stay `None`.
///
/// # Errors
/// Errors if a zoom level is not a number from 0 to 31, or `parse_value`
/// refuses a value.
pub fn parse_by_zoom<T: Copy>(text: &str, parse_value: impl Fn(&str) -> Result<T>) -> Result<[Option<T>; LEVELS]> {
	let mut result: [Option<T>; LEVELS] = [None; LEVELS];
	let mut zoom: i32 = -1;
	for part in text.split(',') {
		let mut part = part.trim();
		zoom += 1;
		if part.is_empty() {
			continue;
		}
		if let Some(idx) = part.find(':') {
			zoom = part[0..idx].trim().parse()?;
			ensure!(
				(0..=31).contains(&zoom),
				"zoom level must be between 0 and 31, but is {zoom}"
			);
			part = &part[(idx + 1)..];
		}
		let value = parse_value(part.trim())?;
		for z in zoom..32 {
			result[usize::try_from(z).expect("zoom in 0..32 fits in usize")] = Some(value);
		}
	}
	Ok(result)
}

/// A value a [`ByZoom`] can hold, parsed from the text of one entry.
pub trait ZoomValue: Copy {
	/// Parses one value, such as the `1500` of `8:1500`.
	///
	/// # Errors
	/// Errors if the text is not a value of this type.
	fn parse_zoom_value(text: &str) -> Result<Self>;
}

impl ZoomValue for f64 {
	fn parse_zoom_value(text: &str) -> Result<Self> {
		let value: f64 = text.parse().map_err(|_| anyhow::anyhow!("'{text}' is not a number"))?;
		ensure!(value.is_finite(), "'{text}' is not a finite number");
		Ok(value)
	}
}

/// A value per zoom level, written as one number for all of them or as a list
/// in the notation of `quality=`, such as `0:-2446,8:1500,11:4000`.
///
/// Levels below the first value have none, and the parameter's default
/// applies there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ByZoom<T>([Option<T>; LEVELS]);

impl<T: ZoomValue> ByZoom<T> {
	/// The value at `zoom`, or `None` below the first level that has one.
	#[must_use]
	pub fn at(&self, zoom: u8) -> Option<T> {
		self.0.get(usize::from(zoom)).copied().flatten()
	}
}

impl<T: ZoomValue> TryFrom<&str> for ByZoom<T> {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		ensure!(
			!text.trim().is_empty(),
			"it needs a value, such as '500' or '0:500,8:1500'"
		);
		parse_by_zoom(text, T::parse_zoom_value).map(Self)
	}
}

/// A distance per zoom level, as `raster_mask` takes `buffer` and `blur`, in
/// whichever unit its `unit` says.
pub type DistanceByZoom = ByZoom<f64>;

impl DistanceByZoom {
	/// The range of each value, for a form to offer: any number.
	#[must_use]
	pub fn bounds() -> Bounds {
		<f64 as NumberBounds>::BOUNDS
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn meters(text: &str) -> DistanceByZoom {
		DistanceByZoom::try_from(text).unwrap()
	}

	#[test]
	fn a_plain_number_applies_to_every_level() {
		let value = meters("-500");
		assert_eq!(value.at(0), Some(-500.0));
		assert_eq!(value.at(30), Some(-500.0));
	}

	#[test]
	fn each_entry_applies_from_its_zoom_upwards() {
		let value = meters("0:-2446,8:1500,11:4000");
		assert_eq!(value.at(0), Some(-2446.0));
		assert_eq!(value.at(7), Some(-2446.0));
		assert_eq!(value.at(8), Some(1500.0));
		assert_eq!(value.at(10), Some(1500.0));
		assert_eq!(value.at(11), Some(4000.0));
		assert_eq!(value.at(30), Some(4000.0));
	}

	#[test]
	fn levels_below_the_first_entry_have_no_value() {
		let value = meters("8:1500");
		assert_eq!(value.at(7), None);
		assert_eq!(value.at(8), Some(1500.0));
	}

	/// As in `quality=`: `"70,50"` is 70 at zoom 0 and 50 from zoom 1 on.
	#[test]
	fn a_value_without_a_zoom_follows_the_previous_one() {
		let value = meters("100,200");
		assert_eq!(value.at(0), Some(100.0));
		assert_eq!(value.at(1), Some(200.0));
		assert_eq!(value.at(9), Some(200.0));
	}

	#[test]
	fn decimals_and_spaces_are_accepted() {
		let value = meters(" 0: 0.5 , 4 :-1.25 ");
		assert_eq!(value.at(0), Some(0.5));
		assert_eq!(value.at(4), Some(-1.25));
	}

	#[test]
	fn bad_lists_are_refused() {
		for text in ["", "abc", "0:abc", "32:5", "x:5", "NaN", "0:inf"] {
			assert!(DistanceByZoom::try_from(text).is_err(), "{text:?}");
		}
	}

	#[test]
	fn a_level_beyond_the_list_has_none() {
		assert_eq!(meters("5").at(40), None);
	}
}
