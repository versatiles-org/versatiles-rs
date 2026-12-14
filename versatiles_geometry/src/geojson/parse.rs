//! GeoJSON parser for `versatiles_geometry`.
//!
//! This module parses GeoJSON-like inputs into the crate’s internal types
//! (`GeoCollection`, `GeoFeature`, `Geometry`, `GeoProperties`, `GeoValue`).
//! It uses a streaming `ByteIterator` for zero-allocation-ish parsing with precise
//! error contexts via the `#[context]` macro.

use std::{
	io::Cursor,
	str,
	sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, anyhow, bail};
use geo_types::{Coord, Geometry, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon};
use versatiles_core::{
	byte_iterator::{
		ByteIterator, parse_array_entries, parse_number_as, parse_number_as_string, parse_object_entries,
		parse_quoted_json_string, parse_tag,
	},
	json::parse_json_iter,
};
use versatiles_derive::context;

use crate::geo::{GeoCollection, GeoFeature, GeoProperties, GeoValue};

/// Counts the features a reader leaves out because their `geometry` is `null`,
/// and warns about them once, when the reader is dropped.
///
/// RFC 7946 §3.2 allows such a feature, for something without a location. It is
/// nothing to draw, and no reason to refuse the rest of the file.
#[derive(Default)]
pub(super) struct Unlocated(AtomicU64);

impl Unlocated {
	/// Passes `feature` on, and counts it if there is none.
	pub(super) fn count(&self, feature: Option<GeoFeature>) -> Option<GeoFeature> {
		if feature.is_none() {
			self.0.fetch_add(1, Ordering::Relaxed);
		}
		feature
	}
}

impl Drop for Unlocated {
	fn drop(&mut self) {
		let count = *self.0.get_mut();
		if count > 0 {
			log::warn!("skipped {count} GeoJSON feature(s) without a location: their 'geometry' is null");
		}
	}
}

/// Parses a GeoJSON document from a UTF‑8 string into a [`GeoCollection`].
///
/// The root may be any of these:
/// - a `FeatureCollection`
/// - a single `Feature`, which becomes a collection of one
/// - a bare geometry, which becomes one feature without `id` or properties
///
/// Features whose `geometry` is `null` are skipped with a warning.
///
/// # Errors
/// Returns an error if the document is malformed, its root has another type
/// (`GeometryCollection` is not supported), or its root has a `crs` member
/// naming a projection other than WGS84.
#[context("parsing GeoJSON root")]
pub fn parse_geojson(json: &str) -> Result<GeoCollection> {
	let root_type = find_root_type(json)?;
	let mut iter = ByteIterator::from_reader(Cursor::new(json), true);

	let feature = match root_type.as_str() {
		"FeatureCollection" => return parse_geojson_collection(&mut iter),
		"Feature" => {
			check_root_crs(json)?;
			let feature = Unlocated::default().count(parse_feature(&mut iter)?);
			return Ok(GeoCollection::from(feature.into_iter().collect::<Vec<_>>()));
		}
		"Point" | "LineString" | "Polygon" | "MultiPoint" | "MultiLineString" | "MultiPolygon" => {
			check_root_crs(json)?;
			GeoFeature::from(parse_geojson_geometry(&mut iter)?)
		}
		_ => bail!(
			"unsupported type '{root_type}', expected 'FeatureCollection', 'Feature', 'Point', 'LineString', \
			 'Polygon', 'MultiPoint', 'MultiLineString' or 'MultiPolygon'"
		),
	};

	Ok(GeoCollection::from(vec![feature]))
}

/// Finds the `type` of a GeoJSON document's root object, reading no further than needed.
///
/// `type` usually comes first, so this rarely reads more than a few bytes. A
/// writer that sorts its keys puts `features` before it. RFC 7946 §7.1 allows
/// that member only in a `FeatureCollection`, so it settles the type too, and a
/// large collection is never parsed twice.
fn find_root_type(json: &str) -> Result<String> {
	let mut iter = ByteIterator::from_reader(Cursor::new(json), true);
	let mut root_type: Option<String> = None;

	let result = parse_object_entries(&mut iter, |key, iter2| {
		match key.as_str() {
			"type" => root_type = Some(parse_quoted_json_string(iter2)?),
			"features" => root_type = Some(String::from("FeatureCollection")),
			_ => {
				parse_json_iter(iter2)?;
				return Ok(());
			}
		}
		// An error is the only way to leave `parse_object_entries` early. It is
		// dropped below, because `root_type` is set.
		bail!("found the root type")
	});

	match root_type {
		Some(root_type) => Ok(root_type),
		None => result.and_then(|()| bail!("a GeoJSON document must have a 'type'")),
	}
}

/// Applies [`check_crs_is_wgs84`] to the root of a document that is a single
/// `Feature` or geometry. [`parse_geojson_collection`] checks its own `crs`.
fn check_root_crs(json: &str) -> Result<()> {
	let mut iter = ByteIterator::from_reader(Cursor::new(json), true);
	parse_object_entries(&mut iter, |key, iter2| {
		let value = parse_json_iter(iter2)?;
		if key == "crs" {
			check_crs_is_wgs84(&value)?;
		}
		Ok(())
	})
}

/// Parses a GeoJSON `FeatureCollection` object from the current iterator position.
///
/// Expects an object with `type: "FeatureCollection"` and a `features` array of
/// Feature objects. Unknown members are parsed and ignored, and features whose
/// `geometry` is `null` are skipped with a warning.
#[context("parsing GeoJSON FeatureCollection")]
pub fn parse_geojson_collection(iter: &mut ByteIterator) -> Result<GeoCollection> {
	let mut features = Vec::new();
	let mut object_type: Option<String> = None;
	let unlocated = Unlocated::default();

	parse_object_entries(iter, |key, iter2| {
		match key.as_str() {
			"type" => object_type = Some(parse_quoted_json_string(iter2)?),
			"features" => {
				let parsed = parse_array_entries(iter2, |iter3| Ok(unlocated.count(parse_feature(iter3)?)))?;
				features = parsed.into_iter().flatten().collect();
			}
			// RFC 7946 dropped `crs` and fixed the CRS at WGS84, but ogr2ogr's
			// older output and ArcGIS exports still carry it — and when it names
			// something else, the file really is in another projection.
			"crs" => check_crs_is_wgs84(&parse_json_iter(iter2)?)?,
			_ => _ = parse_json_iter(iter2)?,
		}
		Ok(())
	})?;

	check_type(object_type, "FeatureCollection")?;

	Ok(GeoCollection { features })
}

/// CRS identifiers that mean "WGS84 longitude/latitude in degrees".
///
/// Compared lowercased. `CRS84` and `EPSG:4326` name the same datum; they differ
/// on axis order in principle, but every GeoJSON writer emits lon,lat regardless,
/// so both are accepted and the axis question is left to the range check in
/// [`versatiles_geometry::feature_import`](crate::feature_import).
const WGS84_CRS_NAMES: &[&str] = &[
	"crs84",
	"epsg:4326",
	"epsg::4326",
	"urn:ogc:def:crs:ogc:1.3:crs84",
	"urn:ogc:def:crs:ogc::crs84",
	"urn:ogc:def:crs:ogc:2:84",
	"urn:ogc:def:crs:epsg::4326",
	"http://www.opengis.net/gml/srs/epsg.xml#4326",
	"www.opengis.net/gml/srs/epsg.xml#4326",
];

/// Refuse a `crs` member that positively names a projection other than WGS84.
///
/// Only a CRS we can read *and* recognise as something else is an error. A shape
/// we cannot interpret — a `link` CRS pointing at a document we will not fetch,
/// or a member some writer invented — is warned about instead: guessing that an
/// unreadable CRS is wrong would reject valid files, and the coordinate range
/// check downstream still catches the cases that matter.
#[context("checking the GeoJSON `crs` member")]
fn check_crs_is_wgs84(crs: &versatiles_core::json::JsonValue) -> Result<()> {
	use versatiles_core::json::JsonValue;

	// Both the object form and the bare-string shorthand some writers emit.
	let name = match crs {
		JsonValue::String(name) => Some(name.clone()),
		JsonValue::Object(object) => match object.string("type")?.as_deref() {
			Some("name") => object
				.object("properties")?
				.and_then(|p| p.string("name").ok().flatten()),
			// `{"type": "EPSG", "properties": {"code": 25832}}` — pre-2008 form,
			// still emitted by some tools.
			Some("EPSG") => object
				.object("properties")?
				.and_then(|p| p.number("code").ok().flatten())
				.map(|code| format!("epsg:{code:.0}")),
			_ => None,
		},
		// `"crs": null` is how RFC 7946 writers spell "no CRS member"; nothing to check.
		JsonValue::Null => return Ok(()),
		_ => None,
	};

	let Some(name) = name else {
		log::warn!(
			"GeoJSON has a `crs` member this reader cannot interpret ({}); assuming WGS84 lon/lat",
			crs.stringify()
		);
		return Ok(());
	};

	let normalized = name.trim().to_lowercase();
	if WGS84_CRS_NAMES.contains(&normalized.as_str()) {
		return Ok(());
	}

	bail!(
		"GeoJSON declares the CRS {name:?}, but only WGS84 lon/lat is supported — reproject it \
		 first, e.g. `ogr2ogr -t_srs EPSG:4326 out.geojson in.geojson`"
	)
}

/// Validates the required GeoJSON `type` field for a given object.
///
/// Ensures that a `type` is present and matches `name`; otherwise returns an error.
#[context("validating GeoJSON type '{}'", name)]
fn check_type(object_type: Option<String>, name: &str) -> Result<()> {
	let object_type = object_type.ok_or_else(|| anyhow!("{name} must have a type"))?;

	if object_type.as_str() != name {
		bail!("type must be '{name}'")
	}
	Ok(())
}

/// Parses a GeoJSON `Feature` object.
///
/// Reads optional `id`, required `geometry`, and optional `properties`, which
/// may be `null`. Unknown members are parsed and ignored. Returns an error if
/// `geometry` is missing or `null`.
pub fn parse_geojson_feature(iter: &mut ByteIterator) -> Result<GeoFeature> {
	parse_feature(iter)?.ok_or_else(|| anyhow!("the feature has no location: its 'geometry' is null"))
}

/// Parses a GeoJSON `Feature` object like [`parse_geojson_feature`], but returns
/// `None` if its `geometry` is `null`.
#[context("parsing GeoJSON Feature")]
pub(super) fn parse_feature(iter: &mut ByteIterator) -> Result<Option<GeoFeature>> {
	let mut object_type: Option<String> = None;
	let mut id: Option<GeoValue> = None;
	// The outer `None` is a missing member, the inner one a `null`.
	let mut geometry: Option<Option<Geometry<f64>>> = None;
	let mut properties: Option<GeoProperties> = None;

	parse_object_entries(iter, |key, iter2| {
		match key.as_str() {
			"type" => object_type = Some(parse_quoted_json_string(iter2)?),
			"id" => id = Some(parse_geojson_id(iter2)?),
			"geometry" => geometry = Some(parse_unless_null(iter2, parse_geojson_geometry)?),
			"properties" => properties = parse_unless_null(iter2, parse_geojson_properties)?,
			_ => _ = parse_json_iter(iter2)?,
		}
		Ok(())
	})?;

	check_type(object_type, "Feature")?;

	let geometry = geometry.ok_or_else(|| anyhow!("feature is missing 'geometry'"))?;
	Ok(geometry.map(|geometry| GeoFeature {
		id,
		geometry,
		properties: properties.unwrap_or_default(),
	}))
}

/// Parses a value with `parse`, or returns `None` if it is `null`.
fn parse_unless_null<T>(
	iter: &mut ByteIterator,
	parse: impl FnOnce(&mut ByteIterator) -> Result<T>,
) -> Result<Option<T>> {
	iter.skip_whitespace();
	if iter.expect_peeked_byte()? == b'n' {
		parse_tag(iter, "null")?;
		return Ok(None);
	}
	parse(iter).map(Some)
}

/// Parses a GeoJSON `id` field: a string or any number, as RFC 7946 §3.2
/// allows. Returns the corresponding [`GeoValue`].
///
/// A non-negative integer becomes a `UInt`, which is what an MVT feature id can
/// hold. Any other number is kept as parsed; the MVT encoder leaves such an id
/// out, as it does a string id.
#[context("parsing GeoJSON id field")]
fn parse_geojson_id(iter: &mut ByteIterator) -> Result<GeoValue> {
	iter.skip_whitespace();
	match iter.expect_peeked_byte()? {
		b'"' => parse_quoted_json_string(iter).map(GeoValue::from),
		d if d.is_ascii_digit() || d == b'-' => parse_geojson_number(iter),
		c => Err(iter.format_error(&format!(
			"expected a string or number, but got character '{}'",
			c as char
		))),
	}
}

/// Parses any JSON number into a typed [`GeoValue`].
///
/// An integer stays an integer while it fits: `u64` when non-negative, `i64`
/// when negative. Everything else JSON allows — a fraction, an exponent
/// (`1e5`), an integer beyond 64 bits — is a double, as it would be in
/// JavaScript. A number too large for a double (`1e999`) is an error rather
/// than infinity, which no format we write can store.
#[context("parsing numeric GeoJSON value")]
fn parse_geojson_number(iter: &mut ByteIterator) -> Result<GeoValue> {
	let number = parse_number_as_string(iter)?;

	if !number.contains(['.', 'e', 'E']) {
		if let Ok(value) = number.parse::<u64>() {
			return Ok(GeoValue::from(value));
		}
		if let Ok(value) = number.parse::<i64>() {
			return Ok(GeoValue::from(value));
		}
	}
	let value = number.parse::<f64>().map_err(|_| iter.format_error("invalid number"))?;
	if !value.is_finite() {
		return Err(iter.format_error(&format!("number {number} is too large")));
	}
	Ok(GeoValue::from(value))
}

/// Parses a GeoJSON property value, which can be any JSON value.
///
/// A [`GeoValue`] is one that a vector tile can store, which an array or an
/// object is not. Those become strings with their JSON, which a client can parse
/// again.
#[context("parsing GeoJSON property value")]
fn parse_geojson_value(iter: &mut ByteIterator) -> Result<GeoValue> {
	iter.skip_whitespace();
	match iter.expect_peeked_byte()? {
		b'"' => parse_quoted_json_string(iter).map(GeoValue::from),
		d if d.is_ascii_digit() || d == b'.' || d == b'-' => parse_geojson_number(iter),
		b't' => parse_tag(iter, "true").map(|()| GeoValue::Bool(true)),
		b'f' => parse_tag(iter, "false").map(|()| GeoValue::Bool(false)),
		b'n' => parse_tag(iter, "null").map(|()| GeoValue::Null),
		b'[' | b'{' => parse_json_iter(iter).map(|value| GeoValue::from(value.stringify())),
		c => Err(iter.format_error(&format!("expected a JSON value, but got character '{}'", c as char))),
	}
}

/// Parses a GeoJSON `properties` object into a [`GeoProperties`] map.
#[context("parsing GeoJSON properties object")]
fn parse_geojson_properties(iter: &mut ByteIterator) -> Result<GeoProperties> {
	let mut list: Vec<(String, GeoValue)> = Vec::new();
	parse_object_entries(iter, |key, iter2| {
		let value = parse_geojson_value(iter2)?;
		list.push((key, value));
		Ok(())
	})?;

	Ok(GeoProperties::from_iter(list))
}

/// Parses a GeoJSON `geometry` object into a [`Geometry`] variant.
///
/// Supports `Point`, `LineString`, `Polygon`, `MultiPoint`, `MultiLineString`, and `MultiPolygon`.
#[context("parsing GeoJSON geometry")]
fn parse_geojson_geometry(iter: &mut ByteIterator) -> Result<Geometry<f64>> {
	let mut geometry_type: Option<String> = None;
	let mut coordinates: Option<TemporaryCoordinates> = None;

	parse_object_entries(iter, |key, iter2| {
		match key.as_str() {
			"type" => geometry_type = Some(parse_quoted_json_string(iter2)?),
			"coordinates" => coordinates = Some(parse_geojson_coordinates(iter2)?),
			_ => _ = parse_json_iter(iter2)?,
		}
		Ok(())
	})?;

	let geometry_type = geometry_type.ok_or(anyhow!("geometry must have a type"))?;

	let coordinates = coordinates.ok_or(anyhow!("geometry must have coordinates"))?;
	let geometry = match geometry_type.as_str() {
		"Point" => Geometry::Point(point_from_c0(coordinates.take_c0()?)),
		"LineString" => Geometry::LineString(line_string_from_c1(coordinates.take_c1()?)),
		"Polygon" => Geometry::Polygon(polygon_from_c2(coordinates.take_c2()?)),
		"MultiPoint" => Geometry::MultiPoint(MultiPoint(
			coordinates.take_c1()?.into_iter().map(point_from_c0).collect(),
		)),
		"MultiLineString" => Geometry::MultiLineString(MultiLineString(
			coordinates.take_c2()?.into_iter().map(line_string_from_c1).collect(),
		)),
		"MultiPolygon" => Geometry::MultiPolygon(MultiPolygon(
			coordinates.take_c3()?.into_iter().map(polygon_from_c2).collect(),
		)),
		_ => bail!("unknown geometry type '{geometry_type}'"),
	};

	Ok(geometry)
}

fn coord_from(c: [f64; 2]) -> Coord<f64> {
	Coord { x: c[0], y: c[1] }
}

fn point_from_c0(c: [f64; 2]) -> Point<f64> {
	Point(coord_from(c))
}

fn line_string_from_c1(coords: Vec<[f64; 2]>) -> LineString<f64> {
	LineString::new(coords.into_iter().map(coord_from).collect())
}

fn polygon_from_c2(rings: Vec<Vec<[f64; 2]>>) -> Polygon<f64> {
	let mut iter = rings.into_iter().map(line_string_from_c1);
	let exterior = iter.next().unwrap_or_else(|| LineString::new(vec![]));
	let interiors = iter.collect();
	Polygon::new(exterior, interiors)
}

/// Temporary coordinate accumulator used while recursively parsing nested coordinate arrays.
///
/// This internal enum mirrors the allowed GeoJSON coordinate nesting depths.
enum TemporaryCoordinates {
	V(f64),
	C0([f64; 2]),
	C1(Vec<[f64; 2]>),
	C2(Vec<Vec<[f64; 2]>>),
	C3(Vec<Vec<Vec<[f64; 2]>>>),
}

impl TemporaryCoordinates {
	/// Extracts a single numeric value.
	pub fn take_v(self) -> Result<f64> {
		match self {
			TemporaryCoordinates::V(v) => Ok(v),
			_ => bail!("coordinate is not a single value"),
		}
	}
	/// Extracts a single point `[x, y]`.
	pub fn take_c0(self) -> Result<[f64; 2]> {
		match self {
			TemporaryCoordinates::C0(v) => Ok(v),
			_ => bail!("coordinates are not a point"),
		}
	}
	/// Extracts an array of points.
	pub fn take_c1(self) -> Result<Vec<[f64; 2]>> {
		match self {
			TemporaryCoordinates::C1(v) => Ok(v),
			_ => bail!("coordinates are not an array of points"),
		}
	}
	/// Extracts an array of linearly nested point arrays (e.g., rings).
	pub fn take_c2(self) -> Result<Vec<Vec<[f64; 2]>>> {
		match self {
			TemporaryCoordinates::C2(v) => Ok(v),
			_ => bail!("coordinates are not an array of an array of points"),
		}
	}
	/// Extracts an array of arrays of point arrays (e.g., polygons).
	pub fn take_c3(self) -> Result<Vec<Vec<Vec<[f64; 2]>>>> {
		match self {
			TemporaryCoordinates::C3(v) => Ok(v),
			_ => bail!("coordinates are not an array of an array of an array of points"),
		}
	}
}

/// Recursively parses GeoJSON `coordinates` arrays to the appropriate nesting level.
///
/// Enforces GeoJSON shape constraints (e.g., points are two numbers, no empty arrays,
/// bounded nesting depth for multi‑geometries) and returns a temporary accumulator that
/// is later converted to concrete geometry types.
#[context("parsing GeoJSON coordinate arrays")]
fn parse_geojson_coordinates(iter: &mut ByteIterator) -> Result<TemporaryCoordinates> {
	/// How many array levels `coordinates` may nest.
	///
	/// The deepest shape RFC 7946 defines is a MultiPolygon —
	/// `[[[[lon, lat]]]]`, four levels — so anything past that is malformed
	/// whatever else it is. The slack above four is there so the error a reader
	/// gets is still the one about coordinate shape.
	///
	/// This is a bound on *stack depth*, which is why it is checked on the way
	/// in. The `C3` arm below rejects the same thing on the way out, and by then
	/// the recursion has already been to the bottom: a `.ndgeojson` of 200,000
	/// `[` overflowed the stack and aborted before any arm could run. The
	/// document-level parser has its own depth limit, but the newline-delimited
	/// path calls this parser directly and never passes through it.
	const MAX_COORDINATE_DEPTH: usize = 8;

	fn recursive(iter: &mut ByteIterator, depth: usize) -> Result<TemporaryCoordinates> {
		use TemporaryCoordinates::{C0, C1, C2, C3, V};

		if depth > MAX_COORDINATE_DEPTH {
			bail!("coordinates are nested too deep")
		}

		iter.skip_whitespace();
		match iter.expect_peeked_byte()? {
			b'[' => {
				let mut list = Vec::new();
				parse_array_entries(iter, |iter2| {
					list.push(recursive(iter2, depth + 1)?);
					Ok(())
				})?;

				if list.is_empty() {
					bail!("empty arrays are not allowed in coordinates")
				}

				let list = match list.first().expect("checked non-empty above") {
					V(_) => {
						// RFC 7946: a position is "an array of numbers… two or more
						// elements", with the optional 3rd being altitude. We're 2D-only,
						// so take the first two and ignore the rest. Real-world feeds
						// also stuff `null` into the altitude slot — we tolerate that
						// (parse_geojson_coordinates accepts `null` as NaN below) and
						// drop those slots silently. NaN in the lon/lat slots stays an
						// error.
						if list.len() < 2 {
							bail!("points in coordinates must have at least two values")
						}
						let x = list.remove(0).take_v()?;
						let y = list.remove(0).take_v()?;
						if !x.is_finite() || !y.is_finite() {
							bail!("longitude and latitude must be finite numbers")
						}
						C0([x, y])
					}
					C0(_) => C1(list
						.into_iter()
						.map(TemporaryCoordinates::take_c0)
						.collect::<Result<_>>()?),
					C1(_) => C2(list
						.into_iter()
						.map(TemporaryCoordinates::take_c1)
						.collect::<Result<_>>()?),
					C2(_) => C3(list
						.into_iter()
						.map(TemporaryCoordinates::take_c2)
						.collect::<Result<_>>()?),
					C3(_) => bail!("coordinates are nested too deep"),
				};

				Ok(list)
			}
			d if d.is_ascii_digit() || d == b'.' || d == b'-' => parse_number_as(iter).map(V),
			b'n' => parse_tag(iter, "null").map(|()| V(f64::NAN)),
			c => Err(iter.format_error(&format!(
				"expected an array or number while parsing coordinates, but got character '{}'",
				c as char
			))),
		}
	}

	recursive(iter, 0)
}

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;

	use super::*;
	use crate::ext::type_name;

	const POLYGON: &str = r#""type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]"#;

	/// The root may be a FeatureCollection, a single Feature or a bare geometry.
	#[test]
	fn the_root_can_be_a_collection_a_feature_or_a_geometry() -> Result<()> {
		let feature = format!(r#"{{"type":"Feature","id":7,"properties":{{"name":"a"}},"geometry":{{{POLYGON}}}}}"#);

		let collection = parse_geojson(&format!(
			r#"{{"type":"FeatureCollection","features":[{feature},{feature}]}}"#
		))?;
		assert_eq!(collection.features.len(), 2);

		let features = parse_geojson(&feature)?.features;
		assert_eq!(features.len(), 1);
		assert_eq!(type_name(&features[0].geometry), "Polygon");
		assert_eq!(features[0].id, Some(GeoValue::UInt(7)));
		assert_eq!(features[0].properties.get("name"), Some(&GeoValue::from("a")));

		for (name, coordinates) in [
			("Point", "[1,2]"),
			("LineString", "[[1,2],[3,4]]"),
			("Polygon", "[[[0,0],[1,0],[1,1],[0,0]]]"),
			("MultiPoint", "[[1,2],[3,4]]"),
			("MultiLineString", "[[[1,2],[3,4]]]"),
			("MultiPolygon", "[[[[0,0],[1,0],[1,1],[0,0]]]]"),
		] {
			let features = parse_geojson(&format!(r#"{{"type":"{name}","coordinates":{coordinates}}}"#))?.features;
			assert_eq!(features.len(), 1, "{name}");
			assert_eq!(type_name(&features[0].geometry), name);
			assert_eq!(features[0].id, None, "{name}");
			assert_eq!(features[0].properties.iter().count(), 0, "{name}");
		}
		Ok(())
	}

	/// RFC 7946 §3.2 allows `null` for `properties`, which means none, and for
	/// `geometry`, which means there is no location: such a feature is skipped.
	#[rstest::rstest]
	#[case::null_properties(
		r#"{"type":"Feature","properties":null,"geometry":{"type":"Point","coordinates":[1,2]}}"#,
		1
	)]
	#[case::null_geometry(r#"{"type":"Feature","properties":{"a":1},"geometry":null}"#, 0)]
	#[case::both(r#"{"type":"Feature","geometry" : null , "properties" : null }"#, 0)]
	fn null_properties_and_geometries_are_valid(#[case] feature: &str, #[case] count: usize) -> Result<()> {
		let located = r#"{"type":"Feature","properties":{"b":2},"geometry":{"type":"Point","coordinates":[3,4]}}"#;

		assert_eq!(parse_geojson(feature)?.features.len(), count);

		let json = format!(r#"{{"type":"FeatureCollection","features":[{feature},{located}]}}"#);
		let features = parse_geojson(&json)?.features;
		assert_eq!(features.len(), count + 1);
		assert_eq!(features[count].properties.get("b"), Some(&GeoValue::from(2u64)));
		if count == 1 {
			assert_eq!(features[0].properties.iter().count(), 0);
		}
		Ok(())
	}

	/// A single feature has to have a geometry where nothing can be skipped, and
	/// leaving the member out is still an error everywhere.
	#[test]
	fn a_feature_without_a_geometry_is_named_as_such() {
		let parse = |json: &str| {
			let mut iter = ByteIterator::from_reader(Cursor::new(json.to_string()), true);
			format!("{:#}", parse_geojson_feature(&mut iter).unwrap_err())
		};
		let null = parse(r#"{"type":"Feature","properties":{},"geometry":null}"#);
		assert!(null.contains("'geometry' is null"), "{null}");
		let missing = parse(r#"{"type":"Feature","properties":{}}"#);
		assert!(missing.contains("missing 'geometry'"), "{missing}");
		assert!(parse_geojson(r#"{"type":"Feature","properties":{}}"#).is_err());
	}

	/// Writers that sort their keys put `type` last.
	#[rstest::rstest]
	#[case::collection(r#"{"crs":null,"features":[],"name":"a","type":"FeatureCollection"}"#, 0)]
	#[case::feature(
		r#"{"geometry":{"coordinates":[1,2],"type":"Point"},"properties":{},"type":"Feature"}"#,
		1
	)]
	#[case::geometry(r#"{"coordinates":[1,2],"type":"Point"}"#, 1)]
	fn the_root_type_can_come_last(#[case] json: &str, #[case] count: usize) -> Result<()> {
		assert_eq!(parse_geojson(json)?.features.len(), count);
		Ok(())
	}

	#[rstest::rstest]
	#[case::topology(r#"{"type":"Topology"}"#, "unsupported type 'Topology'")]
	#[case::geometry_collection(
		r#"{"type":"GeometryCollection","geometries":[]}"#,
		"unsupported type 'GeometryCollection'"
	)]
	#[case::other_type_with_features(r#"{"features":[],"type":"Topology"}"#, "type must be 'FeatureCollection'")]
	#[case::no_type(r#"{"name":"a"}"#, "must have a 'type'")]
	#[case::no_object("[1]", "expected '{'")]
	#[case::cut_short(r#"{"name":"a""#, "unexpected end")]
	fn any_other_root_is_refused(#[case] json: &str, #[case] expected: &str) {
		let Err(err) = parse_geojson(json) else {
			panic!("{json} should be refused");
		};
		let msg = format!("{err:#}");
		assert!(msg.contains(expected), "{msg}");
	}

	/// A single Feature or geometry is held to the same `crs` rule as a collection,
	/// wherever the member stands.
	#[test]
	fn a_non_wgs84_crs_is_refused_on_every_root() -> Result<()> {
		let feature = format!(r#""type":"Feature","properties":{{}},"geometry":{{{POLYGON}}}"#);
		for root in [r#""type":"FeatureCollection","features":[]"#, &feature, POLYGON] {
			let with_crs = |name: &str| {
				let crs = format!(r#""crs":{{"type":"name","properties":{{"name":"{name}"}}}}"#);
				[format!("{{{crs},{root}}}"), format!("{{{root},{crs}}}")]
			};
			for json in with_crs("EPSG:25832") {
				let Err(err) = parse_geojson(&json) else {
					panic!("{json} should be refused");
				};
				let msg = format!("{err:#}");
				assert!(msg.contains("only WGS84 lon/lat is supported"), "{json}: {msg}");
			}
			for json in with_crs("EPSG:4326") {
				parse_geojson(&json).map_err(|e| e.context(format!("{json} should be accepted")))?;
			}
		}
		Ok(())
	}

	/// A `crs` member naming a projection other than WGS84 is refused.
	///
	/// RFC 7946 deleted `crs`, but ogr2ogr's pre-2016 output and ArcGIS exports
	/// still write it, and when they do it is telling the truth about the file.
	/// Accepting it silently is how projected data used to get as far as the tile
	/// cover before failing for an unrelated-looking reason.
	#[test]
	fn a_non_wgs84_crs_member_is_refused() {
		for crs in [
			r#"{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::25832"}}"#,
			r#"{"type":"name","properties":{"name":"EPSG:3857"}}"#,
			r#"{"type":"EPSG","properties":{"code":25832}}"#,
			r#""EPSG:25832""#,
		] {
			let json = format!(r#"{{"type":"FeatureCollection","crs":{crs},"features":[]}}"#);
			let msg = match parse_geojson(&json) {
				Ok(_) => panic!("{crs} should have been refused"),
				Err(err) => format!("{err:#}"),
			};
			assert!(msg.contains("only WGS84 lon/lat is supported"), "{crs}: {msg}");
		}
	}

	/// The spellings that do mean WGS84 keep working, in every form writers use.
	#[test]
	fn the_wgs84_crs_spellings_are_accepted() -> Result<()> {
		for crs in [
			r#"{"type":"name","properties":{"name":"urn:ogc:def:crs:OGC:1.3:CRS84"}}"#,
			r#"{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::4326"}}"#,
			r#"{"type":"name","properties":{"name":"EPSG:4326"}}"#,
			r#"{"type":"EPSG","properties":{"code":4326}}"#,
			r#"{"type":"name","properties":{"name":"http://www.opengis.net/gml/srs/epsg.xml#4326"}}"#,
			r#""CRS84""#,
			"null",
		] {
			let json = format!(r#"{{"type":"FeatureCollection","crs":{crs},"features":[]}}"#);
			parse_geojson(&json).map_err(|e| e.context(format!("{crs} should be accepted")))?;
		}
		Ok(())
	}

	/// A `crs` member we cannot read is a warning, not an error.
	///
	/// A `link` CRS points at a document this reader will not fetch, and writers
	/// invent shapes. Refusing what we merely failed to understand would reject
	/// valid files; the coordinate range check still catches the cases that make
	/// a practical difference.
	#[test]
	fn an_uninterpretable_crs_member_is_tolerated() -> Result<()> {
		for crs in [
			r#"{"type":"link","properties":{"href":"http://example.com/crs.wkt","type":"esriwkt"}}"#,
			r#"{"type":"name"}"#,
			"42",
		] {
			let json = format!(r#"{{"type":"FeatureCollection","crs":{crs},"features":[]}}"#);
			parse_geojson(&json).map_err(|e| e.context(format!("{crs} should be tolerated")))?;
		}
		Ok(())
	}

	#[test]
	fn test_parse_geojson_valid_feature_collection() -> Result<()> {
		let json = r#"{
			"type": "FeatureCollection",
			"features": [
				{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{"p":"v"}}
			]
		}"#;

		let collection = parse_geojson(json)?;
		assert_eq!(collection.features.len(), 1);

		let feature = &collection.features[0];
		assert_eq!(type_name(&feature.geometry), "Point");
		if let Geometry::Point(coords) = &feature.geometry {
			assert_relative_eq!(coords.x(), 1.0);
			assert_relative_eq!(coords.y(), 2.0);
		}
		assert_eq!(feature.properties.get("p"), Some(&GeoValue::String("v".to_string())));

		Ok(())
	}

	#[test]
	fn test_parse_geojson_invalid_type() {
		let json = r#"
        {
            "type": "InvalidCollection",
            "features": []
        }
        "#;

		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_missing_geometry() {
		let json = r#"
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": { "prop0": "value0" }
                }
            ]
        }
        "#;

		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_empty_features() -> Result<()> {
		let json = r#"
        {
            "type": "FeatureCollection",
            "features": []
        }
        "#;

		let collection = parse_geojson(json)?;
		assert!(collection.features.is_empty());

		Ok(())
	}

	#[test]
	fn test_parse_geojson_invalid_json() {
		let json = r#"
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [102.0, 0.5] },
                    "properties": { "prop0": "value0" }
                },
            ]
        "#; // Note the trailing comma and unclosed brace

		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_with_id() -> Result<()> {
		let json = r#"
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "id": "feature1",
                    "geometry": { "type": "Point", "coordinates": [102.0, 0.5] },
                    "properties": { "prop0": "value0" }
                }
            ]
        }
        "#;

		let collection = parse_geojson(json)?;
		assert_eq!(collection.features.len(), 1);

		let feature = &collection.features[0];
		assert_eq!(feature.id, Some(GeoValue::String("feature1".to_string())));

		Ok(())
	}

	#[test]
	fn test_parse_geojson_numeric_id() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","id":123,
			"geometry":{"type":"Point","coordinates":[1,2]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(collection.features[0].id, Some(GeoValue::UInt(123)));
		Ok(())
	}

	/// Arrays and objects are valid property values too, and vector tiles can only
	/// store them as text.
	#[rstest::rstest]
	#[case::array(r#"["a", 1, null]"#, r#"["a",1,null]"#)]
	#[case::empty_array("[]", "[]")]
	#[case::object(r#"{ "x": { "y": [true, 0.5] } }"#, r#"{"x":{"y":[true,0.5]}}"#)]
	#[case::escapes(r#"["say \"hi\"", "ä"]"#, r#"["say \"hi\"","ä"]"#)]
	fn nested_property_values_become_json_text(#[case] value: &str, #[case] expected: &str) -> Result<()> {
		let json = format!(
			r#"{{"type":"Feature","geometry":{{"type":"Point","coordinates":[0,0]}},"properties":{{"before":1,"nested":{value},"after":2}}}}"#
		);
		let properties = &parse_geojson(&json)?.features[0].properties;
		assert_eq!(properties.get("nested"), Some(&GeoValue::from(expected)));
		assert_eq!(properties.get("before"), Some(&GeoValue::from(1u64)));
		assert_eq!(properties.get("after"), Some(&GeoValue::from(2u64)));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_boolean_null_properties() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{"b":true,"n":null}
		}]}"#;
		let collection = parse_geojson(json)?;
		let props = &collection.features[0].properties;
		assert_eq!(props.get("b"), Some(&GeoValue::Bool(true)));
		assert_eq!(props.get("n"), Some(&GeoValue::Null));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_line_string() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"LineString","coordinates":[[0,0],[1,1]]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(type_name(&collection.features[0].geometry), "LineString");
		Ok(())
	}

	#[test]
	fn test_parse_geojson_polygon() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(type_name(&collection.features[0].geometry), "Polygon");
		Ok(())
	}

	#[test]
	fn test_parse_geojson_multipoint() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"MultiPoint","coordinates":[[1,2],[3,4]]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(type_name(&collection.features[0].geometry), "MultiPoint");
		Ok(())
	}

	#[test]
	fn test_parse_geojson_multilinestring() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"MultiLineString","coordinates":[[[0,0],[1,1]],[[2,2],[3,3]]]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(type_name(&collection.features[0].geometry), "MultiLineString");
		Ok(())
	}

	#[test]
	fn test_parse_geojson_multipolygon() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,1],[0,0]]]]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(type_name(&collection.features[0].geometry), "MultiPolygon");
		Ok(())
	}

	#[test]
	fn test_parse_geojson_unknown_geometry_type_feature() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Unknown","coordinates":[0,0]},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_number_variants() -> Result<()> {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		let cases = vec![
			("123", GeoValue::UInt(123)),
			("-456", GeoValue::Int(-456)),
			("47.11", GeoValue::from(47.11_f64)),
		];
		for (input, expected) in cases {
			let mut iter = ByteIterator::from_reader(Cursor::new(input), true);
			let result = parse_geojson_number(&mut iter)?;
			assert_eq!(result, expected, "input: {input}");
		}
		// Error cases
		for input in &["1.2.3", "abc"] {
			let mut iter = ByteIterator::from_reader(Cursor::new(input), true);
			assert!(parse_geojson_number(&mut iter).is_err(), "{input} should error");
		}
		Ok(())
	}

	#[test]
	fn test_parse_geojson_false_boolean() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{"flag":false}
		}]}"#;
		let collection = parse_geojson(json)?;
		let props = &collection.features[0].properties;
		assert_eq!(props.get("flag"), Some(&GeoValue::Bool(false)));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_negative_number_property() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{"val":-42}
		}]}"#;
		let collection = parse_geojson(json)?;
		let props = &collection.features[0].properties;
		assert_eq!(props.get("val"), Some(&GeoValue::Int(-42)));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_float_property() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{"val":47.11}
		}]}"#;
		let collection = parse_geojson(json)?;
		let props = &collection.features[0].properties;
		assert_eq!(props.get("val"), Some(&GeoValue::Double(47.11)));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_missing_feature_type() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"geometry":{"type":"Point","coordinates":[0,0]},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_missing_geometry_type() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"coordinates":[0,0]},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_missing_coordinates() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point"},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_empty_coordinates_array() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"LineString","coordinates":[]},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_three_dimensional_point_drops_altitude() {
		// RFC 7946 §3.1.1 allows an optional 3rd element (altitude). We're
		// 2D-only, so the altitude is silently dropped.
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[1,2,3]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json).expect("3D point should parse");
		match &collection.features[0].geometry {
			Geometry::Point(p) => assert!((p.x() - 1.0).abs() < 1e-9 && (p.y() - 2.0).abs() < 1e-9),
			other => panic!("expected Point, got {other:?}"),
		}
	}

	#[test]
	fn test_parse_geojson_null_altitude_tolerated() {
		// Real-world feeds (e.g. USGS earthquakes) emit `null` as altitude when
		// the value is unknown. Tolerate it.
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[1,2,null]},"properties":{}
		}]}"#;
		parse_geojson(json).expect("null altitude should parse");
	}

	#[test]
	fn test_parse_geojson_null_lon_or_lat_errors() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[null,2]},"properties":{}
		}]}"#;
		assert!(parse_geojson(json).is_err());
	}

	#[test]
	fn test_parse_geojson_single_point_dimension() {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[1]},"properties":{}
		}]}"#;
		let result = parse_geojson(json);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_unknown_members_ignored() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"name":"test",
		"crs":{"type":"name","properties":{}},
		"features":[{
			"type":"Feature",
			"extra":"ignored",
			"geometry":{"type":"Point","coordinates":[1,2],"bbox":[1,2,1,2]},
			"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		assert_eq!(collection.features.len(), 1);
		Ok(())
	}

	fn parse_value_str(json: &str) -> Result<GeoValue> {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		parse_geojson_value(&mut ByteIterator::from_reader(Cursor::new(json.to_string()), true))
	}

	fn parse_id_str(json: &str) -> Result<GeoValue> {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		parse_geojson_id(&mut ByteIterator::from_reader(Cursor::new(json.to_string()), true))
	}

	/// Any JSON number parses: exponents and integers beyond 64 bits used to
	/// be refused, which refused the whole file.
	#[test]
	fn test_parse_geojson_any_number() -> Result<()> {
		assert_eq!(parse_value_str("1e5")?, GeoValue::Double(100_000.0));
		assert_eq!(parse_value_str("-2.5E-3")?, GeoValue::Double(-0.0025));
		assert_eq!(parse_value_str("42")?, GeoValue::UInt(42));
		assert_eq!(parse_value_str("-42")?, GeoValue::Int(-42));
		assert_eq!(
			parse_value_str("18446744073709551616")?,
			GeoValue::Double(18_446_744_073_709_551_616.0)
		);
		assert_eq!(
			parse_value_str("-9223372036854775809")?,
			GeoValue::Double(-9_223_372_036_854_775_809.0)
		);
		assert!(parse_value_str("1e999").is_err());
		Ok(())
	}

	/// RFC 7946 allows any number as an id. A non-negative integer stays one;
	/// the rest are kept as parsed, for the MVT encoder to leave out.
	#[test]
	fn test_parse_geojson_any_numeric_id() -> Result<()> {
		assert_eq!(parse_id_str("7")?, GeoValue::UInt(7));
		assert_eq!(parse_id_str("-7")?, GeoValue::Int(-7));
		assert_eq!(parse_id_str("7.5")?, GeoValue::Double(7.5));
		assert_eq!(parse_id_str("1e3")?, GeoValue::Double(1000.0));
		Ok(())
	}

	#[test]
	fn test_parse_geojson_invalid_id_character() {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		let mut iter = ByteIterator::from_reader(Cursor::new("[1,2]"), true);
		let result = parse_geojson_id(&mut iter);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_invalid_value_character() {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		let mut iter = ByteIterator::from_reader(Cursor::new("x"), true);
		let result = parse_geojson_value(&mut iter);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_invalid_coordinate_character() {
		use std::io::Cursor;

		use versatiles_core::byte_iterator::ByteIterator;
		let mut iter = ByteIterator::from_reader(Cursor::new("\"invalid\""), true);
		let result = parse_geojson_coordinates(&mut iter);
		assert!(result.is_err());
	}

	#[test]
	fn test_parse_geojson_negative_float_coordinates() -> Result<()> {
		let json = r#"{
		"type":"FeatureCollection",
		"features":[{
			"type":"Feature","geometry":{"type":"Point","coordinates":[-1.5,-2.5]},"properties":{}
		}]}"#;
		let collection = parse_geojson(json)?;
		if let Geometry::Point(coords) = &collection.features[0].geometry {
			assert_relative_eq!(coords.x(), -1.5);
			assert_relative_eq!(coords.y(), -2.5);
		}
		Ok(())
	}
}

#[cfg(test)]
mod coordinate_depth_tests {
	use std::io::Cursor;

	use super::*;

	fn feature_with_coordinates(depth: usize) -> String {
		format!(
			r#"{{"type":"Feature","properties":{{}},"geometry":{{"type":"Point","coordinates":{}1,2{}}}}}"#,
			"[".repeat(depth),
			"]".repeat(depth)
		)
	}

	/// The depth check used to sit on the way *out* of the recursion, so it
	/// could only report a depth the parser had already descended. A
	/// newline-delimited feature of 200,000 `[` exhausted the stack and aborted
	/// — and this path calls the feature parser directly, so the document
	/// parser's own depth limit never applies to it.
	#[test]
	fn deeply_nested_coordinates_are_refused_not_fatal() {
		let line = feature_with_coordinates(200_000);
		let mut iter = ByteIterator::from_reader(Cursor::new(line), true);

		let error = parse_geojson_feature(&mut iter).expect_err("nesting this deep must be refused");
		assert!(
			format!("{error:#}").contains("nested too deep"),
			"unhelpful message: {error:#}"
		);
	}

	/// The deepest shape RFC 7946 defines is a MultiPolygon, four levels, and
	/// it must still parse.
	#[test]
	fn a_multipolygon_still_parses() {
		let line = r#"{"type":"Feature","properties":{},"geometry":{"type":"MultiPolygon",
			"coordinates":[[[[0,0],[1,0],[1,1],[0,0]]]]}}"#;
		let mut iter = ByteIterator::from_reader(Cursor::new(line), true);

		assert!(parse_geojson_feature(&mut iter).is_ok());
	}

	/// A plain point is unaffected.
	#[test]
	fn a_point_still_parses() {
		let mut iter = ByteIterator::from_reader(Cursor::new(feature_with_coordinates(1)), true);
		assert!(parse_geojson_feature(&mut iter).is_ok());
	}
}
