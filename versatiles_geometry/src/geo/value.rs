//! Typed property values for GeoJSON-like features.
//!
//! This module defines [`GeoValue`], a small, ordered sum type used for feature
//! properties in the `versatiles_geometry` crate. It supports construction from
//! primitive Rust types, lexicographic/total ordering for deterministic output,
//! parsing from strings, hashing/equality, and conversion to the crate’s `JsonValue`.

use std::{
	cmp::Ordering,
	fmt::{Debug, Display},
	hash::Hash,
	sync::LazyLock,
};

use anyhow::{Result, bail};
use regex::Regex;
use versatiles_core::json::JsonValue;

/// A compact, typed representation of a property value used in GeoJSON-like features.
///
/// Variants cover the common scalar JSON types plus separate `Float`/`Double` and
/// signed/unsigned integer distinctions. `Ord` and `Hash` are implemented to allow
/// use as map values with deterministic orderings.
#[derive(Clone, PartialEq)]
pub enum GeoValue {
	/// Boolean value.
	Bool(bool),
	/// 64-bit floating-point number.
	Double(f64),
	/// 32-bit floating-point number.
	Float(f32),
	/// 64-bit signed integer.
	Int(i64),
	/// JSON null.
	Null,
	/// UTF‑8 string.
	String(String),
	/// 64-bit unsigned integer.
	UInt(u64),
}

/// Formats the value as `Variant(inner)` to mirror the enum structure for developers.
impl Debug for GeoValue {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::String(v) => f.debug_tuple("String").field(v).finish(),
			Self::Float(v) => f.debug_tuple("Float").field(v).finish(),
			Self::Double(v) => f.debug_tuple("Double").field(v).finish(),
			Self::Int(v) => f.debug_tuple("Int").field(v).finish(),
			Self::UInt(v) => f.debug_tuple("UInt").field(v).finish(),
			Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
			Self::Null => f.debug_tuple("Null").finish(),
		}
	}
}

/// Converts a `&str` into `GeoValue::String`.
impl From<&str> for GeoValue {
	fn from(value: &str) -> Self {
		GeoValue::String(value.to_string())
	}
}

/// Converts a `&String` into `GeoValue::String`.
impl From<&String> for GeoValue {
	fn from(value: &String) -> Self {
		GeoValue::String(value.clone())
	}
}

/// Converts a `String` into `GeoValue::String`.
impl From<String> for GeoValue {
	fn from(value: String) -> Self {
		GeoValue::String(value)
	}
}

/// Converts a `u8` into `GeoValue::UInt`.
impl From<u8> for GeoValue {
	fn from(value: u8) -> Self {
		GeoValue::UInt(u64::from(value))
	}
}

/// Converts an `i32` into `GeoValue::Int` if negative, otherwise `GeoValue::UInt`.
impl From<i32> for GeoValue {
	fn from(value: i32) -> Self {
		if value < 0 {
			GeoValue::Int(i64::from(value))
		} else {
			GeoValue::UInt(u64::from(value.cast_unsigned()))
		}
	}
}

/// Converts a `u32` into `GeoValue::UInt`.
impl From<u32> for GeoValue {
	fn from(value: u32) -> Self {
		GeoValue::UInt(u64::from(value))
	}
}

/// Converts a `usize` into `GeoValue::UInt`.
impl From<usize> for GeoValue {
	fn from(value: usize) -> Self {
		GeoValue::UInt(value as u64)
	}
}

/// Converts an `i64` into `GeoValue::Int`.
impl From<i64> for GeoValue {
	fn from(value: i64) -> Self {
		GeoValue::Int(value)
	}
}

/// Converts a `u64` into `GeoValue::UInt`.
impl From<u64> for GeoValue {
	fn from(value: u64) -> Self {
		GeoValue::UInt(value)
	}
}

/// Converts an `f32` into `GeoValue::Float`.
impl From<f32> for GeoValue {
	fn from(value: f32) -> Self {
		GeoValue::Float(value)
	}
}

/// Converts an `f64` into `GeoValue::Double`.
impl From<f64> for GeoValue {
	fn from(value: f64) -> Self {
		GeoValue::Double(value)
	}
}

/// Converts a `bool` into `GeoValue::Bool`.
impl From<bool> for GeoValue {
	fn from(value: bool) -> Self {
		GeoValue::Bool(value)
	}
}

/// Equality is defined per-variant and value; see also `Ord` for cross-variant ordering.
impl Eq for GeoValue {}

/// Hashes both the variant tag and the inner value to ensure stable hashing across variants.
impl Hash for GeoValue {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		core::mem::discriminant(self).hash(state);
		match self {
			GeoValue::Bool(v) => v.hash(state),
			GeoValue::Double(v) => v.to_bits().hash(state),
			GeoValue::Float(v) => v.to_bits().hash(state),
			GeoValue::Int(v) => v.hash(state),
			GeoValue::Null => (),
			GeoValue::String(v) => v.hash(state),
			GeoValue::UInt(v) => v.hash(state),
		}
	}
}

/// Provides total ordering. Values are first compared within the same variant; otherwise
/// a fixed variant precedence is used (see `variant_order`).
impl PartialOrd for GeoValue {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// Total ordering used for deterministic sorting across mixed variants.
impl Ord for GeoValue {
	fn cmp(&self, other: &Self) -> Ordering {
		use GeoValue::{Bool, Double, Float, Int, String, UInt};
		match (self, other) {
			(String(a), String(b)) => a.cmp(b),
			(Float(a), Float(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
			(Double(a), Double(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
			(Int(a), Int(b)) => a.cmp(b),
			(UInt(a), UInt(b)) => a.cmp(b),
			(Bool(a), Bool(b)) => a.cmp(b),
			_ => self.variant_order().cmp(&other.variant_order()),
		}
	}
}

/// Displays the value as a plain string (e.g., numbers as decimals, booleans as `true`/`false`, `null`).
impl Display for GeoValue {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}",
			match self {
				GeoValue::Bool(v) => v.to_string(),
				GeoValue::Double(v) => v.to_string(),
				GeoValue::Float(v) => v.to_string(),
				GeoValue::Int(v) => v.to_string(),
				GeoValue::Null => "null".to_string(),
				GeoValue::String(v) => v.clone(),
				GeoValue::UInt(v) => v.to_string(),
			}
		)
	}
}

impl GeoValue {
	/// Internal: variant precedence used when ordering mixed types (`String` < `Float` < `Double` < `Int` < `UInt` < `Bool` < `Null`).
	fn variant_order(&self) -> u8 {
		match self {
			GeoValue::String(_) => 0,
			GeoValue::Float(_) => 1,
			GeoValue::Double(_) => 2,
			GeoValue::Int(_) => 3,
			GeoValue::UInt(_) => 4,
			GeoValue::Bool(_) => 5,
			GeoValue::Null => 6,
		}
	}

	/// Parses a string into a `GeoValue` by detecting booleans, integers, unsigned integers,
	/// and floating-point numbers; falls back to `String` (empty input yields empty string).
	///
	/// Numbers with leading zeros (except `0` itself or `0.x`) are treated as strings.
	/// Supports exponential notation (e.g., `1.5e10`, `1E-3`).
	#[must_use]
	pub fn parse_str(value: &str) -> Self {
		// Double: requires decimal point and/or exponent, no leading zeros
		// Format: -?[0|1-9...](.[digits])([eE][+-]?digits) where . or e/E is required
		static REG_DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
			Regex::new(r"^-?(?:0|[1-9]\d*)(?:(?:\.\d+)(?:[eE][+-]?\d+)?|[eE][+-]?\d+)$").expect("valid regex literal")
		});
		// Signed integer (negative): -[0|1-9...]
		static REG_INT: LazyLock<Regex> =
			LazyLock::new(|| Regex::new(r"^-(?:0|[1-9]\d*)$").expect("valid regex literal"));
		// Unsigned integer: 0 or [1-9...]
		static REG_UINT: LazyLock<Regex> =
			LazyLock::new(|| Regex::new(r"^(?:0|[1-9]\d*)$").expect("valid regex literal"));

		match value {
			"" => GeoValue::String(String::new()),
			"true" => GeoValue::Bool(true),
			"false" => GeoValue::Bool(false),
			_ => {
				// The regexes match the *shape* of a number, not its range. A CSV cell
				// holding a 20-digit id is ordinary data and does not fit `i64` or
				// `u64`, so parsing is fallible and falls back to `Double` — lossy
				// past 2^53, but a number stays a number, which is already what this
				// function does with `1e999`. It used to `expect` on the parse and
				// take the process down instead.
				fn as_double(value: &str) -> GeoValue {
					GeoValue::Double(value.parse::<f64>().unwrap_or(f64::NAN))
				}

				if REG_DOUBLE.is_match(value) {
					as_double(value)
				} else if REG_INT.is_match(value) {
					value.parse::<i64>().map_or_else(|_| as_double(value), GeoValue::Int)
				} else if REG_UINT.is_match(value) {
					value.parse::<u64>().map_or_else(|_| as_double(value), GeoValue::UInt)
				} else {
					GeoValue::String(value.to_string())
				}
			}
		}
	}

	/// Parses a string like [`parse_str`](Self::parse_str), with `decimal_separator`
	/// in place of `.` for numbers, as in a German CSV file.
	///
	/// With a separator other than `.`, a `.` may group thousands
	/// (`1.234.567,89`), but only in groups of three, so `1.5` is still 1.5. A
	/// cell that isn't a number after that, such as `Berlin, Mitte`, is parsed
	/// exactly as written.
	///
	/// # Examples
	/// ```
	/// use versatiles_geometry::geo::GeoValue;
	/// assert_eq!(GeoValue::parse_str_with_decimal_separator("1.234,56", ','), GeoValue::Double(1234.56));
	/// assert_eq!(GeoValue::parse_str_with_decimal_separator("a,b", ','), GeoValue::from("a,b"));
	/// ```
	#[must_use]
	pub fn parse_str_with_decimal_separator(value: &str, decimal_separator: char) -> Self {
		if decimal_separator == '.' {
			return Self::parse_str(value);
		}
		let ungrouped = strip_thousands_dots(value, decimal_separator);
		let converted = ungrouped.as_deref().unwrap_or(value).replace(decimal_separator, ".");
		match Self::parse_str(&converted) {
			number @ (GeoValue::Double(_) | GeoValue::Float(_) | GeoValue::Int(_) | GeoValue::UInt(_)) => number,
			_ => Self::parse_str(value),
		}
	}

	/// Returns the value as `u64` if it is `Int` (non-negative) or `UInt`; otherwise returns an error.
	pub fn as_u64(&self) -> Result<u64> {
		match self {
			GeoValue::Int(v) => Ok(u64::try_from(*v)?),
			GeoValue::UInt(v) => Ok(*v),
			_ => bail!("value is not an integer"),
		}
	}

	/// Converts the `GeoValue` to the crate’s `JsonValue` representation.
	/// Note: integer types are converted to `Number` (as `f64`) to match JSON semantics.
	#[must_use]
	pub fn to_json(&self) -> JsonValue {
		match self {
			GeoValue::Bool(v) => JsonValue::from(*v),
			GeoValue::Double(v) => JsonValue::from(*v),
			GeoValue::Float(v) => JsonValue::from(f64::from(*v)),
			GeoValue::Int(v) => JsonValue::from(*v as f64),
			GeoValue::Null => JsonValue::Null,
			GeoValue::String(v) => JsonValue::from(v.clone()),
			GeoValue::UInt(v) => JsonValue::from(*v as f64),
		}
	}
}

/// Removes the `.` thousands separators from a number written like `-1.234.567,89`.
///
/// Returns `None` unless `value` is grouped correctly: a first group of one to
/// three digits without a leading zero, then at least one `.` followed by
/// exactly three digits, then optionally `decimal_sep` and digits. So `1.5` and
/// `1.234.56` are not grouped numbers and stay as they are.
fn strip_thousands_dots(value: &str, decimal_sep: char) -> Option<String> {
	let (sign, unsigned) = match value.strip_prefix('-') {
		Some(rest) => ("-", rest),
		None => ("", value),
	};
	let (integer, fraction) = match unsigned.split_once(decimal_sep) {
		Some((integer, fraction)) => (integer, Some(fraction)),
		None => (unsigned, None),
	};

	let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
	let mut groups = integer.split('.');
	let first = groups.next()?;
	if !all_digits(first) || first.len() > 3 || first.starts_with('0') {
		return None;
	}
	let rest: Vec<&str> = groups.collect();
	if rest.is_empty() || !rest.iter().all(|group| group.len() == 3 && all_digits(group)) {
		return None;
	}
	if fraction.is_some_and(|fraction| !all_digits(fraction)) {
		return None;
	}

	let mut result = format!("{sign}{first}{}", rest.concat());
	if let Some(fraction) = fraction {
		result.push(decimal_sep);
		result.push_str(fraction);
	}
	Some(result)
}

#[cfg(test)]
mod tests {
	use rstest::rstest;

	use super::*;

	#[test]
	fn parse_str_with_decimal_comma_keeps_cells_that_are_not_numbers() {
		for text in ["Berlin, Mitte", "a,b", "1,2,3", "1.234.56", ",", "1,", "true,", "01,5"] {
			assert_eq!(
				GeoValue::parse_str_with_decimal_separator(text, ','),
				GeoValue::from(text),
				"{text:?}"
			);
		}
		assert_eq!(
			GeoValue::parse_str_with_decimal_separator("true", ','),
			GeoValue::Bool(true)
		);
		assert_eq!(GeoValue::parse_str_with_decimal_separator("", ','), GeoValue::from(""));
	}

	#[test]
	fn parse_str_with_decimal_comma_reads_numbers_and_thousands_dots() {
		let parse = |value| GeoValue::parse_str_with_decimal_separator(value, ',');
		assert_eq!(parse("1,618"), GeoValue::Double(1.618));
		assert_eq!(parse("-2,5"), GeoValue::Double(-2.5));
		assert_eq!(parse("42"), GeoValue::from(42));
		assert_eq!(parse("1.234,56"), GeoValue::Double(1234.56));
		assert_eq!(parse("-1.234.567,8"), GeoValue::Double(-1_234_567.8));
		assert_eq!(parse("1.234"), GeoValue::from(1234));
		assert_eq!(parse("-12.345"), GeoValue::from(-12345));
		// Not grouped in threes, so the `.` is read as a decimal point.
		assert_eq!(parse("1.5"), GeoValue::Double(1.5));
		assert_eq!(parse("0.123"), GeoValue::Double(0.123));
	}

	#[test]
	fn parse_str_with_decimal_dot_is_parse_str() {
		for value in ["1.234,56", "1.5", "1,5", "abc", "01067"] {
			assert_eq!(
				GeoValue::parse_str_with_decimal_separator(value, '.'),
				GeoValue::parse_str(value),
				"{value:?}"
			);
		}
	}

	#[test]
	fn strip_thousands_dots_accepts_only_groups_of_three() {
		assert_eq!(strip_thousands_dots("1.234,56", ','), Some("1234,56".into()));
		assert_eq!(strip_thousands_dots("-999.000", ','), Some("-999000".into()));
		assert_eq!(strip_thousands_dots("12.345.678", ','), Some("12345678".into()));
		for value in [
			"1234", "1,5", "1.5", "1.2345", "1234.567", "0.123", ".123", "1..234", "1.234,", "1.234,5a", "a.234",
		] {
			assert_eq!(strip_thousands_dots(value, ','), None, "{value:?}");
		}
	}

	/// A numeric literal that does not fit its integer type is ordinary CSV data —
	/// a long id, a hash — and used to panic here, taking down whatever was
	/// reading the file. It now falls back to `Double`, the same way an
	/// out-of-range float already did.
	#[test]
	fn numbers_too_large_for_their_type_fall_back_to_double() {
		// The boundaries still parse as integers.
		assert_eq!(GeoValue::parse_str("18446744073709551615"), GeoValue::UInt(u64::MAX));
		assert_eq!(GeoValue::parse_str("-9223372036854775808"), GeoValue::Int(i64::MIN));

		// One past each boundary becomes a double instead of a panic.
		assert_eq!(
			GeoValue::parse_str("18446744073709551616"),
			GeoValue::Double(18_446_744_073_709_551_616.0)
		);
		assert_eq!(
			GeoValue::parse_str("-9223372036854775809"),
			GeoValue::Double(-9_223_372_036_854_775_809.0)
		);
		assert_eq!(
			GeoValue::parse_str("99999999999999999999999999"),
			GeoValue::Double(1e26)
		);

		// And the existing out-of-range float behaviour is unchanged.
		assert_eq!(GeoValue::parse_str("1e999"), GeoValue::Double(f64::INFINITY));
	}

	#[test]
	fn test_geo_value_ord() {
		// Test ordering within the same variant
		assert!(GeoValue::from("a") < GeoValue::from("b"));
		assert!(GeoValue::from(1.0f32) < GeoValue::from(2.0f32));
		assert!(GeoValue::from(1.0f64) < GeoValue::from(2.0f64));
		assert!(GeoValue::from(1) < GeoValue::from(2));
		assert!(GeoValue::from(-1) < GeoValue::from(0));
		assert!(GeoValue::from(1u64) < GeoValue::from(2u64));
		assert!(GeoValue::from(false) < GeoValue::from(true));

		// Test ordering between different variants
		assert!(GeoValue::from("a") < GeoValue::from(1.0f32));
		assert!(GeoValue::from(1.0f32) < GeoValue::from(1.0f64));
		assert!(GeoValue::from(1.0f64) < GeoValue::from(1));
		assert!(GeoValue::from(1u64) < GeoValue::from(false));
	}

	#[rstest]
	#[case(GeoValue::from("a"), GeoValue::from("b"))]
	#[case(GeoValue::from(1.0f32), GeoValue::from(2.0f32))]
	#[case(GeoValue::from(1.0f64), GeoValue::from(2.0f64))]
	#[case(GeoValue::from(1), GeoValue::from(2))]
	#[case(GeoValue::from(-1), GeoValue::from(2))]
	#[case(GeoValue::from(-2), GeoValue::from(-1))]
	#[case(GeoValue::from(1u64), GeoValue::from(2u64))]
	#[case(GeoValue::from(false), GeoValue::from(true))]
	#[case(GeoValue::from("a"), GeoValue::from(1.0f32))]
	#[case(GeoValue::from(1.0f32), GeoValue::from(1.0f64))]
	#[case(GeoValue::from(1.0f64), GeoValue::from(1))]
	#[case(GeoValue::from(1u64), GeoValue::from(false))]
	fn test_geo_value_partial_cmp(#[case] a: GeoValue, #[case] b: GeoValue) {
		// Test partial_cmp within the same variant
		assert_eq!(a.partial_cmp(&b), Some(Ordering::Less));
	}

	#[test]
	fn test_geo_value_eq() {
		// Test equality within the same variant
		assert_eq!(GeoValue::from("a"), GeoValue::from("a"));
		assert_eq!(GeoValue::from(1.0f32), GeoValue::from(1.0f32));
		assert_eq!(GeoValue::from(1.0f64), GeoValue::from(1.0f64));
		assert_eq!(GeoValue::from(1), GeoValue::from(1));
		assert_eq!(GeoValue::from(1u64), GeoValue::from(1u64));
		assert_eq!(GeoValue::from(false), GeoValue::from(false));

		// Test inequality within the same variant
		assert_ne!(GeoValue::from("a"), GeoValue::from("b"));
		assert_ne!(GeoValue::from(1.0f32), GeoValue::from(2.0f32));
		assert_ne!(GeoValue::from(1.0f64), GeoValue::from(2.0f64));
		assert_ne!(GeoValue::from(1), GeoValue::from(2));
		assert_ne!(GeoValue::from(1u64), GeoValue::from(2u64));
		assert_ne!(GeoValue::from(false), GeoValue::from(true));
	}

	#[rstest]
	// Booleans
	#[case(GeoValue::Bool(false), "false")]
	#[case(GeoValue::Bool(true), "true")]
	// Doubles with decimal point
	#[case(GeoValue::Double(-0.42), "-0.42")]
	#[case(GeoValue::Double(-0.42), "-0.420")]
	#[case(GeoValue::Double(-23.42), "-23.42")]
	#[case(GeoValue::Double(0.0), "0.0")]
	#[case(GeoValue::Double(0.42), "0.42")]
	#[case(GeoValue::Double(0.42), "0.420")]
	#[case(GeoValue::Double(23.42), "23.42")]
	// Exponential notation
	#[case(GeoValue::Double(-1.5e10), "-1.5e10")]
	#[case(GeoValue::Double(0.0), "0.0e0")]
	#[case(GeoValue::Double(0.0), "0e0")]
	#[case(GeoValue::Double(1.23e-4), "1.23e-4")]
	#[case(GeoValue::Double(1.23e4), "1.23e4")]
	#[case(GeoValue::Double(1.5e-10), "1.5e-10")]
	#[case(GeoValue::Double(1.5e10), "1.5e+10")]
	#[case(GeoValue::Double(1.5e10), "1.5e10")]
	#[case(GeoValue::Double(1.5e10), "1.5e10")]
	#[case(GeoValue::Double(1.5e10), "1.5E10")]
	#[case(GeoValue::Double(1e-3), "1e-3")]
	#[case(GeoValue::Double(1e10), "1e10")]
	#[case(GeoValue::Double(5e0), "5e0")]
	// Signed integers
	#[case(GeoValue::Int(-4), "-4")]
	#[case(GeoValue::Int(-42), "-42")]
	#[case(GeoValue::Int(0), "-0")]
	// Unsigned integers
	#[case(GeoValue::UInt(0), "0")]
	#[case(GeoValue::UInt(42), "42")]
	#[case(GeoValue::UInt(123456789), "123456789")]
	// Strings (invalid number formats)
	#[case(GeoValue::String(" 42".to_string()), " 42")]
	#[case(GeoValue::String("-.42".to_string()), "-.42")]
	#[case(GeoValue::String("-00.0".to_string()), "-00.0")]
	#[case(GeoValue::String("-042".to_string()), "-042")]
	#[case(GeoValue::String(".42".to_string()), ".42")]
	#[case(GeoValue::String(".420".to_string()), ".420")]
	#[case(GeoValue::String(String::new()), "")]
	#[case(GeoValue::String("+42".to_string()), "+42")]
	#[case(GeoValue::String("00.0".to_string()), "00.0")]
	#[case(GeoValue::String("00".to_string()), "00")]
	#[case(GeoValue::String("01e5".to_string()), "01e5")]
	#[case(GeoValue::String("042".to_string()), "042")]
	#[case(GeoValue::String("1.2.3".to_string()), "1.2.3")]
	#[case(GeoValue::String("123abc".to_string()), "123abc")]
	#[case(GeoValue::String("1e".to_string()), "1e")]
	#[case(GeoValue::String("1e1e1".to_string()), "1e1e1")]
	#[case(GeoValue::String("42 ".to_string()), "42 ")]
	#[case(GeoValue::String("e10".to_string()), "e10")]
	#[case(GeoValue::String("hello".to_string()), "hello")]
	fn test_parse_str(#[case] value: GeoValue, #[case] text: &str) {
		assert_eq!(GeoValue::parse_str(text), value);
	}

	#[rstest]
	#[case(GeoValue::Bool(true), "Bool(true)")]
	#[case(GeoValue::Bool(false), "Bool(false)")]
	#[case(GeoValue::Float(23.42), "Float(23.42)")]
	#[case(GeoValue::Double(23.42), "Double(23.42)")]
	#[case(GeoValue::Double(-23.42), "Double(-23.42)")]
	#[case(GeoValue::Int(-42), "Int(-42)")]
	#[case(GeoValue::UInt(42), "UInt(42)")]
	#[case(GeoValue::Null, "Null")]
	fn test_debug(#[case] value: GeoValue, #[case] text: &str) {
		assert_eq!(format!("{value:?}"), text);
	}

	#[rstest]
	#[case(GeoValue::Bool(true), JsonValue::Boolean(true))]
	#[case(GeoValue::Bool(false), JsonValue::Boolean(false))]
	#[case(GeoValue::Float(32.0), JsonValue::Number(32.0))]
	#[case(GeoValue::Double(23.42), JsonValue::Number(23.42))]
	#[case(GeoValue::Double(-23.42), JsonValue::Number(-23.42))]
	#[case(GeoValue::Int(-42),JsonValue::Number(-42.0))]
	#[case(GeoValue::UInt(42), JsonValue::Number(42.0))]
	#[case(GeoValue::Null, JsonValue::Null)]
	fn test_json(#[case] value: GeoValue, #[case] json: JsonValue) {
		assert_eq!(value.to_json(), json);
	}

	#[test]
	fn as_u64_accepts_uint_and_non_negative_int() {
		assert_eq!(GeoValue::UInt(7).as_u64().unwrap(), 7);
		assert_eq!(GeoValue::Int(0).as_u64().unwrap(), 0);
		assert_eq!(GeoValue::Int(123).as_u64().unwrap(), 123);
	}

	#[test]
	fn as_u64_rejects_negative_and_non_integers() {
		assert!(GeoValue::Int(-1).as_u64().is_err());
		assert!(GeoValue::Double(1.0).as_u64().is_err());
		assert!(GeoValue::Float(1.0).as_u64().is_err());
		assert!(GeoValue::Bool(true).as_u64().is_err());
		assert!(GeoValue::String("1".into()).as_u64().is_err());
		assert!(GeoValue::Null.as_u64().is_err());
	}

	#[rstest]
	#[case(GeoValue::Null, "null")]
	#[case(GeoValue::Bool(true), "true")]
	#[case(GeoValue::Bool(false), "false")]
	#[case(GeoValue::Int(-42), "-42")]
	#[case(GeoValue::UInt(42), "42")]
	#[case(GeoValue::String("hi".into()), "hi")]
	fn display_renders_plain_value(#[case] value: GeoValue, #[case] expected: &str) {
		assert_eq!(format!("{value}"), expected);
	}

	#[test]
	fn hash_separates_variants_with_same_inner_bits() {
		// 0u64 and 0i64 share inner bits but live in different variants —
		// hashing must include the discriminant so they don't collide.
		use std::{
			collections::hash_map::DefaultHasher,
			hash::{Hash, Hasher},
		};
		let mut h_uint = DefaultHasher::new();
		GeoValue::UInt(0).hash(&mut h_uint);
		let mut h_int = DefaultHasher::new();
		GeoValue::Int(0).hash(&mut h_int);
		assert_ne!(h_uint.finish(), h_int.finish());
	}
}
