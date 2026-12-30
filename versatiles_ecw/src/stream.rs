//! Decoding a stream: the quantised coefficients of one subband in one block.
//!
//! The first byte of a stream is its mode. In the modes [`HUFFMAN`] and
//! [`RUN_LENGTH`], coefficients are words: the bit `0x8000` marks a run of zeros
//! whose length is in the lower 14 bits, otherwise these are the magnitude and
//! `0x4000` is the sign.

use anyhow::{Context, Result, bail, ensure};

const HUFFMAN: u8 = 2;
const RANGE: u8 = 3;
const EMPTY: u8 = 5;
const RUN_LENGTH: u8 = 6;

const RUN: u16 = 0x8000;
const NEGATIVE: u16 = 0x4000;
const MAGNITUDE: u16 = 0x3fff;
/// Words from here on mean nothing. The first one marks a branch in the tree.
const INVALID: u16 = 0xc000;
const BRANCH: u16 = 0xffff;

/// Writes the words of a stream into a block that is zero at first.
struct Writer<'a> {
	coefficients: &'a mut [i16],
	position: usize,
}

impl Writer<'_> {
	fn push(&mut self, word: u16) -> Result<()> {
		let magnitude = word & MAGNITUDE;
		if word & RUN == 0 {
			let slot = self
				.coefficients
				.get_mut(self.position)
				.context("an ECW stream has too many coefficients")?;
			*slot = value(word);
			self.position += 1;
		} else {
			let run = usize::from(magnitude);
			ensure!(
				run > 0 && run <= self.coefficients.len() - self.position,
				"an ECW stream has an invalid run of zeros"
			);
			self.position += run;
		}
		Ok(())
	}

	fn is_full(&self) -> bool {
		self.position == self.coefficients.len()
	}
}

/// The coefficient that a word stands for, which is zero for a run.
fn value(word: u16) -> i16 {
	let magnitude = (word & MAGNITUDE).cast_signed();
	if word & RUN != 0 {
		0
	} else if word & NEGATIVE != 0 {
		-magnitude
	} else {
		magnitude
	}
}

#[derive(Clone, Copy, Default)]
struct Node {
	/// The word of a leaf, or [`BRANCH`]. The child for a 0 follows its branch.
	word: u16,
	/// Position of the child for a 1.
	one: u16,
}

/// What the next 8 bits of a stream lead to.
#[derive(Clone, Copy, Default)]
struct Prefix {
	node: u16,
	bits: u8,
}

/// Decodes streams, and keeps its tables between them.
pub(crate) struct StreamDecoder {
	nodes: Vec<Node>,
	open: Vec<usize>,
	prefixes: [Prefix; 256],
}

impl StreamDecoder {
	pub fn new() -> Self {
		StreamDecoder {
			nodes: vec![],
			open: vec![],
			prefixes: [Prefix::default(); 256],
		}
	}

	/// Decodes a stream into `coefficients`, row by row.
	///
	/// Returns `false` if the stream is marked as empty. The coefficients are
	/// zero then, but a stream of zeros is not the same: it changes the rounding.
	pub fn decode(&mut self, stream: &[u8], coefficients: &mut [i16]) -> Result<bool> {
		coefficients.fill(0);
		let (&mode, data) = stream.split_first().context("an ECW stream is missing")?;
		match mode {
			HUFFMAN => self.decode_huffman(data, coefficients)?,
			RANGE => decode_range(data, coefficients)?,
			RUN_LENGTH => decode_run_length(data, coefficients)?,
			EMPTY => {
				ensure!(data.is_empty(), "an empty ECW stream contains data");
				return Ok(false);
			}
			_ => bail!("ECW coding mode {mode} is not supported"),
		}
		Ok(true)
	}

	/// Reads the tree, which is stored depth first, and returns what follows it.
	fn read_tree<'a>(&mut self, data: &'a [u8]) -> Result<&'a [u8]> {
		let (count, mut data) = data.split_first_chunk().context("an ECW code tree is missing")?;
		let count = usize::from(u16::from_le_bytes(*count));
		ensure!(count % 2 == 1 && count <= data.len(), "an ECW code tree is invalid");
		self.nodes.clear();
		// Branches whose child for a 0 is not complete yet.
		self.open.clear();
		for i in 0..count {
			let (&mark, rest) = data.split_first().context("an ECW code tree is incomplete")?;
			data = rest;
			if mark == 0 {
				self.open.push(i);
				self.nodes.push(Node { word: BRANCH, one: 0 });
				continue;
			}
			let word = if mark == 0x80 {
				let (word, rest) = data.split_first_chunk().context("an ECW code tree is incomplete")?;
				data = rest;
				u16::from_le_bytes(*word)
			} else {
				let kind = mark >> 4;
				ensure!((4..=6).contains(&kind), "an ECW code tree has an invalid symbol");
				u16::from(kind - 4) << 14 | u16::from(mark & 15)
			};
			ensure!(word < INVALID && word != RUN, "an ECW code tree has an invalid symbol");
			self.nodes.push(Node { word, one: 0 });
			if let Some(branch) = self.open.pop() {
				self.nodes[branch].one = u16::try_from(i + 1)?;
			} else {
				ensure!(i + 1 == count, "an ECW code tree is invalid");
				return Ok(data);
			}
		}
		bail!("an ECW code tree is incomplete")
	}

	fn step(&self, node: u16, bit: bool) -> u16 {
		if bit {
			self.nodes[usize::from(node)].one
		} else {
			node + 1
		}
	}

	fn is_branch(&self, node: u16) -> bool {
		self.nodes[usize::from(node)].word == BRANCH
	}

	fn fill_prefixes(&mut self) {
		for key in 0..=u8::MAX {
			let mut prefix = Prefix::default();
			while prefix.bits < 8 && self.is_branch(prefix.node) {
				prefix.node = self.step(prefix.node, key >> prefix.bits & 1 == 1);
				prefix.bits += 1;
			}
			self.prefixes[usize::from(key)] = prefix;
		}
	}

	fn decode_huffman(&mut self, data: &[u8], coefficients: &mut [i16]) -> Result<()> {
		let mut data = self.read_tree(data)?;
		if let [leaf] = self.nodes[..] {
			// A single symbol needs no bits.
			let run = usize::from(leaf.word & MAGNITUDE);
			ensure!(
				data.len() <= 1 && (leaf.word & RUN == 0 || coefficients.len().is_multiple_of(run)),
				"an ECW stream of a single symbol is invalid"
			);
			coefficients.fill(value(leaf.word));
			return Ok(());
		}
		self.fill_prefixes();

		let mut writer = Writer {
			coefficients,
			position: 0,
		};
		let (mut buffer, mut bits) = (0u64, 0u32);
		while !writer.is_full() {
			if bits < 32 {
				if let Some((bytes, rest)) = data.split_first_chunk() {
					buffer |= u64::from(u32::from_le_bytes(*bytes)) << bits;
					bits += 32;
					data = rest;
				} else {
					while let Some((&byte, rest)) = data.split_first() {
						buffer |= u64::from(byte) << bits;
						bits += 8;
						data = rest;
					}
				}
			}
			let mut node = 0;
			if bits >= 8 {
				let prefix = self.prefixes[usize::from(buffer.to_le_bytes()[0])];
				node = prefix.node;
				buffer >>= prefix.bits;
				bits -= u32::from(prefix.bits);
			}
			while self.is_branch(node) {
				if bits == 0 {
					let (&byte, rest) = data.split_first().context("an ECW stream is incomplete")?;
					buffer = u64::from(byte);
					bits = 8;
					data = rest;
				}
				node = self.step(node, buffer & 1 == 1);
				buffer >>= 1;
				bits -= 1;
			}
			writer.push(self.nodes[usize::from(node)].word)?;
		}
		// Some encoders append one arbitrary byte.
		ensure!(
			data.len() + (bits / 8) as usize <= 1,
			"an ECW stream continues after its last coefficient"
		);
		Ok(())
	}
}

fn decode_run_length(data: &[u8], coefficients: &mut [i16]) -> Result<()> {
	let (words, rest) = data.as_chunks();
	ensure!(rest.is_empty(), "an ECW stream ends within a coefficient");
	let mut writer = Writer {
		coefficients,
		position: 0,
	};
	for word in words {
		let word = u16::from_le_bytes(*word);
		ensure!(word < INVALID, "an ECW stream has an invalid coefficient");
		writer.push(word)?;
	}
	ensure!(writer.is_full(), "an ECW stream is incomplete");
	Ok(())
}

const RANGE_TOTAL: u16 = 4096;
/// All bytes, and the symbol that ends the stream.
const RANGE_SYMBOLS: u16 = 257;
const RANGE_END: usize = 256;

/// The adaptive frequencies of the range coder.
struct RangeModel {
	counts: [u16; RANGE_SYMBOLS as usize],
	/// Sums of the counts before each symbol, as of the last rebuild.
	bounds: [u16; RANGE_SYMBOLS as usize + 1],
	batch: u16,
	left: u16,
	increment: u16,
	extra: u16,
}

impl RangeModel {
	fn new() -> Self {
		let mut counts = [RANGE_TOTAL / RANGE_SYMBOLS; RANGE_SYMBOLS as usize];
		for count in &mut counts[..usize::from(RANGE_TOTAL % RANGE_SYMBOLS)] {
			*count += 1;
		}
		let mut model = RangeModel {
			counts,
			bounds: [0; RANGE_SYMBOLS as usize + 1],
			batch: 18,
			left: 0,
			increment: 0,
			extra: 0,
		};
		model.rebuild();
		model
	}

	fn rebuild(&mut self) {
		let (mut total, mut available) = (0, RANGE_TOTAL);
		for (count, bound) in self.counts.iter_mut().zip(&mut self.bounds) {
			*bound = total;
			total += *count;
			*count = *count >> 1 | 1;
			available -= *count;
		}
		self.bounds[usize::from(RANGE_SYMBOLS)] = total;
		self.batch = (2 * self.batch).min(2000);
		self.left = self.batch;
		self.increment = available / self.batch;
		self.extra = available % self.batch;
	}

	/// Counts a symbol. The first one of a new batch was still read with the
	/// previous bounds.
	fn count(&mut self, symbol: usize) {
		if self.left == 0 {
			self.rebuild();
		}
		self.counts[symbol] += self.increment + u16::from(self.left <= self.extra);
		self.left -= 1;
	}
}

fn decode_range(data: &[u8], coefficients: &mut [i16]) -> Result<()> {
	// The last three bytes are the length, including the leading zero and themselves.
	ensure!(data.len() >= 5 && data[0] == 0, "an ECW range stream is invalid");
	let length = &data[data.len() - 3..];
	let length = usize::from(length[0]) << 16 | usize::from(length[1]) << 8 | usize::from(length[2]);
	ensure!(length == data.len(), "an ECW range stream has an invalid length");

	let mut code = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) >> 1;
	let mut width = 1u32 << 31;
	let mut position = 5;
	let mut model = RangeModel::new();
	let mut renormalize = |code: &mut u32, width: &mut u32| -> Result<()> {
		while *width <= 1 << 23 {
			let byte = *data.get(position).context("an ECW range stream is incomplete")?;
			*code = *code << 8 | u32::from(data[position - 1] & 1) << 7 | u32::from(byte >> 1);
			*width <<= 8;
			position += 1;
		}
		Ok(())
	};
	let mut next = |code: &mut u32, width: &mut u32| -> Result<usize> {
		renormalize(code, width)?;
		let unit = *width / u32::from(RANGE_TOTAL);
		let start = |symbol: usize| unit * u32::from(model.bounds[symbol]);
		let symbol = model.bounds[1..=RANGE_END].partition_point(|&bound| unit * u32::from(bound) <= *code);
		*code -= start(symbol);
		if symbol == RANGE_END {
			*width -= start(symbol);
		} else {
			*width = start(symbol + 1) - start(symbol);
			model.count(symbol);
		}
		Ok(symbol)
	};

	for coefficient in coefficients {
		let bytes = [next(&mut code, &mut width)?, next(&mut code, &mut width)?];
		let [Ok(low), Ok(high)] = bytes.map(u8::try_from) else {
			bail!("an ECW range stream ends too early");
		};
		*coefficient = i16::from_le_bytes([low, high]);
	}
	ensure!(
		next(&mut code, &mut width)? == RANGE_END,
		"an ECW range stream continues after its last coefficient"
	);
	renormalize(&mut code, &mut width)?;
	ensure!(position == data.len(), "an ECW range stream has unused bytes");
	Ok(())
}
