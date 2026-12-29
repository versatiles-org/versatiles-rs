//! An entry of `styles.list`: which requests it answers, and with which
//! options its styles are built.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url as WebUrl;
use serde_json::{Map, Value, json};

use crate::config::{StyleBuilder, StyleConfig};

/// The language that stands for each feature's own name, in the library too.
const LOCAL: &str = "local";

/// The file that every style has in its folder.
pub const STYLE: &str = "style";

/// The public URL of the server.
#[derive(Clone, Debug, PartialEq)]
pub struct BaseUrl {
	/// Without a slash at the end.
	url: String,
	has_path: bool,
}

impl BaseUrl {
	pub fn parse(text: &str) -> Result<BaseUrl> {
		let url = WebUrl::parse(text).with_context(|| format!("styles.base_url '{text}' is not an absolute URL"))?;
		ensure!(
			matches!(url.scheme(), "http" | "https"),
			"styles.base_url '{text}' has to start with http:// or https://"
		);
		ensure!(
			url.query().is_none() && url.fragment().is_none(),
			"styles.base_url '{text}' must not have a query or a fragment"
		);
		ensure!(
			url.username().is_empty() && url.password().is_none(),
			"styles.base_url must not contain a user name or password: it is public"
		);
		Ok(BaseUrl {
			has_path: url.path() != "/",
			url: url.as_str().trim_end_matches('/').to_owned(),
		})
	}

	/// The absolute URL of `path`, which starts with a slash.
	pub fn join(&self, path: &str) -> String {
		format!("{}{path}", self.url)
	}
}

/// A tile source that a builder can use.
struct SourceSlot {
	/// Its key in the library's `urls`.
	key: &'static str,
	/// The name the library looks for it under, `/tiles/{name}/`.
	name: &'static str,
	/// The layer that says that `osm` has it merged in.
	layer: Option<&'static str>,
}

const fn slot(key: &'static str, name: &'static str, layer: Option<&'static str>) -> SourceSlot {
	SourceSlot { key, name, layer }
}

const OSM_SLOTS: &[SourceSlot] = &[
	slot("osm", "osm-vector", None),
	slot("landcover", "landcover-vector", Some("landcover")),
	slot("contours", "contour-vector", Some("contours")),
	slot("bathymetry", "bathymetry-vector", Some("bathymetry")),
	slot("elevation", "elevation-raster", None),
];

const SATELLITE_SLOTS: &[SourceSlot] = &[
	slot("satellite", "satellite-raster", None),
	slot("osm", "osm-vector", None),
	slot("contours", "contour-vector", Some("contours")),
	slot("elevation", "elevation-raster", None),
];

/// What the server's tiles mean for the styles of an entry.
pub struct Tiles {
	/// The library's `urls`.
	urls: Map<String, Value>,
	/// What `{language}` may stand for.
	pub languages: Vec<String>,
	/// Tile sources the entry cannot do without, but the server doesn't have.
	pub missing: Vec<String>,
}

/// What a request chose.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
	pub theme: Option<String>,
	pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
	Text(String),
	Theme,
	Language,
	/// The file of a language in the folder of a style: `style` for the main
	/// language, and the code for every other one.
	LanguageFile,
}

impl Part {
	fn as_str(&self) -> &str {
		match self {
			Part::Text(text) => text,
			Part::Theme => "{theme}",
			Part::Language | Part::LanguageFile => "{language}",
		}
	}
}

/// Where a style is requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
	/// `/assets/styles/{id}/{file}.json`, as our frontend specification has it.
	Folder,
	/// `/styles/{name}.json`, the only one in 5.21.
	Name,
}

impl Place {
	pub fn prefix(self) -> &'static str {
		match self {
			Place::Folder => "/assets/styles/",
			Place::Name => "/styles/",
		}
	}
}

/// What an entry adds to the folder of a style.
pub struct Folder {
	pub id: String,
	/// Whether it has the `style.json`, which every listed style needs.
	pub has_style: bool,
	pub languages: Vec<String>,
	pub variant: Option<String>,
}

/// A checked entry of `styles.list`.
#[derive(Debug)]
pub struct Entry {
	pub name: String,
	pub builder: StyleBuilder,
	/// The name, split up.
	parts: Vec<Part>,
	/// The same style as `{id}/{file}`.
	folder_parts: Vec<Part>,
	options: Map<String, Value>,
	/// What `{theme}` may stand for. Empty without that placeholder.
	pub themes: Vec<String>,
	/// What `{language}` is limited to by the config.
	languages: Option<Vec<String>>,
}

impl Entry {
	/// Checks an entry against the themes of the library.
	pub fn new(config: &StyleConfig, all_themes: &[String]) -> Result<Entry> {
		Self::checked(config, all_themes).with_context(|| format!("in the style '{}'", config.name))
	}

	fn checked(config: &StyleConfig, all_themes: &[String]) -> Result<Entry> {
		let parts = parse_name(&config.name)?;
		let Value::Object(options) =
			serde_json::to_value(&config.options).context("`options` cannot be written as JSON")?
		else {
			bail!("`options` has to be a mapping");
		};

		// The overlay is what has labels and colours in a satellite style.
		let map = match config.builder {
			StyleBuilder::Osm => Some(&options),
			StyleBuilder::Satellite => options.get("osmOverlay").and_then(Value::as_object),
		};
		let without_overlay =
			config.builder == StyleBuilder::Satellite && options.get("osmOverlay") == Some(&Value::Bool(false));
		let has_theme = parts.contains(&Part::Theme);
		let has_language = parts.contains(&Part::Language);

		ensure!(
			!(without_overlay && (has_theme || has_language)),
			"without `osmOverlay` there is nothing that {{theme}} or {{language}} could change"
		);
		ensure!(
			!(has_theme && map.is_some_and(|map| map.contains_key("theme"))),
			"the theme is set in `options` and by {{theme}} in the name"
		);
		ensure!(
			!(has_language && map.is_some_and(|map| map.get("text").and_then(|text| text.get("language")).is_some())),
			"the language is set in `options` and by {{language}} in the name"
		);
		ensure!(
			options.get("urls").and_then(|urls| urls.get("base")).is_none(),
			"`urls.base` is set by `styles.base_url`"
		);
		ensure!(
			has_theme || config.themes.is_none(),
			"`themes` needs {{theme}} in the name"
		);
		ensure!(
			has_language || config.languages.is_none(),
			"`languages` needs {{language}} in the name"
		);

		if let Some(unknown) = config.themes.iter().flatten().find(|theme| !all_themes.contains(theme)) {
			bail!("there is no theme '{unknown}', only: {}", all_themes.join(", "));
		}
		let themes = match (&config.themes, has_theme) {
			(Some(themes), _) => themes.clone(),
			(None, true) => all_themes.to_vec(),
			(None, false) => Vec::new(),
		};

		Ok(Entry {
			name: config.name.clone(),
			builder: config.builder,
			folder_parts: folder_parts(&parts),
			parts,
			options,
			themes,
			languages: config.languages.clone(),
		})
	}

	fn slots(&self) -> &'static [SourceSlot] {
		match self.builder {
			StyleBuilder::Osm => OSM_SLOTS,
			StyleBuilder::Satellite => SATELLITE_SLOTS,
		}
	}

	/// Whether the style is useless without the tiles of `key`.
	fn needs(&self, key: &str) -> bool {
		match (self.builder, key) {
			(StyleBuilder::Osm, "osm") | (StyleBuilder::Satellite, "satellite") => true,
			(StyleBuilder::Satellite, "osm") => self.options.get("osmOverlay") != Some(&Value::Bool(false)),
			_ => false,
		}
	}

	/// Whether the name has `{language}`.
	pub fn has_language(&self) -> bool {
		self.parts.contains(&Part::Language)
	}

	/// Whether the fonts and icons come from the library's default paths.
	pub fn uses_default_assets(&self) -> bool {
		let has = |key| self.options.get("urls").is_some_and(|urls| urls.get(key).is_some());
		!has("glyphsPattern") && !has("sprite")
	}

	/// Whether `name` could be one of this entry's styles, before looking at
	/// the tiles. Cheap, so that it can turn away what is not a style at all.
	pub fn could_match(&self, place: Place, name: &str) -> bool {
		let Some(Part::Text(text)) = self.parts(place).first() else {
			return true;
		};
		name.starts_with(text)
	}

	/// What `name` chooses, if it is one of this entry's styles.
	pub fn matches(&self, place: Place, name: &str, languages: &[String]) -> Option<Choice> {
		self.match_parts(self.parts(place), name, languages)
	}

	fn parts(&self, place: Place) -> &[Part] {
		match place {
			Place::Folder => &self.folder_parts,
			Place::Name => &self.parts,
		}
	}

	/// The entry's URL, with its placeholders. The main language has the file
	/// `style.json` instead of `{language}.json`.
	pub fn path(&self, place: Place) -> String {
		let name: String = self.parts(place).iter().map(Part::as_str).collect();
		format!("{}{name}.json", place.prefix())
	}

	fn match_parts(&self, parts: &[Part], name: &str, languages: &[String]) -> Option<Choice> {
		let Some((part, others)) = parts.split_first() else {
			return name.is_empty().then(Choice::default);
		};
		// By trying the known values, not by splitting: theme names and language
		// codes contain hyphens themselves.
		let try_all = |values: &[String], set: fn(&mut Choice, String)| {
			values.iter().find_map(|value| {
				let rest = name.strip_prefix(value.as_str())?;
				let mut choice = self.match_parts(others, rest, languages)?;
				set(&mut choice, value.clone());
				Some(choice)
			})
		};
		match part {
			Part::Text(text) => self.match_parts(others, name.strip_prefix(text.as_str())?, languages),
			Part::Theme => try_all(&self.themes, |choice, value| choice.theme = Some(value)),
			Part::Language => try_all(languages, |choice, value| choice.language = Some(value)),
			// Always the last part.
			Part::LanguageFile => {
				let language = if name == STYLE {
					main_language(languages)?
				} else {
					languages
						.iter()
						.find(|language| *language == name && *language != LOCAL)?
				};
				Some(Choice {
					theme: None,
					language: Some(language.clone()),
				})
			}
		}
	}

	/// What the entry has below `/assets/styles/`.
	pub fn folders(&self, languages: &[String]) -> Vec<Folder> {
		let (parts, per_language) = match self.folder_parts.split_last() {
			Some((Part::LanguageFile, parts)) => (parts, true),
			_ => (self.folder_parts.as_slice(), false),
		};
		let mut paths = vec![String::new()];
		for part in parts {
			let values: Vec<&str> = match part {
				Part::Text(text) => vec![text],
				Part::Theme => self.themes.iter().map(String::as_str).collect(),
				Part::Language | Part::LanguageFile => languages.iter().map(String::as_str).collect(),
			};
			paths = paths
				.iter()
				.flat_map(|path| values.iter().map(move |value| format!("{path}{value}")))
				.collect();
		}
		paths
			.iter()
			.filter_map(|path| path.rsplit_once('/'))
			.map(|(id, file)| Folder {
				id: id.to_owned(),
				has_style: if per_language {
					!languages.is_empty()
				} else {
					file == STYLE
				},
				languages: if per_language {
					languages
						.iter()
						.filter(|language| *language != LOCAL)
						.cloned()
						.collect()
				} else {
					Vec::new()
				},
				variant: (!per_language && file != STYLE).then(|| file.to_owned()),
			})
			.collect()
	}

	/// Finds the entry's tiles on the server. `tile_json` gives the TileJSON of
	/// a tile source of the server, with absolute URLs.
	///
	/// A TileJSON is put into the style, so that a client needs no request for
	/// it. The user's own `urls` stay as they are, unless they name a tile
	/// source of this server.
	pub fn tiles(&self, base: &BaseUrl, tile_json: impl Fn(&str) -> Result<Option<Value>>) -> Result<Tiles> {
		let mut urls = match self.options.get("urls") {
			Some(Value::Object(urls)) => urls.clone(),
			_ => Map::new(),
		};
		let mut missing = Vec::new();

		for slot in self.slots() {
			let name = match urls.get(slot.key) {
				None => {
					// An address of its own would keep the library from finding
					// the feature in the OSM tiles.
					if let Some(layer) = slot.layer
						&& has_layer(urls.get("osm"), layer)
					{
						continue;
					}
					slot.name.to_owned()
				}
				Some(Value::String(url)) => match source_name(url, base) {
					Some(name) => name.to_owned(),
					None => continue,
				},
				Some(_) => continue,
			};
			if let Some(tile_json) = tile_json(&name)? {
				urls.insert(slot.key.to_owned(), tile_json);
			} else {
				if self.needs(slot.key) {
					missing.push(name.clone());
				}
				if base.has_path {
					urls.insert(
						slot.key.to_owned(),
						json!(base.join(&format!("/tiles/{name}/tiles.json"))),
					);
				}
			}
		}

		// The library takes only the host of `base` for its default paths.
		if base.has_path {
			urls
				.entry("glyphsPattern")
				.or_insert_with(|| json!(base.join("/assets/glyphs/{fontstack}/{range}.pbf")));
			urls
				.entry("sprite")
				.or_insert_with(|| json!([{ "id": "base", "url": base.join("/assets/sprites/base") }]));
		}
		urls.insert("base".to_owned(), json!(base.url));

		Ok(Tiles {
			languages: self.languages_of(urls.get("osm")),
			urls,
			missing,
		})
	}

	/// What `{language}` may stand for, given the TileJSON of the OSM tiles.
	fn languages_of(&self, osm: Option<&Value>) -> Vec<String> {
		if !self.has_language() {
			return Vec::new();
		}
		let Some(Value::Object(osm)) = osm else {
			// Tiles of another server: only the config can know.
			return self.languages.clone().unwrap_or_else(|| vec![LOCAL.to_owned()]);
		};
		let mut available = BTreeSet::new();
		for layer in osm.get("vector_layers").and_then(Value::as_array).into_iter().flatten() {
			for field in layer
				.get("fields")
				.and_then(Value::as_object)
				.into_iter()
				.flat_map(Map::keys)
			{
				// As `VersaTilesStyle.osm.languages` finds them, but only what can
				// stand in a URL as it is.
				if let Some(language) = field.strip_prefix("name_").or_else(|| field.strip_prefix("name:"))
					&& !language.is_empty()
					&& language
						.chars()
						.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
				{
					available.insert(language.to_owned());
				}
			}
		}
		match &self.languages {
			Some(languages) => languages
				.iter()
				.filter(|language| *language == LOCAL || available.contains(*language))
				.cloned()
				.collect(),
			None => std::iter::once(LOCAL.to_owned()).chain(available).collect(),
		}
	}

	/// The options for the library.
	pub fn options(&self, choice: &Choice, tiles: Tiles) -> Value {
		let mut options = self.options.clone();
		options.insert("urls".to_owned(), Value::Object(tiles.urls));
		let map = match self.builder {
			StyleBuilder::Osm => &mut options,
			StyleBuilder::Satellite if choice.theme.is_none() && choice.language.is_none() => {
				return Value::Object(options);
			}
			StyleBuilder::Satellite => object(&mut options, "osmOverlay"),
		};
		if let Some(theme) = &choice.theme {
			map.insert("theme".to_owned(), json!(theme));
		}
		if let Some(language) = &choice.language {
			object(map, "text").insert("language".to_owned(), json!(language));
		}
		Value::Object(options)
	}
}

/// The object at `key`, created if there is none.
fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
	let value = map.entry(key).or_insert(Value::Null);
	if !value.is_object() {
		*value = Value::Object(Map::new());
	}
	value.as_object_mut().expect("was just made an object")
}

fn has_layer(tile_json: Option<&Value>, layer: &str) -> bool {
	tile_json
		.and_then(|tile_json| tile_json.get("vector_layers"))
		.and_then(Value::as_array)
		.is_some_and(|layers| {
			layers
				.iter()
				.any(|l| l.get("id").and_then(Value::as_str) == Some(layer))
		})
}

/// The tile source of this server whose TileJSON `url` is, if it is one.
fn source_name<'a>(url: &'a str, base: &BaseUrl) -> Option<&'a str> {
	url.strip_prefix(base.url.as_str())
		.unwrap_or(url)
		.strip_prefix("/tiles/")?
		.strip_suffix("/tiles.json")
}

/// The language of `style.json`: local names, or else the first one.
fn main_language(languages: &[String]) -> Option<&String> {
	languages
		.iter()
		.find(|language| *language == LOCAL)
		.or(languages.first())
}

/// Turns a name into `{id}/{file}`.
///
/// - `print` is the style `print/style`.
/// - `satellite/nooverlay` already is a file in a folder.
/// - `{theme}.{language}` and `{theme}/{language}` have a file per language.
fn folder_parts(name: &[Part]) -> Vec<Part> {
	let mut parts = name.to_vec();
	if let [before @ .., Part::Text(text), Part::Language] = name
		&& let Some(id) = text.strip_suffix(['.', '/', '-', '_'])
		&& !(id.is_empty() && before.is_empty())
	{
		parts = before.to_vec();
		parts.push(Part::Text(format!("{id}/")));
		parts.push(Part::LanguageFile);
	} else if !name
		.iter()
		.any(|part| matches!(part, Part::Text(text) if text.contains('/')))
	{
		parts.push(Part::Text(format!("/{STYLE}")));
	}
	parts
}

/// Splits a name into text and placeholders.
fn parse_name(name: &str) -> Result<Vec<Part>> {
	let mut parts: Vec<Part> = Vec::new();
	let mut rest = name;
	while !rest.is_empty() {
		let (text, placeholder) = match rest.split_once('{') {
			Some((text, after)) => {
				let (placeholder, after) = after.split_once('}').context("a '{' without a '}'")?;
				rest = after;
				(text, Some(placeholder))
			}
			None => (std::mem::take(&mut rest), None),
		};
		// Nothing that would have to be escaped in a URL.
		if let Some(c) = text
			.chars()
			.find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
		{
			bail!("'{c}' is not allowed in a name, only a-z, A-Z, 0-9, '-', '_', '.' and '/'");
		}
		if !text.is_empty() {
			parts.push(Part::Text(text.to_owned()));
		}
		let part = match placeholder {
			None => continue,
			Some("theme") => Part::Theme,
			Some("language") => Part::Language,
			Some(other) => bail!("unknown placeholder {{{other}}}, only {{theme}} and {{language}} exist"),
		};
		ensure!(!parts.contains(&part), "a placeholder is used twice");
		ensure!(
			matches!(parts.last(), None | Some(Part::Text(_))),
			"two placeholders need something between them, like in '{{theme}}.{{language}}'"
		);
		parts.push(part);
	}

	ensure!(!name.is_empty(), "the name is empty");
	ensure!(
		name.split('/').all(|segment| !matches!(segment, "" | "." | "..")),
		"a name cannot have empty segments, '.' or '..'"
	);
	ensure!(name != "index", "'index' is taken by /styles/index.json");
	Ok(parts)
}

#[cfg(test)]
mod tests {
	use rstest::rstest;

	use super::*;

	fn config(yaml: &str) -> StyleConfig {
		serde_yaml_ng::from_str(yaml).unwrap()
	}

	fn themes() -> Vec<String> {
		["gray", "gray-dark", "colorful"].map(str::to_owned).into()
	}

	fn entry(yaml: &str) -> Entry {
		Entry::new(&config(yaml), &themes()).unwrap()
	}

	fn base() -> BaseUrl {
		BaseUrl::parse("https://x.org").unwrap()
	}

	fn osm_tile_json(layers: &[&str]) -> Value {
		let mut vector_layers = vec![
			json!({ "id": "places", "fields": { "name": "", "name_de": "", "name_zh-Hant": "", "name_": "", "name_a/b": "" } }),
		];
		vector_layers.extend(layers.iter().map(|id| json!({ "id": id, "fields": {} })));
		json!({ "tiles": ["https://x.org/tiles/osm-vector/{z}/{x}/{y}"], "vector_layers": vector_layers })
	}

	/// The tiles of a server with these sources.
	fn tiles(entry: &Entry, base: &BaseUrl, names: &[&str]) -> Tiles {
		entry
			.tiles(base, |name| {
				Ok(names.contains(&name).then(|| match name {
					"osm-vector" => osm_tile_json(&[]),
					_ => json!({ "tiles": [name] }),
				}))
			})
			.unwrap()
	}

	#[rstest]
	#[case("https://x.org", "https://x.org/a", false)]
	#[case("https://x.org/", "https://x.org/a", false)]
	#[case("http://localhost:8080", "http://localhost:8080/a", false)]
	#[case("https://x.org/maps/", "https://x.org/maps/a", true)]
	fn base_urls(#[case] text: &str, #[case] joined: &str, #[case] has_path: bool) {
		let base = BaseUrl::parse(text).unwrap();
		assert_eq!(base.join("/a"), joined);
		assert_eq!(base.has_path, has_path);
	}

	#[rstest]
	#[case("maps.example.org", "not an absolute URL")]
	#[case("ftp://x.org", "http://")]
	#[case("https://x.org/?a=b", "query")]
	#[case("https://me:secret@x.org", "public")]
	fn bad_base_urls(#[case] text: &str, #[case] message: &str) {
		let error = format!("{:#}", BaseUrl::parse(text).unwrap_err());
		assert!(error.contains(message), "{error}");
		assert!(!error.contains("secret"), "{error}");
	}

	#[rstest]
	#[case("colorful.de", Some(("colorful", "de")))]
	#[case("gray.local", Some(("gray", "local")))]
	#[case("gray-dark.zh-Hant", Some(("gray-dark", "zh-Hant")))]
	#[case("colorful", None)]
	#[case("colorful.", None)]
	#[case("colorful.fr", None)]
	#[case("colorful.de.de", None)]
	#[case("pink.de", None)]
	#[case("COLORFUL.de", None)]
	#[case("", None)]
	fn names_are_matched(#[case] name: &str, #[case] expected: Option<(&str, &str)>) {
		let entry = entry("{ name: '{theme}.{language}', builder: osm }");
		let languages = tiles(&entry, &base(), &["osm-vector"]).languages;
		assert_eq!(languages, ["local", "de", "zh-Hant"]);
		let choice = entry
			.matches(Place::Name, name, &languages)
			.map(|c| (c.theme.unwrap(), c.language.unwrap()));
		assert_eq!(choice, expected.map(|(t, l)| (t.to_owned(), l.to_owned())));
	}

	#[test]
	fn names_can_have_folders_and_no_placeholders() {
		let languages = ["de".to_owned()];
		let folder = entry("{ name: 'v1/{language}/{theme}-map', builder: osm }");
		let choice = folder.matches(Place::Name, "v1/de/gray-dark-map", &languages).unwrap();
		assert_eq!(choice.theme.as_deref(), Some("gray-dark"));

		let fixed = entry("{ name: print, builder: osm }");
		assert_eq!(fixed.matches(Place::Name, "print", &[]), Some(Choice::default()));
		assert_eq!(fixed.matches(Place::Name, "print2", &[]), None);
	}

	#[rstest]
	#[case("{ name: '', builder: osm }", "empty")]
	#[case("{ name: index, builder: osm }", "/styles/index.json")]
	#[case("{ name: 'a b', builder: osm }", "' ' is not allowed")]
	#[case("{ name: '../a', builder: osm }", "'..'")]
	#[case("{ name: '/a', builder: osm }", "empty segments")]
	#[case("{ name: '{them}', builder: osm }", "unknown placeholder {them}")]
	#[case("{ name: '{theme', builder: osm }", "without a '}'")]
	#[case("{ name: '{theme}{language}', builder: osm }", "something between")]
	#[case("{ name: '{theme}.{theme}', builder: osm }", "twice")]
	#[case("{ name: '{theme}', builder: osm, options: { theme: gray } }", "theme is set")]
	#[case(
		"{ name: '{language}', builder: osm, options: { text: { language: de } } }",
		"language is set"
	)]
	#[case(
		"{ name: '{language}', builder: satellite, options: { osmOverlay: { text: { language: de } } } }",
		"language is set"
	)]
	#[case(
		"{ name: '{language}', builder: satellite, options: { osmOverlay: false } }",
		"nothing"
	)]
	#[case("{ name: a, builder: osm, options: { urls: { base: b } } }", "styles.base_url")]
	#[case("{ name: a, builder: osm, themes: [gray] }", "needs {theme}")]
	#[case("{ name: a, builder: osm, languages: [de] }", "needs {language}")]
	#[case(
		"{ name: '{theme}', builder: osm, themes: [pink] }",
		"no theme 'pink', only: gray, gray-dark, colorful"
	)]
	fn mistakes_are_refused(#[case] yaml: &str, #[case] message: &str) {
		let error = format!("{:#}", Entry::new(&config(yaml), &themes()).unwrap_err());
		assert!(error.starts_with("in the style '"), "{error}");
		assert!(error.contains(message), "{error}");
	}

	#[test]
	fn themes_and_languages_can_be_limited() {
		let entry = entry("{ name: '{theme}.{language}', builder: osm, themes: [gray], languages: [de, fr] }");
		let languages = tiles(&entry, &base(), &["osm-vector"]).languages;
		assert_eq!(languages, ["de"], "fr is not in the tiles, local not in the list");
		assert!(entry.matches(Place::Name, "gray.de", &languages).is_some());
		assert!(entry.matches(Place::Name, "colorful.de", &languages).is_none());
	}

	#[test]
	fn choices_and_options_are_combined() {
		let osm = entry("{ name: '{theme}.{language}', builder: osm, options: { text: { size: 2 }, sky: true } }");
		let choice = Choice {
			theme: Some("gray".to_owned()),
			language: Some("de".to_owned()),
		};
		let options = osm.options(&choice, tiles(&osm, &base(), &["osm-vector"]));
		assert_eq!(options["theme"], "gray");
		assert_eq!(options["text"], json!({ "size": 2, "language": "de" }));
		assert_eq!(options["sky"], true);
		assert_eq!(options["urls"]["base"], "https://x.org");
		assert_eq!(options["urls"]["osm"], osm_tile_json(&[]));

		let satellite = entry("{ name: '{theme}.{language}', builder: satellite, options: { osmOverlay: true } }");
		let options = satellite.options(&choice, tiles(&satellite, &base(), &["osm-vector", "satellite-raster"]));
		assert_eq!(
			options["osmOverlay"],
			json!({ "theme": "gray", "text": { "language": "de" } })
		);
	}

	#[test]
	fn missing_tiles_are_named() {
		let missing = |yaml: &str, names: &[&str]| tiles(&entry(yaml), &base(), names).missing;
		assert_eq!(
			missing("{ name: a, builder: osm }", &["osm-vector"]),
			Vec::<String>::new()
		);
		assert_eq!(missing("{ name: a, builder: osm }", &["osm"]), ["osm-vector"]);
		assert_eq!(
			missing("{ name: a, builder: satellite }", &["satellite-raster"]),
			["osm-vector"]
		);
		assert_eq!(
			missing(
				"{ name: a, builder: satellite, options: { osmOverlay: false } }",
				&["satellite-raster"]
			),
			Vec::<String>::new()
		);
	}

	#[test]
	fn own_urls_are_kept_unless_they_are_tiles_of_this_server() {
		let entry = entry(
			"{ name: '{language}', builder: osm, options: { urls: { osm: /tiles/osm/tiles.json, \
			 landcover: 'https://x.org/tiles/land/tiles.json', contours: 'https://y.org/c.json' } } }",
		);
		let tiles = entry
			.tiles(&base(), |name| {
				Ok(matches!(name, "osm" | "land").then(|| json!({ "tiles": [name] })))
			})
			.unwrap();
		assert_eq!(tiles.missing, Vec::<String>::new());
		assert_eq!(tiles.urls["osm"], json!({ "tiles": ["osm"] }));
		assert_eq!(tiles.urls["landcover"], json!({ "tiles": ["land"] }));
		assert_eq!(tiles.urls["contours"], "https://y.org/c.json");
	}

	#[test]
	fn tiles_of_another_server_have_the_languages_the_config_names() {
		let languages = |extra: &str| {
			let entry = entry(&format!(
				"{{ name: '{{language}}', builder: osm, options: {{ urls: {{ osm: 'https://y.org/o.json' }} }}{extra} }}"
			));
			tiles(&entry, &base(), &[]).languages
		};
		assert_eq!(languages(""), ["local"]);
		assert_eq!(languages(", languages: [de, en]"), ["de", "en"]);
	}

	/// The library finds features that are merged into the OSM tiles by
	/// itself, but only without an address of their own.
	#[test]
	fn merged_features_are_left_to_the_library() {
		let entry = entry("{ name: a, builder: osm }");
		let tiles = entry
			.tiles(&base(), |name| {
				Ok(Some(match name {
					"osm-vector" => osm_tile_json(&["landcover"]),
					_ => json!({ "tiles": [name] }),
				}))
			})
			.unwrap();
		assert!(!tiles.urls.contains_key("landcover"));
		assert!(tiles.urls.contains_key("contours"));
	}

	#[test]
	fn a_base_url_with_a_path_is_used_for_everything() {
		let base = BaseUrl::parse("https://x.org/maps").unwrap();
		let urls = tiles(&entry("{ name: a, builder: osm }"), &base, &[]).urls;
		for (key, url) in &urls {
			assert!(url.to_string().contains("https://x.org/maps"), "{key}: {url}");
		}
		assert_eq!(urls["contours"], "https://x.org/maps/tiles/contour-vector/tiles.json");
		assert_eq!(
			urls["glyphsPattern"],
			"https://x.org/maps/assets/glyphs/{fontstack}/{range}.pbf"
		);
	}
}
