//! Reconstructing an area of one resolution from the next coarser one.
//!
//! An image of the size `w` × `h` is stored as an image of half that size, plus
//! three subbands of details of that same half size: LH holds the vertical
//! details, HL the horizontal ones and HH the diagonal ones. A pixel only depends
//! on the coefficients at half its position and their direct neighbours, so an
//! area can be decoded without the rest of the image.
//!
//! Values are fixed-point numbers with three fractional bits.

use anyhow::Result;

use crate::{
	Area,
	header::{BLOCK, Level},
	sample::Sample,
};

/// Number of subbands with details.
pub(crate) const DETAILS: usize = 3;

/// One channel of an area.
pub(crate) struct Plane<T> {
	pub area: Area,
	pub values: Vec<T>,
}

impl<T: Copy + Default> Plane<T> {
	pub fn new(area: Area) -> Result<Self> {
		Ok(Plane {
			area,
			values: vec![T::default(); area.pixels()?],
		})
	}

	/// The values of the row `y` of the image, from the column `x` on.
	pub fn row(&self, x: u32, y: u32) -> &[T] {
		let width = self.area.width as usize;
		let start = (y - self.area.y) as usize * width;
		&self.values[start + (x - self.area.x) as usize..start + width]
	}

	pub fn row_mut(&mut self, x: u32, y: u32) -> &mut [T] {
		let width = self.area.width as usize;
		let start = (y - self.area.y) as usize * width;
		&mut self.values[start + (x - self.area.x) as usize..start + width]
	}
}

/// The details of one channel in an area.
pub(crate) struct Details {
	pub bands: [Plane<i16>; DETAILS],
	/// Which subbands of a block are coded, for all blocks that touch the area.
	pub coded: Plane<[bool; DETAILS]>,
}

/// The blocks that touch an area, as an area whose unit is a block.
pub(crate) fn blocks(area: Area) -> Area {
	let (x, y) = (area.x / BLOCK, area.y / BLOCK);
	Area {
		x,
		y,
		width: (area.x + area.width).div_ceil(BLOCK) - x,
		height: (area.y + area.height).div_ceil(BLOCK) - y,
	}
}

/// The part of the coarser image that `area` depends on.
pub(crate) fn low_area(area: Area, level: &Level) -> Area {
	let range = |start: u32, size: u32, limit: u32| {
		let first = start / 2;
		(first, ((start + size - 1) / 2 + 2).min(limit) - first)
	};
	let (x, width) = range(area.x, area.width, level.width);
	let (y, height) = range(area.y, area.height, level.height);
	Area { x, y, width, height }
}

/// The part of the details that `area` depends on: also one more to the top left.
pub(crate) fn detail_area(area: Area, level: &Level) -> Area {
	let low = low_area(area, level);
	let (x, y) = (low.x.saturating_sub(1), low.y.saturating_sub(1));
	Area {
		x,
		y,
		width: low.x + low.width - x,
		height: low.y + low.height - y,
	}
}

/// Combines a coarser image with its details.
///
/// The image is processed in the blocks of the details. A subband that isn't
/// coded in a block counts as zero there, also where the pixels next to its edge
/// depend on a neighbouring block in which it is coded.
pub(crate) fn reconstruct<S: Sample>(
	area: Area,
	level: &Level,
	low: &Plane<S>,
	details: &Details,
	step: S,
) -> Result<Plane<S>> {
	const SIZE: usize = BLOCK as usize;
	let mut result = Plane::new(area)?;
	let last_x = (area.x + area.width - 1) / 2;

	// Pairs of columns that don't fit the area are cut off afterwards.
	let mut pairs = [[S::default(); 2]; SIZE];
	// One more value than columns: `lows` to the right, `highs` to the left.
	let mut lows = [S::default(); SIZE + 1];
	let mut highs = [S::default(); SIZE + 1];

	for y in area.y..area.y + area.height {
		let near = y / 2;
		let odd = y % 2 == 1;
		let far = if odd {
			(near + 1).min(level.height - 1)
		} else {
			near.saturating_sub(1)
		};

		let mut x = area.x / 2;
		while x <= last_x {
			let end = ((x / BLOCK + 1) * BLOCK - 1).min(last_x);
			let count = (end - x + 1) as usize;
			let coded = details.coded.row(x / BLOCK, near / BLOCK)[0];
			let any_coded = coded.contains(&true);

			// The vertical step, for the low and the high columns.
			let right = usize::from(end + 1 < level.width);
			let low_near = &low.row(x, near)[..count + right];
			if odd {
				let low_far = &low.row(x, far)[..count + right];
				for ((sum, &a), &b) in lows.iter_mut().zip(low_near).zip(low_far) {
					*sum = a.plus(b);
				}
			} else {
				for (sum, &a) in lows.iter_mut().zip(low_near) {
					*sum = a.plus(a);
				}
			}
			if any_coded {
				let factor = |band: usize| if coded[band] { step } else { S::default() };
				let [lh, hl, hh] = &details.bands;

				let (lh_near, lh_far) = (&lh.row(x, near)[..count + right], &lh.row(x, far)[..count + right]);
				let lh_step = factor(0);
				if odd {
					for (sum, &d) in lows.iter_mut().zip(lh_near) {
						let d = S::from_coefficient(d);
						*sum = sum.plus(lh_step.times(d.plus(d)));
					}
				} else {
					for ((sum, &d), &e) in lows.iter_mut().zip(lh_near).zip(lh_far) {
						let d = S::from_coefficient(d).plus(S::from_coefficient(e));
						*sum = sum.minus(lh_step.times(d));
					}
				}

				let left = x.saturating_sub(1);
				let skip = usize::from(x == 0);
				let columns = count + 1 - skip;
				let (hl_step, hh_step) = (factor(1), factor(2));
				let (hl_near, hh_near) = (&hl.row(left, near)[..columns], &hh.row(left, near)[..columns]);
				if odd {
					let hl_far = &hl.row(left, far)[..columns];
					for (((high, &a), &b), &d) in highs[skip..].iter_mut().zip(hl_near).zip(hl_far).zip(hh_near) {
						let a = S::from_coefficient(a).plus(S::from_coefficient(b));
						let d = S::from_coefficient(d);
						*high = hl_step.times(a).plus(hh_step.times(d.plus(d)));
					}
				} else {
					let hh_far = &hh.row(left, far)[..columns];
					for (((high, &a), &d), &e) in highs[skip..].iter_mut().zip(hl_near).zip(hh_near).zip(hh_far) {
						let a = S::from_coefficient(a);
						let d = S::from_coefficient(d).plus(S::from_coefficient(e));
						*high = hl_step.times(a.plus(a)).minus(hh_step.times(d));
					}
				}
				if skip == 1 {
					highs[0] = highs[1];
				}
			} else {
				highs[..=count].fill(S::default());
			}
			if right == 0 {
				lows[count] = lows[count - 1];
			}

			// The horizontal step. In blocks with details, the pixels between four
			// coefficients lose two bits of precision.
			let mask = S::mask(if odd && any_coded { 2 } else { 0 });
			let pairs = &mut pairs[..count];
			for ((pair, low), high) in pairs.iter_mut().zip(lows.windows(2)).zip(highs.windows(2)) {
				pair[0] = low[0].plus(low[0]).minus(high[0]).minus(high[1]).shift_right::<2>();
				let sum = low[0].and(mask).plus(low[1].and(mask));
				pair[1] = sum.plus(high[1]).plus(high[1]).shift_right::<2>();
			}

			let first = 2 * x;
			let start = first.max(area.x);
			let target = result.row_mut(start, y);
			let source = &pairs.as_flattened()[(start - first) as usize..];
			let length = source.len().min(target.len());
			target[..length].copy_from_slice(&source[..length]);
			x = end + 1;
		}
	}
	Ok(result)
}
