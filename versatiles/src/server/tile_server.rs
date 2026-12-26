//! VersaTiles HTTP server lifecycle and composition.
//!
//! This module wires together the public HTTP surface for serving tiles and static assets.
//! The *logic* is intentionally split into focused modules:
//! - `handlers` implement the concrete HTTP handlers and response helpers.
//! - `routes` composes handlers into an Axum `Router`.
//! - `encoding` parses `Accept-Encoding` into our internal compression bitset.
//! - `cors` builds a `CorsLayer` from user-configurable origin patterns.
//!
//! `tile_server.rs` owns *lifecycle* concerns only: configuration ingestion,
//! building the router, applying cross-cutting middlewares (CORS, backpressure,
//! timeouts, panic catching), listening on a socket, graceful shutdown, and
//! a tiny `/status` probe for liveness checks. `listener` accepts and serves
//! the connections, and limits how long a client may hold one.

use std::{
	path::Path,
	sync::{Arc, Mutex},
};

use anyhow::{Result, bail};
use arc_swap::ArcSwap;
use axum::{
	BoxError, Router,
	error_handling::HandleErrorLayer,
	http::{
		StatusCode,
		header::{self, HeaderName, HeaderValue},
	},
	response::IntoResponse,
	routing::get,
};
use dashmap::DashMap;
use tokio::{net::TcpListener, sync::oneshot};
use tower::{
	ServiceBuilder, buffer::BufferLayer, limit::ConcurrencyLimitLayer, load_shed::LoadShedLayer, timeout::TimeoutLayer,
};
use tower_http::{catch_panic::CatchPanicLayer, set_header::SetResponseHeaderLayer};
use versatiles_container::{DataLocation, SharedTileSource, TilesRuntime};
use versatiles_derive::context;

use super::{
	cors,
	handlers::StaticHandlerState,
	listener::{self, ConnectionLimits},
	reload::{MountedStatic, ReloadHandle},
	routes, sources,
	styles::StylesHandle,
};
use crate::config::{Config, StaticSourceConfig, TileSourceConfig};

/// How long [`TileServer::stop`] waits for requests in flight to finish.
///
/// Well under the 10 s that Docker and Kubernetes' defaults leave between
/// SIGTERM and SIGKILL (30 s for Kubernetes), so that the process still exits
/// by itself when a request does not finish in time.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a request may take before it is answered with a 503.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Thin orchestration layer for the VersaTiles HTTP server.
///
/// This type is intentionally small: it stores configuration and composes the
/// router and global middleware stack, but delegates request handling and routing
/// to dedicated modules. The important guarantees are:
/// - **Idempotent start/stop:** starting twice stops the previous instance; stopping twice is a no-op.
/// - **Graceful shutdown:** in-flight requests are allowed to finish (up to a timeout).
/// - **Backpressure by default:** global limits protect the process from overload.
///
/// Typical usage in tests:
/// ```no_run
/// # use versatiles::{config::Config, server::TileServer};
/// # async fn demo(mut server: TileServer) {
/// server.start().await.unwrap();
/// // ... run requests ...
/// server.stop().await; // wait until the listening task has finished
/// # }
/// ```
pub struct TileServer {
	ip: String,
	port: u16,
	/// Tile sources stored in a lock-free concurrent HashMap for dynamic hot-reload.
	/// DashMap provides lock-free reads (serving tiles) with sharded locking for writes (add/remove).
	tile_sources: Arc<DashMap<String, Arc<sources::ServerTileSource>>>,
	/// Static sources stored in a lock-free arc-swapped Vec for dynamic hot-reload.
	/// ArcSwap allows lock-free reads (serving files) and copy-on-write updates (add/remove).
	static_sources: Arc<ArcSwap<Vec<sources::StaticSource>>>,
	/// One-shot channel to signal graceful shutdown to the serving task.
	exit_signal: Option<oneshot::Sender<()>>,
	/// Join handle for the serving task; awaited in `stop()` to ensure shutdown completes.
	join: Option<tokio::task::JoinHandle<()>>,
	/// How long `stop()` waits for requests in flight. A field so that a test
	/// can shorten it; everything else leaves it at [`SHUTDOWN_TIMEOUT`].
	shutdown_timeout: std::time::Duration,
	/// How long a request may take. A field so that tests can shorten it;
	/// everything else leaves it at [`REQUEST_TIMEOUT`].
	request_timeout: std::time::Duration,
	/// How many connections may be open, and how long a slow or idle client
	/// may hold one. A field so that tests can shorten it.
	connection_limits: ConnectionLimits,
	/// If true, prefer faster (lower ratio) recompression when negotiating encodings.
	minimal_recompression: bool,
	/// `Cache-Control` sent with every served tile and `tiles.json`. Validated
	/// when the server is built, so a malformed value fails at startup. Static
	/// sources carry their own.
	cache_control: Arc<str>,
	/// Whether `/tiles/index.json`, the list of tile sources, is left out.
	/// `/status` is served either way.
	disable_api: bool,
	/// Whether a symlink in a served folder may resolve outside it.
	follow_symlinks: bool,
	runtime: TilesRuntime,
	/// Configured CORS origins (supports `*`, prefix/suffix wildcard, or `/regex/`).
	cors_allowed_origins: Vec<String>,
	cors_max_age_seconds: u64,
	/// Extra response headers as configured.
	extra_response_headers: Vec<(HeaderName, HeaderValue)>,
	/// Shadow of tile-source configs at last successful load/reload — used for diffing.
	pub(super) current_tile_configs: Arc<Mutex<Vec<TileSourceConfig>>>,
	/// The static sources the config named, as mounted at the last load/reload — used for diffing.
	pub(super) mounted_static: Arc<Mutex<Vec<MountedStatic>>>,
	/// The styles the server builds on request, if the config has any.
	styles: StylesHandle,
}

impl TileServer {
	/// A server wired to the silent test runtime, for tests that need one
	/// without a config file.
	#[cfg(test)]
	#[must_use]
	pub fn new_test(ip: &str, port: u16, minimal_recompression: bool, disable_api: bool) -> TileServer {
		let runtime = crate::runtime::create_test_runtime();
		TileServer {
			ip: ip.to_owned(),
			port,
			tile_sources: Arc::new(DashMap::new()),
			static_sources: Arc::new(ArcSwap::from_pointee(Vec::new())),
			exit_signal: None,
			shutdown_timeout: SHUTDOWN_TIMEOUT,
			request_timeout: REQUEST_TIMEOUT,
			connection_limits: ConnectionLimits::default(),
			join: None,
			minimal_recompression,
			cache_control: Arc::from(super::handlers::DEFAULT_CACHE_CONTROL),
			disable_api,
			follow_symlinks: false,
			runtime,
			cors_allowed_origins: crate::config::CorsConfig::default().allowed_origins,
			cors_max_age_seconds: crate::config::DEFAULT_CORS_MAX_AGE_SECONDS,
			extra_response_headers: Vec::new(),
			current_tile_configs: Arc::new(Mutex::new(Vec::new())),
			mounted_static: Arc::new(Mutex::new(Vec::new())),
			styles: StylesHandle::default(),
		}
	}

	/// Construct a server from `Config` and a `ContainerRegistry`.
	///
	/// This ingests tile and static sources, applying optional on-the-fly
	/// transforms (e.g., `flip_y`, `swap_xy`) and compression overrides.
	#[context("building tile server from config")]
	pub async fn from_config(config: Config, runtime: TilesRuntime) -> Result<TileServer> {
		let mut parsed_headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
		for (k, v) in &config.extra_response_headers {
			let name =
				HeaderName::from_bytes(k.as_bytes()).map_err(|e| anyhow::anyhow!("invalid header name {k:?}: {e}"))?;
			let value = HeaderValue::from_str(v).map_err(|e| anyhow::anyhow!("invalid header value for {k:?}: {e}"))?;
			parsed_headers.push((name, value));
		}

		// Reject a malformed value at startup rather than on the first request,
		// where it would surface as a failed response build.
		let cache_control = config
			.server
			.cache_control
			.unwrap_or_else(|| super::handlers::DEFAULT_CACHE_CONTROL.to_string());
		HeaderValue::from_str(&cache_control)
			.map_err(|e| anyhow::anyhow!("invalid server.cache_control value {cache_control:?}: {e}"))?;

		let mut server = TileServer {
			ip: config.server.ip.unwrap_or("0.0.0.0".into()),
			port: config.server.port.unwrap_or(8080),
			tile_sources: Arc::new(DashMap::new()),
			static_sources: Arc::new(ArcSwap::from_pointee(Vec::new())),
			exit_signal: None,
			shutdown_timeout: SHUTDOWN_TIMEOUT,
			request_timeout: REQUEST_TIMEOUT,
			connection_limits: ConnectionLimits::default(),
			join: None,
			minimal_recompression: config.server.minimal_recompression.unwrap_or(false),
			cache_control: Arc::from(cache_control.as_str()),
			disable_api: config.server.disable_api.unwrap_or(false),
			follow_symlinks: config.server.follow_symlinks.unwrap_or(false),
			runtime,
			cors_allowed_origins: config.cors.allowed_origins.clone(),
			cors_max_age_seconds: config
				.cors
				.max_age_seconds
				.unwrap_or(crate::config::DEFAULT_CORS_MAX_AGE_SECONDS),
			extra_response_headers: parsed_headers,
			current_tile_configs: Arc::new(Mutex::new(Vec::new())),
			mounted_static: Arc::new(Mutex::new(Vec::new())),
			styles: StylesHandle::default(),
		};

		// Before the sources, which can take a while to open.
		let styles = server.styles.prepare(config.styles.as_ref()).await?;

		for tile_config in &config.tile_sources {
			server.add_tile_source_config(tile_config).await?;
		}

		for static_config in &config.static_sources {
			server.add_static_source_config(static_config).await?;
		}

		let static_sources = server.static_sources.load_full();
		server
			.styles
			.install(styles, &server.tile_sources, &static_sources)
			.await;

		// Nothing else has been mounted yet, so configs and sources line up.
		let mounted_static = config
			.static_sources
			.into_iter()
			.zip(server.static_sources.load().iter().cloned())
			.map(|(config, source)| MountedStatic {
				config,
				follow_symlinks: server.follow_symlinks,
				source,
			})
			.collect();

		*server.current_tile_configs.lock().unwrap() = config.tile_sources;
		*server.mounted_static.lock().unwrap() = mounted_static;

		Ok(server)
	}

	#[context("adding tile source from config: {tile_config:?}")]
	async fn add_tile_source_config(&mut self, tile_config: &TileSourceConfig) -> Result<()> {
		let name = tile_config.name.clone().unwrap_or(tile_config.src.name()?.to_string());

		log::debug!(
			"add source: name='{}', path={:?}",
			tile_config.name.as_deref().unwrap_or("<unnamed>"),
			tile_config.src,
		);

		let source = sources::ServerTileSource::open(tile_config.src.clone(), &name, &self.runtime).await?;
		self.mount_tile_source(source, &tile_config.aliases)
	}

	/// Add a tile source dynamically while server is running.
	///
	/// Returns error if a source or alias with this name already exists or if URL prefix collides.
	/// Can be called before or after `start()` - changes take effect immediately.
	pub async fn add_tile_source(&mut self, name: String, reader: SharedTileSource) -> Result<()> {
		self.add_tile_source_with_aliases(name, &[], reader).await
	}

	/// Add a tile source that is also served under each of `aliases`, as
	/// [`add_tile_source`](Self::add_tile_source) does.
	///
	/// An alias serves the same tiles from the same reader, and its
	/// `tiles.json` points to the URLs under `name`. `/tiles/index.json` lists
	/// only `name`.
	///
	/// Returns error if any of the names is already served, or if its URL
	/// prefix collides with another one's.
	#[context("adding tile source: id='{name}'")]
	pub async fn add_tile_source_with_aliases(
		&mut self,
		name: String,
		aliases: &[String],
		reader: SharedTileSource,
	) -> Result<()> {
		log::debug!("add source: id='{name}', aliases={aliases:?}, source={reader:?}");

		// Create ServerTileSource (validates and wraps reader)
		self.mount_tile_source(sources::ServerTileSource::from(reader, &name)?, aliases)
	}

	/// Serves `source` under its name and `aliases`, unless one is taken.
	fn mount_tile_source(&self, source: sources::ServerTileSource, aliases: &[String]) -> Result<()> {
		let source_arc = Arc::new(source);
		let name = &source_arc.id;
		let names = sources::ServerTileSource::served_names(name, aliases)?;

		for key in &names {
			let new_prefix = sources::ServerTileSource::prefix_for(key);
			let new = sources::ServerTileSource::describe(key, name);
			for entry in self.tile_sources.iter() {
				let (other_key, other_source) = entry.pair();
				let other = sources::ServerTileSource::describe(other_key, &other_source.id);
				// Check for ID collision
				if other_key == key {
					if new == other {
						bail!("{new} already exists");
					}
					bail!("cannot add {new}: '{key}' already exists as {other}");
				}
				// Check URL prefix collision with existing sources
				if sources::ServerTileSource::names_collide(key, other_key) {
					let other_prefix = sources::ServerTileSource::prefix_for(other_key);
					bail!("URL prefix collision: new {new} ({new_prefix}) conflicts with existing {other} ({other_prefix})");
				}
			}
		}

		// Insert into DashMap (lock-free!). Aliases are extra keys for the same
		// source, which is how a request finds it.
		for key in names {
			self.tile_sources.insert(key, Arc::clone(&source_arc));
		}

		log::info!("added tile source: id='{name}', prefix='{}'", source_arc.prefix);
		for alias in aliases {
			log::info!("added alias: '{alias}' of tile source '{name}'");
		}
		Ok(())
	}

	/// Remove a tile source dynamically while server is running, together
	/// with its aliases.
	///
	/// Returns true if the source was found and removed, false if not found.
	/// `name` is the name the source was added under: an alias of it removes
	/// nothing, as that would leave the source half served.
	/// In-flight requests to the removed source will complete successfully
	/// due to Arc reference counting.
	pub fn remove_tile_source(&mut self, name: &str) -> Result<bool> {
		let is_source = self
			.tile_sources
			.get(name)
			.is_some_and(|entry| entry.value().id == name);

		if is_source {
			self.tile_sources.retain(|_, source| source.id != name);
			log::info!("removed tile source: id='{name}'");
			Ok(true)
		} else {
			log::debug!("tile source '{name}' not found for removal");
			Ok(false)
		}
	}

	/// Register a static file source mounted at `url_prefix`.
	///
	/// Uses read-copy-update (RCU) for lock-free hot-reload.
	/// Can be called before or after `start()` - changes take effect immediately.
	#[context("adding static source: path={path:?}, url_prefix='{url_prefix}'")]
	pub async fn add_static_source(&mut self, path: &Path, url_prefix: &str) -> Result<()> {
		self
			.add_static_source_from_location(&DataLocation::from(path), url_prefix)
			.await
	}

	/// Register a static file source from a `DataLocation` mounted at `url_prefix`.
	///
	/// Accepts a local path (directory or tar archive) or a remote URL pointing
	/// to a tar archive. Uses read-copy-update (RCU) for lock-free hot-reload.
	/// Can be called before or after `start()` - changes take effect immediately.
	///
	/// The files are sent with
	/// [`DEFAULT_STATIC_CACHE_CONTROL`](crate::config::DEFAULT_STATIC_CACHE_CONTROL);
	/// [`add_static_source_config`](Self::add_static_source_config) takes another.
	pub async fn add_static_source_from_location(&mut self, location: &DataLocation, url_prefix: &str) -> Result<()> {
		self
			.add_static_source_config(&StaticSourceConfig {
				src: location.clone(),
				prefix: Some(url_prefix.to_string()),
				cache_control: None,
				immutable: Vec::new(),
			})
			.await
	}

	/// Register a static file source given as a `static` entry of the config.
	///
	/// Mounted at the entry's `prefix` (default `/`) and sent with its
	/// `cache_control` (default
	/// [`DEFAULT_STATIC_CACHE_CONTROL`](crate::config::DEFAULT_STATIC_CACHE_CONTROL)),
	/// or with [`IMMUTABLE_CACHE_CONTROL`](crate::config::IMMUTABLE_CACHE_CONTROL)
	/// where one of its `immutable` patterns matches.
	/// Uses read-copy-update (RCU) for lock-free hot-reload.
	/// Can be called before or after `start()` - changes take effect immediately.
	#[context("adding static source: {config:?}")]
	pub async fn add_static_source_config(&mut self, config: &StaticSourceConfig) -> Result<()> {
		let location = &config.src;
		let url_prefix = config.prefix.as_deref().unwrap_or("/");
		log::debug!("add static: {location:?}");
		let source = sources::StaticSource::from_config(config, self.follow_symlinks).await?;
		self.static_sources.rcu(|old| {
			let mut new = (**old).clone();
			new.push(source.clone());
			new
		});
		log::info!("added static source: location={location:?}, url_prefix='{url_prefix}'");
		Ok(())
	}

	/// Remove a static source by URL prefix.
	///
	/// Returns true if a source was removed, false if prefix not found.
	/// In-flight requests to the removed source will complete successfully.
	/// Uses read-copy-update (RCU) for lock-free hot-reload.
	pub fn remove_static_source(&mut self, url_prefix: &str) -> Result<bool> {
		let target_prefix = crate::server::Url::from(url_prefix).to_dir();

		let initial_len = self.static_sources.load().len();
		self.static_sources.rcu(|old| {
			let new: Vec<_> = old
				.iter()
				.filter(|source| source.prefix() != &target_prefix)
				.cloned()
				.collect();
			new
		});
		let was_removed = self.static_sources.load().len() < initial_len;

		if was_removed {
			log::info!("removed static source: url_prefix='{url_prefix}'");
		} else {
			log::debug!("static source '{url_prefix}' not found for removal");
		}

		Ok(was_removed)
	}

	/// Start listening and serving requests.
	///
	/// - Idempotent: if already running, the previous instance is stopped first.
	/// - Builds the router (`routes`), applies CORS and global protection layers,
	///   then spawns the accept loop in `listener`, with graceful shutdown support.
	#[context("starting tile server")]
	pub async fn start(&mut self) -> Result<()> {
		// If already running, stop first to avoid port conflicts and leaked tasks.
		if self.exit_signal.is_some() || self.join.is_some() {
			self.stop().await;
		}

		log::info!("starting server");

		// Build the router
		let mut router = Router::new().route("/status", get(|| async { "ready!" }));
		router = self.add_tile_sources_to_app(router);
		if !self.disable_api {
			router = self.add_api_to_app(router).await?;
		}
		router = self.styles.add_to_app(
			router,
			Arc::clone(&self.tile_sources),
			StaticHandlerState {
				sources: Arc::clone(&self.static_sources),
				minimal_recompression: self.minimal_recompression,
			},
			!self.disable_api,
		);
		router = self.add_static_sources_to_app(router);

		// --- Global backpressure & protection layers ---
		// The order of layers matters. From innermost to outermost:
		//   LoadShed → ConcurrencyLimit → Buffer → Timeout → CatchPanic → HandleError
		// We apply `HandleErrorLayer` outermost so Axum observes an `Infallible` error type.
		let global_concurrency = 256usize; // tune based on CPU and workload
		let global_buffer = 512usize; // bounded queue in front of the service
		let request_timeout = self.request_timeout; // hard per-request cap

		let overload_handler = HandleErrorLayer::new(|_err: BoxError| async move {
			// Map timeouts, loadshed, and buffer-closed errors to a clear 503.
			// 503 is cache-aware and plays well with upstream retries; 429 is reserved for per-client rate limits.
			let mut resp = (StatusCode::SERVICE_UNAVAILABLE, "Service overloaded, try later").into_response();
			resp
				.headers_mut()
				.insert("Retry-After", "2".parse().expect("literal is valid header value"));
			Ok::<_, std::convert::Infallible>(resp)
		});

		let protection = ServiceBuilder::new()
			// Handle all tower errors at the very outside so Router sees Infallible.
			.layer(overload_handler)
			// Don't let panics kill the process.
			.layer(CatchPanicLayer::new())
			// Hard cap per-request wall time.
			.layer(TimeoutLayer::new(request_timeout))
			// Bounded queue in front of the service.
			.layer(BufferLayer::new(global_buffer))
			// Cap in-flight work.
			.layer(ConcurrencyLimitLayer::new(global_concurrency))
			// If saturated, fail fast.
			.layer(LoadShedLayer::new());

		router = router.layer(protection);

		// The layers that put headers on a response go around the protection
		// layers, not inside them: the 503 is made out there, and used to leave
		// without any of these. A browser then reported a failed CORS check
		// where the server had said "try again later".
		let cors_layer = cors::build_cors_layer(&self.cors_allowed_origins, self.cors_max_age_seconds)?;
		router = router.layer(ServiceBuilder::new().layer(cors_layer));

		// Tell the browser to trust the `Content-Type` we sent rather than
		// guessing from the bytes. An unknown extension in a static folder falls
		// back to `application/octet-stream` (`utils::guess_mime`), and a sniffing
		// browser will happily decide that an uploaded blob is HTML and run it
		// against this origin.
		//
		// Applied *inside* the extra-header layers below, so an operator who sets
		// `X-Content-Type-Options` in `extra_response_headers` still wins.
		router = router.layer(SetResponseHeaderLayer::if_not_present(
			header::X_CONTENT_TYPE_OPTIONS,
			HeaderValue::from_static("nosniff"),
		));

		// Apply any extra response headers from configuration (overriding existing values).
		for (name, value) in self.extra_response_headers.iter().cloned() {
			router = router.layer(SetResponseHeaderLayer::overriding(name, value));
		}

		let addr = format!("{}:{}", self.ip, self.port);
		log::info!("server binding on {addr}");

		let listener = TcpListener::bind(&addr).await?;
		// If we asked for an ephemeral port (0), record the actual assigned port for test URLs.
		if self.port == 0 {
			self.port = listener.local_addr()?.port();
			println!("VERSATILES_PORT={}", self.port);
		}
		let (tx, rx) = oneshot::channel::<()>();

		// Spawn the server and keep a handle so we can await it on shutdown.
		let handle = tokio::spawn(listener::serve(listener, router, self.connection_limits, rx));

		self.exit_signal = Some(tx);
		self.join = Some(handle);

		Ok(())
	}

	/// Trigger graceful shutdown and wait for the server task to finish: no new
	/// connections, and up to 5 seconds for the requests in flight.
	///
	/// A request that is still running after that is not waited for any
	/// longer, and not cut off either: it finishes in the background, if the
	/// process lives that long. `versatiles serve` exits once this returns,
	/// which ends it; a host that keeps running lets it complete.
	///
	/// Idempotent: if the server is not running, this returns immediately.
	pub async fn stop(&mut self) {
		// If not running, do nothing (idempotent).
		if self.exit_signal.is_none() && self.join.is_none() {
			return;
		}

		log::info!("stopping server");

		// Signal graceful shutdown.
		if let Some(tx) = self.exit_signal.take() {
			let _ = tx.send(());
		}

		// Await the server task to finish, but don't hang forever.
		if let Some(handle) = self.join.take() {
			match tokio::time::timeout(self.shutdown_timeout, handle).await {
				Ok(join_result) => {
					if let Err(join_err) = join_result {
						log::warn!("server task join error: {join_err}");
					}
				}
				Err(_) => {
					log::warn!(
						"requests still open after {:?}; no longer waiting for them",
						self.shutdown_timeout
					);
				}
			}
		}
	}

	/// Get the port the server is listening on (or will listen on).
	///
	/// If the server was started with port 0, this returns the actual ephemeral port
	/// assigned after binding.
	#[must_use]
	pub fn port(&self) -> u16 {
		self.port
	}

	/// Helper: delegate to `routes::add_tile_sources_to_app` to attach tile endpoints.
	fn add_tile_sources_to_app(&self, app: Router) -> Router {
		routes::add_tile_sources_to_app(
			app,
			Arc::clone(&self.tile_sources),
			self.minimal_recompression,
			Arc::clone(&self.cache_control),
		)
	}

	/// Helper: delegate to `routes::add_static_sources_to_app` to attach static endpoints.
	fn add_static_sources_to_app(&self, app: Router) -> Router {
		routes::add_static_sources_to_app(app, Arc::clone(&self.static_sources), self.minimal_recompression)
	}

	/// Helper: delegate to `routes::add_api_to_app` to attach small JSON API endpoints.
	#[context("adding API routes to app")]
	async fn add_api_to_app(&self, app: Router) -> Result<Router> {
		routes::add_api_to_app(app, Arc::clone(&self.tile_sources)).await
	}

	/// Create a `ReloadHandle` that reloads the config file at `config_path`.
	///
	/// Only right for a server built from that file alone. One that was started
	/// with more than the file says needs [`TileServer::reload_handle_with`], or
	/// a reload drops what the file does not name.
	#[must_use]
	pub fn reload_handle(&self, config_path: std::path::PathBuf) -> ReloadHandle {
		self.reload_handle_with(move || Config::from_path(&config_path))
	}

	/// Create a `ReloadHandle` that asks `load_config` for the config on every reload.
	///
	/// `load_config` has to assemble the config the way it was assembled for
	/// [`TileServer::from_config`], so that a reload applies the same additions
	/// and overrides as the start did.
	///
	/// A reload knows the sources of the config only. Static sources added
	/// with [`TileServer::add_static_source`] are dropped by the first reload
	/// that changes the list, and a tile source added with
	/// [`TileServer::add_tile_source`] is replaced by one the config names the
	/// same. Use one or the other. Two reloads must not run at the same time.
	#[must_use]
	pub fn reload_handle_with(&self, load_config: impl Fn() -> Result<Config> + Send + Sync + 'static) -> ReloadHandle {
		ReloadHandle {
			load_config: Box::new(load_config),
			tile_sources: Arc::clone(&self.tile_sources),
			static_sources: Arc::clone(&self.static_sources),
			current_tile_configs: Arc::clone(&self.current_tile_configs),
			mounted_static: Arc::clone(&self.mounted_static),
			styles: self.styles.clone(),
			runtime: self.runtime.clone(),
		}
	}

	/// Every served URL prefix paired with a description of what it serves,
	/// for the startup banner and the API's source listing.
	#[must_use]
	pub fn url_mapping(&self) -> Vec<(super::Url, String)> {
		let mut result = Vec::new();
		for entry in self.tile_sources.iter() {
			let (key, tile_source) = entry.pair();
			let description = if *key == tile_source.id {
				tile_source.source_description()
			} else {
				format!("alias of tile source '{}'", tile_source.id)
			};
			result.push((sources::ServerTileSource::prefix_for(key), description));
		}
		result
	}
}

/// Integration tests for server lifecycle, routing, and content negotiation.
/// These spin up a real TCP listener on localhost ports (see port numbers in cases).
#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use axum::http::{HeaderMap, HeaderValue, header};
	use regex::Regex;
	use reqwest::Client;
	use rstest::rstest;
	use versatiles_container::{MockReader, MockReaderProfile as MRP, TileSource, TileSourceMetadata, Traversal};
	use versatiles_core::{TileCompression as TC, TileFormat as TF, TilePyramid};

	use super::*;

	const IP: &str = "127.0.0.1";

	/// The documented default for the preflight cache is a day; the server
	/// used to fall back to an hour on its own.
	#[tokio::test]
	async fn the_cors_max_age_defaults_to_a_day() -> Result<()> {
		let server = TileServer::from_config(Config::default(), TilesRuntime::default()).await?;
		assert_eq!(server.cors_max_age_seconds, 86_400);
		assert_eq!(TileServer::new_test(IP, 0, true, false).cors_max_age_seconds, 86_400);
		Ok(())
	}

	#[tokio::test]
	async fn server() -> Result<()> {
		// Bind to port 0 — Windows reserves blocks of dynamic ports (Hyper-V,
		// WinNAT, Docker Desktop), so hardcoding e.g. 50001 fails with
		// WSAEACCES (os error 10013) on runners where it lands in an excluded
		// range. Let the OS pick a free port, then read it back via `port()`.
		let mut server = TileServer::new_test(IP, 0, true, false);

		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server.add_tile_source("cheese".to_string(), reader).await?;

		server.start().await?;
		let port = server.port();

		async fn get(port: u16, path: &str) -> String {
			reqwest::get(format!("http://{IP}:{port}/{path}"))
				.await
				.expect("should have made a get request")
				.text()
				.await
				.expect("should have returned text")
		}

		assert_eq!(get(port, "tiles/cheese/brum.json").await, "Not Found");

		let meta = "{\"bounds\":[-180,-85.051129,180,85.051129],\"maxzoom\":6,\"minzoom\":2,\"tile_format\":\"application/vnd.mapbox-vector-tile\",\"tile_schema\":\"other\",\"tile_type\":\"vector\",\"tilejson\":\"3.0.0\",\"tiles\":[\"/tiles/cheese/{z}/{x}/{y}\"],\"type\":\"dummy\"}";
		assert_eq!(get(port, "tiles/cheese/meta.json").await, meta);
		assert_eq!(get(port, "tiles/cheese/tiles.json").await, meta);
		assert_eq!(&get(port, "tiles/cheese/3/4/5").await[0..9], "\u{1a}4\n\u{5}ocean");
		assert_eq!(get(port, "tiles/index.json").await, "[\"cheese\"]");
		assert_eq!(get(port, "status").await, "ready!");

		server.stop().await;

		Ok(())
	}

	/// A request for a tile source's root, with or without the trailing slash,
	/// must be an ordinary "not found".
	///
	/// `/tiles/cheese/` left the path with no segments at all, and the handler
	/// indexed `parts[0]` on the way to its `meta.json` check: "index out of
	/// bounds: the len is 0 but the index is 0", once per request, from any
	/// client that follows a link with a trailing slash. `/tiles/cheese` missed
	/// the prefix instead and produced a 500 with an ERROR line, which let the
	/// same client fill the log.
	#[tokio::test]
	async fn a_source_root_is_not_found_rather_than_a_server_error() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server.add_tile_source("cheese".to_string(), reader).await?;
		server.start().await?;
		let port = server.port();

		for path in ["tiles/cheese/", "tiles/cheese", "tiles/cheese//"] {
			let response = reqwest::get(format!("http://{IP}:{port}/{path}"))
				.await
				.expect("request should complete");
			assert_eq!(
				response.status(),
				StatusCode::NOT_FOUND,
				"{path} should be 404, not a server error"
			);
		}

		// The source itself still works.
		let response = reqwest::get(format!("http://{IP}:{port}/tiles/cheese/meta.json"))
			.await
			.expect("request should complete");
		assert_eq!(response.status(), StatusCode::OK);

		server.stop().await;

		Ok(())
	}

	/// #280: coordinates that cannot exist are a mistake in the request. They
	/// used to be answered with a 500 and a WARN line each.
	#[tokio::test]
	async fn invalid_tile_coordinates_are_not_found_rather_than_a_server_error() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server.add_tile_source("cheese".to_string(), reader).await?;
		server.start().await?;
		let port = server.port();

		for path in [
			"99/0/0",
			"3/99/0",
			"3/0/99",
			"a/b/c",
			"3/-1/0",
			"3/1/x",
			// Not the shape of a tile path, though a coordinate can be read out
			// of each of them.
			"3/1/2garbage",
			"3/1/2.",
			"3/1/2/",
			"3/1/2/extra",
			// A second spelling of a tile that exists.
			"03/1/2",
			"3/01/2",
			"3/1/02",
			"3/1/02.pbf",
			// The metadata has one address each, and nothing below it.
			"meta.json/",
			"tiles.json/x",
			"meta.json/3/1",
		] {
			let response = reqwest::get(format!("http://{IP}:{port}/tiles/cheese/{path}"))
				.await
				.expect("request should complete");
			assert_eq!(
				response.status(),
				StatusCode::NOT_FOUND,
				"{path} should be 404, not a server error"
			);
		}

		// Zero itself is a number without a leading zero.
		for path in ["3/1/2", "3/0/0", "2/0/1.pbf"] {
			let response = reqwest::get(format!("http://{IP}:{port}/tiles/cheese/{path}"))
				.await
				.expect("request should complete");
			// 200, or 204 where the mock has no data: not a refused path.
			assert!(response.status().is_success(), "{path} should be served");
		}

		server.stop().await;

		Ok(())
	}

	/// #281: a vector tile without data is an empty tile, a raster tile
	/// without data is a missing one — MapLibre replaces a raster 404 by the
	/// tile from a lower zoom level and draws a 204 transparent.
	///
	/// The mock holds zoom 2 to 6, and at zoom 2 only x 0 to 2.
	#[rstest]
	#[case(MRP::Pbf, StatusCode::NO_CONTENT)]
	#[case(MRP::Png, StatusCode::NOT_FOUND)]
	#[tokio::test]
	async fn a_tile_without_data_is_answered_by_tile_type(
		#[case] profile: MRP,
		#[case] expected: StatusCode,
	) -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(profile)?.into_shared();
		server.add_tile_source("cheese".to_string(), reader).await?;
		server.start().await?;
		let port = server.port();
		let get = async |coord: &str| {
			reqwest::get(format!("http://{IP}:{port}/tiles/cheese/{coord}"))
				.await
				.expect("request should complete")
		};

		assert_eq!(get("2/0/1").await.status(), StatusCode::OK);

		let response = get("2/3/0").await;
		assert_eq!(response.status(), expected, "inside the zoom range, without data");
		let cache_control = response.headers().get("cache-control").cloned();
		if expected == StatusCode::NO_CONTENT {
			// Cached like a tile, because it is one.
			assert_eq!(cache_control.unwrap(), crate::server::handlers::DEFAULT_CACHE_CONTROL);
			assert!(response.bytes().await?.is_empty(), "a 204 has no body");
		} else {
			assert_eq!(cache_control, None, "a 404 is not cached like a tile");
		}

		// Outside the zoom range there is nothing to be empty.
		for coord in ["1/0/0", "7/0/0"] {
			assert_eq!(get(coord).await.status(), StatusCode::NOT_FOUND, "{coord}");
		}

		server.stop().await;

		Ok(())
	}

	/// A source that takes its time over every tile, and says when a request
	/// for one has reached it, and with which cancel token.
	#[derive(Debug)]
	struct SlowSource {
		reader: MockReader,
		delay: std::time::Duration,
		arrived: tokio::sync::Notify,
		cancel: std::sync::Mutex<Option<versatiles_core::CancelToken>>,
	}

	impl SlowSource {
		fn new(delay: std::time::Duration) -> Result<Arc<Self>> {
			Ok(Arc::new(Self {
				reader: MockReader::new_mock_profile(MRP::Pbf)?,
				delay,
				arrived: tokio::sync::Notify::new(),
				cancel: std::sync::Mutex::new(None),
			}))
		}
	}

	#[async_trait::async_trait]
	impl TileSource for SlowSource {
		fn source_type(&self) -> Arc<versatiles_container::SourceType> {
			self.reader.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			self.reader.metadata()
		}

		fn tilejson(&self) -> &versatiles_core::TileJSON {
			self.reader.tilejson()
		}

		async fn tile_stream(
			&self,
			bbox: versatiles_core::TileBBox,
		) -> Result<versatiles_core::TileStream<'static, versatiles_container::Tile>> {
			*self.cancel.lock().unwrap() = Some(versatiles_core::CancelToken::current());
			self.arrived.notify_one();
			tokio::time::sleep(self.delay).await;
			self.reader.tile_stream(bbox).await
		}
	}

	/// A client that goes away cancels the work for its tile (#265): the
	/// handler is dropped, and with it the guard that cancels the token. Work
	/// that the drop itself does not reach, on the blocking pool, sees that.
	#[tokio::test]
	async fn a_client_that_goes_away_cancels_its_request() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let slow = SlowSource::new(std::time::Duration::from_secs(600))?;
		server.add_tile_source("slow".to_string(), slow.clone()).await?;
		server.start().await?;
		let port = server.port();

		let request = tokio::spawn(reqwest::get(format!("http://{IP}:{port}/tiles/slow/3/1/2")));
		slow.arrived.notified().await;
		let cancel = slow
			.cancel
			.lock()
			.unwrap()
			.clone()
			.expect("the request reached the source");
		assert!(!cancel.is_cancelled(), "nobody has given up yet");

		request.abort();
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		while !cancel.is_cancelled() {
			assert!(std::time::Instant::now() < deadline, "the token was not cancelled");
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}

		server.stop().await;
		Ok(())
	}

	/// `stop` lets a request that is being answered finish, and returns only
	/// when it has. This is what the server's graceful shutdown rests on, and
	/// what the Node bindings call directly.
	#[tokio::test]
	async fn stop_waits_for_a_request_that_is_in_flight() -> Result<()> {
		let delay = std::time::Duration::from_millis(300);
		let mut server = TileServer::new_test(IP, 0, true, false);
		let slow = SlowSource::new(delay)?;
		server.add_tile_source("slow".to_string(), slow.clone()).await?;
		server.start().await?;
		let port = server.port();

		// Waiting for the request to arrive, not for some time to pass: a slow
		// machine takes longer to send it than any fixed pause allows for.
		let request = tokio::spawn(reqwest::get(format!("http://{IP}:{port}/tiles/slow/3/1/2")));
		slow.arrived.notified().await;
		let arrived = std::time::Instant::now();
		assert!(!request.is_finished(), "the request should still be running");

		server.stop().await;
		assert!(
			arrived.elapsed() >= delay,
			"stop returned before the request was answered"
		);

		let response = request.await?.expect("the request should be answered, not cut off");
		assert_eq!(response.status(), StatusCode::OK);

		// And nothing new is accepted afterwards.
		assert!(
			reqwest::get(format!("http://{IP}:{port}/tiles/slow/3/1/2"))
				.await
				.is_err()
		);
		Ok(())
	}

	/// Past the limit, `stop` returns without the request. The request is not
	/// cut off by that: it is answered in the background, as long as the
	/// process is there. (The limit is 5 seconds; shortened here.)
	#[tokio::test]
	async fn stop_gives_up_waiting_at_the_limit_and_the_request_still_finishes() -> Result<()> {
		let delay = std::time::Duration::from_millis(600);
		let limit = std::time::Duration::from_millis(150);
		let mut server = TileServer::new_test(IP, 0, true, false);
		server.shutdown_timeout = limit;
		let slow = SlowSource::new(delay)?;
		server.add_tile_source("slow".to_string(), slow.clone()).await?;
		server.start().await?;
		let port = server.port();

		let request = tokio::spawn(reqwest::get(format!("http://{IP}:{port}/tiles/slow/3/1/2")));
		slow.arrived.notified().await;
		let arrived = std::time::Instant::now();

		server.stop().await;
		let stopped_after = arrived.elapsed();
		assert!(stopped_after >= limit, "stop did not wait: {stopped_after:?}");
		assert!(stopped_after < delay, "stop waited for the request: {stopped_after:?}");
		assert!(!request.is_finished(), "the request should still be running");

		// Nothing new is accepted, though the old request is still on its way.
		assert!(
			reqwest::get(format!("http://{IP}:{port}/tiles/slow/3/1/2"))
				.await
				.is_err()
		);

		let response = request.await?.expect("the request should still be answered");
		assert_eq!(response.status(), StatusCode::OK);
		assert!(arrived.elapsed() >= delay);
		Ok(())
	}

	/// The 503 of a request that took too long is made outside the handlers.
	/// It used to leave without the headers every other response carries:
	/// no `nosniff`, none of the configured extra headers, and no CORS header,
	/// so a browser reported a CORS failure instead of the 503. (The limit is
	/// 15 seconds; shortened here.)
	#[tokio::test]
	async fn a_request_that_takes_too_long_is_a_503_with_the_headers_of_every_response() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		server.request_timeout = std::time::Duration::from_millis(100);
		server.extra_response_headers = vec![(
			HeaderName::from_static("x-robots-tag"),
			HeaderValue::from_static("noindex"),
		)];
		let slow = SlowSource::new(std::time::Duration::from_secs(2))?;
		server.add_tile_source("slow".to_string(), slow).await?;
		server.start().await?;
		let port = server.port();

		let response = reqwest::Client::new()
			.get(format!("http://{IP}:{port}/tiles/slow/3/1/2"))
			.header("Origin", "https://example.org")
			.send()
			.await?;
		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
		assert_eq!(header("retry-after"), Some("2"));
		assert_eq!(header("x-content-type-options"), Some("nosniff"));
		assert_eq!(header("x-robots-tag"), Some("noindex"));
		assert_eq!(header("access-control-allow-origin"), Some("*"));
		assert_eq!(header("cache-control"), None, "a 503 is not cached like a tile");

		server.stop().await;
		Ok(())
	}

	/// A source that announces tiles and fails to deliver any of them: a
	/// remote file that stopped answering, or a damaged one.
	#[derive(Debug)]
	struct BrokenSource(MockReader);

	#[async_trait::async_trait]
	impl TileSource for BrokenSource {
		fn source_type(&self) -> Arc<versatiles_container::SourceType> {
			self.0.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			self.0.metadata()
		}

		fn tilejson(&self) -> &versatiles_core::TileJSON {
			self.0.tilejson()
		}

		async fn tile_stream(
			&self,
			_bbox: versatiles_core::TileBBox,
		) -> Result<versatiles_core::TileStream<'static, versatiles_container::Tile>> {
			anyhow::bail!("the disk is on fire")
		}
	}

	/// A tile that cannot be read is a fault of the server. Answered with a
	/// 404, it looked like a place without a tile to the client, and a proxy
	/// kept that answer.
	#[tokio::test]
	async fn a_tile_that_cannot_be_read_is_a_server_error() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let broken = BrokenSource(MockReader::new_mock_profile(MRP::Pbf)?);
		server.add_tile_source("broken".to_string(), Arc::new(broken)).await?;
		let healthy = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server.add_tile_source("healthy".to_string(), healthy).await?;
		server.start().await?;
		let port = server.port();
		let get = async |path: &str| {
			reqwest::get(format!("http://{IP}:{port}/tiles/{path}"))
				.await
				.expect("request should complete")
		};

		let response = get("broken/3/1/2").await;
		assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
		assert_eq!(
			response.headers().get("cache-control"),
			None,
			"an error is not to be kept"
		);
		// The reason is for the log, not for whoever asked.
		assert_eq!(response.text().await?, "Internal Server Error");

		// What does not need the tiles still works, and so does everything else.
		assert_eq!(get("broken/tiles.json").await.status(), StatusCode::OK);
		assert_eq!(get("broken/99/0/0").await.status(), StatusCode::NOT_FOUND);
		assert_eq!(get("healthy/3/1/2").await.status(), StatusCode::OK);

		server.stop().await;

		Ok(())
	}

	#[tokio::test]
	#[should_panic(expected = "already exists")]
	async fn same_prefix_twice() {
		let mut server = TileServer::new_test(IP, 0, true, false);

		let reader = MockReader::new_mock_profile(MRP::Png).unwrap().into_shared();
		server.add_tile_source("cheese".to_string(), reader).await.unwrap();

		let reader = MockReader::new_mock_profile(MRP::Pbf).unwrap().into_shared();
		server.add_tile_source("cheese".to_string(), reader).await.unwrap();
	}

	#[tokio::test]
	async fn tile_server_new() {
		let mut server = TileServer::new_test(IP, 0, true, false);
		assert_eq!(server.ip, IP);
		assert_eq!(server.tile_sources.len(), 0);
		assert_eq!(server.static_sources.load().len(), 0);
		assert!(server.exit_signal.is_none());
		server.start().await.unwrap();
		server.stop().await; // No assertion here as it's void
	}

	#[tokio::test]
	async fn tile_server_add_tile_source() {
		let mut server = TileServer::new_test(IP, 0, true, false);
		assert_eq!(server.ip, IP);

		let reader = MockReader::new_mock_profile(MRP::Pbf).unwrap().into_shared();
		server.add_tile_source("cheese".to_string(), reader).await.unwrap();

		assert_eq!(server.tile_sources.len(), 1);
		assert!(server.tile_sources.contains_key("cheese"));
		assert_eq!(server.tile_sources.get("cheese").unwrap().prefix.str, "/tiles/cheese/");
	}

	#[tokio::test]
	async fn tile_server_iter_url_mapping() {
		let mut server = TileServer::new_test(IP, 0, true, false);
		assert_eq!(server.ip, IP);

		let reader = MockReader::new_mock_profile(MRP::Pbf).unwrap().into_shared();
		server.add_tile_source("cheese".to_string(), reader).await.unwrap();

		assert_eq!(
			server.url_mapping(),
			vec![(
				crate::server::Url::from("/tiles/cheese/"),
				"container 'dummy' ('dummy')".to_string()
			)]
		);
	}

	fn aliases(names: &[&str]) -> Vec<String> {
		names.iter().map(ToString::to_string).collect()
	}

	/// An alias serves the same tiles under an old name, and its TileJSON
	/// points to the new one, so clients that load it move over (#311).
	#[tokio::test]
	async fn an_alias_serves_the_tiles_and_points_to_the_new_name() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server
			.add_tile_source_with_aliases("osm-vector".to_string(), &aliases(&["osm", "old/osm"]), reader)
			.await?;
		server.start().await?;
		let port = server.port();

		let get = async |path: &str| -> Result<(u16, String)> {
			let response = reqwest::get(format!("http://{IP}:{port}/{path}")).await?;
			Ok((response.status().as_u16(), response.text().await?))
		};

		let (_, tile) = get("tiles/osm-vector/3/4/5").await?;
		for name in ["osm", "old/osm"] {
			assert_eq!(
				get(&format!("tiles/{name}/3/4/5")).await?,
				(200, tile.clone()),
				"{name}"
			);
			let (status, tilejson) = get(&format!("tiles/{name}/tiles.json")).await?;
			assert_eq!(status, 200, "{name}");
			assert!(
				tilejson.contains(r#""tiles":["/tiles/osm-vector/{z}/{x}/{y}"]"#),
				"{name}: {tilejson}"
			);
		}
		assert_eq!(get("tiles/index.json").await?, (200, r#"["osm-vector"]"#.to_string()));

		server.stop().await;
		Ok(())
	}

	#[rstest]
	#[case::alias_is_a_name("osm", &[], "x", &["osm"], "cannot add alias 'osm' of tile source 'x': 'osm' already exists as tile source 'osm'")]
	#[case::name_is_an_alias("osm", &["old"], "old", &[], "cannot add tile source 'old': 'old' already exists as alias 'old' of tile source 'osm'")]
	#[case::alias_inside_a_name("osm", &[], "x", &["osm/extra"], "URL prefix collision: new alias 'osm/extra' of tile source 'x'")]
	#[case::name_inside_an_alias("osm", &["old"], "old/extra", &[], "conflicts with existing alias 'old' of tile source 'osm'")]
	#[case::own_name("osm", &[], "x", &["x"], "tile source 'x' lists its own name as an alias")]
	#[case::twice("osm", &[], "x", &["y", "y"], "tile source 'x' lists the alias 'y' twice")]
	#[case::empty("osm", &[], "x", &[""], "tile source 'x' has an empty alias")]
	#[tokio::test]
	async fn an_alias_that_collides_is_refused_and_nothing_is_added(
		#[case] first: &str,
		#[case] first_aliases: &[&str],
		#[case] second: &str,
		#[case] second_aliases: &[&str],
		#[case] message: &str,
	) -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server
			.add_tile_source_with_aliases(first.to_string(), &aliases(first_aliases), reader)
			.await?;
		let before = server.tile_sources.len();

		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		let error = server
			.add_tile_source_with_aliases(second.to_string(), &aliases(second_aliases), reader)
			.await
			.expect_err("the names collide");
		assert!(format!("{error:#}").contains(message), "{error:#}");
		assert_eq!(server.tile_sources.len(), before);
		Ok(())
	}

	/// Removing a source removes its aliases, and removing by an alias does
	/// nothing, which would leave the source half served.
	#[tokio::test]
	async fn a_source_is_removed_with_its_aliases() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server
			.add_tile_source_with_aliases("osm-vector".to_string(), &aliases(&["osm"]), reader)
			.await?;
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server.add_tile_source("other".to_string(), reader).await?;

		assert!(!server.remove_tile_source("osm")?);
		assert_eq!(server.tile_sources.len(), 3);
		assert!(server.remove_tile_source("osm-vector")?);
		let keys: Vec<String> = server.tile_sources.iter().map(|entry| entry.key().clone()).collect();
		assert_eq!(keys, ["other"]);
		Ok(())
	}

	#[tokio::test]
	async fn the_url_mapping_shows_an_alias_as_one() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		let reader = MockReader::new_mock_profile(MRP::Pbf)?.into_shared();
		server
			.add_tile_source_with_aliases("osm-vector".to_string(), &aliases(&["osm"]), reader)
			.await?;

		let mut mapping = server.url_mapping();
		mapping.sort_by(|a, b| a.0.str.cmp(&b.0.str));
		assert_eq!(
			mapping,
			vec![
				(
					crate::server::Url::from("/tiles/osm-vector/"),
					"container 'dummy' ('dummy')".to_string()
				),
				(
					crate::server::Url::from("/tiles/osm/"),
					"alias of tile source 'osm-vector'".to_string()
				),
			]
		);
		Ok(())
	}

	#[rstest]
	#[case(TF::MVT, TC::Gzip, "br", "br", "application/vnd.mapbox-vector-tile")]
	#[case(TF::MVT, TC::Gzip, "gzip", "gzip", "application/vnd.mapbox-vector-tile")]
	#[case(TF::MVT, TC::Brotli, "br", "br", "application/vnd.mapbox-vector-tile")]
	#[case(TF::MVT, TC::Brotli, "gzip", "gzip", "application/vnd.mapbox-vector-tile")]
	#[case(TF::MVT, TC::Uncompressed, "", "", "application/vnd.mapbox-vector-tile")]
	#[case(TF::PNG, TC::Gzip, "br", "", "image/png")]
	#[case(TF::WEBP, TC::Brotli, "gzip", "", "image/webp")]
	#[tokio::test]
	async fn serve_tile_variants(
		#[case] format: TF,
		#[case] compression: TC,
		#[case] accept_encoding: &str,
		#[case] expect_content_encoding: &str,
		#[case] expect_mime_contains: &str,
	) {
		async fn fetch_raw(url: &str, accept_encoding: &str) -> reqwest::Response {
			let client = Client::builder()
				.gzip(false)
				.brotli(false)
				.deflate(false)
				.build()
				.unwrap();
			let mut headers = HeaderMap::new();
			if !accept_encoding.is_empty() {
				headers.insert("accept-encoding", HeaderValue::from_str(accept_encoding).unwrap());
			}
			client.get(url).headers(headers).send().await.expect("http get")
		}

		let mut server = TileServer::new_test(IP, 0, true, false);

		let parameters = TileSourceMetadata::new(format, compression, Traversal::ANY, None);
		let reader = MockReader::new_mock(TilePyramid::new_full_up_to(8), parameters)
			.unwrap()
			.into_shared();
		server.add_tile_source("cheese".to_string(), reader).await.unwrap();
		server.start().await.unwrap();

		let url = format!("http://{IP}:{}/tiles/cheese/3/3/3", server.port);
		let resp = fetch_raw(&url, accept_encoding).await;
		assert_eq!(resp.status(), 200);

		let headers = resp.headers();
		let ct = headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap();
		assert_eq!(
			ct, expect_mime_contains,
			"unexpected content-type '{ct}', expected to be '{expect_mime_contains}'"
		);

		let content_encoding = headers
			.get(header::CONTENT_ENCODING)
			.map_or("", |v| v.to_str().unwrap());
		assert_eq!(
			content_encoding, expect_content_encoding,
			"unexpected content-encoding '{content_encoding}', expected to be '{expect_content_encoding}'"
		);

		let bytes = resp.bytes().await.expect("bytes");
		assert!(!bytes.is_empty(), "empty body");

		server.stop().await;
	}

	#[tokio::test]
	async fn static_sources_serve_files() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false); // use ephemeral port to avoid Windows ACL/ephemeral conflicts

		// Mount the provided test archive at root.
		let static_path = Path::new("../testdata/static.tar.br");
		server
			.add_static_source(static_path, "/")
			.await
			.expect("add static source");
		server.start().await.expect("start server");
		let port = server.port;

		let client = Arc::new(Client::builder().build().unwrap());

		let test_request = |url: &str, expected_status: u16, expected_content_type: &str, expected_body: &str| {
			let client = client.clone();
			let url = format!("http://{IP}:{port}{url}");
			let expected_content_type = format!("{expected_content_type}; charset=utf-8");
			let expected_body = expected_body.to_string();
			async move {
				let response = client.get(&url).send().await.unwrap();
				assert_eq!(
					response.status().as_u16(),
					expected_status,
					"Wrong status for URL: {url}"
				);

				let content_type = response
					.headers()
					.get(header::CONTENT_TYPE)
					.unwrap()
					.to_str()
					.unwrap()
					.to_string();
				assert_eq!(content_type, expected_content_type, "Wrong content-type for URL: {url}");

				let body = response.text().await.unwrap();
				let body = Regex::new(r"\s+").unwrap().replace_all(&body, " ").trim().to_string();
				let body = body[0..9].to_string();
				assert_eq!(body, expected_body, "Wrong body start for URL: {url}");
			}
		};

		test_request("", 200, "text/html", "<html> <h").await;
		test_request("/", 200, "text/html", "<html> <h").await;
		test_request("/index.html", 200, "text/html", "<html> <h").await;
		test_request("/style.css", 200, "text/css", "body { ma").await;
		test_request("/missing.txt", 404, "text/plain", "Not Found").await;

		server.stop().await;
		Ok(())
	}

	/// Static files keep their own `Cache-Control`: `no-cache` unless their
	/// `static` entry says otherwise, whatever `server.cache_control` says
	/// (versatiles-org/versatiles-frontend#96).
	#[tokio::test]
	async fn static_sources_send_their_own_cache_control() -> Result<()> {
		let mut config = Config::from_string(
			r#"
server:
  cache_control: "public, max-age=3600"
static:
  - src: ../testdata/static.tar.gz
  - src: ../testdata/static.tar.gz
    prefix: /long/
    cache_control: "public, max-age=60"
"#,
		)?;
		config.server.ip = Some(IP.to_string());
		config.server.port = Some(0);
		let mut server = TileServer::from_config(config, crate::runtime::create_test_runtime()).await?;
		server.start().await?;

		let header = |path: &str| {
			let url = format!("http://{IP}:{}{path}", server.port);
			async move {
				let response = reqwest::get(&url).await.unwrap();
				assert_eq!(response.status(), 200, "{url}");
				response.headers()[header::CACHE_CONTROL].to_str().unwrap().to_string()
			}
		};
		assert_eq!(header("/index.html").await, "no-cache");
		assert_eq!(header("/long/index.html").await, "public, max-age=60");

		server.stop().await;
		Ok(())
	}

	/// Files an `immutable` pattern matches get a year, on a 200 and on a 304;
	/// the others keep the source's `cache_control` (#337).
	#[tokio::test]
	async fn immutable_static_files_are_cached_for_a_year() -> Result<()> {
		use crate::config::IMMUTABLE_CACHE_CONTROL;
		let mut config = Config::from_string(
			r#"
static:
  - src: ../testdata/static.tar.gz
    prefix: /map/
    immutable: ["*.css"]
"#,
		)?;
		config.server.ip = Some(IP.to_string());
		config.server.port = Some(0);
		let mut server = TileServer::from_config(config, crate::runtime::create_test_runtime()).await?;
		server.start().await?;
		let client = Client::new();
		let url = |path: &str| format!("http://{IP}:{}{path}", server.port);

		let css = client.get(url("/map/style.css")).send().await?;
		assert_eq!(css.status(), 200);
		assert_eq!(css.headers()[header::CACHE_CONTROL], IMMUTABLE_CACHE_CONTROL);
		let etag = css.headers()[header::ETAG].clone();

		let revalidated = client
			.get(url("/map/style.css"))
			.header(header::IF_NONE_MATCH, etag)
			.send()
			.await?;
		assert_eq!(revalidated.status(), 304);
		assert_eq!(revalidated.headers()[header::CACHE_CONTROL], IMMUTABLE_CACHE_CONTROL);

		let html = client.get(url("/map/index.html")).send().await?;
		assert_eq!(html.headers()[header::CACHE_CONTROL], "no-cache");

		server.stop().await;
		Ok(())
	}

	#[tokio::test]
	async fn an_invalid_static_cache_control_is_refused_at_startup() -> Result<()> {
		let mut config = Config::default();
		config.static_sources.push(StaticSourceConfig {
			src: DataLocation::from(Path::new("../testdata/static.tar.gz")),
			prefix: None,
			cache_control: Some("no-cache\r\n".to_string()),
			immutable: Vec::new(),
		});
		let error = TileServer::from_config(config, crate::runtime::create_test_runtime())
			.await
			.err()
			.expect("a header value with a line break is refused");
		assert!(
			format!("{error:#}").contains("invalid cache_control value"),
			"{error:#}"
		);
		Ok(())
	}

	#[tokio::test]
	async fn extra_response_headers_are_applied() -> Result<()> {
		// Use ephemeral port to avoid conflicts on CI/Windows.
		let mut server = TileServer::new_test(IP, 0, true, false);

		// Inject extra headers directly for the test.
		server.extra_response_headers = vec![(HeaderName::from_static("x-test-header"), HeaderValue::from_static("ok"))];

		server.start().await?;
		let port = server.port;

		let url = format!("http://{IP}:{port}/status");
		let resp = reqwest::get(&url).await.unwrap();
		assert_eq!(resp.status(), 200);
		let headers = resp.headers();

		assert_eq!(
			headers.get("x-test-header").and_then(|v| v.to_str().ok()),
			Some("ok"),
			"expected custom header to be present on /status"
		);

		server.stop().await;
		Ok(())
	}

	/// Static content is where sniffing bites: an unknown extension is served as
	/// `application/octet-stream`, and a browser left to guess may decide it is
	/// HTML and run it against this origin.
	#[tokio::test]
	async fn every_response_says_nosniff() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		server
			.add_static_source_from_location(&DataLocation::from(Path::new("../testdata/static.tar.gz")), "/")
			.await?;
		server.start().await?;
		let port = server.port;

		for path in ["/status", "/index.html", "/does-not-exist"] {
			let resp = reqwest::get(format!("http://{IP}:{port}{path}")).await.unwrap();
			assert_eq!(
				resp
					.headers()
					.get("x-content-type-options")
					.and_then(|v| v.to_str().ok()),
				Some("nosniff"),
				"{path} (status {}) was served without nosniff",
				resp.status()
			);
		}

		server.stop().await;
		Ok(())
	}

	/// The default is a default, not a policy: an operator who sets the header
	/// themselves gets what they asked for.
	#[tokio::test]
	async fn a_configured_value_overrides_the_default_nosniff() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);
		server.extra_response_headers = vec![(
			HeaderName::from_static("x-content-type-options"),
			HeaderValue::from_static("nosniff, nosniff"),
		)];

		server.start().await?;
		let port = server.port;

		let resp = reqwest::get(format!("http://{IP}:{port}/status")).await.unwrap();
		assert_eq!(
			resp
				.headers()
				.get("x-content-type-options")
				.and_then(|v| v.to_str().ok()),
			Some("nosniff, nosniff")
		);

		server.stop().await;
		Ok(())
	}

	#[tokio::test]
	async fn extra_response_headers_multiple_and_values() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);

		server.extra_response_headers = vec![
			(HeaderName::from_static("x-foo"), HeaderValue::from_static("alpha")),
			(HeaderName::from_static("x-bar"), HeaderValue::from_static("beta")),
		];

		server.start().await?;
		let port = server.port;

		let client = Client::builder().build().unwrap();
		let url = format!("http://{IP}:{port}/status");
		let resp = client.get(&url).send().await.unwrap();
		assert_eq!(resp.status(), 200);
		let headers = resp.headers();

		assert_eq!(headers.get("x-foo").and_then(|v| v.to_str().ok()), Some("alpha"));
		assert_eq!(headers.get("x-bar").and_then(|v| v.to_str().ok()), Some("beta"));

		server.stop().await;
		Ok(())
	}

	#[tokio::test]
	async fn remove_static_source_returns_true_when_found() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);

		let static_path = Path::new("../testdata/static.tar.br");
		server.add_static_source(static_path, "/static").await?;

		assert_eq!(server.static_sources.load().len(), 1);

		let removed = server.remove_static_source("/static")?;

		assert!(removed, "should return true when source is removed");
		assert_eq!(server.static_sources.load().len(), 0);
		Ok(())
	}

	#[tokio::test]
	async fn remove_static_source_returns_false_when_not_found() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);

		let removed = server.remove_static_source("/nonexistent")?;

		assert!(!removed, "should return false when source not found");
		Ok(())
	}

	#[tokio::test]
	async fn remove_static_source_with_existing_sources() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);

		let static_path = Path::new("../testdata/static.tar.br");
		server.add_static_source(static_path, "/first").await?;
		server.add_static_source(static_path, "/second").await?;

		assert_eq!(server.static_sources.load().len(), 2);

		// Remove only the first one
		let removed = server.remove_static_source("/first")?;

		assert!(removed);
		assert_eq!(server.static_sources.load().len(), 1);

		// Verify the second one still exists
		let sources = server.static_sources.load();
		assert_eq!(sources[0].prefix().str, "/second/");
		Ok(())
	}

	#[tokio::test]
	async fn remove_static_source_serves_404_after_removal() -> Result<()> {
		let mut server = TileServer::new_test(IP, 0, true, false);

		let static_path = Path::new("../testdata/static.tar.br");
		server.add_static_source(static_path, "/static").await?;
		server.start().await?;
		let port = server.port;

		let client = Client::builder().build().unwrap();

		// Verify source is accessible before removal
		let resp = client.get(format!("http://{IP}:{port}/static/")).send().await?;
		assert_eq!(resp.status().as_u16(), 200);

		// Remove the source
		let removed = server.remove_static_source("/static")?;
		assert!(removed);

		// Verify source is no longer accessible
		let resp = client.get(format!("http://{IP}:{port}/static/")).send().await?;
		assert_eq!(resp.status().as_u16(), 404);

		server.stop().await;
		Ok(())
	}
}
