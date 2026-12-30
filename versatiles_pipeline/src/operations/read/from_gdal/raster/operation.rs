//! # From‑container read operation
//!
//! This module defines an [`Operation`] that streams tiles out of a **single
//! tile container** (e.g. `*.versatiles`, MBTiles, PMTiles, TAR bundles).
//! It adapts the container’s [`TileSource`] interface to
//! [`TileSource`] so that the rest of the pipeline can treat it like any
//! other data source.

use std::{fmt::Debug, sync::Arc};

use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, TilesRuntime, Traversal};
use versatiles_core::{
	EpsgCode, TileBBox, TileCompression, TileFormat, TileJSON, TileSchema, TileSize, TileStream, ZoomLevel,
};
use versatiles_derive::context;
use versatiles_image::traits::DynamicImageTraitInfo;

use super::{CrsExtent, GeoreferenceOverride, RasterSource, RasterTransform, tile_pyramid_and_bounds};
use crate::{
	PipelineFactory,
	factory::{OperationFactoryTrait, ReadOperationFactoryTrait},
	helpers::{location::FilePath, tile_format_subset::RasterTileFormat},
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Reads a GDAL raster dataset and reprojects it into tiles.
///
/// When building a virtual raster with `gdalbuildvrt`, pass `-addalpha` — without
/// it the VRT carries no alpha channel and nothing outside the data becomes
/// transparent.
///
/// ### Zoom levels
///
/// Unless `level_min` is set, this emits a single zoom level: the dataset's
/// native one. Follow it with [`raster_overview`](#raster_overview) to build
/// the levels below:
///
/// ```vpl
/// from_gdal_raster filename="orthophoto.tif" | raster_overview
/// ```
///
/// That is far cheaper than lowering `level_min`. GDAL reads the source at full
/// resolution for every tile it renders, so a low-zoom tile costs as much as
/// all the data it covers, while `raster_overview` builds each tile from the
/// four above it.
///
/// ### Accuracy
///
/// Many older national coordinate systems, such as the British National Grid,
/// need a grid file for an accurate conversion. Without it, the tiles can be off
/// by some metres. GDAL packages often lack these files, so for European
/// systems, VersaTiles downloads the missing one from `cdn.proj.org` once and
/// keeps it in PROJ's user folder. Elsewhere, or if that fails, a warning names
/// the file. `PROJ_NETWORK=OFF` turns the downloads off.
///
/// ### ECW images
///
/// GDAL itself reads ECW only with a proprietary SDK, so VersaTiles decodes
/// version 2 of the format on its own. For version 3, GDAL still needs the SDK.
/// Many ECW files name their projection without an EPSG code; these need `crs`,
/// while the position comes from the file:
///
/// ```vpl
/// from_gdal_raster filename="lyon.ecw" crs=3946 | raster_overview
/// ```
///
/// Unless `bands` is set, the first three bands are used as red, green and blue.
/// A fourth is usually near infrared, which `bands="4,1,2"` shows as red. If a
/// fifth band is a mask for areas without data, these become transparent.
///
/// ### Placing an unreferenced raster
///
/// A scanned map or a plain image export carries no georeferencing, and GDAL
/// cannot place it at all. `crs` supplies the coordinate system and one of
/// `bounds` or `geo_transform` supplies the position; `crs` on its own is not
/// enough, because a coordinate system says nothing about where the pixels sit.
///
/// `bounds` is the north-up shorthand: `west,south,east,north` in the units of
/// `crs` — metres for a projected system, degrees for `4326`. Pixel size is
/// derived from the raster's own dimensions, exactly as `gdal_translate
/// -a_ullr` does, so it cannot disagree with the image.
///
/// `geo_transform` takes the six GDAL coefficients verbatim, which is what a
/// rotated or skewed raster needs:
///
/// ```text
/// origin_x, pixel_width, row_rotation, origin_y, column_rotation, pixel_height
/// ```
///
/// `origin_y` is the fourth number rather than the second, and `pixel_height`
/// is normally negative. `gdalinfo -json` prints this array as its
/// `geoTransform` field, which is the safest thing to copy. World files
/// (`.tfw`, `.wld`) hold the same six values in a different order and measure
/// the origin from the pixel centre rather than its corner, so their numbers
/// cannot be pasted in unchanged.
///
/// The two are mutually exclusive, and neither writes anything to the file on
/// disk.
struct Args {
	/// Path to the raster dataset.
	#[vpl(accepts_any)]
	filename: FilePath,
	/// Tile size in pixels. Defaults to `512`.
	#[vpl(default = "512")]
	tile_size: Option<TileSize>,
	/// Highest zoom level to generate. Defaults to the dataset's native resolution.
	level_max: Option<ZoomLevel>,
	/// Lowest zoom level to generate. Defaults to `level_max`.
	level_min: Option<ZoomLevel>,
	/// How many tiles a GDAL instance renders before being replaced. Defaults to `100`.
	#[vpl(default = "100")]
	gdal_reuse_limit: Option<u32>,
	/// How many GDAL instances may run at once. Defaults to `4`.
	#[vpl(default = "4")]
	gdal_concurrency_limit: Option<u8>,
	/// Format to encode the tiles in. Defaults to `png`.
	#[vpl(default = "png")]
	tile_format: Option<RasterTileFormat>,
	/// GeoJSON polygon outside which pixels become transparent. Defaults to the whole dataset.
	#[vpl(accepts = "geojson, json")]
	cutline: Option<FilePath>,
	/// Band indices to read as colour channels, 1-based. Defaults to the colour interpretation.
	bands: Option<BandIndices>,
	/// Pixel values to render as transparent. Defaults to the dataset's own.
	nodata: Option<NodataValues>,
	/// EPSG code to read the dataset with. Defaults to the dataset's own.
	crs: Option<EpsgCode>,
	/// Extent as `west,south,east,north` in the units of `crs`. Defaults to the dataset's own.
	bounds: Option<CrsExtent>,
	/// The six GDAL geotransform coefficients. Defaults to the dataset's own.
	geo_transform: Option<RasterTransform>,
}

/// Concrete [`TileSource`] that merely forwards every request to an
/// underlying container [`TileSource`].  A cached copy of the
/// container's [`TileJSON`] metadata is kept so downstream stages can query
/// bounds and zoom levels without touching the reader again.
struct Operation {
	source: Arc<RasterSource>,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	tile_size: u32,
	runtime: TilesRuntime,
}

impl Debug for Operation {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Operation")
			.field("tile_size", &self.tile_size)
			.finish_non_exhaustive()
	}
}

impl Operation {
	#[context("Building from_gdal_raster operation in VPL node {:?}", vpl_node.name)]
	async fn new(vpl_node: VPLNode, factory: &PipelineFactory) -> Result<Self>
	where
		Self: Sized + TileSource,
	{
		let args = Args::from_vpl_node(&vpl_node).context("Failed to parse arguments from VPL node")?;
		log::trace!(
			"from_gdal_raster::build args: filename={:?}, tile_size={:?}, tile_format={:?}, level_min={:?}, level_max={:?}",
			args.filename,
			args.tile_size,
			args.tile_format,
			args.level_min,
			args.level_max
		);
		let filename = args.filename.resolve(factory)?;

		let cutline_path = args.cutline.as_ref().map(|c| c.resolve(factory)).transpose()?;

		let bands = args.bands.map(BandIndices::into_indices);
		let nodata = args.nodata.map(NodataValues::into_groups);

		let georeference = GeoreferenceOverride::parse(args.crs.map(EpsgCode::code), args.bounds, args.geo_transform)?;

		log::trace!("Resolved filename: {filename:?}");
		let source = RasterSource::new(
			&filename,
			args.gdal_reuse_limit.unwrap_or(100),
			args.gdal_concurrency_limit.unwrap_or(4) as usize,
			cutline_path.as_deref(),
			bands,
			nodata,
			georeference,
		)
		.await?;
		let tile_size = u32::from(args.tile_size.map_or(512, |size| size.size()));

		let level_max = match args.level_max {
			Some(level) => u8::from(level),
			None => source.level_max(tile_size)?,
		};
		let level_min = args.level_min.map_or(level_max, u8::from);
		log::trace!("Building tile pyramid: level_min={level_min}, level_max={level_max}, tile_size={tile_size}");
		let (tile_pyramid, bounds) =
			tile_pyramid_and_bounds(source.bboxes(), source.cutline_bbox(), level_min, level_max)?;

		let metadata = TileSourceMetadata::new(
			args.tile_format.map_or(TileFormat::PNG, TileFormat::from),
			TileCompression::Uncompressed,
			Traversal::ANY,
			Some(tile_pyramid),
		);
		log::trace!(
			"Parameters: format={:?}, compression={:?}",
			metadata.tile_format(),
			metadata.tile_compression()
		);
		let mut tilejson = TileJSON {
			bounds: Some(bounds),
			..Default::default()
		};
		metadata.update_tilejson(&mut tilejson);
		tilejson.tile_schema = Some(TileSchema::RasterRGBA);
		tilejson.set_tile_size(tile_size)?;
		log::trace!("TileJSON bounds set to {:?}", tilejson.bounds);
		log::trace!("from_gdal_raster::Operation built successfully");

		Ok(Self {
			source: Arc::new(source),
			metadata,
			tilejson,
			tile_size,
			runtime: factory.runtime(),
		})
	}

	#[cfg(test)]
	#[context("Failed to get image data ({width}x{height}) for bbox ({bbox:?}) from GDAL dataset")]
	async fn image_data_from_gdal(
		&self,
		bbox: &versatiles_core::GeoBBox,
		width: usize,
		height: usize,
	) -> Result<Option<imageproc::image::DynamicImage>> {
		log::debug!("image_data_from_gdal: bbox={bbox:?}, size={width}x{height}");
		let res = self.source.image(bbox, width, height).await;
		match &res {
			Ok(Some(_)) => log::trace!("image_data_from_gdal: image available for bbox={bbox:?}"),
			Ok(None) => log::trace!("image_data_from_gdal: no image for bbox={bbox:?}"),
			Err(e) => log::trace!("image_data_from_gdal error for bbox={bbox:?}: {e}"),
		}
		res
	}
}

impl Operation {
	#[context("Failed to build read operation")]
	async fn build(vpl_node: VPLNode, factory: &PipelineFactory) -> Result<Box<dyn TileSource>> {
		Ok(Box::new(Self::new(vpl_node, factory).await?) as Box<dyn TileSource>)
	}
}

#[async_trait]
impl TileSource for Operation {
	/// Return the reader’s technical parameters (compression, tile size,
	/// etc.) without performing any I/O.
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	/// Expose the container's `TileJSON` so that consumers can inspect
	/// bounds, zoom range and other dataset metadata.
	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_container("gdal_raster", "gdal_raster")
	}

	/// Stream decoded raster images for all tiles within the bounding box.
	#[context("Failed to get stream for bbox: {:?}", bbox)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("from_gdal_raster::tile_stream {bbox:?}");

		let count = 4096u32.div_euclid(self.tile_size).max(1);
		// Each chunk decodes one large source image and produces `count²` tiles; bound how
		// many chunks are read concurrently so peak memory stays within the tile budget.
		let concurrency = crate::operations::read::gathering::chunk_concurrency((count * count) as usize);

		let bbox = self.metadata.intersection_bbox(&bbox);

		// For a dataset that crosses the antimeridian, `bbox` reaches from the tiles
		// at one end of a row to those at the other. The chunks in between hold none
		// of them, so they are skipped, not read (#354).
		let tile_pyramid = self.metadata.tile_pyramid();
		let bboxes: Vec<TileBBox> = bbox
			.iter_grid(count)
			.filter(|chunk| {
				tile_pyramid
					.as_ref()
					.is_none_or(|pyramid| pyramid.intersects_bbox(chunk))
			})
			.collect();
		let size = self.tile_size;
		let tile_format = *self.metadata.tile_format();
		let source = Arc::clone(&self.source);
		let runtime = self.runtime.clone();

		use futures::stream::{self, StreamExt};
		let streams = stream::iter(bboxes).map(move |bbox| {
			let source = Arc::clone(&source);
			let runtime = runtime.clone();
			async move {
				if bbox.is_empty() {
					return TileStream::empty();
				}

				let geo_bbox = bbox.to_geo_bbox().expect("bbox is non-empty");
				let width = (size * bbox.width()) as usize;
				let height = (size * bbox.height()) as usize;

				log::debug!("image_data_from_gdal: bbox={geo_bbox:?}, size={width}x{height}");
				let image = match source.image(&geo_bbox, width, height).await {
					Ok(img) => img,
					Err(e) => {
						runtime.record_error(
							&format!("gdal raster bbox {bbox:?}"),
							&e.context(format!("GDAL read at {geo_bbox:?} ({width}x{height})")),
						);
						return TileStream::empty();
					}
				};

				if let Some(image) = image {
					// Crop into tiles on a blocking thread
					let spawn_result = versatiles_core::stage::spawn_blocking(move || {
						// The decoded image covers the whole chunk, so a tile's pixel offset
						// within it is its distance from the chunk's top-left corner.
						let x_min = bbox.x_min().expect("bbox is non-empty");
						let y_min = bbox.y_min().expect("bbox is non-empty");

						bbox
							.iter_coords_zorder()
							.filter_map(|coord| {
								let tile = image
									.crop_imm((coord.x - x_min) * size, (coord.y - y_min) * size, size, size)
									.into_optional()?;
								Some((
									coord,
									Tile::from_image(tile, tile_format).expect("tile_format is raster"),
								))
							})
							.collect::<Vec<_>>()
					})
					.await;
					let vec = match spawn_result {
						Ok(v) => v,
						Err(e) => {
							runtime.record_error(
								&format!("gdal raster bbox {bbox:?}"),
								&anyhow!("spawn_blocking task failed: {e}"),
							);
							return TileStream::empty();
						}
					};

					log::trace!("Returning {} tiles for bbox {:?}", vec.len(), bbox);
					TileStream::from_vec(vec)
				} else {
					TileStream::empty()
				}
			}
		});

		Ok(TileStream::from_streams_bounded(streams, concurrency))
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		let bbox = self.metadata.intersection_bbox(&bbox);
		Ok(TileStream::from_iter_coord(bbox.into_iter_coords(), move |_coord| {
			Some(())
		}))
	}
}

/// The `bands` argument: 1-based band indices, comma-separated.
///
/// A type rather than a `String` so a band that is not a number — or the `0` a
/// zero-based habit produces — is reported where the value is decoded, by
/// `check`, rather than after the dataset has been opened (#260).
///
/// How *many* bands make a colour is `BandMapping`'s rule and stays there: one
/// grey or three RGB is a fact about rasters, not about the literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BandIndices(Vec<usize>);

impl BandIndices {
	/// The indices, as the band mapping takes them.
	#[must_use]
	pub fn into_indices(self) -> Vec<usize> {
		self.0
	}
}

impl TryFrom<&str> for BandIndices {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		let indices = text
			.split(',')
			.map(|band| {
				let band = band.trim();
				let index = band
					.parse::<usize>()
					.map_err(|_| anyhow!("'{band}' is not a band index"))?;
				ensure!(index >= 1, "band indices are 1-based, so {index} is not one");
				Ok(index)
			})
			.collect::<Result<Vec<usize>>>()?;

		ensure!(!indices.is_empty(), "`bands` needs at least one band index");
		Ok(Self(indices))
	}
}

/// The `nodata` argument: groups separated by `;`, values within a group by
/// `,` — one group per band, or one group for all of them.
#[derive(Clone, Debug, PartialEq)]
pub struct NodataValues(Vec<Vec<f64>>);

impl NodataValues {
	/// The groups, as the raster source takes them.
	#[must_use]
	pub fn into_groups(self) -> Vec<Vec<f64>> {
		self.0
	}
}

impl TryFrom<&str> for NodataValues {
	type Error = anyhow::Error;

	fn try_from(text: &str) -> Result<Self> {
		let groups = text
			.split(';')
			.map(|group| {
				group
					.split(',')
					.map(|value| {
						let value = value.trim();
						value
							.parse::<f64>()
							.map_err(|_| anyhow!("'{value}' is not a nodata value"))
					})
					.collect::<Result<Vec<f64>>>()
			})
			.collect::<Result<Vec<Vec<f64>>>>()?;

		ensure!(!groups.is_empty(), "`nodata` needs at least one value");
		Ok(Self(groups))
	}
}

pub struct Factory {}

impl OperationFactoryTrait for Factory {
	fn docs(&self) -> String {
		Args::docs()
	}
	#[cfg(feature = "codegen")]
	fn doc_summary(&self) -> String {
		Args::doc_summary()
	}
	#[cfg(feature = "codegen")]
	fn doc_details(&self) -> String {
		Args::doc_details()
	}
	fn tag_name(&self) -> &str {
		"from_gdal_raster"
	}
	fn field_metadata(&self) -> Vec<crate::vpl::VPLFieldMeta> {
		Args::field_metadata()
	}
}

#[async_trait]
impl ReadOperationFactoryTrait for Factory {
	async fn build<'a>(&self, vpl_node: VPLNode, factory: &'a PipelineFactory) -> Result<Box<dyn TileSource>> {
		Operation::build(vpl_node, factory).await
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::TileCoord;
	use versatiles_image::{DynamicImageTraitConvert, DynamicImageTraitOperation};

	use super::*;

	fn assert_same_vec(a: &[u8], b: &[u8]) {
		assert_eq!(a.len(), b.len());
		let max: i16 = 1;
		let mut max_diff: i16 = 0;
		for i in 0..a.len() {
			max_diff = max_diff.max((i16::from(a[i]) - i16::from(b[i])).abs());
		}
		assert!(
			max_diff <= max,
			"max diff {max_diff} exceeds allowed {max} for {a:?} and {b:?}"
		);
	}

	async fn get_operation(tile_size: u32) -> Operation {
		Operation::new(
			VPLNode::try_from_str(&format!(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"{tile_size}\" level_min=\"0\" level_max=\"3\""
			))
			.unwrap(),
			&PipelineFactory::new_dummy(),
		)
		.await
		.unwrap()
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_tile() -> Result<()> {
		async fn gradient_test(level: u8, x: u32, y: u32, expected_row: [u8; 7], expected_col: [u8; 7]) {
			// Build a `Operation` that points at `testdata/gradient.tif`.
			// We keep it in‑memory (no factory) and map bands 1‑2‑3 → RGB.
			let coord = TileCoord::new(level, x, y).unwrap();

			let operation = get_operation(512).await;

			// Extract a 7×7 tile and gather the RGB bytes.
			let image = operation
				.image_data_from_gdal(&coord.to_geo_bbox(), 7, 7)
				.await
				.unwrap()
				.unwrap();

			fn extract(cb: impl FnMut(usize) -> u8) -> Vec<u8> {
				(0..7).map(cb).collect()
			}

			// Return:
			//   [
			//     row‑3‑of‑red‑channel (x coordinate),
			//     column‑3‑of‑green‑channel (y coordinate)
			//   ]
			let pixels = image.iter_pixels().collect::<Vec<_>>();
			assert_same_vec(&extract(|i| pixels[i + 21][0]), &expected_row);
			assert_same_vec(&extract(|i| pixels[i * 7 + 3][1]), &expected_col);
		}

		// ─── zoom‑0 full‑world tile should be a uniform gradient ───

		let row = [18, 54, 91, 127, 164, 201, 237];
		let col = [12, 29, 67, 128, 188, 226, 243];
		gradient_test(0, 0, 0, row, col).await;

		// ─── zoom‑1: four quadrants of the gradient ───
		let row0 = [9, 27, 45, 64, 82, 100, 118];
		let row1 = [137, 155, 173, 192, 210, 228, 246];
		let col0 = [9, 14, 22, 34, 52, 77, 110];
		let col1 = [145, 178, 203, 221, 233, 241, 246];

		gradient_test(1, 0, 0, row0, col0).await;
		gradient_test(1, 1, 0, row1, col0).await;
		gradient_test(1, 0, 1, row0, col1).await;
		gradient_test(1, 1, 1, row1, col1).await;

		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_image_stream_returns_images() -> Result<()> {
		let operation = get_operation(256).await;
		let mut stream = operation.tile_stream(TileBBox::new_full(1)?).await?;
		let mut count = 0;
		while let Some((coord_out, tile)) = stream.next().await {
			let image = tile.into_image()?;
			assert_eq!(image.width(), 256);
			assert_eq!(image.height(), 256);
			let color_is = image.average_color();
			let color_should: Vec<u8> = match (coord_out.x, coord_out.y) {
				(0, 0) => vec![63, 43, 0, 255],
				(1, 0) => vec![192, 43, 0, 255],
				(0, 1) => vec![63, 212, 0, 255],
				(1, 1) => vec![192, 212, 0, 255],
				_ => panic!("Unexpected tile coordinate: {coord_out:?}"),
			};
			assert_same_vec(&color_is, &color_should);
			count += 1;
		}
		assert_eq!(count, 4);
		Ok(())
	}

	/// End to end for #261: a PNG carries no CRS of its own, so `gdal_translate
	/// -a_srs` puts one in a `.aux.xml` sidecar and a world file supplies the
	/// extent. 4.11 disabled GDAL's sidecar reading for every dataset it
	/// opened, so this pipeline failed with "GDAL dataset must have a spatial
	/// reference (SRS) defined" on a file `gdalinfo` reads without complaint.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_raster_georeferenced_by_a_sidecar_opens() -> Result<()> {
		let operation = PipelineFactory::new_dummy()
			.operation_from_vpl(
				"from_gdal_raster filename=\"../testdata/sidecar_georeferenced.png\" level_min=\"0\" level_max=\"2\"",
			)
			.await?;

		let bounds = operation.tilejson().bounds.expect("bounds come from the sidecar's CRS");
		let [west, south, east, north] = bounds.as_array();
		assert!(
			(4.99..5.01).contains(&west) && (44.99..45.01).contains(&south),
			"south-west corner should sit at 5,45, got {bounds:?}"
		);
		assert!(
			(14.99..15.01).contains(&east) && (49.99..50.01).contains(&north),
			"north-east corner should sit at 15,50, got {bounds:?}"
		);
		Ok(())
	}

	/// End to end for #347: a plain image opens once `crs` and `bounds` are given,
	/// and until then the error says which of them is missing.
	#[rstest::rstest]
	#[case::nothing("", Some("so it needs `crs` plus `bounds` or `geo_transform`"))]
	#[case::only_crs("crs=4326", Some("so it needs `crs` plus `bounds` or `geo_transform`"))]
	#[case::only_bounds("bounds='0,0,10,10'", Some("so it needs `crs`"))]
	#[case::both("crs=4326 bounds='0,0,10,10'", None)]
	#[tokio::test(flavor = "multi_thread")]
	async fn an_unreferenced_raster_says_what_it_needs(
		#[case] arguments: &str,
		#[case] expected: Option<&str>,
	) -> Result<()> {
		// Copied without the sidecar and the world file that place it.
		let tmp = tempfile::tempdir()?;
		let plain = tmp.path().join("plain.png");
		std::fs::copy("../testdata/sidecar_georeferenced.png", &plain)?;

		// Single quotes, because VPL reads the backslashes of a Windows path as
		// escapes inside double ones.
		let result = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_gdal_raster filename='{}' {arguments}", plain.display()))
			.await;

		match (result, expected) {
			(Ok(_), None) => {}
			(Err(error), Some(expected)) => {
				let msg = format!("{error:#}");
				assert!(msg.ends_with(expected), "{msg}");
			}
			(Ok(_), Some(expected)) => panic!("should fail with: {expected}"),
			(Err(error), None) => return Err(error),
		}
		Ok(())
	}

	/// End to end: `bounds` relocates the raster, so the pyramid the operation
	/// reports follows it. `gradient.tif` is a whole-world EPSG:4326 raster;
	/// placing it in a 10°×10° box near the origin must move the tilejson bounds.
	#[tokio::test(flavor = "multi_thread")]
	async fn bounds_argument_relocates_the_raster() -> Result<()> {
		let factory = PipelineFactory::new_dummy();

		let placed = factory
			.operation_from_vpl(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" crs=\"4326\" \
				 bounds=\"0,0,10,10\" level_min=\"0\" level_max=\"2\"",
			)
			.await?;

		let bounds = placed.tilejson().bounds.expect("bounds are derived from the dataset");
		let [west, south, east, north] = bounds.as_array();
		assert!(
			(-0.01..0.01).contains(&west) && (-0.01..0.01).contains(&south),
			"south-west corner should sit at the origin, got {bounds:?}"
		);
		assert!(
			(9.99..10.01).contains(&east) && (9.99..10.01).contains(&north),
			"north-east corner should sit at 10,10, got {bounds:?}"
		);

		Ok(())
	}

	/// A raster that crosses the antimeridian gives the tiles on both sides of it,
	/// and none in between (#354). The first case is the 100 km × 100 km image in
	/// Fiji from the issue, the second one a 0…360° raster.
	#[rstest::rstest]
	#[case::utm_zone_60s("32760", "800000,8200000,900000,8300000", 10, &[1023, 0, 1, 2], 556..=558)]
	#[case::lon_0_to_360("4326", "170,-20,190,-10", 5, &[31, 0], 16..=17)]
	#[tokio::test(flavor = "multi_thread")]
	async fn a_raster_across_the_antimeridian_gives_tiles_on_both_sides(
		#[case] crs: &str,
		#[case] bounds: &str,
		#[case] level: u8,
		#[case] columns: &[u32],
		#[case] rows: std::ops::RangeInclusive<u32>,
	) -> Result<()> {
		let operation = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" crs=\"{crs}\" bounds=\"{bounds}\" \
				 tile_size=\"256\" level_min=\"{level}\" level_max=\"{level}\""
			))
			.await?;

		let mut stream = operation.tile_stream(TileBBox::new_full(level)?).await?;
		let mut coords = Vec::new();
		while let Some((coord, _)) = stream.next().await {
			coords.push((coord.x, coord.y));
		}
		coords.sort_unstable();
		let mut expected: Vec<(u32, u32)> = columns
			.iter()
			.flat_map(|&x| rows.clone().map(move |y| (x, y)))
			.collect();
		expected.sort_unstable();
		assert_eq!(coords, expected);

		let [west, _, east, _] = operation.tilejson().bounds.expect("bounds").as_array();
		assert_eq!((west, east), (-180.0, 180.0));
		Ok(())
	}

	/// A cutline clips the tiles where it lies. Every cutline crashed GDAL
	/// before, and was taken as pixel coordinates once it no longer did.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_cutline_clips_the_tiles_where_it_lies() -> Result<()> {
		use crate::operations::read::from_gdal::cutline_test::{CUTLINE, DATA, assert_cut_at_19_degrees};

		let tmp = tempfile::tempdir()?;
		let cutline = tmp.path().join("cutline.geojson");
		std::fs::write(&cutline, CUTLINE)?;
		let [west, south, east, north] = DATA;
		let operation = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" crs=\"4326\" bounds=\"{west},{south},{east},{north}\" \
				 cutline=\"{}\" tile_size=\"256\" level_min=\"7\" level_max=\"7\"",
				cutline.display()
			))
			.await?;
		assert_cut_at_19_degrees(operation.as_ref()).await
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_source_type() -> Result<()> {
		let operation = get_operation(512).await;
		let source_type = operation.source_type();
		assert!(source_type.to_string().contains("gdal_raster"));
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_metadata() -> Result<()> {
		let operation = get_operation(512).await;
		let metadata = operation.metadata();
		assert_eq!(*metadata.tile_format(), TileFormat::PNG);
		assert_eq!(*metadata.tile_compression(), TileCompression::Uncompressed);
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_tilejson() -> Result<()> {
		let operation = get_operation(512).await;
		let tilejson = operation.tilejson();
		assert!(tilejson.bounds.is_some());
		assert_eq!(tilejson.tile_schema, Some(TileSchema::RasterRGBA));
		Ok(())
	}

	#[test]
	fn test_factory_tag_name() {
		let factory = Factory {};
		assert_eq!(factory.tag_name(), "from_gdal_raster");
	}

	#[test]
	fn test_factory_docs() {
		let factory = Factory {};
		let docs = factory.docs();
		assert!(docs.contains("filename"));
		assert!(docs.contains("tile_size"));
		assert!(docs.contains("tile_format"));
		assert!(docs.contains("level_max"));
		assert!(docs.contains("level_min"));
	}

	// ── Debug impl ──────────────────────────────────────────────────────────

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_debug_format() {
		let operation = get_operation(512).await;
		let s = format!("{operation:?}");
		assert!(s.contains("Operation"));
		assert!(s.contains("tile_size"));
	}

	// ── Factory::build dispatch (ReadOperationFactoryTrait path) ────────────

	#[tokio::test(flavor = "multi_thread")]
	async fn test_factory_build_dispatches_to_operation() -> Result<()> {
		let factory = Factory {};
		let pipeline_factory = PipelineFactory::new_dummy();
		let vpl = VPLNode::try_from_str(
			"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"512\" level_min=\"0\" level_max=\"1\"",
		)?;
		let source = factory.build(vpl, &pipeline_factory).await?;
		assert!(source.metadata().tile_pyramid().is_some());
		Ok(())
	}

	// ── Arg parsing: bands / nodata / cutline ───────────────────────────────

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_with_bands_arg() -> Result<()> {
		let operation = Operation::new(
			VPLNode::try_from_str(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"256\" level_min=\"0\" level_max=\"0\" bands=\"1,2,3\"",
			)?,
			&PipelineFactory::new_dummy(),
		)
		.await?;
		// The operation constructs successfully with explicit bands; this exercises
		// the bands-parsing branch in Operation::new.
		assert_eq!(operation.tile_size, 256);
		Ok(())
	}

	/// `bands` names bands of the source. The colours were read back under these
	/// numbers from the reprojected image, where they are numbered anew, so
	/// `3,2,1` changed nothing.
	#[rstest::rstest]
	#[case("3,2,1", [2, 1, 0])]
	#[case("2,3,1", [1, 2, 0])]
	#[case("2,2,2", [1, 1, 1])]
	#[tokio::test(flavor = "multi_thread")]
	async fn bands_are_drawn_in_the_given_order(#[case] bands: &str, #[case] order: [usize; 3]) -> Result<()> {
		let mut images = Vec::new();
		for bands in ["1,2,3", bands] {
			let source = PipelineFactory::new_dummy()
				.operation_from_vpl(&format!(
					"from_gdal_raster filename='../testdata/gradient.tif' tile_size=256 level_max=0 bands='{bands}'"
				))
				.await?;
			let tile = source.tile(&TileCoord::new(0, 0, 0)?).await?.expect("a tile");
			images.push(tile.into_image()?);
		}
		for (rgb, pixel) in images[0].iter_pixels().zip(images[1].iter_pixels()) {
			assert_eq!(pixel, [rgb[order[0]], rgb[order[1]], rgb[order[2]], rgb[3]]);
		}
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_with_invalid_bands_arg_errors() {
		let result = Operation::new(
			VPLNode::try_from_str(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"256\" bands=\"not_a_number\"",
			)
			.unwrap(),
			&PipelineFactory::new_dummy(),
		)
		.await;
		let Err(err) = result else {
			panic!("invalid bands should fail");
		};
		let msg = format!("{err:#}");
		assert!(msg.contains("band"), "expected band parse error, got: {msg}");
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_with_nodata_single_value() -> Result<()> {
		// Single nodata value applied to all bands.
		let operation = Operation::new(
			VPLNode::try_from_str(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"256\" level_min=\"0\" level_max=\"0\" nodata=\"0\"",
			)?,
			&PipelineFactory::new_dummy(),
		)
		.await?;
		assert_eq!(operation.tile_size, 256);
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_with_nodata_per_band_grouped() -> Result<()> {
		// Semicolon-separated groups with comma-separated per-band values.
		let operation = Operation::new(
			VPLNode::try_from_str(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"256\" level_min=\"0\" level_max=\"0\" nodata=\"0,0,0;255,255,255\"",
			)?,
			&PipelineFactory::new_dummy(),
		)
		.await?;
		assert_eq!(operation.tile_size, 256);
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_with_invalid_nodata_errors() {
		let result = Operation::new(
			VPLNode::try_from_str(
				"from_gdal_raster filename=\"../testdata/gradient.tif\" tile_size=\"256\" nodata=\"not_a_number\"",
			)
			.unwrap(),
			&PipelineFactory::new_dummy(),
		)
		.await;
		let Err(err) = result else {
			panic!("invalid nodata should fail");
		};
		let msg = format!("{err:#}");
		assert!(msg.contains("nodata"), "expected nodata parse error, got: {msg}");
	}

	// ── tile_coord_stream ───────────────────────────────────────────────────

	#[tokio::test(flavor = "multi_thread")]
	async fn test_tile_coord_stream_yields_all_coords() -> Result<()> {
		use versatiles_core::TileBBox;
		let operation = get_operation(256).await;
		let mut stream = operation.tile_coord_stream(TileBBox::new_full(1)?).await?;
		let mut count = 0;
		while let Some((_coord, _)) = stream.next().await {
			count += 1;
		}
		// Full level-1 bbox (intersected with the raster extent) covers ≤ 4 tiles.
		assert!(count > 0 && count <= 4, "expected 1..=4 tiles, got {count}");
		Ok(())
	}

	// ── tile_stream: empty bbox short-circuit ───────────────────────────────

	#[tokio::test(flavor = "multi_thread")]
	async fn test_tile_stream_empty_bbox_returns_empty() -> Result<()> {
		use versatiles_core::TileBBox;
		let operation = get_operation(256).await;
		// Pick a bbox outside the dataset extent so it intersects to empty.
		let outside = TileBBox::from_min_and_max(20, 0, 0, 0, 0)?;
		let mut stream = operation.tile_stream(outside).await?;
		// Drain — should be empty (no tiles produced).
		let mut count = 0;
		while stream.next().await.is_some() {
			count += 1;
		}
		assert_eq!(count, 0);
		Ok(())
	}
}
