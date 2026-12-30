//! The integers that images are reconstructed with.

/// Arithmetic on `i32`, or on `i64` for files with very large quantisation steps.
///
/// The operations wrap, so that they stay fast in builds with overflow checks.
/// [`fits_i32`] makes sure that this never happens.
pub(crate) trait Sample: Copy + Default {
	fn from_coefficient(value: i16) -> Self;
	/// The factor for a quantisation step, with three fractional bits.
	fn from_step(step: u32) -> Self;
	/// All bits but the lowest `bits`.
	fn mask(bits: u32) -> Self;
	fn plus(self, other: Self) -> Self;
	fn minus(self, other: Self) -> Self;
	fn times(self, other: Self) -> Self;
	fn and(self, other: Self) -> Self;
	fn shift_right<const N: u32>(self) -> Self;
	/// Rounds down to an integer and limits it to 0 to 255.
	fn to_u8(self) -> u8;

	/// Converts a pixel from the YUV variant of ECW to RGB.
	fn yuv_to_rgb(y: Self, u: Self, v: Self) -> [u8; 3];
}

macro_rules! impl_sample {
	($type:ty) => {
		impl Sample for $type {
			fn from_coefficient(value: i16) -> Self {
				value.into()
			}

			#[allow(
				clippy::cast_possible_wrap,
				reason = "`fits_i32` limits the steps for `i32`. No `expect`, since this is in a macro"
			)]
			fn from_step(step: u32) -> Self {
				(step as $type).wrapping_mul(8)
			}

			fn mask(bits: u32) -> Self {
				-1 << bits
			}

			fn plus(self, other: Self) -> Self {
				self.wrapping_add(other)
			}

			fn minus(self, other: Self) -> Self {
				self.wrapping_sub(other)
			}

			fn times(self, other: Self) -> Self {
				self.wrapping_mul(other)
			}

			fn and(self, other: Self) -> Self {
				self & other
			}

			fn shift_right<const N: u32>(self) -> Self {
				self >> N
			}

			#[allow(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				reason = "the value is limited to the range of `u8`. No `expect`, since this is in a macro"
			)]
			fn to_u8(self) -> u8 {
				(self >> 3).clamp(0, 255) as u8
			}

			fn yuv_to_rgb(y: Self, u: Self, v: Self) -> [u8; 3] {
				// (value · factor + offset) / 2^14, rounded down. Splitting the value
				// first keeps the product within the type.
				let term = |value: Self, factor: Self, offset: Self| {
					let value = value >> 3;
					(value >> 14)
						.wrapping_mul(factor)
						.wrapping_add((value & 0x3fff).wrapping_mul(factor).wrapping_add(offset) >> 14)
						.wrapping_mul(8)
				};
				let red = term(v, 22975, 24704);
				let green = term(u, -5628, 8064).wrapping_add(term(v, -11710, 7877));
				let blue = term(u, 29024, 24704);
				[red, green, blue].map(|term| y.wrapping_add(term).to_u8())
			}
		}
	};
}

impl_sample!(i32);
impl_sample!(i64);

/// Whether all values stay within `i32`, for the quantisation steps of all levels.
///
/// A level adds the largest coefficient of its three subbands, and the first
/// level that of a fourth one. The two extra units are for rounding, and the
/// reconstruction needs room for four times the value.
pub(crate) fn fits_i32(steps: impl Iterator<Item = u32>) -> bool {
	const LARGEST: u64 = 32768 * 8;
	let bound = steps
		.enumerate()
		.map(|(i, step)| if i == 0 { 4 } else { 3 } * LARGEST * u64::from(step) + 2)
		.fold(0, u64::saturating_add);
	bound <= u64::from(i32::MAX.unsigned_abs()) / 4
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn limits_and_rounds_down() {
		assert_eq!(
			[-9, 0, 7, 8, 2039, 2048].map(<i32 as Sample>::to_u8),
			[0, 0, 0, 1, 254, 255]
		);
		assert_eq!((i64::MIN / 2).to_u8(), 0);
	}

	#[test]
	fn colours_are_the_same_in_both_types() {
		for y in [0, 800, 2040] {
			for u in (-3000..3000).step_by(97) {
				for v in (-3000..3000).step_by(89) {
					assert_eq!(i32::yuv_to_rgb(y, u, v), i64::yuv_to_rgb(y.into(), u.into(), v.into()));
				}
			}
		}
		// The offsets of the format leave black slightly red and blue.
		assert_eq!(i32::yuv_to_rgb(0, 0, 0), [1, 0, 1]);
	}

	#[test]
	fn large_steps_need_i64() {
		assert!(fits_i32([1, 1, 2, 4, 8].into_iter()));
		assert!(!fits_i32([1, 1000].into_iter()));
		assert!(!fits_i32([u32::MAX; 32].into_iter()));
	}
}
