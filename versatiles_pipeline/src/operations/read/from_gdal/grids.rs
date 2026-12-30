//! Downloads the grid files that PROJ lacks for accurate conversions.
//!
//! Most GDAL packages come without these files, and PROJ then silently takes a
//! conversion that can be some metres off. PROJ can also read them over the
//! network by itself, but it does so piece by piece while tiles are calculated,
//! and hangs if the connection drops. So the whole file is downloaded once,
//! before the first conversion, to the folder that `projsync` uses too.

use std::{
	collections::HashSet,
	env,
	ffi::{CStr, CString, c_char},
	fs,
	path::{Path, PathBuf},
	ptr::null,
	sync::{Mutex, PoisonError},
	time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use gdal::spatial_ref::{CoordTransform, SpatialRef};
use reqwest::Client;
use versatiles_core::io::{build_http_client, user_agent};

use super::spatial_ref::{geographic_for, goes_through_etrs89, missing_grid};

/// The server that PROJ and `projsync` use.
const SERVER: &str = "https://cdn.proj.org";

/// The largest file on the server has 81 MB.
const MAX_BYTES: usize = 250_000_000;

/// The grids that couldn't be made available, so that a pipeline with many
/// images tries and warns only once. It is locked during a download, so that
/// others who need the same file wait for it.
static FAILED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Makes sure that PROJ has the files for the most accurate conversion of the
/// point `x`, `y` from `source` to Web Mercator. Downloads them if necessary,
/// and warns if they are still missing.
///
/// Only files for the older European systems are downloaded. Elsewhere, a more
/// accurate conversion on paper may not be one for the images: a file in the USA
/// can say NAD83 but mean a later version of it, and the grids for the original
/// one move it by up to 2 m.
///
/// Call it before the first conversion. It blocks during a download.
pub fn ensure_grids(source: &SpatialRef, x: f64, y: f64) {
	let mut failed = FAILED.lock().unwrap_or_else(PoisonError::into_inner);
	let failed = failed.get_or_insert_default();

	let folder = user_folder();
	if let Some(folder) = folder.as_deref().filter(|folder| folder.is_dir()) {
		search_in(folder);
	}

	let mut downloaded = HashSet::new();
	while let Some(grid) = missing_grid(source, x, y) {
		if failed.contains(&grid) {
			return;
		}
		let result = if downloaded.contains(&grid) {
			Err(anyhow::anyhow!("PROJ doesn't find the downloaded file"))
		} else {
			fetch(source, &grid, folder.as_deref())
		};
		if let Err(error) = result {
			log::warn!(
				"the tiles can be off by some metres: PROJ lacks the file {grid} for the most accurate conversion from {}, \
				 and it wasn't downloaded: {error:#}. Install it, for example with `projsync --file {grid}`",
				source.name().unwrap_or_else(|| "this coordinate system".to_string())
			);
			failed.insert(grid);
			return;
		}
		downloaded.insert(grid);
	}
}

/// [`ensure_grids`] for the centre of the area in which `source` is used.
pub fn ensure_grids_for_area(source: &SpatialRef) {
	let centre = || {
		let area = source.area_of_use()?;
		let mut x = [f64::midpoint(area.west_lon_degree, area.east_lon_degree)];
		let mut y = [f64::midpoint(area.south_lat_degree, area.north_lat_degree)];
		CoordTransform::new(&geographic_for(source).ok()?, source)
			.ok()?
			.transform_coords(&mut x, &mut y, &mut [])
			.ok()?;
		Some((x[0], y[0]))
	};
	if let Some((x, y)) = centre() {
		ensure_grids(source, x, y);
	}
}

fn fetch(source: &SpatialRef, grid: &str, folder: Option<&Path>) -> Result<()> {
	ensure!(
		goes_through_etrs89(source),
		"files are only downloaded for European coordinate systems"
	);
	// Tests must neither depend on the network nor change the user's folder.
	ensure!(!cfg!(test), "tests don't download");
	ensure!(
		downloads_allowed(env::var("PROJ_NETWORK").ok().as_deref()),
		"PROJ_NETWORK turns downloads off"
	);
	let folder = folder.context("there is no home folder to store it in")?;
	let server = env::var("PROJ_NETWORK_ENDPOINT").ok().filter(|url| !url.is_empty());

	log::info!("downloading {grid}, which PROJ needs for an accurate conversion");
	download(server.as_deref().unwrap_or(SERVER), grid, folder)?;
	search_in(folder);
	forget_missing_files();
	Ok(())
}

/// Reads `PROJ_NETWORK` like PROJ does, except that downloads are the default.
fn downloads_allowed(setting: Option<&str>) -> bool {
	setting.is_none_or(|value| value.is_empty() || ["on", "yes", "true"].contains(&value.to_lowercase().as_str()))
}

/// The folder in which PROJ keeps downloaded files.
fn user_folder() -> Option<PathBuf> {
	let var = |name| env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
	if let Some(folder) = var("PROJ_USER_WRITABLE_DIRECTORY") {
		return Some(folder);
	}
	let base = if cfg!(windows) {
		var("LOCALAPPDATA")
	} else if cfg!(target_os = "macos") {
		var("HOME").map(|home| home.join("Library/Application Support"))
	} else {
		var("XDG_DATA_HOME").or_else(|| var("HOME").map(|home| home.join(".local/share")))
	};
	base.map(|base| base.join("proj"))
}

/// Downloads `grid` to `folder`. The file gets its name only once it is
/// complete, so that PROJ never sees a part of it.
fn download(server: &str, grid: &str, folder: &Path) -> Result<()> {
	// The name comes from a message of PROJ and becomes part of a path.
	ensure!(
		!grid.starts_with('.') && grid.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)),
		"{grid:?} isn't a file name"
	);
	let url = format!("{}/{grid}", server.trim_end_matches('/'));

	// The caller may already be inside a runtime, which can't block on another
	// one, so the download gets a thread of its own.
	let data = std::thread::scope(|scope| {
		scope
			.spawn(|| {
				tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()?
					.block_on(get(&url))
			})
			.join()
			.unwrap_or_else(|_| bail!("the download failed"))
	})
	.with_context(|| format!("failed to download {url}"))?;

	let part = folder.join(format!("{grid}.{}.part", std::process::id()));
	fs::create_dir_all(folder)
		.and_then(|()| fs::write(&part, data))
		.and_then(|()| fs::rename(&part, folder.join(grid)))
		.inspect_err(|_| {
			let _ = fs::remove_file(&part);
		})
		.with_context(|| format!("failed to store it in {}", folder.display()))
}

async fn get(url: &str) -> Result<Vec<u8>> {
	let client = build_http_client(|| {
		Client::builder()
			.user_agent(user_agent())
			.connect_timeout(Duration::from_secs(10))
			.read_timeout(Duration::from_secs(20))
			.timeout(Duration::from_mins(5))
	})?;
	let mut response = client.get(url).send().await?.error_for_status()?;
	let mut data = Vec::new();
	while let Some(chunk) = response.chunk().await? {
		data.extend_from_slice(&chunk);
		ensure!(data.len() <= MAX_BYTES, "the file is too large");
	}
	// Some networks answer every request with a login page.
	ensure!(
		[b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"]
			.iter()
			.any(|magic| data.starts_with(*magic)),
		"the answer isn't a grid file"
	);
	Ok(data)
}

/// Adds `folder` to the folders in which PROJ looks for files. PROJ knows its
/// user folder, but GDAL leaves it out if `PROJ_DATA` is set.
#[expect(
	unsafe_code,
	reason = "the `gdal` crate can't read the search paths; the list is copied and freed here"
)]
fn search_in(folder: &Path) {
	let Some(folder) = folder.to_str().and_then(|folder| CString::new(folder).ok()) else {
		return;
	};
	let mut paths: Vec<CString> = Vec::new();
	unsafe {
		let list = gdal_sys::OSRGetPROJSearchPaths();
		let mut entry = list;
		while !entry.is_null() && !(*entry).is_null() {
			paths.push(CStr::from_ptr(*entry).to_owned());
			entry = entry.add(1);
		}
		gdal_sys::CSLDestroy(list);
	}
	// Without the default folders, PROJ wouldn't find its database.
	if paths.is_empty() || paths.contains(&folder) {
		return;
	}
	paths.push(folder);
	let mut list: Vec<*const c_char> = paths.iter().map(|path| path.as_ptr()).collect();
	list.push(null());
	unsafe { gdal_sys::OSRSetPROJSearchPaths(list.as_ptr()) };
}

/// Makes PROJ look for files again that it didn't find before, and GDAL forget
/// the conversions it chose without them.
#[expect(
	unsafe_code,
	reason = "the `gdal` crate has no `OSRCleanup`; it only empties caches, which GDAL fills again"
)]
fn forget_missing_files() {
	unsafe { gdal_sys::OSRCleanup() };
}

#[cfg(test)]
mod tests {
	use std::{
		io::{Read, Write},
		net::TcpListener,
	};

	use rstest::rstest;

	use super::*;

	/// A server that gives one answer, whose length is announced as `length`.
	fn serve(status: &'static str, body: &'static [u8], length: usize) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let _ = stream.read(&mut [0; 4096]);
			let head = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
			let _ = stream.write_all(head.as_bytes());
			let _ = stream.write_all(body);
		});
		url
	}

	/// Also inside a runtime, where a nested one would panic.
	#[tokio::test]
	async fn stores_the_file() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let folder = temp.path().join("new/proj");
		download(&serve("200 OK", b"II*\0grid", 8), "a_b-1.tif", &folder)?;
		assert_eq!(fs::read(folder.join("a_b-1.tif"))?, b"II*\0grid");
		assert_eq!(fs::read_dir(&folder)?.count(), 1);
		Ok(())
	}

	#[rstest]
	#[case::missing("404 Not Found", b"II*\0grid", 8, "404")]
	#[case::login_page("200 OK", b"<html>", 6, "isn't a grid file")]
	#[case::connection_lost("200 OK", b"II*\0grid", 100, "failed to download")]
	fn stores_nothing_after_a_failure(
		#[case] status: &'static str,
		#[case] body: &'static [u8],
		#[case] length: usize,
		#[case] message: &str,
	) -> Result<()> {
		let temp = tempfile::tempdir()?;
		let error = download(&serve(status, body, length), "a.tif", temp.path()).unwrap_err();
		assert!(format!("{error:#}").contains(message), "{error:#}");
		assert_eq!(fs::read_dir(temp.path())?.count(), 0);
		Ok(())
	}

	#[rstest]
	#[case("../a.tif")]
	#[case("..")]
	#[case("a/b.tif")]
	#[case("a b.tif")]
	fn refuses_names_that_are_paths(#[case] name: &str) {
		let error = download("http://127.0.0.1:9", name, Path::new("unused")).unwrap_err();
		assert!(error.to_string().contains("isn't a file name"), "{error}");
	}

	#[rstest]
	#[case(None, true)]
	#[case(Some(""), true)]
	#[case(Some("ON"), true)]
	#[case(Some("OFF"), false)]
	#[case(Some("0"), false)]
	fn proj_network_turns_downloads_off(#[case] setting: Option<&str>, #[case] allowed: bool) {
		assert_eq!(downloads_allowed(setting), allowed);
	}

	/// In tests, European systems only fail at the step after this one.
	#[rstest]
	#[case::austria(31256, true)]
	#[case::great_britain(27700, true)]
	#[case::new_york(26918, false)]
	#[case::hawaii(26904, false)]
	fn downloads_only_for_european_systems(#[case] epsg: u32, #[case] european: bool) -> Result<()> {
		let error = fetch(&super::super::get_spatial_ref(epsg)?, "a.tif", None).unwrap_err();
		let expected = if european {
			"tests don't download"
		} else {
			"only downloaded for European"
		};
		assert!(error.to_string().contains(expected), "{error}");
		Ok(())
	}

	#[test]
	fn adding_a_folder_keeps_the_others() -> Result<()> {
		let temp = tempfile::tempdir()?;
		search_in(temp.path());
		search_in(temp.path());
		forget_missing_files();
		super::super::get_spatial_ref(31256)?;
		Ok(())
	}
}
