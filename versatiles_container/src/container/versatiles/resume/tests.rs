use std::{
	collections::{HashMap, HashSet},
	path::PathBuf,
	process::Stdio,
	sync::atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use tempfile::TempDir;
use versatiles_core::{TileFormat, TileJSON, TilePyramid};

use super::*;
use crate::{SourceType, Tile, TileSourceMetadata, TileSourceTraverseExt, VersaTilesReader, VersaTilesWriter};

/// Tiles that tell their coordinates, with gaps, and some that cannot be read.
#[derive(Debug)]
struct TestSource {
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	runtime: TilesRuntime,
	broken: HashSet<TileCoord>,
	/// A tile that makes the source panic.
	panics: Option<TileCoord>,
	/// Whether every tenth tile takes a millisecond.
	slow: bool,
	/// Whether it registers a block to keep, as an overview does.
	keeps_blocks: bool,
	/// The number of tiles requested.
	requested: AtomicU64,
}

fn runtime() -> TilesRuntime {
	TilesRuntime::builder()
		.silent_progress(true)
		.abort_on_error(true)
		.build()
}

/// Four blocks on level 9, of which none is full, and one on each level above.
fn source(runtime: &TilesRuntime) -> Result<TestSource> {
	let mut pyramid = TilePyramid::new_empty();
	for level in 0..=4 {
		pyramid.insert_bbox(&TileBBox::new_full(level)?)?;
	}
	pyramid.insert_bbox(&TileBBox::from_min_and_max(9, 220, 230, 290, 285)?)?;
	let metadata = TileSourceMetadata::new(
		TileFormat::BIN,
		TileCompression::Uncompressed,
		Traversal::ANY,
		Some(pyramid),
	);
	let mut tilejson = TileJSON::default();
	metadata.update_tilejson(&mut tilejson);
	Ok(TestSource {
		metadata,
		tilejson,
		runtime: runtime.clone(),
		broken: HashSet::new(),
		panics: None,
		slow: false,
		keeps_blocks: false,
		requested: AtomicU64::new(0),
	})
}

/// `source`, to be read like an overview.
fn depth_first(mut source: TestSource) -> Result<TestSource> {
	let traversal = Traversal::new(TraversalOrder::DepthFirst, 16, 16)?;
	source.metadata.set_preferred_traversal(traversal);
	source.keeps_blocks = true;
	Ok(source)
}

/// `None` for a gap. Some tiles are short, so that equal ones share their bytes.
fn content(coord: &TileCoord) -> Option<String> {
	match (coord.x + coord.y) % 7 {
		0 => None,
		1 => Some("water".to_string()),
		n => Some(format!("{coord:?}").repeat(usize::try_from(n * 20).unwrap())),
	}
}

#[async_trait]
impl TileSource for TestSource {
	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_container("test", "test")
	}

	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	async fn prepare(&self, plan: &ReadPlan) -> Result<()> {
		if let Some(kept_blocks) = plan.kept_blocks().filter(|_| self.keeps_blocks) {
			let block = Arc::new(vec![
				(TileCoord::new(9, 0, 0)?, Some(Blob::from("kept"))),
				(TileCoord::new(9, 1, 0)?, None),
			]);
			let kept = vec![(TileCoord::new(9, 0, 0)?, block)];
			let expected = kept.clone();
			let saved = kept_blocks.register(move || kept.clone());
			assert!(saved.is_empty() || saved == expected);
		}
		Ok(())
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		self.requested.fetch_add(bbox.count_tiles(), Ordering::Relaxed);
		let panics = self.panics;
		let (broken, runtime, slow) = (self.broken.clone(), self.runtime.clone(), self.slow);
		let tiles = stream::iter(bbox.into_iter_coords())
			.then(move |coord| async move {
				if slow && coord.x.is_multiple_of(10) {
					tokio::time::sleep(Duration::from_millis(1)).await;
				}
				coord
			})
			.filter_map(move |coord| {
				assert!(panics != Some(coord), "cannot decode {coord:?}");
				let tile = if broken.contains(&coord) {
					runtime.record_error(&format!("test tile {coord:?}"), &anyhow!("the server is down"));
					None
				} else {
					content(&coord).map(|text| {
						let blob = Blob::from(text.as_str());
						(
							coord,
							Tile::from_blob(blob, TileCompression::Uncompressed, TileFormat::BIN),
						)
					})
				};
				futures::future::ready(tile)
			});
		Ok(TileStream::from_stream(tiles.boxed()))
	}
}

/// How often a run is stopped before it may finish. A stop can come right after a
/// save with a single new tile, so waiting for the end would take thousands.
const STOPS: u64 = 12;

struct Setup {
	dir: TempDir,
	input: PathBuf,
}

impl Setup {
	fn new() -> Result<Self> {
		let dir = TempDir::new()?;
		let input = dir.path().join("input.mbtiles");
		std::fs::write(&input, "first version")?;
		Ok(Self { dir, input })
	}

	fn output(&self) -> PathBuf {
		self.dir.path().join("out.versatiles")
	}

	fn work_dir(&self) -> PathBuf {
		self.dir.path().join(".out.versatiles.resume")
	}

	fn inputs(&self) -> SourceInputs {
		let inputs = SourceInputs::default();
		inputs.note_path(&self.input);
		inputs
	}

	/// Runs with the normal interval, so it saves only when it stops: the tests
	/// run at the same time, and would wait for each other's disk flushes.
	async fn run(&self, source: &TestSource) -> Result<()> {
		self.run_with(source, SAVE_INTERVAL, "format bin").await
	}

	async fn run_with(&self, source: &TestSource, interval: Duration, options: &str) -> Result<()> {
		let runtime = source.runtime.clone();
		write_saving_every(interval, source, &self.output(), options, &self.inputs(), runtime).await
	}

	/// Returns some time after the progress was saved the next time. Not after a
	/// fixed time: on a busy disk, none might ever be saved.
	async fn after_a_save(&self, delay: u64) {
		let journal = self.work_dir().join("journal");
		let version = || {
			std::fs::metadata(&journal)
				.and_then(|metadata| metadata.modified())
				.ok()
		};
		let before = version();
		while version() == before {
			tokio::time::sleep(Duration::from_millis(1)).await;
		}
		tokio::time::sleep(Duration::from_millis(delay)).await;
	}

	/// Stops with an error at the given tile, so that something is saved.
	async fn stop_at(&self, x: u32, y: u32) -> Result<String> {
		let mut source = source(&runtime())?;
		source.broken.insert(TileCoord::new(9, x, y)?);
		let error = self.run(&source).await.expect_err("the tile is broken");
		assert!(!self.output().exists());
		Ok(format!("{error:#}"))
	}

	async fn assert_complete(&self) -> Result<()> {
		assert!(!self.work_dir().exists(), "the work directory should be gone");
		assert_eq!(tiles(&self.output()).await?, expected()?);
		Ok(())
	}
}

async fn tiles(path: &Path) -> Result<HashMap<TileCoord, String>> {
	let runtime = runtime();
	let reader = VersaTilesReader::open(path, runtime.clone()).await?;
	let found = Arc::new(Mutex::new(HashMap::new()));
	let found_clone = Arc::clone(&found);
	reader
		.traverse_all_tiles(
			&Traversal::ANY,
			move |_, stream| {
				let found = Arc::clone(&found_clone);
				Box::pin(async move {
					for (coord, tile) in stream.to_vec().await {
						let text = tile.into_blob(&TileCompression::Uncompressed)?.into_string();
						assert!(found.lock().unwrap().insert(coord, text).is_none());
					}
					Ok(())
				})
			},
			runtime.clone(),
		)
		.await?;
	assert_eq!(runtime.error_count(), 0);
	let found = found.lock().unwrap().clone();
	Ok(found)
}

fn expected() -> Result<HashMap<TileCoord, String>> {
	let source = source(&runtime())?;
	let pyramid = source.metadata.tile_pyramid().context("the test source has one")?;
	Ok(Traversal::ANY
		.traverse_pyramid(&pyramid)?
		.iter()
		.flat_map(TileBBox::iter_coords)
		.filter_map(|coord| Some((coord, content(&coord)?)))
		.collect())
}

#[tokio::test]
async fn one_run_writes_the_same_as_the_normal_writer() -> Result<()> {
	let setup = Setup::new()?;
	setup.run(&source(&runtime())?).await?;
	setup.assert_complete().await?;

	let normal = setup.dir.path().join("normal.versatiles");
	let source = source(&runtime())?;
	<VersaTilesWriter as crate::TilesWriter>::write_to_path(&source, &normal, runtime()).await?;
	assert_eq!(tiles(&normal).await?, tiles(&setup.output()).await?);

	let (a, b) = (
		VersaTilesReader::open(&normal, runtime()).await?,
		VersaTilesReader::open(&setup.output(), runtime()).await?,
	);
	assert_eq!(a.tilejson().stringify(), b.tilejson().stringify());
	Ok(())
}

/// Dropping the run leaves the files as a killed process does, except for what
/// was not saved anyway.
#[rstest::rstest]
#[case::whole_blocks(false, STOPS)]
// It saves only between its 17 steps.
#[case::depth_first(true, 5)]
#[tokio::test]
async fn a_run_stopped_again_and_again_gives_the_same_tiles(
	#[case] is_depth_first: bool,
	#[case] max_stops: u64,
) -> Result<()> {
	let setup = Setup::new()?;
	let mut stops = 0;
	loop {
		let mut source = source(&runtime())?;
		if is_depth_first {
			source = depth_first(source)?;
		}
		source.slow = true;
		tokio::select! {
			result = setup.run_with(&source, Duration::from_millis(20), "") => {
				result?;
				break;
			}
			// Times without a pattern.
			() = setup.after_a_save(stops * 37 % 50), if stops < max_stops => stops += 1,
		}
		assert!(!setup.output().exists());
	}
	assert_eq!(stops, max_stops, "finished too early");
	setup.assert_complete().await
}

/// The process of [`a_killed_process_is_continued`]. Does nothing otherwise.
#[tokio::test]
async fn child_process() -> Result<()> {
	let Some(dir) = std::env::var_os("RESUME_TEST_DIR") else {
		return Ok(());
	};
	let output = PathBuf::from(dir).join("out.versatiles");
	let mut source = source(&runtime())?;
	if std::env::var_os("RESUME_TEST_DEPTH_FIRST").is_some() {
		source = depth_first(source)?;
	}
	source.slow = true;
	let (inputs, runtime) = (SourceInputs::default(), source.runtime.clone());
	write_saving_every(Duration::from_millis(20), &source, &output, "", &inputs, runtime).await
}

#[rstest::rstest]
#[case::whole_blocks(false, STOPS)]
// It saves only between its 17 steps.
#[case::depth_first(true, 5)]
#[tokio::test]
async fn a_killed_process_is_continued(#[case] is_depth_first: bool, #[case] max_kills: u64) -> Result<()> {
	let setup = Setup::new()?;
	let mut kills = 0;
	loop {
		let mut command = tokio::process::Command::new(std::env::current_exe()?);
		if is_depth_first {
			command.env("RESUME_TEST_DEPTH_FIRST", "1");
		}
		let mut child = command
			.args(["--exact", "container::versatiles::resume::tests::child_process"])
			.env("RESUME_TEST_DIR", setup.dir.path())
			.stdout(Stdio::null())
			.kill_on_drop(true)
			.spawn()?;
		tokio::select! {
			status = child.wait() => {
				assert!(status?.success());
				break;
			}
			() = setup.after_a_save(kills * 53 % 50), if kills < max_kills => {}
		}
		child.kill().await?;
		kills += 1;
	}
	assert_eq!(kills, max_kills, "finished too early");
	setup.assert_complete().await
}

#[tokio::test]
async fn an_unreadable_tile_stops_the_run_and_loses_nothing() -> Result<()> {
	let setup = Setup::new()?;
	let message = setup.stop_at(280, 280).await?;
	assert!(message.contains("the server is down"), "{message}");
	assert!(message.contains("280"), "{message}");
	assert!(message.contains(".out.versatiles.resume"), "{message}");

	// The same again: the tile is asked for each time.
	setup.stop_at(280, 280).await?;

	let source = source(&runtime())?;
	setup.run(&source).await?;
	let all: u64 = source.metadata.tile_pyramid().context("pyramid")?.count_tiles();
	let requested = source.requested.load(Ordering::Relaxed);
	assert!(requested < all / 2, "{requested} of {all} tiles were read again");
	setup.assert_complete().await
}

#[test]
fn only_the_missing_part_of_a_box_is_requested() -> Result<()> {
	let bbox = TileBBox::from_min_and_max(9, 16, 16, 31, 31)?;
	let mut written: HashSet<TileCoord> = bbox.iter_coords().filter(|coord| coord.y < 28).collect();
	assert_eq!(
		missing_part(&bbox, &written),
		Some(TileBBox::from_min_and_max(9, 16, 28, 31, 31)?)
	);
	assert_eq!(missing_part(&bbox, &HashSet::new()), Some(bbox));
	written.extend(bbox.iter_coords());
	assert_eq!(missing_part(&bbox, &written), None);
	Ok(())
}

#[tokio::test]
async fn a_panic_while_reading_loses_nothing() -> Result<()> {
	let setup = Setup::new()?;
	let mut broken = source(&runtime())?;
	broken.panics = Some(TileCoord::new(9, 280, 280)?);
	let error = setup.run(&broken).await.unwrap_err();
	assert!(format!("{error:#}").contains("cannot decode"), "{error:#}");
	assert!(setup.work_dir().join("journal").exists());
	setup.run(&source(&runtime())?).await?;
	setup.assert_complete().await
}

#[tokio::test]
async fn a_changed_source_is_a_warning() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;
	std::fs::write(&setup.input, "second version, which is longer")?;
	// Stopped once more: the warning has to outlive this run.
	setup.stop_at(281, 281).await?;

	let source = source(&runtime())?;
	let warnings = Arc::new(Mutex::new(Vec::new()));
	let warnings_clone = Arc::clone(&warnings);
	source.runtime.events().subscribe(move |event| {
		if let Event::Warning { message } = event {
			warnings_clone.lock().unwrap().push(message.clone());
		}
	});
	setup.run(&source).await?;
	let warnings = warnings.lock().unwrap().clone();
	assert_eq!(warnings.len(), 1, "{warnings:?}");
	assert!(warnings[0].contains("input.mbtiles' changed"), "{warnings:?}");
	setup.assert_complete().await
}

#[tokio::test]
async fn another_conversion_is_refused_and_keeps_the_progress() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;

	let good = source(&runtime())?;
	let error = setup.run_with(&good, Duration::ZERO, "format webp").await.unwrap_err();
	let error = format!("{error:#}");
	assert!(
		error.contains("its options were format bin, and now are format webp"),
		"{error}"
	);
	assert!(error.contains("Delete that directory to start over"), "{error}");

	let mut other_area = source(&runtime())?;
	let mut pyramid = TilePyramid::new_empty();
	pyramid.insert_bbox(&TileBBox::new_full(3)?)?;
	other_area.metadata.set_tile_pyramid(pyramid);
	let error = format!("{:#}", setup.run(&other_area).await.unwrap_err());
	assert!(error.contains("another area"), "{error}");

	let inputs = setup.inputs();
	inputs.note_pipeline("from_color");
	let error = write_resumable(&good, &setup.output(), "format bin", &inputs, runtime())
		.await
		.unwrap_err();
	assert!(
		format!("{error:#}").contains("the pipeline is another one"),
		"{error:#}"
	);

	setup.run(&good).await?;
	setup.assert_complete().await
}

#[tokio::test]
async fn an_unfinished_run_is_not_overwritten() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;
	let source = source(&runtime())?.into_shared();
	let error = runtime().write_to_path(source, &setup.output()).await.unwrap_err();
	assert!(format!("{error:#}").contains("--resume"), "{error:#}");
	assert!(setup.work_dir().join("journal").exists());
	Ok(())
}

#[tokio::test]
async fn two_runs_cannot_share_an_output() -> Result<()> {
	let setup = Setup::new()?;
	let lock = WorkDir::open(&setup.output())?;
	let error = setup.run(&source(&runtime())?).await.unwrap_err();
	assert!(format!("{error:#}").contains("another process"), "{error:#}");
	drop(lock);
	setup.run(&source(&runtime())?).await?;
	setup.assert_complete().await
}

#[tokio::test]
async fn an_overview_that_does_not_know_the_plan_is_refused() -> Result<()> {
	let setup = Setup::new()?;
	let mut source = depth_first(source(&runtime())?)?;
	source.keeps_blocks = false;
	let error = setup.run(&source).await.unwrap_err();
	assert!(format!("{error:#}").contains("overview"), "{error:#}");
	assert!(!setup.work_dir().exists());
	Ok(())
}

/// Only the blocks the source keeps differ from other operations, so the tests
/// with real overviews are in `versatiles_pipeline`.
#[tokio::test]
async fn a_depth_first_source_is_continued_after_an_error() -> Result<()> {
	let setup = Setup::new()?;
	// One in each block of level 9, in the order they are read in.
	for (x, y) in [(230, 240), (270, 240), (230, 280), (285, 280)] {
		let mut source = depth_first(source(&runtime())?)?;
		source.broken.insert(TileCoord::new(9, x, y)?);
		let error = format!("{:#}", setup.run(&source).await.unwrap_err());
		assert!(error.contains("the server is down"), "{error}");
		assert!(setup.work_dir().join("overview/0/9-0-0").exists());
	}
	// Files a crash could have left, and more tiles than the journal lists.
	std::fs::write(setup.work_dir().join("buffer/99"), "left over")?;
	std::fs::write(setup.work_dir().join("overview/0/3-0-0"), "left over")?;
	for entry in std::fs::read_dir(setup.work_dir().join("buffer"))? {
		let path = entry?.path();
		let mut bytes = std::fs::read(&path)?;
		bytes.extend([7; 100]);
		std::fs::write(&path, bytes)?;
	}

	let source = depth_first(source(&runtime())?)?;
	setup.run(&source).await?;
	let all = source.metadata.tile_pyramid().context("pyramid")?.count_tiles();
	assert!(source.requested.load(Ordering::Relaxed) < all / 2);
	setup.assert_complete().await
}

/// A crash can happen between any two parts of a save, and of the end.
#[tokio::test]
async fn a_crash_between_the_parts_of_a_save_is_harmless() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;
	// More tiles in the output than in the journal, and a journal half written.
	let output = setup.work_dir().join("output");
	let mut bytes = std::fs::read(&output)?;
	bytes.extend([7; 5000]);
	std::fs::write(&output, bytes)?;
	std::fs::write(setup.work_dir().join("journal.new"), "half")?;
	std::fs::write(setup.work_dir().join("job.json.new"), "half")?;
	setup.run(&source(&runtime())?).await?;
	setup.assert_complete().await
}

#[tokio::test]
async fn a_crash_after_the_output_was_moved_is_harmless() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;
	let journal = std::fs::read(setup.work_dir().join("journal"))?;
	let job = std::fs::read(setup.work_dir().join("job.json"))?;
	setup.run(&source(&runtime())?).await?;

	std::fs::create_dir(setup.work_dir())?;
	std::fs::write(setup.work_dir().join("job.json"), job)?;
	let mut journal = Journal::decode(&journal)?;
	journal.partial = None;
	journal.steps = 9;
	std::fs::write(setup.work_dir().join("journal"), journal.encode()?)?;
	let source = source(&runtime())?;
	setup.run(&source).await?;
	assert_eq!(source.requested.load(Ordering::Relaxed), 0, "it was finished already");
	setup.assert_complete().await
}

#[tokio::test]
async fn an_output_that_lost_data_is_refused() -> Result<()> {
	let setup = Setup::new()?;
	setup.stop_at(280, 280).await?;
	std::fs::write(setup.work_dir().join("output"), "short")?;
	let error = setup.run(&source(&runtime())?).await.unwrap_err();
	assert!(format!("{error:#}").contains("has only 5 bytes"), "{error:#}");
	Ok(())
}

#[tokio::test]
async fn an_empty_source_gives_an_empty_container() -> Result<()> {
	let setup = Setup::new()?;
	let mut source = source(&runtime())?;
	source.metadata.set_tile_pyramid(TilePyramid::new_empty());
	setup.run(&source).await?;
	assert_eq!(tiles(&setup.output()).await?.len(), 0);
	Ok(())
}

/// The steps are the same in every run, and none is much work: the progress can
/// be saved only between them.
#[tokio::test]
async fn depth_first_steps_are_small_and_always_the_same() -> Result<()> {
	let source = depth_first(source(&runtime())?)?;
	let work = Work::of(&source).await?;
	for _ in 0..20 {
		assert_eq!(Work::of(&source).await?.fingerprint(), work.fingerprint());
	}
	let Work::DepthFirst(steps) = work else {
		bail!("the source is depth-first")
	};
	let mut count = 0;
	for step in &steps {
		println!("{step:?}");
		if let TraversalTranslationStep::Push(boxes, _) | TraversalTranslationStep::Stream(boxes, _) = step {
			let tiles: u64 = boxes.iter().map(TileBBox::count_tiles).sum();
			assert!(tiles <= 1024, "{step:?}");
			count += tiles;
		}
	}
	assert_eq!(count, source.metadata.tile_pyramid().context("pyramid")?.count_tiles());
	Ok(())
}
