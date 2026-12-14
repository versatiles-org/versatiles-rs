//! How large the tiles of a source are, whether it says so or not.

use anyhow::Result;
use versatiles_container::TileSource;
use versatiles_core::TileSize;

/// The size of the tiles of `source`: the one it declares, or else the one
/// measured on one of its tiles, which costs reading that tile.
///
/// Not every container declares one: MBTiles files don't, and neither does
/// Mapterhorn's planet.
///
/// `None` if nothing is declared and nothing could be measured, for example
/// because the tiles are not square tiles of 256 or 512 px.
pub async fn source_tile_size(source: &dyn TileSource) -> Result<Option<TileSize>> {
	match source.tilejson().tile_size {
		Some(size) => Ok(Some(size)),
		None => source.measure_tile_size().await,
	}
}
