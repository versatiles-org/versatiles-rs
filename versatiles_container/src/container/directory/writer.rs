//! Write tile data and metadata to a directory pyramid on disk.
//!
//! The writer mirrors the on-disk structure used by the directory reader:
//!
//! ```text
//! <root>/<z>/<x>/<y>.<format>[.<compression>]
//! ```
//!
//! where `<format>` is the tile format (e.g., `png`, `pbf`/`mvt`) and `<compression>` is optional (`br`, `gz`, `zst`).
//! A `TileJSON` file is written as `tiles.json[.<compression>]` using the same **compression** as the tiles.
//!
//! ### Requirements
//! - The output `path` **must be absolute**.
//! - All emitted tiles use the **same format** and **compression** as reported by the source reader's
//!   [`TileSourceMetadata`](crate::TileSourceMetadata).
//! - The directory tree is created as needed.
//!
//! ### Recognized outputs
//! - Tiles at `<z>/<x>/<y>.<ext>[.<br|gz|zst>]` (e.g., `2/3/1.pbf.gz`, `7/21/42.png`).
//! - `TileJSON` at `tiles.json[.<br|gz|zst>]`.
//!
//! ### Example
//! ```rust,no_run
//! use versatiles_container::*;
//! use versatiles_core::*;
//! use std::path::Path;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let runtime = TilesRuntime::default();
//!
//!     // Open any reader, e.g. MBTiles
//!     let mbtiles_path = Path::new("/absolute/path/to/berlin.mbtiles");
//!     let mut reader = MBTilesReader::open(mbtiles_path, runtime.clone())?;
//!
//!     // Choose an absolute output directory
//!     let out_dir = std::env::temp_dir().join("versatiles_demo_out");
//!     DirectoryWriter::write_to_path(&mut reader, &out_dir, runtime).await?;
//!     Ok(())
//! }
//! ```
//!
//! ### Errors
//! Returns errors if the destination path is not absolute, if file I/O fails, or if compression/encoding fails.

use std::{fs, io::ErrorKind, path::Path};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use versatiles_core::{Blob, compression::compress};
use versatiles_derive::context;

use crate::{TileSource, TileSourceTraverseExt, TilesRuntime, TilesWriter, Traversal};

/// Writes a directory-based tile pyramid along with a compressed `TileJSON` (`tiles.json[.<br|gz|zst>]`).
///
/// Tiles are encoded using the format and compression from the source `TilesReader`. The
/// writer creates intermediate directories on demand and preserves the `{z}/{x}/{y}` layout.
pub struct DirectoryWriter {}

impl DirectoryWriter {
	/// Write a `Blob` to `path`, creating missing parent directories.
	///
	/// The write is attempted first and the directory created only if it turns
	/// out to be missing. Testing `parent.exists()` beforehand cost a stat per
	/// tile — 87,381 of them for the 511 directories of a level-8 pyramid — where
	/// this costs none: the common case is one syscall, and the miss costs the
	/// same as the old code did every time.
	///
	/// Two threads can both miss on the same directory; `create_dir_all` treats
	/// an existing directory as success, so that races safely.
	#[context("writing file '{}'", path.display())]
	fn write(path: &Path, blob: &Blob) -> Result<()> {
		match fs::write(path, blob.as_slice()) {
			Ok(()) => Ok(()),
			Err(error) if error.kind() == ErrorKind::NotFound => {
				let parent = path.parent().expect("tile path has parent directory");
				fs::create_dir_all(parent)?;
				fs::write(path, blob.as_slice())?;
				Ok(())
			}
			Err(error) => Err(error.into()),
		}
	}
}

#[async_trait]
impl TilesWriter for DirectoryWriter {
	fn supports_data_writer() -> bool {
		false
	}

	/// Write all tiles and metadata from `reader` into the absolute directory `path`.
	///
	/// * Validates that `path` is absolute.
	/// * Encodes tiles using `reader.parameters().tile_format` and `reader.parameters().tile_compression`.
	/// * Writes `tiles.json[.<compression>]` containing the reader's `TileJSON`, compressed to the same transport layer.
	/// * Creates the `{z}/{x}/{y}` directory structure on demand.
	///
	/// # Errors
	/// Returns an error for non-absolute paths, I/O failures, or encoding/compression errors.
	#[context("writing tiles to directory '{}'", path.display())]
	async fn write_to_path(reader: &dyn TileSource, path: &Path, runtime: TilesRuntime) -> Result<()> {
		ensure!(path.is_absolute(), "path {path:?} must be absolute");

		log::trace!("convert_from");

		let parameters = reader.metadata();
		let tile_format = *parameters.tile_format();

		let extension_format = tile_format.as_extension().to_string();
		let tile_compression = *reader.metadata().tile_compression();
		let extension_compression = tile_compression.as_extension().to_string();

		let tilejson = reader.tilejson();
		let meta_data = compress(tilejson.into(), &tile_compression)?;
		let filename = format!("tiles.json{extension_compression}");
		Self::write(&path.join(filename), &meta_data)?;

		reader
			.traverse_all_tiles(
				&Traversal::ANY,
				move |_bbox, mut stream| {
					let extension_format = extension_format.clone();
					let extension_compression = extension_compression.clone();
					let path = path.to_path_buf();
					Box::pin(async move {
						while let Some(entry) = stream.next().await {
							let (coord, tile) = entry;

							let filename = format!(
								"{}/{}/{}{}{}",
								coord.level, coord.x, coord.y, extension_format, extension_compression
							);

							// Write blob to file
							let blob = tile.into_blob(&tile_compression)?;
							Self::write(&path.join(filename), &blob)?;
						}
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
	use versatiles_core::{TileCompression, TileFormat, TilePyramid, TileSchema, compression::decompress_gzip};

	use super::*;
	use crate::{MOCK_BYTES_PBF, MockReader, TileSourceMetadata};

	/// Tests the functionality of writing tile data to a directory from a mock reader.
	#[tokio::test]
	async fn test_convert_from() -> Result<()> {
		let temp_dir = assert_fs::TempDir::new()?;
		let temp_path = temp_dir.path();

		let mock_reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Gzip, Traversal::ANY, None),
		)?;

		DirectoryWriter::write_to_path(&mock_reader, temp_path, TilesRuntime::default()).await?;

		let load = |filename| {
			let path = temp_path.join(filename);
			path
				.try_exists()
				.unwrap_or_else(|_| panic!("filename {filename} should exist"));
			decompress_gzip(&Blob::from(
				fs::read(path).unwrap_or_else(|_| panic!("filename {filename} should be readable")),
			))
			.unwrap_or_else(|_| panic!("filename {filename} should be gzip compressed"))
		};

		assert_eq!(
			load("tiles.json.gz").as_str(),
			"{\"tilejson\":\"3.0.0\",\"type\":\"dummy\"}"
		);
		assert_eq!(load("0/0/0.pbf.gz").as_slice(), MOCK_BYTES_PBF);
		assert_eq!(load("2/3/3.pbf.gz").as_slice(), MOCK_BYTES_PBF);

		Ok(())
	}

	/// What the tiles hold and how large they are is read back: without its
	/// schema, an elevation tileset is only images.
	#[tokio::test]
	async fn the_schema_and_size_of_the_tiles_survive_a_round_trip() -> Result<()> {
		use crate::{DirectoryReader, TileSource};

		let mut source = MockReader::new_mock(
			TilePyramid::new_full_up_to(2),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		source.tilejson_mut().tile_schema = Some(TileSchema::RasterDEMTerrarium);
		source.tilejson_mut().set_tile_size(512)?;

		let dir = assert_fs::TempDir::new()?;
		DirectoryWriter::write_to_path(&source, dir.path(), TilesRuntime::default()).await?;
		let reader = DirectoryReader::open(dir.path(), TilesRuntime::default())?;
		assert_eq!(reader.tilejson().tile_schema, Some(TileSchema::RasterDEMTerrarium));
		assert_eq!(reader.tilejson().tile_size.map(|size| size.size()), Some(512));
		Ok(())
	}

	/// Every compression the writer can produce is read back, metadata included.
	///
	/// The metadata half is the part worth asserting: `tiles.json` is written
	/// under the tile compression's own extension, and a reader that knows only
	/// some of those extensions does not fail on the rest — it ignores the file
	/// and hands back an empty `TileJSON`.
	#[tokio::test]
	async fn every_compression_survives_a_round_trip() -> Result<()> {
		use crate::{DirectoryReader, TileSource};

		for tile_compression in [
			TileCompression::Uncompressed,
			TileCompression::Gzip,
			TileCompression::Brotli,
			TileCompression::Zstd,
		] {
			let mock_reader = MockReader::new_mock(
				TilePyramid::new_full_up_to(2),
				TileSourceMetadata::new(TileFormat::MVT, tile_compression, Traversal::ANY, None),
			)?;

			let temp_dir = assert_fs::TempDir::new()?;
			DirectoryWriter::write_to_path(&mock_reader, temp_dir.path(), TilesRuntime::default()).await?;

			let reader = DirectoryReader::open(temp_dir.path(), TilesRuntime::default())?;
			assert_eq!(reader.metadata().tile_compression(), &tile_compression);
			// Not compared to the source's `TileJSON`: the reader fills in the
			// bounds it found while scanning. `type` comes from the file alone.
			assert!(
				reader.tilejson().stringify().contains("\"type\":\"dummy\""),
				"the tilejson written as tiles.json{} should come back, got {}",
				tile_compression.as_extension(),
				reader.tilejson().stringify()
			);
		}

		Ok(())
	}
}
