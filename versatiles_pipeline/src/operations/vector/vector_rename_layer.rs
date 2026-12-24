use anyhow::{Result, ensure};
use versatiles_container::TileSource;
use versatiles_core::{TileCoord, TileJSON};
use versatiles_derive::context;
use versatiles_geometry::vector_tile::VectorTile;

use crate::{
	PipelineFactory,
	operations::transform::{AsTileTransform, VectorTransform},
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Renames a layer of vector tiles.
///
/// The layer gets its new name in the tiles and in the `vector_layers` of the
/// metadata. Its features, properties and zoom range stay as they are.
///
/// A name that another layer already has is refused. To put two layers together,
/// rename the layer in a source of its own and use `from_merged_vector`.
///
/// The tile schema stays the one the source declares. If the new name makes the
/// tiles follow another one, set it with `meta_update`:
///
/// ```vpl
/// from_container filename="hillshade.versatiles"
///   | vector_rename_layer from="hillshade-vectors" to="hillshade"
///   | meta_update schema="versatiles/hillshade@1.0"
/// ```
struct Args {
	/// Name of the layer to rename.
	#[vpl(layer_of_source)]
	from: String,

	/// New name of the layer, which no other layer may have.
	#[vpl(new_layer)]
	to: String,
}

#[derive(Debug)]
struct Runner {
	from: String,
	to: String,
}

impl VectorTransform for Runner {
	const TAG: &'static str = "vector_rename_layer";

	#[context("Failed to rename layer '{}' to '{}'", self.from, self.to)]
	fn run(&self, _coord: &TileCoord, mut tile: VectorTile) -> Result<Option<VectorTile>> {
		// The metadata was checked already, but need not list every layer.
		ensure!(
			tile.layers.iter().all(|layer| layer.name != self.to),
			"the tile already has a layer '{}'",
			self.to
		);
		for layer in &mut tile.layers {
			if layer.name == self.from {
				layer.name.clone_from(&self.to);
			}
		}
		Ok(Some(tile))
	}

	fn update_tilejson(&self, tilejson: &mut TileJSON) {
		let layers = &mut tilejson.vector_layers.0;
		if let Some(layer) = layers.remove(&self.from) {
			layers.insert(self.to.clone(), layer);
		}
	}
}

impl Runner {
	#[context("Building vector_rename_layer operation in VPL node {:?}", vpl_node.name)]
	async fn build_transform(
		vpl_node: VPLNode,
		source: &dyn TileSource,
		_factory: &PipelineFactory,
	) -> Result<AsTileTransform<Runner>> {
		let Args { from, to } = Args::from_vpl_node(&vpl_node)?;
		ensure!(!to.is_empty(), "the new name of layer '{from}' is empty");
		ensure!(from != to, "the layer '{from}' already has this name");

		let layers = &source.tilejson().vector_layers;
		ensure!(
			layers.find(&to).is_none(),
			"cannot rename layer '{from}' to '{to}': there already is a layer '{to}'"
		);
		if layers.find(&from).is_none() {
			// Not an error, since the metadata may lack layers the tiles have.
			log::warn!(
				"vector_rename_layer: the metadata lists no layer '{from}', only: {}",
				layers.layer_ids().join(", ")
			);
		}
		Ok(AsTileTransform(Runner { from, to }))
	}
}

crate::operations::macros::define_transform_factory!("vector_rename_layer", Args, Runner, requires: Vector, per_tile);

#[cfg(test)]
mod tests {
	use pretty_assertions::assert_eq;
	use rstest::rstest;
	use versatiles_core::TileBBox;

	use super::*;
	use crate::helpers::assert_tiles_valid;

	async fn build(vpl: &str) -> Result<Box<dyn TileSource>> {
		PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_debug format=mvt | {vpl}"))
			.await
	}

	async fn tiles(source: &dyn TileSource) -> Result<Vec<VectorTile>> {
		let stream = source.tile_stream(TileBBox::new_full(1)?).await?;
		let mut tiles = stream.to_vec().await;
		tiles.sort_by_key(|(coord, _)| (coord.y, coord.x));
		tiles.into_iter().map(|(_, tile)| tile.into_vector()).collect()
	}

	/// Only the name changes, in the tiles and in the metadata.
	#[tokio::test]
	async fn nothing_but_the_name_changes() -> Result<()> {
		let before = build("filter level_max=3").await?;
		let after = build("filter level_max=3 | vector_rename_layer from=debug_x to=column").await?;

		let mut expected = tiles(&*before).await?;
		assert_eq!(expected.len(), 4);
		for layer in expected.iter_mut().flat_map(|tile| &mut tile.layers) {
			if layer.name == "debug_x" {
				layer.name = String::from("column");
			}
		}
		assert_eq!(tiles(&*after).await?, expected);

		let mut layers = before.tilejson().vector_layers.clone();
		let layer = layers.0.remove("debug_x").expect("the layer");
		layers.0.insert(String::from("column"), layer);
		assert_eq!(after.tilejson().vector_layers, layers);
		Ok(())
	}

	#[rstest]
	#[case("from=debug_x to=debug_y", "there already is a layer 'debug_y'")]
	#[case("from=debug_x to=debug_x", "already has this name")]
	#[case("from=debug_x to=''", "is empty")]
	#[case("from=debug_x", "'to' is required")]
	#[tokio::test]
	async fn bad_names_are_refused(#[case] args: &str, #[case] reason: &str) {
		let error = build(&format!("vector_rename_layer {args}")).await.unwrap_err();
		assert!(format!("{error:#}").contains(reason), "{error:#}");
	}

	/// The metadata may not list a layer that the tiles have.
	#[test]
	fn a_name_taken_only_in_the_tile_is_refused() -> Result<()> {
		use versatiles_geometry::vector_tile::VectorTileLayer;
		let runner = Runner {
			from: String::from("a"),
			to: String::from("b"),
		};
		let tile =
			|names: &[&str]| VectorTile::new(names.iter().map(|name| VectorTileLayer::new_standard(name)).collect());
		let coord = TileCoord::new(0, 0, 0)?;

		let error = runner.run(&coord, tile(&["a", "b"])).unwrap_err();
		assert!(format!("{error:#}").contains("already has a layer 'b'"), "{error:#}");
		assert_eq!(runner.run(&coord, tile(&["c"]))?, Some(tile(&["c"])));
		Ok(())
	}

	#[tokio::test]
	async fn an_unlisted_layer_changes_nothing() -> Result<()> {
		let before = build("filter level_max=3").await?;
		let after = build("filter level_max=3 | vector_rename_layer from=nope to=column").await?;
		assert_eq!(tiles(&*after).await?, tiles(&*before).await?);
		assert_eq!(after.tilejson().vector_layers, before.tilejson().vector_layers);
		Ok(())
	}

	#[tokio::test]
	async fn output_tiles_pass_mvt_validation() -> Result<()> {
		let op = build("vector_rename_layer from=debug_x to=column").await?;
		assert_tiles_valid(op.tile_stream(TileBBox::new_full(1)?).await?.to_vec().await);
		Ok(())
	}
}
