//! Tests which operations pass a [`ReadPlan`](versatiles_container::ReadPlan)
//! on, and that each of them requests from its source what the plan announces.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures::future::BoxFuture;
use rstest::rstest;
use versatiles_container::{
	DataLocation, ReadPlan, TileSource, TileSourceTraverseExt, TilesRuntime, Traversal,
	testing::{PlanLog, PlanRecorder},
};
use versatiles_core::{TileBBox, TileFormat, TilePyramid};

use crate::{
	PipelineFactory, PipelineReader,
	helpers::{dummy_image_source::DummyImageSource, dummy_vector_source::DummyVectorSource},
};

/// Builds `vpl`, whose sources have the levels 0 to 5. Returns it with the log
/// of the source named `recorded`; others are masks and the like.
async fn open(vpl: &str, runtime: TilesRuntime) -> Result<(PipelineReader, PlanLog)> {
	let recorded: Arc<Mutex<Option<PlanLog>>> = Arc::default();
	let recorded2 = Arc::clone(&recorded);
	let create_reader =
		move |location: DataLocation, _: Option<std::path::PathBuf>| -> BoxFuture<Result<Box<dyn TileSource>>> {
			let recorded = Arc::clone(&recorded2);
			Box::pin(async move {
				let mut name = location.to_string();
				let format = TileFormat::from_filename(&mut name);
				let pyramid = Some(TilePyramid::new_full_up_to(5));
				let source = if format == Some(TileFormat::PNG) {
					DummyImageSource::from_color(&[50, 100, 150], 256, TileFormat::PNG, pyramid)?.into_shared()
				} else {
					DummyVectorSource::new(&[("dummy", &[&[("key", "value")]])], pyramid).into_shared()
				};
				if !name.starts_with("recorded") {
					return Ok(Box::new(source) as Box<dyn TileSource>);
				}
				let (recorder, log) = PlanRecorder::new(source);
				*recorded.lock().unwrap() = Some(log);
				Ok(recorder.boxed())
			})
		};
	let factory = PipelineFactory::new_default(
		DataLocation::from(std::path::PathBuf::new()),
		Box::new(create_reader),
		runtime.clone(),
	);
	let operation = factory.operation_from_vpl(vpl).await?;
	let dir = std::path::PathBuf::new();
	let reader = PipelineReader::from_parts(Arc::from(operation), vec![], "test", dir, runtime).await?;

	let log = recorded.lock().unwrap().take();
	Ok((reader, log.expect("the pipeline has no source named 'recorded'")))
}

/// Builds `vpl`, reads all of it, and returns the log of its recorded source.
async fn read_all(vpl: &str) -> Result<PlanLog> {
	// Measured, as with `--stats`, so that every operation has a wrapper.
	let runtime = TilesRuntime::new_silent();
	runtime.measure_stages();
	let (reader, log) = open(vpl, runtime.clone()).await?;
	reader
		.traverse_all_tiles(
			&Traversal::new_any_size(16, 16)?,
			|_bbox, stream| {
				Box::pin(async move {
					stream.drain_and_count().await;
					Ok(())
				})
			},
			runtime,
		)
		.await?;
	Ok(log)
}

#[rstest]
#[case::from_container("from_container filename='recorded.png'")]
#[case::filter_levels("from_container filename='recorded.png' | filter level_min=2 level_max=4")]
#[case::filter_bbox("from_container filename='recorded.png' | filter bbox=[10,-40,60,20]")]
#[case::filter_mask("from_container filename='recorded.pbf' | filter filename='mask.pbf'")]
#[case::meta_update("from_container filename='recorded.png' | meta_update name='test'")]
#[case::remap_coords(
	"from_container filename='recorded.png' | filter bbox=[10,-40,60,20] | remap_coords flip_y=true swap_xy=true"
)]
#[case::raster_transform("from_container filename='recorded.png' | raster_flatten")]
#[case::vector_transform("from_container filename='recorded.pbf' | vector_filter_layers filter='dummy'")]
#[tokio::test]
async fn an_operation_requests_what_the_plan_announces(#[case] vpl: &str) -> Result<()> {
	assert!(read_all(vpl).await?.assert_kept() > 0);
	Ok(())
}

/// `filter` and `meta_update` request less than they are asked for, if that
/// goes beyond their tiles. `convert` never does, but an operation on top may,
/// such as one that reads neighbours.
#[rstest]
#[case::filter("filter level_max=2")]
#[case::meta_update("filter level_max=2 | meta_update name='test'")]
#[tokio::test]
async fn a_plan_is_clipped_like_the_requests(#[case] operation: &str) -> Result<()> {
	let vpl = format!("from_container filename='recorded.png' | {operation}");
	let (reader, recorded) = open(&vpl, TilesRuntime::new_silent()).await?;
	let steps = [TileBBox::new_full(3)?, TileBBox::new_full(2)?];
	reader.prepare(&ReadPlan::new(steps.map(|bbox| [bbox]))).await?;

	let plan = recorded.plan().expect("the plan is passed on");
	let planned: Vec<Vec<TileBBox>> = plan.steps().map(<[TileBBox]>::to_vec).collect();
	assert_eq!(planned, [vec![], vec![steps[1]]]);
	Ok(())
}

/// These request other boxes than they are asked for, or in another order. Until
/// they translate the plan, they must not pass it on: a wrong plan would be
/// worse than none.
#[rstest]
#[case::overview("from_container filename='recorded.png' | raster_overview")]
#[case::stacked("from_stacked [ from_container filename='recorded.png', from_container filename='other.png' ]")]
#[case::stacked_raster(
	"from_stacked_raster [ from_container filename='recorded.png', from_container filename='other.png' ]"
)]
#[case::merged_vector(
	"from_merged_vector [ from_container filename='recorded.pbf', from_container filename='other.pbf' ]"
)]
#[case::overscale("from_container filename='recorded.png' | raster_overscale level_max=6")]
#[case::overzoom("from_container filename='recorded.pbf' | vector_overzoom level_max=6")]
#[case::tile_resize("from_container filename='recorded.png' | raster_tile_resize tile_size=512")]
#[tokio::test]
async fn an_operation_that_requests_other_boxes_does_not_pass_the_plan_on(#[case] vpl: &str) -> Result<()> {
	assert!(read_all(vpl).await?.plan().is_none());
	Ok(())
}
