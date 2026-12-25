//! How far a resumable conversion has come.

use anyhow::{Context, Result, ensure};
use versatiles_core::{
	Blob, ByteRange, TileCoord,
	io::{ValueReader, ValueReaderSlice, ValueWriter, ValueWriterBlob},
};

use super::super::types::BlockIndex;

/// Changes with the format of the journal.
const MAGIC: &[u8] = b"versatiles-journal-1";

/// What is finished, and what the output file holds of it.
///
/// Written only after the output is synced, so everything it lists is really
/// there. The output may be longer; what is behind `output_length` is cut off.
#[derive(Clone, Debug, PartialEq)]
pub struct Journal {
	/// The number of finished steps, each one block of the output.
	pub steps: usize,
	/// The valid length of the output file.
	pub output_length: u64,
	/// The finished blocks. A step without tiles has none.
	pub blocks: BlockIndex,
	/// The tiles of the next step that are written already.
	pub partial: Option<PartialBlock>,
	/// The other files that are needed, with their valid lengths.
	pub files: Vec<(String, u64)>,
}

/// A block of which some tiles are written.
///
/// The tiles of a block can be in any order in the file, so nothing has to be
/// written again.
#[derive(Clone, Debug, PartialEq)]
pub struct PartialBlock {
	/// Where the block starts in the output.
	pub offset: u64,
	/// The tiles, with their ranges relative to `offset`.
	pub tiles: Vec<(TileCoord, ByteRange)>,
}

impl Journal {
	pub fn encode(&self) -> Result<Vec<u8>> {
		let mut writer = ValueWriterBlob::new_be();
		writer.write_slice(MAGIC)?;
		writer.write_u64(u64::try_from(self.steps)?)?;
		writer.write_u64(self.output_length)?;
		let blocks = self.blocks.to_blob()?;
		writer.write_u64(blocks.len())?;
		writer.write_blob(&blocks)?;
		if let Some(partial) = &self.partial {
			writer.write_u8(1)?;
			writer.write_u64(partial.offset)?;
			writer.write_u64(u64::try_from(partial.tiles.len())?)?;
			for (coord, range) in &partial.tiles {
				writer.write_u8(coord.level)?;
				writer.write_u32(coord.x)?;
				writer.write_u32(coord.y)?;
				writer.write_range(range)?;
			}
		} else {
			writer.write_u8(0)?;
		}
		writer.write_u64(u64::try_from(self.files.len())?)?;
		for (name, length) in &self.files {
			writer.write_u64(u64::try_from(name.len())?)?;
			writer.write_string(name)?;
			writer.write_u64(*length)?;
		}
		let mut bytes = writer.into_blob().into_vec();
		let checksum = fingerprint(&bytes);
		bytes.extend(checksum.to_be_bytes());
		Ok(bytes)
	}

	pub fn decode(bytes: &[u8]) -> Result<Self> {
		let (content, checksum) = bytes.split_last_chunk::<8>().context("the journal is too short")?;
		ensure!(
			fingerprint(content) == u64::from_be_bytes(*checksum),
			"the journal is damaged"
		);
		let content = content.strip_prefix(MAGIC).context("the journal has another format")?;
		let mut reader = ValueReaderSlice::new_be(content);
		let steps = usize::try_from(reader.read_u64()?)?;
		let output_length = reader.read_u64()?;
		let blocks_length = reader.read_u64()?;
		// `from_blob` gets an empty blob as well, which is an empty index.
		let blocks = if blocks_length == 0 {
			Blob::new_empty()
		} else {
			reader.read_blob(blocks_length)?
		};
		let blocks = BlockIndex::from_blob(&blocks)?;
		let partial = if reader.read_u8()? == 1 {
			let offset = reader.read_u64()?;
			let mut tiles = Vec::new();
			for _ in 0..reader.read_u64()? {
				let (level, x, y) = (reader.read_u8()?, reader.read_u32()?, reader.read_u32()?);
				tiles.push((TileCoord::new(level, x, y)?, reader.read_range()?));
			}
			Some(PartialBlock { offset, tiles })
		} else {
			None
		};
		let mut files = Vec::new();
		for _ in 0..reader.read_u64()? {
			let length = reader.read_u64()?;
			files.push((reader.read_string(length)?, reader.read_u64()?));
		}
		Ok(Self {
			steps,
			output_length,
			blocks,
			partial,
			files,
		})
	}
}

/// FNV-1a. Unlike the hashes of the standard library, it is the same in every
/// build, so that another build of the same version can continue.
pub fn fingerprint(bytes: &[u8]) -> u64 {
	Fingerprint::default().add(bytes).0
}

/// [`fingerprint`] of what is written to it, for text that would be too long to
/// keep.
pub struct Fingerprint(pub u64);

impl Default for Fingerprint {
	fn default() -> Self {
		Self(0xcbf2_9ce4_8422_2325)
	}
}

impl Fingerprint {
	fn add(self, bytes: &[u8]) -> Self {
		Self(bytes.iter().fold(self.0, |hash, byte| {
			(hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
		}))
	}
}

impl std::fmt::Write for Fingerprint {
	fn write_str(&mut self, text: &str) -> std::fmt::Result {
		self.0 = Self(self.0).add(text.as_bytes()).0;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::TileBBox;

	use super::{super::super::types::BlockDefinition, *};

	fn journal() -> Result<Journal> {
		let mut blocks = BlockIndex::new_empty();
		let mut block = BlockDefinition::new(&TileBBox::from_min_and_max(9, 256, 0, 300, 12)?)?;
		block.set_tiles_range(ByteRange::new(100, 1000));
		block.set_index_range(ByteRange::new(1100, 50));
		blocks.insert_block(block);
		Ok(Journal {
			steps: 3,
			output_length: 1200,
			blocks,
			partial: Some(PartialBlock {
				offset: 1150,
				tiles: vec![(TileCoord::new(9, 1, 2)?, ByteRange::new(0, 50))],
			}),
			files: vec![("buffer/7".to_string(), 99)],
		})
	}

	#[test]
	fn a_journal_survives_being_saved() -> Result<()> {
		let mut journal = journal()?;
		assert_eq!(Journal::decode(&journal.encode()?)?, journal);
		journal.partial = None;
		journal.files = Vec::new();
		journal.blocks = BlockIndex::new_empty();
		assert_eq!(Journal::decode(&journal.encode()?)?, journal);
		Ok(())
	}

	#[test]
	fn a_damaged_journal_is_refused() -> Result<()> {
		let bytes = journal()?.encode()?;
		for index in 0..bytes.len() {
			let mut damaged = bytes.clone();
			damaged[index] ^= 1;
			assert!(Journal::decode(&damaged).is_err(), "byte {index}");
			assert!(Journal::decode(&bytes[..index]).is_err(), "cut at {index}");
		}
		Ok(())
	}
}
