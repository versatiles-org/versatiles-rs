//! This module defines the `TileJSON` struct, representing a `TileJSON` object and its fields.
//!
//! A `TileJSON` can contain:
//! - An optional geographic bounding box, `[west, south, east, north]`.
//! - An optional geographic center, `[longitude, latitude, zoom_level]`.
//! - Additional `TileJSON` key-value pairs in [`TileJsonValues`].
//! - A collection of vector layers defined.
//!
//! Methods are provided to parse from JSON, merge with other `TileJSON` objects,
//! and validate according to the `TileJSON` 3.0.0 specification.
//!
//! # Example
//! ```rust
//! # use versatiles_core::TileJSON;
//! # async fn example() -> Result<(), anyhow::Error> {
//! let json_text = r#"
//!   {
//!     "tilejson": "3.0.0",
//!     "bounds": [-180, -90, 180, 90],
//!     "center": [0.0, 0.0, 3.0]
//!   }
//! "#;
//!
//! // Parse from JSON string
//! let tilejson = TileJSON::try_from(json_text)?;
//!
//! // Convert back to JSON string or Blob
//! let json_string = tilejson.stringify();
//! let json_blob = tilejson.as_blob();
//! # Ok(())
//! # }
//! ```

use std::fmt::Debug;

use anyhow::{Ok, Result, anyhow, ensure};
use regex::Regex;

use super::{TileJsonValues, VectorLayers};
use crate::{
	Blob, GeoBBox, GeoCenter, PyramidInfo, TileFormat, TileSchema, TileSize, TileType,
	json::{JsonObject, JsonValue, parse_json_str},
};

/// A struct representing a `TileJSON` object.
///
/// # Fields
/// - `bounds`: An optional geographic bounding box (`[west, south, east, north]`).
/// - `center`: An optional geographic center (`[lon, lat, zoom]`).
/// - `values`: A flexible map of additional `TileJSON` key-value pairs.
/// - `vector_layers`: A structured set of vector layer definitions.
#[derive(Clone, PartialEq, Default)]
pub struct TileJSON {
	/// Geographic bounding box. If `Some`, `[west, south, east, north]`.
	pub bounds: Option<GeoBBox>,
	/// Geographic center. If `Some`, `[longitude, latitude, zoom_level]`.
	pub center: Option<GeoCenter>,
	/// Additional key-value pairs not explicitly tracked by this struct.
	pub values: TileJsonValues,
	/// The collection of vector layers, if any.
	pub vector_layers: VectorLayers,
	/// Optional tile content type derived from format (raster/vector/unknown).
	pub tile_type: Option<TileType>,
	/// Optional tile format (e.g., "image/png", "application/x-protobuf").
	pub tile_format: Option<TileFormat>,
	/// Optional tile schema describing the expected layer/attribute structure.
	pub tile_schema: Option<TileSchema>,
	/// Optional tile size in pixels (typically 256 or 512).
	pub tile_size: Option<TileSize>,
}

impl TileJSON {
	// -------------------------------------------------------------------------
	// Creation and Parsing
	// -------------------------------------------------------------------------

	/// Constructs a `TileJSON` by reading from a [`JsonObject`].
	///
	/// Special keys recognized:
	/// - `"bounds"`: Interpreted as a [`GeoBBox`].
	/// - `"center"`: Interpreted as a [`GeoCenter`].
	/// - `"vector_layers"`: Interpreted as vector layers.
	/// - `"tile_type"`: Interpreted as [`TileType`].
	/// - `"tile_format"`: Interpreted as [`TileFormat`] (MIME-like strings).
	/// - `"tile_schema"`: Interpreted as [`TileSchema`].
	/// - `"tile_size"`: Interpreted as [`TileSize`].
	/// - Any other key is stored in `self.values`.
	///
	/// The four `tile_*` keys are optional extensions, so a value that cannot
	/// be read is logged and dropped rather than failing the whole document.
	///
	/// # Errors
	/// Returns an error if:
	/// - A known key other than the `tile_*` extensions is present but invalid
	///   (e.g., non-numeric bounds).
	/// - Vector layers fail to parse.
	pub fn from_object(object: &JsonObject) -> Result<TileJSON> {
		let mut r = TileJSON::default();
		for (k, v) in object.iter() {
			match k.as_str() {
				"bounds" => {
					// Parse `[west, south, east, north]`
					r.bounds = Some(GeoBBox::try_from(v.as_array()?.as_number_vec()?)?);
				}
				"center" => {
					// Parse `[lon, lat, zoom]`
					r.center = Some(GeoCenter::try_from(v.as_array()?.as_number_vec()?)?);
				}
				"vector_layers" => {
					r.vector_layers =
						VectorLayers::from_json(v).map_err(|e| anyhow!("Failed to parse 'vector_layers': {e}"))?;
				}
				"tile_type" => {
					r.tile_type = optional_extension(k, v.as_str().and_then(TileType::try_from));
				}
				"tile_format" => {
					r.tile_format = optional_extension(k, v.as_str().and_then(TileFormat::try_from_mime));
				}
				"tile_schema" => {
					r.tile_schema = optional_extension(k, v.as_str().and_then(TileSchema::try_from));
				}
				"tile_size" => {
					r.tile_size = optional_extension(k, v.as_number().and_then(TileSize::try_from));
				}
				_ => {
					// Everything else goes into `values`
					r.values.insert(k, v)?;
				}
			}
		}

		Ok(r)
	}

	/// Converts this `TileJSON` into a [`JsonObject`].
	///
	/// This object includes both:
	/// - Known fields (`"bounds"`, `"center"`, `"vector_layers"`)
	/// - Additional key-value pairs from `self.values`.
	///
	/// # Examples
	/// ```
	/// # use versatiles_core::TileJSON;
	/// # let tj = TileJSON::default();
	/// let json_obj = tj.as_object();
	/// ```
	#[must_use]
	pub fn as_object(&self) -> JsonObject {
		let mut obj = JsonObject::default();
		// Copy all `values` first
		for (k, v) in self.values.iter_json_values() {
			obj.set(&k, v);
		}

		let round = |x: &f64| (x * 1e6).round() / 1e6;
		let round_vec = |x: &Vec<f64>| x.iter().map(round).collect::<Vec<_>>();

		// Overwrite with known fields
		obj.set_optional("bounds", &self.bounds.map(|v| round_vec(&v.as_vec())));
		obj.set_optional("center", &self.center.map(|v| round_vec(&v.as_vec())));
		obj.set_optional("vector_layers", &self.vector_layers.as_json_value_option());
		obj.set_optional("tile_type", &self.tile_type.map(|v| v.to_string()));
		obj.set_optional("tile_format", &self.tile_format.map(|v| v.as_mime_str().to_string()));
		obj.set_optional("tile_schema", &self.tile_schema.as_ref().map(ToString::to_string));
		obj.set_optional("tile_size", &self.tile_size.map(|v| v.size()));

		// MapLibre takes a vector source's `encoding` from its TileJSON, and
		// decodes the tiles as MLT only when it says "mlt" (#111). It follows
		// from the tile format, so it is set from that, and a stale "mlt" kept
		// from before a conversion to MVT is dropped.
		match self.tile_format {
			Some(TileFormat::MLT) => obj.set("encoding", "mlt"),
			Some(TileFormat::MVT) if obj.string("encoding").ok().flatten().as_deref() == Some("mlt") => {
				obj.0.remove("encoding");
			}
			_ => {}
		}
		obj
	}

	/// This TileJSON as a JSON value, ready to serialize.
	#[must_use]
	pub fn as_json_value(&self) -> JsonValue {
		JsonValue::Object(self.as_object())
	}

	// -------------------------------------------------------------------------
	// Conversions
	// -------------------------------------------------------------------------

	/// Returns a `Blob` containing the JSON string representation.
	#[must_use]
	pub fn as_blob(&self) -> Blob {
		Blob::from(self.stringify())
	}

	/// Pretty-prints this `TileJSON` into multiple lines with a maximum width.
	///
	/// This is useful for CLI or log output where compact, readable wrapping is preferred.
	///
	/// # Arguments
	/// * `max_width` — Target maximum line width. Long values may still exceed it.
	///
	/// # Returns
	/// A vector of lines representing the pretty-printed JSON.
	pub fn to_pretty_lines(&self, max_width: usize) -> Vec<String> {
		self
			.as_object()
			.stringify_pretty_multi_line(max_width, 0)
			.split('\n')
			.map(String::from)
			.collect()
	}

	// -------------------------------------------------------------------------
	// Pyramid Integration
	// -------------------------------------------------------------------------

	/// Updates this `TileJSON` based on any type implementing [`PyramidInfo`],
	/// using pyramid values only as fallback.
	///
	/// - Sets `bounds` from the pyramid only if `self.bounds` is `None`.
	/// - Sets `minzoom` from the pyramid.
	/// - Sets `maxzoom` from the pyramid.
	///
	/// Any type implementing [`PyramidInfo`] can be passed here (e.g. [`crate::TilePyramid`]).
	pub fn update_from_pyramid<P: PyramidInfo>(&mut self, pyramid: &P) {
		if self.bounds.is_none() {
			self.bounds = pyramid.geo_extent();
		}

		if let Some(z) = pyramid.level_min() {
			self.set_zoom_min(z);
		}

		if let Some(z) = pyramid.level_max() {
			self.set_zoom_max(z);
		}
	}

	// -------------------------------------------------------------------------
	// Getter / Setter Utilities
	// -------------------------------------------------------------------------

	/// Retrieves a `String` value from `self.values` by `key`, if present and a string.
	#[must_use]
	pub fn string(&self, key: &str) -> Option<String> {
		self.values.string(key)
	}

	/// Retrieves a string slice from `self.values` by `key`, if present and a string.
	#[must_use]
	pub fn str(&self, key: &str) -> Option<&str> {
		self.values.str(key)
	}

	/// Retrieves an `i64` value from `self.values` by `key`, if present and an integer.
	#[must_use]
	pub fn integer(&self, key: &str) -> Option<i64> {
		self.values.integer(key)
	}

	/// Removes the value associated with `key` from `self.values`, returning `true` if it was present.
	pub fn remove(&mut self, key: &str) -> bool {
		self.values.remove(key)
	}

	/// Inserts or updates a byte (`u8`) value in `self.values`.
	pub fn set_byte(&mut self, key: &str, value: u8) -> Result<()> {
		self.values.insert(key, &JsonValue::from(value))
	}

	/// Inserts or updates a list of strings in `self.values`.
	pub fn set_list(&mut self, key: &str, value: Vec<String>) -> Result<()> {
		self.values.insert(key, &JsonValue::from(value))
	}

	/// Inserts or updates a string in `self.values`.
	pub fn set_string(&mut self, key: &str, value: &str) -> Result<()> {
		self.values.insert(key, &JsonValue::from(value))
	}

	/// Parses and sets vector layers from a [`JsonValue`].
	///
	/// # Errors
	/// Returns an error if the `JsonValue` cannot be converted into `VectorLayers`.
	pub fn set_vector_layers(&mut self, json: &JsonValue) -> Result<()> {
		self.vector_layers = VectorLayers::from_json(json).map_err(|e| anyhow!("Failed to parse vector layers: {e}"))?;
		Ok(())
	}

	// -------------------------------------------------------------------------
	// Bounds and Zoom Limits
	// -------------------------------------------------------------------------

	/// Intersects existing `self.bounds` with the given `GeoBBox` or sets it if none exists.
	///
	/// # Examples
	/// ```
	/// # use versatiles_core::{TileJSON, GeoBBox};
	/// let mut tj = TileJSON::default();
	/// tj.limit_bbox(GeoBBox::new(-180.0, -90.0, 0.0, 10.0).unwrap());
	/// // If `tj.bounds` was None, now it's set; otherwise they are intersected.
	/// ```
	pub fn limit_bbox(&mut self, bbox: GeoBBox) {
		if let Some(ref mut b) = self.bounds {
			b.intersect(&bbox);
		} else {
			self.bounds = Some(bbox);
		}
	}

	/// The declared `minzoom`, if it is present and fits in a `u8`.
	///
	/// This is what the source *claims*; the tile pyramid is what it holds.
	#[must_use]
	pub fn zoom_min(&self) -> Option<u8> {
		self.values.integer("minzoom").and_then(|z| u8::try_from(z).ok())
	}

	/// Sets the `minzoom` value to `z`.
	///
	/// # Examples
	/// ```
	/// # use versatiles_core::TileJSON;
	/// # let mut tj = TileJSON::default();
	/// tj.set_zoom_min(5);
	/// // minzoom is now 5
	/// ```
	pub fn set_zoom_min(&mut self, z: u8) {
		self.values.set("minzoom", z);
	}

	/// The declared `maxzoom`, if it is present and fits in a `u8`.
	#[must_use]
	pub fn zoom_max(&self) -> Option<u8> {
		self.values.integer("maxzoom").and_then(|z| u8::try_from(z).ok())
	}

	/// Sets the `maxzoom` value to `z`.
	///
	/// # Examples
	/// ```
	/// # use versatiles_core::TileJSON;
	/// # let mut tj = TileJSON::default();
	/// tj.set_zoom_max(10);
	/// // maxzoom is now 10
	/// ```
	pub fn set_zoom_max(&mut self, z: u8) {
		self.values.set("maxzoom", z);
	}

	/// Records the tile's pixel size. Errors unless `size` is a supported
	/// [`TileSize`].
	pub fn set_tile_size(&mut self, size: u32) -> Result<()> {
		self.tile_size = Some(TileSize::try_from(size)?);
		Ok(())
	}

	// -------------------------------------------------------------------------
	// Merging
	// -------------------------------------------------------------------------

	/// Value keys that are **combined** (unioned) when merging instead of being
	/// overwritten, paired with the separator used to join them. This keeps every
	/// source's credit/description when several tilesets are merged — overwriting
	/// `attribution` in particular would silently drop required source credits.
	const COMBINE_SEPARATORS: &'static [(&'static str, &'static str)] =
		&[("attribution", ATTRIBUTION_SEPARATOR), ("description", "\n")];

	/// Value keys that are **dropped** when merging, because they describe where
	/// one particular source's tiles live and a merged tileset is not served
	/// from there.
	///
	/// Keeping them is worse than losing them: `tiles` is the URL template a
	/// client fetches from, so inheriting the first source's would point every
	/// request at one of the inputs rather than at the merged result. `data` and
	/// `grids` are the same shape of claim. Whatever sets these for the combined
	/// tileset — a server, or a `meta_update` — knows the answer; merging does
	/// not.
	const SOURCE_SPECIFIC_KEYS: &'static [&'static str] = &["tiles", "data", "grids"];

	/// Merges several `TileJSON`s into one, in iteration order.
	///
	/// This is the primitive that [`merge`](Self::merge) delegates to; prefer it
	/// when combining the metadata of multiple sources (e.g. multi-source `from_`
	/// pipeline operations) so the call sites don't need their own merge loop.
	///
	/// Merge rules: see [`merge`](Self::merge). `tile_type` / `tile_format` /
	/// `tile_schema` / `tile_size` are **not** derived here — those come from the
	/// source's [`TileSourceMetadata`](crate) and are applied separately.
	///
	/// # Errors
	/// Propagates any error from the underlying pairwise merge.
	pub fn merge_all<'a, I>(items: I) -> Result<TileJSON>
	where
		I: IntoIterator<Item = &'a TileJSON>,
	{
		let mut merged = TileJSON::default();
		for item in items {
			merged.merge(item)?;
		}
		Ok(merged)
	}

	/// Applies `other` on top of this `TileJSON`: every key `other` carries
	/// replaces the one here, and keys it does not carry are left alone.
	///
	/// This is the *override* direction, and it is deliberately not
	/// [`merge`](Self::merge). The two answer different questions and the same
	/// input should give different answers:
	///
	/// - `merge` combines tilesets that are **peers**. Nothing there is more
	///   authoritative than anything else, so bounds widen, zoom ranges widen,
	///   and credits accumulate.
	/// - `overlay` applies something a caller wrote **about** a tileset, which
	///   is authoritative by construction. `meta_update` is the caller: a user
	///   writing `tilejson_update={"description":"…"}` means that description,
	///   not that description appended to the old one.
	///
	/// Sharing one function between the two is what made
	/// `tilejson_update={"description":"new"}` produce `"old\nnew"`, against the
	/// operation's own documentation, and what let a small overlay's `name`
	/// replace a base tileset's when the two were merged as peers (#276).
	///
	/// `bounds` and the zoom range override here rather than widening — an
	/// update that cannot narrow a range is not an override — which is also how
	/// `meta_update`'s separate `bounds` and `minzoom` parameters already
	/// behave.
	///
	/// `vector_layers` keeps [`VectorLayers::merge`] semantics: layers named in
	/// `other` replace the ones here, layers it does not name are kept. Dropping
	/// unnamed layers would make every update have to restate all of them.
	///
	/// Not touched: `tile_type`, `tile_format`, `tile_schema` and `tile_size`.
	/// Those describe the tiles themselves and come from the source's metadata
	/// (`TileSourceMetadata`, in `versatiles_container`), not from a TileJSON
	/// document.
	///
	/// # Errors
	/// May fail if inserting into `self.values` fails.
	pub fn overlay(&mut self, other: &TileJSON) -> Result<()> {
		if other.bounds.is_some() {
			self.bounds = other.bounds;
		}
		if other.center.is_some() {
			self.center = other.center;
		}

		// Every value, with no special cases: `attribution` and `description`
		// are combined by `merge` because no peer's credit may be lost, and
		// that reasoning does not apply to a value a caller wrote to replace
		// what is here.
		for (k, v) in other.values.iter_json_values() {
			self.values.insert(&k, &v)?;
		}

		self.vector_layers.merge(&other.vector_layers)?;
		Ok(())
	}

	/// Merges `other` into this `TileJSON` as a **peer**.
	///
	/// Neither side is authoritative, so nothing later overrules anything
	/// earlier. Use [`overlay`](Self::overlay) for the other direction, where a
	/// caller is deliberately replacing values.
	///
	/// 1. **`bounds`**: extended to cover both.
	/// 2. **`center`**: the first one set is kept.
	/// 3. **`minzoom` / `maxzoom`**: widened to the range covering both.
	/// 4. **`attribution` / `description`**: combined, de-duplicated, so no
	///    source's credit or text is lost.
	/// 5. **`tiles` / `data` / `grids`**: dropped. They name where *one* source's
	///    tiles live, so carrying either source's value onto a merged result
	///    would point readers at half the data (see `SOURCE_SPECIFIC_KEYS`).
	/// 6. **Every other value**: the first source to set it wins; sources that
	///    do not set it at all still contribute it.
	/// 7. **Vector layers**: unioned, layers with the same id merged.
	///
	/// Rule 6 is the one worth stating out loud. It used to be "last wins",
	/// which meant merging a small overlay into a base tileset replaced the
	/// base's `name`, `version` and `type` with the overlay's — a shipped
	/// tileset described itself as `Versatiles Landcover / overlay` because
	/// that was the second source in its pipeline (#276).
	///
	/// To merge more than two, use [`merge_all`](Self::merge_all).
	///
	/// # Errors
	/// May fail if inserting into `self.values` fails (e.g., invalid data).
	pub fn merge(&mut self, other: &TileJSON) -> Result<()> {
		// 1. Merge bounds
		if let Some(ob) = &other.bounds {
			self.bounds = match &self.bounds {
				Some(sb) => Some(sb.extended(ob)),
				None => Some(*ob),
			};
		}

		// 2. Center: the first source that has one keeps it.
		//
		// A center is a statement about which map this is — where a client
		// should open. Letting the last source win meant a small overlay merged
		// onto a base tileset moved the whole map to wherever that overlay
		// happened to sit (#276).
		if self.center.is_none() {
			self.center = other.center;
		}

		// 3. Merge minzoom/maxzoom
		if let Some(omin) = other.zoom_min() {
			let new_min = self.zoom_min().map_or(omin, |mz| mz.min(omin));
			self.set_zoom_min(new_min);
		}
		if let Some(omax) = other.zoom_max() {
			let new_max = self.zoom_max().map_or(omax, |mz| mz.max(omax));
			self.set_zoom_max(new_max);
		}

		// 4./5. Merge remaining values: combine the union-keys, keep the first
		// of everything else, drop the ones that describe a single source.
		let present: std::collections::BTreeSet<String> = self.values.iter_json_values().map(|(k, _)| k).collect();

		for (k, v) in other.values.iter_json_values() {
			// Already folded in above, as a range rather than a value.
			if k == "minzoom" || k == "maxzoom" {
				continue;
			}

			if Self::SOURCE_SPECIFIC_KEYS.contains(&k.as_str()) {
				continue;
			}

			if let Some((_, separator)) = Self::COMBINE_SEPARATORS.iter().find(|(key, _)| *key == k) {
				let current = self.values.string(&k);
				let addition = other.values.string(&k);
				let combined = if k == "attribution" {
					combine_attributions(current.as_deref(), addition.as_deref())
				} else {
					combine_values(current.as_deref(), addition.as_deref(), separator)
				};
				if let Some(combined) = combined {
					self.values.insert(&k, &JsonValue::from(combined.as_str()))?;
				}
				continue;
			}

			// First one wins. These identify the tileset — `name`, `version`,
			// `type`, and anything else a source chose to carry — and the
			// sources being merged are peers, so a later one has no claim to
			// rename what an earlier one already named. A key nobody has set
			// yet is still filled in from here.
			if !present.contains(&k) {
				self.values.insert(&k, &v)?;
			}
		}

		// Drop the source-specific keys, including any this side already had:
		// the result describes neither source's tile URLs.
		let mut dropped: Vec<&str> = Vec::new();
		for key in Self::SOURCE_SPECIFIC_KEYS {
			let was_here = self.values.remove(key);
			let was_there = other.values.str(key).is_some();
			if was_here || was_there {
				dropped.push(key);
			}
		}
		if !dropped.is_empty() {
			log::warn!(
				"merging tilesets dropped {}: these name where one source's tiles are served from, \
				 which cannot describe the merged result — set them with `meta_update` if a client needs them",
				dropped.join(", ")
			);
		}

		// 6. Merge vector_layers
		self.vector_layers.merge(&other.vector_layers)?;
		Ok(())
	}

	// -------------------------------------------------------------------------
	// Validation
	// -------------------------------------------------------------------------

	/// Validates basic fields according to the `TileJSON` 3.0.0 specification.
	///
	/// Checks:
	/// - `"tilejson"` pattern `^[123]\.[012]\.[01]$`
	/// - optional lists and strings are valid if present
	/// - optional numeric fields (bounds, center) are in valid ranges
	fn check_basics(&self) -> Result<()> {
		// 3.1 tilejson - required
		let version = self
			.values
			.string("tilejson")
			.ok_or_else(|| anyhow!("Missing tilejson"))?;
		ensure!(
			Regex::new(r"^[123]\.[012]\.[01]$")?.is_match(&version),
			"Invalid tilejson version"
		);

		// 3.2 tiles - optional
		self.values.check_optional_list("tiles")?;
		// 3.3 vector_layers handled separately in `check_vector` or `check_raster`.

		// 3.4 attribution - optional
		self.values.check_optional_string("attribution")?;

		// 3.6 center - optional
		if let Some(c) = self.center {
			c.check()?;
		}

		// 3.7 data - optional
		self.values.check_optional_list("data")?;

		// 3.8 description - optional
		self.values.check_optional_string("description")?;

		// 3.9 fillzoom - optional
		self.values.check_optional_integer("fillzoom")?;

		// 3.10 grids - optional
		self.values.check_optional_list("grids")?;

		// 3.11 legend - optional
		self.values.check_optional_string("legend")?;

		// 3.12 maxzoom - optional
		self.values.check_optional_integer("maxzoom")?;

		// 3.13 minzoom - optional
		self.values.check_optional_integer("minzoom")?;

		// 3.14 name - optional
		self.values.check_optional_string("name")?;

		// 3.15 scheme - optional
		self.values.check_optional_string("scheme")?;

		// 3.16 template - optional
		self.values.check_optional_string("template")?;

		// 3.17 version - optional
		if let Some(v) = self.values.string("version") {
			ensure!(
				Regex::new(r"^\d+\.\d+\.\d+$")?.is_match(&v),
				"version must look like '1.2.3', but is '{v}'"
			);
		}

		Ok(())
	}

	/// Validates that this `TileJSON` is correct for a **raster** tileset.
	///
	/// - Must pass `check_basics()`.
	/// - Must not have `vector_layers`.
	pub fn check_raster(&self) -> Result<()> {
		self.check_basics()?;
		ensure!(
			self.vector_layers.0.is_empty(),
			"Raster tilesets must not have 'vector_layers'"
		);
		Ok(())
	}

	/// Validates that this `TileJSON` is correct for a **vector** tileset.
	///
	/// - Must pass `check_basics()`.
	/// - Must have at least one `vector_layer`.
	/// - Layers themselves must pass checks.
	pub fn check_vector(&self) -> Result<()> {
		self.check_basics()?;
		ensure!(
			!self.vector_layers.0.is_empty(),
			"Vector tilesets must have 'vector_layers'"
		);
		self.vector_layers.check()
	}

	// -------------------------------------------------------------------------
	// Final Utilities
	// -------------------------------------------------------------------------

	/// Converts this `TileJSON` to a JSON string.
	#[must_use]
	pub fn stringify(&self) -> String {
		self.as_object().stringify()
	}

	/// Parses `TileJSON` from a blob or returns `TileJSON::default()` on failure.
	///
	/// Logs a warning with the parse error and falls back to a minimal default.
	///
	/// # Returns
	/// A valid `TileJSON` even if the input is invalid — including input that is
	/// not UTF-8 at all. Every container reader hands its metadata blob to this
	/// function, and that blob is whatever the file says it is, so "invalid" here
	/// has to mean arbitrary bytes rather than merely malformed JSON.
	#[must_use]
	pub fn try_from_blob_or_default(blob: &Blob) -> TileJSON {
		TileJSON::try_from(blob).unwrap_or_else(|e| {
			log::warn!("Failed to parse TileJSON: {e}");
			log::warn!("Use default TileJSON instead");
			TileJSON::default()
		})
	}
}

/// Keeps a parsed `tile_*` extension value, or logs why it was dropped.
///
/// The VersaTiles TileJSON extension adds no required fields, so a value this
/// version cannot read — a newer schema, an unusual media type — must not make
/// the whole document unreadable.
fn optional_extension<T>(key: &str, value: Result<T>) -> Option<T> {
	value.inspect_err(|e| log::warn!("ignoring TileJSON '{key}': {e}")).ok()
}

/// Combines two text values into a separator-joined union, skipping empty inputs
/// and not re-appending an `addition` that is already present as a segment of
/// `current`. Used by [`TileJSON::merge`] for `description`.
fn combine_values(current: Option<&str>, addition: Option<&str>, separator: &str) -> Option<String> {
	let current = current.map(str::trim).filter(|s| !s.is_empty());
	let addition = addition.map(str::trim).filter(|s| !s.is_empty());
	match (current, addition) {
		(None, None) => None,
		(Some(value), None) | (None, Some(value)) => Some(value.to_string()),
		(Some(current), Some(addition)) => {
			if current.split(separator).any(|segment| segment == addition) {
				Some(current.to_string())
			} else {
				Some(format!("{current}{separator}{addition}"))
			}
		}
	}
}

/// What separates the credits of an attribution.
const ATTRIBUTION_SEPARATOR: &str = " · ";

/// Adds the credits of `addition` to those of `current`, each only if it isn't
/// there yet, so that merging many sources lists every distinct credit once.
///
/// An attribution can itself hold several credits, so both are compared credit
/// by credit. Quotes don't count: `<a href='…'>` and `<a href="…">` are the same
/// link, and the one that came first is kept.
fn combine_attributions(current: Option<&str>, addition: Option<&str>) -> Option<String> {
	let normalized = |credit: &str| credit.replace('\'', "\"");
	let mut combined: Option<String> = None;
	for value in [current, addition].into_iter().flatten().map(str::trim) {
		let Some(text) = &mut combined else {
			// Taken as it is, whatever is in it.
			combined = Some(value.to_string()).filter(|value| !value.is_empty());
			continue;
		};
		let mut present: Vec<String> = text
			.split(ATTRIBUTION_SEPARATOR)
			.map(|credit| normalized(credit.trim()))
			.collect();
		for credit in value.split(ATTRIBUTION_SEPARATOR).map(str::trim) {
			let key = normalized(credit);
			if credit.is_empty() || present.contains(&key) {
				continue;
			}
			text.push_str(ATTRIBUTION_SEPARATOR);
			text.push_str(credit);
			present.push(key);
		}
	}
	combined
}

// ----------------------------------------------------------------------------
// Implementations for conversions
// ----------------------------------------------------------------------------

impl TryFrom<&str> for TileJSON {
	type Error = anyhow::Error;

	/// Parses a JSON string to build a `TileJSON`.
	///
	/// # Errors
	/// Returns an error if the JSON is invalid or doesn't map to a valid `TileJSON`.
	fn try_from(text: &str) -> Result<TileJSON> {
		let object = parse_json_str(text)?.into_object()?;
		TileJSON::from_object(&object)
	}
}

impl TryFrom<Vec<u8>> for TileJSON {
	type Error = anyhow::Error;

	fn try_from(blob: Vec<u8>) -> Result<TileJSON> {
		TileJSON::try_from(std::str::from_utf8(&blob)?)
	}
}

impl TryFrom<&String> for TileJSON {
	type Error = anyhow::Error;

	fn try_from(text: &String) -> Result<TileJSON> {
		TileJSON::try_from(text.as_str())
	}
}

impl TryFrom<&Blob> for TileJSON {
	type Error = anyhow::Error;

	fn try_from(blob: &Blob) -> Result<TileJSON> {
		// `try_as_str`, not `as_str`: a metadata blob comes from an untrusted
		// container, and the panicking variant would fire before the fallible
		// parse this signature promises.
		TileJSON::try_from(blob.try_as_str()?)
	}
}

impl From<TileJSON> for String {
	fn from(val: TileJSON) -> Self {
		val.stringify()
	}
}

impl From<TileJSON> for Blob {
	fn from(val: TileJSON) -> Self {
		Blob::from(val.stringify())
	}
}

impl From<&TileJSON> for Blob {
	fn from(val: &TileJSON) -> Self {
		Blob::from(val.stringify())
	}
}

impl Debug for TileJSON {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// Provide a short debug with JSON representation
		write!(f, "TileJSON({})", self.stringify())
	}
}

// ----------------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;

	use super::*;
	use crate::{TileBBox, TilePyramid};

	/// Creates a minimal valid `TileJSON` object in the form of `JsonObject`.
	fn make_test_json_object() -> JsonObject {
		let mut obj = JsonObject::default();
		// "tilejson" is required by the spec
		obj.set("tilejson", JsonValue::from("3.0.0"));
		// Minimal valid fields
		obj.set("bounds", JsonValue::from(vec![-180.0, -90.0, 180.0, 90.0]));
		obj.set("center", JsonValue::from(vec![0.0, 0.0, 3.0]));
		obj
	}

	#[test]
	fn should_parse_basic_tilejson_from_object() -> Result<()> {
		let obj = make_test_json_object();
		let tj = TileJSON::from_object(&obj)?;
		assert!(tj.bounds.is_some(), "Expected bounds to be set");
		assert!(tj.center.is_some(), "Expected center to be set");
		assert_eq!(tj.values.string("tilejson"), Some("3.0.0".to_string()));
		Ok(())
	}

	#[test]
	fn should_check_raster_tilejson_without_vector_layers() -> Result<()> {
		let obj = make_test_json_object();
		let tj = TileJSON::from_object(&obj)?;
		// Should pass as a raster tilejson
		assert!(tj.check_raster().is_ok());
		Ok(())
	}

	#[test]
	fn should_fail_check_vector_if_no_vector_layers() -> Result<()> {
		let obj = make_test_json_object();
		let tj = TileJSON::from_object(&obj)?;
		let result = tj.check_vector();
		assert!(result.is_err(), "Expected error if no vector layers");
		Ok(())
	}

	#[test]
	fn should_merge_minmaxzoom_correctly() -> Result<()> {
		let mut tj1 = TileJSON::default();
		tj1.set_zoom_min(5);
		tj1.set_zoom_max(15);

		let mut tj2 = TileJSON::default();
		tj2.set_zoom_min(2);
		tj2.set_zoom_max(20);

		tj1.merge(&tj2)?;
		// minzoom becomes min(5,2) => 2, maxzoom => max(15,20) => 20
		assert_eq!(tj1.zoom_min(), Some(2));
		assert_eq!(tj1.zoom_max(), Some(20));
		Ok(())
	}

	#[test]
	fn should_intersect_existing_bounds_with_given_bbox() {
		let mut tj = TileJSON::default();
		let existing_bbox = GeoBBox::new(-10.0, -5.0, 10.0, 5.0).unwrap();
		let new_bbox = GeoBBox::new(-15.0, -10.0, 0.0, 2.0).unwrap();
		tj.bounds = Some(existing_bbox);
		tj.limit_bbox(new_bbox);

		// Intersection => [-10, -5, 0, 2]
		let b = tj.bounds.expect("Should have bounds");
		assert_relative_eq!(b.as_array().as_slice(), [-10.0_f64, -5.0, 0.0, 2.0].as_slice());
	}

	/// A tileset with worldwide low levels and one region on top used to get
	/// the box around the region as its bounds, so a client that honours
	/// bounds never asked for the rest of the world.
	#[test]
	fn bounds_from_a_pyramid_take_every_level_into_account() {
		let mut pyramid = TilePyramid::new_full_up_to(3);
		pyramid
			.insert_bbox(&TileBBox::from_min_and_max(6, 33, 21, 34, 22).unwrap())
			.unwrap();

		let mut tj = TileJSON::default();
		tj.update_from_pyramid(&pyramid);

		let bounds = tj.bounds.expect("Should have updated bounds");
		assert_relative_eq!(
			bounds.as_array().as_slice(),
			[-180.0_f64, -85.05112877980659, 180.0, 85.05112877980659].as_slice()
		);
		assert_eq!(tj.zoom_max(), Some(6));
	}

	#[test]
	fn should_update_from_pyramid_and_set_bounds_and_zoom() {
		let mut tj = TileJSON::default();
		// If we have no bounds, it should set them. If we have no minzoom/maxzoom, it sets them.
		let tile_pyramid = TilePyramid::from_geo_bbox(2, 12, &GeoBBox::new(-180.0, -90.0, 180.0, 90.0).unwrap()).unwrap();
		tj.update_from_pyramid(&tile_pyramid);

		// Bounds
		let bounds = tj.bounds.expect("Should have updated bounds");
		// Typically from_geo_bbox can clamp lat/long (like -85.051...), adjust test if relevant
		// This depends on the implementation within `TilePyramid`.
		assert_relative_eq!(
			bounds.as_array().as_slice(),
			[-180.0_f64, -85.05112877980659, 180.0, 85.05112877980659].as_slice()
		);

		// Zoom
		assert_eq!(tj.zoom_min(), Some(2));
		assert_eq!(tj.zoom_max(), Some(12));
	}

	#[test]
	fn should_parse_valid_tilejson_from_string() -> Result<()> {
		let json_text = r#"
        {
            "tilejson": "3.0.0",
            "bounds": [-180, -90, 180, 90],
            "center": [0.0, 0.0, 3.0]
        }
        "#;
		let tj = TileJSON::try_from(json_text)?;
		assert!(tj.bounds.is_some());
		assert!(tj.center.is_some());
		assert_eq!(tj.values.string("tilejson"), Some("3.0.0".to_string()));
		Ok(())
	}

	#[test]
	fn should_fail_raster_check_if_vector_layers_exist() -> Result<()> {
		let mut obj = make_test_json_object();
		// Simulate vector_layers
		let mut vl_obj = JsonObject::default();
		vl_obj.set("id", JsonValue::from("layer1"));
		let vector_json = JsonValue::from(vec![JsonValue::Object(vl_obj)]);
		obj.set("vector_layers", vector_json);

		let tj = TileJSON::from_object(&obj)?;
		let res = tj.check_raster();
		assert!(res.is_err(), "Raster cannot have vector_layers");
		Ok(())
	}

	#[test]
	fn should_debug_print_as_json() {
		let tj = TileJSON::default();
		let debug_str = format!("{tj:?}");
		assert!(debug_str.contains("TileJSON("));
	}

	#[test]
	fn should_roundtrip_via_object() -> Result<()> {
		let obj = make_test_json_object();
		let tj1 = TileJSON::from_object(&obj)?;
		let obj2 = tj1.as_object();
		let tj2 = TileJSON::from_object(&obj2)?;
		assert_eq!(tj1, tj2);
		Ok(())
	}

	#[test]
	fn should_roundtrip_via_string_and_blob() -> Result<()> {
		let obj = make_test_json_object();
		let tj1 = TileJSON::from_object(&obj)?;
		let json_str = tj1.stringify();
		let tj2 = TileJSON::try_from(json_str.as_str())?;
		assert_eq!(tj1, tj2);

		let blob = tj1.as_blob();
		let tj3 = TileJSON::try_from(&blob)?;
		assert_eq!(tj1, tj3);
		Ok(())
	}

	#[test]
	fn should_return_pretty_lines() -> Result<()> {
		let obj = make_test_json_object();
		let tj = TileJSON::from_object(&obj)?;
		let lines = tj.to_pretty_lines(40);
		assert!(lines.len() > 1);
		Ok(())
	}

	/// The extension adds no required fields, so a value this version does not
	/// know is dropped and the rest of the document is still read.
	#[test]
	fn should_ignore_unreadable_extension_values() {
		for (key, value) in [
			("tile_type", r#""hologram""#),
			("tile_format", r#""image/x-unknown""#),
			("tile_schema", r#""not a schema""#),
			("tile_schema", r#""Shortbread@9.9""#),
			("tile_size", "300"),
			("tile_size", r#""large""#),
		] {
			let json = format!(r#"{{"tilejson":"3.0.0","tiles":["{{z}}/{{x}}/{{y}}"],"minzoom":2,"{key}":{value}}}"#);
			let tj = TileJSON::try_from(json.as_str()).unwrap_or_else(|e| panic!("{key}={value} failed: {e}"));
			assert_eq!(tj.zoom_min(), Some(2), "{key}={value}");
			assert!(tj.tile_type.is_none() && tj.tile_format.is_none(), "{key}={value}");
			assert!(tj.tile_schema.is_none() && tj.tile_size.is_none(), "{key}={value}");
		}
	}

	/// A newer version or another tool may declare a schema this one has never
	/// heard of. Serving or converting the tileset must not change what it says.
	#[test]
	fn should_keep_a_well_formed_schema_it_does_not_know() {
		for schema in ["shortbread@9.9", "dem/future", "versatiles/hillshade@1.0"] {
			let json = format!(r#"{{"tilejson":"3.0.0","tile_schema":"{schema}"}}"#);
			let tj = TileJSON::try_from(json.as_str()).unwrap();
			assert_eq!(tj.tile_schema.as_ref().map(TileSchema::as_str), Some(schema));

			let written = String::from(tj);
			assert!(written.contains(&format!(r#""tile_schema":"{schema}""#)), "{written}");
		}
	}

	#[test]
	fn should_keep_readable_extension_values() {
		let tj = TileJSON::try_from(
			r#"{"tilejson":"3.0.0","tile_type":"raster","tile_format":"image/webp","tile_schema":"dem/terrarium","tile_size":512}"#,
		)
		.unwrap();
		assert_eq!(tj.tile_format, Some(TileFormat::WEBP));
		assert_eq!(tj.tile_schema, Some(TileSchema::RasterDEMTerrarium));
		assert_eq!(tj.tile_size.map(|s| s.size()), Some(512));
		assert!(tj.tile_type.is_some());
	}

	/// MapLibre decodes a vector source as MLT only when its TileJSON says
	/// `"encoding":"mlt"`, so the format of the tiles decides it.
	#[test]
	fn the_encoding_maplibre_reads_follows_the_tile_format() {
		let encoding = |format: Option<TileFormat>, stored: Option<&str>| {
			let mut tj = TileJSON {
				tile_format: format,
				..Default::default()
			};
			if let Some(stored) = stored {
				tj.set_string("encoding", stored).unwrap();
			}
			tj.as_object().string("encoding").unwrap()
		};
		assert_eq!(encoding(Some(TileFormat::MLT), None).as_deref(), Some("mlt"));
		assert_eq!(encoding(Some(TileFormat::MLT), Some("mvt")).as_deref(), Some("mlt"));
		// Left behind by a conversion from MLT, it would have MapLibre read MVT as MLT.
		assert_eq!(encoding(Some(TileFormat::MVT), Some("mlt")), None);
		// MVT is MapLibre's default, so nothing is added where nothing was.
		assert_eq!(encoding(Some(TileFormat::MVT), None), None);
		// Raster DEMs use `encoding` for the elevation encoding.
		assert_eq!(
			encoding(Some(TileFormat::WEBP), Some("terrarium")).as_deref(),
			Some("terrarium")
		);
	}

	#[test]
	fn should_try_from_blob_or_default_return_default_on_invalid_json() {
		let blob = Blob::from("{ invalid json");
		let tj = TileJSON::try_from_blob_or_default(&blob);
		assert_eq!(tj, TileJSON::default());
	}

	/// A container's metadata blob is arbitrary bytes, not merely arbitrary text.
	/// `try_from_blob_or_default` promises a value for any input, so a blob that
	/// is not UTF-8 must fall back like malformed JSON does rather than panic.
	#[test]
	fn should_try_from_blob_or_default_return_default_on_non_utf8() {
		for bytes in [
			vec![0xFF, 0xFE],             // a UTF-16 BOM
			vec![0x89, 0x50, 0x4E, 0x47], // a PNG magic number
			vec![b'{', 0xC3, 0x28, b'}'], // otherwise-valid JSON, bad continuation byte
		] {
			let tj = TileJSON::try_from_blob_or_default(&Blob::from(bytes.clone()));
			assert_eq!(tj, TileJSON::default(), "{bytes:?}");
		}
	}

	/// The fallible conversion reports the failure rather than unwinding.
	#[test]
	fn should_try_from_non_utf8_blob_return_error() {
		let blob = Blob::from(vec![0xFF, 0xFE]);
		assert!(TileJSON::try_from(&blob).is_err());
	}

	#[test]
	fn should_set_and_get_string_and_str() -> Result<()> {
		let mut tj = TileJSON::default();
		tj.set_string("key", "value")?;
		assert_eq!(tj.string("key"), Some("value".to_string()));
		assert_eq!(tj.str("key"), Some("value"));
		Ok(())
	}

	#[test]
	fn should_set_and_get_byte() -> Result<()> {
		let mut tj = TileJSON::default();
		tj.set_byte("byte_key", 42)?;
		assert_eq!(tj.values.integer("byte_key"), Some(42));
		Ok(())
	}

	/// The shape from #276: `osm-landcover.versatiles` is built by merging a
	/// small landcover overlay into the OSM base, and the served
	/// `tiles.json` described itself as the overlay — name, type, version and
	/// center all taken from the second source.
	#[test]
	fn a_merged_overlay_does_not_rename_the_base_tileset() -> Result<()> {
		let osm = TileJSON::try_from(
			r#"{"tilejson":"3.0.0","name":"Shortbread / VersaTiles OSM","type":"baselayer",
			   "version":"1.1","description":"OpenStreetMap base","attribution":"OSM"}"#,
		)?;
		let landcover = TileJSON::try_from(
			r#"{"tilejson":"3.0.0","name":"Versatiles Landcover","type":"overlay","version":"2",
			   "description":"Landcover","attribution":"Landcover ODbL",
			   "center":[-86.660156,54.46991,10]}"#,
		)?;

		let merged = TileJSON::merge_all([&osm, &landcover])?;

		assert_eq!(merged.string("name"), Some("Shortbread / VersaTiles OSM".to_string()));
		assert_eq!(merged.string("type"), Some("baselayer".to_string()));
		assert_eq!(merged.string("version"), Some("1.1".to_string()));
		// The base carries no center, so the overlay's fills the gap — first-wins
		// means the first source that *has* the key, not the first source.
		assert_eq!(merged.center, Some(GeoCenter(-86.660156, 54.46991, 10)));
		// Both credits survive, which is the one thing a peer may never drop.
		assert_eq!(merged.string("attribution"), Some("OSM · Landcover ODbL".to_string()));
		Ok(())
	}

	#[test]
	fn should_set_min_and_max_zoom_correctly() {
		let mut tj = TileJSON::default();
		tj.set_zoom_min(3);
		assert_eq!(tj.values.integer("minzoom"), Some(3));
		// Lower minzoom should not decrease the value
		tj.set_zoom_min(1);
		assert_eq!(tj.values.integer("minzoom"), Some(1));

		let mut tj2 = TileJSON::default();
		tj2.set_zoom_max(10);
		assert_eq!(tj2.zoom_max(), Some(10));
		// Higher maxzoom should not increase the value
		tj2.set_zoom_max(20);
		assert_eq!(tj2.zoom_max(), Some(20));
	}

	/// Every key `check_basics` validates, and what merging two peers does with
	/// it. The table is the specification: a key added to the TileJSON
	/// validation without a rule here has no defined merge behaviour, and this
	/// is where that shows up.
	///
	/// See `overlay_matrix_covers_every_key` for the other direction.
	#[test]
	fn merge_matrix_covers_every_key() -> Result<()> {
		// (key, first source's value, second source's value, expected)
		let cases: &[(&str, &str, &str, Option<&str>)] = &[
			// Identity: the first source to set it wins.
			("name", r#""Base""#, r#""Overlay""#, Some(r#""Base""#)),
			("version", r#""1.1""#, r#""2""#, Some(r#""1.1""#)),
			("type", r#""baselayer""#, r#""overlay""#, Some(r#""baselayer""#)),
			("legend", r#""a""#, r#""b""#, Some(r#""a""#)),
			("template", r#""a""#, r#""b""#, Some(r#""a""#)),
			("scheme", r#""xyz""#, r#""tms""#, Some(r#""xyz""#)),
			("fillzoom", "6", "9", Some("6")),
			("tilejson", r#""3.0.0""#, r#""3.0.0""#, Some(r#""3.0.0""#)),
			// Combined: no peer's credit or text may be lost.
			("attribution", r#""OSM""#, r#""Other""#, Some(r#""OSM · Other""#)),
			(
				"description",
				r#""Base map""#,
				r#""Overlay""#,
				Some("\"Base map\\nOverlay\""),
			),
			// Widened to cover both.
			("minzoom", "4", "2", Some("2")),
			("maxzoom", "9", "14", Some("14")),
			// Dropped: these say where one source is served from.
			(
				"tiles",
				r#"["https://a/{z}/{x}/{y}"]"#,
				r#"["https://b/{z}/{x}/{y}"]"#,
				None,
			),
			("data", r#"["https://a/data"]"#, r#"["https://b/data"]"#, None),
			("grids", r#"["https://a/grid"]"#, r#"["https://b/grid"]"#, None),
			// Not in the spec, but a source may carry anything: first wins.
			("custom_key", r#""first""#, r#""second""#, Some(r#""first""#)),
		];

		for (key, first, second, expected) in cases {
			let a = TileJSON::try_from(format!(r#"{{"tilejson":"3.0.0","{key}":{first}}}"#).as_str())?;
			let b = TileJSON::try_from(format!(r#"{{"tilejson":"3.0.0","{key}":{second}}}"#).as_str())?;

			let merged = TileJSON::merge_all([&a, &b])?;
			let actual = merged.as_object().get(key).map(JsonValue::stringify);

			assert_eq!(actual.as_deref(), *expected, "merging '{key}': {first} then {second}");
		}

		Ok(())
	}

	/// The same keys, in the override direction: the later document wins
	/// outright, including the ones `merge` combines or drops.
	#[test]
	fn overlay_matrix_covers_every_key() -> Result<()> {
		let cases: &[(&str, &str, &str)] = &[
			("name", r#""Base""#, r#""New""#),
			("version", r#""1.1""#, r#""2""#),
			("type", r#""baselayer""#, r#""overlay""#),
			("legend", r#""a""#, r#""b""#),
			("template", r#""a""#, r#""b""#),
			("scheme", r#""xyz""#, r#""tms""#),
			("fillzoom", "6", "9"),
			// Combined by `merge`, replaced here.
			("attribution", r#""OSM""#, r#""Other""#),
			("description", r#""Base map""#, r#""Overlay""#),
			// Widened by `merge`, replaced here — including narrowing.
			("minzoom", "4", "2"),
			("maxzoom", "14", "9"),
			// Dropped by `merge`, honoured here: a caller naming them means them.
			("tiles", r#"["https://a/{z}/{x}/{y}"]"#, r#"["https://b/{z}/{x}/{y}"]"#),
			("data", r#"["https://a/data"]"#, r#"["https://b/data"]"#),
			("grids", r#"["https://a/grid"]"#, r#"["https://b/grid"]"#),
			("custom_key", r#""first""#, r#""second""#),
		];

		for (key, base_value, update_value) in cases {
			let mut base = TileJSON::try_from(format!(r#"{{"tilejson":"3.0.0","{key}":{base_value}}}"#).as_str())?;
			let update = TileJSON::try_from(format!(r#"{{"tilejson":"3.0.0","{key}":{update_value}}}"#).as_str())?;

			base.overlay(&update)?;
			let actual = base.as_object().get(key).map(JsonValue::stringify);

			assert_eq!(
				actual.as_deref(),
				Some(*update_value),
				"overlaying '{key}': {base_value} then {update_value}"
			);
		}

		Ok(())
	}

	#[test]
	fn should_merge_bounds_center_and_additional_values() -> Result<()> {
		let mut tj1 = TileJSON {
			bounds: Some(GeoBBox::new(0.0, 0.0, 5.0, 5.0).unwrap()),
			center: Some(GeoCenter(1.0, 1.0, 2)),
			..Default::default()
		};
		tj1.set_string("foo", "bar")?;

		let mut tj2 = TileJSON {
			bounds: Some(GeoBBox::new(-5.0, -5.0, 3.0, 3.0).unwrap()),
			center: Some(GeoCenter(2.0, 2.0, 4)),
			..Default::default()
		};
		tj2.set_string("baz", "qux")?;

		tj1.merge(&tj2)?;

		// Bounds should be the union of both
		assert_eq!(tj1.bounds, Some(GeoBBox::new(-5.0, -5.0, 5.0, 5.0).unwrap()));
		// Center belongs to the first source that has one: a peer merged in
		// later has no claim to move where the map opens.
		assert_eq!(tj1.center, Some(GeoCenter(1.0, 1.0, 2)));
		// Original value should remain, and new value should be inserted
		assert_eq!(tj1.values.string("foo"), Some("bar".to_string()));
		assert_eq!(tj1.values.string("baz"), Some("qux".to_string()));
		Ok(())
	}

	/// The override direction: what the caller wrote replaces what was there.
	/// `merge` combines peers, which is a different question with a different
	/// answer — see the note on `overlay`.
	#[test]
	fn overlay_replaces_rather_than_combining() -> Result<()> {
		let mut base = TileJSON::try_from(
			r#"{"tilejson":"3.0.0","name":"Base","description":"old description",
			   "attribution":"OSM","version":"1.1"}"#,
		)?;
		let update = TileJSON::try_from(r#"{"tilejson":"3.0.0","description":"new description"}"#)?;

		base.overlay(&update)?;

		// The bug this fixes: through `merge` this was "old description\nnew description".
		assert_eq!(base.string("description"), Some("new description".to_string()));
		// Keys the update does not carry are left alone.
		assert_eq!(base.string("name"), Some("Base".to_string()));
		assert_eq!(base.string("attribution"), Some("OSM".to_string()));
		assert_eq!(base.string("version"), Some("1.1".to_string()));
		Ok(())
	}

	/// `attribution` is the one key `merge` never lets a peer lose. An override
	/// is not a peer, so it replaces it like anything else.
	#[test]
	fn overlay_replaces_attribution() -> Result<()> {
		let mut base = TileJSON::try_from(r#"{"tilejson":"3.0.0","attribution":"OSM"}"#)?;
		base.overlay(&TileJSON::try_from(
			r#"{"tilejson":"3.0.0","attribution":"Someone else"}"#,
		)?)?;

		assert_eq!(base.string("attribution"), Some("Someone else".to_string()));
		Ok(())
	}

	/// An update that cannot narrow a range is not an override. Through `merge`
	/// these could only ever widen.
	#[test]
	fn overlay_narrows_bounds_and_zoom() -> Result<()> {
		let mut base = TileJSON {
			bounds: Some(GeoBBox::new(-180.0, -85.0, 180.0, 85.0)?),
			center: Some(GeoCenter(0.0, 0.0, 2)),
			..Default::default()
		};
		base.set_zoom_min(0);
		base.set_zoom_max(14);

		let mut update = TileJSON {
			bounds: Some(GeoBBox::new(0.0, 0.0, 10.0, 10.0)?),
			center: Some(GeoCenter(5.0, 5.0, 8)),
			..Default::default()
		};
		update.set_zoom_min(6);
		update.set_zoom_max(10);

		base.overlay(&update)?;

		assert_eq!(base.bounds, Some(GeoBBox::new(0.0, 0.0, 10.0, 10.0)?));
		assert_eq!(base.center, Some(GeoCenter(5.0, 5.0, 8)));
		assert_eq!(base.zoom_min(), Some(6));
		assert_eq!(base.zoom_max(), Some(10));
		Ok(())
	}

	/// Absent is not the same as empty: an update carrying nothing changes
	/// nothing.
	#[test]
	fn overlay_leaves_untouched_what_it_does_not_carry() -> Result<()> {
		let original =
			TileJSON::try_from(r#"{"tilejson":"3.0.0","name":"Base","attribution":"OSM","minzoom":3,"maxzoom":9}"#)?;
		let mut base = original.clone();

		base.overlay(&TileJSON::default())?;

		assert_eq!(base, original);
		Ok(())
	}

	#[test]
	fn should_combine_attribution_and_description_instead_of_overwriting() -> Result<()> {
		let mut a = TileJSON::default();
		a.set_string("attribution", "© OpenStreetMap")?;
		a.set_string("description", "Base map")?;
		a.set_string("name", "first")?;

		let mut b = TileJSON::default();
		b.set_string("attribution", "© Provider B")?;
		b.set_string("description", "Overlay")?;
		b.set_string("name", "second")?;

		a.merge(&b)?;

		// attribution/description are unioned so no source's credit is lost…
		assert_eq!(
			a.string("attribution"),
			Some("© OpenStreetMap · © Provider B".to_string())
		);
		assert_eq!(a.string("description"), Some("Base map\nOverlay".to_string()));
		// …while ordinary scalars belong to the first source that set them.
		assert_eq!(a.string("name"), Some("first".to_string()));
		Ok(())
	}

	#[test]
	fn should_dedup_identical_attribution_when_merging() -> Result<()> {
		let mut shared = TileJSON::default();
		shared.set_string("attribution", "© OpenStreetMap")?;

		let same = shared.clone();
		shared.merge(&same)?;

		// Identical credit must not be duplicated.
		assert_eq!(shared.string("attribution"), Some("© OpenStreetMap".to_string()));
		Ok(())
	}

	/// An attribution can hold several credits, and a link can be quoted either
	/// way (#359).
	#[test]
	fn attributions_are_combined_credit_by_credit() {
		let single = "<a href='https://versatiles.org/sources/'>VersaTiles sources</a>";
		let double = r#"<a href="https://versatiles.org/sources/">VersaTiles sources</a>"#;
		let both = format!("© Mapterhorn · {double}");
		let expected = format!("{single} · © Mapterhorn");
		for (current, addition, expected) in [
			(Some("A · B"), Some("B · A"), Some("A · B")),
			(Some("A"), Some("B · A · C · B"), Some("A · B · C")),
			(Some(single), Some(both.as_str()), Some(expected.as_str())),
			// Part of another credit is not the same credit.
			(
				Some("© OSM contributors"),
				Some("© OSM"),
				Some("© OSM contributors · © OSM"),
			),
			(None, Some(" A · B "), Some("A · B")),
			(Some(" "), Some("A"), Some("A")),
			(Some("A"), Some(" "), Some("A")),
			(None, None, None),
		] {
			assert_eq!(
				combine_attributions(current, addition).as_deref(),
				expected,
				"{current:?} + {addition:?}"
			);
		}
	}

	#[test]
	fn merge_all_unions_attribution_across_many_sources_and_dedups() -> Result<()> {
		let attribution = |s: &str| -> Result<TileJSON> {
			let mut tj = TileJSON::default();
			tj.set_string("attribution", s)?;
			Ok(tj)
		};

		// Three sources, two of which share a credit.
		let a = attribution("© A")?;
		let b = attribution("© B")?;
		let a2 = attribution("© A")?;

		let merged = TileJSON::merge_all([&a, &b, &a2])?;
		assert_eq!(merged.string("attribution"), Some("© A · © B".to_string()));

		// Empty iterator yields a default TileJSON.
		assert_eq!(TileJSON::merge_all(std::iter::empty())?, TileJSON::default());
		Ok(())
	}

	/// Builds a `vector_layers` layer object (`id` + `fields` [+ optional zooms]).
	fn vlayer_json(id: &str, fields: &[(&str, &str)], minzoom: Option<u8>, maxzoom: Option<u8>) -> JsonValue {
		let mut field_obj = JsonObject::default();
		for (k, v) in fields {
			field_obj.set(k, JsonValue::from(*v));
		}
		let mut obj = JsonObject::default();
		obj.set("id", JsonValue::from(id));
		obj.set("fields", JsonValue::Object(field_obj));
		if let Some(z) = minzoom {
			obj.set("minzoom", JsonValue::from(z));
		}
		if let Some(z) = maxzoom {
			obj.set("maxzoom", JsonValue::from(z));
		}
		JsonValue::Object(obj)
	}

	fn tj_with_layers(layers: Vec<JsonValue>) -> Result<TileJSON> {
		let mut tj = TileJSON::default();
		tj.set_vector_layers(&JsonValue::from(layers))?;
		Ok(tj)
	}

	#[test]
	fn should_merge_vector_layers_through_tilejson() -> Result<()> {
		let mut a = tj_with_layers(vec![vlayer_json("roads", &[("name", "String")], Some(5), Some(10))])?;
		let b = tj_with_layers(vec![
			vlayer_json("roads", &[("surface", "String")], Some(3), Some(12)),
			vlayer_json("water", &[("kind", "String")], None, None),
		])?;

		a.merge(&b)?;

		// Overlapping "roads": fields unioned, zoom range widened.
		let roads = a.vector_layers.find("roads").expect("roads layer present");
		assert!(roads.fields.contains_key("name"));
		assert!(roads.fields.contains_key("surface"));
		assert_eq!(roads.minzoom, Some(3));
		assert_eq!(roads.maxzoom, Some(12));
		// Distinct "water" carried over.
		assert!(a.vector_layers.find("water").is_some());
		Ok(())
	}

	#[test]
	fn merge_all_accumulates_vector_layers_across_sources() -> Result<()> {
		let a = tj_with_layers(vec![vlayer_json("roads", &[("a", "String")], Some(4), Some(8))])?;
		let b = tj_with_layers(vec![
			vlayer_json("roads", &[("b", "String")], Some(2), Some(9)),
			vlayer_json("water", &[("w", "String")], None, None),
		])?;
		let c = tj_with_layers(vec![
			vlayer_json("roads", &[("c", "String")], Some(6), Some(14)),
			vlayer_json("places", &[("p", "String")], None, None),
		])?;

		let merged = TileJSON::merge_all([&a, &b, &c])?;

		// Every distinct layer id is present.
		let mut ids = merged.vector_layers.layer_ids();
		ids.sort();
		assert_eq!(
			ids,
			vec!["places".to_string(), "roads".to_string(), "water".to_string()]
		);

		// "roads" accumulates fields and zoom range across all three sources.
		let roads = merged.vector_layers.find("roads").expect("roads layer present");
		assert!(roads.fields.contains_key("a"));
		assert!(roads.fields.contains_key("b"));
		assert!(roads.fields.contains_key("c"));
		assert_eq!(roads.minzoom, Some(2)); // min(4, 2, 6)
		assert_eq!(roads.maxzoom, Some(14)); // max(8, 9, 14)
		Ok(())
	}

	#[test]
	fn should_merge_same_layer_split_across_zoom_ranges() -> Result<()> {
		// The "roads" layer is split across sources by zoom: one source covers the
		// low zooms (0..=8), the other the high zooms (9..=14), with adjacent /
		// disjoint ranges. The merged layer must span the full 0..=14 range and
		// keep both sources' fields, as a single combined entry.
		let low = tj_with_layers(vec![vlayer_json("roads", &[("name", "String")], Some(0), Some(8))])?;
		let high = tj_with_layers(vec![vlayer_json("roads", &[("ref", "String")], Some(9), Some(14))])?;

		let merged = TileJSON::merge_all([&low, &high])?;

		assert_eq!(merged.vector_layers.layer_ids(), vec!["roads".to_string()]);
		let roads = merged.vector_layers.find("roads").expect("roads layer present");
		assert_eq!(roads.minzoom, Some(0));
		assert_eq!(roads.maxzoom, Some(14));
		assert!(roads.fields.contains_key("name"));
		assert!(roads.fields.contains_key("ref"));
		Ok(())
	}

	#[test]
	fn should_return_none_for_missing_getters() {
		let tj = TileJSON::default();
		assert_eq!(tj.string("missing"), None);
		assert_eq!(tj.str("missing"), None);
	}

	#[test]
	fn should_set_and_retrieve_list() -> Result<()> {
		let mut tj = TileJSON::default();
		let list = vec!["a".to_string(), "b".to_string()];
		tj.set_list("list_key", list.clone())?;
		// Inspect via as_json_value
		let obj = tj.as_json_value().into_object()?;
		let arr = obj.get("list_key").unwrap().as_array()?;
		assert_eq!(arr.to_string_vec()?, list);
		Ok(())
	}

	#[test]
	fn should_set_vector_layers_from_json() -> Result<()> {
		let mut tj = TileJSON::default();

		// Build a single layer JSON
		let mut layer_obj = JsonObject::default();
		layer_obj.set("id", JsonValue::from("layer1"));
		layer_obj.set("fields", JsonValue::new_object());
		let json = JsonValue::from(vec![JsonValue::Object(layer_obj.clone())]);
		tj.set_vector_layers(&json)?;

		// Verify via as_object
		let obj = tj.as_object();
		let arr = obj.get("vector_layers").unwrap().as_array()?;
		assert_eq!(arr.as_vec(), &vec![JsonValue::Object(layer_obj)]);
		Ok(())
	}

	#[test]
	fn should_return_json_value_as_object() {
		let tj = TileJSON::default();
		let json_value = tj.as_json_value();
		let obj = json_value.into_object().unwrap();
		assert_eq!(obj, tj.as_object());
	}

	#[test]
	fn should_stringify_same_as_as_string() {
		let tj = TileJSON::default();
		assert_eq!(tj.stringify(), tj.stringify());
	}

	#[test]
	fn should_parse_from_string_reference() -> Result<()> {
		let json_str = r#"{"tilejson":"3.0.0","bounds":[-180,-90,180,90],"center":[0.0,0.0,3.0]}"#.to_string();
		let tj = TileJSON::try_from(&json_str)?;
		assert_eq!(tj.values.string("tilejson"), Some("3.0.0".to_string()));
		Ok(())
	}

	#[test]
	fn should_convert_into_string_and_blob() {
		let tj = TileJSON::default();
		let s: String = tj.clone().into();
		assert_eq!(s, tj.stringify());
		let blob: Blob = tj.clone().into();
		assert_eq!(blob.as_str(), tj.stringify());
		let blob_ref: Blob = (&tj).into();
		assert_eq!(blob_ref.as_str(), tj.stringify());
	}
}
