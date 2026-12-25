//! The complete list of reads a traversal is going to make.
//!
//! See [`ReadPlan`].

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use versatiles_core::TileBBox;

use super::KeptBlocks;

/// What a consumer is going to request from a source, in order.
///
/// [`traverse_all_tiles`](crate::TileSourceTraverseExt::traverse_all_tiles)
/// works it out before its first read and hands it to
/// [`TileSource::prepare`](crate::TileSource::prepare). A source that builds
/// tiles from each other can tell from it which of them are needed again, and
/// when for the last time.
///
/// The plan is a list of steps. The boxes of one step may be read in any order
/// and at the same time; the next step starts once all of them are read. Boxes
/// are clipped to what the consumer wants, and no box is empty. A step can be
/// empty, though: an operation that asks its own source for less leaves the
/// boxes out, not the step, so that a step has the same index everywhere in a
/// pipeline.
///
/// It is a promise by the consumer, not a restriction. A source has to answer
/// any other request correctly too, since it can be shared, for example with a
/// tile server.
///
/// Cloning is cheap: the clones share the list and the progress.
#[derive(Clone)]
pub struct ReadPlan {
	/// The boxes of all steps. One list, because there can be millions of steps
	/// with a single box.
	boxes: Arc<[TileBBox]>,
	/// For each step, the index in `boxes` its boxes end at.
	ends: Arc<[usize]>,
	progress: ReadProgress,
	kept_blocks: Option<Arc<KeptBlocks>>,
}

impl ReadPlan {
	/// A plan with the given `steps`, of which none is finished.
	#[must_use]
	pub fn new<S>(steps: impl IntoIterator<Item = S>) -> Self
	where
		S: IntoIterator<Item = TileBBox>,
	{
		Self::with_progress(steps, ReadProgress::default())
	}

	fn with_progress<S>(steps: impl IntoIterator<Item = S>, progress: ReadProgress) -> Self
	where
		S: IntoIterator<Item = TileBBox>,
	{
		let mut boxes = Vec::new();
		let mut ends = Vec::new();
		for step in steps {
			boxes.extend(step.into_iter().filter(|bbox| !bbox.is_empty()));
			ends.push(boxes.len());
		}
		Self {
			boxes: boxes.into(),
			ends: ends.into(),
			progress,
			kept_blocks: None,
		}
	}

	/// This plan, for a conversion that saves its progress: operations have to
	/// register the blocks they keep between steps.
	#[must_use]
	pub fn with_kept_blocks(mut self, kept_blocks: Arc<KeptBlocks>) -> Self {
		self.kept_blocks = Some(kept_blocks);
		self
	}

	/// Where to register blocks that are kept between steps. `None` if the
	/// conversion does not save its progress.
	#[must_use]
	pub fn kept_blocks(&self) -> Option<&KeptBlocks> {
		self.kept_blocks.as_deref()
	}

	/// The plan for the source of an operation that answers a request for a box
	/// by requesting `map` of it.
	///
	/// Shares the progress with this plan. A box that `map` leaves empty is
	/// dropped.
	#[must_use]
	pub fn map_boxes(&self, map: impl Fn(TileBBox) -> TileBBox) -> Self {
		self.with_boxes(self.steps().map(|step| step.iter().map(|bbox| map(*bbox))))
	}

	/// The plan for the source of an operation that requests other boxes than it
	/// is asked for, given for each step of this plan.
	///
	/// Shares the progress with this plan.
	///
	/// # Panics
	/// Panics if `steps` has another length than this plan.
	#[must_use]
	pub fn with_boxes<S>(&self, steps: impl IntoIterator<Item = S>) -> Self
	where
		S: IntoIterator<Item = TileBBox>,
	{
		let mut plan = Self::with_progress(steps, self.progress.clone());
		plan.kept_blocks.clone_from(&self.kept_blocks);
		assert_eq!(plan.ends.len(), self.ends.len(), "a derived plan needs the same steps");
		plan
	}

	/// The boxes of each step.
	pub fn steps(&self) -> impl ExactSizeIterator<Item = &[TileBBox]> {
		self.ends.iter().enumerate().map(|(index, end)| {
			let start = index.checked_sub(1).map_or(0, |previous| self.ends[previous]);
			&self.boxes[start..*end]
		})
	}

	/// The index of the step being read, which is the number of finished ones.
	/// Once everything is read, it is the number of steps.
	#[must_use]
	pub fn current_step(&self) -> usize {
		self.progress.current_step()
	}

	/// The progress of this plan and of every plan derived from it, to keep
	/// without the boxes.
	#[must_use]
	pub fn progress(&self) -> ReadProgress {
		self.progress.clone()
	}
}

impl std::fmt::Debug for ReadPlan {
	/// Without the boxes, which can be millions.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ReadPlan")
			.field("steps", &self.ends.len())
			.field("boxes", &self.boxes.len())
			.field("current_step", &self.current_step())
			.finish()
	}
}

/// How far a [`ReadPlan`] has been read. Separate from the plan, so that who
/// only needs the steps does not have to keep the boxes.
#[derive(Clone, Debug, Default)]
pub struct ReadProgress(Arc<AtomicUsize>);

impl ReadProgress {
	/// See [`ReadPlan::current_step`].
	#[must_use]
	pub fn current_step(&self) -> usize {
		self.0.load(Ordering::Acquire)
	}

	/// Records that every box of the current step is read.
	pub(crate) fn finish_step(&self) {
		self.0.fetch_add(1, Ordering::Release);
	}
}

#[cfg(test)]
mod tests {
	use anyhow::Result;
	use rstest::rstest;
	use versatiles_core::{Stage, TileCompression, TileFormat, TilePyramid};

	use super::*;
	use crate::{
		MeasuredSource, MockReader, TileSource, TileSourceMetadata, TileSourceTraverseExt, TilesConvertReader,
		TilesConverterParameters, TilesRuntime, Traversal, TraversalOrder,
		testing::{PlanLog, PlanRecorder},
	};

	fn steps(plan: &ReadPlan) -> Vec<Vec<TileBBox>> {
		plan.steps().map(<[TileBBox]>::to_vec).collect()
	}

	#[test]
	fn a_derived_plan_keeps_its_steps_and_shares_the_progress() -> Result<()> {
		let level3 = TileBBox::new_full(3)?;
		let level2 = TileBBox::new_full(2)?;
		let level1 = TileBBox::new_full(1)?;
		let plan = ReadPlan::new([vec![level3], vec![level2, level1], vec![level3, level1]]);
		assert_eq!(steps(&plan), [vec![level3], vec![level2, level1], vec![level3, level1]]);

		let derived = plan.map_boxes(|bbox| {
			if bbox.level() == 3 {
				TileBBox::new_empty(3).unwrap()
			} else {
				bbox
			}
		});
		assert_eq!(
			steps(&derived),
			[vec![], vec![level2, level1], vec![level1]],
			"the first step is empty, but still there"
		);

		assert_eq!((plan.current_step(), derived.current_step()), (0, 0));
		plan.progress().finish_step();
		assert_eq!((plan.current_step(), derived.current_step()), (1, 1));
		Ok(())
	}

	/// Reads `source` as a writer would that wants blocks of `write_size` tiles.
	async fn read_all(source: &dyn TileSource, write_size: u32) -> Result<()> {
		source
			.traverse_all_tiles(
				&Traversal::new_any_size(write_size, write_size)?,
				|_bbox, stream| {
					Box::pin(async move {
						stream.drain_and_count().await;
						Ok(())
					})
				},
				TilesRuntime::new_silent(),
			)
			.await
	}

	/// A source of three levels, read in blocks of 2×2 tiles.
	fn recorder(order: TraversalOrder) -> Result<(PlanRecorder, PlanLog)> {
		let metadata = TileSourceMetadata::new(
			TileFormat::MVT,
			TileCompression::Uncompressed,
			Traversal::new(order, 1, 2)?,
			None,
		);
		let source = MockReader::new_mock(TilePyramid::new_full_up_to(3), metadata)?;
		Ok(PlanRecorder::new(source.into_shared()))
	}

	/// `write_size` 2 streams each block; 4 and 8 collect several first, in one
	/// step or, depth-first, in several.
	#[rstest]
	#[case::streamed(TraversalOrder::AnyOrder, 2)]
	#[case::depth_first(TraversalOrder::DepthFirst, 2)]
	#[case::buffered(TraversalOrder::DepthFirst, 4)]
	#[case::buffered_longer(TraversalOrder::DepthFirst, 8)]
	#[tokio::test]
	async fn a_traversal_reads_what_it_announced(#[case] order: TraversalOrder, #[case] write_size: u32) -> Result<()> {
		let (source, log) = recorder(order)?;
		read_all(&source, write_size).await?;
		// Levels 0 to 3 in blocks of 2×2 tiles.
		assert_eq!(log.assert_kept(), 1 + 1 + 4 + 16);

		// The source can be read again, with a plan that starts anew.
		read_all(&source, write_size).await?;
		assert_eq!(log.assert_kept(), 22);
		Ok(())
	}

	/// A wrapper that forgets to forward the plan would switch it off for
	/// everything below, without anything failing.
	#[tokio::test]
	async fn every_wrapper_passes_the_plan_on() -> Result<()> {
		let order = TraversalOrder::AnyOrder;

		let (source, log) = recorder(order)?;
		let shared: Box<dyn TileSource> = Box::new(source.into_shared());
		read_all(shared.as_ref(), 2).await?;
		assert_eq!(log.assert_kept(), 22, "shared");

		let (source, log) = recorder(order)?;
		let stage = Stage::new("test", None);
		read_all(&MeasuredSource::new(source.boxed(), stage), 2).await?;
		assert_eq!(log.assert_kept(), 22, "measured");

		for (flip_y, swap_xy) in [(false, false), (true, false), (false, true), (true, true)] {
			let (source, log) = recorder(order)?;
			// An off-centre area, so that a wrongly mapped box is noticed.
			let mut pyramid = TilePyramid::new_empty();
			pyramid.insert_bbox(&TileBBox::from_min_and_max(3, 1, 4, 2, 7)?)?;
			let parameters = TilesConverterParameters {
				tile_pyramid: Some(pyramid),
				flip_y,
				swap_xy,
				..Default::default()
			};
			let converter = TilesConvertReader::new_from_reader(source.into_shared(), parameters).await?;
			read_all(&converter, 8).await?;
			assert!(log.assert_kept() > 0, "converter, flip_y {flip_y}, swap_xy {swap_xy}");
		}
		Ok(())
	}

	#[test]
	fn a_plan_can_be_empty() {
		let plan = ReadPlan::new(Vec::<Vec<TileBBox>>::new());
		assert_eq!(plan.steps().len(), 0);
		assert_eq!(format!("{plan:?}"), "ReadPlan { steps: 0, boxes: 0, current_step: 0 }");
	}
}
