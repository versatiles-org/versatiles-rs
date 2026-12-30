//! The header of a raster: its size, resolutions, georeferencing and block index.

use anyhow::{Context, Result, ensure};

use crate::ReadAt;

/// Width and height of a block of coefficients.
pub(crate) const BLOCK: u32 = 64;

const HEADER_SIZE: usize = 89;
const MAX_LEVELS: u8 = 32;
const MAX_CHANNELS: u16 = 5;

/// How the header places the raster on the ground.
#[derive(Clone, Debug, PartialEq)]
pub struct Georeference {
	/// Width and height of a pixel, in the units of the projection. The height is
	/// negative when the first row is the northernmost.
	pub pixel_size: (f64, f64),
	/// Outer corner of the first pixel.
	pub origin: (f64, f64),
	/// Name of the datum, such as `RGF93`.
	pub datum: String,
	/// Name of the projection, such as `LMCC46Z5` or `EPSG:2948`.
	pub projection: String,
}

impl Georeference {
	/// The EPSG code, if the projection is given as one.
	///
	/// Many files carry a name of the ER Mapper software instead, which this
	/// crate does not translate.
	#[must_use]
	pub fn epsg(&self) -> Option<u32> {
		self.projection.strip_prefix("EPSG:")?.trim().parse().ok()
	}
}

/// The subbands that double the resolution once.
#[derive(Debug)]
pub(crate) struct Level {
	pub width: u32,
	pub height: u32,
	/// Quantisation step of each channel.
	pub steps: Vec<u32>,
	/// Number of this level's first block in the index.
	pub first_block: usize,
}

impl Level {
	pub fn blocks_x(&self) -> u32 {
		self.width.div_ceil(BLOCK)
	}
}

#[derive(Debug)]
pub(crate) struct Header {
	pub width: u32,
	pub height: u32,
	pub channels: usize,
	pub yuv: bool,
	/// From the coarsest to the finest.
	pub levels: Vec<Level>,
	pub georeference: Georeference,
	/// Offsets of the blocks from the start of the source, and the end of the last one.
	pub blocks: Vec<u64>,
}

fn be16(bytes: &[u8], at: usize) -> u16 {
	u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) fn be32(bytes: &[u8], at: usize) -> u32 {
	u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8]) -> u64 {
	bytes.iter().rev().fold(0, |value, &byte| value << 8 | u64::from(byte))
}

fn text(bytes: &[u8]) -> String {
	let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
	String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

impl Header {
	/// Reads the header and the index of the raster that starts at `start`, and
	/// checks both. Nothing is allocated for a size that the source can't back.
	pub fn read(reader: &dyn ReadAt, start: u64, size: u64) -> Result<Header> {
		let available = size - start;
		ensure!(available >= HEADER_SIZE as u64, "too short for an ECW header");
		let mut fixed = [0; HEADER_SIZE];
		reader.read_exact_at(&mut fixed, start)?;
		ensure!(fixed[0] == 0x65, "not an ECW file");

		let (version, format, level_count) = (fixed[1], fixed[3], fixed[4]);
		ensure!(version == 2, "ECW version {version} is not supported, only version 2");
		let channels = be16(&fixed, 14);
		let supported = match channels {
			1 => format <= 2,
			3 => format == 2 || format == 3,
			_ => (3..=MAX_CHANNELS).contains(&channels) && format == 3,
		};
		ensure!(
			supported,
			"ECW colour format {format} with {channels} bands is not supported"
		);
		ensure!(
			fixed[2] == 1 && fixed[5] == 4 && be16(&fixed, 16) == 1,
			"this variant of ECW is not supported"
		);
		ensure!(
			u32::from(be16(&fixed, 18)) == BLOCK && u32::from(be16(&fixed, 20)) == BLOCK,
			"ECW blocks of another size than {BLOCK}x{BLOCK} are not supported"
		);
		ensure!(
			(1..=MAX_LEVELS).contains(&level_count),
			"ECW with {level_count} levels is not supported"
		);
		let (width, height) = (be32(&fixed, 6), be32(&fixed, 10));
		let limit = i32::MAX.unsigned_abs();
		ensure!(
			(1..=limit).contains(&width) && (1..=limit).contains(&height),
			"invalid image size {width}x{height}"
		);

		let channels = usize::from(channels);
		let entry_size = 9 + 4 * channels;
		let table_size = entry_size * usize::from(level_count);
		// The table, the length of the index and its flag.
		let mut table = vec![0; table_size + 5];
		ensure!(
			available >= (HEADER_SIZE + table.len()) as u64,
			"the ECW header is incomplete"
		);
		reader.read_exact_at(&mut table, start + HEADER_SIZE as u64)?;

		let mut levels = vec![];
		let mut block_count = 0u64;
		for (i, entry) in table[..table_size].chunks_exact(entry_size).enumerate() {
			// Each level has half the size of the next one, rounded up.
			let shift = usize::from(level_count) - i;
			let half = |size: u32| u32::try_from((u64::from(size) + (1 << shift) - 1) >> shift);
			let level = Level {
				width: half(width)?,
				height: half(height)?,
				steps: (0..channels).map(|c| be32(entry, 9 + 4 * c)).collect(),
				first_block: usize::try_from(block_count)?,
			};
			ensure!(
				usize::from(entry[0]) == i
					&& be32(entry, 1) == level.width
					&& be32(entry, 5) == level.height
					&& !level.steps.contains(&0),
				"level {i} of the ECW header is invalid"
			);
			block_count += u64::from(level.blocks_x()) * u64::from(level.height.div_ceil(BLOCK));
			levels.push(level);
		}

		let blocks = read_index(
			reader,
			start + (HEADER_SIZE + table_size) as u64,
			size,
			block_count,
			&table[table_size..],
		)?;

		let double = |at: usize| f64::from_bits(le64(&fixed[at..at + 8]));
		Ok(Header {
			width,
			height,
			channels,
			yuv: channels == 3 && format == 2,
			levels,
			georeference: Georeference {
				pixel_size: (double(25), double(33)),
				origin: (double(41), double(49)),
				datum: text(&fixed[57..73]),
				projection: text(&fixed[73..89]),
			},
			blocks,
		})
	}

	/// Where the raster ends in the source.
	pub fn end(&self) -> u64 {
		self.blocks[self.blocks.len() - 1]
	}
}

/// Reads the offsets of the blocks. `prefix` holds the length of the index and
/// its flag, which start at `start`.
fn read_index(reader: &dyn ReadAt, start: u64, size: u64, block_count: u64, prefix: &[u8]) -> Result<Vec<u64>> {
	let index_size = u64::from(be32(prefix, 0));
	// The length includes the flag.
	let data_start = start + 4 + index_size;
	ensure!(
		index_size == 1 + 8 * (block_count + 1) && prefix[4] == 1 && data_start <= size,
		"the ECW block index is invalid"
	);
	let mut index = vec![0; usize::try_from(index_size - 1)?];
	reader.read_exact_at(&mut index, start + 5)?;
	let blocks = index
		.as_chunks()
		.0
		.iter()
		.map(|&bytes| {
			data_start
				.checked_add(u64::from_le_bytes(bytes))
				.filter(|&end| end <= size)
		})
		.collect::<Option<Vec<u64>>>()
		.context("the ECW block index points outside the file")?;
	ensure!(
		blocks[0] == data_start && blocks.is_sorted_by(|a, b| a < b),
		"the ECW block index is not in order"
	);
	Ok(blocks)
}
