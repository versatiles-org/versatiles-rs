use reqwest::StatusCode;
use rstest::rstest;
use serde_json::Map;
use versatiles_container::{DataLocation, MockReader, MockReaderProfile, TileSource, TilesRuntime};
use versatiles_core::{TileJSON, compression::decompress_brotli};

use super::*;
use crate::{config::Config, server::TileServer};

const OSM_TILES: &str = include_str!("../../../../testdata/style-library/osm-tiles.json");
const PREBUILT: &str = include_str!("../../../../testdata/style-library/prebuilt.json");
const REFERENCES: &str = include_str!("../../../../testdata/style-library/references.json");

fn config(yaml: &str) -> StylesConfig {
	serde_yaml_ng::from_str(yaml).unwrap()
}

const DEFAULT: &str = "base_url: https://maps.example.org";

/// The tiles of a server that has OSM and satellite tiles.
fn tile_sources() -> TileSources {
	let sources = DashMap::new();
	for (name, profile) in [
		("osm-vector", MockReaderProfile::Pbf),
		("satellite-raster", MockReaderProfile::Png),
	] {
		sources.insert(name.to_owned(), Arc::new(tile_source(name, profile)));
	}
	Arc::new(sources)
}

fn reader(name: &str, profile: MockReaderProfile) -> MockReader {
	let mut reader = MockReader::new_mock_profile(profile).unwrap();
	if name == "osm-vector" {
		*reader.tilejson_mut() = TileJSON::try_from(OSM_TILES).unwrap();
	}
	reader
}

fn tile_source(name: &str, profile: MockReaderProfile) -> ServerTileSource {
	ServerTileSource::from(reader(name, profile).into_shared(), name).unwrap()
}

async fn styles(yaml: &str, cache_size: u64) -> Result<Styles> {
	let engine = Arc::new(Engine::start(Limits::default()).await?);
	Styles::new(&config(yaml), engine, cache_size)
}

/// A server with OSM and satellite tiles, and these styles.
async fn server(yaml: &str, disable_api: bool) -> TileServer {
	let mut config_file = Config {
		styles: Some(config(yaml)),
		..Config::default()
	};
	config_file.server.ip = Some("127.0.0.1".to_owned());
	config_file.server.port = Some(0);
	config_file.server.disable_api = Some(disable_api);
	let mut server = TileServer::from_config(config_file, TilesRuntime::default())
		.await
		.unwrap();
	for (name, profile) in [
		("osm-vector", MockReaderProfile::Pbf),
		("satellite-raster", MockReaderProfile::Png),
	] {
		server
			.add_tile_source(name.to_owned(), reader(name, profile).into_shared())
			.await
			.unwrap();
	}
	server.start().await.unwrap();
	server
}

async fn get(server: &TileServer, path: &str) -> reqwest::Response {
	reqwest::get(format!("http://127.0.0.1:{}{path}", server.port()))
		.await
		.unwrap()
}

async fn get_json(server: &TileServer, path: &str) -> Value {
	let response = get(server, path).await;
	assert_eq!(response.status(), StatusCode::OK, "{path}");
	serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

/// FNV-1a, as in `scripts/build-style-references.mjs`.
fn hash(bytes: &[u8]) -> String {
	let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
		(hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
	});
	format!("{hash:016x}")
}

#[tokio::test]
async fn styles_are_the_same_as_in_node() {
	let engine = Engine::start(Limits::default()).await.unwrap();
	let references: Map<String, Value> = serde_json::from_str(REFERENCES).unwrap();
	let mut names = engine.themes().to_vec();
	names.push("satellite".to_owned());
	names.sort();
	let mut expected: Vec<&String> = references.keys().collect();
	expected.sort();
	assert_eq!(names.iter().collect::<Vec<_>>(), expected);

	let urls = format!(
		r#""urls":{{"base":"https://maps.example.org","osm":{}}}"#,
		OSM_TILES.trim()
	);
	for (name, reference) in &references {
		let (builder, options) = if name == "satellite" {
			(
				"satellite",
				format!(r#"{{"osmOverlay":{{"text":{{"language":"de"}}}},{urls}}}"#),
			)
		} else {
			(
				"osm",
				format!(r#"{{"theme":"{name}","text":{{"language":"de"}},{urls}}}"#),
			)
		};
		let style = engine.build(builder, options).await.unwrap();
		let style = decompress_brotli(&style).unwrap();
		assert_eq!(hash(style.as_slice()), reference.as_str().unwrap(), "{name}");
	}
}

#[tokio::test]
async fn styles_are_served_with_absolute_urls_of_this_server() {
	let mut server = server(DEFAULT, false).await;
	for path in ["/styles/colorful.de.json", "/styles/satellite.local.json"] {
		let style = get_json(&server, path).await;
		assert_eq!(style["version"], 8);
		assert_eq!(
			style["glyphs"],
			"https://maps.example.org/assets/glyphs/{fontstack}/{range}.pbf"
		);
		let sources = style["sources"].as_object().unwrap();
		assert!(!sources.is_empty());
		for (name, source) in sources {
			let url = source["tiles"][0]
				.as_str()
				.unwrap_or_else(|| panic!("{path} {name}: {source}"));
			assert!(url.starts_with("https://maps.example.org/tiles/"), "{url}");
		}
	}
	let labels = |style: &Value| style["layers"].to_string().matches("name_de").count();
	assert!(labels(&get_json(&server, "/styles/colorful.de.json").await) > 0);
	assert_eq!(labels(&get_json(&server, "/styles/colorful.fr.json").await), 0);
	server.stop().await;
}

#[tokio::test]
async fn the_index_lists_entries_not_combinations() {
	let mut with_api = server(DEFAULT, false).await;
	let index = get_json(&with_api, "/styles/index.json").await;
	assert_eq!(index.as_array().unwrap().len(), 3);
	assert_eq!(index[0]["name"], "{theme}.{language}");
	assert_eq!(
		index[0]["url"],
		"https://maps.example.org/styles/{theme}.{language}.json"
	);
	assert_eq!(index[0]["languages"], json!(["local", "de", "en", "fr", "zh-Hant"]));
	assert!(index[0]["themes"].as_array().unwrap().contains(&json!("colorful")));
	assert_eq!(index[1]["builder"], "satellite");
	assert_eq!(index[1].get("themes"), None);
	with_api.stop().await;

	let mut without_api = server(DEFAULT, true).await;
	assert_eq!(
		get(&without_api, "/styles/index.json").await.status(),
		StatusCode::NOT_FOUND
	);
	assert_eq!(
		get(&without_api, "/styles/colorful.de.json").await.status(),
		StatusCode::OK
	);
	without_api.stop().await;
}

/// The same address means the same style as in the `styles.tar.gz` of
/// versatiles-style: theme, language and labels.
#[tokio::test]
async fn styles_are_the_same_as_the_prebuilt_ones() {
	let mut server = server(DEFAULT, false).await;
	let prebuilt: Value = serde_json::from_str(PREBUILT).unwrap();
	let mut compared = 0;
	for (path, expected) in prebuilt["styles"].as_object().unwrap() {
		// The server doesn't offer these by default.
		if path.contains("terrain/") || path.ends_with("/nolabel") {
			continue;
		}
		let style = get_json(&server, &format!("/assets/styles/{path}.json")).await;
		let lines: Vec<String> = style["layers"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|layer| layer["type"] == "background" || layer["type"] == "symbol")
			.map(|layer| {
				json!([
					layer["id"],
					layer["layout"]["text-field"],
					layer["paint"]["text-color"],
					layer["paint"]["background-color"]
				])
				.to_string()
			})
			.collect();
		assert_eq!(hash(lines.join("\n").as_bytes()), expected.as_str().unwrap(), "{path}");
		compared += 1;
	}
	// 10 themes in local names, English and German, and the satellite map.
	assert_eq!(compared, 10 * 3 + 4);
	server.stop().await;
}

#[tokio::test]
async fn the_list_has_every_style_with_its_files() {
	let mut server = server(DEFAULT, false).await;
	let list = get_json(&server, "/assets/styles/index.json").await;
	let list = list.as_array().unwrap();
	let find = |id: &str| list.iter().find(|style| style["id"] == id).unwrap();
	assert_eq!(
		find("colorful"),
		&json!({ "id": "colorful", "languages": ["de", "en", "fr", "zh-Hant"] })
	);
	assert_eq!(
		find("satellite"),
		&json!({ "id": "satellite", "languages": ["de", "en", "fr", "zh-Hant"], "variants": ["nooverlay"] })
	);

	// Every file of it exists, and is found without building it.
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	for style in list {
		let id = style["id"].as_str().unwrap();
		let files = ["languages", "variants"]
			.iter()
			.filter_map(|key| style.get(key)?.as_array())
			.flatten()
			.map(|file| file.as_str().unwrap());
		for file in files.chain(["style"]) {
			let name = format!("{id}/{file}");
			assert!(styles.find(Place::Folder, &name, &sources).unwrap().is_some(), "{name}");
		}
	}
	server.stop().await;
}

/// What the two addresses of a style have in common, and what they don't.
#[tokio::test]
async fn both_addresses_of_a_style_give_the_same() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	let key = |place, name: &str| styles.find(place, name, &sources).unwrap().map(|request| request.key);
	for (folder, name) in [
		("colorful/style", "colorful.local"),
		("colorful/de", "colorful.de"),
		("gray-dark/zh-Hant", "gray-dark.zh-Hant"),
		("satellite/style", "satellite.local"),
		("satellite/de", "satellite.de"),
		("satellite/nooverlay", "satellite/nooverlay"),
	] {
		let found = key(Place::Folder, folder);
		assert!(found.is_some(), "{folder}");
		assert_eq!(found, key(Place::Name, name), "{folder}");
	}
	for name in [
		"colorful",
		"colorful/local",
		"colorful/xx",
		"colorful.de",
		"colorful.de/style",
		"pink/style",
		"satellite/overlay",
		"/style",
		"",
	] {
		assert!(key(Place::Folder, name).is_none(), "{name}");
	}
}

/// A satellite style without its overlay needs only the images. It is no
/// complete style, so the list leaves it to the static files.
#[tokio::test]
async fn without_osm_tiles_only_the_images_are_left() {
	let sources = tile_sources();
	sources.remove("osm-vector");
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	let finds = |name: &str| styles.find(Place::Folder, name, &sources).unwrap().is_some();
	assert!(finds("satellite/nooverlay"));
	assert!(!finds("satellite/style"));
	assert!(!finds("colorful/style"));
	assert_eq!(styles.list_folders(&sources), Vec::<Value>::new());
}

#[rstest]
#[case("{ name: print, builder: osm }", json!([{ "id": "print" }]))]
#[case("{ name: print/style, builder: osm }", json!([{ "id": "print" }]))]
#[case("{ name: maps/print, builder: osm }", json!([]))]
#[case(
	"{ name: 'my-{theme}/{language}', builder: osm, themes: [gray], languages: [local, de] }",
	json!([{ "id": "my-gray", "languages": ["de"] }])
)]
#[case(
	"{ name: '{theme}.{language}', builder: osm, themes: [gray], languages: [en, de] }",
	json!([{ "id": "gray", "languages": ["en", "de"] }])
)]
#[case(
	"{ name: '{language}.{theme}', builder: osm, themes: [gray, toner], languages: [de] }",
	json!([{ "id": "de.gray" }, { "id": "de.toner" }])
)]
#[case(
	"{ name: '{language}', builder: osm, languages: [local, de] }",
	json!([{ "id": "local" }, { "id": "de" }])
)]
#[case(
	"{ name: print, builder: osm }, { name: print/dark, builder: osm, options: { theme: gray-dark } }",
	json!([{ "id": "print", "variants": ["dark"] }])
)]
#[tokio::test]
async fn own_entries_are_listed_and_found(#[case] list: &str, #[case] expected: Value) {
	let sources = tile_sources();
	let styles = styles(&format!("{{ base_url: 'https://x.org', list: [{list}] }}"), CACHE_SIZE)
		.await
		.unwrap();
	assert_eq!(Value::Array(styles.list_folders(&sources)), expected);
	for style in expected.as_array().unwrap() {
		let id = style["id"].as_str().unwrap();
		let found = styles.find(Place::Folder, &format!("{id}/style"), &sources).unwrap();
		assert!(found.is_some(), "{id}");
	}
}

/// Neither an unknown name nor a query reaches the engine.
#[tokio::test]
async fn unknown_names_and_queries_build_nothing() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	for name in [
		"pink.de",
		"colorful.xx",
		"colorful.de-AT",
		"colorful",
		"colorful.de.de",
		"",
		"a/b",
		"colorful.d\"e",
	] {
		assert!(styles.find(Place::Name, name, &sources).unwrap().is_none(), "{name}");
	}

	let mut server = server(DEFAULT, false).await;
	assert_eq!(
		get(&server, "/styles/pink.de.json").await.status(),
		StatusCode::NOT_FOUND
	);
	let plain = get(&server, "/styles/gray.de.json").await;
	let with_query = get(&server, "/styles/gray.de.json?theme=colorful&a=1").await;
	assert_eq!(plain.headers()["etag"], with_query.headers()["etag"]);
	server.stop().await;
}

#[tokio::test]
async fn a_client_with_the_current_style_gets_a_304_without_a_build() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	let request = || styles.find(Place::Name, "colorful.de", &sources).unwrap().unwrap();
	let etag = HeaderValue::from_str(&format!("W/\"{:032x}\"", request().key)).unwrap();
	let target = TargetCompression::from_none;

	let response = styles.answer("colorful.de", request(), target(), Some(&etag)).await;
	assert_eq!(response.status(), 304);
	assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
	styles.cache.run_pending_tasks().await;
	assert_eq!(styles.cache.entry_count(), 0, "nothing was built");

	let old = HeaderValue::from_static("W/\"0\"");
	let response = styles.answer("colorful.de", request(), target(), Some(&old)).await;
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()[header::ETAG], etag);
}

/// The address of a style stays the same when its tiles are replaced, so its
/// `ETag` must not.
#[tokio::test]
async fn new_tiles_make_a_new_style() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	let key = || styles.find(Place::Name, "colorful.de", &sources).unwrap().unwrap().key;
	let before = key();
	assert_eq!(before, key());

	let mut new = reader("osm-vector", MockReaderProfile::Pbf);
	new.tilejson_mut().set_string("attribution", "someone else").unwrap();
	let new = ServerTileSource::from(new.into_shared(), "osm-vector").unwrap();
	sources.insert("osm-vector".to_owned(), Arc::new(new));
	assert_ne!(before, key());
}

#[tokio::test]
async fn parallel_requests_build_a_style_once() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	let builds = futures::future::join_all((0..50).map(|_| async {
		let request = styles.find(Place::Name, "colorful.de", &sources).unwrap().unwrap();
		styles.built("colorful.de", request).await.unwrap().unwrap()
	}))
	.await;
	assert!(builds.iter().all(|blob| Arc::ptr_eq(blob, &builds[0])));
}

#[tokio::test]
async fn the_cache_stays_within_its_size() {
	const SIZE: u64 = 60_000;
	let sources = tile_sources();
	let styles = styles(DEFAULT, SIZE).await.unwrap();
	let mut built = 0;
	for theme in styles.engine.themes() {
		let name = format!("{theme}.de");
		let request = styles.find(Place::Name, &name, &sources).unwrap().unwrap();
		built += styles.built(&name, request).await.unwrap().unwrap().len();
		styles.cache.run_pending_tasks().await;
		assert!(styles.cache.weighted_size() <= SIZE);
	}
	assert!(built > 2 * SIZE, "only {built} bytes were built, too few for this test");
	assert!(styles.cache.entry_count() > 0);
}

#[tokio::test]
async fn too_many_styles_at_once_get_a_503() {
	let sources = tile_sources();
	let engine = Engine::start(Limits {
		waiting: 1,
		..Limits::default()
	})
	.await
	.unwrap();
	let styles = Styles::new(&config(DEFAULT), Arc::new(engine), CACHE_SIZE).unwrap();
	let answers = futures::future::join_all(styles.engine.themes().iter().map(|theme| {
		let name = format!("{theme}.de");
		let request = styles.find(Place::Name, &name, &sources).unwrap().unwrap();
		let styles = &styles;
		async move {
			styles
				.answer(&name, request, TargetCompression::from_none(), None)
				.await
		}
	}))
	.await;
	let busy: Vec<_> = answers.iter().filter(|answer| answer.status() == 503).collect();
	assert!(!busy.is_empty());
	assert_eq!(busy[0].headers()[header::RETRY_AFTER], "2");
	assert!(answers.iter().any(|answer| answer.status() == 200));

	// It was the crowd, not the style.
	for theme in styles.engine.themes() {
		let name = format!("{theme}.de");
		let request = styles.find(Place::Name, &name, &sources).unwrap().unwrap();
		let answer = styles
			.answer(&name, request, TargetCompression::from_none(), None)
			.await;
		assert_eq!(answer.status(), 200, "{name}");
	}
}

#[tokio::test]
async fn a_wrong_option_is_a_500_and_built_once() {
	let sources = tile_sources();
	let styles = styles(
		"{ base_url: 'https://x.org', list: [{ name: a, builder: osm, options: { foo: 1 } }] }",
		CACHE_SIZE,
	)
	.await
	.unwrap();
	let request = || styles.find(Place::Name, "a", &sources).unwrap().unwrap();
	let message = styles.built("a", request()).await.unwrap().unwrap_err();
	assert!(message.contains("unknown option \"foo\""), "{message}");
	let again = styles.built("a", request()).await.unwrap().unwrap_err();
	assert!(Arc::ptr_eq(&message, &again));

	let answer = styles
		.answer("a", request(), TargetCompression::from_none(), None)
		.await;
	assert_eq!(answer.status(), 500);
}

#[tokio::test]
async fn the_first_matching_entry_is_used_and_entries_without_tiles_are_not() {
	let sources = tile_sources();
	let styles = styles(
		"{ base_url: 'https://x.org', list: [\
			{ name: 'colorful.de', builder: osm, options: { urls: { osm: /tiles/missing/tiles.json } } },\
			{ name: 'colorful.fr', builder: satellite },\
			{ name: '{theme}.{language}', builder: osm }] }",
		CACHE_SIZE,
	)
	.await
	.unwrap();
	let builder = |name: &str| styles.find(Place::Name, name, &sources).unwrap().unwrap().builder;
	assert_eq!(builder("colorful.de"), "osm");
	assert_eq!(builder("colorful.fr"), "satellite");
	assert_eq!(builder("gray.fr"), "osm");

	sources.remove("osm-vector");
	assert!(styles.find(Place::Name, "gray.fr", &sources).unwrap().is_none());
}

#[rstest]
#[case("{}", "--styles-base-url")]
#[case("base_url: maps.example.org", "not an absolute URL")]
#[case(
	"{ base_url: 'https://x.org', list: [{ name: '{x}', builder: osm }] }",
	"unknown placeholder {x}"
)]
#[case(
	"{ base_url: 'https://x.org', list: [{ name: a, builder: osm }, { name: a, builder: satellite }] }",
	"more than once"
)]
#[tokio::test]
async fn mistakes_stop_the_start(#[case] yaml: &str, #[case] message: &str) {
	let config = Config {
		styles: Some(config(yaml)),
		..Config::default()
	};
	let Err(error) = TileServer::from_config(config, TilesRuntime::default()).await else {
		panic!("the server started");
	};
	let error = format!("{error:#}");
	assert!(error.contains(message), "{error}");
}

/// What is no style below `/styles/` still comes from the static files.
#[tokio::test]
async fn static_files_below_styles_are_still_served() {
	let dir = tempfile::tempdir().unwrap();
	std::fs::create_dir(dir.path().join("styles")).unwrap();
	for name in ["own.json", "readme.txt", "gray.de.json"] {
		std::fs::write(dir.path().join("styles").join(name), "mine").unwrap();
	}
	let mut server = server(DEFAULT, false).await;
	server.add_static_source(dir.path(), "/").await.unwrap();

	for path in ["/styles/own.json", "/styles/readme.txt"] {
		assert_eq!(get(&server, path).await.text().await.unwrap(), "mine", "{path}");
	}
	assert_ne!(get(&server, "/styles/gray.de.json").await.text().await.unwrap(), "mine");
	server.stop().await;
}

/// A style and the list win over static files, everything else in the folder
/// is still served. Without a list of its own, the server gives the static one.
#[tokio::test]
async fn static_files_in_the_folders_of_styles_are_still_served() {
	let dir = tempfile::tempdir().unwrap();
	let folder = dir.path().join("assets/styles");
	for name in [
		"index.json",
		"colorful/de.json",
		"colorful/nolabel.json",
		"own/style.json",
	] {
		let path = folder.join(name);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, "mine").unwrap();
	}
	let is_mine = async |server: &TileServer, name: &str| {
		let response = get(server, &format!("/assets/styles/{name}")).await;
		assert_eq!(response.status(), StatusCode::OK, "{name}");
		response.text().await.unwrap() == "mine"
	};

	let mut with_list = server(DEFAULT, false).await;
	with_list.add_static_source(dir.path(), "/").await.unwrap();
	assert!(!is_mine(&with_list, "index.json").await);
	assert!(!is_mine(&with_list, "colorful/de.json").await);
	assert!(is_mine(&with_list, "colorful/nolabel.json").await);
	assert!(is_mine(&with_list, "own/style.json").await);
	with_list.stop().await;

	let mut without_api = server(DEFAULT, true).await;
	without_api.add_static_source(dir.path(), "/").await.unwrap();
	assert!(is_mine(&without_api, "index.json").await);
	assert!(!is_mine(&without_api, "colorful/de.json").await);
	without_api.stop().await;

	let nothing = "{ base_url: 'https://x.org', list: [{ name: a, builder: osm, \
	               options: { urls: { osm: /tiles/missing/tiles.json } } }] }";
	let mut without_styles = server(nothing, false).await;
	without_styles.add_static_source(dir.path(), "/").await.unwrap();
	assert!(is_mine(&without_styles, "index.json").await);
	without_styles.stop().await;
}

#[tokio::test]
async fn hidden_static_styles_are_noticed() {
	let sources = tile_sources();
	let styles = styles(DEFAULT, CACHE_SIZE).await.unwrap();
	for (file, is_hidden) in [
		("index.json", true),
		("gray-dark/style.json", true),
		("own/style.json", false),
	] {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(file);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, "mine").unwrap();
		let location = DataLocation::Path(dir.path().to_path_buf());
		let source = StaticSource::from_location(&location, "/assets/styles", false, "no-cache", Vec::new())
			.await
			.unwrap();
		let hidden = styles.hidden_file(&sources, &[source]).await;
		assert_eq!(hidden, is_hidden.then(|| format!("/assets/styles/{file}")));
	}
}

#[tokio::test]
async fn a_reload_replaces_the_styles_and_keeps_the_engine() {
	let sources = tile_sources();
	let handle = StylesHandle::default();
	let one = config("{ base_url: 'https://x.org', list: [{ name: one, builder: osm }] }");
	let two = config("{ base_url: 'https://x.org', list: [{ name: two, builder: osm }] }");
	let bad = config("{ base_url: 'https://x.org', list: [{ name: '{x}', builder: osm }] }");
	let finds = |name: &str| {
		let styles = handle.current.load_full()?;
		styles.find(Place::Name, name, &sources).unwrap()
	};

	let prepared = handle.prepare(Some(&one)).await.unwrap();
	assert!(
		handle.current.load().is_none(),
		"nothing changes before it is installed"
	);
	handle.install(prepared, &sources, &[]).await;
	let first = handle.current.load_full().unwrap();
	assert!(finds("one").is_some());

	assert!(handle.prepare(Some(&bad)).await.is_err());
	assert!(finds("one").is_some(), "a mistake changes nothing");

	let prepared = handle.prepare(Some(&two)).await.unwrap();
	handle.install(prepared, &sources, &[]).await;
	assert!(finds("one").is_none());
	assert!(finds("two").is_some());
	assert!(Arc::ptr_eq(&first.engine, &handle.current.load_full().unwrap().engine));

	let prepared = handle.prepare(None).await.unwrap();
	handle.install(prepared, &sources, &[]).await;
	assert!(finds("two").is_none());
}
