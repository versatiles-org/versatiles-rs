use std::fmt::Debug;

use anyhow::{Context, Result, anyhow, ensure};
use gdal::{
	Dataset, GeoTransform, GeoTransformEx,
	spatial_ref::{CoordTransform, SpatialRef},
	vector::Geometry,
};
use versatiles_core::GeoBBox;
use versatiles_derive::context;

use super::get_spatial_ref;

#[derive(Debug)]
pub struct Instance {
	dataset: Dataset,
	age: u32,
}

impl Instance {
	/// Create a new GDAL dataset instance wrapper.
	pub fn new(dataset: Dataset) -> Self {
		Self { dataset, age: 0 }
	}

	/// Get the current age of the GDAL dataset instance.
	pub fn age(&self) -> u32 {
		self.age
	}

	/// Cleanup the GDAL dataset instance, incrementing its age and flushing
	/// any in-memory write cache to disk.
	///
	/// # Errors
	/// Returns an error if `flush_cache` fails (e.g. underlying I/O error).
	pub fn cleanup(&mut self) -> Result<()> {
		self.age = self.age.wrapping_add(1);
		self.dataset.flush_cache().context("gdal flush_cache failed")?;
		Ok(())
	}

	/// Access the underlying GDAL dataset.
	pub fn dataset(&self) -> &Dataset {
		&self.dataset
	}

	/// The dataset's geotransform, or an error naming the arguments that supply one.
	///
	/// GDAL's own error is only logged, not wrapped: it has an empty message, and
	/// would end the error chain in place of the advice.
	fn geo_transform(&self) -> Result<GeoTransform> {
		self.dataset.geo_transform().map_err(|error| {
			log::debug!("GDAL returned no geotransform: {error}");
			anyhow!("the raster has no georeferencing, so it needs `crs` plus `bounds` or `geo_transform`")
		})
	}

	/// The dataset's coordinate reference system, or an error naming the argument
	/// that supplies one. GDAL's own error is only logged, as in
	/// [`geo_transform`](Self::geo_transform).
	fn spatial_ref(&self) -> Result<SpatialRef> {
		self.dataset.spatial_ref().map_err(|error| {
			log::debug!("GDAL returned no spatial reference: {error}");
			anyhow!("the raster has no coordinate reference system, so it needs `crs`")
		})
	}

	#[context("Failed to compute bounding box for GDAL dataset")]
	pub fn bbox(&self) -> Result<GeoBBox> {
		log::trace!("Computing dataset_bbox()");
		let gt = self.geo_transform()?;

		log::trace!("geo transform: {gt:?}");

		let width = self.dataset.raster_size().0;
		let height = self.dataset.raster_size().1;
		let spatial_ref = self.spatial_ref()?;

		log::trace!("size: {width}x{height}");
		log::trace!("spatial reference: {:?}", spatial_ref.to_pretty_wkt());

		let coord_transform = CoordTransform::new(&spatial_ref, &get_spatial_ref(4326)?)
			.context("Failed to create coordinate transform to EPSG:4326")?;

		// The envelope of all four corners, since any of them can be the outermost
		// one when the raster is rotated or skewed.
		// transform_bounds expects [min_x, min_y, max_x, max_y]
		let (width, height) = (width as f64, height as f64);
		let mut envelope = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
		for (column, row) in [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)] {
			let (x, y) = gt.apply(column, row);
			envelope = [
				envelope[0].min(x),
				envelope[1].min(y),
				envelope[2].max(x),
				envelope[3].max(y),
			];
		}
		let bounds = coord_transform.transform_bounds(&envelope, 21)?;

		// Coordinates seem to be flipped in OGREnvelope
		let mut bbox = GeoBBox::new_normalized(bounds[0], bounds[1], bounds[2], bounds[3]);
		bbox.limit_to_mercator();

		log::trace!("bounding box: {bbox:?}");
		Ok(bbox)
	}

	/// Estimate the dataset's native pixel size **in meters/pixel (EPSG:3857)**.
	///
	/// Implementation details:
	/// * Samples nine pixels spread over the raster. For each, transforms the pixel
	///   and its right/down neighbors to 3857 and takes the smaller of the two
	///   neighbor distances, which also holds for a rotated or skewed raster.
	/// * Takes the smallest of the nine.
	/// * Returns a strictly positive finite value or an error.
	#[context("Failed to compute pixel size for GDAL dataset")]
	pub fn pixel_size(&self) -> Result<f64> {
		log::trace!("Computing dataset_pixel_size()");
		let gt = self.geo_transform()?;

		let srs = self.spatial_ref()?;

		// Helper to map pixel (col,row) to georeferenced coordinates
		let pixel_to_size = |col: f64, row: f64| -> Result<f64> {
			let point = |column: f64, row: f64| -> (f64, f64, f64) {
				let (x, y) = gt.apply(column, row);
				(x, y, 0.0)
			};

			let mut geom = Geometry::empty(gdal_sys::OGRwkbGeometryType::wkbLineString)?;
			geom.add_point(point(col, row));
			geom.add_point(point(col + 1.0, row));
			geom.add_point(point(col, row + 1.0));
			geom.set_spatial_ref(srs.clone());
			geom.transform_to_inplace(&get_spatial_ref(3857)?)?;

			let mut p = vec![];
			geom.get_points(&mut p);

			let p0 = &p[0];
			let px = &p[1];
			let py = &p[2];
			let ax = (px.0 - p0.0).powi(2) + (px.1 - p0.1).powi(2);
			let ay = (py.0 - p0.0).powi(2) + (py.1 - p0.1).powi(2);

			Ok(ax.min(ay).sqrt())
		};

		let (width, height) = self.dataset.raster_size();
		let mut size_min = f64::MAX;
		for y in [0.1, 0.5, 0.9] {
			for x in [0.1, 0.5, 0.9] {
				let px = (width as f64) * x;
				let py = (height as f64) * y;
				if let Ok(size) = pixel_to_size(px, py)
					&& size > 0.0
					&& size < size_min
				{
					size_min = size;
				}
			}
		}

		log::trace!("pixel_size: {size_min:.6}");
		ensure!(
			size_min.is_finite() && size_min > 0.0,
			"Invalid pixel size in meters computed"
		);
		Ok(size_min)
	}
}

#[cfg(test)]
mod tests {
	use gdal::DriverManager;
	use rstest::rstest;

	use super::*;

	fn mem_dataset(w: usize, h: usize, bands: usize) -> Dataset {
		let driver = DriverManager::get_driver_by_name("MEM").expect("MEM driver");
		driver
			.create_with_band_type::<u8, _>("", w, h, bands)
			.expect("create mem dataset")
	}

	#[test]
	fn age_increments_monotonically() {
		let ds = mem_dataset(1, 1, 1);
		let mut inst = Instance::new(ds);
		assert_eq!(inst.age(), 0);
		inst.cleanup().unwrap();
		assert_eq!(inst.age(), 1);
		inst.cleanup().unwrap();
		assert_eq!(inst.age(), 2);
	}

	/// A rotated or skewed raster reaches as far as its outermost corners (#344).
	#[rstest]
	#[case::north_up([10.0, 0.1, 0.0, 20.0, 0.0, -0.1], [10.0, 10.0, 20.0, 20.0])]
	#[case::rotated_by_45_degrees([15.0, 0.05, -0.05, 20.0, -0.05, -0.05], [10.0, 10.0, 20.0, 20.0])]
	#[case::quarter_turn([20.0, 0.0, -0.1, 20.0, -0.1, 0.0], [10.0, 10.0, 20.0, 20.0])]
	#[case::rows_skewed([10.0, 0.1, 0.05, 20.0, 0.0, -0.1], [10.0, 10.0, 25.0, 20.0])]
	#[case::columns_skewed([10.0, 0.1, 0.0, 20.0, 0.05, -0.1], [10.0, 10.0, 20.0, 25.0])]
	fn bbox_covers_every_corner(#[case] transform: GeoTransform, #[case] expected: [f64; 4]) -> Result<()> {
		let mut ds = mem_dataset(100, 100, 1);
		ds.set_spatial_ref(&get_spatial_ref(4326)?)?;
		ds.set_geo_transform(&transform)?;

		let bbox = Instance::new(ds).bbox()?.as_array();
		for (actual, expected) in bbox.into_iter().zip(expected) {
			assert!((actual - expected).abs() < 1e-6, "{bbox:?}");
		}
		Ok(())
	}

	/// Turning a raster does not change how large its pixels are.
	#[rstest]
	#[case::north_up([0.0, 10.0, 0.0, 0.0, 0.0, -10.0])]
	#[case::rotated([0.0, 8.0, 6.0, 0.0, 6.0, -8.0])]
	#[case::quarter_turn([0.0, 0.0, -10.0, 0.0, -10.0, 0.0])]
	fn pixel_size_is_independent_of_rotation(#[case] transform: GeoTransform) -> Result<()> {
		let mut ds = mem_dataset(100, 100, 1);
		ds.set_spatial_ref(&get_spatial_ref(3857)?)?;
		ds.set_geo_transform(&transform)?;

		let size = Instance::new(ds).pixel_size()?;
		assert!((size - 10.0).abs() < 1e-6, "{size}");
		Ok(())
	}

	/// Missing georeferencing is reported by what would supply it, as the last
	/// part of the error chain (#347).
	#[rstest]
	#[case::nothing(false, false, "so it needs `crs` plus `bounds` or `geo_transform`")]
	#[case::only_a_crs(true, false, "so it needs `crs` plus `bounds` or `geo_transform`")]
	#[case::only_a_position(false, true, "no coordinate reference system, so it needs `crs`")]
	fn missing_georeferencing_names_the_arguments(
		#[case] has_crs: bool,
		#[case] has_position: bool,
		#[case] expected: &str,
	) -> Result<()> {
		let mut ds = mem_dataset(10, 10, 1);
		if has_crs {
			ds.set_spatial_ref(&get_spatial_ref(4326)?)?;
		}
		if has_position {
			ds.set_geo_transform(&[0.0, 1.0, 0.0, 10.0, 0.0, -1.0])?;
		}
		let inst = Instance::new(ds);

		for error in [inst.bbox().unwrap_err(), inst.pixel_size().unwrap_err()] {
			let msg = format!("{error:#}");
			assert!(msg.ends_with(expected), "{msg}");
		}
		Ok(())
	}

	#[rstest]
	#[case( 3857, [-2e7, -2e7, 2e7, 2e7], [-179.663, -85.022, 179.663, 85.022])]
	#[case( 4326, [-10.0, -20.0, 30.0, 40.0], [-10.0, -20.0, 30.0, 40.0])]
	#[case(25832, [186073.6, 2214294.0, 714984.2, 5542944.0], [4.623, 20.0, 12.0, 50.039])]
	fn test_bbox(#[case] epsg: u32, #[case] bbox_in: [f64; 4], #[case] bbox_out: [f64; 4]) -> Result<()> {
		let mut ds = mem_dataset(100, 100, 1);
		ds.set_spatial_ref(&get_spatial_ref(epsg)?)?;
		ds.set_geo_transform(&[
			bbox_in[0],
			(bbox_in[2] - bbox_in[0]) / 100.0,
			0.0,
			bbox_in[3],
			0.0,
			(bbox_in[1] - bbox_in[3]) / 100.0,
		])?;
		let inst = Instance::new(ds);
		let bbox = inst.bbox()?;

		if (bbox.x_min - bbox_out[0]).abs() > 1e-3
			|| (bbox.y_min - bbox_out[1]).abs() > 1e-3
			|| (bbox.x_max - bbox_out[2]).abs() > 1e-3
			|| (bbox.y_max - bbox_out[3]).abs() > 1e-3
		{
			panic!(
				"bbox {:?} is not equal to expected {:?}",
				bbox.as_array().map(|v| (v * 1000.0).round() / 1000.0),
				bbox_out
			);
		}
		Ok(())
	}
}
