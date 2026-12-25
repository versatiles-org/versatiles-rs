//! Shared test utilities and fixtures for the versatiles_container crate.
//!
//! This module provides common test helpers that can be reused across test modules,
//! including downstream crates that pull `versatiles_container` with the `test`
//! feature enabled.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use versatiles_core::{TileBBox, TileJSON, TilePyramid, TileStream};
use versatiles_image::{DynamicImage, ImageBuffer};

use crate::{ReadPlan, SharedTileSource, SourceType, Tile, TileSource, TileSourceMetadata};

/// Creates a tiny 2x2 RGB test image with known pixel values.
///
/// Pixel layout:
/// - (0,0): red (255, 0, 0)
/// - (1,0): green (0, 255, 0)
/// - (0,1): blue (0, 0, 255)
/// - (1,1): misc (10, 20, 30)
#[must_use]
pub fn tiny_rgb_image() -> DynamicImage {
	let data = vec![
		255, 0, 0, // red
		0, 255, 0, // green
		0, 0, 255, // blue
		10, 20, 30, // misc
	];
	DynamicImage::ImageRgb8(ImageBuffer::from_vec(2, 2, data).expect("vec->img"))
}

/// Asserts that a source's `tile_coord_stream` and `tile_stream` produce the
/// same number of items for the given `bbox`.
///
/// This invariant is required by the [`TileSource`] trait:
/// any implementation that diverges between the two streams will silently
/// break the converter's progress accounting (and any other code that counts
/// via the lighter `tile_coord_stream`). See the trait docs for the rationale.
///
/// # Panics
/// Panics with a useful message when the two counts disagree.
pub async fn assert_stream_counts_agree(source: &dyn TileSource, bbox: TileBBox) -> Result<()> {
	let coord_count = source.tile_coord_stream(bbox).await?.drain_and_count().await;
	let tile_count = source.tile_stream(bbox).await?.to_vec().await.len() as u64;
	assert_eq!(
		coord_count, tile_count,
		"TileSource invariant violated for bbox {bbox:?}: tile_coord_stream yielded {coord_count}, tile_stream yielded {tile_count}",
	);
	Ok(())
}

/// A source that records the [`ReadPlan`] it is given and the requests it gets,
/// to test that an operation or a wrapper on top of it passes the plan on.
#[derive(Debug)]
pub struct PlanRecorder {
	source: SharedTileSource,
	log: PlanLog,
}

/// What a [`PlanRecorder`] has seen.
#[derive(Clone, Debug, Default)]
pub struct PlanLog(Arc<Mutex<PlanLogEntries>>);

#[derive(Debug, Default)]
struct PlanLogEntries {
	plan: Option<ReadPlan>,
	/// Each request with the step it was made in. Requests from before the plan,
	/// such as measuring a tile, are not kept.
	requests: Vec<(usize, TileBBox)>,
}

impl PlanRecorder {
	/// Wraps `source`. The log fills once the recorder is read.
	#[must_use]
	pub fn new(source: SharedTileSource) -> (Self, PlanLog) {
		let log = PlanLog::default();
		(
			Self {
				source,
				log: log.clone(),
			},
			log,
		)
	}
}

impl PlanLog {
	/// The plan the source was given last.
	#[must_use]
	pub fn plan(&self) -> Option<ReadPlan> {
		self.0.lock().expect("poisoned mutex").plan.clone()
	}

	/// Asserts that a finished traversal requested in each step exactly the
	/// boxes the plan announced for it, and returns their number.
	///
	/// # Panics
	/// Panics if there was no plan, if it is not finished, or if a request
	/// differs from it.
	#[must_use = "a plan without boxes is kept trivially, so check the number"]
	pub fn assert_kept(&self) -> usize {
		let log = self.0.lock().expect("poisoned mutex");
		let plan = log.plan.as_ref().expect("the source was not given a plan");
		assert_eq!(plan.current_step(), plan.steps().len(), "the plan is not finished");

		// The boxes of one step may be read in any order.
		let sorted = |boxes: &mut dyn Iterator<Item = TileBBox>| {
			let mut boxes: Vec<String> = boxes.map(|bbox| bbox.to_string()).collect();
			boxes.sort();
			boxes
		};
		for (index, step) in plan.steps().enumerate() {
			let requested = log.requests.iter().filter(|(step, _)| *step == index);
			assert_eq!(
				sorted(&mut requested.map(|(_, bbox)| *bbox)),
				sorted(&mut step.iter().copied()),
				"requests (left) differ from the plan (right) in step {index}"
			);
		}
		let planned = plan.steps().map(<[TileBBox]>::len).sum();
		assert_eq!(log.requests.len(), planned, "there were requests after the last step");
		planned
	}
}

#[async_trait]
impl TileSource for PlanRecorder {
	fn source_type(&self) -> Arc<SourceType> {
		self.source.source_type()
	}

	fn metadata(&self) -> &TileSourceMetadata {
		self.source.metadata()
	}

	fn tilejson(&self) -> &TileJSON {
		self.source.tilejson()
	}

	async fn tile_pyramid(&self) -> Result<Arc<TilePyramid>> {
		self.source.tile_pyramid().await
	}

	async fn prepare(&self, plan: &ReadPlan) -> Result<()> {
		*self.log.0.lock().expect("poisoned mutex") = PlanLogEntries {
			plan: Some(plan.clone()),
			requests: Vec::new(),
		};
		Ok(())
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		{
			let mut log = self.log.0.lock().expect("poisoned mutex");
			// An empty box is no request; plans leave them out.
			if let Some(step) = log.plan.as_ref().map(ReadPlan::current_step)
				&& !bbox.is_empty()
			{
				log.requests.push((step, bbox));
			}
		}
		self.source.tile_stream(bbox).await
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		self.source.tile_coord_stream(bbox).await
	}
}

#[cfg(test)]
mod tests {
	use versatiles_image::GenericImageView;

	use super::*;

	#[test]
	fn tiny_rgb_image_has_expected_dimensions() {
		let img = tiny_rgb_image();
		assert_eq!(img.dimensions(), (2, 2));
	}

	#[test]
	fn tiny_rgb_image_has_expected_pixels() {
		let img = tiny_rgb_image();
		let p00 = img.get_pixel(0, 0);
		let p10 = img.get_pixel(1, 0);
		let p01 = img.get_pixel(0, 1);
		let p11 = img.get_pixel(1, 1);

		assert_eq!(p00.0[0..3], [255, 0, 0]); // red
		assert_eq!(p10.0[0..3], [0, 255, 0]); // green
		assert_eq!(p01.0[0..3], [0, 0, 255]); // blue
		assert_eq!(p11.0[0..3], [10, 20, 30]); // misc
	}
}
