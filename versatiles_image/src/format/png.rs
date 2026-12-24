//! PNG encoder/decoder utilities for `DynamicImage`.
//!
//! This module bridges the [`image`] crate’s PNG codec and the internal [`Blob`] type used by
//! VersaTiles. PNG here is treated as a **lossless** (predictor + entropy) format for tiles, with
//! an optional **effort** knob that trades compression time for file size.
//!
//! Highlights:
//! - Supports only **8‑bit** images.
//! - Accepts **L8, LA8, RGB8, RGBA8** (1–4 channels). Other layouts are rejected.
//! - If an image **has alpha but is fully opaque**, the encoder will **drop alpha** to save bytes.
//! - Uses `image::codecs::png::PngEncoder` with an effort → compression mapping.

use anyhow::{Result, anyhow, bail};
use image::{DynamicImage, ImageEncoder, ImageFormat, codecs::png};
use versatiles_core::Blob;
use versatiles_derive::context;

use crate::traits::{DynamicImageTraitInfo, DynamicImageTraitOperation};

/// The strongest compression takes three times as long and saves only 2 to 4 %.
const DEFAULT_EFFORT: u8 = 60;

#[context("encoding {}x{} {:?} as PNG (e={:?})", image.width(), image.height(), image.color(), effort)]
/// Encode a `DynamicImage` into a PNG [`Blob`].
///
/// * `effort` — optional 0..=100 hint (default **60**). Higher → stronger compression; lower → faster.
///   Internally mapped to five `CompressionType`s.
/// * If the image has an alpha channel but is **fully opaque**, alpha is **removed** before encoding.
/// * Errors if the image is not 8‑bit or the channel count is not in `1..=4`.
pub fn encode(image: &DynamicImage, effort: Option<u8>) -> Result<Blob> {
	if image.bits_per_value() != 8 {
		bail!("png only supports 8-bit images");
	}

	if image.channel_count() < 1 || image.channel_count() > 4 {
		bail!("png only supports Grey, GreyA, RGB or RGBA");
	}

	let effort = effort.unwrap_or(DEFAULT_EFFORT).min(100);

	use png::{CompressionType, FilterType};
	// Without a filter, tiles get several times as large and hardly faster.
	let filter_type = FilterType::Adaptive;
	// Typical times for a tile of 512 pixels, and sizes relative to `Best`.
	let compression_type = match effort {
		0..10 => CompressionType::Fast,      // 1 ms, +25 % to +150 %
		10..20 => CompressionType::Level(2), // 4 ms, +15 %
		20..40 => CompressionType::Level(4), // 8 ms, +8 %
		40..80 => CompressionType::Default,  // 28 ms, +3 %
		_ => CompressionType::Best,          // 80 ms
	};

	let mut image_ref = image;
	#[expect(
		unused_assignments,
		reason = "the None is replaced in the branch below; the binding must outlive `image_ref`"
	)]
	let mut optional_image: Option<DynamicImage> = None;
	if image.has_alpha() && image.is_opaque() {
		let i = image.to_no_alpha()?;
		optional_image = Some(i);
		image_ref = optional_image.as_ref().expect("just assigned Some above");
	}

	let mut buffer: Vec<u8> = Vec::new();
	png::PngEncoder::new_with_quality(&mut buffer, compression_type, filter_type).write_image(
		image_ref.as_bytes(),
		image_ref.width(),
		image_ref.height(),
		image_ref.extended_color_type(),
	)?;

	Ok(Blob::from(buffer))
}

#[context("encoding image {:?} as PNG", image.color())]
/// Convenience wrapper for [`encode`] with default effort.
pub fn image2blob(image: &DynamicImage) -> Result<Blob> {
	encode(image, None)
}

#[context("decoding PNG image ({} bytes)", blob.len())]
/// Decode a PNG [`Blob`] back into a [`DynamicImage`].
///
/// Returns a decoding error if the blob is not valid PNG.
pub fn blob2image(blob: &Blob) -> Result<DynamicImage> {
	super::all::decode_limited(blob, ImageFormat::Png).map_err(|e| anyhow!("Failed to decode PNG image: {e}"))
}

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;
	use rstest::rstest;

	/// PNG smoke tests: lossless round‑trip over all supported color types and
	/// verification that fully opaque images are saved **without** an alpha channel.
	use super::*;
	use crate::traits::DynamicImageTraitTest;

	/* ---------- Success cases ---------- */
	#[rstest]
	#[case::grey(DynamicImage::new_test_grey(), 0.64)]
	#[case::greya(DynamicImage::new_test_greya(), 0.53)]
	#[case::rgb(DynamicImage::new_test_rgb(), 0.39)]
	#[case::rgba(DynamicImage::new_test_rgba(), 0.33)]
	fn png_ok(#[case] img: DynamicImage, #[case] expected_compression_percent: f64) -> Result<()> {
		let blob = image2blob(&img)?;
		let decoded = blob2image(&blob)?;

		assert_eq!(img.diff(&decoded)?, vec![0.0; img.channel_count() as usize]);

		let compression_percent = ((10_000 * blob.len()) as f64 / img.as_bytes().len() as f64).round() / 100.0;
		assert_relative_eq!(compression_percent, expected_compression_percent);

		Ok(())
	}

	/// Every step of effort is lossless and makes the file smaller.
	#[test]
	fn more_effort_makes_smaller_files() -> Result<()> {
		// Smooth, with a little noise, like a photo.
		let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(256, 256, |x, y| {
			let noise = (x.wrapping_mul(7919) ^ y.wrapping_mul(104_729)).wrapping_mul(2_654_435_761) >> 30;
			image::Rgb([x / 2 + noise, y / 2 + noise, (x + y) / 4].map(|v| u8::try_from(v).unwrap()))
		}));
		let mut sizes = Vec::new();
		for effort in [0, 10, 20, 40, 80] {
			let blob = encode(&img, Some(effort))?;
			assert_eq!(img.diff(&blob2image(&blob)?)?, vec![0.0; 3]);
			sizes.push(blob.len());
		}
		assert!(sizes.is_sorted_by(|a, b| a >= b) && sizes[0] > sizes[4], "{sizes:?}");
		assert_eq!(encode(&img, None)?, encode(&img, Some(DEFAULT_EFFORT))?);
		Ok(())
	}

	#[rstest]
	#[case::greya(DynamicImage::new_test_greya())]
	#[case::rgba(DynamicImage::new_test_rgba())]
	#[test]
	fn opaque_is_saved_without_alpha(#[case] mut img: DynamicImage) -> Result<()> {
		assert!(img.has_alpha());
		img.make_opaque()?;
		assert!(!blob2image(&encode(&img, Some(80))?)?.has_alpha());
		assert!(!blob2image(&encode(&img, Some(100))?)?.has_alpha());
		Ok(())
	}
}
