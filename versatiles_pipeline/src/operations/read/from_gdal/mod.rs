mod cutline;
pub mod dem;
mod gdal_pool;
mod georef;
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
use spatial_ref::get_spatial_ref;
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
