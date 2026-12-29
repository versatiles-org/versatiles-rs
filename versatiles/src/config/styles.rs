//! Configuration of the MapLibre styles the server builds on request.
//!
//! # Example YAML
//! ```yaml
//! styles:
//!   base_url: https://maps.example.org
//!   list:
//!     - name: "{theme}/{language}"
//!       builder: osm
//!       options: { layers: { pois: { minZoom: 14 } } }
//!     - name: "satellite/{language}"
//!       builder: satellite
//! ```
//!
//! The section is parsed by every build, so that one without the Cargo feature
//! `styles` can say what is missing instead of "unknown field".

use std::fmt;

use serde::Deserialize;

/// The `styles` section of the server config.
///
/// - `base_url` — Public URL of the server, for the absolute URLs in the styles.
/// - `list` — The styles; `None` stands for [`StylesConfig::default_list`].
///
/// `base_url` is required, but may also come from the command line, so its
/// absence is reported when the server is built, not when the file is parsed.
#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StylesConfig {
	/// Public URL of the server, without a query. It may contain a path.
	pub base_url: Option<String>,

	/// The styles, or `None` for the default ones.
	pub list: Option<Vec<StyleConfig>>,
}

/// An entry of `styles.list`: one style, or one per theme and language.
///
/// - `name` — The style's URL below `/assets/styles/`, with the placeholders
///   `{theme}` and `{language}` for what the client chooses.
/// - `builder` — Which builder of `@versatiles/style` makes it.
/// - `options` — The builder's options, passed on unchanged.
/// - `themes`, `languages` — What the placeholders are limited to.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StyleConfig {
	/// The style's URL, with optional placeholders: `print` is
	/// `/assets/styles/print/style.json`, and `{theme}/{language}` is
	/// `/assets/styles/{theme}/{language}.json`.
	pub name: String,

	/// The builder of `@versatiles/style` that makes the style.
	pub builder: StyleBuilder,

	/// The options of the builder.
	#[serde(default)]
	pub options: serde_yaml_ng::Mapping,

	/// The themes `{theme}` may stand for; `None` for all.
	pub themes: Option<Vec<String>>,

	/// The languages `{language}` may stand for; `None` for all in the tiles.
	pub languages: Option<Vec<String>>,
}

/// A builder of `@versatiles/style`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StyleBuilder {
	/// A vector map of OpenStreetMap data.
	Osm,
	/// Satellite imagery, with labels and borders from OpenStreetMap.
	Satellite,
}

impl StyleBuilder {
	/// The builder's name, in the config and in the library.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			StyleBuilder::Osm => "osm",
			StyleBuilder::Satellite => "satellite",
		}
	}
}

impl fmt::Display for StyleBuilder {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

impl StylesConfig {
	/// The styles offered without a `list`: every theme and the satellite map,
	/// each in every language, and the satellite images alone.
	#[must_use]
	pub fn default_list() -> Vec<StyleConfig> {
		let only_images = serde_yaml_ng::Mapping::from_iter([("osmOverlay".into(), false.into())]);
		[
			("{theme}.{language}", StyleBuilder::Osm, serde_yaml_ng::Mapping::new()),
			(
				"satellite.{language}",
				StyleBuilder::Satellite,
				serde_yaml_ng::Mapping::new(),
			),
			("satellite/nooverlay", StyleBuilder::Satellite, only_images),
		]
		.map(|(name, builder, options)| StyleConfig {
			name: name.to_owned(),
			builder,
			options,
			themes: None,
			languages: None,
		})
		.into()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_base_url_is_enough() {
		let config: StylesConfig = serde_yaml_ng::from_str("base_url: https://maps.example.org").unwrap();
		assert_eq!(config.base_url.as_deref(), Some("https://maps.example.org"));
		assert_eq!(config.list, None);
	}

	#[test]
	fn mistakes_are_refused() {
		for (yaml, message) in [
			("base-url: a", "unknown field `base-url`"),
			("list: [{ name: a }]", "missing field `builder`"),
			("list: [{ builder: osm }]", "missing field `name`"),
			("list: [{ name: a, builder: xyz }]", "unknown variant `xyz`"),
			("list: [{ name: a, builder: osm, theme: b }]", "unknown field `theme`"),
			("list: [{ name: a, builder: osm, options: b }]", "invalid type"),
		] {
			let error = serde_yaml_ng::from_str::<StylesConfig>(yaml).unwrap_err().to_string();
			assert!(error.contains(message), "{yaml}: {error}");
		}
	}
}
