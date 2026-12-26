use std::{fmt::Debug, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use versatiles_container::{DataSource, SharedTileSource, SourceInputs, TileSource, TilesRuntime};
use versatiles_core::{Blob, CancelToken, TileCompression, TileCoord, TileType};
use versatiles_derive::context;

use super::{super::utils::Url, SourceResponse, TileResponse};

// TileSource struct definition
#[derive(Clone)]
pub struct ServerTileSource {
	pub prefix: Url,
	pub id: String,
	reader: SharedTileSource, // NO MORE MUTEX! 🚀
	pub tile_mime: String,
	pub compression: TileCompression,
	tile_type: TileType,
	/// The files it was opened from. `None` for a source that was handed over
	/// open, which the server cannot open again.
	inputs: Option<Arc<SourceInputs>>,
}

impl ServerTileSource {
	/// The URL prefix a source named `id` is served under.
	pub fn prefix_for(id: &str) -> Url {
		Url::new(format!("/tiles/{id}/")).to_dir()
	}

	/// Whether sources served under the names `a` and `b` would get in each
	/// other's way: the same name, or one's URLs inside the other's.
	pub fn names_collide(a: &str, b: &str) -> bool {
		let (a, b) = (Self::prefix_for(a), Self::prefix_for(b));
		a.starts_with(&b) || b.starts_with(&a)
	}

	/// Every name a source called `name` is served under: `name`, then its
	/// `aliases`.
	///
	/// # Errors
	/// Returns an error if an alias is empty, or if two of the names would get
	/// in each other's way.
	pub fn served_names(name: &str, aliases: &[String]) -> Result<Vec<String>> {
		let mut names: Vec<String> = vec![name.to_owned()];
		for alias in aliases {
			ensure!(!alias.trim().is_empty(), "tile source '{name}' has an empty alias");
			if alias == name {
				bail!("tile source '{name}' lists its own name as an alias");
			}
			if names.contains(alias) {
				bail!("tile source '{name}' lists the alias '{alias}' twice");
			}
			if let Some(other) = names.iter().find(|other| Self::names_collide(alias, other)) {
				bail!(
					"URL prefix collision: alias '{alias}' ({}) of tile source '{name}' conflicts with its name or alias '{other}' ({})",
					Self::prefix_for(alias),
					Self::prefix_for(other)
				);
			}
			names.push(alias.clone());
		}
		Ok(names)
	}

	/// How `key`, one of the names of the source called `name`, is named in
	/// messages: as the source, or as an alias of it.
	pub fn describe(key: &str, name: &str) -> String {
		if key == name {
			format!("tile source '{key}'")
		} else {
			format!("alias '{key}' of tile source '{name}'")
		}
	}

	// Constructor function for creating a TileSource instance
	#[context("creating tile source: id='{id}'")]
	pub fn from(reader: SharedTileSource, id: &str) -> Result<ServerTileSource> {
		let metadata = reader.metadata();
		let tile_mime = metadata.tile_format().as_mime_str().to_string();
		let tile_type = metadata.tile_format().to_type();
		let compression = *metadata.tile_compression();

		Ok(ServerTileSource {
			prefix: Self::prefix_for(id),
			id: id.to_owned(),
			reader,
			tile_mime,
			compression,
			tile_type,
			inputs: None,
		})
	}

	/// Opens `src` to be served under `id`, and keeps track of its files.
	pub async fn open(src: DataSource, id: &str, runtime: &TilesRuntime) -> Result<ServerTileSource> {
		let (runtime, inputs) = runtime.with_inputs();
		let reader = runtime.reader(src).await.context("opening the source")?;
		Ok(ServerTileSource {
			inputs: Some(inputs),
			..Self::from(reader, id)?
		})
	}

	/// Which of its files were replaced since it was opened, for the log.
	pub async fn changed_inputs(&self, runtime: &TilesRuntime) -> Vec<String> {
		match &self.inputs {
			Some(inputs) => inputs.changes(runtime).await,
			None => Vec::new(),
		}
	}

	/// A human-readable description of where these tiles come from, e.g.
	/// `container 'mbtiles' ('/home/me/berlin.mbtiles')`.
	///
	/// This is [`SourceType`](versatiles_container::SourceType)'s `Display`
	/// form: a diagnostic sentence including the full path, suited to a log
	/// line rather than a label. For a short name — `"mbtiles"` — use
	/// `source_type().name()` instead.
	pub fn source_description(&self) -> String {
		self.reader.source_type().to_string()
	}

	// Retrieve the tile data as an HTTP response.
	//
	// Tiles come back in this source's own compression; the caller negotiates
	// against the client's `Accept-Encoding` afterwards, in `handlers::ok_data`.
	#[context("getting tile data: url={url}")]
	pub async fn get_data(&self, url: &Url) -> Result<TileResponse> {
		// The segments as they arrive here, empty ones included: with those
		// removed, `3/1/2/` would be the same request as `3/1/2`, and
		// `meta.json/` the same as `meta.json`. (Doubled slashes are gone by
		// now; `Url` collapses them.)
		let segments: Vec<&str> = url.str.trim_start_matches('/').split('/').collect();

		if segments.len() >= 3 {
			// Coordinates that cannot exist are a request for a tile this source
			// does not have, not a fault on our side (#280). Answered as "not
			// found", like a zoom level above the source's maximum, and at debug
			// level: a 500 with a WARN line per request let any client fill the
			// log by asking for zoom 99. The same goes for a path that is not
			// the shape of a tile path at all.
			let coord = match parse_tile_coord(&segments) {
				Ok(coord) => coord,
				Err(error) => {
					log::debug!("no tile '{url}' in '{}': {error:#}", self.id);
					return Ok(TileResponse::NotFound);
				}
			};

			log::debug!("get tile, prefix: {}, coord: {}", self.prefix, coord.to_json());

			// A tile that cannot be produced is a fault of the server, and is
			// passed on as one: the handler answers it with a 500 and logs why.
			//
			// It used to be answered as "not found". A client takes that for
			// "there is no tile here" — a map shows an empty tile, or one from a
			// lower zoom level — and a proxy keeps the answer, so a source that
			// hiccuped once left holes behind for as long as a 404 is cached,
			// and neither the user nor any monitoring saw a fault.
			//
			// The client going away drops this future, and with it the guard,
			// which cancels the token: work that outlives the future, such as a
			// GDAL warp on the blocking pool, stops too (#265).
			let cancel = CancelToken::new();
			let _cancel_on_drop = cancel.cancel_on_drop();
			let tile = cancel
				.scope(self.reader.tile(&coord))
				.await
				.with_context(|| format!("could not produce tile {} of '{}'", coord.to_json(), self.id))?;

			return Ok(match tile {
				Some(tile) => TileResponse::Data(SourceResponse {
					blob: tile.into_blob(&self.compression)?,
					compression: self.compression,
					mime: self.tile_mime.clone(),
				}),
				None if self.is_empty_tile(coord.level) => TileResponse::Empty,
				None => TileResponse::NotFound,
			});
		} else if matches!(segments[..], ["meta.json" | "tiles.json"]) {
			// Get metadata
			let tile_json = self.tile_json()?;

			return Ok(TileResponse::Data(SourceResponse {
				blob: tile_json,
				compression: TileCompression::Uncompressed,
				mime: "application/json".to_owned(),
			}));
		}

		// If the request is unknown, return a not found response
		Ok(TileResponse::NotFound)
	}

	/// Whether a tile without data at `level` is an empty tile, to be answered
	/// with `204`, rather than a missing one, answered with `404` (#281).
	///
	/// Only a vector tile, and only inside the zoom range. The type decides
	/// because the clients treat the two differently:
	///
	/// - A vector tile looks the same to a map either way, so the 204 that
	///   most tile servers send costs nothing and keeps the browser console
	///   free of an error line per tile.
	/// - A raster tile does not. MapLibre GL JS draws a 204 as a transparent
	///   tile and replaces a 404 by the tile from a lower zoom level. A raster
	///   source with gaps at its high zoom levels — worldwide imagery to zoom
	///   10, aerial imagery to zoom 18 for some countries — depends on that
	///   fallback, and would turn transparent over the rest of the world.
	fn is_empty_tile(&self, level: u8) -> bool {
		self.tile_type == TileType::Vector && self.covers_level(level)
	}

	/// Whether `level` is inside the zoom range this source announces.
	///
	/// The same range `tile_json` puts into the TileJSON: the tile
	/// pyramid's if one is known, the source's own `minzoom`/`maxzoom`
	/// otherwise. An end that nobody declared does not limit anything.
	fn covers_level(&self, level: u8) -> bool {
		let pyramid = self.reader.metadata().tile_pyramid();
		let tilejson = self.reader.tilejson();
		let level_min = pyramid
			.as_ref()
			.and_then(|p| p.level_min())
			.or_else(|| tilejson.zoom_min());
		let level_max = pyramid
			.as_ref()
			.and_then(|p| p.level_max())
			.or_else(|| tilejson.zoom_max());
		level_min.is_none_or(|min| level >= min) && level_max.is_none_or(|max| level <= max)
	}

	/// The TileJSON as served at `tiles.json`, with a URL relative to the host.
	#[context("building tilejson for tile source id='{}'", self.id)]
	pub fn tile_json(&self) -> Result<Blob> {
		// Direct access - no lock!
		let mut tilejson = self.reader.tilejson().clone();
		self.reader.metadata().update_tilejson(&mut tilejson);

		let tiles_url = self.prefix.join_as_string("{z}/{x}/{y}");
		tilejson.set_list("tiles", vec![tiles_url])?;

		Ok(tilejson.into())
	}
}

/// Reads the tile coordinate from a tile path: exactly `z/x/y`, three numbers,
/// where `y` may carry a file extension (`12/2200/1343.pbf`), which is ignored.
///
/// Anything else is not a tile path. This used to read the first three
/// segments and the leading digits of the third, so `3/1/2garbage`,
/// `3/1/2@2x.png` and `3/1/2/whatever/else` were all the tile `3/1/2` — each a
/// different URL for the same answer, and none of them what its sender meant.
pub(in crate::server) fn parse_tile_coord(segments: &[&str]) -> Result<TileCoord> {
	use anyhow::{Context as _, bail, ensure};

	let [z, x, y] = segments else {
		bail!("a tile path has three segments, z/x/y, not {}", segments.len());
	};

	// Digits only: `parse` alone would take `+3` for a number as well.
	fn number<T: std::str::FromStr>(text: &str, name: &str) -> Result<T> {
		ensure!(
			!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
			"value for {name} is not a number"
		);
		// `012/5/7` would be a second URL for `12/5/7`, and a cache in front
		// would keep both.
		ensure!(
			text == "0" || !text.starts_with('0'),
			"value for {name} has a leading zero"
		);
		text
			.parse()
			.ok()
			.with_context(|| format!("value for {name} is too large"))
	}

	let y = match y.split_once('.') {
		Some((y, extension)) => {
			ensure!(
				!extension.is_empty() && extension.bytes().all(|b| b.is_ascii_alphanumeric()),
				"'.{extension}' is not a file extension"
			);
			y
		}
		None => y,
	};

	TileCoord::new(number(z, "z")?, number(x, "x")?, number(y, "y")?)
}

// Debug implementation for ServerTileSource
impl Debug for ServerTileSource {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ServerTileSource")
			.field("reader", &self.reader)
			.field("tile_mime", &self.tile_mime)
			.field("compression", &self.compression)
			.finish()
	}
}

#[cfg(test)]
#[expect(
	clippy::cast_possible_truncation,
	clippy::cast_sign_loss,
	reason = "test data is built from literal values"
)]
mod tests {
	use anyhow::Result;
	use rstest::rstest;
	use versatiles_container::{MockReader, MockReaderProfile};
	use versatiles_core::TileJSON;

	use super::*;
	use crate::runtime::create_test_runtime;

	// Test the constructor function for TileSource
	#[tokio::test]
	async fn tile_container_from() -> Result<()> {
		let reader = MockReader::new_mock_profile(MockReaderProfile::Png)?.into_shared();
		let container = ServerTileSource::from(reader, "prefix")?;

		assert_eq!(container.prefix.str, "/tiles/prefix/");
		assert_eq!(
			container.tile_json()?.as_str(),
			"{\"bounds\":[-180,-85.051129,180,85.051129],\"maxzoom\":6,\"minzoom\":2,\"tile_format\":\"image/png\",\"tile_schema\":\"rgba\",\"tile_type\":\"raster\",\"tilejson\":\"3.0.0\",\"tiles\":[\"/tiles/prefix/{z}/{x}/{y}\"],\"type\":\"dummy\"}"
		);

		Ok(())
	}

	// Test the debug function
	#[test]
	fn debug() -> Result<()> {
		let reader = MockReader::new_mock_profile(MockReaderProfile::Png)?.into_shared();
		let container = ServerTileSource::from(reader, "prefix")?;
		// Updated expected output - no more "Mutex { data: ... }"
		let debug_str = format!("{container:?}");
		assert!(
			debug_str.contains("ServerTileSource { reader: MockReader { parameters: TileSourceMetadata {"),
			"unexpected debug output: {debug_str}"
		);
		assert!(debug_str.contains("tile_compression: Uncompressed"));
		assert!(debug_str.contains("tile_format: PNG"));
		assert!(debug_str.contains("tile_mime: \"image/png\""));
		Ok(())
	}

	// Test the get_data method of the ServerTileSource.
	// All three fixtures cover the same central-Berlin bbox at z0..z14
	// (regenerated from osm.versatiles), so they share the same expected
	// bounds and tile coord.
	#[rstest]
	#[case(
		"../testdata/berlin.mbtiles",
		"12/2200/1343",
		("application/vnd.mapbox-vector-tile", "[13.3,52.45,13.46,52.55]", [31, 139, 8, 0], 0, 14)
	)]
	#[case(
		"../testdata/berlin.pmtiles",
		"12/2200/1343",
		("application/vnd.mapbox-vector-tile", "[13.3,52.45,13.46,52.55]", [31, 139, 8, 0], 0, 14)
	)]
	#[case(
		"../testdata/berlin.vpl",
		"12/2200/1343",
		("application/vnd.mapbox-vector-tile", "[13.3,52.45,13.46,52.55]", [31, 139, 8, 0], 0, 14)
	)]
	#[tokio::test]
	async fn tile_container_get_data(
		#[case] filename: &str,
		#[case] coord: &str,
		#[case] expected_tile_json: (&str, &str, [u8; 4], u8, u8),
	) -> Result<()> {
		async fn get_response(container: &mut ServerTileSource, url: &str) -> Result<TileResponse> {
			container.get_data(&Url::from(url)).await
		}

		async fn check_response(container: &mut ServerTileSource, url: &str, mime_type: &str) -> Result<Vec<u8>> {
			let TileResponse::Data(response) = get_response(container, url).await? else {
				panic!("expected data for {url}");
			};
			assert_eq!(response.mime, mime_type);
			Ok(response.blob.into_vec())
		}

		async fn check_status(container: &mut ServerTileSource, url: &str) -> u16 {
			match get_response(container, url).await {
				Ok(TileResponse::Data(_)) => 200,
				Ok(TileResponse::Empty) => 204,
				Ok(TileResponse::NotFound) => 404,
				Err(_) => 500,
			}
		}

		let (exp_mime, exp_bounds, exp_header, exp_minzoom, exp_maxzoom) = expected_tile_json;

		let runtime = create_test_runtime();
		let reader = runtime.reader_from_str(filename).await?;
		let c = &mut ServerTileSource::from(reader, "prefix")?;

		assert_eq!(&check_response(c, coord, exp_mime).await?[0..4], exp_header);

		let tile_json = check_response(c, "meta.json", "application/json").await?;
		let tile_json = TileJSON::try_from(tile_json)?.as_object();
		assert_eq!(tile_json.string("tile_format")?.unwrap(), exp_mime);
		assert_eq!(tile_json.array("bounds")?.unwrap().stringify(), exp_bounds);
		{
			assert_eq!(tile_json.number("minzoom")?.unwrap() as u8, exp_minzoom);
			assert_eq!(tile_json.number("maxzoom")?.unwrap() as u8, exp_maxzoom);
		}

		// A tile that cannot exist is "not found", whatever the reason (#280).
		for url in [
			"x/0/0.png",
			"-1/0/0.png",
			"0/0/-1.png",
			"a/b/c",
			"99/0/0",
			"3/99/0",
			"3/0/8.png",
			"16/0/0.png",
			"15/17600/10745",
		] {
			assert_eq!(check_status(c, url).await, 404, "{url}");
		}

		// A path that is not the shape of a tile path is not a tile either,
		// however much of a coordinate can be read out of it.
		for suffix in [
			"garbage",
			".",
			"@2x.png",
			".pbf.gz",
			".p-f",
			"/",
			"/extra",
			"/extra/segments",
		] {
			let url = format!("{coord}{suffix}");
			assert_eq!(check_status(c, &url).await, 404, "{url}");
		}
		for url in ["+12/2200/1343", "12/+2200/1343", "١٢/2200/1343"] {
			assert_eq!(check_status(c, url).await, 404, "{url}");
		}

		// An extension is fine, whatever it says.
		for extension in ["", ".pbf", ".mvt", ".png", ".PBF", ".x1"] {
			let url = format!("{coord}{extension}");
			assert_eq!(check_status(c, &url).await, 200, "{url}");
		}

		// Inside the zoom range but outside Berlin: an empty tile (#281).
		for url in ["12/0/0", "14/0/0.pbf", "1/1/1", "12/2200/1300"] {
			assert_eq!(check_status(c, url).await, 204, "{url}");
		}

		Ok(())
	}
}
