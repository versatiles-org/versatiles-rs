//! Write tiles and metadata into a `PMTiles` v3 container.
//!
//! The `PMTilesWriter` produces a valid [PMTiles v3](https://github.com/protomaps/PMTiles) archive
//! from any [`TileSource`] source. It serializes tile data, compresses metadata and directories,
//! and builds a compact Hilbert-ordered directory layout.
//!
//! ## Behavior
//! - Compresses the metadata (`TileJSON`) and directory blocks with internal **gzip** compression.
//! - Stores tiles in **Hilbert order** for spatial locality.
//! - Uses `PMTiles` v3 header fields to describe data offsets and compression types.
//! - Produces a single binary blob that can be read back by [`PMTilesReader`](crate::container::pmtiles::PMTilesReader).
//!
//! ## Requirements
//! - The writer must output to a valid [`DataWriterTrait`] target (e.g. file, blob, memory).
//! - The input [`TileSource`] must provide consistent `tile_format` and `tile_compression`.
//!
//! ## Example
//! ```rust,no_run
//! use versatiles_container::*;
//! use versatiles_core::*;
//! use std::path::Path;
//! use anyhow::{Result, ensure};
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//!     let runtime = TilesRuntime::default();
//!
//!     // Open an existing MBTiles file
//!     let path = Path::new("/absolute/path/to/berlin.mbtiles");
//!     let mut reader = MBTilesReader::open(&path, runtime.clone())?;
//!
//!     // Convert it to PMTiles format
//!     let temp_path = std::env::temp_dir().join("berlin.pmtiles");
//!     PMTilesWriter::write_to_path(&mut reader, &temp_path, runtime).await?;
//!     Ok(())
//! }
//! ```
//!
//! ## Errors
//! Returns errors if writing, compression, or serialization fails.

use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::Arc,
};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use futures::lock::Mutex;
use versatiles_core::{
	compression::compress,
	io::{DataReaderFile, DataReaderTrait, DataWriterFile, DataWriterTrait},
	types::{Blob, ByteRange, TileCompression},
	utils::HilbertIndex,
};
use versatiles_derive::context;

use super::types::{EntriesV3, EntryV3, HeaderV3, PMTilesCompression, PMTilesType};
use crate::{
	TileSource, TileSourceMetadata, TileSourceTraverseExt, TilesRuntime, TilesWriter,
	traversal::{Traversal, TraversalOrder},
};

/// Writer for `PMTiles` v3 archives.
///
/// Converts a [`TileSource`] source into a single `PMTiles` container by serializing
/// tiles, compressing metadata, generating directory entries, and writing a final header
/// with offsets and counts.
///
/// Tiles are ordered using the **Hilbert curve** to optimize spatial locality in the output.
pub struct PMTilesWriter {}

/// Writer option: accept a source that cannot supply Hilbert order, at the cost
/// of a truthful `clustered` flag. See [`PMTilesWriter::supported_options`].
const ALLOW_UNCLUSTERED: &str = "allow_unclustered";

/// Writer option: buy clustering back with a second pass over the tile data.
const REORDER: &str = "reorder";

/// Writer option: where the second pass puts its temporary file.
const TEMP_DIR: &str = "temp_dir";

#[async_trait]
impl TilesWriter for PMTilesWriter {
	/// A source that cannot supply Hilbert order is refused by default; these
	/// are the two ways to accept one, and they trade against each other.
	/// `allow_unclustered` costs nothing and gives up clustering;
	/// `reorder` keeps clustering and costs an extra full pass over the tile
	/// data plus temporary disk of the same size. `temp_dir` says where that
	/// temporary goes. `reorder` also helps a source that can supply Hilbert
	/// order but [prefers](TileSourceMetadata::preferred_traversal) another, such
	/// as an overview: it is then read in that order.
	fn supported_options() -> &'static [&'static str] {
		&[ALLOW_UNCLUSTERED, REORDER, TEMP_DIR]
	}

	/// Writes to `path`, which is also the only place the output's location is
	/// known — a `reorder` pass borrows its directory so the temporary file
	/// lands on the same filesystem as the output rather than on whatever `/tmp`
	/// happens to be.
	async fn write_to_path(reader: &dyn TileSource, path: &Path, runtime: TilesRuntime) -> Result<()> {
		let mut writer = DataWriterFile::from_path(path)?;
		Self::write(reader, &mut writer, runtime, path.parent()).await?;
		// The registry finalizes the `write_to_writer` route; this one owns its
		// writer, so it has to flush its own last bytes.
		writer.finalize().await
	}

	#[context("writing PMTiles to DataWriter")]
	/// Write tiles and metadata from a [`TileSource`] to a [`DataWriterTrait`] as a `PMTiles` archive.
	///
	/// This method:
	/// - Compresses metadata and directories with gzip (`INTERNAL_COMPRESSION`).
	/// - Orders tiles by Hilbert index to preserve spatial proximity.
	/// - Builds the `PMTiles` v3 header, directory blocks, and leaf entries.
	/// - Writes the final file in the correct binary layout (header + metadata + directories + tile data).
	///
	/// # Errors
	/// Returns an error if any I/O, compression, or serialization operation fails.
	async fn write_to_writer(
		reader: &dyn TileSource,
		writer: &mut dyn DataWriterTrait,
		runtime: TilesRuntime,
	) -> Result<()> {
		// A generic sink (e.g. SFTP) has no local directory to borrow.
		Self::write(reader, writer, runtime, None).await
	}
}

impl PMTilesWriter {
	#[context("writing PMTiles")]
	async fn write(
		reader: &dyn TileSource,
		writer: &mut dyn DataWriterTrait,
		runtime: TilesRuntime,
		output_dir: Option<&Path>,
	) -> Result<()> {
		const INTERNAL_COMPRESSION: TileCompression = TileCompression::Gzip;

		let parameters = reader.metadata().clone();

		// The header has no tile type for GeoJSON, JSON, SVG or TopoJSON. Refused
		// here, before the first byte: written as "unknown", they would read back
		// as BIN and lose their format.
		PMTilesType::from_value(*parameters.tile_format())?;

		let plan = OrderPlan::negotiate(&parameters, &runtime)?;
		let (traversal, reorder, clustered) = (plan.traversal, plan.reorder, plan.clustered);

		let entries = EntriesV3::new();

		writer.set_position(16384).await?;

		let tilejson = reader.tilejson();
		let tile_pyramid = reader.tile_pyramid().await?;
		let mut header = HeaderV3::from_parameters(&parameters, tile_pyramid.as_ref(), tilejson)?;

		let mut metadata: Blob = tilejson.into();
		metadata = compress(metadata, &INTERNAL_COMPRESSION)?;
		header.metadata = writer.append(&metadata).await?;

		let tile_data_start = writer.position().await?;

		// With `reorder`, pass 1 writes tile data to a local temporary instead of
		// the real sink, so pass 2 can copy it back in tile-id order. The
		// temporary has to be local and readable — `DataWriterTrait` is
		// append-only with no way to read back — which is also why it cannot be a
		// second remote file when the sink is SFTP.
		let temp = if reorder {
			Some(TempTileData::create(&runtime, output_dir)?)
		} else {
			None
		};
		let mut temp_writer = match &temp {
			Some(temp) => Some(DataWriterFile::from_path(temp.path())?),
			None => None,
		};
		let tile_data_writer: &mut dyn DataWriterTrait = match temp_writer.as_mut() {
			Some(w) => w,
			None => &mut *writer,
		};
		// Ranges are stored relative to the tile-data section, which starts at 0
		// in the temporary and after the metadata in the real sink.
		let pass1_origin = if reorder { 0 } else { tile_data_start };

		let writer_mutex = Arc::new(Mutex::new(tile_data_writer));
		let entries_mutex = Arc::new(Mutex::new(entries));
		let dedup_map = Arc::new(Mutex::new(DedupCache::new(DEDUP_CACHE_BYTES)));
		let tile_compression = *reader.metadata().tile_compression();

		reader
			.traverse_all_tiles(
				&traversal,
				|_bbox, stream| {
					let writer_mutex = Arc::clone(&writer_mutex);
					let entries_mutex = Arc::clone(&entries_mutex);
					let dedup_map = Arc::clone(&dedup_map);
					Box::pin(async move {
						// Pre-encode blobs in parallel (CPU-intensive work happens here)
						let stream = stream.map_parallel_try(move |_coord, mut tile| {
							tile.as_blob(&tile_compression)?;
							Ok(tile)
						});

						// Collect results, propagating encoding errors
						let mut tiles = Vec::new();
						for (coord, result) in stream.to_vec().await {
							tiles.push((coord, result?));
						}

						tiles
							.sort_by_key(|(coord, _)| coord.get_hilbert_index().expect("valid tile coord has hilbert index"));

						// Lock AFTER parallel work — write is cheap (blobs already encoded)
						let mut writer = writer_mutex.lock().await;
						let mut entries = entries_mutex.lock().await;
						let mut dedup = dedup_map.lock().await;
						for (coord, mut tile) in tiles {
							let id = coord.get_hilbert_index()?;
							let blob = tile.as_blob(&tile_compression)?;

							let range = if let Some(existing) = dedup.get(blob.as_slice()) {
								existing
							} else {
								let range = writer.append(blob).await?.shifted_backward(pass1_origin)?;
								dedup.insert(blob.as_slice(), range);
								range
							};

							entries.push(EntryV3::new(id, range, 1));
						}
						Ok(())
					})
				},
				runtime.clone(),
			)
			.await?;

		let mut entries = entries_mutex.lock().await;
		let tile_contents_count = dedup_map.lock().await.stored_count();
		drop(writer_mutex.lock().await);
		// Pass 2 reads this temporary back, so its buffer has to reach the disk
		// first — and failing to get it there has to be an error, not a silently
		// short file that pass 2 copies from.
		if let Some(w) = temp_writer.as_mut() {
			w.finalize().await?;
		}
		drop(temp_writer);

		if let Some(temp) = &temp {
			copy_tiles_in_id_order(&mut entries, temp, writer, tile_data_start, &runtime).await?;
		}

		let tile_data_end = writer.position().await?;

		let tile_data_length = tile_data_end
			.checked_sub(tile_data_start)
			.context("the PMTiles writer's position moved back past the start of the tile data")?;
		header.tile_data = ByteRange::new(tile_data_start, tile_data_length);

		writer.set_position(HeaderV3::len()).await?;
		// `build_directory` sorts by tile id; `merge_runs` documents that it
		// requires sorted input. Today the traversal happens to deliver entries
		// sorted, so the order of these two worked by accident.
		let directory = entries.build_directory(ROOT_DIRECTORY_MAX, INTERNAL_COMPRESSION)?;
		header.root_dir = writer.append(&directory.root_bytes).await?;

		writer.set_position(tile_data_end).await?;
		header.leaf_dirs = writer.append(&directory.leaves_bytes).await?;

		header.clustered = clustered;
		header.internal_compression = PMTilesCompression::from_value(INTERNAL_COMPRESSION)?;
		header.addressed_tiles_count = entries.tile_count();
		header.tile_entries_count = entries.len() as u64;
		header.tile_contents_count = tile_contents_count;

		writer.write_start(&header.serialize()?).await?;

		Ok(())
	}
}

/// The root directory has to fit, with the header, into the first 16 KiB.
const ROOT_DIRECTORY_MAX: u64 = 16384 - HeaderV3::len();

/// Memory the [`DedupCache`] may hold, keys and bookkeeping together.
const DEDUP_CACHE_BYTES: usize = 10 * 1024 * 1024;

/// Approximate bookkeeping per [`DedupCache`] entry besides the key bytes:
/// the `Vec` header, the range, and the hash-table slot.
const DEDUP_ENTRY_OVERHEAD: usize = 48;

/// Remembers where recently written tile blobs landed, so a repeated blob — an
/// ocean or empty tile — is stored once and shared by every entry pointing at it.
///
/// Keyed on the full bytes: a hash alone lets two different tiles collide and
/// one of them silently show the other's data. Bounded instead of keeping every
/// blob of the archive: two generations, each holding up to half the budget.
/// When the current one fills up, the previous one is dropped whole and the
/// current one takes its place; a hit in the previous generation moves the
/// entry forward. A blob that keeps repeating therefore stays, while one-off
/// blobs age out. A dropped blob seen again is simply stored again.
///
/// Deterministic, so the same input gives the same archive.
struct DedupCache {
	current: HashMap<Vec<u8>, ByteRange>,
	previous: HashMap<Vec<u8>, ByteRange>,
	current_bytes: usize,
	generation_bytes: usize,
	/// Blobs written to the archive, for the header's `tile_contents_count`.
	stored: u64,
}

impl DedupCache {
	fn new(budget_bytes: usize) -> Self {
		Self {
			current: HashMap::new(),
			previous: HashMap::new(),
			current_bytes: 0,
			generation_bytes: budget_bytes / 2,
			stored: 0,
		}
	}

	/// The range an identical blob was written to, if it is still remembered.
	fn get(&mut self, blob: &[u8]) -> Option<ByteRange> {
		if let Some(range) = self.current.get(blob) {
			return Some(*range);
		}
		let (key, range) = self.previous.remove_entry(blob)?;
		self.remember(key, range);
		Some(range)
	}

	/// Records that `blob` was just written to `range`.
	fn insert(&mut self, blob: &[u8], range: ByteRange) {
		self.stored = self.stored.saturating_add(1);
		if blob.len().saturating_add(DEDUP_ENTRY_OVERHEAD) <= self.generation_bytes {
			self.remember(blob.to_vec(), range);
		}
	}

	fn remember(&mut self, key: Vec<u8>, range: ByteRange) {
		let size = key.len().saturating_add(DEDUP_ENTRY_OVERHEAD);
		if self.current_bytes.saturating_add(size) > self.generation_bytes {
			self.previous = std::mem::take(&mut self.current);
			self.current_bytes = 0;
		}
		self.current_bytes = self.current_bytes.saturating_add(size);
		self.current.insert(key, range);
	}

	/// Number of distinct blobs written, counting a re-stored one again.
	fn stored_count(&self) -> u64 {
		self.stored
	}
}

/// How the writer will satisfy — or decline — PMTiles' ordering requirement.
struct OrderPlan {
	/// The order to ask the source for.
	traversal: Traversal,
	/// Whether a second pass will put the tile data into tile-id order.
	reorder: bool,
	/// Whether the finished archive may claim `clustered = true`.
	clustered: bool,
}

impl OrderPlan {
	/// A PMTiles archive is only *physically* clustered if tiles arrive in
	/// Hilbert order; the directory does not depend on it, because
	/// `EntriesV3::build_directory` sorts by tile id itself. So arrival order
	/// decides one thing: whether `header.clustered = true` would be truthful.
	///
	/// Decided before any tile is read — on a real pipeline the alternative is
	/// failing minutes in.
	fn negotiate(parameters: &TileSourceMetadata, runtime: &TilesRuntime) -> Result<Self> {
		let required = Traversal::new(TraversalOrder::PMTiles, 1, 64)?;
		let available = parameters.traversal();
		let source_is_ordered = available.can_translate_to(&required);

		let allow_unclustered = runtime.writer_option_bool(ALLOW_UNCLUSTERED)?.unwrap_or(false);
		let reorder_requested = runtime.writer_option_bool(REORDER)?.unwrap_or(false);

		// The two opt-ins ask for different outcomes, so asking for both is a
		// mistake rather than a preference to resolve silently.
		ensure!(
			!(allow_unclustered && reorder_requested),
			"`{ALLOW_UNCLUSTERED}` and `{REORDER}` ask for different things: one gives up clustering \
			 to write in a single pass, the other keeps it by writing the tile data twice. Pick one."
		);

		// A source that builds zoom levels from each other, such as an overview,
		// can supply Hilbert order, but has to build most tiles several times for
		// it. Reading it the way it prefers and sorting afterwards is then what
		// `reorder` is for, although it is not needed for a clustered archive.
		let source_prefers_another_order = parameters
			.preferred_traversal()
			.is_some_and(|preferred| !preferred.can_translate_to(&required));

		// Reordering an already-ordered source would cost a full extra pass and
		// change nothing, so it is skipped — but silently skipping it would look
		// like the option was ignored.
		let reorder = reorder_requested && (!source_is_ordered || source_prefers_another_order);
		if reorder_requested && !reorder {
			log::info!(
				"`{REORDER}` was requested but this source already produces Hilbert order; skipping the extra pass"
			);
		}

		let clustered = source_is_ordered || reorder;

		ensure!(
			clustered || allow_unclustered,
			"cannot write PMTiles: this source produces tiles in {} order, and PMTiles stores them \
			 in Hilbert order. Reordering while writing would mean holding the whole tileset in \
			 memory.\n\
			 \n\
			 Three ways forward:\n\
			 - write .versatiles or .mbtiles instead — they accept any order, and cost nothing\n\
			 - `--writer-option {REORDER}=true` — keeps the archive clustered, at the cost of \
			 writing the tile data twice and temporary disk the size of the output (see \
			 `{TEMP_DIR}`)\n\
			 - `--writer-option {ALLOW_UNCLUSTERED}=true` — a single pass, but the tile data is not \
			 physically clustered, so serving it needs more range requests\n\
			 \n\
			 The archive is valid and reads correctly whichever you pick. None is chosen for you \
			 because which cost is acceptable depends on the job.",
			available.order()
		);

		Ok(Self {
			// A reorder pass reads in whatever order the source gives and sorts
			// afterwards, so only a source that is read in Hilbert order wants the
			// chunked Hilbert traversal.
			traversal: if source_is_ordered && !reorder {
				required
			} else {
				Traversal::ANY
			},
			reorder,
			clustered,
		})
	}
}

/// The temporary file a `reorder` pass writes its tile data to.
///
/// Removed on drop, so it goes on success, on error, and on most panics — the
/// file is the size of the whole tile data section, which is exactly the thing
/// not to leave behind.
struct TempTileData {
	file: tempfile::NamedTempFile,
}

impl TempTileData {
	/// Places the temporary next to the output by default.
	///
	/// The output's directory is the one location known to have room for
	/// something the size of the output, and keeping both on one filesystem
	/// avoids a cross-device copy. `temp_dir=` overrides it; the system
	/// temporary directory is the last resort, which is what a generic sink
	/// (SFTP) gets since it has no local directory to borrow.
	fn create(runtime: &TilesRuntime, output_dir: Option<&Path>) -> Result<Self> {
		let dir: PathBuf = match runtime.writer_option(TEMP_DIR) {
			Some(dir) => PathBuf::from(dir),
			None => match output_dir {
				Some(dir) if dir.as_os_str().is_empty() => PathBuf::from("."),
				Some(dir) => dir.to_path_buf(),
				None => std::env::temp_dir(),
			},
		};

		let file = tempfile::Builder::new()
			.prefix(".versatiles-reorder-")
			.suffix(".tmp")
			.tempfile_in(&dir)
			.with_context(|| format!("could not create the reorder temporary file in {dir:?}"))?;
		log::debug!("reorder: writing tile data to {:?} first", file.path());
		Ok(Self { file })
	}

	fn path(&self) -> &Path {
		self.file.path()
	}
}

/// Copies tile data from the temporary into the real sink in tile-id order, and
/// rewrites every entry to point at its new home.
///
/// This is what makes `clustered = true` truthful for a source that could not
/// supply Hilbert order: the directory never depended on arrival order, since
/// `EntriesV3::build_directory` sorts by tile id itself, so only the physical
/// layout of the tile data had to be fixed.
///
/// Deduplication is preserved rather than expanded. The writer maps content hash
/// to one byte range, so several tile ids can share a range; the first entry to
/// reference a temporary range copies the blob, and every later entry pointing at
/// the same temporary range is remapped to the same destination. Expanding them
/// into copies would silently undo dedup and inflate the archive.
async fn copy_tiles_in_id_order(
	entries: &mut EntriesV3,
	temp: &TempTileData,
	writer: &mut dyn DataWriterTrait,
	tile_data_start: u64,
	runtime: &TilesRuntime,
) -> Result<()> {
	let reader = DataReaderFile::open(temp.path())?;

	// Sorting here rather than relying on `build_directory` to do it later: the
	// copy has to happen in tile-id order, and the directory is built from the
	// same vector afterwards.
	entries.sort_by_tile_id();

	let progress = runtime.create_progress("reordering tiles", entries.len() as u64);
	let mut moved: HashMap<ByteRange, ByteRange> = HashMap::new();

	for entry in entries.iter_mut() {
		let destination = if let Some(&range) = moved.get(&entry.range) {
			range
		} else {
			let blob = reader.read_range(&entry.range).await?;
			let range = writer.append(&blob).await?.shifted_backward(tile_data_start)?;
			moved.insert(entry.range, range);
			range
		};
		entry.range = destination;
		progress.inc(1);
	}

	progress.finish();
	log::debug!(
		"reorder: copied {} unique blob(s) for {} entries",
		moved.len(),
		entries.len()
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use versatiles_core::{TileBBox, TileFormat, TilePyramid, io::*};
	use versatiles_derive::context;

	use super::*;
	use crate::{
		TileSourceMetadata,
		container::{
			mock::{MockReader, MockWriter},
			pmtiles::PMTilesReader,
		},
	};

	/// A source whose order PMTiles cannot accept — the case #228 reported.
	///
	/// `raster_overview` used to be one: it now *prefers* depth-first rather
	/// than requiring it, so it writes PMTiles clustered in a single pass. A
	/// source that genuinely cannot produce Hilbert order still lands here.
	fn depth_first_source() -> Result<MockReader> {
		MockReader::new_mock(
			TilePyramid::new_full_up_to(3),
			TileSourceMetadata::new(
				TileFormat::PNG,
				TileCompression::Uncompressed,
				Traversal::new(TraversalOrder::DepthFirst, 1, 16)?,
				None,
			),
		)
	}

	/// The header is the first `HeaderV3::len()` bytes of the archive.
	fn read_header(blob: &Blob) -> Result<HeaderV3> {
		let len = usize::try_from(HeaderV3::len())?;
		HeaderV3::deserialize(&Blob::from(&blob.as_slice()[..len]))
	}

	async fn write_to_blob(reader: &mut MockReader, runtime: TilesRuntime) -> Result<Blob> {
		let mut writer = DataWriterBlob::new()?;
		PMTilesWriter::write_to_writer(reader, &mut writer, runtime).await?;
		Ok(writer.into_blob())
	}

	#[tokio::test]
	async fn unclustered_source_is_refused_by_default() -> Result<()> {
		let err = write_to_blob(&mut depth_first_source()?, TilesRuntime::new_silent())
			.await
			.unwrap_err();
		let err = format!("{err:#}");

		assert!(err.contains("DepthFirst"), "should name the source's order: {err}");
		// Every way forward has to be named here, so the choice is visible where
		// it is made rather than only in the documentation.
		assert!(err.contains(".versatiles"), "should offer another container: {err}");
		assert!(err.contains("reorder=true"), "should offer the reordering pass: {err}");
		assert!(
			err.contains("allow_unclustered=true"),
			"should offer the unclustered opt-in: {err}"
		);
		// Each option is only a real choice if its cost is stated too.
		assert!(err.contains("twice"), "should state reorder's cost: {err}");
		assert!(
			err.contains("range requests"),
			"should state the unclustered cost: {err}"
		);
		Ok(())
	}

	#[tokio::test]
	async fn allow_unclustered_accepts_the_source_and_says_so_in_the_header() -> Result<()> {
		let runtime = TilesRuntime::builder()
			.silent_progress(true)
			.writer_option("allow_unclustered", "true")
			.build();
		let blob = write_to_blob(&mut depth_first_source()?, runtime).await?;

		let header = read_header(&blob)?;
		assert!(
			!header.clustered,
			"an archive written out of order must not claim to be clustered"
		);
		Ok(())
	}

	#[tokio::test]
	async fn a_clustered_source_still_reports_clustered() -> Result<()> {
		// The opt-in must not make every archive claim to be unclustered: the
		// flag follows the source, not the option.
		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(3),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		let runtime = TilesRuntime::builder()
			.silent_progress(true)
			.writer_option("allow_unclustered", "true")
			.build();
		let blob = write_to_blob(&mut reader, runtime).await?;

		assert!(read_header(&blob)?.clustered);
		Ok(())
	}

	#[tokio::test]
	async fn allow_unclustered_false_still_refuses() -> Result<()> {
		let runtime = TilesRuntime::builder()
			.silent_progress(true)
			.writer_option("allow_unclustered", "false")
			.build();
		assert!(write_to_blob(&mut depth_first_source()?, runtime).await.is_err());
		Ok(())
	}

	#[tokio::test]
	async fn a_non_boolean_option_value_is_an_error() -> Result<()> {
		let runtime = TilesRuntime::builder()
			.silent_progress(true)
			.writer_option("allow_unclustered", "maybe")
			.build();
		let err = write_to_blob(&mut depth_first_source()?, runtime).await.unwrap_err();
		assert!(format!("{err:#}").contains("expects true or false"));
		Ok(())
	}

	async fn write_with(reader: &mut MockReader, options: &[(&str, &str)]) -> Result<Blob> {
		let mut builder = TilesRuntime::builder().silent_progress(true);
		for (key, value) in options {
			builder = builder.writer_option(key, value);
		}
		write_to_blob(reader, builder.build()).await
	}

	#[tokio::test]
	async fn reorder_accepts_an_unordered_source_and_keeps_it_clustered() -> Result<()> {
		let blob = write_with(&mut depth_first_source()?, &[("reorder", "true")]).await?;
		let header = read_header(&blob)?;
		assert!(
			header.clustered,
			"a reordered archive is physically in tile-id order, so it may say so"
		);
		assert!(header.addressed_tiles_count > 0);
		Ok(())
	}

	#[tokio::test]
	async fn reorder_preserves_deduplication() -> Result<()> {
		// The hazard #231 names: several tile ids share one byte range, and the
		// copy pass must keep them sharing rather than writing a copy each.
		// MockReader's PNG tiles are a single constant blob, so every tile in the
		// pyramid dedups down to one stored range — dozens of ids sharing it.
		let unclustered = write_with(&mut depth_first_source()?, &[("allow_unclustered", "true")]).await?;
		let reordered = write_with(&mut depth_first_source()?, &[("reorder", "true")]).await?;

		let a = read_header(&unclustered)?;
		let b = read_header(&reordered)?;

		assert_eq!(a.addressed_tiles_count, b.addressed_tiles_count);
		assert_eq!(
			a.tile_contents_count, b.tile_contents_count,
			"reordering must not change how many distinct blobs are stored"
		);
		assert_eq!(a.tile_entries_count, b.tile_entries_count);
		assert_eq!(
			unclustered.len(),
			reordered.len(),
			"expanding dedup would make the reordered archive much larger"
		);
		Ok(())
	}

	#[tokio::test]
	async fn reorder_and_allow_unclustered_together_are_refused() -> Result<()> {
		let err = write_with(
			&mut depth_first_source()?,
			&[("reorder", "true"), ("allow_unclustered", "true")],
		)
		.await
		.unwrap_err();
		let err = format!("{err:#}");
		assert!(err.contains("ask for different things"), "unexpected: {err}");
		assert!(err.contains("Pick one"), "unexpected: {err}");
		Ok(())
	}

	/// An overview can supply Hilbert order, but has to build everything
	/// several times for it. Asked to reorder, the writer reads it the way it
	/// prefers and sorts afterwards. Without being asked, it stays at one pass:
	/// the temporary file is the user's cost to choose.
	#[tokio::test]
	async fn reorder_reads_a_source_in_the_order_it_prefers() -> Result<()> {
		let overview = || {
			let mut metadata =
				TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None);
			metadata.set_preferred_traversal(Traversal::new(TraversalOrder::DepthFirst, 16, 16)?);
			MockReader::new_mock(TilePyramid::new_full_up_to(3), metadata)
		};

		let runtime = |value: &str| TilesRuntime::builder().writer_option("reorder", value).build();
		let plan = OrderPlan::negotiate(overview()?.metadata(), &runtime("true"))?;
		assert!(plan.reorder && plan.clustered);
		assert_eq!(plan.traversal, Traversal::ANY, "so that the preference decides");

		let plan = OrderPlan::negotiate(overview()?.metadata(), &runtime("false"))?;
		assert!(!plan.reorder && plan.clustered);
		assert_eq!(plan.traversal.order(), &TraversalOrder::PMTiles);

		// Either way, the archive is the same.
		let sorted = write_with(&mut overview()?, &[("reorder", "true")]).await?;
		let direct = write_with(&mut overview()?, &[]).await?;
		assert!(read_header(&sorted)?.clustered);
		assert_eq!(sorted, direct);
		Ok(())
	}

	#[tokio::test]
	async fn reorder_is_skipped_when_the_source_is_already_ordered() -> Result<()> {
		// Asking for it costs nothing and changes nothing, rather than paying for
		// a second pass that would reproduce the same layout.
		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(3),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		let with_reorder = write_with(&mut reader, &[("reorder", "true")]).await?;

		let mut reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(3),
			TileSourceMetadata::new(TileFormat::PNG, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		let without = write_with(&mut reader, &[]).await?;

		assert!(read_header(&with_reorder)?.clustered);
		assert_eq!(with_reorder.len(), without.len(), "the extra pass should not have run");
		Ok(())
	}

	#[tokio::test]
	async fn reorder_false_still_refuses_an_unordered_source() -> Result<()> {
		assert!(
			write_with(&mut depth_first_source()?, &[("reorder", "false")])
				.await
				.is_err()
		);
		Ok(())
	}

	#[tokio::test]
	async fn an_unusable_temp_dir_names_itself() -> Result<()> {
		let err = write_with(
			&mut depth_first_source()?,
			&[("reorder", "true"), ("temp_dir", "/nonexistent-versatiles-test")],
		)
		.await
		.unwrap_err();
		let err = format!("{err:#}");
		assert!(err.contains("/nonexistent-versatiles-test"), "unexpected: {err}");
		Ok(())
	}

	#[tokio::test]
	async fn reorder_leaves_no_temporary_behind() -> Result<()> {
		let dir = assert_fs::TempDir::new()?;
		let runtime = TilesRuntime::builder()
			.silent_progress(true)
			.writer_option("reorder", "true")
			.writer_option("temp_dir", dir.path().to_str().unwrap())
			.build();
		write_to_blob(&mut depth_first_source()?, runtime).await?;

		let leftovers: Vec<_> = std::fs::read_dir(dir.path())?.collect();
		assert!(
			leftovers.is_empty(),
			"the temporary must be removed after a successful write"
		);
		Ok(())
	}

	#[test]
	fn the_option_is_declared_so_the_registry_accepts_it() {
		for option in ["allow_unclustered", "reorder", "temp_dir"] {
			assert!(
				PMTilesWriter::supported_options().contains(&option),
				"{option} not declared"
			);
		}
	}

	#[context("test: PMTiles read↔write roundtrip")]
	#[tokio::test]
	async fn read_write() -> Result<()> {
		let mock_reader = MockReader::new_mock(
			TilePyramid::new_full_up_to(4),
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Gzip, Traversal::ANY, None),
		)?;

		let runtime = TilesRuntime::default();

		let mut data_writer = DataWriterBlob::new()?;
		PMTilesWriter::write_to_writer(&mock_reader, &mut data_writer, runtime.clone()).await?;

		let data_reader = DataReaderBlob::from(data_writer);
		let reader = PMTilesReader::open_data(Box::new(data_reader), runtime).await?;
		MockWriter::write(&reader).await?;

		Ok(())
	}

	#[context("test: PMTiles tile ordering (Hilbert & offsets)")]
	#[tokio::test]
	async fn tiles_written_in_order() -> Result<()> {
		let mut tile_pyramid = TilePyramid::new_empty();
		tile_pyramid.insert_bbox(&TileBBox::from_min_and_max(15, 4090, 4090, 4139, 4139)?)?;
		tile_pyramid.insert_bbox(&TileBBox::from_min_and_max(14, 250, 250, 260, 260)?)?;

		let mock_reader = MockReader::new_mock(
			tile_pyramid,
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;

		let runtime = TilesRuntime::default();

		let mut data_writer = DataWriterBlob::new()?;
		PMTilesWriter::write_to_writer(&mock_reader, &mut data_writer, runtime.clone()).await?;

		let data_reader = DataReaderBlob::from(data_writer);
		let reader = PMTilesReader::open_data(Box::new(data_reader), runtime).await?;

		let entries = reader.tile_entries()?;
		let entries_vec = entries.iter().collect::<Vec<_>>();

		// With dedup + merge_runs, all identical MVT tiles share one blob
		// and consecutive Hilbert-indexed entries are merged into runs.
		// Verify tile IDs are in ascending order.
		let mut prev_tile_id = 0;
		for (i, entry) in entries_vec.iter().enumerate() {
			if i > 0 {
				assert!(
					entry.tile_id > prev_tile_id,
					"Tile IDs are not in order: {} <= {}",
					entry.tile_id,
					prev_tile_id
				);
			}
			prev_tile_id = entry.tile_id + u64::from(entry.run_length.max(1)) - 1;
		}

		// Total addressed tiles should match the original tile count
		assert_eq!(entries.tile_count(), 2621); // 50×50 at z15 + 11×11 at z14
		Ok(())
	}

	/// Two different blobs never share a range, whatever their hashes — the
	/// cache compares bytes — while an identical blob is found again.
	#[test]
	fn dedup_cache_matches_on_bytes() {
		let mut cache = DedupCache::new(DEDUP_CACHE_BYTES);
		let a = ByteRange::new(0, 3);
		cache.insert(b"abc", a);
		assert_eq!(cache.get(b"abc"), Some(a));
		assert_eq!(cache.get(b"abd"), None);
		assert_eq!(cache.get(b"ab"), None);
		assert_eq!(cache.stored_count(), 1);
	}

	/// The cache stays within its budget by dropping old blobs, keeps a blob
	/// that keeps repeating, and counts every stored blob for the header.
	#[test]
	fn dedup_cache_is_bounded_and_keeps_repeating_blobs() {
		let entry = 8 + DEDUP_ENTRY_OVERHEAD;
		let mut cache = DedupCache::new(entry * 2 * 10); // ten entries per generation
		let ocean = ByteRange::new(0, 8);
		cache.insert(b"ocean---", ocean);

		for i in 0..1000u64 {
			let blob = format!("{i:08}");
			assert_eq!(cache.get(blob.as_bytes()), None);
			cache.insert(blob.as_bytes(), ByteRange::new(8 + i * 8, 8));
			// The repeated blob is asked for between the unique ones.
			assert_eq!(cache.get(b"ocean---"), Some(ocean), "lost after {i} unique blobs");
			assert!(cache.current.len() + cache.previous.len() <= 20);
		}
		// An early unique blob has aged out; seeing it again stores it again.
		assert_eq!(cache.get(b"00000000"), None);
		assert_eq!(cache.stored_count(), 1001);
	}

	/// A blob larger than a generation is written but never remembered.
	#[test]
	fn dedup_cache_skips_blobs_larger_than_a_generation() {
		let mut cache = DedupCache::new(200);
		let big = vec![7u8; 200];
		cache.insert(&big, ByteRange::new(0, 200));
		assert_eq!(cache.get(&big), None);
		assert_eq!(cache.stored_count(), 1);
	}

	/// PMTiles has no tile type for these formats. Written as "unknown" they
	/// would read back as BIN, so the writer refuses them, naming the format.
	#[tokio::test]
	async fn formats_without_a_pmtiles_type_are_refused() -> Result<()> {
		for format in [
			TileFormat::GEOJSON,
			TileFormat::JSON,
			TileFormat::SVG,
			TileFormat::TOPOJSON,
		] {
			let source = MockReader::new_mock(
				TilePyramid::new_full_up_to(1),
				TileSourceMetadata::new(format, TileCompression::Uncompressed, Traversal::ANY, None),
			)?;
			let mut data_writer = DataWriterBlob::new()?;
			let error = PMTilesWriter::write_to_writer(&source, &mut data_writer, TilesRuntime::default())
				.await
				.unwrap_err();
			assert!(
				format!("{error:?}")
					.to_lowercase()
					.contains(&format!("does not support {}", format.as_str().to_lowercase())),
				"{format}: {error:?}"
			);
			assert_eq!(data_writer.to_reader().len(), 0, "{format}: nothing may be written");
		}
		Ok(())
	}

	/// BIN is PMTiles' "unknown" type, and reads back as BIN.
	#[tokio::test]
	async fn bin_round_trips_as_the_unknown_type() -> Result<()> {
		let source = MockReader::new_mock(
			TilePyramid::new_full_up_to(1),
			TileSourceMetadata::new(TileFormat::BIN, TileCompression::Uncompressed, Traversal::ANY, None),
		)?;
		let runtime = TilesRuntime::default();
		let mut data_writer = DataWriterBlob::new()?;
		PMTilesWriter::write_to_writer(&source, &mut data_writer, runtime.clone()).await?;
		let reader = PMTilesReader::open_data(Box::new(DataReaderBlob::from(data_writer)), runtime).await?;
		assert_eq!(*reader.metadata().tile_format(), TileFormat::BIN);
		Ok(())
	}

	/// A source without bounds whose filter matches nothing used to abort the
	/// process on the header's bounds; it writes an empty archive instead.
	#[tokio::test]
	async fn an_empty_source_without_bounds_writes_an_empty_archive() -> Result<()> {
		let source = MockReader::new_mock(
			TilePyramid::new_empty(),
			TileSourceMetadata::new(TileFormat::MVT, TileCompression::Gzip, Traversal::ANY, None),
		)?;
		let runtime = TilesRuntime::default();
		let mut data_writer = DataWriterBlob::new()?;
		PMTilesWriter::write_to_writer(&source, &mut data_writer, runtime.clone()).await?;

		let reader = PMTilesReader::open_data(Box::new(DataReaderBlob::from(data_writer)), runtime).await?;
		assert_eq!(reader.tile_entries()?.tile_count(), 0);
		Ok(())
	}
}
