//! Writes a source that has to be read depth-first, such as an overview.
//!
//! Such a source delivers small boxes of all zoom levels in turn, so many blocks
//! of the container are unfinished at the same time. Their tiles wait in one
//! file each until the block is complete. The source keeps blocks of its own to
//! build the next zoom levels from, and those are saved as well.
//!
//! What the source keeps is only known between two steps, so progress can be
//! saved only there. A step therefore has at most [`STEP_BOXES`] boxes.

use std::{
	collections::BTreeMap,
	fs::File,
	io::{BufReader, BufWriter, Write},
	sync::Arc,
	time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures::{SinkExt, StreamExt, channel::mpsc};
use versatiles_core::{
	Blob, TileBBox, TileCoord,
	io::{DataWriterFile, DataWriterTrait},
};

use super::{
	encoded_tiles,
	journal::Journal,
	no_errors, run_both,
	work_dir::{BUFFER, OVERVIEW, WorkDir},
};
use crate::{
	KeptBlock, KeptBlocks, ProgressHandle, ReadPlan, ReadProgress, TileSource, TilesRuntime, TraversalTranslationStep,
	cache::CacheValue,
	container::versatiles::{types::BlockBuilder, writer::tile_buffer_size},
};

/// The blocks each operation keeps, see [`KeptBlocks::current`].
type Kept = Vec<Vec<(TileCoord, KeptBlock)>>;

enum Message {
	/// A tile of the unfinished block with this index.
	Buffer(usize, TileCoord, Blob),
	/// The block with this index is complete.
	Finish(usize, u8),
	/// A block follows that needs no buffer, on this level: its tiles and an end.
	Start(u8),
	Tile(TileCoord, Blob),
	End,
	/// A step is finished, and this is what the source needs for the next ones.
	Step(Kept),
}

/// How many boxes a step reads at most. An overview reads four of 16×16 tiles
/// before it builds a box of the next level from them.
const STEP_BOXES: usize = 4;

/// Splits long steps. Without lower levels in between, a step could otherwise be
/// a whole block of 65536 tiles.
pub fn split_steps(steps: Vec<TraversalTranslationStep>) -> Vec<TraversalTranslationStep> {
	use TraversalTranslationStep::{Pop, Push, Stream};

	let mut next_index = steps
		.iter()
		.map(|step| match step {
			Push(_, index) | Pop(index, _) => index.saturating_add(1),
			Stream(_, _) => 0,
		})
		.max()
		.unwrap_or(0);
	let push = |boxes: &[TileBBox], index| Push(boxes.to_vec(), index);

	let mut result = Vec::with_capacity(steps.len());
	for step in steps {
		match step {
			Push(boxes, index) => result.extend(boxes.chunks(STEP_BOXES).map(|boxes| push(boxes, index))),
			Stream(boxes, bbox) if boxes.len() > STEP_BOXES => {
				result.extend(boxes.chunks(STEP_BOXES).map(|boxes| push(boxes, next_index)));
				result.push(Pop(next_index, bbox));
				next_index = next_index.saturating_add(1);
			}
			step => result.push(step),
		}
	}
	result
}

/// Whether the source registers the blocks it keeps, so that they can be saved.
///
/// An overview does not get to know the plan if the operation above it does not
/// pass it on, as a stack does.
pub async fn can_be_saved(reader: &dyn TileSource) -> Result<bool> {
	let kept_blocks = Arc::new(KeptBlocks::default());
	let plan = ReadPlan::new(Vec::<Vec<TileBBox>>::new()).with_kept_blocks(Arc::clone(&kept_blocks));
	reader.prepare(&plan).await?;
	Ok(!kept_blocks.is_unused())
}

/// Carries out the steps that are not finished yet, and keeps `journal` up to
/// date.
pub async fn write_steps(
	interval: Duration,
	reader: &dyn TileSource,
	steps: Vec<TraversalTranslationStep>,
	journal: &mut Journal,
	writer: &mut DataWriterFile,
	dir: &WorkDir,
	runtime: &TilesRuntime,
) -> Result<()> {
	let steps: Vec<_> = steps.into_iter().skip(journal.steps).collect();
	let reads = || steps.iter().filter_map(boxes_read);
	let kept_blocks = Arc::new(KeptBlocks::new(load_kept_blocks(journal, dir)?));
	let read_progress = {
		let plan = ReadPlan::new(reads().map(|boxes| boxes.iter().copied())).with_kept_blocks(Arc::clone(&kept_blocks));
		reader.prepare(&plan).await?;
		plan.progress()
	};
	let count = reads().flatten().map(TileBBox::count_tiles).sum();
	let progress = runtime.create_progress("processing tiles", count);

	let (sender, receiver) = mpsc::channel(tile_buffer_size());
	let read = read_steps(
		reader,
		steps,
		sender,
		&kept_blocks,
		read_progress,
		progress.clone(),
		runtime.clone(),
	);
	let save = save_steps(interval, receiver, journal, writer, dir);
	run_both(read, save, runtime).await?;
	progress.finish();
	Ok(())
}

/// What a step reads. `None` if it only finishes a block.
fn boxes_read(step: &TraversalTranslationStep) -> Option<&Vec<TileBBox>> {
	match step {
		TraversalTranslationStep::Push(boxes, _) | TraversalTranslationStep::Stream(boxes, _) => Some(boxes),
		TraversalTranslationStep::Pop(_, _) => None,
	}
}

async fn read_steps(
	reader: &dyn TileSource,
	steps: Vec<TraversalTranslationStep>,
	mut sender: mpsc::Sender<Message>,
	kept_blocks: &KeptBlocks,
	read_progress: ReadProgress,
	progress: ProgressHandle,
	runtime: TilesRuntime,
) -> Result<()> {
	use TraversalTranslationStep::{Pop, Push, Stream};

	let stopped = |_| anyhow!("the writer stopped");
	let mut position: u64 = 0;
	for step in steps {
		let count = boxes_read(&step).map(|boxes| boxes.iter().map(TileBBox::count_tiles).sum::<u64>());
		match step {
			Push(boxes, index) => {
				let mut tiles = encoded_tiles(reader, boxes, Arc::default(), &runtime);
				while let Some((coord, blob)) = tiles.next().await {
					let message = Message::Buffer(index, coord, blob?);
					sender.send(message).await.map_err(stopped)?;
					progress.inc(1);
				}
			}
			Stream(boxes, bbox) => {
				sender.send(Message::Start(bbox.level())).await.map_err(stopped)?;
				let mut tiles = encoded_tiles(reader, boxes, Arc::default(), &runtime);
				while let Some((coord, blob)) = tiles.next().await {
					sender.send(Message::Tile(coord, blob?)).await.map_err(stopped)?;
					progress.inc(1);
				}
				sender.send(Message::End).await.map_err(stopped)?;
			}
			Pop(index, bbox) => {
				let message = Message::Finish(index, bbox.level());
				sender.send(message).await.map_err(stopped)?;
			}
		}
		no_errors(&runtime)?;
		if let Some(count) = count {
			read_progress.finish_step();
			position = position.saturating_add(count);
			progress.set_position(position);
		}
		sender
			.send(Message::Step(kept_blocks.current()))
			.await
			.map_err(stopped)?;
	}
	Ok(())
}

/// The file with the tiles of an unfinished block.
struct Buffer {
	writer: DataWriterFile,
	/// Its length after the last finished step.
	length: u64,
	/// Whether there is something in it that was never synced.
	changed: bool,
}

fn buffer_name(index: usize) -> String {
	format!("{BUFFER}/{index}")
}

/// Everything besides the output that is needed to continue.
struct Files {
	buffers: BTreeMap<usize, Buffer>,
	/// The buffer whose tiles were copied to the output in the current step. It
	/// is needed until that step is finished.
	copied: Option<(usize, Buffer)>,
	/// The files of the blocks that the source keeps, with their sizes.
	kept: BTreeMap<String, u64>,
}

async fn save_steps(
	interval: Duration,
	mut receiver: mpsc::Receiver<Message>,
	journal: &mut Journal,
	writer: &mut DataWriterFile,
	dir: &WorkDir,
) -> Result<()> {
	let mut files = Files::open(journal, dir)?;
	let mut last_save = Instant::now();
	// What is finished in the current step, and not to be saved before it is.
	let mut block = None;
	// Set as long as there is a finished step that is not saved.
	let mut unsaved: Option<Kept> = None;

	while let Some(message) = receiver.next().await {
		match message {
			Message::Buffer(index, coord, blob) => files.append(index, coord, blob, dir).await?,
			Message::Finish(index, level) => {
				if let Some(mut buffer) = files.buffers.remove(&index) {
					buffer.writer.finalize().await?;
					let mut builder = BlockBuilder::new(level, writer).await?;
					let length = buffer.writer.position().await?;
					let path = dir.path().join(buffer_name(index));
					let mut reader = BufReader::new(File::open(&path).with_context(|| format!("opening {path:?}"))?);
					let mut position: u64 = 0;
					while position < length {
						let (coord, blob) =
							<(TileCoord, Blob)>::read_from_cache(&mut reader).with_context(|| format!("reading {path:?}"))?;
						position = position.saturating_add(record_length(&blob));
						builder.write_tile(coord, blob).await?;
					}
					block = builder.finalize().await?;
					files.copied = Some((index, buffer));
				}
			}
			Message::Start(level) => {
				let mut builder = BlockBuilder::new(level, writer).await?;
				loop {
					match receiver.next().await {
						Some(Message::Tile(coord, blob)) => builder.write_tile(coord, blob).await?,
						Some(Message::End) => break,
						Some(_) => bail!("writer protocol error: expected a tile"),
						None => return files.save_if_any(unsaved, journal, writer, dir).await,
					}
				}
				block = builder.finalize().await?;
			}
			Message::Step(kept) => {
				if let Some(block) = block.take() {
					journal.blocks.insert_block(block);
				}
				journal.steps = journal.steps.saturating_add(1);
				journal.output_length = writer.position().await?;
				files.finish_step().await?;
				unsaved = Some(kept);
				if last_save.elapsed() >= interval {
					files.save_if_any(unsaved.take(), journal, writer, dir).await?;
					last_save = Instant::now();
				}
			}
			Message::Tile(..) | Message::End => bail!("writer protocol error: a tile without a block"),
		}
	}
	files.save_if_any(unsaved, journal, writer, dir).await
}

/// How many bytes a tile takes in a buffer: its coordinates, its length and
/// itself.
fn record_length(blob: &Blob) -> u64 {
	blob.len().saturating_add(17)
}

impl Files {
	/// Opens the files the journal lists, and deletes all others.
	fn open(journal: &Journal, dir: &WorkDir) -> Result<Self> {
		let mut buffers = BTreeMap::new();
		let mut kept = BTreeMap::new();
		for (name, length) in &journal.files {
			if let Some(index) = name.strip_prefix(BUFFER).and_then(|name| name.strip_prefix('/')) {
				let buffer = Buffer {
					writer: DataWriterFile::reopen(&dir.path().join(name), *length)?,
					length: *length,
					changed: false,
				};
				buffers.insert(index.parse()?, buffer);
			} else {
				kept.insert(name.clone(), *length);
			}
		}
		dir.delete_unlisted(&journal.files)?;
		Ok(Self {
			buffers,
			copied: None,
			kept,
		})
	}

	async fn append(&mut self, index: usize, coord: TileCoord, blob: Blob, dir: &WorkDir) -> Result<()> {
		let buffer = match self.buffers.entry(index) {
			std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
			std::collections::btree_map::Entry::Vacant(entry) => entry.insert(Buffer {
				writer: DataWriterFile::from_path(&dir.create_parent(&buffer_name(index))?)?,
				length: 0,
				changed: false,
			}),
		};
		let mut record = Vec::with_capacity(usize::try_from(record_length(&blob))?);
		(coord, blob).write_to_cache(&mut record)?;
		buffer.writer.append(&Blob::from(record)).await?;
		buffer.changed = true;
		Ok(())
	}

	async fn finish_step(&mut self) -> Result<()> {
		self.copied = None;
		for buffer in self.buffers.values_mut() {
			buffer.length = buffer.writer.position().await?;
		}
		Ok(())
	}

	/// Saves the state after the last finished step, with the blocks the source
	/// `kept` then. Without them, that step is saved already.
	///
	/// The order matters: the journal may only list what is on disk, and a file
	/// may only be deleted once no journal lists it.
	async fn save_if_any(
		&mut self,
		kept: Option<Kept>,
		journal: &mut Journal,
		writer: &mut DataWriterFile,
		dir: &WorkDir,
	) -> Result<()> {
		let Some(kept) = kept else { return Ok(()) };

		let mut kept_files = BTreeMap::new();
		for (operation, blocks) in kept.iter().enumerate() {
			for (key, block) in blocks {
				let name = format!("{OVERVIEW}/{operation}/{}-{}-{}", key.level, key.x, key.y);
				// A block never changes, so one that is there can stay.
				let size = match self.kept.get(&name) {
					Some(size) => *size,
					None => write_block(block, &name, dir)?,
				};
				kept_files.insert(name, size);
			}
		}
		self.kept = kept_files;

		let buffers = self.buffers.iter_mut();
		let copied = self.copied.iter_mut().map(|(index, buffer)| (&*index, buffer));
		journal.files.clear();
		for (index, buffer) in buffers.chain(copied) {
			if buffer.length == 0 {
				continue;
			}
			if std::mem::take(&mut buffer.changed) {
				buffer.writer.sync().await?;
			}
			journal.files.push((buffer_name(*index), buffer.length));
		}
		journal
			.files
			.extend(self.kept.iter().map(|(name, size)| (name.clone(), *size)));

		writer.sync().await?;
		dir.sync_dirs()?;
		dir.save_journal(&journal.encode()?)?;
		dir.delete_unlisted(&journal.files)
	}
}

fn write_block(block: &KeptBlock, name: &str, dir: &WorkDir) -> Result<u64> {
	let path = dir.create_parent(name)?;
	let write = || -> Result<u64> {
		let mut file = BufWriter::new(File::create(&path)?);
		block.write_to_cache(&mut file)?;
		file.flush()?;
		file.get_ref().sync_data()?;
		Ok(file.get_ref().metadata()?.len())
	};
	write().with_context(|| format!("writing {path:?}"))
}

/// Reads the blocks the source kept when the journal was written.
fn load_kept_blocks(journal: &Journal, dir: &WorkDir) -> Result<Kept> {
	let mut kept: Kept = Vec::new();
	for (name, size) in &journal.files {
		let Some(rest) = name.strip_prefix(OVERVIEW).and_then(|name| name.strip_prefix('/')) else {
			continue;
		};
		let load = || -> Result<(usize, TileCoord, KeptBlock)> {
			let (operation, key) = rest.split_once('/').context("unexpected name")?;
			let key: Vec<u32> = key.split('-').map(str::parse).collect::<Result<_, _>>()?;
			let [level, x, y] = key[..] else {
				bail!("unexpected name")
			};
			let file = File::open(dir.path().join(name))?;
			let found = file.metadata()?.len();
			ensure!(found == *size, "it has {found} bytes instead of {size}");
			let block = Vec::read_from_cache(&mut BufReader::new(file))?;
			Ok((
				operation.parse()?,
				TileCoord::new(u8::try_from(level)?, x, y)?,
				Arc::new(block),
			))
		};
		let (operation, key, block) = load().with_context(|| format!("reading {name:?} in {:?}", dir.path()))?;
		if kept.len() <= operation {
			kept.resize_with(operation.saturating_add(1), Vec::new);
		}
		kept[operation].push((key, block));
	}
	Ok(kept)
}
