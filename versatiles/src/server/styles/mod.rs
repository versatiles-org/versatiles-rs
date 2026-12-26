//! MapLibre styles for the server's own tiles, built when they are requested.
//!
//! - `entry` decides which style a request means, and assembles its options.
//! - `engine` runs our JavaScript library with them.
//! - This module keeps the results, and answers the requests.
//!
//! Compiled only with the feature `styles`; `styles_disabled.rs` stands in for
//! it otherwise.
//!
//! ## What keeps the server safe
//! - A client chooses only between names, themes and languages the server
//!   knows. Anything else is a 404 before any JavaScript runs, and a query is
//!   ignored.
//! - Styles are built and compressed one after the other on one thread, so they
//!   take at most one CPU core from the tiles. When too many wait, more get a 503.
//! - The cache has a fixed size. Tens of thousands of possible styles need no
//!   more memory than a few.
//!
//! ## Why nothing has to be invalidated
//! A style is stored under a hash of everything it is built from: the version
//! of the library, the options and the TileJSON of the tiles. If the tiles or
//! the config change, the hash does too. It is also the `ETag`, so that a
//! client with the current style gets its 304 without a build.

mod engine;
mod entry;

use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use arc_swap::ArcSwapOption;
use axum::{
	Router,
	body::Body,
	extract::State,
	http::{HeaderMap, HeaderValue, Uri, header},
	response::Response,
	routing::get,
};
use dashmap::DashMap;
use moka::future::Cache;
use serde_json::{Value, json};
use versatiles_core::{Blob, TileCompression, compression::TargetCompression};
use xxhash_rust::xxh3::Xxh3;

use self::{
	engine::{Engine, EngineError, LIBRARY_VERSION, Limits},
	entry::{BaseUrl, Choice, Entry, Tiles},
};
use super::{
	encoding::get_encoding,
	handlers::{self, StaticHandlerState, error_500, error_503, if_none_match, not_modified, ok_tagged, serve_static},
	sources::{ServerTileSource, SourceResponse, StaticSource},
	utils::Url,
};
use crate::config::StylesConfig;

/// What a browser may do with a style: keep it, but ask before using it. The
/// answer is an empty 304 unless the tiles or the config changed. As for
/// static files, see [`DEFAULT_STATIC_CACHE_CONTROL`](crate::config::DEFAULT_STATIC_CACHE_CONTROL).
const CACHE_CONTROL: &str = "no-cache";

/// How much memory the built styles may take, in bytes. A style with its
/// TileJSON has about 150 KB, and about 10 KB compressed.
const CACHE_SIZE: u64 = 16 << 20;

/// What an entry of the cache takes besides the style.
const CACHE_OVERHEAD: usize = 200;

type TileSources = Arc<DashMap<String, Arc<ServerTileSource>>>;

/// A built style, compressed with brotli, or why the library refused it: that
/// takes as long to find out, so it is kept as well.
type Built = Result<Arc<Blob>, Arc<str>>;

/// The styles of one config.
pub(super) struct Styles {
	config: StylesConfig,
	base: BaseUrl,
	entries: Vec<Entry>,
	engine: Arc<Engine>,
	cache: Cache<u128, Built>,
}

/// A request for one style, not yet built.
struct Request {
	key: u128,
	builder: &'static str,
	options: String,
}

/// The styles a running server offers, if any. A reload replaces them.
#[derive(Clone, Default)]
pub(super) struct StylesHandle {
	current: Arc<ArcSwapOption<Styles>>,
}

impl StylesHandle {
	/// Checks the config and gets everything ready for [`install`](Self::install).
	///
	/// The engine is started for the first config with styles, and kept for
	/// the ones after it. No style is built.
	pub(super) async fn prepare(&self, config: Option<&StylesConfig>) -> Result<Option<Arc<Styles>>> {
		let Some(config) = config else {
			return Ok(None);
		};
		let current = self.current.load_full();
		if let Some(current) = &current
			&& current.config == *config
		{
			return Ok(Some(Arc::clone(current)));
		}
		let engine = match current {
			Some(current) => Arc::clone(&current.engine),
			None => Arc::new(Engine::start(Limits::default()).await?),
		};
		Ok(Some(Arc::new(Styles::new(config, engine, CACHE_SIZE)?)))
	}

	/// Offers the prepared styles from now on, and logs what is wrong with them.
	pub(super) async fn install(
		&self,
		styles: Option<Arc<Styles>>,
		tile_sources: &TileSources,
		static_sources: &[StaticSource],
	) {
		if let Some(styles) = &styles {
			styles.log(tile_sources);
			styles.check_assets(static_sources).await;
		}
		self.current.store(styles);
	}

	/// Attaches `/styles/`. What is not a style there is looked for in the
	/// static files, as without this route.
	pub(super) fn add_to_app(
		&self,
		app: Router,
		tile_sources: TileSources,
		static_files: StaticHandlerState,
		with_index: bool,
	) -> Router {
		let state = HandlerState {
			styles: self.clone(),
			tile_sources,
			static_files,
			with_index,
		};
		app.merge(
			Router::new()
				.route("/styles/{*path}", get(serve_style))
				.with_state(state),
		)
	}
}

#[derive(Clone)]
struct HandlerState {
	styles: StylesHandle,
	tile_sources: TileSources,
	static_files: StaticHandlerState,
	/// Whether `/styles/index.json` is served.
	with_index: bool,
}

async fn serve_style(uri: Uri, headers: HeaderMap, State(state): State<HandlerState>) -> Response<Body> {
	let path = Url::from(uri.path());
	if let Some(styles) = state.styles.current.load_full()
		&& let Some(name) = path
			.str
			.strip_prefix("/styles/")
			.and_then(|path| path.strip_suffix(".json"))
	{
		let mut target = get_encoding(&headers);
		if state.static_files.minimal_recompression {
			target.set_fast_compression();
		}
		let known = headers.get(header::IF_NONE_MATCH);

		if name == "index" {
			if state.with_index {
				return styles.answer_index(&state.tile_sources, target, known).await;
			}
		} else {
			match styles.find(name, &state.tile_sources) {
				Ok(Some(request)) => return styles.answer(name, request, target, known).await,
				Ok(None) => {}
				Err(error) => {
					log::warn!("send 500 for the style '{name}': {error:#}");
					return error_500();
				}
			}
		}
	}

	serve_static(uri, headers, State(state.static_files)).await
}

impl Styles {
	fn new(config: &StylesConfig, engine: Arc<Engine>, cache_size: u64) -> Result<Styles> {
		let Some(base_url) = &config.base_url else {
			bail!("`styles` needs the public URL of this server: set `styles.base_url` or --styles-base-url");
		};
		let list = config.list.clone().unwrap_or_else(StylesConfig::default_list);
		let entries = list
			.iter()
			.map(|entry| Entry::new(entry, engine.themes()))
			.collect::<Result<Vec<_>>>()?;
		for (index, entry) in entries.iter().enumerate() {
			ensure!(
				entries[..index].iter().all(|other| other.name != entry.name),
				"the style '{}' is defined more than once",
				entry.name
			);
		}

		Ok(Styles {
			config: config.clone(),
			base: BaseUrl::parse(base_url)?,
			entries,
			engine,
			cache: Cache::builder()
				.max_capacity(cache_size)
				.weigher(|_, built: &Built| {
					let size = match built {
						Ok(blob) => usize::try_from(blob.len()).unwrap_or(usize::MAX),
						Err(message) => message.len(),
					};
					u32::try_from(size.saturating_add(CACHE_OVERHEAD)).unwrap_or(u32::MAX)
				})
				.build(),
		})
	}

	/// The tiles an entry finds on the server.
	fn tiles(&self, entry: &Entry, tile_sources: &TileSources) -> Result<Tiles> {
		entry.tiles(&self.base, |name| {
			let Some(source) = tile_sources.get(name).map(|entry| Arc::clone(entry.value())) else {
				return Ok(None);
			};
			let mut tile_json: Value = serde_json::from_slice(source.tile_json()?.as_slice())
				.with_context(|| format!("reading the TileJSON of '{name}'"))?;
			tile_json["tiles"] = json!([self.base.join(&source.prefix.join_as_string("{z}/{x}/{y}"))]);
			Ok(Some(tile_json))
		})
	}

	/// The style called `name`, if there is one.
	fn find(&self, name: &str, tile_sources: &TileSources) -> Result<Option<Request>> {
		for entry in &self.entries {
			if !entry.could_match(name) {
				continue;
			}
			let tiles = self.tiles(entry, tile_sources)?;
			if !tiles.missing.is_empty() {
				continue;
			}
			if let Some(choice) = entry.matches(name, &tiles.languages) {
				return Ok(Some(Self::request(entry, &choice, tiles)));
			}
		}
		Ok(None)
	}

	fn request(entry: &Entry, choice: &Choice, tiles: Tiles) -> Request {
		let builder = entry.builder.as_str();
		let options = entry.options(choice, tiles).to_string();
		let mut hash = Xxh3::new();
		for part in [LIBRARY_VERSION, builder, options.as_str()] {
			hash.update(part.as_bytes());
			hash.update(&[0]);
		}
		Request {
			key: hash.digest128(),
			builder,
			options,
		}
	}

	async fn answer(
		&self,
		name: &str,
		request: Request,
		target: TargetCompression,
		known: Option<&HeaderValue>,
	) -> Response<Body> {
		let etag = format!("W/\"{:032x}\"", request.key);
		if if_none_match(known, &etag) {
			return not_modified(&etag, CACHE_CONTROL);
		}
		match self.built(name, request).await {
			Ok(Ok(blob)) => {
				let result = SourceResponse {
					blob: Blob::clone(&blob),
					compression: TileCompression::Brotli,
					mime: "application/json".to_owned(),
				};
				ok_tagged(result, target, CACHE_CONTROL, &etag).await
			}
			Ok(Err(_)) => error_500(),
			Err(EngineError::Busy) => {
				log::debug!("send 503 for the style '{name}': {}", EngineError::Busy);
				error_503()
			}
			Err(error) => {
				log::error!("cannot build the style '{name}': {error}");
				error_500()
			}
		}
	}

	/// The style from the cache, or built now. Requests for a style that is
	/// being built wait for it, instead of building it again.
	async fn built(&self, name: &str, request: Request) -> Result<Built, EngineError> {
		let build = async {
			match self.engine.build(request.builder, request.options).await {
				Ok(style) => {
					log::debug!("built the style '{name}': {} bytes compressed", style.len());
					Ok(Ok(Arc::new(style)))
				}
				Err(EngineError::Refused(message)) => {
					// Once per style, not once per request.
					log::error!("the style '{name}' cannot be built, check its `options`: {message}");
					Ok(Err(Arc::from(message)))
				}
				Err(error) => Err(error),
			}
		};
		self
			.cache
			.try_get_with(request.key, build)
			.await
			.map_err(|error: Arc<EngineError>| EngineError::clone(&error))
	}

	/// `/styles/index.json`: every entry with what its placeholders may stand
	/// for. Not every combination, which could be thousands.
	async fn answer_index(
		&self,
		tile_sources: &TileSources,
		target: TargetCompression,
		known: Option<&HeaderValue>,
	) -> Response<Body> {
		let mut list = Vec::new();
		for entry in &self.entries {
			let tiles = match self.tiles(entry, tile_sources) {
				Ok(tiles) if tiles.missing.is_empty() => tiles,
				Ok(_) => continue,
				Err(error) => {
					log::warn!("the style '{}' is left out of the list: {error:#}", entry.name);
					continue;
				}
			};
			let mut item = json!({
				"name": entry.name,
				"builder": entry.builder.as_str(),
				"url": self.base.join(&format!("/styles/{}.json", entry.name)),
			});
			if !entry.themes.is_empty() {
				item["themes"] = json!(entry.themes);
			}
			if entry.has_language() {
				item["languages"] = json!(tiles.languages);
			}
			list.push(item);
		}

		let blob = Blob::from(Value::Array(list).to_string());
		let etag = handlers::etag(&blob);
		if if_none_match(known, &etag) {
			return not_modified(&etag, CACHE_CONTROL);
		}
		let result = SourceResponse {
			blob,
			compression: TileCompression::Uncompressed,
			mime: "application/json".to_owned(),
		};
		ok_tagged(result, target, CACHE_CONTROL, &etag).await
	}

	/// Logs which entries are offered, and why others are not.
	fn log(&self, tile_sources: &TileSources) {
		for entry in &self.entries {
			let url = format!("/styles/{}.json", entry.name);
			match self.tiles(entry, tile_sources) {
				Ok(tiles) if tiles.missing.is_empty() => {
					log::info!(
						"add style: {url} <- {} (@versatiles/style {LIBRARY_VERSION})",
						entry.builder
					);
				}
				Ok(tiles) => {
					let missing = tiles.missing.join("' and '");
					let message = format!(
						"the style {url} is not offered, because there are no tiles named '{missing}'. If they have \
						 another name, set `options.urls`, e.g. `urls: {{ osm: /tiles/NAME/tiles.json }}`"
					);
					// Nobody asked for the default entries one by one.
					if self.config.list.is_some() {
						log::warn!("{message}");
					} else {
						log::info!("{message}");
					}
				}
				Err(error) => log::warn!("the style {url} is not offered: {error:#}"),
			}
		}
	}

	/// Warns if the styles need fonts and icons that the server doesn't have.
	async fn check_assets(&self, static_sources: &[StaticSource]) {
		if !self.entries.iter().any(Entry::uses_default_assets) {
			return;
		}
		for (what, path) in [
			("fonts", "/assets/glyphs/noto_sans_regular/0-255.pbf"),
			("icons", "/assets/sprites/base.json"),
		] {
			let url = Url::from(path);
			let mut found = false;
			for source in static_sources {
				found = found || source.get_data(&url, &TargetCompression::from_none()).await.is_some();
			}
			if !found {
				log::warn!(
					"the styles need {what}, but no static source has {path}. Add a bundle from \
					 https://github.com/versatiles-org/versatiles-frontend/releases with --static"
				);
			}
		}
	}
}

#[cfg(test)]
mod tests;
