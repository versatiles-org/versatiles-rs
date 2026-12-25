//! Works out from a [`ReadPlan`] how long an overview needs each of its blocks.
//!
//! See [`Schedule`].

use std::collections::HashMap;

use anyhow::Result;
use versatiles_container::{ReadPlan, ReadProgress};
use versatiles_core::{TileBBox, TileCoord, TilePyramid};

/// Tiles per side of the blocks an overview works in.
pub const BLOCK_TILE_COUNT: u32 = 16;

/// The block a cache key stands for: [`BLOCK_TILE_COUNT`] tiles square, or the
/// whole level when the level is smaller than one block.
pub fn block_bbox(key: TileCoord) -> Result<TileBBox> {
	let size = BLOCK_TILE_COUNT.min(1u32 << key.level);
	TileBBox::from_min_and_size(key.level, key.x, key.y, size, size)
}

/// The blocks covering `bbox`, in the grid the cache is keyed on.
pub fn blocks_covering(bbox: TileBBox) -> Vec<TileBBox> {
	let size = BLOCK_TILE_COUNT.min(bbox.max_count());
	bbox.rounded(size).iter_grid(size).collect()
}

/// The blocks one level closer to the base that `block` is composed from.
pub fn child_blocks(block: TileBBox) -> Vec<TileBBox> {
	block.leveled_up().iter_grid(BLOCK_TILE_COUNT).collect()
}

/// For how long a scaled block is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
	/// The first step that no longer needs the block; 0 if none ever does.
	pub until: u32,
	/// Whether it is used only once, so that it can go right after.
	pub once: bool,
}

impl Need {
	/// Whether a use in `step` is the last one, as far as can be told: of
	/// several uses in one step, each could be.
	pub fn is_last_use(self, step: u32) -> bool {
		self.once && self.until == step + 1
	}
}

/// How long each scaled block is needed while a [`ReadPlan`] is carried out.
///
/// Found by going through the plan once as the overview will, without reading a
/// tile. A block is not held for longer than this, and one that nothing needs
/// is not made in the first place.
#[derive(Debug)]
pub struct Schedule {
	needs: HashMap<TileCoord, Need>,
	steps: u32,
	progress: ReadProgress,
}

impl Schedule {
	/// Goes through `plan` for an overview that covers `pyramid` and is built
	/// from `level_base`, and has the blocks `present` already. Also returns the
	/// plan for its source.
	pub fn new(
		plan: &ReadPlan,
		pyramid: &TilePyramid,
		level_base: u8,
		present: impl IntoIterator<Item = TileCoord>,
	) -> Result<(Self, ReadPlan)> {
		let unused = Need { until: 0, once: false };
		let mut walk = Walk {
			pyramid,
			level_base,
			needs: present.into_iter().map(|key| (key, unused)).collect(),
			step: 0,
			reads: Vec::new(),
		};
		let mut failure = Ok(());
		let source_plan = plan.with_boxes(plan.steps().map(|step| {
			for bbox in step {
				if failure.is_ok() {
					failure = walk.request(*bbox);
				}
			}
			walk.step += 1;
			std::mem::take(&mut walk.reads)
		}));
		failure?;

		let (needs, steps) = (walk.needs, walk.step);
		let schedule = Self {
			needs,
			steps,
			progress: plan.progress(),
		};
		Ok((schedule, source_plan))
	}

	/// The step being carried out, or `None` once all of them are.
	pub fn current_step(&self) -> Option<u32> {
		let step = u32::try_from(self.progress.current_step()).unwrap_or(u32::MAX);
		(step < self.steps).then_some(step)
	}

	/// How long the block at `key` is needed. `None` if the plan has nothing to
	/// do with it, so that only a request from elsewhere can ask for it.
	pub fn need(&self, key: TileCoord) -> Option<Need> {
		self.needs.get(&key).copied()
	}
}

/// Goes through a plan the way [`OverviewCore`](super::overview::OverviewCore)
/// answers the requests. Any difference to it costs speed: a block is then
/// dropped too early and built again.
struct Walk<'a> {
	pyramid: &'a TilePyramid,
	level_base: u8,
	/// Every block made so far.
	needs: HashMap<TileCoord, Need>,
	step: u32,
	/// What the current step reads from the source.
	reads: Vec<TileBBox>,
}

impl Walk<'_> {
	/// `OverviewCore::tile_stream`
	fn request(&mut self, bbox: TileBBox) -> Result<()> {
		if bbox.level() > self.level_base {
			self.reads.push(bbox);
			return Ok(());
		}
		for block in blocks_covering(bbox) {
			let present = block.intersection_pyramid(self.pyramid);
			let mut wanted = block;
			wanted.intersect_bbox(&bbox)?;
			if present.is_empty() || wanted.is_empty() {
				continue;
			}
			self.build(block, wanted)?;
			if block.level() > 0 && wanted.includes_bbox(&present) {
				let never = Need { until: 0, once: false };
				self.needs.entry(block.min_tile()?).or_insert(never);
			}
		}
		Ok(())
	}

	/// `OverviewCore::full_images`, for the part `wanted` of `block`.
	fn build(&mut self, block: TileBBox, wanted: TileBBox) -> Result<()> {
		if block.level() == self.level_base {
			self.reads.push(wanted);
			return Ok(());
		}
		for child in child_blocks(block) {
			if !child.intersection_pyramid(self.pyramid).is_empty() {
				self.use_block(child.min_tile()?)?;
			}
		}
		Ok(())
	}

	/// Uses the scaled block at `key`, which has to be made if there is none.
	fn use_block(&mut self, key: TileCoord) -> Result<()> {
		let until = self.step + 1;
		if let Some(need) = self.needs.get_mut(&key) {
			*need = Need {
				until,
				once: need.until == 0,
			};
			return Ok(());
		}
		self.needs.insert(key, Need { until, once: true });
		let block = block_bbox(key)?;
		self.build(block, block)
	}
}

#[cfg(test)]
mod tests {
	use versatiles_container::{Traversal, TraversalOrder};

	use super::*;

	/// The schedule for exporting `levels` of a full overview built from level 6,
	/// which has 4×4 blocks, read in the given order; with the boxes read.
	fn schedule(order: TraversalOrder, levels: std::ops::RangeInclusive<u8>) -> Result<(Schedule, Vec<Vec<TileBBox>>)> {
		let pyramid = TilePyramid::new_full_up_to(6);
		let mut exported = pyramid.clone();
		exported.set_level_min(*levels.start());
		exported.set_level_max(*levels.end());
		let boxes = Traversal::new(order, 16, 16)?.traverse_pyramid(&exported)?;
		let plan = ReadPlan::new(boxes.into_iter().map(|bbox| [bbox]));
		let (schedule, source) = Schedule::new(&plan, &pyramid, 6, [])?;
		assert_eq!(source.steps().len(), plan.steps().len());
		Ok((schedule, source.steps().map(<[TileBBox]>::to_vec).collect()))
	}

	fn count_reads(reads: &[Vec<TileBBox>]) -> usize {
		reads.iter().map(Vec::len).sum()
	}

	#[test]
	fn depth_first_uses_every_block_once_and_reads_the_base_once() -> Result<()> {
		let (schedule, reads) = schedule(TraversalOrder::DepthFirst, 0..=6)?;
		assert_eq!(count_reads(&reads), 16);
		// 16 + 4 + 1 + 1 + 1 + 1 blocks on levels 6 to 1; none is made of level 0.
		assert_eq!(schedule.needs.len(), 24);
		assert!(schedule.needs.values().all(|need| need.once && need.until > 0));
		// Four blocks of level 6, then the one of level 5 made from them, in step 4.
		assert_eq!(
			schedule.need(TileCoord::new(6, 0, 0)?),
			Some(Need { until: 5, once: true })
		);
		Ok(())
	}

	/// Nothing is made of the levels that no exported tile is composed from.
	#[test]
	fn without_the_lower_levels_nothing_is_kept() -> Result<()> {
		let (schedule, reads) = schedule(TraversalOrder::DepthFirst, 6..=6)?;
		assert_eq!(count_reads(&reads), 16);
		assert!(schedule.needs.values().all(|need| need.until == 0));

		let (schedule, _) = self::schedule(TraversalOrder::DepthFirst, 5..=6)?;
		for (key, need) in &schedule.needs {
			assert_eq!(need.until > 0, key.level == 6, "{key:?}: {need:?}");
		}
		Ok(())
	}

	/// Levels that are not exported are built if a lower one needs them.
	#[test]
	fn without_the_upper_levels_the_base_is_still_read_once() -> Result<()> {
		let (schedule, reads) = schedule(TraversalOrder::DepthFirst, 0..=3)?;
		assert_eq!(count_reads(&reads), 16);
		assert_eq!(reads[0].len(), 16, "the first step needs all of it");
		assert!(schedule.needs.values().all(|need| need.once));
		Ok(())
	}

	/// Lowest zoom first, as PMTiles wants it, the base is read twice: scaled for
	/// the first tile, and in full size at the end. Everything else is kept.
	#[test]
	fn lowest_zoom_first_reads_the_base_twice() -> Result<()> {
		let (schedule, reads) = schedule(TraversalOrder::PMTiles, 0..=6)?;
		assert_eq!(count_reads(&reads), 32);
		let need = schedule.need(TileCoord::new(6, 0, 0)?).unwrap();
		assert!(!need.once && need.until > 5, "{need:?}");
		Ok(())
	}
}
