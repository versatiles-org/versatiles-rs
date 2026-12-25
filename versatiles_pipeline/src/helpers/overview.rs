use std::sync::{
	Arc,
	atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, ensure};
use futures::FutureExt;
use imageproc::image::{DynamicImage, GenericImage};
use versatiles_container::{
	ReadPlan, Tile, TileSource, TileSourceMetadata, TileStreamErrorExt, TilesRuntime, Traversal, TraversalOrder,
};
use versatiles_core::{
	Blob, CancelToken, RequestErrors, SharedWork, TileBBox, TileBBoxMap, TileCoord, TileJSON, TileStream,
};
use versatiles_derive::context;

use super::{
	overview_cache::BlockCache,
	overview_schedule::{BLOCK_TILE_COUNT, Schedule, block_bbox, blocks_covering, child_blocks},
	source_tile_size::source_tile_size,
};

/// Tile size assumed when a source declares none and none could be measured.
const DEFAULT_TILE_SIZE: u32 = 512;

/// More source tiles in one step than this are worth a warning if the progress is
/// saved, which happens only between steps: as many as a block of a
/// `.versatiles` container has.
const MAX_UNSAVED_READS: u64 = 256 * 256;

/// The most tiles that a step of `plan` reads, if that is too many to lose.
fn unsaved_reads(plan: &ReadPlan) -> Option<u64> {
	plan
		.steps()
		.map(|step| step.iter().map(TileBBox::count_tiles).sum())
		.max()
		.filter(|count| *count > MAX_UNSAVED_READS)
}

/// Scaling function type used to downscale tiles by a factor of 2.
pub type ScaleDownFn = Arc<dyn Fn(&DynamicImage) -> Result<DynamicImage> + Send + Sync>;

/// Source tiles one interactive request may read before it is refused.
///
/// Reaching this means the request asked for a tile far above a dense source.
/// A tile is built from its whole block, `min(16, 2^z)` tiles on a side, so
/// from cold over a fully covered base it reads `min(16, 2^z)² * 4^(level - z)`
/// source tiles: `256 * 4^(level - z)` from zoom 4 up, and the entire base
/// level, `4^level`, at zoom 0.
///
/// The ceiling is `4^7`: zoom 0 over a full level 7, or a tile three levels
/// above a full base. Built from `from_debug` in a dev build on a laptop that
/// took about eleven seconds, just inside the tile server's fifteen-second
/// request timeout, and every level further costs four times as much. Such a
/// request cannot finish inside that timeout anyway, and failing immediately
/// with the numbers beats spending minutes on a result nobody is still waiting
/// for — which is why the cost is counted before anything is read, see
/// [`OverviewCore::cold_reads`].
const DEFAULT_REQUEST_BUDGET: u64 = 16_384;

/// Overrides [`DEFAULT_REQUEST_BUDGET`]; `0` removes the limit.
const REQUEST_BUDGET_ENV: &str = "VERSATILES_OVERVIEW_REQUEST_TILES";

/// What one request has left to spend on source tiles.
///
/// Only [`OverviewCore::tile`] carries one. Bulk streaming does not: a
/// conversion asks for the whole pyramid on purpose, and the single call that
/// builds zoom 0 legitimately reads everything underneath it.
#[derive(Debug)]
pub struct ReadBudget {
	remaining: AtomicU64,
	limit: u64,
}

impl ReadBudget {
	/// A budget of `limit` source tiles.
	#[must_use]
	pub fn new(limit: u64) -> Self {
		Self {
			remaining: AtomicU64::new(limit),
			limit,
		}
	}

	/// What is left to spend.
	fn remaining(&self) -> u64 {
		self.remaining.load(Ordering::Relaxed)
	}

	/// Refuse a request whose predicted `reads` do not fit, before it reads
	/// anything.
	fn afford(&self, reads: u64) -> Result<()> {
		ensure!(
			reads <= self.remaining(),
			"{}",
			self.refusal("predicted before reading")
		);
		Ok(())
	}

	/// Spend `tiles` of the budget, or explain why the request stops here.
	///
	/// A backstop behind [`afford`](Self::afford): the prediction counts a
	/// cached block as free, and the cache may drop it before the build gets
	/// there.
	fn take(&self, tiles: u64, bbox: TileBBox) -> Result<()> {
		let left = self
			.remaining
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(tiles));

		ensure!(
			left.is_ok(),
			"{}",
			self.refusal(&format!("{bbox:?} is where the budget ran out"))
		);
		Ok(())
	}

	fn refusal(&self, detail: &str) -> String {
		format!(
			"this tile needs more than {} source tiles to build ({detail}). Building a low zoom level on demand costs up \
			 to 256 x 4^(levels below the base) source tiles, and the whole base level at zoom 0, so over a dense source \
			 it is work for a conversion, not for a request someone is waiting on: convert once and serve the result. \
			 Raise or remove the ceiling with {REQUEST_BUDGET_ENV} (tiles, 0 disables it).",
			self.limit
		)
	}
}

/// The ceiling [`REQUEST_BUDGET_ENV`] asks for, as a number of source tiles.
///
/// Takes the raw value rather than reading the environment itself, so the
/// parsing can be tested without a process-wide variable that every other test
/// would also see. `None` means the ceiling is disabled.
fn parse_request_budget(raw: Option<&str>) -> Option<u64> {
	match raw {
		None => Some(DEFAULT_REQUEST_BUDGET),
		Some(raw) => match raw.trim().parse::<u64>() {
			Ok(0) => None,
			Ok(limit) => Some(limit),
			Err(_) => {
				log::warn!(
					"{REQUEST_BUDGET_ENV} is \"{raw}\", which is not a number of tiles; using {DEFAULT_REQUEST_BUDGET}"
				);
				Some(DEFAULT_REQUEST_BUDGET)
			}
		},
	}
}

/// One block of tiles, each already downscaled by half and PNG-encoded.
///
/// This is how a zoom level is remembered: four of these placed side by side
/// are exactly one block of full-size tiles at the level below.
pub type ScaledEntries = Vec<(TileCoord, Option<Blob>)>;

/// A [`ScaledEntries`] shared between the cache and everything reading it.
pub type ScaledBlock = Arc<ScaledEntries>;

/// Shared overview core that generates lower-zoom tiles by downscaling from a base zoom level.
///
/// The actual downscaling algorithm is provided via `scale_fn`, allowing reuse for both
/// standard raster (channel-wise averaging) and DEM (24-bit raw value averaging) tiles.
pub struct OverviewCore {
	pub runtime: TilesRuntime,
	pub metadata: TileSourceMetadata,
	pub source: Box<dyn TileSource>,
	pub tilejson: TileJSON,
	pub level_base: u8,
	pub tile_size: u32,
	/// Scaled blocks, keyed by the northwest tile of the block they cover.
	///
	/// This is a memo table, not a hand-off buffer: reading a block leaves it
	/// available, and a block that is not there is computed rather than
	/// reported as missing. That is what makes the operation answer the same
	/// thing however the requests arrive — a tile server asking for one tile
	/// out of nowhere gets the same bytes as a converter walking the pyramid.
	pub cache: Arc<BlockCache>,
	/// Which requests wait for which block the cache computes, so that a block
	/// stops once all of them are cancelled, and only then (#265).
	shared: SharedWork<TileCoord>,
	/// Source tiles a single request may read, or `None` when the ceiling is
	/// switched off. Read from the environment once, when the operation is
	/// built, rather than on every request.
	request_budget: Option<u64>,
	scale_fn: ScaleDownFn,
	/// Whether the tiles this creates must be encoded without loss.
	///
	/// Set for elevation tiles: a lossy encoder changes the low bits of a
	/// channel, and there those are heights. Without it, an overview in WebP
	/// was encoded at the default quality and came out with heights off by
	/// more than a million steps in places.
	pub lossless: bool,
}

impl OverviewCore {
	/// Build an overview core from a tile source.
	///
	/// - `level`: zoom level to build the overview from (defaults to source max zoom)
	/// - `scale_fn`: function that downscales an image by factor 2
	///
	/// The tile size is the one the source declares, or else the one measured on
	/// one of its tiles.
	pub async fn new(
		source: Box<dyn TileSource>,
		level: Option<u8>,
		scale_fn: ScaleDownFn,
		runtime: TilesRuntime,
	) -> Result<Self> {
		ensure!(source.metadata().traversal().is_any());

		let mut metadata = source.metadata().clone();
		let mut tilejson = source.tilejson().clone();

		let source_pyramid = metadata
			.tile_pyramid()
			.ok_or_else(|| anyhow::anyhow!("tile_pyramid not set on source"))?;
		let level_base = match level {
			Some(l) => l,
			None => source_pyramid
				.level_max()
				.ok_or_else(|| anyhow::anyhow!("source pyramid is empty"))?,
		};

		// The overview reads the source at `level_base` and composes everything
		// below it from what that produced, so a base level the source has no
		// tiles at leaves nothing to build from. Worth refusing rather than
		// accepting: the loop below is what extends the pyramid downward, it is
		// seeded from this level, and seeded empty it inserts nothing — leaving
		// an operation that answers `None` at every level and never says why.
		ensure!(
			!source_pyramid.level_ref(level_base).to_bbox().is_empty(),
			"the source has no tiles at level {level_base} to build an overview from; its levels are {:?}..={:?}",
			source_pyramid.level_min(),
			source_pyramid.level_max()
		);

		// Below the base, only what is composed from it: the source's own
		// tiles there are never read, so its levels there are not this
		// operation's to declare.
		let mut new_pyramid = source_pyramid.as_ref().clone();
		new_pyramid.set_level_min(level_base);
		let mut level_bbox = new_pyramid.level_ref(level_base).to_bbox();
		while !level_bbox.is_empty() && level_bbox.level() > 0 {
			level_bbox.level_down();
			new_pyramid.insert_bbox(&level_bbox)?;
		}
		metadata.set_tile_pyramid(new_pyramid);

		metadata.update_tilejson(&mut tilejson);

		// Declared or measured, the overview has tiles of the same size, and says
		// so. What can't be measured is guessed, which is safe, if not helpful:
		// a tile of another size is an error.
		tilejson.tile_size = source_tile_size(source.as_ref()).await?;
		let tile_size = tilejson.tile_size.map_or_else(
			|| {
				log::warn!(
					"the source declares no tile size, and none could be measured; assuming {DEFAULT_TILE_SIZE} px for the overview"
				);
				DEFAULT_TILE_SIZE
			},
			|size| u32::from(size.size()),
		);

		let cache = Arc::new(BlockCache::new(level_base));
		let request_budget = parse_request_budget(std::env::var(REQUEST_BUDGET_ENV).ok().as_deref());

		// A preference, not a requirement. Every zoom level here is built from
		// the one above it, so a depth-first walk produces each block just
		// before the level below consumes it and nothing is ever built twice —
		// but any other order still gives the same tiles, at the cost of
		// rebuilding. Declaring depth-first as a *requirement* is what used to
		// force PMTiles to choose between staying clustered and writing the
		// tile data twice, for an ordering this operation can live without.
		metadata.set_preferred_traversal(Traversal::new(
			TraversalOrder::DepthFirst,
			BLOCK_TILE_COUNT,
			BLOCK_TILE_COUNT,
		)?);
		metadata.set_traversal(Traversal::ANY);

		Ok(Self {
			runtime,
			metadata,
			source,
			tilejson,
			level_base,
			tile_size,
			cache,
			shared: SharedWork::new(),
			request_budget,
			scale_fn,
			lossless: false,
		})
	}

	/// Works out from `plan` how long each block is needed, and passes on what
	/// is going to be read from the source.
	///
	/// Starts with an empty cache, so that the source gets exactly the requests
	/// it is told about. A conversion that is being continued starts with the
	/// blocks it had when it was saved.
	#[context("Failed to prepare the overview")]
	pub async fn prepare(&self, plan: &ReadPlan) -> Result<()> {
		let pyramid = self
			.metadata
			.tile_pyramid()
			.ok_or_else(|| anyhow::anyhow!("tile_pyramid not set on overview"))?;
		let saved = plan.kept_blocks().map_or_else(Vec::new, |kept_blocks| {
			let cache = Arc::clone(&self.cache);
			kept_blocks.register(move || cache.scheduled_blocks())
		});
		let present = saved.iter().map(|(key, _)| *key);
		let (schedule, source_plan) = Schedule::new(plan, &pyramid, self.level_base, present)?;
		self.cache.follow(schedule);
		self.cache.restore(saved).await;
		if plan.kept_blocks().is_some()
			&& let Some(count) = unsaved_reads(&source_plan)
		{
			log::warn!(
				"overview: up to {count} source tiles are read without saving the progress in between, because some levels \
				 below the highest one are built but not written. To lose less when the conversion stops, write all levels \
				 and leave some out in a second conversion"
			);
		}
		self.source.prepare(&source_plan).await
	}

	/// Full-size images for `bbox`: read from the source at the base level,
	/// composed from the level above it anywhere below that.
	///
	/// Boxed because this and [`OverviewCore::scaled_block`] call each other —
	/// a plain pair of `async fn`s would have infinitely sized futures.
	pub fn full_images(
		&self,
		bbox: TileBBox,
		budget: Option<Arc<ReadBudget>>,
	) -> futures::future::BoxFuture<'_, Result<TileBBoxMap<Option<DynamicImage>>>> {
		async move {
			// Between blocks: the pause where a request that is no longer
			// wanted can stop (#265), next to the read budget below.
			CancelToken::current().check()?;
			if bbox.level() == self.level_base {
				log::trace!("overview: reading images from the source for {bbox:?}");
				// The only place source tiles are read, so the only place a
				// budget is spent. Charged against what the source can actually
				// have here rather than the size of the request, so a sparse
				// pyramid is not billed for the emptiness around its data.
				if let Some(budget) = &budget {
					budget.take(self.metadata.intersection_bbox(&bbox).count_tiles(), bbox)?;
				}
				// What is made from these images is cached for good, so for a
				// request, none may be missing that could not be read.
				return RequestErrors::complete(async {
					TileBBoxMap::<Option<DynamicImage>>::from_stream(
						bbox,
						self
							.source
							.tile_stream(bbox)
							.await?
							.map_parallel_try(|_coord, tile| tile.into_image())
							.record_errors(&self.runtime, "overview"),
					)
					.await
				})
				.await;
			}
			self.compose_from_children(bbox, budget).await
		}
		.boxed()
	}

	/// The scaled block at `key`, computing it if neither tier has it.
	///
	/// The recursion underneath cannot deadlock on the per-key guard the cache
	/// holds while computing: a block is built only from blocks one level
	/// *closer to the base*, so the keys a computation waits on are strictly
	/// deeper than its own and no cycle can form.
	fn scaled_block(
		&self,
		key: TileCoord,
		budget: Option<Arc<ReadBudget>>,
	) -> futures::future::BoxFuture<'_, Result<ScaledBlock>> {
		async move {
			// A known rough edge, kept on purpose.
			//
			// `get_or_compute` coalesces concurrent callers for one key into a
			// single computation, and the budget travels *inside* that
			// computation. So the caller that wins the race spends its budget on
			// behalf of everyone waiting, and they all receive its result —
			// including its error. Two clients asking for neighbouring low-zoom
			// tiles at the same moment can therefore see one refused for the
			// other's spending, with its own budget untouched.
			//
			// Both alternatives cost more than the defect. Billing each waiter
			// after the fact would mean the ceiling could only notice a runaway
			// build once it had finished, which is most of what it is for;
			// keying the coalescing by budget would make concurrent requests for
			// the same region each rebuild it, which is the sharing that makes
			// them cheap. The failure is transient — the cache does not keep the
			// error, so a retry recomputes — and it only reaches requests for a
			// region that was already over the ceiling.
			//
			// The same goes for cancelling (#265), except that there it is
			// handled: the computation runs under a token that is cancelled
			// only once every request waiting for the block is. Under the token
			// of the caller that started it, cancelling that one would fail
			// everyone else.
			self
				.shared
				.run(key, || {
					self
						.cache
						.get_or_compute(key, self.compute_scaled_block(key, budget.clone()))
				})
				.await
		}
		.boxed()
	}

	#[context("Failed to compute the scaled block at {key:?}")]
	async fn compute_scaled_block(&self, key: TileCoord, budget: Option<Arc<ReadBudget>>) -> Result<ScaledBlock> {
		let bbox = block_bbox(key)?;
		log::trace!("overview: computing scaled block {bbox:?}");
		let container = self.full_images(bbox, budget).await?;
		let (entries, _) = self.scale_and_emit(container, None, true).await?;
		Ok(Arc::new(entries))
	}

	/// Compose full-size images for `bbox` out of the four blocks above it.
	///
	/// Each source block holds tiles already downscaled by half, so a tile here
	/// is its four children placed in quadrants — no scaling happens on this
	/// path, only assembly.
	#[context("Failed to compose images for bbox {bbox:?}")]
	pub async fn compose_from_children(
		&self,
		bbox: TileBBox,
		budget: Option<Arc<ReadBudget>>,
	) -> Result<TileBBoxMap<Option<DynamicImage>>> {
		log::trace!("compose_from_children: {bbox:?}");

		ensure!(
			bbox.level() < self.level_base,
			"bbox level {} must be below the base level {}",
			bbox.level(),
			self.level_base
		);

		let block = bbox.rounded(BLOCK_TILE_COUNT.min(bbox.max_count()));
		ensure!(
			block.width() <= BLOCK_TILE_COUNT && block.height() <= BLOCK_TILE_COUNT,
			"bbox {bbox:?} spans more than one block"
		);

		let mut map: TileBBoxMap<Vec<(TileCoord, DynamicImage)>> = TileBBoxMap::new_default(bbox)?;

		let full_size = self.tile_size;
		let half_size = self.tile_size / 2;

		for child in child_blocks(block) {
			CancelToken::current().check()?;
			let key = child.min_tile()?;

			// The pyramid check is a shortcut past *computing* a block, not a
			// reason to ignore one already held: nothing of the source lies
			// under this child, which is ordinary for any raster that does not
			// cover the whole world, and building it would walk all the way
			// down to the base level only to find nothing there.
			let block = match self.cache.consume(key).await {
				Some(block) => block,
				None if self.metadata.intersection_bbox(&child).is_empty() => continue,
				None => self.scaled_block(key, budget.clone()).await?,
			};

			for (coord1, blob1) in block.iter() {
				let Some(blob1) = blob1 else { continue };
				let coord0 = coord1.to_level_decreased()?;
				if !bbox.includes_coord(&coord0) {
					continue;
				}
				let image1 = versatiles_image::format::png::blob2image(blob1)?;
				ensure!(
					image1.width() == half_size && image1.height() == half_size,
					"cached tile {coord1:?} is {}x{} px, expected {half_size} px square",
					image1.width(),
					image1.height()
				);
				map.get_mut(&coord0)?.push((*coord1, image1));
			}
		}

		let vec: Vec<(TileCoord, DynamicImage)> =
			futures::future::join_all(map.into_iter().filter(|(_, sub_entries)| !sub_entries.is_empty()).map(
				|(coord0, sub_entries)| {
					versatiles_core::stage::spawn_blocking(move || {
						let mut image_tmp = DynamicImage::new_rgba8(full_size, full_size);
						for (coord1, image1) in sub_entries {
							image_tmp
								.copy_from(&image1, (coord1.x % 2) * half_size, (coord1.y % 2) * half_size)
								.expect("half_size sub-image fits at quadrant offset");
						}
						// Kept even when fully transparent: the coordinate stream
						// counts every parent of a source tile, and the two
						// streams have to agree. The source stored the
						// transparent tiles underneath, too.
						Some((coord0, image_tmp))
					})
				},
			))
			.await
			.into_iter()
			.filter_map(|r| r.expect("spawn_blocking task did not panic"))
			.collect();

		TileBBoxMap::<Option<DynamicImage>>::from_iter(bbox, vec.into_iter())
	}

	/// Consume the container: scale each image down for the cache and wrap the
	/// ones inside `emit` in a [`Tile`] — all in parallel, with zero image
	/// clones. Skipping either half costs nothing, so a caller that only wants
	/// tiles does not pay for scaling, and vice versa.
	#[context("Failed to scale and encode tiles for {emit:?}")]
	async fn scale_and_emit(
		&self,
		container: TileBBoxMap<Option<DynamicImage>>,
		emit: Option<TileBBox>,
		scale: bool,
	) -> Result<(ScaledEntries, Vec<(TileCoord, Tile)>)> {
		let format = *self.source.metadata().tile_format();
		let full_size = self.tile_size;
		let scale_fn = self.scale_fn.clone();
		let lossless = self.lossless;

		let results: Vec<_> = futures::future::join_all(container.into_iter().map(|(coord, image_opt)| {
			let scale_fn = scale_fn.clone();
			// Errors, not asserts: a panic here took down the blocking worker
			// for a source whose tiles are not the size it declares.
			versatiles_core::stage::spawn_blocking(move || -> Result<_> {
				let cached = if scale {
					image_opt
						.as_ref()
						.map(|img| {
							ensure!(
								img.width() == full_size && img.height() == full_size,
								"tile {coord:?} is {}x{} px, but the tile size of the source is {full_size} px",
								img.width(),
								img.height()
							);
							let scaled = scale_fn(img)?;
							versatiles_image::format::png::encode(&scaled, Some(0))
						})
						.transpose()?
				} else {
					None
				};
				let tile = if emit.is_some_and(|bbox| bbox.includes_coord(&coord)) {
					image_opt
						.map(|img| {
							let mut tile = Tile::from_image(img, format)?;
							if lossless {
								tile.set_format_quality(Some(100));
							}
							anyhow::Ok((coord, tile))
						})
						.transpose()?
				} else {
					None
				};
				Ok(((coord, cached), tile))
			})
		}))
		.await
		.into_iter()
		.collect::<Result<Vec<_>, _>>()?
		.into_iter()
		.collect::<Result<Vec<_>>>()?;

		let (cache_entries, tiles): (Vec<_>, Vec<_>) = results.into_iter().unzip();

		Ok((cache_entries, tiles.into_iter().flatten().collect()))
	}

	pub async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		if bbox.level() >= self.level_base {
			return self.source.tile_coord_stream(bbox).await;
		}

		let source_bbox_upsized = bbox.at_level(self.level_base);
		let source_bbox = self.metadata.intersection_bbox(&source_bbox_upsized);
		if source_bbox.is_empty() {
			return Ok(TileStream::empty());
		}

		let mut coords = std::collections::HashSet::new();
		let mut stream = self.source.tile_coord_stream(source_bbox).await?;
		while let Some((coord, _)) = stream.next().await {
			let c = coord.at_level(bbox.level());
			if bbox.includes_coord(&c) {
				coords.insert(c);
			}
		}

		let vec: Vec<(TileCoord, ())> = coords.into_iter().map(|c| (c, ())).collect();
		Ok(TileStream::from_vec(vec))
	}

	/// One tile, for a caller waiting on it.
	///
	/// The difference from [`tile_stream`](Self::tile_stream) is the budget.
	/// Bulk streaming is a conversion asking for the whole pyramid on purpose,
	/// and the one call that builds zoom 0 legitimately reads everything
	/// underneath it; a single tile is someone waiting, so there is a ceiling
	/// on how much of the pyramid it may build to answer them.
	#[context("Failed to get tile {coord:?}")]
	pub async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		let budget = self.request_budget.map(|limit| Arc::new(ReadBudget::new(limit)));
		self.tile_within(coord, budget).await
	}

	/// Replace the per-request ceiling.
	///
	/// Exists so a test can prove that a `TileSource::tile` implementation
	/// really routes here — the ceiling is the only observable difference
	/// between doing so and letting the trait's default take the first item of
	/// a one-tile stream, and the alternative way to set it is an environment
	/// variable that every other test in the process would also see.
	#[cfg(test)]
	pub(crate) fn set_request_budget(&mut self, limit: Option<u64>) {
		self.request_budget = limit;
	}

	/// [`tile`](Self::tile) with the budget given rather than read from the
	/// environment, so a test can reach the ceiling without a pyramid big
	/// enough to cost what the ceiling is worth.
	pub(crate) async fn tile_within(&self, coord: &TileCoord, budget: Option<Arc<ReadBudget>>) -> Result<Option<Tile>> {
		let bbox = coord.to_tile_bbox();
		if let Some(budget) = &budget {
			budget.afford(self.cold_reads(bbox, budget.remaining()).await?)?;
		}
		RequestErrors::tile_or_error(async {
			let mut stream = self.tile_stream_within(bbox, budget).await?;
			Ok(stream.next().await.map(|(_, tile)| tile))
		})
		.await
	}

	/// Source tiles [`tile_stream_within`](Self::tile_stream_within) would read
	/// for `bbox`, given what the cache holds right now.
	///
	/// Walks the blocks the build would compute without computing them. A block
	/// either tier of the cache holds is free, along with everything underneath
	/// it, and one nothing of the source lies under is skipped exactly as
	/// [`compose_from_children`](Self::compose_from_children) skips it. Only
	/// blocks are visited, never tiles, and counting stops as soon as it passes
	/// `limit` — so the answer may be any number above `limit` once the request
	/// is over it.
	///
	/// This is what lets the ceiling refuse up front instead of after spending
	/// it: charging reads as they happen, the only thing a request over the
	/// ceiling could learn was that it had already done that much work.
	async fn cold_reads(&self, bbox: TileBBox, limit: u64) -> Result<u64> {
		if bbox.level() > self.level_base {
			return Ok(0);
		}

		// The same first step as `tile_stream_within`.
		let mut todo: Vec<TileBBox> = Vec::new();
		for block in blocks_covering(bbox) {
			if self.metadata.intersection_bbox(&block).is_empty() {
				continue;
			}
			let mut wanted = block;
			wanted.intersect_bbox(&bbox)?;
			if !wanted.is_empty() {
				todo.push(wanted);
			}
		}

		let mut reads = 0;
		while let Some(bbox) = todo.pop() {
			if bbox.level() == self.level_base {
				// Charged the same way `full_images` charges it.
				reads += self.metadata.intersection_bbox(&bbox).count_tiles();
				if reads > limit {
					break;
				}
				continue;
			}

			let block = bbox.rounded(BLOCK_TILE_COUNT.min(bbox.max_count()));
			for child in child_blocks(block) {
				if self.metadata.intersection_bbox(&child).is_empty() {
					continue;
				}
				let key = child.min_tile()?;
				if self.cache.peek(key).await.is_none() {
					todo.push(block_bbox(key)?);
				}
			}
		}
		Ok(reads)
	}

	#[context("Failed to get stream for bbox: {:?}", bbox)]
	pub async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		self.tile_stream_within(bbox, None).await
	}

	async fn tile_stream_within(
		&self,
		bbox: TileBBox,
		budget: Option<Arc<ReadBudget>>,
	) -> Result<TileStream<'static, Tile>> {
		log::trace!("overview::tile_stream {bbox:?}");

		if bbox.level() > self.level_base {
			return self.source.tile_stream(bbox).await;
		}

		let mut tiles: Vec<(TileCoord, Tile)> = Vec::new();

		for block in blocks_covering(bbox) {
			// What the source can possibly have in this block. An empty
			// intersection is ordinary for any raster that does not cover the
			// whole world: below the base level a request outside the data's
			// footprint intersects to nothing. The answer is no tiles, the same
			// one `tile_coord_stream` gives after its own intersection above.
			// See issue #263.
			let present = self.metadata.intersection_bbox(&block);
			if present.is_empty() {
				continue;
			}

			// Only the part of the block the caller asked for. Computing the
			// whole block regardless would mean 256 tiles of work to answer a
			// tile server asking for one.
			let mut wanted = block;
			wanted.intersect_bbox(&bbox)?;
			if wanted.is_empty() {
				continue;
			}

			// Caching a partial block would be worse than not caching it: the
			// entry would be indistinguishable from a complete one and every
			// level built on top of it would silently be missing tiles. So the
			// block is only remembered once what was computed covers everything
			// the source has here — which is exactly what a traversal asks for,
			// since it clips its blocks to the pyramid too. Level 0 has nothing
			// above it to be composed into and is never worth keeping, and with a
			// plan, neither is a block that no exported tile is composed from.
			let key = block.min_tile()?;
			let worth_caching = block.level() > 0 && wanted.includes_bbox(&present) && self.cache.has_use_for(key).await;

			let container = self.full_images(wanted, budget.clone()).await?;
			let (entries, block_tiles) = self.scale_and_emit(container, Some(bbox), worth_caching).await?;

			if worth_caching {
				self.cache.produce(key, Arc::new(entries)).await;
			}
			tiles.extend(block_tiles);
		}

		Ok(TileStream::from_vec(tiles))
	}
}

#[expect(clippy::cast_possible_truncation, reason = "a blob length, already a usize")]
pub(crate) fn estimate_entry_bytes(entries: &[(TileCoord, Option<Blob>)]) -> usize {
	entries
		.iter()
		.map(|(_, blob)| blob.as_ref().map_or(16, |b| b.len() as usize))
		.sum()
}

impl Drop for OverviewCore {
	/// Report what the cache had to do, once, when the operation goes away.
	///
	/// `blocks_computed` is zero for a depth-first pass: every block is
	/// produced just before the level below asks for it, so nothing is ever
	/// built a second time. A number above zero is the cost of arriving in some
	/// other order — which is legitimate, but worth being able to see.
	fn drop(&mut self) {
		let (computed, peak_pending) = self.cache.stats();
		if computed > 0 || peak_pending > 0 {
			log::debug!(
				"overview: {computed} block(s) built on demand, {} MiB peak in blocks awaiting their consumer",
				peak_pending >> 20
			);
		}
	}
}

impl std::fmt::Debug for OverviewCore {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("OverviewCore")
			.field("level_base", &self.level_base)
			.field("tile_size", &self.tile_size)
			.field("metadata", &self.metadata)
			.finish()
	}
}

#[cfg(test)]
mod tests {
	#[test]
	fn only_steps_that_are_too_long_to_lose_are_reported() -> Result<()> {
		let block = TileBBox::from_min_and_size(9, 0, 0, 256, 256)?;
		let more = TileBBox::from_min_and_size(9, 256, 0, 1, 1)?;
		assert_eq!(unsaved_reads(&ReadPlan::new([vec![block], vec![more]])), None);
		assert_eq!(
			unsaved_reads(&ReadPlan::new([vec![more], vec![block, more]])),
			Some(65537)
		);
		Ok(())
	}

	use anyhow::Result;
	use versatiles_core::{GeoBBox, TileFormat, TilePyramid};
	use versatiles_image::traits::DynamicImageTraitOperation;

	use super::*;
	use crate::helpers::dummy_image_source::DummyImageSource;

	async fn make_core(level_base: u8) -> Result<OverviewCore> {
		let pyramid = TilePyramid::from_geo_bbox(
			level_base,
			level_base,
			&GeoBBox::new(2.224, 48.815, 2.47, 48.903).unwrap(),
		)?;
		let source =
			Box::new(DummyImageSource::from_color(&[200u8, 100, 50], 256, TileFormat::PNG, Some(pyramid)).unwrap());
		let scale_fn: ScaleDownFn = Arc::new(|img| img.scaled_down(2));
		OverviewCore::new(source, Some(level_base), scale_fn, TilesRuntime::new_silent()).await
	}

	#[tokio::test]
	async fn tile_coord_stream_at_base_level_delegates_to_source() -> Result<()> {
		let core = make_core(5).await?;
		let bbox = TileBBox::new_full(5)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_ne!(coords, []);
		Ok(())
	}

	#[tokio::test]
	async fn tile_stream_above_base_level_delegates_to_source() -> Result<()> {
		let core = make_core(4).await?;
		let bbox = TileBBox::new_full(5)?;
		// Source only has tiles at level 4; requesting level 5 passes through to source
		let tiles = core.tile_stream(bbox).await?.to_vec().await;
		// source has no tiles at level 5
		let _ = tiles;
		Ok(())
	}

	#[tokio::test]
	async fn compose_from_children_rejects_level_gte_base() -> Result<()> {
		let core = make_core(5).await?;
		let bbox = TileBBox::new_full(5)?;
		let result = core.compose_from_children(bbox, None).await;
		assert!(result.is_err());
		Ok(())
	}

	/// A tile below the base level, outside the data's footprint, is `None`.
	///
	/// This needs no misconfiguration: `make_core` is a correctly built overview
	/// over Paris, and any raster that is not the whole world has the same
	/// shape. Asking for a level-4 tile off the coast of Africa used to abort
	/// the process on an `assert_eq!` deep in `build_images_from_cache`, because
	/// the intersection with the source's pyramid is empty there and an empty
	/// bbox satisfies every guard on the way in. See issue #263.
	#[tokio::test]
	async fn tile_stream_outside_the_data_below_the_base_level_is_empty() -> Result<()> {
		// Base level 8, so the level below spans 128 tiles and a 16-wide block can
		// miss the data. At level 5 it could not: the whole level is one block
		// wide, so rounding always covers Paris again and nothing is ever empty.
		let core = make_core(8).await?;

		// Paris sits near (64, 41) on level 7; this block covers (0..15, 0..15).
		let far_away = TileBBox::from_min_and_max(7, 0, 0, 0, 0)?;
		let tiles = core.tile_stream(far_away).await?.to_vec().await;
		assert!(
			tiles.is_empty(),
			"expected no tiles away from the data, got {}",
			tiles.len()
		);

		// The same request through the sibling method, which already guarded it.
		let coords = core.tile_coord_stream(far_away).await?.to_vec().await;
		assert_eq!(coords, []);

		Ok(())
	}

	/// A base level the source has no tiles at is refused when the operation is
	/// built, not discovered as silence at every zoom.
	///
	/// The pyramid is extended downward from this level, so seeding it from an
	/// empty one inserts nothing and leaves an overview that answers `None`
	/// everywhere. Before issue #263 this configuration panicked instead; the
	/// guard in `tile_stream` turns that into `None`, and this turns it into an
	/// error that names the cause.
	#[tokio::test]
	async fn a_base_level_the_source_has_no_tiles_at_is_refused() -> Result<()> {
		let pyramid = TilePyramid::from_geo_bbox(8, 8, &GeoBBox::new(2.224, 48.815, 2.47, 48.903).unwrap())?;
		let source =
			Box::new(DummyImageSource::from_color(&[200u8, 100, 50], 256, TileFormat::PNG, Some(pyramid)).unwrap());
		let scale_fn: ScaleDownFn = Arc::new(|img| img.scaled_down(2));

		let error = OverviewCore::new(source, Some(3), scale_fn, TilesRuntime::new_silent())
			.await
			.expect_err("level 3 holds no tiles to build from");

		assert!(
			error.to_string().contains("no tiles at level 3"),
			"expected the level to be named, got: {error}"
		);

		Ok(())
	}

	// -----------------------------------------------------------------
	// The ceiling on what one request may build.
	// -----------------------------------------------------------------

	/// A source covering enough ground that one block holds many tiles.
	///
	/// `make_core` covers a single city, which is one tile at zoom 8 — too
	/// little to spend a budget on.
	async fn make_wide_core(level_base: u8) -> Result<OverviewCore> {
		let pyramid =
			TilePyramid::from_geo_bbox(level_base, level_base, &GeoBBox::new(-30.0, 20.0, 30.0, 60.0).unwrap())?;
		let source =
			Box::new(DummyImageSource::from_color(&[200u8, 100, 50], 256, TileFormat::PNG, Some(pyramid)).unwrap());
		let scale_fn: ScaleDownFn = Arc::new(|img| img.scaled_down(2));
		OverviewCore::new(source, Some(level_base), scale_fn, TilesRuntime::new_silent()).await
	}

	#[tokio::test]
	async fn a_request_that_would_build_too_much_is_refused() -> Result<()> {
		let core = make_wide_core(8).await?;
		let coord = core
			.metadata
			.tile_pyramid()
			.unwrap()
			.level_ref(4)
			.to_bbox()
			.min_tile()?;

		let error = core
			.tile_within(&coord, Some(Arc::new(ReadBudget::new(1))))
			.await
			.expect_err("one tile of budget cannot pay for a whole block");
		let error = format!("{error:#}");

		assert!(
			error.contains("source tiles to build"),
			"should say what ran out: {error}"
		);
		assert!(
			error.contains(REQUEST_BUDGET_ENV),
			"should name the way to raise it: {error}"
		);
		Ok(())
	}

	/// A request over the ceiling is refused before it builds anything, and one
	/// exactly at it is not.
	///
	/// Zoom 0 over a fully covered base reads the whole base level, `4^level`
	/// source tiles. Charged only as reads happened, a ceiling one short of
	/// that let the request build three of the four blocks under it before it
	/// failed, so it spent the ceiling without delivering anything. See issue
	/// #264.
	#[tokio::test]
	async fn a_request_over_the_ceiling_is_refused_before_it_builds_anything() -> Result<()> {
		let level_base = 5;
		let full = 4u64.pow(u32::from(level_base));
		let coord = TileCoord::new(0, 0, 0)?;

		let core = make_world_core(level_base).await?;
		let error = core
			.tile_within(&coord, Some(Arc::new(ReadBudget::new(full - 1))))
			.await
			.expect_err("one tile short of the base level cannot pay for zoom 0");
		assert!(
			format!("{error:#}").contains("predicted before reading"),
			"should be refused up front: {error:#}"
		);
		assert_eq!(core.cache.stats().0, 0, "nothing should have been built");
		assert_eq!(core.cache.entry_count().await, 0, "nothing should have been cached");

		let core = make_world_core(level_base).await?;
		let tile = core.tile_within(&coord, Some(Arc::new(ReadBudget::new(full)))).await?;
		assert!(tile.is_some(), "the whole base level is exactly what zoom 0 costs");
		Ok(())
	}

	/// A source covering the whole world at `level_base` and nothing else.
	async fn make_world_core(level_base: u8) -> Result<OverviewCore> {
		let pyramid = TilePyramid::from_geo_bbox(level_base, level_base, &GeoBBox::new(-180.0, -85.0, 180.0, 85.0)?)?;
		assert_eq!(pyramid.count_tiles(), 4u64.pow(u32::from(level_base)));
		let source =
			Box::new(DummyImageSource::from_color(&[200u8, 100, 50], 256, TileFormat::PNG, Some(pyramid)).unwrap());
		let scale_fn: ScaleDownFn = Arc::new(|img| img.scaled_down(2));
		OverviewCore::new(source, Some(level_base), scale_fn, TilesRuntime::new_silent()).await
	}

	/// A warm request is not refused, however expensive it would have been cold.
	///
	/// This is why the ceiling counts tiles actually read rather than
	/// predicting the cost from the pyramid: the prediction cannot see the
	/// cache, so it would refuse exactly the requests that are already cheap —
	/// the neighbours a tile server asks for right after the first one.
	#[tokio::test]
	async fn a_warm_request_is_not_refused() -> Result<()> {
		let core = make_core(8).await?;
		let coord = core
			.metadata
			.tile_pyramid()
			.unwrap()
			.level_ref(4)
			.to_bbox()
			.min_tile()?;

		// Cold, with room to spare; then again with a budget of nothing.
		core
			.tile_within(&coord, Some(Arc::new(ReadBudget::new(u64::MAX))))
			.await?;

		let warm = core.tile_within(&coord, Some(Arc::new(ReadBudget::new(0)))).await?;
		assert!(warm.is_some(), "a request that reads nothing should not be refused");
		Ok(())
	}

	/// A request whose token is cancelled stops between blocks with
	/// `Cancelled`, and a request for the same tile running beside it, which
	/// shares the blocks, still gets its tile (#265).
	#[tokio::test]
	async fn a_cancelled_request_stops_without_failing_its_neighbour() -> Result<()> {
		let core = make_core(8).await?;
		let coord = core
			.metadata
			.tile_pyramid()
			.unwrap()
			.level_ref(3)
			.to_bbox()
			.min_tile()?;

		let cancelled = CancelToken::new();
		cancelled.cancel();
		let (a, b) = tokio::join!(
			cancelled.scope(core.tile_within(&coord, None)),
			CancelToken::new().scope(core.tile_within(&coord, None)),
		);
		let error = a.unwrap_err();
		assert!(versatiles_core::Cancelled::is_cause_of(&error), "{error:#}");
		assert!(b?.is_some());
		Ok(())
	}

	/// A source whose first read of base tiles waits at a gate until released,
	/// and which counts its reads. The overview reads one block at a time, so
	/// while the gate is shut, the build is paused at a known point.
	#[derive(Debug)]
	struct GatedSource {
		inner: Box<dyn TileSource>,
		gate: tokio::sync::Semaphore,
		reads: AtomicU64,
	}

	#[async_trait::async_trait]
	impl TileSource for GatedSource {
		fn source_type(&self) -> Arc<versatiles_container::SourceType> {
			self.inner.source_type()
		}

		fn metadata(&self) -> &TileSourceMetadata {
			self.inner.metadata()
		}

		fn tilejson(&self) -> &TileJSON {
			self.inner.tilejson()
		}

		async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
			if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
				drop(self.gate.acquire().await?);
			}
			self.inner.tile_stream(bbox).await
		}
	}

	/// An overview over a source whose four base tiles lie in four different
	/// blocks, so that building zoom 0 takes four reads, one after another.
	/// Returns the overview and a way to reach its source.
	async fn gated_core() -> Result<(Arc<OverviewCore>, Arc<GatedSource>)> {
		let base = 5;
		let pyramid = TilePyramid::from_geo_bbox(base, base, &GeoBBox::new(-1.0, -1.0, 1.0, 1.0)?)?;
		assert_eq!(pyramid.count_tiles(), 4);
		let source = Arc::new(GatedSource {
			inner: Box::new(DummyImageSource::from_color(
				&[200u8, 100, 50],
				256,
				TileFormat::PNG,
				Some(pyramid),
			)?),
			gate: tokio::sync::Semaphore::new(0),
			reads: AtomicU64::new(0),
		});
		let scale_fn: ScaleDownFn = Arc::new(|img| img.scaled_down(2));
		let shared: Arc<dyn TileSource> = source.clone();
		let core = OverviewCore::new(Box::new(shared), Some(base), scale_fn, TilesRuntime::new_silent()).await?;
		Ok((Arc::new(core), source))
	}

	impl GatedSource {
		async fn until_first_read(&self) {
			while self.reads.load(Ordering::SeqCst) == 0 {
				tokio::task::yield_now().await;
			}
		}

		fn open(&self) {
			self.gate.add_permits(1000);
		}
	}

	/// Requests for zoom 0 from `core`, one per token, each on its own task.
	fn requests(core: &Arc<OverviewCore>, tokens: &[CancelToken]) -> Vec<tokio::task::JoinHandle<Result<Option<Tile>>>> {
		tokens
			.iter()
			.map(|token| {
				let core = Arc::clone(core);
				tokio::spawn(
					token
						.clone()
						.scope(async move { core.tile_within(&TileCoord::new(0, 0, 0)?, None).await }),
				)
			})
			.collect()
	}

	fn is_cancelled<T>(result: &Result<T>) -> bool {
		result
			.as_ref()
			.err()
			.is_some_and(versatiles_core::Cancelled::is_cause_of)
	}

	/// Without anyone cancelling, building zoom 0 reads all four base blocks.
	#[tokio::test(flavor = "multi_thread")]
	async fn race_baseline_reads_every_block() -> Result<()> {
		let (core, source) = gated_core().await?;
		let [request] = requests(&core, &[CancelToken::new()]).try_into().unwrap();
		source.until_first_read().await;
		source.open();
		assert!(request.await??.is_some());
		assert_eq!(source.reads.load(Ordering::SeqCst), 4);
		Ok(())
	}

	/// The risk the combined token exists for: cancelling the request that
	/// started the shared build must not fail the other one waiting for it.
	#[tokio::test(flavor = "multi_thread")]
	async fn race_cancelling_the_starter_does_not_fail_the_other_waiter() -> Result<()> {
		let (core, source) = gated_core().await?;
		let a = CancelToken::new();
		let [first] = requests(&core, std::slice::from_ref(&a)).try_into().unwrap();
		source.until_first_read().await;
		let [second] = requests(&core, &[CancelToken::new()]).try_into().unwrap();

		a.cancel();
		source.open();

		assert!(second.await??.is_some(), "the request nobody cancelled gets its tile");
		let first = first.await?;
		assert!(first.is_ok() || is_cancelled(&first), "{first:?}");
		assert_eq!(source.reads.load(Ordering::SeqCst), 4);
		Ok(())
	}

	/// Once every request waiting for the build is cancelled, the build stops
	/// at its next block instead of reading the rest of the source.
	#[tokio::test(flavor = "multi_thread")]
	async fn race_shared_work_stops_once_everyone_cancelled() -> Result<()> {
		let (core, source) = gated_core().await?;
		let tokens = [CancelToken::new(), CancelToken::new()];
		let handles = requests(&core, &tokens);
		source.until_first_read().await;

		for token in &tokens {
			token.cancel();
		}
		source.open();

		for handle in handles {
			let result = handle.await?;
			assert!(is_cancelled(&result), "{result:?}");
		}
		assert_eq!(
			source.reads.load(Ordering::SeqCst),
			1,
			"no block read after everyone gave up"
		);
		Ok(())
	}

	/// A request that arrives after everyone else gave up still gets its tile:
	/// either it keeps the build going, or it starts it again.
	#[tokio::test(flavor = "multi_thread")]
	async fn race_a_late_request_gets_its_tile() -> Result<()> {
		let (core, source) = gated_core().await?;
		let tokens = [CancelToken::new(), CancelToken::new()];
		let early = requests(&core, &tokens);
		source.until_first_read().await;
		for token in &tokens {
			token.cancel();
		}

		let [late] = requests(&core, &[CancelToken::new()]).try_into().unwrap();
		source.open();

		assert!(late.await??.is_some());
		for handle in early {
			let result = handle.await?;
			assert!(result.is_ok() || is_cancelled(&result), "{result:?}");
		}
		Ok(())
	}

	/// Bulk streaming has no ceiling.
	///
	/// A conversion asks for the whole pyramid on purpose, and the single call
	/// that builds zoom 0 legitimately reads everything underneath it.
	#[tokio::test]
	async fn bulk_streaming_is_not_budgeted() -> Result<()> {
		let core = make_core(8).await?;
		let coord = core
			.metadata
			.tile_pyramid()
			.unwrap()
			.level_ref(4)
			.to_bbox()
			.min_tile()?;

		assert!(
			core
				.tile_within(&coord, Some(Arc::new(ReadBudget::new(0))))
				.await
				.is_err(),
			"a budget of nothing should refuse a request that has to read"
		);

		let tiles = core.tile_stream(coord.to_tile_bbox()).await?.to_vec().await;
		assert_eq!(tiles.len(), 1, "the same tile, streamed, should not be refused");
		Ok(())
	}

	#[test]
	fn the_request_ceiling_is_read_in_tiles() {
		assert_eq!(parse_request_budget(None), Some(DEFAULT_REQUEST_BUDGET));
		assert_eq!(parse_request_budget(Some("100")), Some(100));
		assert_eq!(parse_request_budget(Some(" 100 ")), Some(100));
		assert_eq!(parse_request_budget(Some("0")), None, "0 removes the ceiling");
		assert_eq!(parse_request_budget(Some("many")), Some(DEFAULT_REQUEST_BUDGET));
		assert_eq!(parse_request_budget(Some("-1")), Some(DEFAULT_REQUEST_BUDGET));
	}

	#[tokio::test]
	async fn tile_coord_stream_below_base_level_returns_coords() -> Result<()> {
		let core = make_core(5).await?;
		let bbox = TileBBox::new_full(4)?;
		let coords = core.tile_coord_stream(bbox).await?.to_vec().await;
		assert_ne!(coords, []);
		Ok(())
	}
}
