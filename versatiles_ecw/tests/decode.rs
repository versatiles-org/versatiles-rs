//! Decodes small ECW files that are built here.
//!
//! The expected pixels and checksums come from the C decoder that this crate
//! follows, which decodes the same files.

use std::path::Path;

use anyhow::Result;
use versatiles_ecw::{Area, Ecw, Raster};

const EMPTY: &[u8] = &[5];

/// A file: its header fields, and for each level the streams of its blocks.
struct Image {
	width: u32,
	height: u32,
	bands: u16,
	/// Quantisation step of each level.
	steps: Vec<u32>,
	levels: Vec<Vec<Vec<Vec<u8>>>>,
}

impl Image {
	/// A greyscale image with a single block.
	fn single(width: u32, height: u32, streams: [&[u8]; 4]) -> Image {
		Image {
			width,
			height,
			bands: 1,
			steps: vec![1],
			levels: vec![vec![streams.map(<[u8]>::to_vec).to_vec()]],
		}
	}

	fn encode(&self) -> Vec<u8> {
		let format = match self.bands {
			1 => 1,
			3 => 2,
			_ => 3,
		};
		let count = u8::try_from(self.levels.len()).unwrap();
		let mut file = vec![0x65, 2, 1, format, count, 4];
		file.extend(self.width.to_be_bytes());
		file.extend(self.height.to_be_bytes());
		for value in [self.bands, 1, 64, 64, 4] {
			file.extend(value.to_be_bytes());
		}
		file.push(1);
		for value in [0.5, -0.5, 1000.0, 2000.0f64] {
			file.extend(value.to_le_bytes());
		}
		file.extend(b"WGS84\0\0\0\0\0\0\0\0\0\0\0EPSG:3857\0\0\0\0\0\0\0");

		let (mut body, mut index) = (vec![], vec![0u64]);
		for ((i, blocks), step) in (0..).zip(&self.levels).zip(&self.steps) {
			file.push(i);
			file.extend(self.width.div_ceil(1 << (count - i)).to_be_bytes());
			file.extend(self.height.div_ceil(1 << (count - i)).to_be_bytes());
			for _ in 0..self.bands {
				file.extend(step.to_be_bytes());
			}
			for streams in blocks {
				let mut end = 0;
				for stream in &streams[..streams.len() - 1] {
					end += u32::try_from(stream.len()).unwrap();
					body.extend(end.to_be_bytes());
				}
				body.extend(streams.concat());
				index.push(body.len() as u64);
			}
		}
		file.extend(u32::try_from(1 + 8 * index.len()).unwrap().to_be_bytes());
		file.push(1);
		file.extend(index.iter().flat_map(|offset| offset.to_le_bytes()));
		file.extend(body);
		file
	}
}

fn run_length(words: &[u16]) -> Vec<u8> {
	let words = words.iter().flat_map(|word| word.to_le_bytes());
	std::iter::once(6).chain(words).collect()
}

fn hex(text: &str) -> Vec<u8> {
	let digits: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
	digits
		.chunks(2)
		.map(|pair| u8::from_str_radix(&pair.iter().collect::<String>(), 16).unwrap())
		.collect()
}

fn read_all(raster: &Raster, reduction: usize, bands: &[usize]) -> Result<Vec<u8>> {
	let (width, height) = raster.size(reduction).unwrap();
	let area = Area {
		x: 0,
		y: 0,
		width,
		height,
	};
	raster.read(reduction, area, bands)
}

fn decode(file: Vec<u8>, bands: &[usize]) -> Result<Vec<u8>> {
	read_all(&Ecw::from_reader(file)?.rasters()[0], 0, bands)
}

/// The full error message of a greyscale image that can't be decoded.
fn error(file: Vec<u8>) -> String {
	format!("{:#}", decode(file, &[1]).unwrap_err())
}

fn mixed() -> Image {
	Image::single(3, 3, [&run_length(&[40, 52, 60, 72]), &[2, 1, 0, 0x44], EMPTY, EMPTY])
}

const MIXED_PIXELS: [u8; 9] = [36, 42, 48, 54, 60, 66, 56, 62, 68];

/// A generator of repeatable noise.
struct Noise(u32);

impl Noise {
	fn next(&mut self, limit: u32) -> u32 {
		self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
		(self.0 >> 8) % limit
	}

	/// Coefficients as runs and literals, as the run-length mode stores them.
	fn stream(&mut self, size: u32, coarsest: bool) -> Vec<u8> {
		if !coarsest && self.next(2) == 0 {
			return EMPTY.to_vec();
		}
		let mut words = vec![];
		let mut left = size;
		while left > 0 {
			if !coarsest && self.next(3) == 0 {
				let run = 1 + self.next(left.min(200));
				words.push(0x8000 | u16::try_from(run).unwrap());
				left -= run;
			} else {
				let value = u16::try_from(if coarsest { 60 + self.next(100) } else { self.next(12) }).unwrap();
				let sign = if !coarsest && self.next(2) == 0 { 0x4000 } else { 0 };
				words.push(value | sign);
				left -= 1;
			}
		}
		run_length(&words)
	}

	/// An image with three levels, whose blocks have details in random subbands.
	fn image(&mut self, bands: u16, step: u32) -> Image {
		let (width, height) = (397u32, 283u32);
		let levels = (0..3)
			.map(|i| {
				let (width, height) = (width.div_ceil(8 >> i), height.div_ceil(8 >> i));
				let mut blocks = vec![];
				for y in (0..height).step_by(64) {
					for x in (0..width).step_by(64) {
						let size = (width - x).min(64) * (height - y).min(64);
						let first = u32::from(i > 0);
						let streams = (0..bands).flat_map(|_| first..4);
						blocks.push(streams.map(|band| self.stream(size, band == 0)).collect());
					}
				}
				blocks
			})
			.collect();
		Image {
			width,
			height,
			bands,
			steps: vec![1, step, step],
			levels,
		}
	}
}

/// FNV-1a, to compare whole images.
fn checksum(bytes: &[u8]) -> u64 {
	bytes.iter().fold(0xcbf29ce484222325, |hash, &byte| {
		(hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
	})
}

#[test]
fn decodes_a_small_image() -> Result<()> {
	assert_eq!(decode(mixed().encode(), &[1])?, MIXED_PIXELS);
	Ok(())
}

#[test]
fn reads_the_georeference() -> Result<()> {
	let ecw = Ecw::from_reader(mixed().encode())?;
	let raster = &ecw.rasters()[0];
	assert_eq!(raster.georeference().datum, "WGS84");
	assert_eq!(raster.georeference().epsg(), Some(3857));
	assert_eq!(raster.geo_transform(0), [1000.0, 0.5, 0.0, 2000.0, 0.0, -0.5]);
	// The centre of the first pixel stays at 1000.25, 1999.75.
	assert_eq!(raster.geo_transform(1), [999.75, 1.0, 0.0, 2000.25, 0.0, -1.0]);
	assert_eq!(raster.size(1), Some((2, 2)));
	assert_eq!(raster.size(2), None);
	Ok(())
}

#[test]
fn selects_bands() -> Result<()> {
	let streams = [7, 28, 47, 98, 164].map(|value| [run_length(&[value]), EMPTY.into(), EMPTY.into(), EMPTY.into()]);
	let file = Image {
		width: 2,
		height: 2,
		bands: 5,
		steps: vec![1],
		levels: vec![vec![streams.concat()]],
	}
	.encode();
	assert_eq!(decode(file.clone(), &[1, 2, 3])?, [7, 28, 47].repeat(4));
	assert_eq!(decode(file.clone(), &[4, 2, 5, 2])?, [98, 28, 164, 28].repeat(4));
	assert!(decode(file.clone(), &[6]).is_err());
	assert!(decode(file.clone(), &[0]).is_err());
	assert!(decode(file, &[]).is_err());
	Ok(())
}

#[test]
fn reads_several_rasters() -> Result<()> {
	let second = Image::single(1, 1, [&run_length(&[73]), EMPTY, EMPTY, EMPTY]);
	let file = [mixed().encode(), second.encode()].concat();
	let ecw = Ecw::from_reader(file.clone())?;
	assert_eq!(ecw.rasters().len(), 2);
	assert_eq!(read_all(&ecw.rasters()[0], 0, &[1])?, MIXED_PIXELS);
	assert_eq!(read_all(&ecw.rasters()[1], 0, &[1])?, [73]);
	assert!(Ecw::from_reader(file[..file.len() - 1].to_vec()).is_err());
	Ok(())
}

#[test]
fn decodes_range_streams() -> Result<()> {
	// Both streams hold the same coefficients.
	let range = hex(
		"03 0000000200fd300001d8156d13eb7628b8200001a6b09ebd0184fc27
	                 80b4dc9dde3300015c48e80a76ef9c7ec720efbcbe9b47e3000037",
	);
	let literals = run_length(&[0, 2, 254, 256, 0x4009, 23, 111, 30].repeat(4));
	let [range, literals] =
		[range, literals].map(|stream| decode(Image::single(16, 8, [&stream, EMPTY, EMPTY, EMPTY]).encode(), &[1]));
	assert_eq!(range?, literals?);

	let zeros = [vec![3], vec![0; 157], hex("27dd0000a2")].concat();
	let pixels = decode(Image::single(128, 128, [&zeros, EMPTY, EMPTY, EMPTY]).encode(), &[1])?;
	assert_eq!(pixels, vec![0; 128 * 128]);
	Ok(())
}

/// Compares checksums of the pixels that the C decoder returns for these files.
/// Set `ECW_TEST_FOLDER` to a folder to get the files.
#[test]
fn matches_the_reference_decoder() -> Result<()> {
	// The step of 1000 needs 64-bit arithmetic.
	let images = [(1, 1), (3, 2), (4, 3), (1, 1000)];
	let mut checksums = vec![];
	for (bands, step) in images {
		let file = Noise(u32::from(bands) + step).image(bands, step).encode();
		if let Some(folder) = std::env::var_os("ECW_TEST_FOLDER") {
			std::fs::write(Path::new(&folder).join(format!("{bands}-{step}.ecw")), &file)?;
		}
		let selected: &[usize] = if bands == 1 { &[1] } else { &[1, 2, 3] };
		checksums.push(format!("{:016x}", checksum(&decode(file, selected)?)));
	}
	assert_eq!(
		checksums,
		[
			"fb76c60e40e51c78",
			"574d5471ece876c1",
			"c458a93b4f71e805",
			"ea4584be9bb5433c"
		]
	);
	Ok(())
}

#[test]
fn an_area_is_a_part_of_the_whole() -> Result<()> {
	for bands in [1, 3, 5] {
		let ecw = Ecw::from_reader(Noise(7).image(bands, 2).encode())?;
		let raster = &ecw.rasters()[0];
		let mut noise = Noise(8);
		for reduction in 0..=raster.max_reduction() {
			let (width, height) = raster.size(reduction).unwrap();
			let whole = read_all(raster, reduction, &[1])?;
			for _ in 0..60 {
				let (x, y) = (noise.next(width), noise.next(height));
				let area = Area {
					x,
					y,
					width: 1 + noise.next((width - x).min(150)),
					height: 1 + noise.next((height - y).min(150)),
				};
				let expected: Vec<u8> = (y..y + area.height)
					.flat_map(|y| {
						let start = (y * width + x) as usize;
						&whole[start..start + area.width as usize]
					})
					.copied()
					.collect();
				assert!(
					raster.read(reduction, area, &[1])? == expected,
					"{area:?} at reduction {reduction}"
				);
			}
		}
	}
	Ok(())
}

#[test]
fn reduced_images_keep_the_brightness() -> Result<()> {
	// Without details, every resolution shows the same.
	let image = Image {
		width: 9,
		height: 7,
		bands: 1,
		steps: vec![2, 1],
		levels: vec![
			vec![
				[&run_length(&[50; 6])[..], EMPTY, EMPTY, EMPTY]
					.map(<[u8]>::to_vec)
					.to_vec(),
			],
			vec![vec![EMPTY.to_vec(); 3]],
		],
	};
	let ecw = Ecw::from_reader(image.encode())?;
	for (reduction, pixels) in [(0, 63), (1, 20), (2, 6)] {
		assert_eq!(read_all(&ecw.rasters()[0], reduction, &[1])?, vec![100; pixels]);
	}
	Ok(())
}

#[test]
fn rejects_areas_outside_the_image() -> Result<()> {
	let ecw = Ecw::from_reader(mixed().encode())?;
	for (x, y, width, height) in [
		(0, 0, 4, 1),
		(0, 0, 1, 4),
		(3, 0, 1, 1),
		(1, 1, 0, 1),
		(2, 2, u32::MAX, 1),
	] {
		let area = Area { x, y, width, height };
		assert!(ecw.rasters()[0].read(0, area, &[1]).is_err(), "{area:?}");
	}
	Ok(())
}

#[test]
fn rejects_incomplete_and_foreign_files() {
	let file = mixed().encode();
	for length in 0..file.len() {
		assert!(Ecw::from_reader(file[..length].to_vec()).is_err(), "{length} bytes");
	}
	assert!(error(vec![b'I'; 200]).contains("not an ECW file"));
	assert!(Ecw::from_reader([file.clone(), vec![0]].concat()).is_err());
	let mut version_3 = file;
	version_3[1] = 3;
	assert!(error(version_3).contains("version 3 is not supported"));
}

#[test]
fn rejects_damaged_headers() {
	let file = mixed().encode();
	// Width, size and step of the level, length and offsets of the index.
	for (position, value) in [(6, 0u32), (90, 3), (98, 0), (102, u32::MAX), (107, 1), (115, u32::MAX)] {
		let mut file = file.clone();
		file[position..position + 4].copy_from_slice(&value.to_be_bytes());
		assert!(Ecw::from_reader(file).is_err(), "at {position}");
	}
	// The list of streams at the start of the block.
	let mut file = file;
	file[123..127].fill(0xff);
	assert!(error(file).contains("block 0,0 of level 0 is damaged"));
}

#[test]
fn rejects_damaged_streams() {
	for (stream, message) in [
		("05 00", "contains data"),
		("04", "mode 4 is not supported"),
		// Runs of zeros: none, too many, and coefficients after the last one.
		("06 0080", "invalid run"),
		("06 0580", "invalid run"),
		("06 0480 0000", "too many coefficients"),
		("06 0380", "is incomplete"),
		("06 00", "ends within a coefficient"),
		("06 00c0", "invalid coefficient"),
		// Code trees: missing, of even size, incomplete, with leftovers, invalid symbols.
		("02 01", "tree is missing"),
		("02 0200 0041", "tree is invalid"),
		("02 0300 00 00 41", "tree is incomplete"),
		("02 0300 41 42 43", "tree is invalid"),
		("02 0100 71", "invalid symbol"),
		("02 0100 80", "tree is incomplete"),
		("02 0100 80 00c0", "invalid symbol"),
		("02 0100 60", "invalid symbol"),
		// Bits: none, too many, and a run that doesn't divide the block.
		("02 0300 00 41 42", "stream is incomplete"),
		("02 0300 00 41 42 000000", "continues after"),
		("02 0100 63", "single symbol"),
		// Range streams: too short, wrong length, too few and too many coefficients.
		("03", "range stream is invalid"),
		("03 000a001e0032004600ff1000000f", "invalid length"),
		("03 002a00ff10000008", "range stream"),
		("03 0001000200030004000500ff10000010", "range stream"),
	] {
		let file = Image::single(3, 3, [&hex(stream), EMPTY, EMPTY, EMPTY]).encode();
		let error = error(file);
		assert!(error.contains(message), "{stream}: {error}");
	}
}

#[cfg(any(unix, windows))]
#[test]
fn opens_files() -> Result<()> {
	let path = std::env::temp_dir().join(format!("versatiles_ecw_{}.ecw", std::process::id()));
	std::fs::write(&path, mixed().encode())?;
	let pixels = Ecw::open(&path).and_then(|ecw| read_all(&ecw.rasters()[0], 0, &[1]));
	std::fs::remove_file(&path)?;
	assert_eq!(pixels?, MIXED_PIXELS);
	assert!(format!("{:#}", Ecw::open(&path).unwrap_err()).contains("failed to open the ECW file"));
	Ok(())
}
