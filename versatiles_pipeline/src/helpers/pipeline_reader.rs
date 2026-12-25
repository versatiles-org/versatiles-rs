//! Pipeline tile reader.
//!
//! This module defines [`PipelineReader`], a `TileSource` implementation that
//! loads a VersaTiles Pipeline Language (VPL) description, builds the operation
//! graph via [`PipelineFactory`], and exposes a unified tile-reading interface.
//! It supports opening from paths or arbitrary [`DataReader`]s, validates and
//! executes the configured operations, and streams tiles for a given bbox.

use std::{path::Path, sync::Arc};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::future::BoxFuture;
use versatiles_container::{
	DataLocation, ReadPlan, SharedTileSource, SourceType, Tile, TileSource, TileSourceMetadata, TilesReader,
	TilesRuntime,
};
use versatiles_core::{RequestErrors, TileBBox, TileCoord, TileJSON, TilePyramid, TileStream, io::DataReader};
use versatiles_derive::context;

use crate::{
	PipelineFactory, build_error,
	vpl::{VPLNode, VPLPipeline, parse_vpl},
};

/// Tile reader that executes a VPL-defined operation pipeline and returns composed tiles.
///
/// `PipelineReader` owns the parsed operation graph (`operation`) and exposes
/// `TileSource` so it can be used like any other container reader. It can be
/// constructed from a file path, from any [`DataReader`], or (in tests) from a raw string.
/// The `parameters` reported by the reader originate from the pipeline’s output operation
/// and govern traversal, tile format, compression, and metadata.
pub struct PipelineReader {
	name: String,
	operation: Box<dyn TileSource>,
}

impl<'a> PipelineReader {
	/// Opens a `PipelineReader` from a VPL file on disk.
	///
	/// Reads the file, builds the operation graph with [`PipelineFactory::new_runtime_reader`],
	/// and returns a ready-to-use reader. Errors include contextual messages via `#[context]`.
	#[context("opening VPL path '{}'", path.display())]
	pub async fn open(path: &Path, runtime: TilesRuntime) -> Result<PipelineReader> {
		let vpl = std::fs::read_to_string(path).with_context(|| anyhow!("Failed to open {path:?}"))?;
		let path_str = path
			.to_str()
			.ok_or_else(|| anyhow!("path '{}' is not valid UTF-8", path.display()))?;
		let parent = path
			.parent()
			.ok_or_else(|| anyhow!("path '{}' has no parent directory", path.display()))?;
		Self::from_str(&vpl, path_str, parent.into(), runtime)
			.await
			.with_context(|| format!("failed parsing {path:?} as VPL"))
	}

	/// Opens a `PipelineReader` from an arbitrary [`DataReader`] containing VPL.
	///
	/// Useful when VPL is packaged in other containers or fetched over the network.
	/// Relative locations in it are resolved against `dir`: a directory, or the
	/// URL of the VPL itself, which puts them beside it.
	#[context("opening VPL from reader '{}'", reader.name())]
	pub async fn open_data(
		reader: DataReader,
		dir: impl Into<DataLocation>,
		runtime: TilesRuntime,
	) -> Result<PipelineReader> {
		let vpl = reader.read_all().await?.into_string();
		Self::from_str(&vpl, reader.name(), dir.into(), runtime)
			.await
			.with_context(|| format!("failed parsing {} as VPL", reader.name()))
	}

	/// Test helper: constructs a `PipelineReader` from a raw VPL string.
	#[context("opening VPL from string")]
	pub async fn open_str(vpl: &str, dir: impl Into<DataLocation>, runtime: TilesRuntime) -> Result<PipelineReader> {
		Self::from_str(vpl, "from str", dir.into(), runtime).await
	}

	/// Constructs a `PipelineReader` from a pre-parsed [`VPLPipeline`].
	///
	/// Useful for building pipelines programmatically without going through VPL text format.
	#[context("building pipeline")]
	pub async fn from_pipeline(
		pipeline: VPLPipeline,
		name: &str,
		dir: impl Into<DataLocation>,
		runtime: TilesRuntime,
	) -> Result<PipelineReader> {
		let factory = PipelineFactory::new_runtime_reader(dir, runtime);
		let operation = factory.build_pipeline(pipeline).await?;
		Ok(PipelineReader {
			name: name.to_string(),
			operation,
		})
	}

	/// Builds `tail` onto an already-built `head`, for an editor rebuilding only what changed.
	///
	/// [`from_pipeline`](Self::from_pipeline) rebuilds every node, and the read node is where
	/// essentially all the cost is — a transform only parses its parameters and wraps its input,
	/// while a read node scales with its input, seconds for a large CSV or GeoJSON. An editor
	/// that rebuilds after each keystroke pays that again for an edit that cannot have changed
	/// it. Splitting a pipeline with [`VPLPipeline::split`](crate::VPLPipeline::split), keeping
	/// the head as a [`SharedTileSource`] and passing it here makes the rebuild cost
	/// proportional to the edit instead. See issues #259 and #262.
	///
	/// `head` is taken by value, so a caller keeping it across rebuilds passes a clone of its
	/// `Arc`; the tile source itself is not cloned. `tail` must contain transform nodes only —
	/// a read node in it is an error, the same as it would be mid-pipeline.
	#[context("building pipeline from parts")]
	pub async fn from_parts(
		head: SharedTileSource,
		tail: Vec<VPLNode>,
		name: &str,
		dir: impl Into<DataLocation>,
		runtime: TilesRuntime,
	) -> Result<PipelineReader> {
		let factory = PipelineFactory::new_runtime_reader(dir, runtime);
		let mut operation: Box<dyn TileSource> = Box::new(head);
		// The head is node 0, so the tail counts from 1, as in the whole pipeline.
		for (index, node) in (1..).zip(tail) {
			let name = node.name.clone();
			operation = factory
				.tran_operation_from_node(node, operation)
				.await
				.map_err(|err| build_error::complete(build_error::at_node(err, index, &name)))?;
		}
		Ok(PipelineReader {
			name: name.to_string(),
			operation,
		})
	}

	/// Internal constructor that parses VPL and delegates to [`from_pipeline`](Self::from_pipeline).
	fn from_str(
		vpl: &'a str,
		name: &'a str,
		dir: DataLocation,
		runtime: TilesRuntime,
	) -> BoxFuture<'a, Result<PipelineReader>> {
		Box::pin(async move {
			runtime.note_pipeline(vpl);
			let pipeline = parse_vpl(vpl)?;
			Self::from_pipeline(pipeline, name, dir, runtime).await
		})
	}
}

#[async_trait]
impl TilesReader for PipelineReader {
	async fn open_path(path: &Path, runtime: TilesRuntime) -> Result<SharedTileSource> {
		Ok(Self::open(path, runtime).await?.into_shared())
	}

	/// A VPL fetched from a URL resolves its relative locations against that
	/// URL, so the files it names are read from beside it, and it may not read
	/// local files at all. One from standard input or memory resolves against
	/// the current directory.
	async fn open_reader(reader: DataReader, runtime: TilesRuntime) -> Result<SharedTileSource> {
		let base = match reader.url() {
			Some(url) => DataLocation::from(url.clone()),
			None => DataLocation::from(std::env::current_dir()?),
		};
		Ok(Self::open_data(reader, base, runtime).await?.into_shared())
	}
}

#[async_trait]
impl TileSource for PipelineReader {
	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_processor("pipeline", SourceType::new_container("replace", "me"))
	}

	/// Returns the reader parameters (tile format, compression, and traversal hints).
	fn metadata(&self) -> &TileSourceMetadata {
		self.operation.metadata()
	}

	/// Returns the pipeline’s tile metadata (`TileJSON`), always uncompressed.
	fn tilejson(&self) -> &TileJSON {
		self.operation.tilejson()
	}

	async fn tile_pyramid(&self) -> Result<Arc<TilePyramid>> {
		self.operation.tile_pyramid().await
	}

	async fn prepare(&self, plan: &ReadPlan) -> Result<()> {
		self.operation.prepare(plan).await
	}

	/// Fetches a single tile for `coord` by executing the pipeline over that tile’s bbox.
	///
	/// Returns `Ok(None)` if the pipeline yields no tile, and an error if it
	/// yields none because something could not be read.
	///
	/// Forwarded to the operation's own `tile` rather than taking the first
	/// item of a one-tile stream. An operation is allowed to answer a single
	/// tile differently from a bulk read — `raster_overview` puts a ceiling on
	/// how much of the pyramid one request may build, which is the difference
	/// between a slow response and a server spending minutes on a tile nobody
	/// is waiting for any more — and going around it would silently disable
	/// every such implementation.
	#[context("getting tile {:?} via pipeline '{}'", coord, self.name)]
	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		// Some operations have a `tile` of their own that drops errors.
		RequestErrors::tile_or_error(self.operation.tile(coord)).await
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		self.operation.tile_coord_stream(bbox).await
	}

	async fn tile_size_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, u32>> {
		self.operation.tile_size_stream(bbox).await
	}

	/// Streams all tiles intersecting `bbox` by executing the pipeline's output operation.
	#[context("streaming tiles for bbox {:?} via pipeline '{}'", bbox, self.name)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("pipeline_reader::tile_stream {bbox:?}");
		self.operation.tile_stream(bbox).await
	}
}

impl std::fmt::Debug for PipelineReader {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PipelineReader")
			.field("name", &self.name)
			.field("output", &self.operation)
			.finish()
	}
}

#[cfg(test)]
mod tests {
	use pretty_assertions::assert_eq;
	use versatiles_container::MockWriter;
	use versatiles_core::{TileCompression, TileCoord};

	use super::*;

	pub const VPL: &str = include_str!("../../../testdata/berlin.vpl");

	#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
	async fn open_vpl_str() -> Result<()> {
		let reader = PipelineReader::open_str(VPL, Path::new("../testdata/"), TilesRuntime::new_silent()).await?;
		MockWriter::write(&reader).await?;

		Ok(())
	}

	/// A conversion refused for its size names the operation that makes it so
	/// deep, through stacks inside stacks (issue #330).
	#[tokio::test]
	async fn a_refused_conversion_names_the_operation_that_goes_deepest() -> Result<()> {
		const VPL: &str = "from_stacked_raster [
			from_stacked_raster [ from_color color=ff0000 | filter level_max=12, from_color color=0000ff ],
			from_color color=00ff00 | filter level_max=9
		]";
		let runtime = TilesRuntime::new_silent();
		let reader = PipelineReader::open_str(VPL, Path::new("../testdata/"), runtime.clone()).await?;
		let dir = tempfile::tempdir()?;
		let error = versatiles_container::convert_tiles_container(
			reader.into_shared(),
			versatiles_container::TilesConverterParameters::default(),
			&dir.path().join("out.versatiles"),
			runtime,
		)
		.await
		.expect_err("levels 0-30 of the whole world are too many tiles");

		let message = format!("{error:#}");
		assert!(
			message.contains("Only `from_color color=0000ff` goes beyond level 12, where the rest of the pipeline ends"),
			"{message}"
		);
		Ok(())
	}

	/// A tile that cannot be read used to pass for one that does not exist, so
	/// the server answered 404 instead of 500. Asked for twice, since a cache
	/// must not remember it as missing either.
	#[rstest::rstest]
	#[case::container("png", "from_container filename='t'")]
	#[case::filter("png", "from_container filename='t' | filter level_max=3")]
	#[case::meta("png", "from_container filename='t' | meta_update name='x'")]
	#[case::stacked("png", "from_stacked [ from_container filename='t', from_container filename='t' ]")]
	#[case::stacked_raster("png", "from_stacked_raster [ from_container filename='t' ]")]
	#[case::format("png", "from_container filename='t' | raster_format format=webp")]
	#[case::levels("png", "from_container filename='t' | raster_levels brightness=10")]
	#[case::flatten("png", "from_container filename='t' | raster_flatten")]
	#[case::overview("png", "from_container filename='t' | filter level_min=3 | raster_overview")]
	#[case::overscale(
		"png",
		"from_container filename='t' | filter level_max=2 | raster_overscale level_max=3"
	)]
	#[case::slope("png", "from_container filename='t' | dem_slope encoding=mapbox")]
	#[case::hillshade("png", "from_container filename='t' | dem_hillshade encoding=mapbox")]
	#[case::contour("png", "from_container filename='t' | dem_contour encoding=mapbox intervals='3:10'")]
	#[case::dem_overview(
		"png",
		"from_container filename='t' | filter level_min=3 | dem_overview encoding=mapbox"
	)]
	#[case::slope_behind_a_stream(
		"png",
		"from_container filename='t' | dem_slope encoding=mapbox | raster_format format=png"
	)]
	#[case::overview_behind_a_stream(
		"png",
		"from_container filename='t' | filter level_min=3 | raster_overview | raster_format format=png"
	)]
	#[case::merged(
		"mvt",
		"from_merged_vector [ from_container filename='t', from_container filename='t' ]"
	)]
	#[case::layers("mvt", "from_container filename='t' | vector_filter_layers filter='x'")]
	#[case::overzoom(
		"mvt",
		"from_container filename='t' | filter level_max=2 | vector_overzoom level_max=3"
	)]
	#[case::resize("png", "from_container filename='t' | raster_tile_resize tile_size=256")]
	#[case::dem_resize("png", "from_container filename='t' | dem_tile_resize tile_size=256 encoding=mapbox")]
	#[tokio::test]
	async fn a_tile_that_cannot_be_read_is_an_error(#[case] format: &str, #[case] vpl: &str) -> Result<()> {
		let dir = tempfile::tempdir()?;
		let tiles = dir.path().join("t");
		std::fs::create_dir(&tiles)?;
		let runtime = TilesRuntime::new_silent();
		let vpl_source = format!("from_debug format={format} | filter level_max=3");
		let source = PipelineReader::open_str(&vpl_source, dir.path(), runtime.clone()).await?;
		runtime.write_to_path(source.into_shared(), &tiles).await?;

		let reader = PipelineReader::open_str(vpl, dir.path(), runtime.clone()).await?;
		for level in ["0", "1", "2", "3"] {
			std::fs::rename(tiles.join(level), dir.path().join(level))?;
		}
		let coord = TileCoord::new(if vpl.contains("_overview") { 2 } else { 3 }, 1, 1)?;
		for attempt in 1..=2 {
			let result = reader.tile(&coord).await;
			assert!(result.is_err(), "attempt {attempt}: {result:?}");
		}

		// A conversion reads the stream, and learns of the error from the runtime.
		let before = runtime.error_count();
		reader.tile_stream(coord.to_tile_bbox()).await?.to_vec().await;
		assert!(runtime.error_count() > before, "the stream dropped the error");
		Ok(())
	}

	/// A tile that is not there is still no error.
	#[tokio::test]
	async fn a_tile_that_does_not_exist_is_no_error() -> Result<()> {
		let vpl = "from_debug format=png | filter level_max=2 | raster_levels brightness=10";
		let reader = PipelineReader::open_str(vpl, Path::new("."), TilesRuntime::new_silent()).await?;
		assert!(reader.tile(&TileCoord::new(3, 1, 1)?).await?.is_none());
		assert!(reader.tile(&TileCoord::new(2, 1, 1)?).await?.is_some());
		Ok(())
	}

	/// `from_parts` must produce what [`PipelineReader::from_pipeline`] produces for the same
	/// pipeline — that is the whole point of it: an editor swaps the cheap path in without the
	/// result changing. See issue #262.
	#[tokio::test]
	async fn from_parts_matches_from_pipeline() -> Result<()> {
		const VPL: &str = "from_container filename=\"berlin.mbtiles\" | filter level_min=10 level_max=12";
		let dir = Path::new("../testdata");

		let whole = PipelineReader::from_pipeline(parse_vpl(VPL)?, "whole", dir, TilesRuntime::new_silent()).await?;

		let factory = PipelineFactory::new_runtime_reader(dir, TilesRuntime::new_silent());
		let (head, tail) = parse_vpl(VPL)?.split()?;
		let head: SharedTileSource = factory.read_operation_from_node(head).await?.into();

		let parts = PipelineReader::from_parts(head.clone(), tail, "parts", dir, TilesRuntime::new_silent()).await?;

		assert_eq!(parts.source_type(), whole.source_type());
		assert_eq!(parts.metadata(), whole.metadata());
		assert_eq!(parts.tilejson().stringify(), whole.tilejson().stringify());
		// a tile inside the Berlin bounds, so this compares content rather than two `None`s
		let coord = TileCoord::new(12, 2200, 1343)?;
		let tile = parts.tile(&coord).await?;
		assert!(tile.is_some(), "expected a tile at {coord:?}");
		assert_eq!(tile, whole.tile(&coord).await?);

		// the caller keeps its head: `from_parts` took a clone of the `Arc`, not the source
		assert!(!head.tile_pyramid().await?.is_empty());

		Ok(())
	}

	/// A read node in `tail` is an error, the same as it would be mid-pipeline — `from_parts`
	/// folds transforms only.
	#[tokio::test]
	async fn from_parts_rejects_a_read_node_in_the_tail() -> Result<()> {
		let dir = Path::new("../testdata");
		let factory = PipelineFactory::new_runtime_reader(dir, TilesRuntime::new_silent());
		let (head, _) = parse_vpl("from_container filename=\"berlin.mbtiles\"")?.split()?;
		let head: SharedTileSource = factory.read_operation_from_node(head).await?.into();

		let tail = vec![parse_vpl("from_debug format=png")?.split()?.0];
		let error = PipelineReader::from_parts(head, tail, "parts", dir, TilesRuntime::new_silent())
			.await
			.unwrap_err();

		assert!(
			error
				.chain()
				.any(|e| e.to_string() == "transform operation 'from_debug' unknown"),
			"expected an unknown-transform error, got: {error:?}"
		);

		Ok(())
	}

	/// The tail counts from 1, as it would in the whole pipeline, so a node
	/// keeps its number whichever way an editor builds it (#303).
	#[tokio::test]
	async fn from_parts_names_the_failing_node_as_the_whole_pipeline_would() -> Result<()> {
		let dir = Path::new("../testdata");
		let factory = PipelineFactory::new_runtime_reader(dir, TilesRuntime::new_silent());
		let (head, tail) =
			parse_vpl("from_debug format=png | raster_flatten | raster_format format=avif quality=100")?.split()?;
		let head: SharedTileSource = factory.read_operation_from_node(head).await?.into();

		let error = PipelineReader::from_parts(head, tail, "parts", dir, TilesRuntime::new_silent())
			.await
			.unwrap_err();
		let node = error.downcast_ref::<crate::NodeBuildError>().expect("a NodeBuildError");
		assert_eq!(node.path, [2]);
		assert_eq!(node.name, "raster_format");
		Ok(())
	}

	#[tokio::test]
	async fn test_tile_pipeline_reader_open_path() -> Result<()> {
		let path = Path::new("../testdata/pipeline.vpl");
		let result = PipelineReader::open(path, TilesRuntime::new_silent()).await;
		assert_eq!(
			result
				.unwrap_err()
				.chain()
				.map(std::string::ToString::to_string)
				.collect::<Vec<_>>()[0..2],
			[
				"opening VPL path '../testdata/pipeline.vpl'",
				"Failed to open \"../testdata/pipeline.vpl\"",
			]
		);

		Ok(())
	}

	#[tokio::test]
	async fn test_tile_pipeline_reader_tile() -> Result<()> {
		let reader = PipelineReader::open_str(VPL, Path::new("../testdata/"), TilesRuntime::new_silent()).await?;

		let result = reader.tile(&TileCoord::new(14, 0, 0)?).await;
		assert_eq!(result?, None);

		let result = reader
			.tile(&TileCoord::new(14, 8800, 5377)?)
			.await?
			.unwrap()
			.into_blob(&TileCompression::Uncompressed)?;

		assert_eq!(result.len(), 187477);

		Ok(())
	}

	#[tokio::test]
	async fn test_tile_pipeline_reader_tile_stream() -> Result<()> {
		let reader = PipelineReader::open_str(VPL, Path::new("../testdata/"), TilesRuntime::new_silent()).await?;
		let bbox = TileBBox::from_min_and_max(1, 0, 0, 1, 1)?;
		let result_stream = reader.tile_stream(bbox).await?;
		let result = result_stream.to_vec().await;

		assert_ne!(result, []);

		Ok(())
	}

	#[tokio::test]
	async fn test_pipeline_reader_trait_and_debug() -> Result<()> {
		let reader = PipelineReader::open_str(VPL, Path::new("../testdata/"), TilesRuntime::new_silent()).await?;
		// Trait methods
		assert_eq!(reader.source_type().to_string(), "processor 'pipeline'");
		// Parameters should have at least one bbox level
		assert!(reader.tile_pyramid().await?.iter().next().is_some());
		// Debug formatting should include struct name and source
		let debug = format!("{reader:?}");
		assert!(debug.contains("PipelineReader"));
		assert!(debug.contains("from str"));
		Ok(())
	}

	/// Opens `vpl` the way the container registry opens a `.vpl` URL.
	async fn open_remote(base: &str, vpl: &str) -> Result<SharedTileSource> {
		let url = reqwest::Url::parse(&format!("{base}/{vpl}"))?;
		let reader: DataReader = Box::new(versatiles_core::io::DataReaderHttp::try_from(&url)?);
		PipelineReader::open_reader(reader, TilesRuntime::new_silent()).await
	}

	/// A relative location in a VPL fetched from a URL is read from beside the
	/// VPL — here a GeoJSON one level up and a style in the same directory.
	#[tokio::test]
	async fn a_remote_vpl_reads_its_relative_files_from_beside_it() -> Result<()> {
		let base = crate::helpers::test_server::serve_files(vec![
			(
				"/pipelines/places.vpl",
				br#"from_geo filename="../data/places.geojson" layer_name="places" max_zoom=4
					| vector_reduce_to_style style="style.json""#
					.to_vec(),
			),
			("/data/places.geojson", std::fs::read("../testdata/places.geojson")?),
			(
				"/pipelines/style.json",
				br#"{"version":8,"sources":{},"layers":[{"id":"p","type":"circle","source":"s","source-layer":"places"}]}"#
					.to_vec(),
			),
		])
		.await;

		let source = open_remote(&base, "pipelines/places.vpl").await?;
		assert!(source.tilejson().vector_layers.find("places").is_some());
		Ok(())
	}

	/// An absolute path in a VPL fetched from a URL names a file at the root of
	/// its server, as it would in a web page — never a local one, so a VPL from
	/// somewhere else cannot put this machine's files into its tiles. The file
	/// used here exists locally and is still not read.
	#[tokio::test]
	async fn an_absolute_path_in_a_remote_vpl_names_a_file_on_its_server() -> Result<()> {
		// On Windows a canonical path is `\\?\C:\…`, which is no URL path at all;
		// there an absolute path that does not exist locally makes the same point.
		let local = if cfg!(unix) {
			std::fs::canonicalize("../testdata/places.geojson")?
				.to_str()
				.unwrap()
				.to_string()
		} else {
			"/testdata/places.geojson".to_string()
		};
		let vpl = format!(r#"from_geo filename="{local}" layer_name="places""#);
		let base = crate::helpers::test_server::serve_files(vec![("/p.vpl", vpl.into_bytes())]).await;
		let message = format!("{:#}", open_remote(&base, "p.vpl").await.err().unwrap());
		assert!(message.contains("404"), "got: {message}");
		assert!(message.contains(&format!("'{base}/")), "got: {message}");

		let vpl = br#"from_geo filename="/data/places.geojson" layer_name="places" max_zoom=4"#;
		let base = crate::helpers::test_server::serve_files(vec![
			("/pipelines/p.vpl", vpl.to_vec()),
			("/data/places.geojson", std::fs::read("../testdata/places.geojson")?),
		])
		.await;
		let source = open_remote(&base, "pipelines/p.vpl").await?;
		assert!(source.tilejson().vector_layers.find("places").is_some());
		Ok(())
	}

	/// An absolute SSH key in a remote VPL is a file on its server too, and a
	/// key is never read from there.
	#[tokio::test]
	async fn an_absolute_ssh_key_in_a_remote_vpl_is_refused() -> Result<()> {
		let vpl = r#"from_container filename="sftp://host/world.versatiles" ssh_identity="/home/me/.ssh/id_ed25519""#;
		let base = crate::helpers::test_server::serve_files(vec![("/p.vpl", vpl.as_bytes().to_vec())]).await;
		let message = format!("{:#}", open_remote(&base, "p.vpl").await.err().unwrap());
		assert!(
			message.contains("'/home/me/.ssh/id_ed25519' has to be a local file"),
			"got: {message}"
		);
		Ok(())
	}

	/// An argument that needs a local file cannot be used in a remote VPL at
	/// all: a relative path names a file on the server.
	#[tokio::test]
	async fn a_relative_ssh_key_in_a_remote_vpl_is_refused() -> Result<()> {
		let vpl = r#"from_container filename="sftp://host/world.versatiles" ssh_identity="id_ed25519""#;
		let base = crate::helpers::test_server::serve_files(vec![("/p.vpl", vpl.as_bytes().to_vec())]).await;
		let message = format!("{:#}", open_remote(&base, "p.vpl").await.err().unwrap());
		assert!(
			message.contains("'id_ed25519' has to be a local file"),
			"got: {message}"
		);
		Ok(())
	}

	/// Without a URL — standard input, data in memory — relative locations
	/// resolve against the current directory, and local files stay readable.
	#[tokio::test]
	async fn a_vpl_from_memory_resolves_against_the_current_directory() -> Result<()> {
		let absolute = std::env::current_dir()?.join("../testdata/places.geojson");
		let vpl = format!(
			r#"from_geo filename="{}" layer_name="places" max_zoom=4"#,
			absolute.to_str().unwrap().replace('\\', "\\\\")
		);
		let reader: DataReader = Box::new(versatiles_core::io::DataReaderBlob::from(versatiles_core::Blob::from(
			vpl.as_str(),
		)));
		let source = PipelineReader::open_reader(reader, TilesRuntime::new_silent()).await?;
		assert!(source.tilejson().vector_layers.find("places").is_some());
		Ok(())
	}
}
