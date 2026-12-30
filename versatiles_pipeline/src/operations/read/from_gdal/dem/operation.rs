use std::{fmt::Debug, sync::Arc};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, TilesRuntime, Traversal};
use versatiles_core::{
	EpsgCode, TileBBox, TileCompression, TileFormat, TileJSON, TileSchema, TileSize, TileStream, ZoomLevel,
};
use versatiles_derive::context;
use versatiles_image::traits::{DynamicImageTraitInfo, DynamicImageTraitOperation};

use super::{
	CrsExtent, DemSource, GeoreferenceOverride, RasterTransform, dem_source::DemEncoding, tile_pyramid_and_bounds,
};
use crate::{
	PipelineFactory,
	factory::{OperationFactoryTrait, ReadOperationFactoryTrait},
	helpers::location::FilePath,
	vpl::VPLNode,
};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Reads a GDAL elevation dataset and encodes it as terrain RGB tiles.
///
/// ### Zoom levels
///
/// Unless `level_min` is set, this emits a single zoom level: the dataset's
/// native one. Follow it with [`dem_overview`](#dem_overview) to build the
/// levels below:
///
/// ```vpl
/// from_gdal_dem filename="elevation.tif" | dem_overview
/// ```
///
/// That is far cheaper than lowering `level_min`. GDAL reads the source at full
/// resolution for every tile it renders, so a low-zoom tile costs as much as
/// all the data it covers, while `dem_overview` builds each tile from the four
/// above it. Use `dem_overview` rather than `raster_overview`, which averages
/// the encoded channels separately and corrupts the elevations.
///
/// ### Where there is no data
///
/// Outside the dataset, outside the cutline and wherever the dataset has its
/// `nodata` value, there is no height, and those pixels are transparent. Their
/// colour is that of 0 m, for readers that ignore alpha. A tile without any
/// data is left out, and a tile the data covers completely has no alpha
/// channel at all.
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
	/// Path to the DEM dataset.
	#[vpl(accepts_any)]
	filename: FilePath,
	/// How elevation is packed into the RGB channels. Defaults to `mapbox`.
	#[vpl(default = "mapbox")]
	encoding: Option<DemEncoding>,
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
	/// GeoJSON polygon outside which pixels become nodata. Defaults to the whole dataset.
	#[vpl(accepts = "geojson, json")]
	cutline: Option<FilePath>,
	/// EPSG code to read the dataset with. Defaults to the dataset's own.
	crs: Option<EpsgCode>,
	/// Extent as `west,south,east,north` in the units of `crs`. Defaults to the dataset's own.
	bounds: Option<CrsExtent>,
	/// The six GDAL geotransform coefficients. Defaults to the dataset's own.
	geo_transform: Option<RasterTransform>,
}

struct Operation {
	source: Arc<DemSource>,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	tile_size: u32,
	encoding: DemEncoding,
	runtime: TilesRuntime,
}

impl Debug for Operation {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Operation")
			.field("tile_size", &self.tile_size)
			.field("encoding", &self.encoding)
			.finish_non_exhaustive()
	}
}

impl Operation {
	#[context("Building from_gdal_dem operation in VPL node {:?}", vpl_node.name)]
	async fn new(vpl_node: VPLNode, factory: &PipelineFactory) -> Result<Self>
	where
		Self: Sized + TileSource,
	{
		let args = Args::from_vpl_node(&vpl_node).context("Failed to parse arguments from VPL node")?;

		let encoding = args.encoding.unwrap_or(DemEncoding::Mapbox);

		let filename = args.filename.resolve(factory)?;

		let cutline_path = args.cutline.as_ref().map(|c| c.resolve(factory)).transpose()?;

		let source = DemSource::new(
			&filename,
			args.gdal_reuse_limit.unwrap_or(100),
			args.gdal_concurrency_limit.unwrap_or(4) as usize,
			cutline_path.as_deref(),
			GeoreferenceOverride::parse(args.crs.map(EpsgCode::code), args.bounds, args.geo_transform)?,
		)
		.await?;
		let tile_size = u32::from(args.tile_size.map_or(512, |size| size.size()));

		let level_max = match args.level_max {
			Some(level) => u8::from(level),
			None => source.level_max(tile_size)?,
		};
		let level_min = args.level_min.map_or(level_max, u8::from);
		let (tile_pyramid, bounds) =
			tile_pyramid_and_bounds(source.bboxes(), source.cutline_bbox(), level_min, level_max)?;

		let metadata = TileSourceMetadata::new(
			TileFormat::PNG,
			TileCompression::Uncompressed,
			Traversal::ANY,
			Some(tile_pyramid),
		);

		let tile_schema = match encoding {
			DemEncoding::Mapbox => TileSchema::RasterDEMMapbox,
			DemEncoding::Terrarium => TileSchema::RasterDEMTerrarium,
		};

		let mut tilejson = TileJSON {
			bounds: Some(bounds),
			..Default::default()
		};
		metadata.update_tilejson(&mut tilejson);
		tilejson.tile_schema = Some(tile_schema);
		tilejson.set_tile_size(tile_size)?;

		Ok(Self {
			source: Arc::new(source),
			metadata,
			tilejson,
			tile_size,
			encoding,
			runtime: factory.runtime(),
		})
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
	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_container("gdal_dem", "gdal_dem")
	}

	#[context("Failed to get stream for bbox: {:?}", bbox)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("from_gdal_dem::tile_stream {bbox:?}");
		let count = 8192u32.div_euclid(self.tile_size).max(1);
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
		let encoding = self.encoding;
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

				let image = match source.elevation_tile(&geo_bbox, width, height, encoding).await {
					Ok(img) => img,
					Err(e) => {
						runtime.record_error(&format!("gdal dem bbox {bbox:?}"), &e);
						return TileStream::empty();
					}
				};

				if let Some(image) = image {
					let spawn_result = versatiles_core::stage::spawn_blocking(move || {
						bbox
							.iter_coords_zorder()
							.filter_map(|coord| {
								let tile_img = image
									.crop_imm(
										(coord.x - bbox.x_min().expect("bbox is non-empty")) * size,
										(coord.y - bbox.y_min().expect("bbox is non-empty")) * size,
										size,
										size,
									)
									.into_optional()?;
								// A tile the data covers completely needs no alpha, and comes
								// out exactly as it did before there was any.
								let tile_img = if tile_img.is_opaque() {
									tile_img.to_no_alpha().expect("an RGBA image converts to RGB")
								} else {
									tile_img
								};
								// Marked lossless, so that a `raster_format format=webp`
								// behind this operation keeps the heights intact.
								let mut tile = Tile::from_image(tile_img, tile_format).expect("tile_format is raster");
								tile.set_format_quality(Some(100));
								Some((coord, tile))
							})
							.collect::<Vec<_>>()
					})
					.await;
					let vec = match spawn_result {
						Ok(v) => v,
						Err(e) => {
							runtime.record_error(
								&format!("gdal dem bbox {bbox:?}"),
								&anyhow!("spawn_blocking task failed: {e}"),
							);
							return TileStream::empty();
						}
					};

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
		"from_gdal_dem"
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
	use std::path::Path;

	use assert_fs::TempDir;
	use gdal::DriverManager;
	use rstest::rstest;
	use versatiles_core::GeoBBox;

	use super::*;

	/// Creates a temporary single-band float32 GeoTIFF with a gradient of elevation values.
	fn create_test_dem(path: &Path, bbox: &GeoBBox) {
		let size = 256;
		let driver = DriverManager::get_driver_by_name("GTiff").unwrap();
		let mut ds = driver
			.create_with_band_type::<f32, _>(path.to_str().unwrap(), size, size, 1)
			.unwrap();
		ds.set_spatial_ref(&crate::operations::read::from_gdal::get_spatial_ref(4326).unwrap())
			.unwrap();
		ds.set_geo_transform(&[
			bbox.x_min,
			(bbox.x_max - bbox.x_min) / size as f64,
			0.0,
			bbox.y_max,
			0.0,
			(bbox.y_min - bbox.y_max) / size as f64,
		])
		.unwrap();

		let mut elev_data = vec![0.0f32; size * size];
		for row in 0..size {
			for col in 0..size {
				elev_data[row * size + col] = (col as f32 / size as f32) * 8848.0;
			}
		}
		let mut buffer = gdal::raster::Buffer::new((size, size), elev_data);
		ds.rasterband(1)
			.unwrap()
			.write((0, 0), (size, size), &mut buffer)
			.unwrap();
	}

	/// Like `create_temp_dem`, but the eastern half of the data is voids,
	/// marked as `nodata`.
	fn create_temp_dem_with_voids() -> (TempDir, String) {
		let (tmp, path) = create_temp_dem();
		let size = 256;
		let ds = gdal::Dataset::open_ex(
			&path,
			gdal::DatasetOptions {
				open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
				..Default::default()
			},
		)
		.unwrap();
		let mut band = ds.rasterband(1).unwrap();
		band.set_no_data_value(Some(-32768.0)).unwrap();
		let voids = vec![-32768.0f32; size / 2 * size];
		let mut buffer = gdal::raster::Buffer::new((size / 2, size), voids);
		band.write((128, 0), (size / 2, size), &mut buffer).unwrap();
		(tmp, path)
	}

	fn create_temp_dem() -> (TempDir, String) {
		let tmp = TempDir::new().unwrap();
		let dem_path = tmp.path().join("test_dem.tif");
		let bbox = GeoBBox::new(14.0, 49.0, 24.0, 55.0).unwrap();
		create_test_dem(&dem_path, &bbox);
		let path_str = dem_path.to_str().unwrap().to_string();
		(tmp, path_str)
	}

	/// The georeferencing overrides reach the DEM operation too, not just the
	/// raster one: `bounds` moves the dataset, so the pyramid follows it.
	#[tokio::test]
	async fn bounds_argument_relocates_the_dem() {
		let (_tmp, dem_path) = create_temp_dem();

		let op = get_operation(&dem_path, "crs=\"4326\" bounds=\"0,0,10,10\"").await;

		let bounds = op.tilejson().bounds.expect("bounds are derived from the dataset");
		let [west, south, east, north] = bounds.as_array();
		assert!(
			(-0.01..0.01).contains(&west) && (-0.01..0.01).contains(&south),
			"south-west corner should sit at the origin, got {bounds:?}"
		);
		assert!(
			(9.99..10.01).contains(&east) && (9.99..10.01).contains(&north),
			"north-east corner should sit at 10,10, got {bounds:?}"
		);
	}

	async fn get_operation(dem_path: &str, extra_args: &str) -> Operation {
		Operation::new(
			VPLNode::try_from_str(&format!(
				"from_gdal_dem filename=\"{dem_path}\" tile_size=\"256\" level_min=\"0\" level_max=\"2\" {extra_args}"
			))
			.unwrap(),
			&PipelineFactory::new_dummy(),
		)
		.await
		.unwrap()
	}

	#[test]
	fn test_factory_tag_name() {
		let factory = Factory {};
		assert_eq!(factory.tag_name(), "from_gdal_dem");
	}

	#[test]
	fn test_factory_docs() {
		let factory = Factory {};
		let docs = factory.docs();
		assert!(docs.contains("filename"));
		assert!(docs.contains("encoding"));
		assert!(docs.contains("tile_size"));
		assert!(docs.contains("level_max"));
		assert!(docs.contains("level_min"));
		assert!(docs.contains("cutline"));
		assert!(docs.contains("gdal_reuse_limit"));
		assert!(docs.contains("gdal_concurrency_limit"));
	}

	#[rstest]
	#[case("", DemEncoding::Mapbox)]
	#[case("encoding=\"mapbox\"", DemEncoding::Mapbox)]
	#[case("encoding=\"terrarium\"", DemEncoding::Terrarium)]
	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_encoding(#[case] extra_args: &str, #[case] expected_encoding: DemEncoding) {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, extra_args).await;
		assert_eq!(op.encoding, expected_encoding);
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_invalid_encoding() {
		let (_tmp, dem_path) = create_temp_dem();
		let result = Operation::new(
			VPLNode::try_from_str(&format!("from_gdal_dem filename=\"{dem_path}\" encoding=\"invalid\"")).unwrap(),
			&PipelineFactory::new_dummy(),
		)
		.await;
		assert!(result.is_err());
		let err = format!("{:#}", result.unwrap_err());
		assert!(err.contains("Unknown DEM encoding"), "got: {err}");
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_metadata() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		assert_eq!(*op.metadata.tile_format(), TileFormat::PNG);
		assert_eq!(*op.metadata.tile_compression(), TileCompression::Uncompressed);
		let pyramid = op.metadata.tile_pyramid().unwrap();
		assert_eq!(pyramid.level_min(), Some(0));
		assert_eq!(pyramid.level_max(), Some(2));
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_tilejson() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		let tilejson = op.tilejson();
		assert!(tilejson.bounds.is_some());
		let bounds = tilejson.bounds.unwrap();
		assert!((bounds.x_min - 14.0).abs() < 0.1);
		assert!((bounds.y_min - 49.0).abs() < 0.1);
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_source_type() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		assert_eq!(op.source_type().to_string(), "container 'gdal_dem' ('gdal_dem')");
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_operation_tile_size() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		assert_eq!(op.tile_size, 256);
	}

	#[rstest]
	#[case("")]
	#[case("encoding=\"terrarium\"")]
	#[tokio::test(flavor = "multi_thread")]
	async fn test_tile_stream(#[case] extra_args: &str) -> Result<()> {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, extra_args).await;
		let bbox = TileBBox::new_full(1)?;
		let stream = op.tile_stream(bbox).await?;
		let tiles = stream.to_vec().await;
		assert!(!tiles.is_empty(), "stream should produce tiles");
		for (coord, tile) in &tiles {
			assert_eq!(coord.level, 1);
			let image = tile.clone().into_image()?;
			assert_eq!(image.width(), 256);
			assert_eq!(image.height(), 256);
		}
		Ok(())
	}

	/// Tiles the data covers come out as plain RGB, as before. Tiles at its
	/// edge carry alpha where there is no height, and tiles without any data
	/// are left out rather than filled with 0 m.
	#[tokio::test(flavor = "multi_thread")]
	async fn only_tiles_at_the_edge_of_the_data_carry_alpha() -> Result<()> {
		use imageproc::image::ColorType;

		// Data from 14° to 19° east, voids from 19° to 24°.
		let (_tmp, dem_path) = create_temp_dem_with_voids();
		let op = Operation::new(
			VPLNode::try_from_str(&format!(
				"from_gdal_dem filename=\"{dem_path}\" tile_size=\"256\" level_min=\"7\" level_max=\"7\""
			))?,
			&PipelineFactory::new_dummy(),
		)
		.await?;
		let bbox = TileBBox::from_geo_bbox(7, &GeoBBox::new(14.0, 49.0, 24.0, 55.0)?)?;
		let tiles = op.tile_stream(bbox).await?.to_vec().await;

		let (mut opaque, mut edge) = (0u64, 0u64);
		for (coord, tile) in tiles {
			let image = tile.into_image()?;
			match image.color() {
				ColorType::Rgb8 => opaque += 1,
				ColorType::Rgba8 => {
					assert!(!image.is_opaque() && !image.is_empty(), "{coord:?}");
					edge += 1;
				}
				other => panic!("{coord:?} is {other:?}"),
			}
		}
		assert!(opaque > 0 && edge > 0, "{opaque} opaque and {edge} edge tiles");
		assert!(opaque + edge < bbox.count_tiles(), "the voids hold no tiles");
		Ok(())
	}

	/// A cutline clips the tiles where it lies. Every cutline crashed GDAL
	/// before, and was taken as pixel coordinates once it no longer did.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_cutline_clips_the_tiles_where_it_lies() -> Result<()> {
		use crate::operations::read::from_gdal::cutline_test::{CUTLINE, DATA, assert_cut_at_19_degrees};

		let (_tmp, dem_path) = create_temp_dem();
		let tmp = tempfile::tempdir()?;
		let cutline = tmp.path().join("cutline.geojson");
		std::fs::write(&cutline, CUTLINE)?;
		let [west, south, east, north] = DATA;
		let operation = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_gdal_dem filename=\"{dem_path}\" crs=\"4326\" bounds=\"{west},{south},{east},{north}\" \
				 cutline=\"{}\" tile_size=\"256\" level_min=\"7\" level_max=\"7\"",
				cutline.display()
			))
			.await?;
		assert_cut_at_19_degrees(operation.as_ref()).await
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_tile_stream_empty_bbox() -> Result<()> {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		// Use a bbox that doesn't overlap the data (data is at lon 14-24, lat 49-55)
		let bbox = TileBBox::from_geo_bbox(1, &GeoBBox::new(-180.0, -85.0, -170.0, -80.0).unwrap())?;
		let stream = op.tile_stream(bbox).await?;
		let tiles = stream.to_vec().await;
		assert!(tiles.is_empty(), "stream should be empty for non-overlapping bbox");
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_mapbox_tilejson_schema() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "encoding=\"mapbox\"").await;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterDEMMapbox));
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_terrarium_tilejson_schema() {
		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "encoding=\"terrarium\"").await;
		assert_eq!(op.tilejson().tile_schema, Some(TileSchema::RasterDEMTerrarium));
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn test_build_via_factory_trait() -> Result<()> {
		let (_tmp, dem_path) = create_temp_dem();
		let factory = PipelineFactory::new_dummy();
		let vpl_node = VPLNode::try_from_str(&format!(
			"from_gdal_dem filename=\"{dem_path}\" level_min=\"0\" level_max=\"1\""
		))
		.unwrap();
		let source = Operation::build(vpl_node, &factory).await?;
		assert_eq!(*source.metadata().tile_format(), TileFormat::PNG);
		Ok(())
	}

	/// The tiles come out as PNG, which is lossless anyway. The mark is for
	/// what follows: `raster_format format=webp` behind this operation keeps
	/// the quality a tile carries, and must not get the encoder's default.
	#[tokio::test(flavor = "multi_thread")]
	async fn tiles_stay_lossless_when_their_format_is_changed() -> Result<()> {
		use versatiles_core::TileCompression;
		use versatiles_image::DynamicImageTraitConvert;

		let (_tmp, dem_path) = create_temp_dem();
		let op = get_operation(&dem_path, "").await;
		let (coord, mut tile) = op.tile_stream(TileBBox::new_full(1)?).await?.to_vec().await.remove(0);

		let image = tile.clone().into_image()?.to_rgb8();
		tile.change_format(TileFormat::WEBP, None, None)?;
		let blob = tile.into_blob(&TileCompression::Uncompressed)?;
		let decoded = versatiles_image::DynamicImage::from_blob(&blob, TileFormat::WEBP)?.to_rgb8();
		assert!(image.as_raw() == decoded.as_raw(), "heights of {coord:?} changed");
		Ok(())
	}
}
