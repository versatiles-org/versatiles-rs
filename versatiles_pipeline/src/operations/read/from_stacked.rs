//! # from_stacked operation
//!
//! Selects the **first** non‑empty tile from a chain of sources that all
//! share the *same* tile type (raster *or* vector).  Think of it as a
//! “transparent overlay”: the moment a source can deliver a tile for the
//! requested coordinate, downstream sources are ignored for that tile.
//!
//! * Sources are evaluated in the **order** provided in the VPL list.  
//! * No blending occurs – it is a *winner‑takes‑first* strategy.  
//! * All sources must expose the same tile format. Their compressions may
//!   differ: each tile carries its own and is recompressed wherever the output
//!   needs another, and the compression this operation reports is the first
//!   source's.
//!
//! The file provides:
//! 1. [`Args`] – CLI / VPL configuration,  
//! 2. [`Operation`] – the runtime implementation,  
//! 3. Tests that verify error handling and overlay semantics.

use std::sync::Arc;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use futures::{StreamExt, future::join_all, stream};
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, TilesRuntime, Traversal};
use versatiles_core::{TileBBox, TileBBoxMap, TileJSON, TilePyramid, TileStream};
use versatiles_derive::context;

use crate::{
	PipelineFactory,
	helpers::tilejson::merged_schema,
	vpl::{VPLNode, VPLPipeline},
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Overlays several tile sources, taking each tile from the first source that has it.
struct Args {
	/// The sources to stack, in priority order, all with the same format.
	#[vpl(min_sources = 2)]
	sources: Vec<VPLPipeline>,
}

#[derive(Debug)]
/// Implements [`TileSource`] by performing *short‑circuit* look‑ups
/// across multiple sources.
///
/// The struct keeps only metadata (`TileJSON`, `TileSourceMetadata`) in
/// memory; actual tile data are streamed directly from the first source that
/// contains them.
struct Operation {
	metadata: TileSourceMetadata,
	sources: Arc<Vec<Box<dyn TileSource>>>,
	tilejson: TileJSON,
	/// Where a source that cannot deliver its tiles is reported; a stream
	/// cannot carry the error.
	runtime: TilesRuntime,
}

impl Operation {
	#[context("Failed to build from_stacked operation")]
	async fn build(vpl_node: VPLNode, factory: &PipelineFactory) -> Result<Box<dyn TileSource>> {
		let args = Args::from_vpl_node(&vpl_node)?;
		let sources = join_all((0..).zip(args.sources).map(|(i, c)| factory.build_source(c, i)))
			.await
			.into_iter()
			.collect::<Result<Vec<_>>>()?;

		Ok(Box::new(Operation::new(sources, factory.runtime()).await?) as Box<dyn TileSource>)
	}
}

impl Operation {
	#[context("Failed to create from_stacked operation")]
	async fn new(sources: Vec<Box<dyn TileSource>>, runtime: TilesRuntime) -> Result<Operation> {
		ensure!(sources.len() > 1, "must have at least two sources");

		let mut tilejson = TileJSON::merge_all(sources.iter().map(|s| s.tilejson()))?;
		let parameters = sources.first().expect("already ensured sources.len() > 1").metadata();
		let tile_format = *parameters.tile_format();
		let tile_compression = *parameters.tile_compression();

		let mut pyramid = TilePyramid::new_empty();
		let mut traversal = Traversal::default();

		for source in &sources {
			let metadata = source.metadata();
			traversal.intersect(metadata.traversal())?;
			let src_pyramid = source.tile_pyramid().await?;
			pyramid.union(src_pyramid.as_ref());

			ensure!(
				*metadata.tile_format() == tile_format,
				"all sources must have the same tile format"
			);
		}

		let preferred_traversal = super::gathering::preferred_traversal(&sources, &traversal);
		let mut metadata = TileSourceMetadata::new(tile_format, tile_compression, traversal, Some(pyramid));
		if let Some(preferred) = preferred_traversal {
			metadata.set_preferred_traversal(preferred);
		}
		tilejson.tile_schema = merged_schema(&sources);
		metadata.update_tilejson(&mut tilejson);
		// `merge_all` leaves this field alone. If the sources differ, or one does
		// not say, there is no size that is known to hold for every tile.
		let tile_size = sources.first().and_then(|source| source.tilejson().tile_size);
		tilejson.tile_size = tile_size.filter(|_| sources.iter().all(|s| s.tilejson().tile_size == tile_size));

		Ok(Self {
			metadata,
			sources: Arc::new(sources),
			tilejson,
			runtime,
		})
	}
}

#[async_trait]
impl TileSource for Operation {
	/// Reader parameters (format, compression, pyramid) for the overlay result.
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	/// Combined `TileJSON` after merging metadata from all sources.
	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		let source_types: Vec<Arc<SourceType>> = self.sources.iter().map(|s| s.source_type()).collect();
		SourceType::new_composite("from_stacked", &source_types)
	}

	#[context("Failed to get stacked tile coord stream for bbox: {:?}", bbox)]
	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		let refs: Vec<&dyn TileSource> = self.sources.iter().map(|s| s.as_ref() as &dyn TileSource).collect();
		super::gathering::union_tile_coord_streams(&refs, bbox).await
	}

	/// Stream packed tiles intersecting `bbox` using the overlay strategy.
	#[context("Failed to get stacked tile stream for bbox: {:?}", bbox)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("from_stacked::tile_stream {bbox:?}");
		// We need the desired output compression inside the closure, so copy it.
		let format = *self.metadata.tile_format();
		let sources = Arc::clone(&self.sources);
		let runtime = self.runtime.clone();

		// Overlay keeps a single tile per coordinate (first non-empty source wins), so the
		// budget counts one tile per coordinate. Bounded read-ahead caps resident tiles.
		let sub_bboxes: Vec<TileBBox> = bbox.iter_grid(super::gathering::chunk_grid_size(1)).collect();

		Ok(TileStream::from_streams_bounded(
			stream::iter(sub_bboxes).map(move |bbox| {
				let sources = Arc::clone(&sources);
				let runtime = runtime.clone();
				async move {
					let mut tiles = TileBBoxMap::<Option<Tile>>::new_default(bbox).expect("grid cell fits in usize");

					for (index, source) in sources.iter().enumerate() {
						let mut bbox_left = TileBBox::new_empty(bbox.level()).expect("bbox.level() is already a valid zoom");
						for (coord, slot) in tiles.iter() {
							if slot.is_none() {
								bbox_left.insert_coord(&coord).expect("coord is within bbox level");
							}
						}
						if bbox_left.is_empty() {
							continue;
						}

						// A failing source is reported and skipped, so the sources
						// below it still fill the coordinates it would have covered.
						let stream = match source.tile_stream(bbox_left).await {
							Ok(stream) => stream,
							Err(error) => {
								runtime.record_error(&format!("from_stacked reading source {index} in {bbox_left:?}"), &error);
								continue;
							}
						};
						stream
							.for_each(|coord, mut tile| {
								let entry = tiles.get_mut(&coord).expect("coord is within bbox");
								if entry.is_none() {
									match tile.change_format(format, None, None) {
										Ok(()) => *entry = Some(tile),
										Err(error) => {
											runtime.record_error(&format!("from_stacked tile {}", coord.to_json()), &error);
										}
									}
								}
							})
							.await;
					}
					let vec = tiles
						.into_iter()
						.filter_map(|(coord, item)| item.map(|tile| (coord, tile)))
						.collect::<Vec<_>>();
					TileStream::from_vec(vec)
				}
			}),
			super::gathering::READ_AHEAD,
		))
	}
}

crate::operations::macros::define_read_factory!("from_stacked", Args, Operation);
#[cfg(test)]
mod tests {
	use std::sync::LazyLock;

	use versatiles_container::TraversalOrder;
	use versatiles_core::TilePyramid;

	use super::*;
	use crate::helpers::{arrange_tiles, dummy_vector_source::DummyVectorSource};

	static RESULT_PATTERN: LazyLock<Vec<String>> = LazyLock::new(|| {
		vec![
			"🟦 🟦 🟦 🟦 ❌ ❌".to_string(),
			"🟦 🟦 🟦 🟦 ❌ ❌".to_string(),
			"🟦 🟦 🟦 🟦 🟨 🟨".to_string(),
			"🟦 🟦 🟦 🟦 🟨 🟨".to_string(),
			"❌ ❌ 🟨 🟨 🟨 🟨".to_string(),
			"❌ ❌ 🟨 🟨 🟨 🟨".to_string(),
		]
	});

	pub fn check_vector(tile: Tile) -> String {
		let tile = tile.into_vector().unwrap();
		assert_eq!(tile.layers.len(), 1);

		let layer = &tile.layers[0];
		assert_eq!(layer.name, "dummy");
		assert_eq!(layer.features.len(), 1);

		let feature = &layer.features[0].to_feature(layer).unwrap();
		let properties = &feature.properties;

		let filename = properties.get("filename").unwrap().to_string();
		filename[0..filename.len() - 4].to_string()
	}

	pub fn check_image(tile: Tile) -> String {
		use versatiles_image::traits::*;
		let image = tile.into_image().unwrap();
		let pixel = image.average_color();
		match pixel.as_slice() {
			[0, 0, 255] => "🟦".to_string(),
			[255, 255, 0] => "🟨".to_string(),
			_ => panic!("Unexpected pixel color: {pixel:?}"),
		}
	}

	/// Images keep a schema that all of them have. With several there is no
	/// telling which one a tile follows.
	#[rstest::rstest]
	#[case("dem/terrarium", "dem/terrarium", "dem/terrarium")]
	#[case("dem/terrarium", "dem/mapbox", "rgba")]
	#[case("rgb", "rgba", "rgba")]
	#[tokio::test]
	async fn images_keep_a_schema_they_share(
		#[case] first: &str,
		#[case] second: &str,
		#[case] expected: &str,
	) -> Result<()> {
		let source = |schema: &str| format!("from_debug format=png | meta_update schema=\"{schema}\"");
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_stacked [ {}, {} ]", source(first), source(second)))
			.await?;
		assert_eq!(
			op.tilejson()
				.tile_schema
				.as_ref()
				.map(versatiles_core::TileSchema::as_str),
			Some(expected)
		);
		Ok(())
	}

	#[tokio::test]
	async fn test_operation_error() {
		let factory = PipelineFactory::new_dummy();
		let error = |command: &'static str| async {
			assert_eq!(
				factory
					.operation_from_vpl(command)
					.await
					.unwrap_err()
					.chain()
					.last()
					.unwrap()
					.to_string(),
				"must have at least two sources"
			);
		};

		error("from_stacked").await;
		error("from_stacked [ ]").await;
		error("from_stacked [ from_container filename=1.pbf ]").await;
	}

	#[tokio::test]
	async fn test_tilejson() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(
				&[
					"from_stacked [",
					"   from_container filename=\"1.pbf\" | filter bbox=[-11,-12,3,4],",
					"   from_container filename=\"2.pbf\" | filter bbox=[-5,-6,7,8]",
					"]",
				]
				.join(""),
			)
			.await?;

		assert_eq!(
			result.tilejson().to_pretty_lines(100),
			[
				"{",
				"  \"bounds\": [-11, -12, 7, 8],",
				"  \"maxzoom\": 8,",
				"  \"minzoom\": 0,",
				"  \"name\": \"dummy vector source\",",
				"  \"tile_format\": \"application/vnd.mapbox-vector-tile\",",
				"  \"tile_schema\": \"other\",",
				"  \"tile_type\": \"vector\",",
				"  \"tilejson\": \"3.0.0\"",
				"}"
			]
		);

		Ok(())
	}

	#[tokio::test]
	async fn test_operation_vector() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(
				&[
					"from_stacked [",
					"   from_container filename=\"🟦.pbf\" | filter bbox=[-130,-20,20,70],",
					"   from_container filename=\"🟨.pbf\" | filter bbox=[-20,-70,130,20]",
					"]",
				]
				.join(""),
			)
			.await?;

		let bbox = TileBBox::new_full(3)?;

		let tiles = result.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(arrange_tiles(tiles, check_vector), *RESULT_PATTERN);

		Ok(())
	}

	#[tokio::test]
	async fn test_operation_image() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let result = factory
			.operation_from_vpl(
				&[
					"from_stacked [",
					"   from_container filename=\"00f.png\" | filter bbox=[-130,-20,20,70],",
					"   from_container filename=\"ff0.png\" | filter bbox=[-20,-70,130,20]",
					"]",
				]
				.join(""),
			)
			.await?;

		let bbox = TileBBox::new_full(3)?;

		let tiles = result.tile_stream(bbox).await?.to_vec().await;
		assert_eq!(arrange_tiles(tiles, check_image), *RESULT_PATTERN);

		Ok(())
	}

	#[tokio::test]
	async fn test_traversal_orders_overlay() {
		use crate::operations::read::from_container::operation_from_reader;

		let mut src1 = DummyVectorSource::new(&[], Some(TilePyramid::new_full_up_to(8)));
		let mut src2 = DummyVectorSource::new(&[], Some(TilePyramid::new_full_up_to(8)));

		src1.set_traversal(Traversal::new_any_size(1, 16).unwrap());
		src2.set_traversal(Traversal::new(TraversalOrder::PMTiles, 4, 256).unwrap());

		let op = Operation::new(
			vec![
				operation_from_reader(Box::new(src1)),
				operation_from_reader(Box::new(src2)),
			],
			TilesRuntime::new_silent(),
		)
		.await
		.unwrap();

		assert_eq!(
			*op.metadata().traversal(),
			Traversal::new(TraversalOrder::PMTiles, 4, 16).unwrap()
		);
	}

	/// An overview in a stack is read depth-first, so that it builds every
	/// block once. The stack used to drop that preference, and the overview was
	/// read lowest zoom first, building everything several times.
	#[tokio::test]
	async fn an_overview_in_a_stack_is_read_in_the_order_it_prefers() -> Result<()> {
		let color = "from_color color=FF0000 format=png tile_size=256";
		let stack = |overview: &str| {
			format!("from_stacked [ {color} | filter level_min=5 level_max=5 {overview}, {color} | filter level_max=2 ]")
		};
		let factory = PipelineFactory::new_dummy();

		let op = factory.operation_from_vpl(&stack("| raster_overview")).await?;
		assert_eq!(
			op.metadata().preferred_traversal(),
			Some(&Traversal::new(TraversalOrder::DepthFirst, 16, 16)?)
		);
		assert!(op.metadata().traversal().is_any(), "it is only a preference");

		let op = factory.operation_from_vpl(&stack("")).await?;
		assert_eq!(op.metadata().preferred_traversal(), None);
		Ok(())
	}

	/// Without a declared size, `convert` reads the lowest tile to measure it.
	/// Of an overview, that is the whole pyramid, before the first tile is
	/// written, and the stack dropped the size its sources declare.
	#[rstest::rstest]
	#[case::same(
		"from_color format=png tile_size=256",
		"from_color format=png tile_size=256",
		Some(256)
	)]
	#[case::different("from_color format=png tile_size=256", "from_color format=png tile_size=512", None)]
	#[case::none("from_debug format=mvt", "from_debug format=mvt", None)]
	#[tokio::test]
	async fn a_tile_size_all_sources_declare_is_kept(
		#[case] first: &str,
		#[case] second: &str,
		#[case] expected: Option<u16>,
	) -> Result<()> {
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_stacked [ {first}, {second} ]"))
			.await?;
		assert_eq!(op.tilejson().tile_size.map(|size| size.size()), expected);
		Ok(())
	}

	/// A source whose `tile_stream` fails used to panic the stream; it is
	/// reported to the runtime, and the sources below it still fill in.
	#[tokio::test]
	async fn a_failing_source_is_reported_to_the_runtime() -> Result<()> {
		use crate::operations::read::from_container::operation_from_reader;

		let mut src1 = DummyVectorSource::new(&[("a", &[&[("k", "1")]])], Some(TilePyramid::new_full_up_to(1)));
		src1.set_failing_streams();
		let src2 = DummyVectorSource::new(&[("a", &[&[("k", "2")]])], Some(TilePyramid::new_full_up_to(1)));
		let runtime = TilesRuntime::new_silent();

		let op = Operation::new(
			vec![
				operation_from_reader(Box::new(src1)),
				operation_from_reader(Box::new(src2)),
			],
			runtime.clone(),
		)
		.await?;

		let tiles = op.tile_stream(TileBBox::new_full(1)?).await?.to_vec().await;
		assert_eq!(tiles.len(), 4);
		assert_eq!(runtime.error_count(), 1);
		Ok(())
	}
}
