//! Two-pass tile assembly: scan → write opaque → batch-composite translucent.
//!
//! Built for speed on adjacent scenes that do not overlap, where tiles at the
//! same coordinate are the translucent halves of a seam. An opaque tile is
//! taken as the whole answer for its coordinate: it is copied without decoding
//! and every other tile there is dropped, whatever the order of the sources.
//! An overlap is not an error, but it is resolved per tile, not per pixel.
//!
//! # How it works
//!
//! **First pass** — streams every source once, several at a time, with the result
//! of scanning them one after another:
//! - **Opaque** tiles are written directly to the sink and recorded in `done`.
//!   Of several, the first source's is written; later tiles at a coordinate in
//!   `done` are skipped.
//! - **Empty** tiles are skipped.
//! - **Translucent** tiles are recorded as `(TileCoord, Vec<source_index>)`.
//!
//! **Between passes** — coords already in `done` are removed, so translucent
//! tiles of earlier sources there are dropped. The remaining tiles are sorted by
//! their first and last source and cut into batches in one sweep, each as large
//! as its peak in-memory footprint (`max_tiles_in_memory`) allows within
//! `--max-buffer-size`.
//!
//! **Second pass** — for each batch, only the needed sources are opened, several
//! ahead. The tiles at a coordinate are composited in the order of the sources,
//! encoded and written as soon as the last one was read, while other coordinates
//! are worked on in parallel. At most as many coordinates are in the works as
//! decoded tiles fit within `--max-buffer-size`.

mod batches;
mod cli;
mod first_pass;
mod second_pass;
mod tiles;

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
pub use cli::Assemble;
use versatiles_container::TilesRuntime;
use versatiles_core::{TileCompression, TileFormat};
use versatiles_pipeline::{QualityByZoom, QualityMap, TileQuality};

/// Encoding configuration shared across assemble functions.
#[derive(Clone)]
struct AssembleConfig {
	quality: TileQuality,
	lossless: bool,
	tile_format: TileFormat,
	tile_compression: TileCompression,
	/// Whether the tiles hold heights, as their `tile_schema` says.
	elevation: bool,
}

pub async fn run(args: &Assemble, runtime: &TilesRuntime) -> Result<()> {
	// A mosaic with holes looks like a complete one, so a tile that cannot be
	// read must fail the run.
	runtime.set_abort_on_error(true);
	ensure!(args.paths.len() >= 2, "need at least one input and one output path");
	let (input_args, output) = args.paths.split_at(args.paths.len() - 1);
	let output = &output[0];

	log::info!("mosaic assemble to {output:?}");

	let paths = crate::tools::inputs::resolve_inputs(input_args)?;
	ensure!(!paths.is_empty(), "no input container paths resolved");

	let quality = read_quality(&args.quality, args.quality_map.as_deref())?;
	let max_buffer_size = cli::parse_buffer_size(&args.max_buffer_size)?;

	log::info!("assembling {} containers (two-pass)", paths.len());

	let first = first_pass::scan_sources(
		output,
		&paths,
		&quality,
		args.lossless,
		args.min_zoom,
		args.max_zoom,
		runtime,
	)
	.await?;

	let max_tiles = batches::tiles_in_buffer(max_buffer_size, first.tile_dim);
	let batches = batches::prepare_batches(first.translucent_map, first.done, max_tiles);

	second_pass::composite_batches(&batches, max_tiles, &paths, &first.config, &first.sink, runtime).await?;

	let sink = Arc::try_unwrap(first.sink).map_err(|_| anyhow!("sink still has references"))?;
	sink.finish(&first.tilejson, runtime).await?;

	log::info!("finished mosaic assemble");
	Ok(())
}

/// `--quality`, with the map its ranges read.
fn read_quality(quality: &str, quality_map: Option<&str>) -> Result<TileQuality> {
	let levels = QualityByZoom::try_from(quality)?;
	let map = match quality_map {
		None => None,
		Some(path) => {
			// A map nothing reads is a command that does not do what it says.
			ensure!(
				levels.uses_map(),
				"--quality-map is read only by a quality range such as '16:30-50', and --quality has none"
			);
			let png = std::fs::read(path).with_context(|| format!("reading the quality map {path}"))?;
			let map = QualityMap::from_png(&png).with_context(|| format!("reading the quality map {path}"))?;
			Some(Arc::new(map))
		}
	};
	TileQuality::new(levels, map).context("give the map with --quality-map")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn error(quality: &str, quality_map: Option<&str>) -> String {
		format!("{:#}", read_quality(quality, quality_map).unwrap_err())
	}

	/// Unreadable tiles used to be logged only, and the mosaic was published
	/// without them, with exit code 0.
	#[tokio::test]
	async fn a_mosaic_with_unreadable_tiles_is_not_published() -> Result<()> {
		use versatiles_container::open_tile_sink;
		use versatiles_core::{Blob, TileCoord, TileJSON};

		let dir = tempfile::TempDir::new()?;
		let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
		let runtime = versatiles::runtime::create_test_runtime();
		let sink = open_tile_sink(
			&path("broken.versatiles"),
			TileFormat::PNG,
			TileCompression::Uncompressed,
			&runtime,
		)
		.await?;
		let coord = TileCoord::new(3, 1, 2)?;
		sink.write_tile(&coord, &Blob::from("no image")).await?;
		sink.finish(&TileJSON::default(), &runtime).await?;
		// The operation reports the tile it cannot decode to the runtime.
		std::fs::write(
			path("broken.vpl"),
			"from_container filename=\"broken.versatiles\" | raster_levels brightness=1",
		)?;
		std::fs::write(path("out.versatiles"), "the previous mosaic")?;

		let args = Assemble {
			paths: vec![path("broken.vpl"), path("out.versatiles")],
			quality: "75".to_owned(),
			quality_map: None,
			lossless: false,
			min_zoom: None,
			max_zoom: None,
			max_buffer_size: "1m".to_owned(),
		};
		let error = format!("{:#}", run(&args, &runtime).await.unwrap_err());
		assert!(error.contains("read error(s)"), "got: {error}");
		assert_eq!(std::fs::read(path("out.versatiles"))?, b"the previous mosaic");
		Ok(())
	}

	#[test]
	fn a_range_and_a_map_need_each_other() {
		assert!(read_quality("70,14:50", None).is_ok());
		assert!(error("70,14:30-50", None).contains("--quality-map"));
		assert!(error("70,14:50", Some("missing.png")).contains("read only by a quality range"));
		assert!(error("70,14:30-50", Some("missing.png")).contains("missing.png"));
	}
}
