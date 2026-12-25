//! Writes a `.versatiles` container in several runs.
//!
//! A conversion can take days, and be stopped by a server that is down, a full
//! disk or a lack of memory. [`write_resumable`] saves its progress about every
//! minute, and the same call continues from there.
//!
//! The container is written block by block. Inside a block the tiles can be in
//! any order in the file, so progress can be saved at any tile: what is written
//! is listed in a journal, and the rest of the block is requested later. A source
//! that is built to be read depth-first works differently, see [`depth_first`].
//!
//! A tile that cannot be read stops the run. It is never left out, and never
//! counted as done.

mod depth_first;
mod job;
mod journal;
mod work_dir;

use std::{
	any::Any,
	collections::HashSet,
	fmt::{Display, Write},
	panic::AssertUnwindSafe,
	path::Path,
	sync::{Arc, Mutex, PoisonError},
	time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures::{FutureExt, SinkExt, StreamExt, channel::mpsc, stream, stream::BoxStream};
use journal::{Fingerprint, Journal, PartialBlock};
use versatiles_core::{
	Blob, GeoBBox, TileBBox, TileCompression, TileCoord, TileStream,
	compression::compress,
	io::{DataWriterFile, DataWriterTrait},
};
use versatiles_derive::context;
use work_dir::WorkDir;
pub use work_dir::ensure_no_unfinished_run;

use self::job::Job;
use super::{
	types::{BlockBuilder, BlockIndex, FileHeader},
	writer::{BlockMessage, tile_buffer_size},
};
use crate::{
	ProgressHandle, ReadPlan, ReadProgress, SourceInputs, TileSource, TilesRuntime, Traversal, TraversalOrder,
	TraversalTranslationStep, runtime::Event, translate_traversals,
};

/// How much work a crash can cost.
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// The size of the boxes in which the rest of a block is requested.
const REST_SIZE: u32 = 16;

/// How often a running conversion looks for tiles that could not be read.
const ERROR_INTERVAL: Duration = Duration::from_millis(250);

/// Writes `reader` to the `.versatiles` file `destination`, or continues to.
///
/// `inputs` are the files `reader` was opened from, and `options` describes
/// everything else that decides what is written; both are compared with those of
/// the run being continued.
///
/// # Errors
/// Returns an error if a tile cannot be read, if the output cannot be written,
/// or if the saved run is one that writes something else. What was saved stays.
#[context("writing {destination:?} with saved progress")]
pub async fn write_resumable(
	reader: &dyn TileSource,
	destination: &Path,
	options: &str,
	inputs: &SourceInputs,
	runtime: TilesRuntime,
) -> Result<()> {
	write_saving_every(SAVE_INTERVAL, reader, destination, options, inputs, runtime).await
}

async fn write_saving_every(
	interval: Duration,
	reader: &dyn TileSource,
	destination: &Path,
	options: &str,
	inputs: &SourceInputs,
	runtime: TilesRuntime,
) -> Result<()> {
	let destination = std::path::absolute(destination)?;
	// Now, not after days of work.
	ensure!(!destination.is_dir(), "{destination:?} is a directory");
	let work = Work::of(reader).await?;

	let mut job = Job {
		version: env!("CARGO_PKG_VERSION").to_string(),
		pipelines: inputs.pipelines().iter().map(hash).collect(),
		options: options.to_string(),
		plan: work.fingerprint(),
		sources: inputs.versions(),
		changes: Vec::new(),
	};

	let dir = WorkDir::open(&destination)?;
	let mut journal = Journal::new();
	let mut writer = if let Some((saved_job, saved_journal)) = dir.load()? {
		let how_to_restart = || {
			let path = dir.path();
			format!("cannot continue the conversion saved in {path:?}. Delete that directory to start over")
		};
		let saved_job = Job::from_json(&saved_job).with_context(how_to_restart)?;
		journal = Journal::decode(&saved_journal).with_context(how_to_restart)?;
		if let Some(conflict) = saved_job.conflict(&job) {
			return Err(anyhow!(conflict).context(how_to_restart()));
		}
		ensure!(
			journal.steps <= work.len(),
			"the journal lists more steps than there are"
		);

		if journal.steps == work.len() && !dir.output().exists() && destination.exists() {
			// Stopped after the output was moved and before the directory was removed.
			dir.remove();
			runtime.events().step("The conversion was already finished".to_string());
			return Ok(());
		}

		job.changes.clone_from(&saved_job.changes);
		for change in saved_job.source_changes(&job) {
			warn(
				&runtime,
				format!("{change}. The tiles saved so far are kept and come from the old version"),
			);
			if !job.changes.contains(&change) {
				job.changes.push(change);
			}
		}
		runtime.events().step(format!(
			"Continuing a saved conversion: {} of {} steps are finished",
			journal.steps,
			work.len()
		));
		DataWriterFile::reopen(&dir.output(), journal.output_length).with_context(how_to_restart)?
	} else {
		let mut writer = DataWriterFile::from_path(&dir.output())?;
		// Holds the place. The real one can only be written at the end.
		writer.append(&header(reader).await?.to_blob()?).await?;
		writer
	};
	dir.save_job(&job.to_json())?;

	let result = match work {
		Work::Blocks { blocks, sizes } => {
			write_blocks(
				interval,
				reader,
				&blocks,
				sizes,
				&mut journal,
				&mut writer,
				&dir,
				&runtime,
			)
			.await
		}
		Work::DepthFirst(steps) => {
			depth_first::write_steps(interval, reader, steps, &mut journal, &mut writer, &dir, &runtime).await
		}
	};
	if let Err(error) = result {
		return Err(error.context(format!(
			"the conversion stopped. Its progress is saved in {:?}: run it again to continue",
			dir.path()
		)));
	}

	finish(reader, &journal.blocks, &mut writer).await?;
	// Windows cannot move an open file.
	drop(writer);
	dir.publish(&destination)?;

	if !job.changes.is_empty() {
		warn(
			&runtime,
			format!(
				"sources changed during this conversion, so the output mixes tiles of their old and new versions: {}",
				job.changes.join("; ")
			),
		);
	}
	Ok(())
}

/// What has to be done to write a source, in an order that is the same in every
/// run.
enum Work {
	/// Whole blocks of the container, and the sizes of the boxes to request: for a
	/// new block, and for the rest of one.
	Blocks { blocks: Vec<TileBBox>, sizes: (u32, u32) },
	/// The steps of a source that is built to be read depth-first: small boxes,
	/// of which the blocks are put together.
	DepthFirst(Vec<TraversalTranslationStep>),
}

impl Work {
	async fn of(reader: &dyn TileSource) -> Result<Self> {
		let metadata = reader.metadata();
		let pyramid = reader.tile_pyramid().await?;
		let write = Traversal::new_any_size(256, 256)?;
		let depth_first = metadata
			.preferred_traversal()
			.into_iter()
			.chain([metadata.traversal()])
			.find(|traversal| *traversal.order() == TraversalOrder::DepthFirst);
		if let Some(read) = depth_first {
			ensure!(
				depth_first::can_be_saved(reader).await?,
				"the progress of this pipeline cannot be saved: the overview in it (`raster_overview`, `dem_overview`) is \
				 inside a stack or below an operation that reads neighbouring tiles. Write the part with the overview to a \
				 file first, with saved progress, and use that file in the pipeline"
			);
			let steps = translate_traversals(&pyramid, read, &write)?;
			return Ok(Self::DepthFirst(depth_first::split_steps(steps)));
		}

		let (min, max) = (metadata.traversal().min_size()?, metadata.traversal().max_size()?);
		ensure!(
			min <= 256,
			"the source can only be read in blocks of {min}x{min} tiles or more"
		);
		Ok(Self::Blocks {
			blocks: write.traverse_pyramid(&pyramid)?,
			sizes: (max.min(256), REST_SIZE.clamp(min, max)),
		})
	}

	/// The number of steps.
	fn len(&self) -> usize {
		match self {
			Self::Blocks { blocks, .. } => blocks.len(),
			Self::DepthFirst(steps) => steps.len(),
		}
	}

	fn fingerprint(&self) -> String {
		match self {
			Self::Blocks { blocks, .. } => hash(format_args!("{blocks:?}")),
			Self::DepthFirst(steps) => hash(format_args!("{steps:?}")),
		}
	}
}

fn hash(value: impl Display) -> String {
	let mut fingerprint = Fingerprint::default();
	let _ = write!(fingerprint, "{value}");
	format!("{:016x}", fingerprint.0)
}

fn warn(runtime: &TilesRuntime, message: String) {
	log::warn!("{message}");
	runtime.events().warn(message);
}

async fn header(reader: &dyn TileSource) -> Result<FileHeader> {
	let metadata = reader.metadata();
	let pyramid = reader.tile_pyramid().await?;
	let tilejson = reader.tilejson();
	let zoom_min = tilejson.zoom_min().or(pyramid.level_min()).unwrap_or(0);
	let zoom_max = tilejson.zoom_max().or(pyramid.level_max()).unwrap_or(zoom_min);
	let bbox = tilejson.bounds.or(pyramid.geo_extent()).unwrap_or(GeoBBox::WORLD);
	FileHeader::new(
		*metadata.tile_format(),
		*metadata.tile_compression(),
		[zoom_min, zoom_max],
		&bbox,
	)
}

/// Writes what follows the blocks, and the header.
async fn finish(reader: &dyn TileSource, blocks: &BlockIndex, writer: &mut DataWriterFile) -> Result<()> {
	let mut header = header(reader).await?;
	let meta: Blob = reader.tilejson().into();
	header.meta_range = writer.append(&compress(meta, &header.compression)?).await?;
	header.blocks_range = writer.append(&blocks.to_brotli_blob()?).await?;
	writer.write_start(&header.to_blob()?).await?;
	writer.sync().await
}

/// Writes the blocks that are not finished yet, and keeps `journal` up to date.
#[expect(clippy::too_many_arguments, reason = "the state of one run, used once")]
async fn write_blocks(
	interval: Duration,
	reader: &dyn TileSource,
	blocks: &[TileBBox],
	(block_size, rest_size): (u32, u32),
	journal: &mut Journal,
	writer: &mut DataWriterFile,
	dir: &WorkDir,
	runtime: &TilesRuntime,
) -> Result<()> {
	let written: HashSet<TileCoord> = journal
		.partial
		.iter()
		.flat_map(|partial| partial.tiles.iter().map(|(coord, _)| *coord))
		.collect();
	let steps: Vec<Vec<TileBBox>> = blocks
		.iter()
		.skip(journal.steps)
		.enumerate()
		.map(|(index, block)| {
			if index == 0 && !written.is_empty() {
				block
					.iter_grid(rest_size)
					.filter_map(|rest| missing_part(&rest, &written))
					.collect()
			} else {
				block.iter_grid(block_size).collect()
			}
		})
		.collect();

	let read_progress = {
		let plan = ReadPlan::new(steps.iter().map(|step| step.iter().copied()));
		reader.prepare(&plan).await?;
		plan.progress()
	};
	let count = steps.iter().flatten().map(TileBBox::count_tiles).sum();
	let progress = runtime.create_progress("processing tiles", count);

	let (sender, receiver) = mpsc::channel(tile_buffer_size());
	let read = read_blocks(
		reader,
		steps,
		written,
		sender,
		read_progress,
		progress.clone(),
		runtime.clone(),
	);
	let save = save_blocks(interval, receiver, journal, writer, dir);
	run_both(read, save, runtime).await?;
	progress.finish();
	Ok(())
}

/// Runs `read` until it is done or a tile cannot be read, and then `save` until
/// it has saved everything it got.
///
/// `read` has to own the sender of the channel between the two.
async fn run_both(
	read: impl Future<Output = Result<()>>,
	save: impl Future<Output = Result<()>>,
	runtime: &TilesRuntime,
) -> Result<()> {
	let first_error = Arc::new(Mutex::new(None));
	let first_error_clone = Arc::clone(&first_error);
	runtime.events().subscribe(move |event| {
		if let Event::Error { message } = event {
			first_error_clone
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.get_or_insert_with(|| message.clone());
		}
	});

	// Some operations panic on a tile they cannot decode. That must not cost the
	// tiles that are not saved yet either.
	let mut read = Box::pin(
		AssertUnwindSafe(read)
			.catch_unwind()
			.map(|result| result.unwrap_or_else(|panic| Err(anyhow!(panic_message(panic.as_ref()))))),
	);
	let mut save = Box::pin(save);

	let result = tokio::select! {
		result = &mut read => result,
		result = &mut save => {
			result?;
			bail!("the writer stopped before the reader");
		}
		() = any_error(runtime) => Ok(()),
	};
	// Closes the channel, and the other side saves what it got.
	drop(read);
	save.await?;

	if runtime.error_count() > 0 {
		let message = first_error.lock().unwrap_or_else(PoisonError::into_inner).take();
		bail!(
			"a tile could not be read: {}",
			message.as_deref().unwrap_or("see the errors above")
		);
	}
	result
}

fn no_errors(runtime: &TilesRuntime) -> Result<()> {
	// Errors are recorded before their stream ends, so none is missed after it.
	ensure!(runtime.error_count() == 0, "a tile could not be read");
	Ok(())
}

/// The tiles in `boxes`, except for those already `written`, as they go into the
/// container.
///
/// The items own their error, so that a caller decides what it means.
fn encoded_tiles<'a>(
	reader: &'a dyn TileSource,
	boxes: Vec<TileBBox>,
	written: Arc<HashSet<TileCoord>>,
	runtime: &TilesRuntime,
) -> BoxStream<'a, (TileCoord, Result<Blob>)> {
	let compression: TileCompression = *reader.metadata().tile_compression();
	let runtime = runtime.clone();
	let streams = stream::iter(boxes).map(move |bbox| {
		let runtime = runtime.clone();
		async move {
			reader.tile_stream(bbox).await.unwrap_or_else(|error| {
				runtime.record_error(&format!("reading tiles in {bbox:?}"), &error);
				TileStream::empty()
			})
		}
	});
	TileStream::from_streams(streams)
		.filter_map(move |coord, tile| (!written.contains(&coord)).then_some(tile))
		.map_parallel_try(move |_, tile| tile.into_blob(&compression))
		.inner
}

/// The part of `bbox` around the tiles that are not `written`, if there are any.
/// Tiles are mostly written row by row, so this is often much less.
fn missing_part(bbox: &TileBBox, written: &HashSet<TileCoord>) -> Option<TileBBox> {
	let mut missing = bbox.iter_coords().filter(|coord| !written.contains(coord));
	let first = missing.next()?;
	let (mut min, mut max) = ((first.x, first.y), (first.x, first.y));
	for coord in missing {
		min = (min.0.min(coord.x), min.1.min(coord.y));
		max = (max.0.max(coord.x), max.1.max(coord.y));
	}
	Some(TileBBox::from_min_and_max(bbox.level(), min.0, min.1, max.0, max.1).unwrap_or(*bbox))
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
	panic
		.downcast_ref::<String>()
		.cloned()
		.or_else(|| panic.downcast_ref::<&str>().map(ToString::to_string))
		.unwrap_or_else(|| "reading a tile panicked".to_string())
}

/// Returns once a tile could not be read. The stream it is missing from can be
/// busy for hours with others.
async fn any_error(runtime: &TilesRuntime) {
	while runtime.error_count() == 0 {
		tokio::time::sleep(ERROR_INTERVAL).await;
	}
}

/// Sends the tiles of each step, except for those already `written`.
async fn read_blocks(
	reader: &dyn TileSource,
	steps: Vec<Vec<TileBBox>>,
	written: HashSet<TileCoord>,
	mut sender: mpsc::Sender<BlockMessage>,
	read_progress: ReadProgress,
	progress: ProgressHandle,
	runtime: TilesRuntime,
) -> Result<()> {
	let stopped = |_| anyhow!("the writer stopped");
	let written = Arc::new(written);
	let blocks_done = |steps: &[TileBBox]| steps.iter().map(TileBBox::count_tiles).sum::<u64>();
	let mut position: u64 = 0;

	for step in steps {
		position = position.saturating_add(blocks_done(&step));
		// Only a step whose tiles are all written has no boxes.
		let level = step.first().map(TileBBox::level);
		if let Some(level) = level {
			sender.send(BlockMessage::Start(level)).await.map_err(stopped)?;
			let mut tiles = encoded_tiles(reader, step, Arc::clone(&written), &runtime);
			while let Some((coord, blob)) = tiles.next().await {
				sender.send(BlockMessage::Tile(coord, blob?)).await.map_err(stopped)?;
				progress.inc(1);
			}
		} else {
			sender.send(BlockMessage::Rest).await.map_err(stopped)?;
		}
		no_errors(&runtime)?;
		sender.send(BlockMessage::End).await.map_err(stopped)?;
		read_progress.finish_step();
		progress.set_position(position);
	}
	Ok(())
}

/// Writes the blocks and saves the progress every `interval` and at the end.
async fn save_blocks(
	interval: Duration,
	mut receiver: mpsc::Receiver<BlockMessage>,
	journal: &mut Journal,
	writer: &mut DataWriterFile,
	dir: &WorkDir,
) -> Result<()> {
	let mut partial = journal.partial.take();
	let mut last_save = Instant::now();
	// Whether there is anything new to save. A slow source can take longer than
	// `interval` for a single tile.
	let mut changed = false;
	while let Some(message) = receiver.next().await {
		let level = match (message, &partial) {
			(BlockMessage::Start(level), _) => level,
			(BlockMessage::Rest, Some(partial)) => partial.tiles.first().context("an empty block was saved")?.0.level,
			_ => bail!("writer protocol error: expected block start"),
		};
		let mut builder = match partial.take() {
			Some(partial) => BlockBuilder::resume(level, writer, partial.offset, partial.tiles)?,
			None => BlockBuilder::new(level, writer).await?,
		};
		loop {
			// Checked here as well: with a tile always waiting, the timeout never
			// comes.
			if changed && last_save.elapsed() >= interval {
				save(journal, &mut builder, dir).await?;
				last_save = Instant::now();
				changed = false;
			}
			let message = if changed {
				let wait = interval.saturating_sub(last_save.elapsed());
				match tokio::time::timeout(wait, receiver.next()).await {
					Ok(message) => message,
					Err(_) => continue,
				}
			} else {
				receiver.next().await
			};
			match message {
				Some(BlockMessage::Tile(coord, blob)) => {
					builder.write_tile(coord, blob).await?;
					changed = true;
				}
				Some(BlockMessage::End) => break,
				Some(_) => bail!("writer protocol error: nested block start"),
				None => return save(journal, &mut builder, dir).await,
			}
		}
		if let Some(block) = builder.finalize().await? {
			journal.blocks.insert_block(block);
		}
		journal.steps = journal.steps.saturating_add(1);
		changed = true;
	}
	// Stopped before the block it was to continue: that is still the last save.
	if partial.is_some() {
		journal.partial = partial;
		return Ok(());
	}
	if journal.steps == 0 {
		return Ok(());
	}
	writer.sync().await?;
	journal.output_length = writer.position().await?;
	dir.save_journal(&journal.encode()?)
}

/// Saves the finished blocks and what is written of the current one.
///
/// The order matters: the journal may only list what is on disk.
async fn save(journal: &mut Journal, block: &mut BlockBuilder<'_>, dir: &WorkDir) -> Result<()> {
	block.writer().sync().await?;
	let output_length = block.writer().position().await?;
	let (offset, tiles) = block.state();
	if journal.steps == 0 && tiles.is_empty() {
		return Ok(());
	}
	journal.output_length = output_length;
	journal.partial = (!tiles.is_empty()).then(|| PartialBlock {
		offset,
		tiles: tiles.to_vec(),
	});
	let bytes = journal.encode();
	journal.partial = None;
	dir.save_journal(&bytes?)
}

impl Journal {
	fn new() -> Self {
		Self {
			steps: 0,
			output_length: 0,
			blocks: BlockIndex::new_empty(),
			partial: None,
			files: Vec::new(),
		}
	}
}

#[cfg(test)]
mod tests;
