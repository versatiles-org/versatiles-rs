use std::{ops::Deref, sync::Arc};

use anyhow::{Result, ensure};
use deadpool::managed::{Manager, Object, Pool, RecycleResult};
use gdal::{
	Dataset,
	config::{get_config_option, set_config_option},
};
use versatiles_core::{GeoBBox, WORLD_SIZE, utils::float_to_int};
use versatiles_derive::context;

use super::Instance;

/// Asks GDAL to decode and warp with every core — unless someone already said
/// otherwise.
///
/// Rendering a tile pyramid is the work this process exists to do, so every
/// core is the right default and GDAL's own default of one is not. But
/// `GDAL_NUM_THREADS` is a process-global setting, the same shape as
/// `GDAL_PAM_ENABLED` was in #261: setting it unconditionally means a caller
/// who chose a thread count — through the environment, or because they embed
/// this crate in a process that has other work to do — silently does not get
/// what they asked for. A library may pick a default; it may not overrule a
/// decision.
///
/// `CPLGetConfigOption` reads the environment as well as options set in code,
/// so both spellings of "I have chosen" are honoured. Setting the option also
/// makes it non-empty, so every pool built after the first one takes this same
/// branch and leaves it alone.
fn use_all_cpus_unless_told_otherwise() -> Result<()> {
	let chosen = get_config_option("GDAL_NUM_THREADS", "")?;
	if chosen.is_empty() {
		set_config_option("GDAL_NUM_THREADS", "ALL_CPUS")?;
		log::trace!("GDAL_NUM_THREADS set to ALL_CPUS");
	} else {
		log::trace!("GDAL_NUM_THREADS left at {chosen}, which was chosen before this pool was built");
	}
	Ok(())
}

/// Manager for deadpool that creates and recycles GDAL dataset instances
struct GdalManager {
	open_dataset: Arc<dyn Fn() -> Result<Dataset> + Send + Sync + 'static>,
	reuse_limit: u32,
}

impl Manager for GdalManager {
	type Type = Instance;
	type Error = anyhow::Error;

	async fn create(&self) -> Result<Self::Type, Self::Error> {
		use anyhow::Context;
		let open_dataset = self.open_dataset.clone();
		let result = versatiles_core::stage::spawn_blocking(move || {
			let ds = (open_dataset)().context("failed to open GDAL dataset via factory")?;
			Ok(Instance::new(ds))
		})
		.await;

		match result {
			Ok(Ok(instance)) => Ok(instance),
			Ok(Err(e)) => Err(e),
			Err(e) => Err(anyhow::anyhow!("spawn_blocking failed: {e}")),
		}
	}

	// `async` with nothing to await: deadpool's `Manager` trait declares this
	// method async, so the signature is not ours to change.
	#[expect(
		clippy::unused_async_trait_impl,
		reason = "the deadpool trait declares `recycle` async; this one has nothing to await"
	)]
	async fn recycle(&self, obj: &mut Self::Type, _metrics: &deadpool::managed::Metrics) -> RecycleResult<Self::Error> {
		use deadpool::managed::RecycleError;

		// Check if instance has exceeded reuse limit
		if obj.age() > self.reuse_limit {
			return Err(RecycleError::message("instance exceeded reuse limit"));
		}

		// Cleanup the instance for reuse
		obj.cleanup().map_err(RecycleError::Backend)?;
		Ok(())
	}
}

#[derive(Clone)]
pub struct GdalPool {
	pool: Pool<GdalManager>,
	bboxes: Vec<GeoBBox>,
	pixel_size: f64,
}

// The pool is shared by every task that needs a dataset, so it has to be
// thread-safe. Note what is deliberately *not* asserted: `Instance`. A GDAL
// dataset must not be touched by two threads at once, and the pool is what makes
// that impossible — it lends each instance out exclusively — so `Instance` has
// no business being `Sync`, and no longer claims to be.
const _: fn() = || {
	fn assert_send_sync<T: Send + Sync>() {}
	assert_send_sync::<GdalPool>();
};

impl GdalPool {
	/// Create a `GdalPool` from a factory that opens a fresh GDAL `Dataset` on demand.
	///
	/// Returns the pool together with a probe `Dataset` that was opened during
	/// construction. Callers can inspect this dataset for additional metadata
	/// (e.g. band mapping) without going through the pool.
	#[context("Failed to create GDAL dataset via factory")]
	pub async fn new_with_factory(
		open_dataset: Arc<dyn Fn() -> Result<Dataset> + Send + Sync + 'static>,
		reuse_limit: u32,
		concurrency_limit: usize,
	) -> Result<(GdalPool, Dataset)> {
		use_all_cpus_unless_told_otherwise()?;

		// Open one dataset to probe metadata
		let dataset = (open_dataset)()?;
		log::trace!(
			"Opened GDAL dataset ({}x{}, bands={})",
			dataset.raster_size().0,
			dataset.raster_size().1,
			dataset.raster_count()
		);
		let instance = Instance::new(dataset);
		let bboxes = instance.bboxes()?;
		let pixel_size = instance.pixel_size()?;
		instance.warn_about_missing_grid()?;
		log::trace!("Dataset pixel_size (m/px): {pixel_size:.6}");
		log::trace!("Dataset bboxes (EPSG:4326): {bboxes:?}");

		// Open a second probe dataset for callers to inspect
		// (the first one was consumed by Instance::new above).
		let probe = (open_dataset)()?;

		// Create deadpool manager and pool - single synchronization point!
		let manager = GdalManager {
			open_dataset,
			reuse_limit: reuse_limit.min(1024),
		};

		let pool = Pool::builder(manager)
			.max_size(concurrency_limit.max(1))
			.build()
			.context("failed to build deadpool")?;

		Ok((
			GdalPool {
				pool,
				bboxes,
				pixel_size,
			},
			probe,
		))
	}

	/// Get an instance from the pool.
	pub async fn instance(&self) -> Result<PooledInstance> {
		let obj = self
			.pool
			.get()
			.await
			.map_err(|e| anyhow::anyhow!("failed to get instance from pool: {e}"))?;
		Ok(PooledInstance(obj))
	}

	/// The area of the dataset in EPSG:4326: one box, or two if it crosses the
	/// antimeridian, see [`Instance::bboxes`].
	pub fn bboxes(&self) -> &[GeoBBox] {
		&self.bboxes
	}

	/// Compute the **maximum** Web-Mercator zoom level supported by this dataset's
	/// native ground resolution.
	///
	/// ## How it's computed
	/// 1. `dataset_pixel_size()` (called during construction) estimates the dataset's
	///    native resolution at the image center, **in EPSG:3857 meters per pixel**.
	/// 2. For a given `tile_size` (e.g. 256 or 512), the ground resolution at zoom 0 is
	///    `initial_res = (2pi * 6_378_137) / tile_size`.
	/// 3. The maximum zoom is:
	///
	///    ```text
	///    z_max = ceil( log2( initial_res / pixel_size_m ) )
	///    ```
	///
	///    This returns the smallest integer zoom whose nominal tile resolution is
	///    **not finer** than the dataset's native resolution.
	///
	/// The result is clamped to the range `[0, 31]`.
	#[context("Failed to compute max zoom level for tile size {tile_size}")]
	pub fn level_max(&self, tile_size: u32) -> Result<u8> {
		ensure!(tile_size > 0, "tile_size must be > 0");
		log::trace!(
			"level_max(tile_size={}) with pixel_size={:.6}",
			tile_size,
			self.pixel_size
		);

		// Initial resolution (meters per pixel at zoom 0)
		let initial_res = WORLD_SIZE / f64::from(tile_size);
		let zf = (initial_res / self.pixel_size).log2().ceil();
		log::trace!("initial_res={initial_res:.6}, zf(raw)={zf:.6}");
		let z: i32 = float_to_int(zf).unwrap_or(0);
		log::trace!("Computed max level: {}", z.clamp(0, 31));
		Ok(u8::try_from(z.clamp(0, 31))?)
	}
}

impl std::fmt::Debug for GdalPool {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GdalPool")
			.field("pool", &"<deadpool::Pool<GdalManager>>")
			.field("bboxes", &self.bboxes)
			.field("pixel_size", &self.pixel_size)
			.finish()
	}
}

/// An opaque handle to a pooled GDAL `Instance`.
/// Automatically returned to the pool when dropped.
pub struct PooledInstance(Object<GdalManager>);

impl Deref for PooledInstance {
	type Target = Instance;
	fn deref(&self) -> &Instance {
		&self.0
	}
}

#[cfg(test)]
mod tests {
	use gdal::config::clear_config_option;

	use super::*;

	/// A thread count the caller chose survives pool construction, and the
	/// default is still applied when nobody chose one.
	///
	/// Both halves are one test because they mutate one process-global option:
	/// as two tests they would race each other. They are safe against the rest
	/// of the suite either way — a pool built concurrently either sees a value
	/// and leaves it, or sets the same `ALL_CPUS` this asserts.
	#[test]
	fn a_thread_count_the_caller_chose_is_left_alone() {
		set_config_option("GDAL_NUM_THREADS", "2").unwrap();
		use_all_cpus_unless_told_otherwise().unwrap();
		assert_eq!(
			get_config_option("GDAL_NUM_THREADS", "").unwrap(),
			"2",
			"the pool overruled a thread count the caller had chosen"
		);

		clear_config_option("GDAL_NUM_THREADS").unwrap();
		use_all_cpus_unless_told_otherwise().unwrap();
		assert_eq!(
			get_config_option("GDAL_NUM_THREADS", "").unwrap(),
			"ALL_CPUS",
			"with nothing chosen, the pool should still ask for every core"
		);
	}
}
