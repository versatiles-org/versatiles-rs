//! One image of an ECW file.

use std::{fmt, ops::Range, sync::Arc};

use anyhow::{Context, Result, ensure};

use crate::{
	Area, Georeference, ReadAt,
	header::{BLOCK, Header, be32},
	sample::{Sample, fits_i32},
	stream::StreamDecoder,
	wavelet::{DETAILS, Details, Plane, blocks, detail_area, low_area, reconstruct},
};

/// One image of an [`Ecw`](crate::Ecw) file.
pub struct Raster {
	reader: Arc<dyn ReadAt>,
	header: Header,
}

impl fmt::Debug for Raster {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Raster")
			.field("size", &self.size(0))
			.field("bands", &self.bands())
			.field("max_reduction", &self.max_reduction())
			.field("georeference", self.georeference())
			.finish()
	}
}

impl Raster {
	pub(crate) fn new(reader: Arc<dyn ReadAt>, header: Header) -> Self {
		Raster { reader, header }
	}

	/// Number of bands. One is greyscale, the first three of several are usually
	/// red, green and blue. Images stored as YUV have the three bands of RGB.
	#[must_use]
	pub fn bands(&self) -> usize {
		self.header.channels
	}

	/// How often the resolution can be halved.
	#[must_use]
	pub fn max_reduction(&self) -> usize {
		self.header.levels.len()
	}

	/// Width and height after halving the resolution `reduction` times, or
	/// `None` if the file has no such resolution.
	#[must_use]
	pub fn size(&self, reduction: usize) -> Option<(u32, u32)> {
		if reduction == 0 {
			return Some((self.header.width, self.header.height));
		}
		let level = &self.header.levels[self.header.levels.len().checked_sub(reduction)?];
		Some((level.width, level.height))
	}

	/// How the header places the image on the ground.
	#[must_use]
	pub fn georeference(&self) -> &Georeference {
		&self.header.georeference
	}

	/// The affine transform from pixels to the projection, in the order of GDAL,
	/// for the resolution halved `reduction` times.
	///
	/// A pixel of a reduced image lies where every second pixel of the next larger
	/// one is, not between two of them. So its first pixel keeps its centre and
	/// grows on all sides, which moves the origin outwards.
	#[must_use]
	pub fn geo_transform(&self, reduction: usize) -> [f64; 6] {
		let Georeference { pixel_size, origin, .. } = &self.header.georeference;
		let scale = 2f64.powi(i32::try_from(reduction).unwrap_or(i32::MAX));
		let shift = (1.0 - scale) / 2.0;
		[
			origin.0 + shift * pixel_size.0,
			pixel_size.0 * scale,
			0.0,
			origin.1 + shift * pixel_size.1,
			0.0,
			pixel_size.1 * scale,
		]
	}

	/// Decodes an area of the image whose resolution is halved `reduction` times.
	///
	/// `bands` are the numbers of the bands to return, starting at 1. The result
	/// holds one byte per band for each pixel, row by row.
	///
	/// # Errors
	/// Fails if the area, a band or the resolution doesn't exist, if the source
	/// can't be read, and if a block that the area depends on is damaged. Damage
	/// elsewhere in the file goes unnoticed.
	pub fn read(&self, reduction: usize, area: Area, bands: &[usize]) -> Result<Vec<u8>> {
		let (width, height) = self
			.size(reduction)
			.with_context(|| format!("the image can be halved {} times at most", self.max_reduction()))?;
		let fits = |start: u32, size: u32, limit: u32| size > 0 && start < limit && size <= limit - start;
		ensure!(
			fits(area.x, area.width, width) && fits(area.y, area.height, height),
			"{area:?} is not within the image of {width}x{height} pixels"
		);
		ensure!(!bands.is_empty(), "no band is selected");
		if let Some(band) = bands.iter().find(|&&band| band == 0 || band > self.bands()) {
			anyhow::bail!("band {band} does not exist, the image has {}", self.bands());
		}

		// The colour conversion needs all three channels.
		let mut channels: Vec<usize> = if self.header.yuv {
			vec![0, 1, 2]
		} else {
			bands.iter().map(|band| band - 1).collect()
		};
		channels.sort_unstable();
		channels.dedup();

		let levels = &self.header.levels;
		let steps_fit = |&channel: &usize| fits_i32(levels.iter().map(|level| level.steps[channel]));
		if channels.iter().all(steps_fit) {
			self.read_as::<i32>(reduction, area, bands, &channels)
		} else {
			self.read_as::<i64>(reduction, area, bands, &channels)
		}
	}

	fn read_as<S: Sample>(&self, reduction: usize, area: Area, bands: &[usize], channels: &[usize]) -> Result<Vec<u8>> {
		let mut reader = BlockReader::new(self);
		let planes = reader.image::<S>(self.header.levels.len() - reduction, area, channels)?;

		let size = area
			.pixels()?
			.checked_mul(bands.len())
			.context("the area is too large")?;
		let mut pixels = vec![0; size];
		if self.header.yuv {
			let [y, u, v] = &planes[..] else {
				unreachable!("YUV always reads three channels")
			};
			let values = y.values.iter().zip(&u.values).zip(&v.values);
			if bands == [1, 2, 3] {
				let (pixels, _) = pixels.as_chunks_mut();
				for (pixel, ((&y, &u), &v)) in pixels.iter_mut().zip(values) {
					*pixel = S::yuv_to_rgb(y, u, v);
				}
			} else {
				for (pixel, ((&y, &u), &v)) in pixels.chunks_exact_mut(bands.len()).zip(values) {
					let rgb = S::yuv_to_rgb(y, u, v);
					for (byte, band) in pixel.iter_mut().zip(bands) {
						*byte = rgb[band - 1];
					}
				}
			}
		} else {
			for (i, band) in bands.iter().enumerate() {
				let plane = channels.partition_point(|channel| channel + 1 < *band);
				let bytes = pixels[i..].iter_mut().step_by(bands.len());
				for (byte, value) in bytes.zip(&planes[plane].values) {
					*byte = value.to_u8();
				}
			}
		}
		Ok(pixels)
	}
}

/// Reads and decodes blocks for one call of [`Raster::read`].
struct BlockReader<'a> {
	raster: &'a Raster,
	decoder: StreamDecoder,
	bytes: Vec<u8>,
}

impl<'a> BlockReader<'a> {
	fn new(raster: &'a Raster) -> Self {
		BlockReader {
			raster,
			decoder: StreamDecoder::new(),
			bytes: vec![],
		}
	}

	/// An area of the image that the first `count` levels lead to, one plane for
	/// each channel.
	fn image<S: Sample>(&mut self, count: usize, area: Area, channels: &[usize]) -> Result<Vec<Plane<S>>> {
		let levels = &self.raster.header.levels;
		if count == 0 {
			// The coarsest image is a subband itself, the first one of its blocks.
			let mut planes = vec![];
			for (plane, &channel) in self.subbands(0, area, channels, 0..1)?.iter().zip(channels) {
				let step = S::from_step(levels[0].steps[channel]);
				let [coefficients] = &plane.0[..] else {
					unreachable!("one subband was requested")
				};
				planes.push(Plane {
					area,
					values: coefficients
						.values
						.iter()
						.map(|&value| S::from_coefficient(value).times(step))
						.collect(),
				});
			}
			return Ok(planes);
		}

		let level = &levels[count - 1];
		let low = self.image::<S>(count - 1, low_area(area, level), channels)?;
		let first = usize::from(count == 1);
		let details = self.subbands(count - 1, detail_area(area, level), channels, first..first + DETAILS)?;
		let mut planes = vec![];
		for ((low, (bands, coded)), &channel) in low.iter().zip(details).zip(channels) {
			let Ok(bands) = bands.try_into() else {
				unreachable!("three subbands were requested")
			};
			let details = Details { bands, coded };
			planes.push(reconstruct(
				area,
				level,
				low,
				&details,
				S::from_step(level.steps[channel]),
			)?);
		}
		Ok(planes)
	}

	/// Coefficients of a level in an area, for each channel: the planes of the
	/// `wanted` subbands, and which of them are coded in each block.
	fn subbands(
		&mut self,
		level_index: usize,
		area: Area,
		channels: &[usize],
		wanted: Range<usize>,
	) -> Result<Vec<Subbands>> {
		let header = &self.raster.header;
		let level = &header.levels[level_index];
		// Only the blocks of the first level contain the coarsest image.
		let per_channel = if level_index == 0 { DETAILS + 1 } else { DETAILS };
		let block_area = blocks(area);
		let mut result = vec![];
		for _ in channels {
			let planes: Vec<_> = wanted.clone().map(|_| Plane::new(area)).collect::<Result<_>>()?;
			result.push((planes, Plane::<[bool; DETAILS]>::new(block_area)?));
		}

		let mut coefficients = [0; (BLOCK * BLOCK) as usize];
		for block_y in block_area.y..block_area.y + block_area.height {
			// The blocks of a row follow each other, so one request gets them all.
			let first = level.first_block + block_y as usize * level.blocks_x() as usize + block_area.x as usize;
			let offsets = &header.blocks[first..=first + block_area.width as usize];
			let start = offsets[0];
			self
				.bytes
				.resize(usize::try_from(offsets[offsets.len() - 1] - start)?, 0);
			self.raster.reader.read_exact_at(&mut self.bytes, start)?;

			let top = block_y * BLOCK;
			let height = BLOCK.min(level.height - top);
			for (block_x, range) in (block_area.x..).zip(offsets.windows(2)) {
				let block = &self.bytes[usize::try_from(range[0] - start)?..usize::try_from(range[1] - start)?];
				let streams = split_streams(block, per_channel * header.channels)
					.with_context(|| format!("block {block_x},{block_y} of level {level_index} is damaged"))?;
				let left = block_x * BLOCK;
				let width = BLOCK.min(level.width - left);
				let coefficients = &mut coefficients[..(width * height) as usize];

				for (&channel, (planes, coded)) in channels.iter().zip(&mut result) {
					for (i, band) in wanted.clone().enumerate() {
						let stream = streams[channel * per_channel + band];
						let is_coded = self.decoder.decode(stream, coefficients).with_context(|| {
							format!("block {block_x},{block_y} of level {level_index}, band {}", channel + 1)
						})?;
						coded.row_mut(block_x, block_y)[0][i] = is_coded;
						if !is_coded {
							continue;
						}
						// Copy what the block and the area have in common.
						let from = left.max(area.x);
						let to = (left + width).min(area.x + area.width);
						for y in top.max(area.y)..(top + height).min(area.y + area.height) {
							let row = ((y - top) * width) as usize;
							let source = &coefficients[row + (from - left) as usize..row + (to - left) as usize];
							planes[i].row_mut(from, y)[..source.len()].copy_from_slice(source);
						}
					}
				}
			}
		}
		Ok(result)
	}
}

/// Planes of coefficients, and which of them are coded in each block.
type Subbands = (Vec<Plane<i16>>, Plane<[bool; DETAILS]>);

/// Splits a block into its streams. It starts with where all but the first begin.
fn split_streams(block: &[u8], count: usize) -> Result<Vec<&[u8]>> {
	let (table, data) = block
		.split_at_checked(4 * (count - 1))
		.context("the list of streams is incomplete")?;
	let mut start = 0;
	(0..count)
		.map(|i| {
			let end = if i + 1 < count {
				be32(table, 4 * i) as usize
			} else {
				data.len()
			};
			ensure!(start < end, "the streams are not in order");
			let stream = data.get(start..end).context("a stream ends outside of the block")?;
			start = end;
			Ok(stream)
		})
		.collect()
}
