//! Tests that a conversion with an overview continues where it was stopped, with
//! the blocks the overview had built.

use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use anyhow::{Result, anyhow};
use futures::future::BoxFuture;
use imageproc::image::{DynamicImage, Rgb, RgbImage};
use rstest::rstest;
use tempfile::TempDir;
use versatiles_container::{
	DataLocation, SharedTileSource, SourceInputs, Tile, TileSource, TilesConverterParameters, TilesRuntime,
	convert_tiles_container, resume_conversion,
};
use versatiles_core::{TileCompression, TileCoord, TileFormat, TilePyramid};

use crate::{PipelineFactory, PipelineReader, helpers::dummy_image_source::DummyImageSource};

/// The base level. Read depth-first, it takes four steps of 1024 tiles.
const LEVEL: u8 = 6;

fn runtime() -> TilesRuntime {
	TilesRuntime::builder()
		.silent_progress(true)
		.abort_on_error(true)
		.build()
}

/// Every tile has another color, and some are missing.
fn tile(coord: &TileCoord) -> Option<Tile> {
	if (coord.x + 3 * coord.y).is_multiple_of(5) {
		return None;
	}
	let color = [coord.x, coord.y, coord.x ^ coord.y].map(|v| u8::try_from(v * 4).unwrap());
	let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(256, 256, Rgb(color)));
	Some(Tile::from_image(image, TileFormat::PNG).unwrap())
}

/// Builds `vpl`, whose source fails at `broken`. Also returns the counter of the
/// tiles read from it.
async fn open(
	vpl: &str,
	broken: Option<(u32, u32)>,
	runtime: &TilesRuntime,
) -> Result<(SharedTileSource, Arc<AtomicU64>)> {
	let reads = Arc::new(AtomicU64::new(0));
	let (counter, errors) = (Arc::clone(&reads), runtime.clone());
	let create_reader = move |_: DataLocation, _: Option<PathBuf>| -> BoxFuture<Result<Box<dyn TileSource>>> {
		let (counter, errors) = (Arc::clone(&counter), errors.clone());
		Box::pin(async move {
			let mut pyramid = TilePyramid::new_full_up_to(LEVEL);
			pyramid.set_level_min(LEVEL);
			let generate = move |coord: &TileCoord| {
				counter.fetch_add(1, Ordering::Relaxed);
				if broken == Some((coord.x, coord.y)) {
					errors.record_error("test tile", &anyhow!("the server is down"));
					return None;
				}
				tile(coord)
			};
			let mut source = DummyImageSource::new(generate, TileFormat::PNG, Some(pyramid))?;
			source.tilejson_mut().set_tile_size(256)?;
			Ok(Box::new(source) as Box<dyn TileSource>)
		})
	};
	let dir = PathBuf::new();
	let factory = PipelineFactory::new_default(
		DataLocation::from(dir.clone()),
		Box::new(create_reader),
		runtime.clone(),
	);
	let operation = Arc::from(factory.operation_from_vpl(vpl).await?);
	let reader = PipelineReader::from_parts(operation, vec![], "test", &dir, runtime.clone()).await?;
	// Opening may measure a tile.
	reads.store(0, Ordering::Relaxed);
	Ok((reader.into_shared(), reads))
}

/// Converts `vpl` with saved progress, and returns how many tiles were read.
async fn resume(vpl: &str, output: &Path, broken: Option<(u32, u32)>) -> Result<u64> {
	let runtime = runtime();
	let (reader, reads) = open(vpl, broken, &runtime).await?;
	let parameters = TilesConverterParameters::default();
	let inputs = SourceInputs::default();
	let result = resume_conversion(reader, parameters, output.to_str().unwrap(), &inputs, runtime).await;
	if broken.is_some() {
		let error = format!("{:#}", result.expect_err("a tile is broken"));
		assert!(error.contains("the server is down"), "{error}");
	} else {
		result?;
	}
	Ok(reads.load(Ordering::Relaxed))
}

async fn tiles(path: &Path) -> Result<HashMap<TileCoord, Vec<u8>>> {
	let reader = runtime().reader_from_str(path.to_str().unwrap()).await?;
	let mut tiles = HashMap::new();
	for bbox in reader.tile_pyramid().await?.to_iter_bboxes() {
		for (coord, tile) in reader.tile_stream(bbox).await?.to_vec().await {
			tiles.insert(coord, tile.into_blob(&TileCompression::Uncompressed)?.into_vec());
		}
	}
	Ok(tiles)
}

#[rstest]
#[case::raster("raster_overview", [(40, 10), (10, 50)], 1024)]
#[case::dem("meta_update schema='dem/terrarium' | dem_overview", [(40, 10), (10, 50)], 1024)]
#[case::another_operation_above("raster_overview | raster_flatten", [(40, 10), (10, 50)], 1024)]
#[case::remapped("raster_overview | remap_coords flip_y=true", [(40, 50), (10, 10)], 1024)]
// Without the base, one step needs all of it.
#[case::only_low_levels("raster_overview | filter level_max=3", [(40, 10), (10, 50)], 4096)]
#[tokio::test]
async fn an_overview_continues_with_its_blocks(
	#[case] operations: &str,
	#[case] broken: [(u32, u32); 2],
	#[case] step: u64,
) -> Result<()> {
	let vpl = format!("from_container filename='dummy.png' | {operations}");
	let dir = TempDir::new()?;
	let normal = dir.path().join("normal.versatiles");
	let runtime = runtime();
	let (reader, _) = open(&vpl, None, &runtime).await?;
	convert_tiles_container(reader, TilesConverterParameters::default(), &normal, runtime).await?;

	let output = dir.path().join("resumed.versatiles");
	// Normally, each quarter of the base is one step, and each run stops in
	// another one.
	let first = resume(&vpl, &output, Some(broken[0])).await?;
	let second = resume(&vpl, &output, Some(broken[1])).await?;
	let third = resume(&vpl, &output, None).await?;
	println!("{operations}: {first} + {second} + {third} tiles read");

	// Whatever was finished is never read again: only an interrupted step is.
	assert_eq!(third % step, 0);
	assert!((4096..=4096 + 2 * step).contains(&(first + second + third)));
	assert!(third < 4096 || step == 4096);
	let expected = tiles(&normal).await?;
	assert!(!expected.is_empty());
	assert!(tiles(&output).await? == expected, "the tiles differ");
	assert_eq!(std::fs::read_dir(dir.path())?.count(), 2, "something is left");
	Ok(())
}

#[rstest]
#[case::stacked("from_stacked_raster [ from_container filename='a.png' | raster_overview ]")]
#[tokio::test]
async fn an_overview_that_cannot_be_saved_is_refused(#[case] vpl: &str) -> Result<()> {
	let dir = TempDir::new()?;
	let output = dir.path().join("out.versatiles");
	let error = format!("{:#}", resume(vpl, &output, None).await.unwrap_err());
	assert!(error.contains("overview"), "{error}");
	assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
	Ok(())
}
