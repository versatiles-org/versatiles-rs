use std::{
	collections::BTreeMap,
	num::NonZeroU32,
	path::Path,
	sync::{Arc, atomic::Ordering},
};

use anyhow::{Result, bail};
use versatiles_core::{RequestErrors, Stage, StageStats};

use super::{EventBus, RuntimeBuilder, RuntimeInner};
use crate::{
	BuildTrace, CacheType, ContainerRegistry, DataLocation, DataSource, ProgressHandle, SharedTileSource, SourceInputs,
	TileSourceMetadata,
};

/// Immutable runtime configuration and services for tile processing operations
///
/// `TilesRuntime` provides:
/// - Global processing parameters (memory limits, cache preferences)
/// - Container format registry (readers/writers)
/// - Unified event system (logs, progress, messages)
/// - Progress tracking factory
///
/// Once created, the runtime is immutable and cheap to clone (Arc-based).
/// Share it across async tasks, threads, and processing pipelines.
#[derive(Clone)]
pub struct TilesRuntime {
	pub(crate) inner: Arc<RuntimeInner>,
	/// Where the files opened with this handle are noted, if anyone asked.
	pub(crate) inputs: Option<Arc<SourceInputs>>,
	/// How many containers share the memory for reading, see
	/// [`with_shared_read_memory`](TilesRuntime::with_shared_read_memory).
	pub(crate) readers: NonZeroU32,
}

/// Reports the settings a reader's behaviour actually depends on, and nothing
/// about the shared machinery (registry, event bus, progress) that every
/// runtime carries alike.
///
/// Exists so the many sources that hold a runtime can keep `#[derive(Debug)]`
/// rather than each hand-writing an impl to skip this one field.
impl std::fmt::Debug for TilesRuntime {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TilesRuntime")
			.field("abort_on_error", &self.inner.abort_on_error.load(Ordering::Relaxed))
			.field("force", &self.inner.force.load(Ordering::Relaxed))
			.field("error_count", &self.error_count())
			.field("writer_options", &self.writer_options())
			.finish_non_exhaustive()
	}
}

impl TilesRuntime {
	/// Create a new runtime with default settings
	///
	/// Equivalent to `TilesRuntime::builder().build()`
	#[must_use]
	pub fn new() -> Self {
		Self::builder().build()
	}

	/// A runtime that emits progress events but never draws to the terminal.
	#[must_use]
	pub fn new_silent() -> Self {
		Self::builder().silent_progress(true).build()
	}

	/// Create a builder for customizing runtime configuration
	///
	/// # Examples
	///
	/// ```no_run
	/// use versatiles_container::TilesRuntime;
	///
	/// let runtime = TilesRuntime::builder()
	///     .with_disk_cache(std::path::Path::new("/tmp/versatiles_cache"))
	///     .silent_progress(true)
	///     .build();
	/// ```
	#[must_use]
	pub fn builder() -> RuntimeBuilder {
		RuntimeBuilder::default()
	}

	/// This runtime, but noting every file opened with it.
	///
	/// For one source: open it with the returned runtime, and the returned
	/// [`SourceInputs`] tells later whether its files were replaced. Everything
	/// else is shared with this runtime.
	#[must_use]
	pub fn with_inputs(&self) -> (Self, Arc<SourceInputs>) {
		let inputs = Arc::new(SourceInputs::default());
		let runtime = Self {
			inner: Arc::clone(&self.inner),
			inputs: Some(Arc::clone(&inputs)),
			readers: self.readers,
		};
		(runtime, inputs)
	}

	/// This runtime, for containers of which up to `readers` are streamed at
	/// the same time.
	///
	/// A container that is streamed reads ahead, by default up to 256 MiB
	/// (`VERSATILES_CHUNK_READ_MEMORY`). Of those opened with the returned
	/// runtime, each reads ahead only its part of that, in smaller requests, so
	/// that all of them together stay within it. Everything else is shared with
	/// this runtime.
	#[must_use]
	pub fn with_shared_read_memory(&self, readers: NonZeroU32) -> Self {
		Self {
			readers,
			..self.clone()
		}
	}

	pub(crate) fn registry(&self) -> &ContainerRegistry {
		&self.inner.registry
	}

	pub(crate) fn inputs(&self) -> Option<&SourceInputs> {
		self.inputs.as_deref()
	}

	/// Notes a local file that is about to be opened, if this runtime is one
	/// of [`with_inputs`](Self::with_inputs). Containers and URLs are noted by
	/// themselves; this is for files an operation opens on its own.
	pub fn note_input_path(&self, path: &Path) {
		if let Some(inputs) = self.inputs() {
			inputs.note_path(path);
		}
	}

	/// Notes the text of a pipeline that is about to be built, if this runtime is
	/// one of [`with_inputs`](Self::with_inputs), so that a resumed conversion can
	/// tell that it is still the same one.
	pub fn note_pipeline(&self, vpl: &str) {
		if let Some(inputs) = self.inputs() {
			inputs.note_pipeline(vpl);
		}
	}

	/// Get the cache type configuration
	#[must_use]
	pub fn cache_type(&self) -> &CacheType {
		&self.inner.cache_type
	}

	/// Get the SSH identity file path, if configured
	#[must_use]
	pub fn ssh_identity(&self) -> Option<&Path> {
		self.inner.ssh_identity.as_deref()
	}

	/// Get the event bus
	///
	/// Use the event bus to subscribe to runtime events or emit custom events.
	#[must_use]
	pub fn events(&self) -> &EventBus {
		&self.inner.event_bus
	}

	/// Record a read error that would otherwise be silently dropped.
	///
	/// Always logs via the `log` crate and emits an `Event::Error` on the bus.
	/// When the runtime was built with
	/// [`RuntimeBuilder::abort_on_error(true)`](super::RuntimeBuilder::abort_on_error),
	/// [`had_errors`](Self::had_errors) starts returning `true` as soon as the
	/// first error is recorded — so callers can abort after their stream drains
	/// rather than silently producing truncated output. A request for a single
	/// tile learns of it through [`RequestErrors`].
	///
	/// # Arguments
	/// * `source` — short label identifying the producer (e.g.
	///   `"versatiles block index"`, `"from_tilejson tile z/x/y"`).
	/// * `err` — the underlying error. Its full context chain is preserved in
	///   the emitted message (formatted with `{:#}`).
	pub fn record_error(&self, source: &str, err: &anyhow::Error) {
		let message = format!("{source}: {err:#}");
		log::error!("{message}");
		RequestErrors::record(&message);
		self.inner.event_bus.error(message);
		self.inner.error_count.fetch_add(1, Ordering::Relaxed);
	}

	/// Number of errors recorded via [`record_error`](Self::record_error)
	/// since this runtime was built. Clones share the same counter.
	#[must_use]
	pub fn error_count(&self) -> usize {
		self.inner.error_count.load(Ordering::Relaxed)
	}

	/// `true` when the runtime was built (or subsequently set) in
	/// abort-on-error mode and at least one error has been recorded.
	///
	/// Convert entry points use this after their stream drains to turn silent
	/// drops into hard failures. Servers leave abort-on-error disabled, so
	/// this always returns `false` for them.
	#[must_use]
	pub fn had_errors(&self) -> bool {
		self.inner.abort_on_error.load(Ordering::Relaxed) && self.error_count() > 0
	}

	/// Override the abort-on-error flag after construction.
	///
	/// The CLI builds one shared runtime in `main` and dispatches it to every
	/// subcommand. The `convert` subcommand flips this to `true` on entry so
	/// the conversion aborts on any silent-drop error; `serve` leaves it
	/// `false` so the server keeps running when a read fails.
	pub fn set_abort_on_error(&self, abort: bool) {
		self.inner.abort_on_error.store(abort, Ordering::Relaxed);
	}

	/// Starts measuring the stages created from now on: each one
	/// [`stage`](Self::stage) hands out is kept, for
	/// [`stage_stats`](Self::stage_stats) to report.
	pub fn measure_stages(&self) {
		let mut stages = self.inner.stages.lock().expect("poisoned mutex");
		stages.get_or_insert_with(Vec::new);
	}

	/// Keeps how a pipeline was built, replacing the one kept before. A
	/// pipeline calls this when it is built, and a conversion of it that is
	/// refused for its size reads the trace back.
	pub fn set_build_trace(&self, trace: Arc<BuildTrace>) {
		*self.inner.build_trace.lock().expect("poisoned mutex") = Some(trace);
	}

	/// How the source that produces `metadata` was built, if it is the
	/// pipeline built last under this runtime.
	#[must_use]
	pub fn build_trace_of(&self, metadata: &TileSourceMetadata) -> Option<Arc<BuildTrace>> {
		let trace = self.inner.build_trace.lock().expect("poisoned mutex");
		trace.as_ref().filter(|trace| trace.describes(metadata)).cloned()
	}

	/// A new stage to count the work of `name`, which reads from `input`, or
	/// `None` while stages are not measured. A pipeline makes one per
	/// operation.
	#[must_use]
	pub fn stage(&self, name: &str, input: Option<Arc<Stage>>) -> Option<Arc<Stage>> {
		let mut stages = self.inner.stages.lock().expect("poisoned mutex");
		let stages = stages.as_mut()?;
		let stage = Stage::new(name, input);
		stages.push(Arc::clone(&stage));
		Some(stage)
	}

	/// The stage created last, which in a pipeline is its last operation: the
	/// one a writer reads from.
	#[must_use]
	pub fn last_stage(&self) -> Option<Arc<Stage>> {
		let stages = self.inner.stages.lock().expect("poisoned mutex");
		stages.as_ref()?.last().cloned()
	}

	/// What each measured stage has cost so far, in the order the stages were
	/// created.
	#[must_use]
	pub fn stage_stats(&self) -> Vec<StageStats> {
		let stages = self.inner.stages.lock().expect("poisoned mutex");
		stages.iter().flatten().map(|stage| stage.stats()).collect()
	}

	/// Whether the user has authorised replacing a destination a conversion
	/// would otherwise refuse to touch.
	///
	/// Replacing a directory means deleting whatever else is inside it, which no
	/// amount of atomicity makes safe — so an existing non-empty directory is
	/// refused unless this is set. Overwriting a *file* needs no such
	/// authorisation: it is atomic, and the old contents survive until the moment
	/// the new output is complete.
	#[must_use]
	pub fn force(&self) -> bool {
		self.inner.force.load(Ordering::Relaxed)
	}

	/// Override the force flag after construction, the way the CLI does from
	/// `--force`.
	pub fn set_force(&self, force: bool) {
		self.inner.force.store(force, Ordering::Relaxed);
	}

	/// A format-specific writer option, if set.
	///
	/// See [`RuntimeBuilder::writer_option`](super::RuntimeBuilder::writer_option).
	#[must_use]
	pub fn writer_option(&self, key: &str) -> Option<String> {
		self
			.inner
			.writer_options
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.get(key)
			.cloned()
	}

	/// A writer option parsed as a boolean.
	///
	/// Accepts `true`/`false`, `1`/`0` and `yes`/`no`, case-insensitively.
	/// Anything else is an error rather than a silent `false` — a writer option
	/// that quietly does nothing is the failure this mechanism exists to avoid.
	///
	/// # Errors
	/// Returns an error if the value is set but is not one of the accepted forms.
	pub fn writer_option_bool(&self, key: &str) -> Result<Option<bool>> {
		let Some(value) = self.writer_option(key) else {
			return Ok(None);
		};
		match value.trim().to_ascii_lowercase().as_str() {
			"true" | "1" | "yes" => Ok(Some(true)),
			"false" | "0" | "no" => Ok(Some(false)),
			other => bail!("writer option '{key}' expects true or false, got '{other}'"),
		}
	}

	/// All writer options currently set, in key order.
	#[must_use]
	pub fn writer_options(&self) -> BTreeMap<String, String> {
		self
			.inner
			.writer_options
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}

	/// Replace the writer options after construction.
	///
	/// The CLI builds one shared runtime in `main` and dispatches it to every
	/// subcommand, so `convert` fills these in on entry — the same reason
	/// [`set_abort_on_error`](Self::set_abort_on_error) exists.
	pub fn set_writer_options(&self, options: BTreeMap<String, String>) {
		*self
			.inner
			.writer_options
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = options;
	}

	/// Create a progress bar for tracking operations
	///
	/// Progress bars emit events through the event bus and can be monitored
	/// by subscribing to Progress events.
	///
	/// # Arguments
	/// * `message` - Description of the operation
	/// * `total` - Total number of items/bytes to process
	///
	/// # Examples
	///
	/// ```no_run
	/// # use versatiles_container::TilesRuntime;
	/// let runtime = TilesRuntime::new();
	/// let progress = runtime.create_progress("Converting tiles", 1000);
	///
	/// for i in 0..1000 {
	///     progress.inc(1);
	/// }
	///
	/// progress.finish();
	/// ```
	#[must_use]
	pub fn create_progress(&self, message: &str, total: u64) -> ProgressHandle {
		// The lock is released before the handle exists: creating it emits an
		// event, and a listener that creates a progress itself used to
		// deadlock on this mutex.
		let prepared = self.inner.progress_factory.lock().expect("poisoned mutex").prepare();
		prepared.create(message, total)
	}

	/// Write tiles to a filesystem path, picking the writer from its extension.
	pub async fn write_to_path(&self, reader: SharedTileSource, path: &Path) -> Result<()> {
		self.inner.registry.write_to_path(reader, path, self.clone()).await
	}

	/// Write tiles to a destination specified as a string (path or SFTP URL).
	pub async fn write_to_str(&self, reader: SharedTileSource, destination: &str) -> Result<()> {
		self
			.inner
			.registry
			.write_to_str(reader, destination, self.clone())
			.await
	}

	/// Open a tile container reader from a path or URL given as a string.
	pub async fn reader_from_str(&self, filename: &str) -> Result<SharedTileSource> {
		self.inner.registry.reader_from_str(filename, self.clone()).await
	}

	/// Open a tile container reader from a [`DataLocation`] (path or URL).
	pub async fn reader_from_location(&self, location: DataLocation) -> Result<SharedTileSource> {
		self.inner.registry.reader_from_location(location, self.clone()).await
	}

	/// Open a tile container reader, authenticating SFTP with `ssh_identity`.
	///
	/// The identity applies to this source alone and wins over
	/// [`Self::ssh_identity`], which applies to every source in the process.
	pub async fn reader_from_location_with_ssh_identity(
		&self,
		location: DataLocation,
		ssh_identity: Option<&Path>,
	) -> Result<SharedTileSource> {
		self
			.inner
			.registry
			.reader_from_location_with_ssh_identity(location, self.clone(), ssh_identity)
			.await
	}

	/// Open a tile container reader from an already-resolved [`DataSource`].
	pub async fn reader(&self, data_source: DataSource) -> Result<SharedTileSource> {
		self.inner.registry.reader(data_source, self.clone()).await
	}
}

impl Default for TilesRuntime {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::Event;

	#[test]
	fn test_runtime_creation() {
		let runtime = TilesRuntime::new();
		assert_eq!(runtime.cache_type(), &CacheType::InMemory);
	}

	#[test]
	fn test_runtime_builder() {
		let runtime = TilesRuntime::builder()
			.with_memory_cache()
			.silent_progress(true)
			.build();

		assert_eq!(runtime.cache_type(), &CacheType::InMemory);
	}

	#[test]
	fn test_event_bus() {
		let runtime = TilesRuntime::new();
		let events = Arc::new(std::sync::Mutex::new(Vec::new()));
		let events_clone = events.clone();

		runtime.events().subscribe(move |event| {
			events_clone.lock().unwrap().push(format!("{event:?}"));
		});

		runtime.events().step("Test step".to_string());
		runtime.events().warn("Test warning".to_string());
		runtime.events().error("Test error".to_string());

		let captured = events.lock().unwrap();
		assert_eq!(captured.len(), 3);
		assert!(captured[0].contains("Step"));
		assert!(captured[1].contains("Warning"));
		assert!(captured[2].contains("Error"));
	}

	/// A listener that creates a progress of its own, on the event a new
	/// progress emits, used to deadlock on the factory's mutex.
	#[test]
	fn a_listener_may_create_a_progress() {
		use std::sync::atomic::{AtomicBool, Ordering};

		let runtime = TilesRuntime::new();
		let inner = runtime.clone();
		let nested = Arc::new(AtomicBool::new(false));
		let nested_clone = nested.clone();
		runtime.events().subscribe(move |event| {
			if matches!(event, crate::Event::Progress { .. }) && !nested_clone.swap(true, Ordering::SeqCst) {
				let _ = inner.create_progress("nested", 1);
			}
		});

		let (done, finished) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			let progress = runtime.create_progress("outer", 10);
			progress.inc(1);
			done.send(()).unwrap();
		});
		finished
			.recv_timeout(std::time::Duration::from_secs(10))
			.expect("creating a progress from a listener deadlocked");
		assert!(nested.load(Ordering::SeqCst), "the listener never ran");
	}

	#[test]
	fn test_progress_handle() {
		let runtime = TilesRuntime::new();
		let events = Arc::new(std::sync::Mutex::new(Vec::new()));
		let events_clone = events.clone();

		runtime.events().subscribe(move |event| {
			if matches!(event, Event::Progress { .. }) {
				events_clone.lock().unwrap().push(());
			}
		});

		let progress = runtime.create_progress("Test", 100);
		progress.set_position(50);
		progress.inc(25);
		progress.finish();

		let captured = events.lock().unwrap();
		// With throttling (10/sec), rapid updates are filtered out.
		// We expect at least: initial event + finish event = 2 events
		assert!(captured.len() >= 2);
	}

	#[test]
	fn test_runtime_clone() {
		let runtime = TilesRuntime::new();
		let runtime2 = runtime.clone();

		// Both should share the same event bus
		let events = Arc::new(std::sync::Mutex::new(Vec::new()));
		let events_clone = events.clone();

		runtime.events().subscribe(move |_event| {
			events_clone.lock().unwrap().push(());
		});

		runtime2.events().step("Test".to_string());

		let captured = events.lock().unwrap();
		assert_eq!(captured.len(), 1);
	}

	#[test]
	fn record_error_default_runtime_never_flags_had_errors() {
		let runtime = TilesRuntime::new();
		assert!(!runtime.had_errors());
		runtime.record_error("test source", &anyhow::anyhow!("boom"));
		assert_eq!(runtime.error_count(), 1);
		// abort_on_error is false → had_errors stays false
		assert!(!runtime.had_errors());
	}

	#[test]
	fn record_error_abort_mode_flags_had_errors() {
		let runtime = TilesRuntime::builder().abort_on_error(true).build();
		assert!(!runtime.had_errors());
		assert_eq!(runtime.error_count(), 0);

		runtime.record_error("test source", &anyhow::anyhow!("boom"));

		assert_eq!(runtime.error_count(), 1);
		assert!(runtime.had_errors());
	}

	#[test]
	fn record_error_emits_event_with_context_chain() {
		let runtime = TilesRuntime::builder().abort_on_error(true).build();
		let messages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let messages_clone = messages.clone();
		runtime.events().subscribe(move |event| {
			if let Event::Error { message } = event {
				messages_clone.lock().unwrap().push(message.clone());
			}
		});

		let err = anyhow::anyhow!("root cause").context("middle").context("outer");
		runtime.record_error("producer X", &err);

		let captured = messages.lock().unwrap();
		assert_eq!(captured.len(), 1);
		let msg = &captured[0];
		assert!(msg.contains("producer X"));
		// {:#} formatter walks the full chain
		assert!(msg.contains("outer"));
		assert!(msg.contains("middle"));
		assert!(msg.contains("root cause"));
	}

	#[test]
	fn writer_options_round_trip_through_builder_and_setter() {
		let runtime = TilesRuntime::builder()
			.writer_option("allow_unclustered", "true")
			.writer_option("temp_dir", "/tmp")
			.build();
		assert_eq!(runtime.writer_option("allow_unclustered").as_deref(), Some("true"));
		assert_eq!(runtime.writer_option("temp_dir").as_deref(), Some("/tmp"));
		assert_eq!(runtime.writer_option("missing"), None);
		assert_eq!(runtime.writer_options().len(), 2);

		// The CLI builds one runtime in main and fills these in per subcommand.
		runtime.set_writer_options(BTreeMap::from([("reorder".to_string(), "true".to_string())]));
		assert_eq!(runtime.writer_options().len(), 1);
		assert_eq!(runtime.writer_option("reorder").as_deref(), Some("true"));
		assert_eq!(runtime.writer_option("allow_unclustered"), None);
	}

	#[test]
	fn writer_option_bool_accepts_the_usual_spellings() {
		for value in ["true", "TRUE", " true ", "1", "yes"] {
			let runtime = TilesRuntime::builder().writer_option("k", value).build();
			assert_eq!(runtime.writer_option_bool("k").unwrap(), Some(true), "value {value:?}");
		}
		for value in ["false", "False", "0", "no"] {
			let runtime = TilesRuntime::builder().writer_option("k", value).build();
			assert_eq!(runtime.writer_option_bool("k").unwrap(), Some(false), "value {value:?}");
		}
	}

	#[test]
	fn writer_option_bool_rejects_anything_else() {
		// A value that quietly becomes `false` is the silent no-op this whole
		// mechanism exists to prevent.
		let runtime = TilesRuntime::builder().writer_option("k", "maybe").build();
		let err = runtime.writer_option_bool("k").unwrap_err().to_string();
		assert!(err.contains("expects true or false"), "unexpected: {err}");
		assert!(err.contains("maybe"), "the message should quote the value: {err}");

		assert_eq!(TilesRuntime::new().writer_option_bool("k").unwrap(), None);
	}

	#[test]
	fn writer_options_are_shared_between_clones() {
		let runtime = TilesRuntime::new();
		let clone = runtime.clone();
		runtime.set_writer_options(BTreeMap::from([("a".to_string(), "1".to_string())]));
		assert_eq!(clone.writer_option("a").as_deref(), Some("1"));
	}

	#[test]
	fn set_abort_on_error_flips_flag_post_construction() {
		let runtime = TilesRuntime::new(); // builder default: abort_on_error = false
		runtime.record_error("src", &anyhow::anyhow!("a"));
		assert!(!runtime.had_errors(), "without abort_on_error the flag stays off");

		runtime.set_abort_on_error(true);
		// The same recorded error now flips had_errors().
		assert!(runtime.had_errors());

		runtime.set_abort_on_error(false);
		assert!(!runtime.had_errors());
	}

	#[test]
	fn record_error_counter_shared_across_clones() {
		let runtime = TilesRuntime::builder().abort_on_error(true).build();
		let clone = runtime.clone();

		runtime.record_error("src", &anyhow::anyhow!("a"));
		clone.record_error("src", &anyhow::anyhow!("b"));

		// Both views see the combined count.
		assert_eq!(runtime.error_count(), 2);
		assert_eq!(clone.error_count(), 2);
		assert!(runtime.had_errors());
		assert!(clone.had_errors());
	}
}
