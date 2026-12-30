//! ECW images as a source, decoded without GDAL.
//!
//! GDAL reads ECW only with a proprietary SDK, so [`versatiles_ecw`] decodes
//! these files, and GDAL only reprojects. The dataset in the pool has the size
//! and the georeferencing of the whole image, but no pixels. For each request,
//! [`EcwSource::window`] decodes the part that is needed into memory, in the
//! lowest resolution of the file that is sharp enough.

use std::path::Path;

use anyhow::{Result, ensure};
use gdal::{Dataset, DriverManager, GeoTransform, GeoTransformEx, raster::Buffer, spatial_ref::CoordTransform};
use versatiles_core::{GeoBBox, utils::float_to_int};
use versatiles_derive::context;
use versatiles_ecw::{Area, Ecw, Raster};

use super::{GeoreferenceOverride, get_spatial_ref, web_mercator_for};

/// The band that masks areas without data in files with five bands.
const MASK_BAND: usize = 5;

/// Number of steps in which a requested area is projected onto the image.
const STEPS: u32 = 16;

/// An opened ECW file, of which the first raster is used.
pub struct EcwSource {
	ecw: Ecw,
	mask_band: Option<usize>,
}

/// A decoded part of the image.
pub struct Window {
	pub dataset: Dataset,
	/// Turns pixel and line coordinates of the image into those of the window.
	pub from_image_pixels: GeoTransform,
}

/// The pixels of an image that are needed to draw an area.
struct Needed {
	/// Smallest and largest column and row: `[min_x, min_y, max_x, max_y]`.
	area: [f64; 4],
	/// How many of them, at least, lie along a pixel of the target.
	density: f64,
}

impl Needed {
	/// Projects a grid of points onto the image. Returns `None` if the image
	/// doesn't reach into `bbox`.
	fn new(
		image: &Dataset,
		image_bboxes: &[GeoBBox],
		bbox: &GeoBBox,
		(width, height): (usize, usize),
	) -> Result<Option<Needed>> {
		let target = bbox.to_mercator();
		let target_pixel = [
			(target[2] - target[0]) / width as f64,
			(target[3] - target[1]) / height as f64,
		];
		let to_pixels = image.geo_transform()?.invert()?;
		let transform = CoordTransform::new(&web_mercator_for(&image.spatial_ref()?)?, &image.spatial_ref()?)?;
		let project = |x: f64, y: f64| {
			let (mut x, mut y) = ([x], [y]);
			transform.transform_coords(&mut x, &mut y, &mut []).ok()?;
			let (x, y) = to_pixels.apply(x[0], y[0]);
			(x.is_finite() && y.is_finite()).then_some([x, y])
		};

		let mut area: Option<[f64; 4]> = None;
		let mut density = f64::INFINITY;
		for image_bbox in image_bboxes {
			// Only the part that both have in common: the projection of the image
			// may be undefined far away from it.
			let image_bbox = image_bbox.to_mercator();
			let min = [0, 1].map(|i| target[i].max(image_bbox[i]));
			let max = [2, 3].map(|i| target[i].min(image_bbox[i]));
			if min[0] >= max[0] || min[1] >= max[1] {
				continue;
			}
			let step = [0, 1].map(|i| (max[i] - min[i]) / f64::from(STEPS));
			let position =
				|column: u32, row: u32| project(min[0] + step[0] * f64::from(column), min[1] + step[1] * f64::from(row));
			for row in 0..=STEPS {
				for column in 0..=STEPS {
					let Some([x, y]) = position(column, row) else { continue };
					let area = area.get_or_insert([x, y, x, y]);
					*area = [area[0].min(x), area[1].min(y), area[2].max(x), area[3].max(y)];
					for (i, next) in [position(column + 1, row), position(column, row + 1)]
						.into_iter()
						.enumerate()
					{
						if let Some(next) = next {
							let distance = (next[0] - x).hypot(next[1] - y);
							density = density.min(distance * target_pixel[i] / step[i]);
						}
					}
				}
			}
		}
		Ok(area.map(|area| Needed { area, density }))
	}
}

/// Finds out whether the fifth band is a mask.
///
/// Nothing in the file says so, and it could be any other band, so the pixels
/// of a small version of the image decide.
#[context("Failed to read the fifth band of the ECW image")]
fn find_mask(raster: &Raster) -> Result<Option<usize>> {
	if raster.bands() != MASK_BAND {
		return Ok(None);
	}
	let is_small = |reduction: &usize| raster.size(*reduction).is_some_and(|size| size.0.max(size.1) <= 1024);
	let reduction = (0..=raster.max_reduction())
		.find(is_small)
		.unwrap_or(raster.max_reduction());
	let (width, height) = raster.size(reduction).context("the resolution is missing")?;
	let area = Area {
		x: 0,
		y: 0,
		width,
		height,
	};
	let pixels = raster.read(reduction, area, &[1, 2, 3, MASK_BAND])?;
	Ok(looks_like_a_mask(&pixels).then_some(MASK_BAND))
}

/// Whether the fourth of four interleaved bands is a mask for the others: nearly
/// everywhere 0 or 255, and 0 only where the others are black. The exceptions
/// are for lossy compression, which blurs the edges.
fn looks_like_a_mask(pixels: &[u8]) -> bool {
	let (pixels, _) = pixels.as_chunks::<4>();
	let exceptions = pixels
		.iter()
		.filter(|[red, green, blue, mask]| match mask {
			0..32 => *red.max(green).max(blue) >= 32,
			32..224 => true,
			224.. => false,
		})
		.count();
	exceptions * 10 <= pixels.len()
}

impl EcwSource {
	/// Opens `path` if it is an ECW file that this crate should decode.
	///
	/// Files that it can't decode, such as version 3, are left to GDAL if it was
	/// built with its own ECW driver.
	pub fn open(path: &Path) -> Result<Option<EcwSource>> {
		if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ecw")) {
			return Ok(None);
		}
		match Ecw::open(path) {
			Ok(ecw) => {
				if ecw.rasters().len() > 1 {
					log::warn!(
						"{path:?} contains {} images, only the first is used",
						ecw.rasters().len()
					);
				}
				let mask_band = find_mask(&ecw.rasters()[0])?;
				Ok(Some(EcwSource { ecw, mask_band }))
			}
			Err(error) if Dataset::open(path).is_ok() => {
				log::debug!("GDAL reads {path:?}, because of: {error:#}");
				Ok(None)
			}
			Err(error) => Err(error),
		}
	}

	fn raster(&self) -> &Raster {
		&self.ecw.rasters()[0]
	}

	/// The band that is 0 where the image has no data, and 255 elsewhere.
	pub fn mask_band(&self) -> Option<usize> {
		self.mask_band
	}

	/// The bands to use unless some are selected. A fourth band is near infrared,
	/// not transparency.
	pub fn default_bands(&self) -> Vec<usize> {
		if self.raster().bands() < 3 {
			vec![1]
		} else {
			vec![1, 2, 3]
		}
	}

	pub fn check_bands(&self, bands: &[usize]) -> Result<()> {
		let count = self.raster().bands();
		for band in bands {
			ensure!(*band <= count, "band {band} does not exist, the ECW image has {count}");
		}
		Ok(())
	}

	/// Creates a dataset that describes the whole image, but holds no pixels.
	#[context("Failed to georeference the ECW image")]
	pub fn describe(&self, georeference: &GeoreferenceOverride) -> Result<Dataset> {
		let raster = self.raster();
		let (width, height) = raster.size(0).context("the image has no size")?;
		let mut dataset = DriverManager::get_driver_by_name("VRT")?.create_with_band_type::<u8, _>(
			"",
			width as usize,
			height as usize,
			raster.bands(),
		)?;

		let header = raster.georeference();
		let (pixel_width, pixel_height) = header.pixel_size;
		if header.projection != "RAW" && pixel_width.is_normal() && pixel_height.is_normal() {
			dataset.set_geo_transform(&raster.geo_transform(0))?;
		}
		if let Some(epsg) = header.epsg()
			&& !georeference.has_crs()
		{
			dataset.set_spatial_ref(&get_spatial_ref(epsg)?)?;
		}
		georeference.apply(&mut dataset)?;
		ensure!(
			dataset.spatial_ref().is_ok(),
			"the file names its projection {:?} with the datum {:?}, whose EPSG code is unknown, so it needs `crs`",
			header.projection,
			header.datum
		);
		Ok(dataset)
	}

	/// Decodes what is needed to draw `bbox` with `width` × `height` pixels in Web
	/// Mercator. Returns `None` if the image doesn't reach into `bbox`.
	///
	/// `image` is the dataset from [`describe`](Self::describe), and
	/// `image_bboxes` is the area it covers.
	#[context("Failed to decode a part of the ECW image")]
	pub fn window(
		&self,
		image: &Dataset,
		image_bboxes: &[GeoBBox],
		bbox: &GeoBBox,
		(width, height): (usize, usize),
		bands: &[usize],
	) -> Result<Option<Window>> {
		let Some(Needed { area: needed, density }) = Needed::new(image, image_bboxes, bbox, (width, height))? else {
			return Ok(None);
		};
		let to_ground = image.geo_transform()?;

		let raster = self.raster();
		let reduction = float_to_int::<_, usize>(density.log2().floor().max(0.0))
			.unwrap_or(0)
			.min(raster.max_reduction());
		let (raster_width, raster_height) = raster.size(reduction).context("the resolution is missing")?;
		let scale = 2f64.powi(i32::try_from(reduction)?);
		// The first pixel has the same centre in every resolution.
		let shift = (1.0 - scale) / 2.0;
		// The range of pixels between two positions. The margin is for resampling,
		// and for the curvature between the projected points.
		let range = |min: f64, max: f64, limit: u32| -> Result<(u32, u32)> {
			let (min, max) = ((min - shift) / scale, (max - shift) / scale);
			let margin = 2.0 + (max - min) / 100.0;
			let limit = f64::from(limit);
			let first = float_to_int((min - margin).floor().clamp(0.0, limit))?;
			let last: u32 = float_to_int((max + margin).ceil().clamp(0.0, limit))?;
			Ok((first, last - first))
		};
		let (x, columns) = range(needed[0], needed[2], raster_width)?;
		let (y, rows) = range(needed[1], needed[3], raster_height)?;
		if columns == 0 || rows == 0 {
			return Ok(None);
		}
		log::trace!("decoding {columns}x{rows} pixels at {x},{y} of the ECW image, reduced {reduction} times");

		let area = Area {
			x,
			y,
			width: columns,
			height: rows,
		};
		let bands: Vec<usize> = bands.iter().copied().chain(self.mask_band).collect();
		let pixels = raster.read(reduction, area, &bands)?;
		let size = (columns as usize, rows as usize);
		let mut dataset = DriverManager::get_driver_by_name("MEM")?.create_with_band_type::<u8, _>(
			"",
			size.0,
			size.1,
			raster.bands(),
		)?;
		for (i, &band) in bands.iter().enumerate() {
			let mut values: Vec<u8> = pixels.iter().skip(i).step_by(bands.len()).copied().collect();
			if self.mask_band == Some(band) && i + 1 == bands.len() {
				// Lossy compression leaves values such as 253, which would make tiles
				// inside the image translucent.
				for value in &mut values {
					*value = if *value < 128 { 0 } else { 255 };
				}
			}
			dataset
				.rasterband(band)?
				.write((0, 0), size, &mut Buffer::new(size, values))?;
		}

		let offset = [f64::from(x) * scale + shift, f64::from(y) * scale + shift];
		let (origin_x, origin_y) = to_ground.apply(offset[0], offset[1]);
		dataset.set_spatial_ref(&image.spatial_ref()?)?;
		dataset.set_geo_transform(&[
			origin_x,
			to_ground[1] * scale,
			to_ground[2] * scale,
			origin_y,
			to_ground[4] * scale,
			to_ground[5] * scale,
		])?;
		Ok(Some(Window {
			dataset,
			from_image_pixels: [
				-offset[0] / scale,
				1.0 / scale,
				0.0,
				-offset[1] / scale,
				0.0,
				1.0 / scale,
			],
		}))
	}
}

/// `gradient.ecw` holds the column as red, the row as green, 128 as blue, and
/// 200 as near infrared. Its 256 × 256 pixels of 10 km lie in EPSG:3857, from
/// 1000 km east and 6000 km north on.
#[cfg(test)]
mod tests {
	use rstest::rstest;
	use versatiles_container::TileSource;
	use versatiles_core::TileCoord;
	use versatiles_image::DynamicImageTraitConvert;

	use super::*;
	use crate::{
		PipelineFactory,
		operations::read::from_gdal::cutline_test::{CUTLINE, assert_cut_at_19_degrees},
	};

	const FILE: &str = "../testdata/gradient.ecw";
	const PIXEL_METERS: f64 = 10_000.0;
	const ORIGIN: [f64; 2] = [1_000_000.0, 6_000_000.0];

	async fn source(arguments: &str) -> Result<Box<dyn TileSource>> {
		PipelineFactory::new_dummy()
			.operation_from_vpl(&format!("from_gdal_raster filename='{FILE}' {arguments}"))
			.await
	}

	/// The header places the image. In every resolution of the file, colours
	/// stay where they are: an error of half a reduced pixel would show.
	#[rstest]
	#[case::reduced_twice(TileCoord::new(1, 1, 0)?, 500)]
	#[case::reduced_once(TileCoord::new(2, 2, 1)?, 2000)]
	#[case::almost_full(TileCoord::new(3, 4, 2)?, 5000)]
	#[case::full(TileCoord::new(4, 8, 6)?, 20_000)]
	#[case::enlarged(TileCoord::new(6, 36, 23)?, 65_000)]
	#[tokio::test(flavor = "multi_thread")]
	async fn colours_are_where_the_header_puts_them(#[case] coord: TileCoord, #[case] min_checked: u32) -> Result<()> {
		let level = coord.level;
		let source = source(&format!("tile_size=256 level_min={level} level_max={level}")).await?;
		let image = source
			.tile(&coord)
			.await?
			.expect("the image lies in this tile")
			.into_image()?;
		let bbox = coord.to_geo_bbox().to_mercator();
		let meters = (bbox[2] - bbox[0]) / 256.0;
		// How far a pixel of the tile reaches into the image.
		let reach = (meters / PIXEL_METERS).max(1.0) * 4.0;

		let (mut checked, mut sum) = (0, [0.0; 2]);
		for (i, pixel) in image.iter_pixels().enumerate() {
			let center = [(i % 256) as f64 + 0.5, (i / 256) as f64 + 0.5];
			let position = [
				(bbox[0] + center[0] * meters - ORIGIN[0]) / PIXEL_METERS,
				(ORIGIN[1] - bbox[3] + center[1] * meters) / PIXEL_METERS,
			];
			if position.iter().all(|&p| p > reach && p < 256.0 - reach) {
				assert_eq!(pixel[2..], [128, 255], "at {position:?}");
				checked += 1;
				for axis in 0..2 {
					let error = f64::from(pixel[axis]) - (position[axis] - 0.5);
					assert!(error.abs() < reach / 2.0, "{error} at {position:?}");
					sum[axis] += error;
				}
			} else if position.iter().any(|&p| p < -reach || p > 256.0 + reach) {
				assert_eq!(pixel[3], 0, "at {position:?}");
			}
		}
		assert!(checked > min_checked, "only {checked} pixels were checked");
		for error in sum.map(|sum| sum / f64::from(checked)) {
			assert!(error.abs() < 0.3, "the image is off by {error} pixels");
		}
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn selects_bands() -> Result<()> {
		let source = source("tile_size=256 level_max=5 bands='4,3,3'").await?;
		let image = source.tile(&TileCoord::new(5, 17, 12)?).await?.unwrap().into_image()?;
		for (i, pixel) in image.iter_pixels().enumerate() {
			assert_eq!(pixel, [200, 128, 128, 255], "at pixel {i}");
		}
		Ok(())
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn a_cutline_clips_the_image() -> Result<()> {
		let cutline = assert_fs::NamedTempFile::new("cutline.geojson")?;
		std::fs::write(cutline.path(), CUTLINE)?;
		let source = source(&format!(
			"crs=4326 bounds='14,49,24,55' level_min=7 level_max=7 cutline='{}'",
			cutline.path().display()
		))
		.await?;
		assert_cut_at_19_degrees(&*source).await
	}

	/// `masked.ecw` has 128 × 128 pixels of 10 km in EPSG:3857, from 0° east and
	/// 0° north on. The left half is black and masked, the right half has the
	/// colours 200, 100, 50, and 150 as near infrared.
	#[rstest]
	#[case("", [200, 100, 50])]
	#[case("bands='4,1,2'", [150, 200, 100])]
	#[tokio::test(flavor = "multi_thread")]
	async fn the_fifth_band_masks_the_image(#[case] bands: &str, #[case] color: [u8; 3]) -> Result<()> {
		let source = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_gdal_raster filename='../testdata/masked.ecw' tile_size=256 level_min=4 level_max=4 {bands}"
			))
			.await?;
		// 9.8 km per pixel, so the tile covers about the whole image.
		let coord = TileCoord::new(4, 8, 8)?;
		let image = source
			.tile(&coord)
			.await?
			.expect("the image lies in this tile")
			.into_image()?;
		let image_pixel = 9783.94 / PIXEL_METERS;
		for (i, pixel) in image.iter_pixels().enumerate() {
			let x = ((i % 256) as f64 + 0.5) * image_pixel;
			let y = ((i / 256) as f64 + 0.5) * image_pixel;
			if (66.0..126.0).contains(&x) && y < 126.0 {
				assert_eq!(pixel, [color[0], color[1], color[2], 255], "at {x}, {y}");
			} else if !(62.0..130.0).contains(&x) || y > 130.0 {
				assert_eq!(pixel[3], 0, "at {x}, {y}");
			}
		}
		Ok(())
	}

	#[rstest]
	#[case::mask(&[[90, 80, 70, 255], [0, 0, 0, 0]], true)]
	#[case::compressed_mask(&[[90, 80, 70, 251], [3, 0, 4, 6]], true)]
	#[case::everything_is_valid(&[[90, 80, 70, 255], [0, 0, 0, 255]], true)]
	#[case::another_colour(&[[90, 80, 70, 100], [0, 0, 0, 0]], false)]
	#[case::it_would_hide_colours(&[[90, 80, 70, 0], [0, 0, 0, 0]], false)]
	fn recognises_a_mask(#[case] pixels: &[[u8; 4]], #[case] expected: bool) {
		assert_eq!(looks_like_a_mask(pixels.as_flattened()), expected);
	}

	#[tokio::test(flavor = "multi_thread")]
	async fn a_missing_band_is_an_error() {
		let error = format!("{:#}", source("bands=5").await.err().unwrap());
		assert!(error.contains("band 5 does not exist, the ECW image has 4"), "{error}");
	}

	/// The names of other projections are not translated, so the error says what
	/// the file contains and what is needed.
	#[test]
	fn an_unknown_projection_needs_a_crs() -> Result<()> {
		let folder = assert_fs::TempDir::new()?;
		let path = folder.path().join("lyon.ECW");
		let mut file = std::fs::read(FILE)?;
		file[73..89].copy_from_slice(b"LMCC46Z5\0\0\0\0\0\0\0\0");
		std::fs::write(&path, &file)?;

		let source = EcwSource::open(&path)?.expect("an ECW file");
		let error = format!("{:#}", source.describe(&GeoreferenceOverride::default()).unwrap_err());
		assert!(
			error.contains("\"LMCC46Z5\"") && error.ends_with("so it needs `crs`"),
			"{error}"
		);

		let georeference = GeoreferenceOverride::parse(Some(3946), None, None)?;
		let dataset = source.describe(&georeference)?;
		assert_eq!(dataset.spatial_ref()?.auth_code()?, 3946);
		assert_eq!(dataset.geo_transform()?[0], ORIGIN[0]);
		assert_eq!(std::fs::read_dir(folder.path())?.count(), 1, "GDAL wrote a file");
		Ok(())
	}

	#[test]
	fn only_ecw_files_are_opened() -> Result<()> {
		assert!(EcwSource::open(Path::new("../testdata/gradient.tif"))?.is_none());
		assert!(EcwSource::open(Path::new("../testdata/missing.ecw")).is_err());
		Ok(())
	}

	#[test]
	fn an_area_outside_the_image_is_empty() -> Result<()> {
		let source = EcwSource::open(Path::new(FILE))?.expect("an ECW file");
		let image = source.describe(&GeoreferenceOverride::default())?;
		let covered = [GeoBBox::new(9.0, 29.5, 32.0, 47.3)?];
		let elsewhere = GeoBBox::new(-60.0, -10.0, -50.0, 0.0)?;
		assert!(source.window(&image, &covered, &elsewhere, (256, 256), &[1])?.is_none());
		Ok(())
	}
}
