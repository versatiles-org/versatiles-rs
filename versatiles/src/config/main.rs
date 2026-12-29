//! High-level server configuration loader for VersaTiles.
//!
//! This module defines the top-level [`Config`] struct and helpers to parse YAML from
//! strings, readers, or file paths. It also resolves relative paths in `static` and
//! `tiles` sources relative to the config file location.
//!
//! ## YAML shape
//!
//! ```yaml
//! # Optional HTTP server configuration
//! server:
//!   ip: 0.0.0.0
//!   port: 8080
//!   minimal_recompression: false   # optional
//!   disable_api: false             # optional
//!
//! # Optional Cross-Origin Resource Sharing (CORS) settings
//! cors:
//!   allowed_origins:
//!     - https://example.org
//!     - "https://*.example.net"
//!   max_age_seconds: 86400         # optional
//!
//! # Optional extra HTTP response headers, added to every response
//! extra_response_headers:
//!   Timing-Allow-Origin: "*"
//!   X-Robots-Tag: "noindex"
//!
//! # Optional list of static content sources
//! static:
//!   - ["/", "./frontend.tar"]
//!   - ["/assets", "./public"]
//!
//! # Optional list of tile sources
//! tiles:
//!   - ["osm", "osm.versatiles"]
//!   - ["berlin", "berlin.mbtiles"]
//!
//! # Optional MapLibre styles, in builds with the feature `styles`
//! styles:
//!   base_url: https://maps.example.org
//! ```
//!
//! ## Basic usage
//! Reading from a file and resolving relative paths:
//! ```no_run
//! use std::path::Path;
//! use versatiles::config::Config;
//! let cfg = Config::from_path(Path::new("server.yml")).expect("config");
//! ```
//! Parsing from a string (e.g., tests):
//! ```no_run
//! use versatiles::config::Config;
//! let cfg = Config::from_string("tiles: [[\"osm\", \"osm.versatiles\"]]").unwrap();
//! ```
use std::{
	collections::HashMap,
	fs::File,
	io::{BufReader, Read},
	path::Path,
};

use anyhow::{Result, anyhow};
use serde::Deserialize;
use versatiles_container::DataLocation;
use versatiles_derive::{ConfigDoc, context};

use super::{CorsConfig, ServerConfig, StaticSourceConfig, StylesConfig, TileSourceConfig};

/// Top-level server configuration.
///
/// All sections are **optional** and default to empty values. Missing sections are treated
/// as if present with defaults (e.g., no `static` sources, no `tiles`, empty `extra_response_headers`).
///
/// The `static` and `tiles` arrays accept pairs where the first element is a mount key and the
/// second element is a path/URL. Relative paths are resolved against the config file directory
/// via [`Config::from_path`], then further normalized with [`Config::resolve_paths`].
///
/// See the module-level docs for a full YAML example.
#[derive(Default, Debug, Clone, Deserialize, PartialEq, ConfigDoc)]
#[serde(deny_unknown_fields)]
pub struct Config {
	/// Optional HTTP server configuration
	#[serde(default)]
	pub server: ServerConfig,

	/// Optional Cross-Origin Resource Sharing (CORS) settings
	#[serde(default)]
	pub cors: CorsConfig,

	/// Optional extra HTTP response headers to add to every response
	/// "Every" includes a 404 and an error, so this is not the place for
	/// `Cache-Control`: set that with `server.cache_control`
	#[serde(default)]
	#[config_demo(
		r#"
  Timing-Allow-Origin: "*"
  X-Robots-Tag: noindex"#
	)]
	pub extra_response_headers: HashMap<String, String>,

	/// Optional list of static content sources
	#[serde(default, rename = "static")]
	pub static_sources: Vec<StaticSourceConfig>,

	/// Optional list of tile sources
	#[serde(default, rename = "tiles")]
	pub tile_sources: Vec<TileSourceConfig>,

	/// Optional MapLibre styles for the tile sources, built on request
	/// Only for builds with the Cargo feature `styles`, which the release
	/// binaries don't have. Any other build refuses to start with this section.
	#[serde(default)]
	#[config_demo(
		r#"
  # Public URL of this server, for the absolute URLs in the styles
  # Required, unless `--styles-base-url` is given. It may contain a path.
  base_url: https://maps.example.org

  # Optional list of styles
  # Defaults to every theme and the satellite map, each in every language,
  # and the satellite images alone
  list:
    - # URL of the style: `print` is `/assets/styles/print/style.json`
      # The client chooses what is a placeholder: `{theme}` is any theme of the
      # builder, `{language}` any language in the tiles. Local names are the
      # `style.json`, so this is `/assets/styles/colorful/style.json`, with
      # `de.json` in the same folder for German.
      # The first entry that matches a request is used.
      name: "{theme}/{language}"

      # Builder: `osm`, or `satellite` for imagery with labels
      builder: osm

      # Optional options of the builder, as in https://github.com/versatiles-org/versatiles-style
      options: { layers: { pois: { minZoom: 14 } } }

      # Optional list of themes that `{theme}` is limited to
      themes: [colorful, gray-dark]

      # Optional list of languages that `{language}` is limited to
      languages: [local, en, de]"#
	)]
	pub styles: Option<StylesConfig>,
}

impl Config {
	/// Parse a YAML config from any `Read` implementor.
	///
	/// Useful when loading from in-memory buffers or network streams.
	/// Errors include a contextual message with the operation being performed.
	#[context("parsing config from reader (YAML)")]
	pub fn from_reader<R: Read>(reader: R) -> Result<Self> {
		Ok(serde_yaml_ng::from_reader(reader)?)
	}

	/// Parse a YAML config from a string slice.
	///
	/// Convenience for tests and simple setups.
	#[context("parsing config from string (YAML)")]
	pub fn from_string(text: &str) -> Result<Self> {
		Ok(serde_yaml_ng::from_str(text)?)
	}

	/// Parse from a file path and resolve relative paths for all sources.
	///
	/// Merge strategy (if you compose configs elsewhere before calling this):
	/// - Arrays (`static`, `tiles`) are **appended** in include order.
	/// - Maps (`extra_response_headers`) are **shallow-merged**; later files win on key conflicts.
	/// - `server` and `cors` fields are **shallow-overridden** field-by-field by later configs.
	#[context("reading config file '{}'", path.display())]
	pub fn from_path(path: &Path) -> Result<Self> {
		let file = File::open(path)?;
		let mut cfg = Config::from_reader(BufReader::new(file))?;

		// Sanity checks
		let parent = path
			.parent()
			.ok_or_else(|| anyhow!("config path '{}' has no parent directory", path.display()))?;
		cfg.resolve_paths(&DataLocation::from(parent))?;
		Ok(cfg)
	}

	/// Resolve all relative paths in `static_sources` and `tile_sources` against `base`.
	///
	/// `base` should be the directory containing the YAML file (or an equivalent URL base).
	/// Paths are left unchanged if they are already absolute; URLs are left unchanged.
	#[context("resolving relative paths for {} static + {} tile sources", self.static_sources.len(), self.tile_sources.len())]
	pub fn resolve_paths(&mut self, base: &DataLocation) -> Result<()> {
		for static_source in &mut self.static_sources {
			static_source.resolve_paths(base)?;
		}

		for tile_source in &mut self.tile_sources {
			tile_source.resolve_paths(base)?;
		}

		Ok(())
	}

	/// Render Markdown help: the prose from `help.md` followed by a fenced YAML demo block.
	///
	/// This is consumed by UIs or `--help` outputs that want embedded examples.
	#[must_use]
	pub fn help_md() -> String {
		[
			include_str!("help.md").trim(),
			"\n```yaml",
			Self::demo_yaml_with_indent(0).trim(),
			"```",
		]
		.join("\n")
	}
}

#[cfg(test)]
mod tests {
	use pretty_assertions::assert_eq;

	use super::*;
	use crate::config::{StyleBuilder, StyleConfig};

	/// The pair form shown in the documentation, which used to be refused for
	/// both lists.
	#[test]
	fn the_pair_shorthand_parses() -> Result<()> {
		let config = Config::from_string(
			"static:\n  - [\"/\", \"./frontend.tar\"]\n  - src: ./public\n    prefix: /assets\n\
			 tiles:\n  - [\"osm\", \"osm.versatiles\"]\n  - src: berlin.mbtiles\n",
		)?;
		assert_eq!(
			config.static_sources,
			[
				StaticSourceConfig::from(("/", "./frontend.tar")),
				StaticSourceConfig::from(("/assets", "./public"))
			]
		);
		assert_eq!(
			config.tile_sources[0],
			TileSourceConfig::from(("osm", "osm.versatiles"))
		);
		assert_eq!(config.tile_sources[1].name, None);

		for bad in [
			"static:\n  - [\"/\"]\n",
			"static:\n  - [\"/\", \"a\", \"b\"]\n",
			"tiles:\n  - src: a\n    nmae: b\n",
		] {
			assert!(Config::from_string(bad).is_err(), "{bad}");
		}
		Ok(())
	}

	#[test]
	fn aliases_parse_and_default_to_none() -> Result<()> {
		let config = Config::from_string(
			"tiles:\n  - name: landcover-vector\n    src: landcover-vector.versatiles\n    aliases: [landcover-vectors]\n\
			 \x20 - src: osm.versatiles\n",
		)?;
		assert_eq!(config.tile_sources[0].aliases, ["landcover-vectors"]);
		assert_eq!(config.tile_sources[1].aliases, Vec::<String>::new());
		Ok(())
	}

	#[test]
	fn parse_example_config() {
		// Adjust the path to wherever your test YAML lives (matches your workspace layout).
		let path = Path::new("../testdata/config1.yml");
		let cfg = Config::from_path(path).unwrap();

		assert_eq!(
			cfg,
			Config {
				server: ServerConfig {
					ip: Some("127.0.0.1".parse().unwrap()),
					port: Some(51234),
					minimal_recompression: Some(true),
					disable_api: Some(true),
					follow_symlinks: None,
					cache_control: Some("public, max-age=86400, immutable".to_string()),
				},
				cors: CorsConfig {
					allowed_origins: vec![
						"https://example.org".to_string(),
						"https://*.other-example.org".to_string()
					],
					max_age_seconds: Some(86400)
				},
				extra_response_headers: [("Timing-Allow-Origin", "*"), ("X-Robots-Tag", "noindex")]
					.iter()
					.map(|(a, b)| (a.to_string(), b.to_string()))
					.collect::<HashMap<String, String>>(),
				static_sources: vec![
					StaticSourceConfig::from(("/", "../testdata/static.tar.br")),
					StaticSourceConfig::from(("/whynot/", "../testdata/static.tar.gz")),
					StaticSourceConfig::from(("/assets", "../testdata"))
				],
				tile_sources: vec![
					TileSourceConfig::from((
						"osm",
						"https://download.versatiles.org/osm-vector/osm-vector.versatiles"
					)),
					TileSourceConfig::from(("berlin", "../testdata/berlin.mbtiles")),
					TileSourceConfig::from(("pipeline", "../testdata/berlin.vpl"))
				],
				styles: None,
			}
		);
	}

	#[test]
	fn parse_empty_config() {
		assert_eq!(Config::from_string("").unwrap(), Config::default());
	}

	#[test]
	fn parse_invalid_config() {
		let cfg = Config::from_string("server:\n  pi: 3.14.15.9");
		assert_eq!(
			cfg.unwrap_err()
				.chain()
				.map(std::string::ToString::to_string)
				.collect::<Vec<_>>(),
			vec![
				"parsing config from string (YAML)",
				"server: unknown field `pi`, expected one of `ip`, `port`, `minimal_recompression`, `disable_api`, `follow_symlinks`, `cache_control` at line 2 column 3"
			]
		);
	}

	#[test]
	fn parse_demo_config() {
		let yaml = Config::demo_yaml_with_indent(0);
		let cfg = Config::from_string(&yaml).unwrap();
		assert_eq!(
			cfg,
			Config {
				server: ServerConfig {
					ip: Some("0.0.0.0".to_string()),
					port: Some(8080,),
					minimal_recompression: Some(false,),
					disable_api: Some(false,),
					follow_symlinks: Some(false,),
					cache_control: Some("public, max-age=2419200, no-transform".to_string()),
				},
				cors: CorsConfig {
					allowed_origins: vec!["https://example.org".to_string(), "https://*.example.net".to_string()],
					max_age_seconds: Some(86400),
				},
				extra_response_headers: [("Timing-Allow-Origin", "*"), ("X-Robots-Tag", "noindex")]
					.iter()
					.map(|(a, b)| (a.to_string(), b.to_string()))
					.collect::<HashMap<String, String>>(),
				static_sources: vec![StaticSourceConfig {
					cache_control: Some("no-cache".to_string()),
					immutable: vec!["assets/lib/*@*/**".to_string()],
					..StaticSourceConfig::from(("/", "./frontend.tar"))
				}],
				tile_sources: vec![TileSourceConfig {
					aliases: vec!["openstreetmap".to_string()],
					..TileSourceConfig::from(("osm", "osm.versatiles"))
				}],
				styles: Some(StylesConfig {
					base_url: Some("https://maps.example.org".to_string()),
					list: Some(vec![StyleConfig {
						name: "{theme}/{language}".to_string(),
						builder: StyleBuilder::Osm,
						options: serde_yaml_ng::from_str("layers: { pois: { minZoom: 14 } }").unwrap(),
						themes: Some(vec!["colorful".to_string(), "gray-dark".to_string()]),
						languages: Some(vec!["local".to_string(), "en".to_string(), "de".to_string()]),
					}]),
				}),
			}
		);
	}
}
