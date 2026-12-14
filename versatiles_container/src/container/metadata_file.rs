//! Reading the metadata files of the containers that can have several of them.

use anyhow::Result;
use versatiles_core::{Blob, TileJSON};

/// Whether a file of this name, without the extension of its compression,
/// describes the tiles next to it.
pub fn is_metadata_file(name: &str) -> bool {
	matches!(name, "meta.json" | "tiles.json" | "metadata.json")
}

/// Adds what a metadata file says to `tilejson`.
///
/// [`TileJSON::merge`] is made for several sources and leaves it to its caller
/// what the tiles of the result are. The metadata files of one container all
/// describe the same tiles, so the first one that names their schema or their
/// size is right. Their format and type follow from the names of the tiles, so
/// what the file says about those is not needed.
pub fn add_metadata_file(tilejson: &mut TileJSON, blob: &Blob) -> Result<()> {
	let file = TileJSON::try_from_blob_or_default(blob);
	tilejson.merge(&file)?;
	tilejson.tile_schema = tilejson.tile_schema.take().or(file.tile_schema);
	tilejson.tile_size = tilejson.tile_size.or(file.tile_size);
	Ok(())
}

#[cfg(test)]
mod tests {
	use versatiles_core::TileSchema;

	use super::*;

	#[test]
	fn the_schema_and_size_of_the_tiles_are_kept() -> Result<()> {
		let mut tilejson = TileJSON::default();
		for file in [
			r#"{"name":"a"}"#,
			r#"{"name":"b","tile_schema":"dem/terrarium"}"#,
			r#"{"tile_schema":"rgb","tile_size":512}"#,
			"no JSON",
		] {
			add_metadata_file(&mut tilejson, &Blob::from(file))?;
		}
		assert_eq!(tilejson.str("name"), Some("a"));
		assert_eq!(tilejson.tile_schema, Some(TileSchema::RasterDEMTerrarium));
		assert_eq!(tilejson.tile_size.map(|size| size.size()), Some(512));
		Ok(())
	}

	#[test]
	fn metadata_files_are_known_by_name() {
		assert!(
			["meta.json", "tiles.json", "metadata.json"]
				.into_iter()
				.all(is_metadata_file)
		);
		assert!(!is_metadata_file("style.json"));
	}
}
