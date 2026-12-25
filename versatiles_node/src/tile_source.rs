use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use napi::{bindgen_prelude::*, threadsafe_function::ThreadsafeFunction};
use napi_derive::napi;
use versatiles::pipeline::PipelineReader;
use versatiles_container::{SourceType as RustSourceType, TileSource as RustTileSource, TilesRuntime};
use versatiles_core::TileCoord as RustTileCoord;

/// Tile container reader
///
/// This module provides the [`TileSource`] class for reading tiles from
/// various container formats. It supports both local files and remote URLs.
///
/// ## Supported Formats
///
/// - **VersaTiles** (.versatiles) - Native format, local and remote
/// - **MBTiles** (.mbtiles) - SQLite-based format, local only
/// - **PMTiles** (.pmtiles) - Cloud-optimized format, local and remote
/// - **TAR** (.tar) - Archive format, local only
/// - **Directories** - Tile directories following standard naming conventions
use crate::{
	convert::convert_tiles_with_options,
	macros::NapiResultExt,
	napi_result,
	progress::{MessageData, ProgressData},
	runtime::create_runtime_with,
	types::{ConvertOptions, SourceMetadata, SourceOptions, TileJSON, z_to_u8},
	vpl::{PipelineStep, steps_to_pipeline},
};

/// A runtime with the SSH identity and cache directory from optional source options.
fn runtime_for(options: Option<&SourceOptions>) -> TilesRuntime {
	create_runtime_with(
		options.and_then(|o| o.ssh_identity.as_deref()),
		options.and_then(|o| o.cache_dir.as_deref()),
	)
}

/// Container reader for accessing tile data from various formats
///
/// Provides async methods to read tiles and metadata from supported container formats.
/// All operations are thread-safe and can be called concurrently from multiple tasks.
///
/// # Supported Formats
///
/// **Local files:**
/// - `.versatiles` - VersaTiles native format
/// - `.mbtiles` - MBTiles (SQLite-based)
/// - `.pmtiles` - PMTiles (cloud-optimized)
/// - `.tar` - TAR archives
/// - Directories - Standard tile directory structure
///
/// **Remote URLs:**
/// - `.versatiles` files via HTTP/HTTPS
/// - `.pmtiles` files via HTTP/HTTPS (with range request support)
#[napi]
#[derive(Clone)]
pub struct TileSource {
	reader: Arc<dyn RustTileSource>,
	/// The runtime `reader` was opened with, where it reports tiles it cannot
	/// read.
	runtime: TilesRuntime,
}

#[napi]
impl TileSource {
	/// Open a tile container from a file path or URL
	///
	/// Automatically detects the container format based on the file extension
	/// or content. Supports both local files and remote URLs.
	///
	/// # Arguments
	///
	/// * `path` - File path or URL to the tile container
	/// * `options` - Optional source options; `sshIdentity` names a private key
	///   file for an `sftp://` path
	///
	/// # Returns
	///
	/// A `TileSource` ready to read tiles
	///
	/// # Errors
	///
	/// Returns an error if:
	/// - The file or URL doesn't exist or is inaccessible
	/// - The format is not recognized or supported
	/// - The file is corrupted or invalid
	///
	/// # Examples
	///
	/// ```javascript
	/// // Open local file
	/// const source = await TileSource.fromPath('tiles.versatiles');
	///
	/// // Open remote file
	/// const source = await TileSource.fromPath('https://example.com/tiles.pmtiles');
	///
	/// // Open an SFTP file with a specific key
	/// const reader = await TileSource.fromPath('sftp://host/tiles.pmtiles', {
	///   sshIdentity: '/home/deploy/.ssh/id_ed25519',
	/// });
	/// ```
	#[napi(factory)]
	pub async fn from_path(path: String, options: Option<SourceOptions>) -> Result<Self> {
		let runtime = runtime_for(options.as_ref());
		let source = napi_result!(runtime.reader_from_str(&path).await)?;
		Ok(Self::new(source, runtime))
	}

	fn new(source: Arc<dyn RustTileSource>, runtime: TilesRuntime) -> Self {
		Self {
			reader: source,
			runtime,
		}
	}

	/// Create a new reader from this TileSource (for server use)
	/// This recreates the reader, which is needed when the server API requires ownership
	pub(crate) fn reader(&self) -> Arc<dyn RustTileSource> {
		self.reader.clone()
	}

	/// Create a TileSource from a VPL (VersaTiles Pipeline Language) string
	///
	/// VPL allows you to define tile processing pipelines that can filter, transform,
	/// and combine tile sources. This is useful for on-the-fly tile manipulation without
	/// creating intermediate files.
	///
	/// # Arguments
	///
	/// * `vpl` - VPL pipeline definition string
	/// * `dir` - Optional base directory for resolving relative file paths in the VPL.
	///   Defaults to the current working directory if not specified.
	///
	/// # VPL Operations
	///
	/// Common VPL operations include:
	/// - `from_container filename="..."` - Load tiles from a container file
	/// - `filter level_min=X level_max=Y` - Filter by zoom levels
	/// - `filter bbox=[west,south,east,north]` - Filter by geographic bounds
	/// - Pipeline operators can be chained with `|`
	///
	/// # Returns
	///
	/// A `TileSource` instance representing the VPL pipeline
	///
	/// # Errors
	///
	/// Returns an error if:
	/// - The VPL syntax is invalid
	/// - Referenced files don't exist or are inaccessible
	/// - Pipeline operations are incompatible
	///
	/// # Examples
	///
	/// ```javascript
	/// // Simple container loading with explicit directory
	/// const source = await TileSource.fromVpl(
	///   'from_container filename="tiles.mbtiles"',
	///   '/path/to/tiles'
	/// );
	///
	/// // Using current directory (omit second argument)
	/// const source2 = await TileSource.fromVpl(
	///   'from_container filename="tiles.mbtiles"'
	/// );
	///
	/// // Filter by zoom level
	/// const filtered = await TileSource.fromVpl(
	///   'from_container filename="tiles.mbtiles" | filter level_min=5 level_max=10',
	///   '/path/to/tiles'
	/// );
	///
	/// // Filter by geographic area
	/// const berlin = await TileSource.fromVpl(
	///   'from_container filename="world.mbtiles" | filter bbox=[13.0,52.0,14.0,53.0]',
	///   '/path/to/tiles'
	/// );
	/// ```
	///
	/// # Note
	///
	/// VPL sources can be converted using `convertTo()` just like any other tile source.
	/// The conversion will process the pipeline and write the output tiles to the target format.
	#[napi(factory)]
	pub async fn from_vpl(vpl: String, dir: Option<String>, options: Option<SourceOptions>) -> Result<Self> {
		let runtime = runtime_for(options.as_ref());
		let path = if let Some(d) = dir {
			PathBuf::from(&d)
		} else {
			std::env::current_dir()?
		};
		let source = napi_result!(PipelineReader::open_str(&vpl, &path, runtime.clone()).await)?;
		Ok(Self::new(Arc::new(source), runtime))
	}

	/// Create a TileSource from a pipeline definition (JSON)
	///
	/// Accepts a JSON string describing the pipeline steps and constructs the pipeline
	/// directly without going through VPL text format.
	///
	/// # Arguments
	///
	/// * `steps_json` - JSON string describing the pipeline steps
	/// * `dir` - Optional base directory for resolving relative file paths.
	///   Defaults to the current working directory if not specified.
	/// * `options` - Optional source options; `sshIdentity` names a private key
	///   file for `sftp://` sources inside the pipeline
	#[napi(factory)]
	pub async fn from_pipeline(steps_json: String, dir: Option<String>, options: Option<SourceOptions>) -> Result<Self> {
		let steps: Vec<PipelineStep> = serde_json::from_str(&steps_json)
			.context("Invalid pipeline JSON")
			.to_napi()?;
		let pipeline = steps_to_pipeline(steps);
		let runtime = runtime_for(options.as_ref());
		let path = if let Some(d) = dir {
			PathBuf::from(&d)
		} else {
			std::env::current_dir()?
		};
		let source =
			napi_result!(PipelineReader::from_pipeline(pipeline, "from pipeline", &path, runtime.clone()).await)?;
		Ok(Self::new(Arc::new(source), runtime))
	}

	/// Convert this tile source to another format
	///
	/// Converts the current tile source to a different container format with optional
	/// filtering, transformation, and compression changes. Supports real-time progress
	/// monitoring through callback functions.
	///
	/// # Arguments
	///
	/// * `output` - Path to the output tile container, or an `sftp://` URL
	/// * `options` - Optional conversion options (zoom range, bbox, compression, etc.)
	/// * `on_progress` - Optional callback for progress updates
	/// * `on_message` - Optional callback for step/warning/error messages
	///
	/// # Conversion Options
	///
	/// - `minZoom` / `maxZoom`: Filter to specific zoom levels
	/// - `bbox`: Geographic bounding box `[west, south, east, north]`
	/// - `bboxBorder`: Add border tiles around bbox (in tile units)
	/// - `compress`: Output compression ("gzip", "brotli", "uncompressed")
	/// - `flipY`: Flip tiles vertically (TMS ↔ XYZ coordinate systems)
	/// - `swapXy`: Swap X and Y tile coordinates
	/// - `writerOptions`: Format-specific settings for the output writer, keyed by the
	///   writer's own `snake_case` names, e.g. `{ allow_unclustered: 'true' }` for PMTiles
	/// - `sshIdentity`: Private key file for an `sftp://` input, defaulting to
	///   `VERSATILES_SSH_IDENTITY`
	///
	/// # Progress Callbacks
	///
	/// **onProgress callback** receives:
	/// - `position`: Current tile count
	/// - `total`: Total tile count
	/// - `percentage`: Progress percentage (0-100)
	/// - `speed`: Processing speed (tiles/second)
	/// - `estimatedSecondsRemaining`: Seconds left, if it can be estimated yet
	/// - `etaTimestamp`: Expected completion as milliseconds since the epoch, for `new Date(…)`
	/// - `message`: The current step, if any
	///
	/// **onMessage callback** receives one object with:
	/// - `type`: Message type ("step", "warning", or "error")
	/// - `message`: The message text
	///
	/// # Returns
	///
	/// A Promise that resolves when conversion is complete
	///
	/// # Errors
	///
	/// Returns an error if:
	/// - Output path is invalid or not writable
	/// - Bbox coordinates are invalid (must be `[west, south, east, north]`)
	/// - Compression format is not recognized
	/// - An I/O error occurs during conversion
	///
	/// # Examples
	///
	/// ```javascript
	/// const source = await TileSource.fromPath('input.mbtiles');
	///
	/// // Simple conversion
	/// await source.convertTo('output.versatiles');
	///
	/// // Convert with compression
	/// await source.convertTo('output.versatiles', {
	///   compress: 'brotli'
	/// });
	///
	/// // Convert specific area and zoom range
	/// await source.convertTo('europe.versatiles', {
	///   minZoom: 0,
	///   maxZoom: 14,
	///   bbox: [-10, 35, 40, 70], // Europe
	///   bboxBorder: 1
	/// });
	///
	/// // With progress monitoring
	/// await source.convertTo('output.versatiles', null,
	///   (progress) => {
	///     console.log(`${progress.percentage.toFixed(1)}% complete`);
	///   },
	///   ({ type, message }) => {
	///     if (type === 'error') console.error(message);
	///   }
	/// );
	/// ```
	#[napi]
	pub async fn convert_to(
		&self,
		output: String,
		options: Option<ConvertOptions>,
		on_progress: Option<ThreadsafeFunction<ProgressData, Unknown<'static>, ProgressData, Status, false, true>>,
		on_message: Option<ThreadsafeFunction<MessageData, Unknown<'static>, MessageData, Status, false, true>>,
	) -> Result<()> {
		// Use shared conversion logic
		convert_tiles_with_options(
			self.reader.clone(),
			&self.runtime,
			&output,
			options,
			on_progress,
			on_message,
		)
		.await
	}

	/// Get a single tile at the specified coordinates
	///
	/// Retrieves the tile data for the given zoom level (z) and tile coordinates (x, y).
	/// The tile is automatically decompressed and returned as a Buffer.
	///
	/// # Arguments
	///
	/// * `z` - Zoom level (0-30)
	/// * `x` - Tile column (0 to 2^z - 1)
	/// * `y` - Tile row (0 to 2^z - 1)
	///
	/// # Returns
	///
	/// - `Some(Buffer)` containing the uncompressed tile data if the tile exists
	/// - `None` if the tile doesn't exist at these coordinates
	///
	/// # Errors
	///
	/// Returns an error if:
	/// - The coordinates are invalid (out of bounds for the zoom level)
	/// - An I/O error occurs while reading the tile
	///
	/// # Examples
	///
	/// ```javascript
	/// const tile = await reader.getTile(10, 512, 384);
	/// if (tile) {
	///   console.log(`Tile size: ${tile.length} bytes`);
	/// }
	/// ```
	#[napi]
	pub async fn get_tile(&self, z: u32, x: u32, y: u32) -> Result<Option<Buffer>> {
		let coord = napi_result!(RustTileCoord::new(z_to_u8(z)?, x, y))?;
		let tile_opt = napi_result!(self.reader.tile(&coord).await)?;

		tile_opt
			.map(|mut tile| {
				tile
					.as_blob(&versatiles_core::TileCompression::Uncompressed)
					.map(|blob| Buffer::from(blob.as_slice()))
			})
			.transpose()
			.context("Failed to decompress tile")
			.to_napi()
	}

	/// Get TileJSON metadata
	///
	/// Returns the container's metadata in TileJSON format, which includes
	/// information about tile bounds, zoom levels, attribution, and more.
	///
	/// # Returns
	///
	/// A `TileJSON` object, not a JSON string
	///
	/// # Examples
	///
	/// ```javascript
	/// const metadata = reader.tileJson();
	/// console.log(`Zoom range: ${metadata.minzoom} - ${metadata.maxzoom}`);
	/// ```
	#[must_use]
	#[napi]
	pub fn tile_json(&self) -> TileJSON {
		let pyramid = self
			.reader
			.metadata()
			.tile_pyramid()
			.unwrap_or_else(|| std::sync::Arc::new(versatiles_core::TilePyramid::new_empty()));
		TileJSON::build(self.reader.tilejson(), pyramid.as_ref())
	}

	/// Get reader metadata
	///
	/// Returns detailed technical metadata about the tile container including
	/// format, compression, and available zoom levels.
	///
	/// # Returns
	///
	/// A [`SourceMetadata`] object containing:
	/// - `tileFormat`: The tile format (e.g., "png", "jpg", "mvt")
	/// - `tileCompression`: The compression method (e.g., "gzip", "brotli", "uncompressed")
	/// - `minZoom`: Minimum available zoom level
	/// - `maxZoom`: Maximum available zoom level
	///
	/// # Examples
	///
	/// ```javascript
	/// const metadata = await reader.metadata();
	/// console.log(`Format: ${metadata.tileFormat}`);
	/// console.log(`Compression: ${metadata.tileCompression}`);
	/// console.log(`Zoom: ${metadata.minZoom}-${metadata.maxZoom}`);
	/// ```
	#[must_use]
	#[napi]
	pub fn metadata(&self) -> SourceMetadata {
		SourceMetadata::from_metadata_and_tilejson(self.reader.metadata(), self.reader.tilejson())
	}

	/// Get the source type
	///
	/// Returns the name or path of the data source being read.
	///
	/// # Returns
	///
	/// The source type (typically the file path or URL)
	///
	/// # Examples
	///
	/// ```javascript
	/// const sourceType = await reader.sourceType();
	/// console.log(sourceType.kind);  // "container", "processor", or "composite"
	/// console.log(sourceType.name);  // e.g., "mbtiles"
	/// if (sourceType.kind === "container") {
	///   console.log(sourceType.uri);  // file path or URL
	/// }
	/// ```
	#[must_use]
	#[napi]
	pub fn source_type(&self) -> SourceType {
		self.reader.source_type().as_ref().into()
	}
}

/// Information about the tile source type and origin
///
/// Provides metadata about how the tile source was created and what it represents.
/// This is useful for debugging and understanding the source of tiles being served.
///
/// # Source Kinds
///
/// - **Container**: A file-based tile container (MBTiles, PMTiles, VersaTiles, TAR, or directory)
/// - **Processor**: A tile source with transformations applied (e.g., from VPL pipelines)
/// - **Composite**: Multiple tile sources combined together
///
/// # Properties
///
/// All source types have:
/// - `kind`: The type of source ("container", "processor", or "composite")
/// - `name`: A descriptive name for the source
///
/// Container sources also have:
/// - `uri`: The file path or URL of the container
///
/// Processor sources also have:
/// - `input`: The source being processed
///
/// Composite sources also have:
/// - `inputs`: Array of combined sources

#[napi]
pub struct SourceType {
	// Internal storage - not exposed to JS
	inner: Arc<RustSourceType>,
}

#[napi]
impl SourceType {
	/// Get the kind of source
	///
	/// Returns one of:
	/// - `"container"`: File-based tile container
	/// - `"processor"`: Transformed tile source (e.g., VPL pipeline)
	/// - `"composite"`: Multiple sources combined
	#[napi(getter)]
	pub fn kind(&self) -> String {
		self.inner.kind().to_string()
	}

	/// Get the name of the source
	///
	/// Returns a descriptive name indicating the source format or type.
	/// For containers, this is typically the format name (e.g., "MBTiles", "PMTiles").
	/// For processors, this describes the transformation (e.g., "filter", "transform").
	#[napi(getter)]
	pub fn name(&self) -> String {
		self.inner.name().to_string()
	}

	/// Get the file path or URL (for Container sources only)
	///
	/// Returns the full path or URL of the tile container file.
	/// Returns `null` for Processor and Composite sources.
	///
	/// # Example
	///
	/// ```javascript
	/// const source = await TileSource.fromPath('tiles.mbtiles');
	/// const type = source.sourceType();
	/// console.log(type.uri);  // "/path/to/tiles.mbtiles"
	/// ```
	#[napi(getter)]
	pub fn uri(&self) -> Option<String> {
		self.inner.input().map(str::to_string)
	}

	/// Get the input source being processed (for Processor sources only)
	///
	/// Returns the source that this processor is transforming.
	/// Returns `null` for Container and Composite sources.
	///
	/// # Example
	///
	/// ```javascript
	/// const source = await TileSource.fromVpl(
	///   'from_container filename="tiles.mbtiles" | filter level_min=5',
	///   '.'
	/// );
	/// const type = source.sourceType();
	/// console.log(type.kind);  // "processor"
	/// console.log(type.name);  // "filter"
	/// const inputType = type.input;
	/// console.log(inputType.kind);  // "container"
	/// ```
	#[napi(getter)]
	pub fn input(&self) -> Option<SourceType> {
		match self.inner.as_ref() {
			RustSourceType::Processor { input, .. } => Some(SourceType {
				inner: Arc::clone(input),
			}),
			_ => None,
		}
	}

	/// Get the array of combined sources (for Composite sources only)
	///
	/// Returns an array of all sources that have been combined together.
	/// Returns `null` for Container and Processor sources.
	///
	/// # Example
	///
	/// ```javascript
	/// // For a composite source combining multiple tile sets
	/// const type = source.sourceType();
	/// if (type.kind === 'composite') {
	///   const sources = type.inputs;
	///   console.log(`Combined ${sources.length} tile sources`);
	/// }
	/// ```
	#[napi(getter)]
	pub fn inputs(&self) -> Option<Vec<SourceType>> {
		match self.inner.as_ref() {
			RustSourceType::Composite { inputs, .. } => Some(
				inputs
					.iter()
					.map(|input| SourceType {
						inner: Arc::clone(input),
					})
					.collect(),
			),
			_ => None,
		}
	}
}

impl From<&RustSourceType> for SourceType {
	fn from(src: &RustSourceType) -> Self {
		SourceType {
			inner: Arc::new(src.clone()),
		}
	}
}

impl From<Arc<RustSourceType>> for SourceType {
	fn from(inner: Arc<RustSourceType>) -> Self {
		SourceType { inner }
	}
}

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;

	use super::*;

	#[tokio::test]
	async fn test_open_valid_mbtiles() {
		let result = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None).await;
		assert!(result.is_ok());
	}

	#[tokio::test]
	async fn test_open_valid_pmtiles() {
		let result = TileSource::from_path("../testdata/berlin.pmtiles".to_string(), None).await;
		assert!(result.is_ok());
	}

	#[tokio::test]
	async fn test_open_invalid_path() {
		let result = TileSource::from_path("/nonexistent/file.mbtiles".to_string(), None).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_open_invalid_extension() {
		// Create a temporary file with unsupported extension
		let result = TileSource::from_path("/tmp/invalid.xyz".to_string(), None).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_get_tile_valid() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Berlin test data typically has tiles at zoom level 10
		// Using coordinates that should exist
		let tile = reader.get_tile(10, 550, 335).await.unwrap();

		// Tile might or might not exist, but the call should succeed
		if let Some(buffer) = tile {
			// If tile exists, verify it's a valid buffer
			assert!(!buffer.is_empty());
		}
	}

	#[tokio::test]
	async fn test_get_tile_non_existent() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Request a tile at coordinates that definitely don't exist (zoom 0, extreme coordinates)
		let tile = reader.get_tile(0, 1000, 1000).await;

		// Should return error due to invalid coordinates
		assert!(tile.is_err());
	}

	#[tokio::test]
	async fn test_get_tile_out_of_bounds() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// At zoom 1, max x and y is 1, so (2, 2) is out of bounds
		let result = reader.get_tile(1, 2, 2).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_get_tile_zero_coords() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Zoom 0, tile (0, 0) is always valid
		let result = reader.get_tile(0, 0, 0).await;
		assert!(result.is_ok());
	}

	#[tokio::test]
	async fn test_tile_json_mbtiles() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let tile_json = reader.tile_json();

		// MBTiles should have bounds
		assert_eq!(tile_json.bounds.unwrap(), [13.3, 52.45, 13.46, 52.55]);

		// Check common fields
		assert_eq!(tile_json.version, "3.0");
		assert_relative_eq!(tile_json.minzoom, 0.0);
		assert_relative_eq!(tile_json.maxzoom, 14.0);
		assert!(tile_json.vector_layers.is_some());
		assert_eq!(tile_json.vector_layers.as_ref().unwrap().len(), 26);
	}

	#[tokio::test]
	async fn test_tile_json_pmtiles() {
		let reader = TileSource::from_path("../testdata/berlin.pmtiles".to_string(), None)
			.await
			.unwrap();

		let tile_json = reader.tile_json();

		// PMTiles bounds come from the v3 header
		assert!(tile_json.bounds.is_some());

		// Check common fields
		assert_eq!(tile_json.version, "3.0");
		assert_relative_eq!(tile_json.minzoom, 0.0);
		assert_relative_eq!(tile_json.maxzoom, 14.0);
		assert!(tile_json.vector_layers.is_some());
		assert_eq!(tile_json.vector_layers.as_ref().unwrap().len(), 26);
	}

	#[tokio::test]
	async fn test_metadata_valid() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let metadata = reader.metadata();

		// Verify metadata has expected fields
		assert_ne!(metadata.tile_format, "");
		assert_ne!(metadata.tile_compression, "");
		assert!(metadata.min_zoom <= metadata.max_zoom);
	}

	#[tokio::test]
	async fn test_metadata_zoom_levels() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let metadata = reader.metadata();

		// Zoom levels should be valid (0-30)
		assert!(metadata.min_zoom <= 32);
		assert!(metadata.max_zoom <= 32);
		assert!(metadata.min_zoom <= metadata.max_zoom);
	}

	#[tokio::test]
	async fn test_metadata_tile_format() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let metadata = reader.metadata();

		// Berlin test data should be in a known format
		let valid_formats = ["png", "jpg", "jpeg", "webp", "pbf", "mvt"];
		assert!(valid_formats.contains(&metadata.tile_format.as_str()));
	}

	#[tokio::test]
	async fn test_metadata_compression() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let metadata = reader.metadata();

		// Should have a valid compression type
		let valid_compressions = ["uncompressed", "gzip", "brotli", "zstd"];
		assert!(valid_compressions.contains(&metadata.tile_compression.as_str()));
	}

	#[tokio::test]
	async fn test_source_type_container() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();

		// Should be a container type
		assert_eq!(source_type.kind(), "container");
		assert_ne!(source_type.name(), "");
		assert!(source_type.uri().is_some());
	}

	#[tokio::test]
	async fn test_source_type_name() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();

		// Name should indicate the format
		let name = source_type.name();
		assert!(name.contains("mbtiles") || name.contains("MBTiles"));
	}

	#[tokio::test]
	async fn test_source_type_uri_mbtiles() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();

		// URI should contain the path
		let uri = source_type.uri().unwrap();
		assert!(uri.contains("berlin.mbtiles"));
	}

	#[tokio::test]
	async fn test_source_type_uri_pmtiles() {
		let reader = TileSource::from_path("../testdata/berlin.pmtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();

		let uri = source_type.uri().unwrap();
		assert!(uri.contains("berlin.pmtiles"));
	}

	#[tokio::test]
	async fn test_source_type_container_no_input() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();

		// Container type should not have input() or inputs()
		assert!(source_type.input().is_none());
		assert!(source_type.inputs().is_none());
	}

	#[tokio::test]
	async fn test_multiple_readers_independent() {
		let reader1 = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();
		let reader2 = TileSource::from_path("../testdata/berlin.pmtiles".to_string(), None)
			.await
			.unwrap();

		// Both should work independently
		let metadata1 = reader1.metadata();
		let metadata2 = reader2.metadata();

		assert_ne!(metadata1.tile_format, "");
		assert_ne!(metadata2.tile_format, "");
	}

	#[tokio::test]
	async fn test_concurrent_tile_reads() {
		let reader = Arc::new(
			TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
				.await
				.unwrap(),
		);

		// Spawn multiple concurrent reads
		let reader1 = Arc::clone(&reader);
		let reader2 = Arc::clone(&reader);

		let handle1 = tokio::spawn(async move { reader1.get_tile(10, 550, 335).await });
		let handle2 = tokio::spawn(async move { reader2.get_tile(10, 551, 335).await });

		// Both should complete without error
		let result1 = handle1.await.unwrap();
		let result2 = handle2.await.unwrap();

		assert!(result1.is_ok());
		assert!(result2.is_ok());
	}

	#[tokio::test]
	async fn test_source_type_kind_values() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		let source_type = reader.source_type();
		let kind = source_type.kind();

		// Kind should be one of the valid values
		assert!(kind == "container" || kind == "processor" || kind == "composite");
	}

	#[tokio::test]
	async fn test_metadata_consistency_across_calls() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Call metadata multiple times
		let metadata1 = reader.metadata();
		let metadata2 = reader.metadata();

		// Should return consistent results
		assert_eq!(metadata1.tile_format, metadata2.tile_format);
		assert_eq!(metadata1.tile_compression, metadata2.tile_compression);
		assert_eq!(metadata1.min_zoom, metadata2.min_zoom);
		assert_eq!(metadata1.max_zoom, metadata2.max_zoom);
	}

	#[tokio::test]
	async fn test_tile_json_consistency_across_calls() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Call tile_json multiple times
		let json1 = reader.tile_json();
		let json2 = reader.tile_json();

		// Should return identical results
		assert_eq!(json1, json2);
	}

	#[tokio::test]
	async fn test_get_tile_returns_buffer() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Get a tile that likely exists
		let buffer = reader.get_tile(10, 550, 335).await.unwrap().unwrap();
		assert_eq!(buffer.len(), 103615);
	}

	#[tokio::test]
	async fn test_from_vpl_simple_container() {
		// Test loading a simple VPL that just references a container
		let vpl = r#"from_container filename="berlin.mbtiles""#;
		let reader = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		// Verify we can read metadata
		let metadata = reader.metadata();
		assert_eq!(metadata.tile_format, "mvt");
		assert_eq!(metadata.tile_compression, "gzip");
		assert_eq!(metadata.min_zoom, 0);
		assert_eq!(metadata.max_zoom, 14);
	}

	#[tokio::test]
	async fn test_from_vpl_file() {
		// Test loading a VPL file that includes transformations
		let vpl = std::fs::read_to_string("../testdata/berlin.vpl").unwrap();
		let reader = TileSource::from_vpl(vpl, Some("../testdata".to_string()), None)
			.await
			.unwrap();

		// Verify we can read metadata
		let metadata = reader.metadata();
		assert_eq!(metadata.tile_format, "mvt");
		assert_eq!(metadata.tile_compression, "gzip");

		// Verify we can get tiles
		let tile = reader.get_tile(10, 550, 335).await.unwrap();
		assert!(tile.is_some());
	}

	#[tokio::test]
	async fn test_from_vpl_with_pipeline() {
		// Test a VPL with multiple pipeline operations
		let vpl = r#"from_container filename="berlin.mbtiles" | filter level_min=5 level_max=10"#;
		let reader = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		// Verify metadata reflects the zoom filter
		let metadata = reader.metadata();
		assert_eq!(metadata.min_zoom, 5);
		assert_eq!(metadata.max_zoom, 10);
	}

	#[tokio::test]
	async fn test_from_vpl_tile_retrieval() {
		// Test that we can retrieve tiles through VPL
		let vpl = r#"from_container filename="berlin.mbtiles""#;
		let reader = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		// Get a tile that should exist
		let tile = reader.get_tile(5, 17, 10).await.unwrap();
		assert_eq!(tile.unwrap().len(), 192108);
	}

	#[tokio::test]
	async fn test_from_vpl_tilejson() {
		// Test that TileJSON works with VPL sources
		let vpl = r#"from_container filename="berlin.mbtiles""#;
		let reader = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		let tile_json = reader.tile_json();
		assert_eq!(tile_json.version, "3.0");
		assert_relative_eq!(tile_json.minzoom, 0.0);
		assert_relative_eq!(tile_json.maxzoom, 14.0);
		assert!(tile_json.vector_layers.is_some());
	}

	#[tokio::test]
	async fn test_from_vpl_invalid_syntax() {
		// Test that invalid VPL returns an error
		let vpl = r"invalid vpl syntax here";
		let result = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_from_vpl_nonexistent_file() {
		// Test that referencing a non-existent file returns an error
		let vpl = r#"from_container filename="nonexistent.mbtiles""#;
		let result = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_from_vpl_source_type() {
		// Test that source_type works correctly for VPL sources
		let vpl = r#"from_container filename="berlin.mbtiles""#;
		let reader = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		let source_type = reader.source_type();
		assert_eq!(source_type.kind(), "processor");
		assert!(source_type.input().is_some());
	}

	#[tokio::test]
	async fn test_convert_to() {
		// Create a temp output file path
		let output_path = std::env::temp_dir().join("test_convert_to.versatiles");

		// Open a tile source
		let source = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Convert to versatiles format
		let result = source
			.convert_to(output_path.to_str().unwrap().to_string(), None, None, None)
			.await;

		// Should succeed
		assert!(result.is_ok(), "Conversion should succeed");

		// Verify output file exists and has content
		assert!(output_path.exists(), "Output file should exist");
		let metadata = std::fs::metadata(&output_path).unwrap();
		assert!(metadata.len() > 0, "Output file should not be empty");

		// Clean up
		let _ = std::fs::remove_file(&output_path);
	}

	#[tokio::test]
	async fn test_convert_to_with_options() {
		// Create a temp output file path
		let output_path = std::env::temp_dir().join("test_convert_to_with_options.versatiles");

		// Open a tile source
		let source = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();

		// Convert with options (zoom filter)
		let options = ConvertOptions {
			min_zoom: Some(5),
			max_zoom: Some(10),
			bbox: None,
			bbox_border: None,
			compress: Some("gzip".to_string()),
			flip_y: None,
			swap_xy: None,
			writer_options: None,
			ssh_identity: None,
			cache_dir: None,
			resume: None,
		};

		let result = source
			.convert_to(output_path.to_str().unwrap().to_string(), Some(options), None, None)
			.await;

		// Should succeed
		assert!(result.is_ok(), "Conversion with options should succeed");

		// Verify output file exists
		assert!(output_path.exists(), "Output file should exist");

		// Clean up
		let _ = std::fs::remove_file(&output_path);
	}

	#[tokio::test]
	async fn test_convert_to_vpl_source() {
		// Create a temp output file path
		let output_path = std::env::temp_dir().join("test_convert_to_vpl.versatiles");

		// Create a VPL source
		let vpl = r#"from_container filename="berlin.mbtiles""#;
		let source = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();

		// Try to convert
		source
			.convert_to(output_path.to_str().unwrap().to_string(), None, None, None)
			.await
			.unwrap();

		// Clean up
		let _ = std::fs::remove_file(&output_path);
	}

	// ── from_pipeline: JSON-based pipeline construction ──────────────────

	#[tokio::test]
	async fn test_from_pipeline_valid_json() {
		// Build a single-step pipeline equivalent to:
		//   from_container filename="berlin.mbtiles"
		let steps_json = r#"[
			{
				"name": "from_container",
				"params": { "filename": "berlin.mbtiles" }
			}
		]"#;
		let source = TileSource::from_pipeline(steps_json.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();
		assert_ne!(source.metadata().tile_format, "");
	}

	#[tokio::test]
	async fn test_from_pipeline_invalid_json_bubbles_error() {
		let result = TileSource::from_pipeline("not valid json".to_string(), Some("../testdata".to_string()), None).await;
		let Err(err) = result else {
			panic!("expected error for invalid JSON");
		};
		assert!(err.reason.contains("Invalid pipeline JSON"), "{}", err.reason);
	}

	#[tokio::test]
	async fn test_from_pipeline_empty_array_fails_build() {
		// Empty pipeline should fail when PipelineReader tries to build.
		let result = TileSource::from_pipeline("[]".to_string(), Some("../testdata".to_string()), None).await;
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn test_from_pipeline_with_numeric_and_bool_params() {
		// Exercises step_to_node's Number/Bool branches by constructing a
		// nested pipeline with a `filter` operation on top of a source.
		let steps_json = r#"[
			{
				"name": "from_container",
				"params": { "filename": "berlin.mbtiles" }
			},
			{
				"name": "filter",
				"params": { "level_min": 0, "level_max": 3 }
			}
		]"#;
		let source = TileSource::from_pipeline(steps_json.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();
		assert!(source.metadata().max_zoom <= 3);
	}

	#[tokio::test]
	async fn test_from_pipeline_array_param_with_mixed_types() {
		// `from_merged_vector` wraps multiple sources in `sources` — exercises
		// the nested-sources branch of step_to_node.
		let steps_json = r#"[
			{
				"name": "from_merged_vector",
				"params": {},
				"sources": [
					[
						{ "name": "from_container", "params": { "filename": "berlin.mbtiles" } }
					],
					[
						{ "name": "from_container", "params": { "filename": "berlin.pmtiles" } }
					]
				]
			}
		]"#;
		let source = TileSource::from_pipeline(steps_json.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();
		assert_ne!(source.metadata().tile_format, "");
	}

	// ── SourceType getters across all three kinds ────────────────────────

	#[tokio::test]
	async fn test_source_type_container_fields() {
		let reader = TileSource::from_path("../testdata/berlin.mbtiles".to_string(), None)
			.await
			.unwrap();
		let st = reader.source_type();
		assert_eq!(st.kind(), "container");
		assert_ne!(st.name(), "");
		assert!(st.uri().is_some(), "container should expose its file path");
		assert!(st.input().is_none(), "container has no input");
		assert!(st.inputs().is_none(), "container has no inputs");
	}

	#[tokio::test]
	async fn test_source_type_processor_fields() {
		// Applying a filter wraps the container in a Processor.
		let vpl = r#"from_container filename="berlin.mbtiles" | filter level_min=3"#;
		let source = TileSource::from_vpl(vpl.to_string(), Some("../testdata".to_string()), None)
			.await
			.unwrap();
		let st = source.source_type();
		assert_eq!(st.kind(), "processor");
		assert_ne!(st.name(), "");
		assert!(st.uri().is_none(), "processor has no URI");
		assert!(st.input().is_some(), "processor must expose its input");
		assert!(st.inputs().is_none(), "processor has a single input, not inputs");
	}

	/// Direct round-trip through the SourceType napi wrapper for the Composite
	/// variant. Constructs a RustSourceType::Composite in-process and checks
	/// that the napi getters surface its fields. `from_vpl` can't produce a
	/// top-level Composite because PipelineReader always wraps its operation
	/// as a Processor at the top level.
	#[test]
	fn test_source_type_composite_napi_getters() {
		let c1 = versatiles_container::SourceType::new_container("mbtiles", "a.mbtiles");
		let c2 = versatiles_container::SourceType::new_container("pmtiles", "b.pmtiles");
		let composite = versatiles_container::SourceType::new_composite("stacked", &[c1.clone(), c2.clone()]);
		let napi = SourceType::from(composite);
		assert_eq!(napi.kind(), "composite");
		assert_eq!(napi.name(), "stacked");
		assert!(napi.uri().is_none());
		assert!(napi.input().is_none());
		let ins = napi.inputs().expect("composite exposes inputs");
		assert_eq!(ins.len(), 2);
		assert_eq!(ins[0].kind(), "container");
		assert_eq!(ins[1].kind(), "container");
		// Exercise the `From<Arc<RustSourceType>>` impl path.
		let napi_from_arc: SourceType = Arc::clone(&c1).into();
		assert_eq!(napi_from_arc.kind(), "container");
	}
}
