mod cutline;
pub mod dem;
mod gdal_pool;
mod georef;
pub(crate) mod grids;
mod instance;
pub mod raster;
mod resample;
#[cfg(test)]
mod rotation_tests;
pub(crate) mod spatial_ref;
mod warp_cancel;

use anyhow::{Context, Result};
use cutline::Cutline;
use gdal_pool::GdalPool;
use georef::{CrsExtent, GeoreferenceOverride, RasterTransform};
use instance::Instance;
use resample::ResampleAlg;
use spatial_ref::{geographic_for, get_spatial_ref, web_mercator_for};
use versatiles_core::{GeoBBox, TilePyramid};
use warp_cancel::stop_warp_when_cancelled;

/// The tiles of a GDAL source from `level_min` to `level_max`, and the bounds
/// for its TileJSON, both limited to the box of the cutline if there is one.
///
/// `bboxes` are one box, or two if the dataset crosses the antimeridian, see
/// [`Instance::bboxes`]. The tiles cover each of them, so the longitudes in
/// between are never read (#354). The bounds are one box around all of them,
/// which spans all longitudes in that case, because TileJSON bounds can't cross
/// the antimeridian either.
fn tile_pyramid_and_bounds(
	bboxes: &[GeoBBox],
	cutline_bbox: Option<&GeoBBox>,
	level_min: u8,
	level_max: u8,
) -> Result<(TilePyramid, GeoBBox)> {
	let (first, rest) = bboxes.split_first().context("the dataset covers no area")?;
	let mut bounds = *first;
	let mut tile_pyramid = TilePyramid::from_geo_bbox(level_min, level_max, first)?;
	for bbox in rest {
		bounds.extend(bbox);
		tile_pyramid.union(&TilePyramid::from_geo_bbox(level_min, level_max, bbox)?);
	}
	if let Some(cutline_bbox) = cutline_bbox {
		bounds.intersect(cutline_bbox);
		tile_pyramid.intersect_geo_bbox(cutline_bbox)?;
	}
	Ok((tile_pyramid, bounds))
}

/// End to end, a cutline clips the tiles where it lies, for both operations.
#[cfg(test)]
pub(crate) mod cutline_test {
	use anyhow::Result;
	use versatiles_container::TileSource;
	use versatiles_core::{GeoBBox, TileBBox};

	/// The area of the test data: 14…24° E, 49…55° N.
	pub const DATA: [f64; 4] = [14.0, 49.0, 24.0, 55.0];

	/// A cutline around the western half of [`DATA`], up to 19° E.
	pub const CUTLINE: &str =
		r#"{"type": "Polygon", "coordinates": [[[14, 49], [19, 49], [19, 55], [14, 55], [14, 49]]]}"#;

	/// Checks that `source`, made from [`DATA`] with [`CUTLINE`], ends at 19° E:
	/// at zoom 7, no tile lies east of it, and in the tiles across it, the
	/// pixels just west of 19° E hold data and those just east of it are
	/// transparent.
	pub async fn assert_cut_at_19_degrees(source: &dyn TileSource) -> Result<()> {
		let bbox = TileBBox::from_geo_bbox(7, &GeoBBox::try_from(DATA)?)?;
		let tiles = source.tile_stream(bbox).await?.to_vec().await;

		let mut across = 0;
		for (coord, tile) in tiles {
			let geo = coord.to_geo_bbox();
			assert!(geo.x_min < 19.0, "{coord:?} lies east of the cutline");
			if geo.x_max <= 19.0 {
				continue;
			}
			across += 1;
			let image = tile.into_image()?.to_rgba8();
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				reason = "the longitudes asked for lie within the tile, so the column does too"
			)]
			let column = |lon: f64| ((lon - geo.x_min) / (geo.x_max - geo.x_min) * f64::from(image.width())) as u32;
			let image = &image;
			let alpha = |x: u32| (0..image.height()).map(move |y| image.get_pixel(x, y)[3]);
			assert!(
				alpha(column(18.97)).any(|a| a == 255),
				"{coord:?} has no data west of 19° E"
			);
			assert!(alpha(column(19.03)).all(|a| a == 0), "{coord:?} has data east of 19° E");
		}
		assert!(across > 0, "no tile reaches across 19° E");
		Ok(())
	}
}
