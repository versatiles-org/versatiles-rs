//! The block cache behind [`OverviewCore`](super::overview::OverviewCore).
//!
//! Two tiers with separate allocations, because they answer different
//! questions:
//!
//! - **pending** holds blocks that have been produced and are owed to a
//!   consumer the traversal has already scheduled. Nothing evicts them. This
//!   is what makes a depth-first pass compute every block exactly once — not a
//!   cache policy that usually keeps the right thing, but a reservation that
//!   cannot lose it.
//! - **reuse** holds blocks kept in case someone asks again: one LRU per zoom
//!   level, each with an equal share of the budget.
//!
//! Equal *byte* shares are what makes low zoom levels effectively permanent
//! without any explicit rule saying so. A level holds 4^L blocks, so an equal
//! share caches a far larger fraction of a sparse low-zoom level than of a
//! dense deep one — and low zoom is exactly where rebuilding costs the most,
//! since a block at level L is composed from 4^(base-L) source tiles.
//!
//! The two allocations are separate on purpose: no amount of pressure in the
//! reuse tier can evict something the traversal is still owed.
//!
//! That is how it works for requests that nobody announced. A conversion
//! announces all of them, and with a [`Schedule`] made from that, nothing has to
//! be guessed: a block is **pending** until its last use and dropped after it.
//! The reuse tier is left to requests from elsewhere, so the reservation gets
//! the whole budget. If that is not enough, the blocks that are cheapest to build
//! again are dropped.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
};

use moka::{future::Cache, policy::EvictionPolicy};
use versatiles_core::TileCoord;

use super::{
	overview::{ScaledBlock, estimate_entry_bytes},
	overview_schedule::Schedule,
};

/// Memory the cache may use, unless [`CACHE_BUDGET_ENV`] says otherwise.
///
/// The figure the previous implementation merely warned about once it was
/// passed; here it is an actual bound.
const DEFAULT_BUDGET_MB: usize = 2048;

/// Overrides [`DEFAULT_BUDGET_MB`], in megabytes.
const CACHE_BUDGET_ENV: &str = "VERSATILES_OVERVIEW_CACHE_MB";

/// Share of the budget reserved for blocks awaiting their consumer.
///
/// A depth-first traversal holds at most four blocks per level along the path
/// it is currently walking, which is well under half the default budget for
/// any realistic pyramid.
const PENDING_SHARE: usize = 2;

/// Blocks produced but not yet consumed.
#[derive(Default)]
struct Pending {
	/// The blocks, with the first step that no longer needs them, if there is a
	/// schedule.
	blocks: HashMap<TileCoord, (ScaledBlock, Option<u32>)>,
	/// The blocks without a schedule, in the order they arrived in.
	order: VecDeque<TileCoord>,
	/// The scheduled blocks, by the step that no longer needs them.
	ends: BTreeMap<u32, HashSet<TileCoord>>,
	/// The scheduled blocks, those that are cheapest to do without last.
	by_cost: BTreeSet<Cost>,
	bytes: usize,
}

/// Orders scheduled blocks from the most expensive to do without to the
/// cheapest, as level, end, x and y.
///
/// A block next to the base is one read to build again, and each level further
/// away takes four times as many. Of one level, the block that is needed for
/// longest goes first.
type Cost = (u8, u32, u32, u32);

fn cost(key: TileCoord, until: u32) -> Cost {
	(key.level, until, key.x, key.y)
}

impl Pending {
	fn insert(&mut self, key: TileCoord, block: ScaledBlock, until: Option<u32>) {
		if self.blocks.contains_key(&key) {
			return;
		}
		if let Some(until) = until {
			self.ends.entry(until).or_default().insert(key);
			self.by_cost.insert(cost(key, until));
		} else {
			self.order.push_back(key);
		}
		self.bytes += estimate_entry_bytes(&block);
		self.blocks.insert(key, (block, until));
	}

	fn remove(&mut self, key: TileCoord) -> Option<ScaledBlock> {
		let (block, until) = self.blocks.remove(&key)?;
		self.bytes = self.bytes.saturating_sub(estimate_entry_bytes(&block));
		if let Some(until) = until {
			self.by_cost.remove(&cost(key, until));
			if let Some(keys) = self.ends.get_mut(&until) {
				keys.remove(&key);
				if keys.is_empty() {
					self.ends.remove(&until);
				}
			}
		} else {
			self.order.retain(|k| k != &key);
		}
		Some(block)
	}

	/// Drops the blocks that `step` and all later ones do without.
	fn expire(&mut self, step: u32) {
		while let Some(end) = self.ends.first_entry()
			&& *end.key() <= step
		{
			for key in end.remove() {
				self.remove(key);
			}
		}
	}

	/// The block to give up first: the oldest, or with a schedule the cheapest
	/// to do without.
	fn next_to_shed(&self) -> Option<TileCoord> {
		if let Some(key) = self.order.front() {
			return Some(*key);
		}
		let (level, _, x, y) = *self.by_cost.last()?;
		Some(TileCoord { level, x, y })
	}
}

/// The two-tier store of scaled blocks.
pub struct BlockCache {
	pending: Mutex<Pending>,
	pending_limit: usize,
	/// The whole budget, which the reservation may use with a schedule.
	budget: usize,
	peak_pending_bytes: AtomicUsize,
	/// Set once the pending tier has had to shed a block, so the warning that
	/// the guarantee no longer holds is printed once rather than per block.
	demotion_warned: AtomicBool,

	/// How long each block is needed, while a conversion is carried out that
	/// has announced its requests.
	schedule: Mutex<Option<Arc<Schedule>>>,

	/// One LRU per zoom level, `0..=level_base`.
	reuse: Vec<Cache<TileCoord, ScaledBlock>>,

	/// How many blocks were built from scratch. On a depth-first pass this is
	/// the number of blocks in the pyramid; anything more means work was redone.
	blocks_computed: AtomicUsize,
}

impl BlockCache {
	/// Build a cache sized for a pyramid whose base is `level_base`.
	pub fn new(level_base: u8) -> Self {
		Self::with_budget(level_base, budget_bytes())
	}

	/// [`new`](Self::new) with the budget given rather than read from the
	/// environment, so a test can exercise the limits without allocating them.
	pub(crate) fn with_budget(level_base: u8, budget: usize) -> Self {
		let pending_limit = budget / PENDING_SHARE;

		// Level 0 is never cached — nothing is composed from it — but keeping
		// the vector indexable by level is worth one unused entry.
		let levels = usize::from(level_base) + 1;
		let per_level = u64::try_from((budget - pending_limit) / levels)
			.unwrap_or(u64::MAX)
			.max(1);

		let reuse = (0..levels)
			.map(|_| {
				// LRU, as the module docs say, not moka's default TinyLFU: a
				// block shed from the reservation is new to the tier, and
				// TinyLFU turned it away in favour of blocks asked for more
				// often, though it is the one a consumer still wants.
				Cache::builder()
					.max_capacity(per_level)
					.eviction_policy(EvictionPolicy::lru())
					.weigher(|_key: &TileCoord, block: &ScaledBlock| -> u32 {
						u32::try_from(estimate_entry_bytes(block)).unwrap_or(u32::MAX)
					})
					.build()
			})
			.collect();

		log::debug!(
			"overview cache: {} MiB budget, {} MiB reserved for blocks awaiting their consumer, {} MiB per zoom level",
			budget >> 20,
			pending_limit >> 20,
			per_level >> 20
		);

		Self {
			pending: Mutex::new(Pending::default()),
			pending_limit,
			budget,
			peak_pending_bytes: AtomicUsize::new(0),
			demotion_warned: AtomicBool::new(false),
			schedule: Mutex::new(None),
			reuse,
			blocks_computed: AtomicUsize::new(0),
		}
	}

	/// Keeps blocks from now on for as long as `schedule` needs them, starting
	/// with none.
	pub fn follow(&self, schedule: Schedule) {
		*self.pending.lock().expect("poisoned pending lock") = Pending::default();
		for tier in &self.reuse {
			tier.invalidate_all();
		}
		*self.schedule.lock().expect("poisoned schedule lock") = Some(Arc::new(schedule));
	}

	/// Puts blocks from an earlier run where [`follow`](Self::follow) has left
	/// room for them, as far as they are still needed.
	pub async fn restore(&self, blocks: Vec<(TileCoord, ScaledBlock)>) {
		for (key, block) in blocks {
			if let Some((schedule, step)) = self.schedule()
				&& let Some(need) = schedule.need(key)
				&& need.until > step
			{
				self.reserve(key, block, Some(need.until)).await;
			}
		}
	}

	/// The blocks that the schedule needs in the current step or later. Without
	/// a schedule, there are none.
	pub fn scheduled_blocks(&self) -> Vec<(TileCoord, ScaledBlock)> {
		if self.schedule().is_none() {
			return Vec::new();
		}
		let pending = self.pending.lock().expect("poisoned pending lock");
		pending
			.blocks
			.iter()
			.filter(|(_, (_, until))| until.is_some())
			.map(|(key, (block, _))| (*key, Arc::clone(block)))
			.collect()
	}

	/// The schedule and its current step, unless there is none or it is
	/// finished. Drops the blocks that were needed until here.
	fn schedule(&self) -> Option<(Arc<Schedule>, u32)> {
		let mut slot = self.schedule.lock().expect("poisoned schedule lock");
		let schedule = Arc::clone(slot.as_ref()?);
		let step = schedule.current_step();
		if step.is_none() {
			*slot = None;
		}
		drop(slot);
		self
			.pending
			.lock()
			.expect("poisoned pending lock")
			.expire(step.unwrap_or(u32::MAX));
		Some((schedule, step?))
	}

	/// Whether it is worth making the scaled block at `key`, now that its tiles
	/// are at hand.
	///
	/// Without a schedule, someone may always ask for it. With one, it is known
	/// whether a tile is composed from it, and it may be there already.
	pub async fn has_use_for(&self, key: TileCoord) -> bool {
		match self.schedule().map(|(schedule, step)| (schedule.need(key), step)) {
			Some((Some(need), step)) => need.until > step && self.peek(key).await.is_none(),
			_ => true,
		}
	}

	/// Record a block that the level below is expected to consume.
	///
	/// It stays put until [`consume`](Self::consume) takes it, unless the
	/// pending tier overflows — see [`Self::shed`].
	pub async fn produce(&self, key: TileCoord, block: ScaledBlock) {
		let until = match self.schedule() {
			None => None,
			Some((schedule, step)) => match schedule.need(key) {
				Some(need) if need.until > step => Some(need.until),
				Some(_) => return,
				// Made for a request from elsewhere, so nobody is scheduled to
				// consume it.
				None => return self.store(key, block).await,
			},
		};
		self.reserve(key, block, until).await;
	}

	/// Puts a block into the reservation, and makes room for it there.
	async fn reserve(&self, key: TileCoord, block: ScaledBlock, until: Option<u32>) {
		let shed = {
			let mut pending = self.pending.lock().expect("poisoned pending lock");
			pending.insert(key, block, until);
			self.peak_pending_bytes.fetch_max(pending.bytes, Ordering::Relaxed);
			let limit = if until.is_some() {
				self.budget
			} else {
				self.pending_limit
			};
			Self::over_limit(&mut pending, limit)
		};

		self.shed(shed, until.is_some()).await;
	}

	/// Hand the block at `key` to the consumer that is about to build the level
	/// below it, moving it out of the reservation and into the reuse tier.
	///
	/// The traversal schedules exactly one consumer per block, so a pending
	/// block is owed to whoever calls this — after which it is only worth
	/// keeping in case a later request happens to want it again.
	///
	/// With a schedule, the block stays in the reservation as long as it is
	/// needed again, and is dropped otherwise.
	pub async fn consume(&self, key: TileCoord) -> Option<ScaledBlock> {
		if let Some((schedule, step)) = self.schedule()
			&& let Some(need) = schedule.need(key)
		{
			let block = self.peek(key).await?;
			if need.is_last_use(step) {
				self.pending.lock().expect("poisoned pending lock").remove(key);
				self.forget(key).await;
			}
			return Some(block);
		}

		let taken = self.pending.lock().expect("poisoned pending lock").remove(key);

		match taken {
			Some(block) => {
				self.store(key, block.clone()).await;
				Some(block)
			}
			None => self.reuse_tier(key.level)?.get(&key).await,
		}
	}

	/// The block at `key` if either tier holds it, leaving both untouched.
	pub async fn peek(&self, key: TileCoord) -> Option<ScaledBlock> {
		if let Some(block) = self
			.pending
			.lock()
			.expect("poisoned pending lock")
			.blocks
			.get(&key)
			.map(|(block, _)| Arc::clone(block))
		{
			return Some(block);
		}
		self.reuse_tier(key.level)?.get(&key).await
	}

	/// The block at `key`, running `init` if neither tier has it.
	///
	/// Concurrent callers asking for the same missing block share one `init`
	/// rather than each rebuilding the whole subtree underneath it.
	pub async fn get_or_compute<F, E>(&self, key: TileCoord, init: F) -> Result<ScaledBlock, Arc<E>>
	where
		F: std::future::Future<Output = Result<ScaledBlock, E>>,
		E: Send + Sync + 'static,
	{
		if let Some(block) = self.peek(key).await {
			return Ok(block);
		}

		let Some(tier) = self.reuse_tier(key.level) else {
			// A level with no tier of its own is still answerable, just not
			// cacheable; `init` is the whole answer.
			return init.await.map_err(Arc::new);
		};

		let block = tier
			.try_get_with(key, async {
				self.blocks_computed.fetch_add(1, Ordering::Relaxed);
				init.await
			})
			.await?;

		// The tier merged concurrent callers. Whether to keep the block is up to
		// the schedule, if it has one.
		if let Some((schedule, step)) = self.schedule()
			&& let Some(need) = schedule.need(key)
		{
			self.forget(key).await;
			if need.until > step && !need.is_last_use(step) {
				self.reserve(key, Arc::clone(&block), Some(need.until)).await;
			}
		}
		Ok(block)
	}

	/// Drops the block at `key` from the reuse tier.
	async fn forget(&self, key: TileCoord) {
		if let Some(tier) = self.reuse_tier(key.level) {
			tier.invalidate(&key).await;
		}
	}

	/// Put a block in the reuse tier for its level.
	async fn store(&self, key: TileCoord, block: ScaledBlock) {
		if let Some(tier) = self.reuse_tier(key.level) {
			tier.insert(key, block).await;
		}
	}

	fn reuse_tier(&self, level: u8) -> Option<&Cache<TileCoord, ScaledBlock>> {
		self.reuse.get(usize::from(level))
	}

	/// The pending entries that no longer fit the reservation.
	fn over_limit(pending: &mut Pending, limit: usize) -> Vec<(TileCoord, ScaledBlock)> {
		let mut shed = Vec::new();
		while pending.bytes > limit {
			let Some(key) = pending.next_to_shed() else { break };
			let Some(block) = pending.remove(key) else { break };
			shed.push((key, block));
		}
		shed
	}

	/// Move blocks out of the reservation because it is full.
	///
	/// Without a schedule they are not dropped — the reuse tier may still have
	/// them when their consumer arrives — but they are no longer guaranteed to be
	/// there, so this is the point where "computed exactly once" stops being a
	/// promise. Worth saying out loud, once, with the way to fix it.
	async fn shed(&self, blocks: Vec<(TileCoord, ScaledBlock)>, scheduled: bool) {
		if blocks.is_empty() {
			return;
		}

		if !self.demotion_warned.swap(true, Ordering::Relaxed) {
			log::warn!(
				"overview: the {} MiB reserved for blocks awaiting their consumer is full, so some may have to be \
				 rebuilt. Raise {CACHE_BUDGET_ENV} (megabytes, currently {}) to avoid the extra work.",
				if scheduled { self.budget } else { self.pending_limit } >> 20,
				self.budget >> 20
			);
		}

		// The reuse tier has its own share of the budget, which a schedule has
		// given to the reservation.
		if !scheduled {
			for (key, block) in blocks {
				self.store(key, block).await;
			}
		}
	}

	/// How many blocks both tiers hold together.
	///
	/// moka applies inserts and evictions from a queue, so its half of the
	/// count is only exact once that queue has been drained.
	#[cfg(test)]
	pub async fn entry_count(&self) -> u64 {
		let mut count = self.pending.lock().expect("poisoned pending lock").blocks.len() as u64;
		for tier in &self.reuse {
			tier.run_pending_tasks().await;
			count += tier.entry_count();
		}
		count
	}

	/// How many bytes both tiers hold together.
	#[cfg(test)]
	pub async fn total_bytes(&self) -> u64 {
		let mut bytes = self.pending.lock().expect("poisoned pending lock").bytes as u64;
		for tier in &self.reuse {
			tier.run_pending_tasks().await;
			bytes += tier.weighted_size();
		}
		bytes
	}

	/// Blocks built from scratch, and the high-water mark of the reservation.
	pub fn stats(&self) -> (usize, usize) {
		(
			self.blocks_computed.load(Ordering::Relaxed),
			self.peak_pending_bytes.load(Ordering::Relaxed),
		)
	}
}

impl std::fmt::Debug for BlockCache {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let (computed, peak) = self.stats();
		f.debug_struct("BlockCache")
			.field("pending_limit", &self.pending_limit)
			.field("blocks_computed", &computed)
			.field("peak_pending_bytes", &peak)
			.finish()
	}
}

/// The configured memory budget, in bytes.
fn budget_bytes() -> usize {
	parse_budget(std::env::var(CACHE_BUDGET_ENV).ok().as_deref())
}

/// [`budget_bytes`] without the environment, so the parsing can be tested
/// without a process-wide variable that every other test would also see.
fn parse_budget(raw: Option<&str>) -> usize {
	let mb = match raw {
		None => DEFAULT_BUDGET_MB,
		Some(raw) => match raw.trim().parse::<usize>() {
			Ok(mb) if mb > 0 => mb,
			_ => {
				log::warn!(
					"{CACHE_BUDGET_ENV} is \"{raw}\", which is not a positive number of megabytes; using {DEFAULT_BUDGET_MB}"
				);
				DEFAULT_BUDGET_MB
			}
		},
	};
	mb * 1024 * 1024
}

#[cfg(test)]
mod tests {
	use versatiles_container::{ReadPlan, Traversal, TraversalOrder};
	use versatiles_core::{Blob, TilePyramid};

	use super::*;

	/// Small enough that the limits can be reached without allocating for real.
	const TEST_BUDGET: usize = 64 * 1024;

	fn cache(level_base: u8) -> BlockCache {
		BlockCache::with_budget(level_base, TEST_BUDGET)
	}

	fn block(coord: TileCoord, bytes: usize) -> ScaledBlock {
		Arc::new(vec![(coord, Some(Blob::from(vec![0u8; bytes])))])
	}

	#[tokio::test]
	async fn a_produced_block_is_handed_to_its_consumer() {
		let cache = cache(6);
		let key = TileCoord::new(6, 0, 0).unwrap();

		cache.produce(key, block(key, 100)).await;
		assert_eq!(cache.entry_count().await, 1);

		assert!(cache.consume(key).await.is_some(), "the consumer should get the block");
	}

	/// Consuming moves a block to the reuse tier rather than dropping it.
	#[tokio::test]
	async fn a_consumed_block_stays_available() {
		let cache = cache(6);
		let key = TileCoord::new(6, 0, 0).unwrap();

		cache.produce(key, block(key, 100)).await;
		cache.consume(key).await.expect("first consumer");

		assert!(
			cache.consume(key).await.is_some(),
			"a second reader should still find the block"
		);
		assert!(cache.peek(key).await.is_some(), "and so should a peek");
	}

	#[tokio::test]
	async fn an_unknown_block_is_absent_from_both_tiers() {
		let cache = cache(6);
		let key = TileCoord::new(6, 3, 4).unwrap();

		assert!(cache.peek(key).await.is_none());
		assert!(cache.consume(key).await.is_none());
	}

	/// Nothing in the reuse tier can push a block out of the reservation.
	///
	/// The two have separate allocations precisely so that filling one cannot
	/// cost the other a block the traversal is still owed.
	#[tokio::test]
	async fn reuse_pressure_does_not_touch_the_reservation() {
		let cache = cache(6);
		let owed = TileCoord::new(6, 0, 0).unwrap();
		cache.produce(owed, block(owed, 64)).await;

		// Comfortably more than one level's share of the budget.
		let each = TEST_BUDGET / 8;
		for x in 1..40u32 {
			let key = TileCoord::new(6, x, 0).unwrap();
			cache.store(key, block(key, each)).await;
		}

		assert!(
			cache.consume(owed).await.is_some(),
			"the reservation lost a block to reuse-tier pressure"
		);
	}

	#[tokio::test]
	async fn get_or_compute_runs_init_once_and_counts_it() {
		let cache = cache(6);
		let key = TileCoord::new(6, 1, 1).unwrap();

		let first: Result<_, Arc<anyhow::Error>> = cache
			.get_or_compute(key, async { Ok::<_, anyhow::Error>(block(key, 10)) })
			.await;
		assert!(first.is_ok());

		let second: Result<_, Arc<anyhow::Error>> = cache
			.get_or_compute(key, async { panic!("must not be computed twice") })
			.await;
		assert!(second.is_ok());

		assert_eq!(cache.stats().0, 1, "exactly one block should have been built");
	}

	#[tokio::test]
	async fn an_overflowing_reservation_sheds_its_oldest_blocks() {
		let cache = cache(6);
		let limit = cache.pending_limit;

		let each = limit / 4;
		for x in 0..10u32 {
			let key = TileCoord::new(6, x, 0).unwrap();
			cache.produce(key, block(key, each)).await;
		}

		let pending_bytes = cache.pending.lock().unwrap().bytes;
		assert!(
			pending_bytes <= limit,
			"the reservation grew past its limit: {pending_bytes} > {limit}"
		);
		assert!(
			cache.demotion_warned.load(Ordering::Relaxed),
			"shedding blocks should have been reported"
		);
	}

	/// A shed block is demoted, not dropped.
	#[tokio::test]
	async fn shedding_keeps_the_blocks_it_sheds() {
		let cache = cache(6);
		let first = TileCoord::new(6, 0, 0).unwrap();
		let each = cache.pending_limit / 2;

		cache.produce(first, block(first, each)).await;
		for x in 1..5u32 {
			let key = TileCoord::new(6, x, 0).unwrap();
			cache.produce(key, block(key, each)).await;
		}

		assert!(
			cache.peek(first).await.is_some(),
			"the oldest block was dropped rather than moved to the reuse tier"
		);
	}

	/// A shed block is kept even when the reuse tier is full of blocks that
	/// were asked for more often: it is the one a consumer still wants. With
	/// moka's default policy the tier turned it away.
	#[tokio::test]
	async fn a_shed_block_displaces_older_reused_blocks() {
		// A level's share of the reuse tier is about 75 KB here.
		let cache = BlockCache::with_budget(6, 1024 * 1024);
		for x in 0..12u32 {
			let key = TileCoord::new(6, x, 1).unwrap();
			cache.store(key, block(key, 6 * 1024)).await;
			for _ in 0..5 {
				cache.peek(key).await;
			}
		}

		let first = TileCoord::new(6, 0, 0).unwrap();
		let each = cache.pending_limit / 16;
		for x in 0..18u32 {
			let key = TileCoord::new(6, x, 0).unwrap();
			cache.produce(key, block(key, each)).await;
		}
		assert!(
			cache.demotion_warned.load(Ordering::Relaxed),
			"the reservation should have shed"
		);

		// moka admits and evicts in its pending tasks; run them first.
		cache.entry_count().await;
		assert!(
			cache.peek(first).await.is_some(),
			"the shed block was turned away by the reuse tier"
		);
	}

	/// Follows a schedule for reading a full pyramid of base level 6 lowest zoom
	/// first, so that every block is needed twice: at once, and much later.
	fn follow_lowest_zoom_first(cache: &BlockCache) -> Result<(), anyhow::Error> {
		let pyramid = TilePyramid::new_full_up_to(6);
		let boxes = Traversal::new(TraversalOrder::PMTiles, 16, 16)?.traverse_pyramid(&pyramid)?;
		let plan = ReadPlan::new(boxes.into_iter().map(|bbox| [bbox]));
		cache.follow(Schedule::new(&plan, &pyramid, 6, [])?.0);
		Ok(())
	}

	/// With a schedule, the reservation has the whole budget, and gives up the
	/// blocks that are cheapest to build again, however long they are needed.
	#[tokio::test]
	async fn a_full_reservation_sheds_what_is_cheapest_to_rebuild() -> Result<(), anyhow::Error> {
		let cache = cache(6);
		follow_lowest_zoom_first(&cache)?;
		// Three of these fit.
		let each = cache.budget * 3 / 10;
		// Level 5 is composed to 4, and so on: 3 is the most work to build again.
		let keys = [
			TileCoord::new(5, 0, 0)?,
			TileCoord::new(3, 0, 0)?,
			TileCoord::new(6, 0, 0)?,
			TileCoord::new(4, 0, 0)?,
		];
		for key in keys {
			let made = cache.get_or_compute(key, async { Ok::<_, anyhow::Error>(block(key, each)) });
			made.await.map_err(|error| anyhow::anyhow!("{error}"))?;
		}
		for key in keys {
			assert_eq!(cache.peek(key).await.is_some(), key.level < 6, "level {}", key.level);
		}
		assert!(cache.total_bytes().await <= cache.budget as u64);
		Ok(())
	}

	/// A new conversion starts with nothing, so that it reads what it announces.
	#[tokio::test]
	async fn following_a_schedule_starts_with_an_empty_cache() -> Result<(), anyhow::Error> {
		let cache = cache(6);
		let (owed, reused) = (TileCoord::new(6, 0, 0)?, TileCoord::new(6, 16, 0)?);
		cache.produce(owed, block(owed, 100)).await;
		cache.store(reused, block(reused, 100)).await;
		follow_lowest_zoom_first(&cache)?;
		assert!(cache.peek(owed).await.is_none() && cache.peek(reused).await.is_none());
		Ok(())
	}

	#[test]
	fn the_budget_is_read_in_megabytes() {
		assert_eq!(parse_budget(Some("512")), 512 * 1024 * 1024);
		assert_eq!(parse_budget(Some("  64  ")), 64 * 1024 * 1024);
	}

	/// Anything unusable falls back to the default rather than to nothing.
	///
	/// A cache sized zero would still be correct — every block would just be
	/// rebuilt — which is exactly the kind of silent collapse worth avoiding.
	#[test]
	fn a_nonsense_budget_falls_back_to_the_default() {
		let default = DEFAULT_BUDGET_MB * 1024 * 1024;
		assert_eq!(parse_budget(None), default);
		assert_eq!(parse_budget(Some("")), default);
		assert_eq!(parse_budget(Some("0")), default);
		assert_eq!(parse_budget(Some("lots")), default);
		assert_eq!(parse_budget(Some("-1")), default);
		assert_eq!(parse_budget(Some("1.5")), default);
	}
}
