//! Small TileJSON helpers shared by several operations.

use std::collections::BTreeMap;

use versatiles_container::TileSource;
use versatiles_core::{TileJSON, TileSchema, TileType, VectorLayer, VectorLayers};

/// Declare `layer_name` as the source's only vector layer.
///
/// Vector consumers like QGIS need the TileJSON `vector_layers` entry to know
/// what is in each MVT layer, so every single-layer source has to publish one.
pub fn set_single_vector_layer(
	tilejson: &mut TileJSON,
	layer_name: &str,
	fields: BTreeMap<String, String>,
	minzoom: u8,
	maxzoom: u8,
) {
	let layer = VectorLayer {
		fields,
		description: None,
		minzoom: Some(minzoom),
		maxzoom: Some(maxzoom),
	};
	tilejson.vector_layers = VectorLayers(std::iter::once((layer_name.to_string(), layer)).collect());
}

/// The schema that tiles merged from `sources` have according to what the
/// sources declare, or `None` if it has to be guessed from the layers.
///
/// If all sources agree, that is their schema. Otherwise vector tiles have the
/// schema of their base: of the first source that is neither a
/// [feature](TileSchema::is_feature), which adds a layer to a base without
/// changing its schema, nor `other`. Guessing alone would lose the schema of an
/// extract, whose TileJSON lacks the layers that the area has no data for.
///
/// Images of different schemas have no base, since each tile may come from any
/// of the sources.
pub fn merged_schema(sources: &[Box<dyn TileSource>]) -> Option<TileSchema> {
	let says_something = |schema: &&TileSchema| !matches!(schema, TileSchema::VectorOther | TileSchema::Unknown);
	let declared = || sources.iter().map(|source| source.tilejson().tile_schema.as_ref());

	let first = declared().next()?;
	if declared().all(|schema| schema == first) {
		return first.filter(says_something).cloned();
	}
	if !sources
		.iter()
		.all(|source| source.metadata().tile_format().to_type() == TileType::Vector)
	{
		return None;
	}
	declared()
		.flatten()
		.filter(says_something)
		.find(|schema| !schema.is_feature())
		.cloned()
}
