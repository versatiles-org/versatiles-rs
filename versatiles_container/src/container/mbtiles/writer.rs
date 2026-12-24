//! Write tiles and metadata into an `MBTiles` (`SQLite`) database.
//!
//! The `MBTilesWriter` builds an `MBTiles` container compatible with the
//! [Mapbox MBTiles 1.3 specification](https://github.com/mapbox/mbtiles-spec).
//! It writes both the `tiles` and `metadata` tables, ensuring proper
//! coordinate flipping (XYZ → TMS), and creates required indices.
//!
//! ## Supported formats
//! - Raster tiles: `png`, `jpg`, `webp` (uncompressed)
//! - Vector tiles: `pbf` (gzipped MVT)
//!
//! ## Directory structure and schema
//! The database schema consists of:
//! - `metadata` — key-value pairs describing the dataset
//! - `tiles` — containing columns `(zoom_level, tile_column, tile_row, tile_data)`
//!
//! Coordinates are stored in the **TMS layout**, meaning that the Y coordinate
//! is flipped from the XYZ input (`tile_row = 2^z - 1 - y`).
//!
//! ## Requirements
//! - The destination path **must be absolute** and writable.
//! - The combination of format and compression must match the supported table above.
//! - All tiles must share the same format and compression.
//!
//! ## Example
//! ```rust,no_run
//! use versatiles_container::*;
//! use versatiles_core::*;
//! use std::path::Path;
//! use anyhow::Result;
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//!     // Read any existing source (e.g. PMTiles, Directory)
//!     let runtime = TilesRuntime::default();
//!     let source_path = Path::new("/absolute/path/to/berlin.pmtiles");
//!     let mut reader = PMTilesReader::open(&source_path, runtime.clone()).await?;
//!
//!     // Write to an MBTiles file
//!     let out_file = std::env::temp_dir().join("berlin.mbtiles");
//!     MBTilesWriter::write_to_path(&mut reader, &out_file, runtime).await?;
//!     Ok(())
//! }
//! ```

use std::{fs::remove_file, path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use futures::lock::Mutex;
use r2d2::Pool;
use rusqlite::params;
use versatiles_core::{Blob, TileCoord, json::JsonObject};
use versatiles_derive::context;

use super::SqliteConnectionManager;
use crate::{TileSource, TileSourceTraverseExt, TilesRuntime, TilesWriter, Traversal};

/// Writer for `MBTiles` (`SQLite`) containers.
///
/// Creates a new `SQLite` database, initializes the `tiles` and `metadata` tables,
/// and writes all tile blobs and associated metadata from a `TilesReader`.
/// Each tile is stored as one record with XYZ coordinates flipped to TMS indexing.
///
/// This writer ensures `MBTiles` compatibility and writes a minimal, valid dataset
/// ready for use in tools such as `MapLibre`, Mapbox GL, or GDAL.
pub struct MBTilesWriter {
	pool: Pool<SqliteConnectionManager>,
}

impl MBTilesWriter {
	/// Create a new `MBTiles` writer at the specified path.
	///
	/// If a file already exists, it is removed. The method initializes a new `SQLite` database,
	/// creates the `tiles` and `metadata` tables, and adds a unique index on tile coordinates.
	///
	/// # Errors
	/// Returns an error if the file cannot be removed, the database cannot be opened,
	/// or the schema creation fails.
	#[context("creating MBTilesWriter for '{}'", path.display())]
	fn new(path: &Path) -> Result<Self> {
		if path.exists() {
			remove_file(path)?;
		}
		let manager = SqliteConnectionManager::file(path);
		let pool = super::build_pool(manager)?;

		pool.get()?.execute_batch(
			"CREATE TABLE metadata (name TEXT, value TEXT, UNIQUE (name));
			CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, UNIQUE (zoom_level, tile_column, tile_row));
			CREATE UNIQUE INDEX tile_index on tiles (zoom_level, tile_column, tile_row);",
		)?;

		Ok(MBTilesWriter { pool })
	}

	/// Add multiple tiles to the `MBTiles` file within a single transaction.
	///
	/// Converts tile coordinates from XYZ to TMS indexing (`tile_row = 2^z - 1 - y`)
	/// before insertion, ensuring `MBTiles` compatibility.
	///
	/// # Errors
	/// Returns an error if the transaction or any insertion fails.
	#[context("adding {} tiles to MBTiles database", tiles.len())]
	fn add_tiles(&mut self, tiles: &Vec<(TileCoord, Blob)>) -> Result<()> {
		let mut conn = self.pool.get()?;
		let transaction = conn.transaction()?;
		for (c, blob) in tiles {
			let mut tms = *c;
			tms.flip_y();
			transaction.execute(
				"INSERT INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
				params![tms.level, tms.x, tms.y, blob.as_slice()],
			)?;
		}
		transaction.commit()?;
		Ok(())
	}

	/// Insert or replace a metadata key-value pair in the `MBTiles` database.
	///
	/// Used to populate the `metadata` table with dataset information such as
	/// bounds, minzoom, maxzoom, and format.
	///
	/// # Errors
	/// Returns an error if the statement execution fails.
	#[context("setting metadata key '{}' = '{}'", name, value)]
	fn set_metadata(&self, name: &str, value: &str) -> Result<()> {
		self.pool.get()?.execute(
			"INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)",
			params![name, value],
		)?;
		Ok(())
	}
}

#[async_trait]
impl TilesWriter for MBTilesWriter {
	fn supports_data_writer() -> bool {
		false
	}

	/// Write all tiles and metadata from the given reader into an `MBTiles` file.
	///
	/// This method:
	/// - Creates a new `SQLite` database at `path` (removing any existing file).
	/// - Inserts metadata such as bounds, zoom range, and vector layers.
	/// - Writes all tiles from `reader`, flipping coordinates from XYZ to TMS.
	/// - Enforces MBTiles-compatible format and compression combinations.
	///
	/// # Errors
	/// Returns an error if writing fails, if an unsupported format/compression is used,
	/// or if database insertion encounters an error.
	#[context("writing MBTiles to '{}'", path.display())]
	async fn write_to_path(reader: &dyn TileSource, path: &Path, runtime: TilesRuntime) -> Result<()> {
		let writer = MBTilesWriter::new(path)?;

		let metadata = reader.metadata().clone();

		// MBTiles accepts exactly one compression per format, and recompressing
		// is lossless, so adapt rather than refuse — the alternative is telling
		// the user to re-run with a `--compress` value we could have chosen.
		let (format, compression) = super::required_encoding(*metadata.tile_format())?;
		if metadata.tile_compression() != &compression {
			log::info!(
				"recompressing {} tiles from {} to {compression}, which is what MBTiles stores",
				metadata.tile_format(),
				metadata.tile_compression()
			);
		}

		writer.set_metadata("format", format)?;
		writer.set_metadata("type", "baselayer")?;
		writer.set_metadata("version", "3.0")?;

		let tilejson = reader.tilejson();
		// Fall back to pyramid-derived values when the tilejson doesn't carry them.
		let pyramid = reader.tile_pyramid().await.ok();
		let bounds = tilejson
			.bounds
			.or_else(|| pyramid.as_ref().and_then(|p| p.geo_extent()));
		if let Some(bbox) = bounds {
			writer.set_metadata(
				"bounds",
				&format!("{},{},{},{}", bbox.x_min, bbox.y_min, bbox.x_max, bbox.y_max),
			)?;
		}

		let center = tilejson
			.center
			.or_else(|| pyramid.as_ref().and_then(|p| p.geo_center()));
		if let Some(center) = center {
			writer.set_metadata("center", &format!("{},{},{}", center.0, center.1, center.2))?;
		}

		if let Some(zoom_min) = tilejson.zoom_min() {
			writer.set_metadata("minzoom", &zoom_min.to_string())?;
		}

		if let Some(zoom_max) = tilejson.zoom_max() {
			writer.set_metadata("maxzoom", &zoom_max.to_string())?;
		}

		if let Some(vector_layers) = tilejson.as_object().get("vector_layers") {
			writer.set_metadata(
				"json",
				&JsonObject::from(vec![("vector_layers", vector_layers)]).stringify(),
			)?;
		}

		// Not a field of the MBTiles spec, which has no place for what the
		// pixels of a tile mean. Without it, elevation tiles read back from
		// an MBTiles file are an image like any other, and nothing downstream
		// knows to keep their heights intact.
		if let Some(tile_schema) = &tilejson.tile_schema {
			writer.set_metadata("tile_schema", tile_schema.as_str())?;
		}

		for key in [
			"name",
			"attribution",
			"author",
			"type",
			"description",
			"version",
			"license",
		] {
			if let Some(value) = tilejson.str(key) {
				writer.set_metadata(key, value)?;
			}
		}

		let writer_mutex = Arc::new(Mutex::new(writer));
		let tile_compression = compression;

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				|_bbox, stream| {
					let writer_mutex = Arc::clone(&writer_mutex);
					Box::pin(async move {
						let mut writer = writer_mutex.lock().await;
						stream
							.map_parallel_try(move |_coord, tile| tile.into_blob(&tile_compression))
							.unwrap_results()
							.for_each_buffered_try(4096, |v| writer.add_tiles(&v))
							.await?;
						Ok(())
					})
				},
				runtime.clone(),
			)
			.await?;

		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use assert_fs::NamedTempFile;
	use versatiles_core::{TileCompression, TileFormat, TilePyramid};

	use super::*;
	use crate::{MBTilesReader, MockReader, MockWriter, TileSourceMetadata};

	#[tokio::test]
	async fn read_write() -> Result<()> {
		let mock_reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(5),
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Gzip, Traversal::ANY, None),
		)?;

		let filename = NamedTempFile::new("temp.mbtiles")?;
		MBTilesWriter::write_to_path(&mock_reader, &filename, TilesRuntime::default()).await?;

		let reader = MBTilesReader::open(&filename, TilesRuntime::default())?;

		MockWriter::write(&reader).await?;

		Ok(())
	}

	/// The secondary point of #228: uncompressed MVT used to be refused, telling
	/// the user to re-run with a `--compress` value the writer could have picked
	/// itself. Recompressing is lossless, so it adapts instead.
	#[tokio::test]
	async fn uncompressed_mvt_is_gzipped_rather_than_refused() -> Result<()> {
		let file = NamedTempFile::new("uncompressed_mvt.mbtiles")?;
		let reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;

		MBTilesWriter::write_to_path(&reader, file.path(), TilesRuntime::default()).await?;

		// MBTiles stores vector tiles gzipped, so that is what comes back.
		let written = MBTilesReader::open(file.path(), TilesRuntime::default())?;
		assert_eq!(written.metadata().tile_compression(), &TileCompression::Gzip);
		assert_eq!(written.metadata().tile_format(), &TileFormat::MVT);
		Ok(())
	}

	/// The tile schema survives the trip through an MBTiles file. Without it,
	/// elevation tiles came back as an image like any other, and converting
	/// them on encoded them with loss.
	#[tokio::test]
	async fn the_tile_schema_is_stored_and_read_back() -> Result<()> {
		use versatiles_core::TileSchema;

		let file = NamedTempFile::new("dem.mbtiles")?;
		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		reader.tilejson_mut().tile_schema = Some(TileSchema::RasterDEMMapbox);

		MBTilesWriter::write_to_path(&reader, file.path(), TilesRuntime::default()).await?;

		let written = MBTilesReader::open(file.path(), TilesRuntime::default())?;
		assert_eq!(written.tilejson().tile_schema, Some(TileSchema::RasterDEMMapbox));
		Ok(())
	}

	/// The credits survive too: leaving them out breaks the licence of the data.
	#[tokio::test]
	async fn the_attribution_is_stored_and_read_back() -> Result<()> {
		let file = NamedTempFile::new("attribution.mbtiles")?;
		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		reader.tilejson_mut().set_string("attribution", "© Test")?;

		MBTilesWriter::write_to_path(&reader, file.path(), TilesRuntime::default()).await?;

		let written = MBTilesReader::open(file.path(), TilesRuntime::default())?;
		assert_eq!(written.tilejson().str("attribution"), Some("© Test"));
		Ok(())
	}

	/// A schema this version does not know comes back as it went in.
	#[tokio::test]
	async fn a_schema_this_version_does_not_know_is_stored_and_read_back() -> Result<()> {
		use versatiles_core::TileSchema;

		let file = NamedTempFile::new("custom.mbtiles")?;
		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		reader.tilejson_mut().tile_schema = Some(TileSchema::try_from("acme/imagery@2")?);

		MBTilesWriter::write_to_path(&reader, file.path(), TilesRuntime::default()).await?;

		let written = MBTilesReader::open(file.path(), TilesRuntime::default())?;
		assert_eq!(
			written.tilejson().tile_schema.as_ref().map(TileSchema::as_str),
			Some("acme/imagery@2")
		);
		Ok(())
	}

	/// A format MBTiles cannot store at all must still fail, and say what it takes.
	#[test]
	fn an_unsupported_format_still_fails() {
		let err = super::super::required_encoding(TileFormat::JSON).unwrap_err();
		assert!(
			format!("{err}").contains("supports jpg, png, webp, pbf (mvt) and mlt"),
			"unexpected: {err}"
		);
	}
}
