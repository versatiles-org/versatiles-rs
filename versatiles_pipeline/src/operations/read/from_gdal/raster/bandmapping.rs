//! Utilities to detect and reproduce **band/channel mappings** from GDAL raster datasets.
//!
//! This module defines [`BandMapping`], which inspects the color interpretations
//! of the input GDAL dataset’s raster bands and determines how they should be
//! interpreted in logical channels (Grey, RGB, RGBA, or Grey+Alpha). It is used
//! when converting or reprojecting datasets so that the correct number of bands
//! and color semantics are preserved.
//!
//! The mapping is later used to create in-memory datasets with equivalent channel
//! structure using [`BandMapping::create_mem_dataset`]. Only the most common color layouts are
//! supported: Grey, Grey+Alpha, RGB, RGBA. Any other configuration (e.g. palette
//! indexed or multispectral) will produce an error.

use std::fmt::Debug;

use anyhow::{Result, bail, ensure};
use gdal::{DriverManager, raster::ColorInterpretation};
use versatiles_derive::context;

use super::get_spatial_ref;

/// Describes a single mapping from an input GDAL band (1-based index)
/// to an output logical channel (0-based index).
///
/// The `band_index` is the 1-based band number from the GDAL dataset,
/// while `channel_index` corresponds to the target position in the output
/// image buffer (0 = Grey or Red, 1 = Green, 2 = Blue, 3 = Alpha).
pub struct BandMappingItem {
	pub band_index: usize,
	pub channel_index: usize,
}

/// Represents a channel mapping derived from a GDAL dataset.
///
/// The mapping defines which input bands (by 1-based GDAL index) correspond
/// to which output color channels. It supports only the common cases:
/// - Grey
/// - Grey + Alpha
/// - RGB
/// - RGBA
///
/// Use [`BandMapping::try_from`] to analyze a dataset and infer its mapping,
/// and [`BandMapping::create_mem_dataset`] to create a matching in-memory
/// dataset suitable for reprojection or raster operations.
#[derive(Clone)]
pub struct BandMapping {
	/// Source band indices for color channels (does NOT include alpha).
	map: Vec<usize>,
	/// Source alpha band index (1-based), or `None` if the source has no alpha.
	src_alpha_band: Option<usize>,
}

impl BandMapping {
	/// Create a new band mapping without alpha.
	#[expect(
		dead_code,
		reason = "completes the type's constructor pair; only the alpha form is used today"
	)]
	pub fn new(map: Vec<usize>) -> Self {
		Self {
			map,
			src_alpha_band: None,
		}
	}

	/// Create a band mapping from explicit 1-based band indices.
	/// `bands` contains the color channel band indices (e.g. `[4,3,2]` for RGB from bands 4,3,2).
	/// The alpha band is NOT included in `bands` — it's always added as an extra output channel.
	pub fn from_bands(bands: Vec<usize>) -> Result<Self> {
		ensure!(!bands.is_empty(), "band list must not be empty");
		ensure!(bands.len() <= 3, "at most 3 color bands (Grey or RGB)");
		ensure!(
			bands.len() != 2,
			"exactly 1 (Grey) or 3 (RGB) color bands required, got 2"
		);
		Ok(BandMapping {
			map: bands,
			src_alpha_band: None,
		})
	}

	/// Use a band of the source as its transparency.
	pub fn with_src_alpha(self, band_index: usize) -> Self {
		Self {
			src_alpha_band: Some(band_index),
			..self
		}
	}

	/// Analyze the color interpretations of `dataset` bands and infer a mapping.
	///
	/// # Errors
	/// Returns an error if the dataset’s color interpretations cannot be matched
	/// to one of the supported channel layouts or if multiple bands map to the
	/// same channel.
	#[context("Failed to create band mapping from GDAL dataset")]
	pub fn try_from(dataset: &gdal::Dataset) -> Result<Self> {
		log::trace!("Computing band mapping (raster_count={})", dataset.raster_count());

		let bands: Vec<(usize, ColorInterpretation)> = (1..=dataset.raster_count())
			.map(|i| {
				let band = dataset
					.rasterband(i)
					.with_context(|| format!("Failed to get raster band {i} from GDAL dataset"))?;
				Ok((i, band.color_interpretation()))
			})
			.collect::<Result<_>>()?;

		let band_string = bands
			.iter()
			.map(|(_, ci)| format!("{ci:?}"))
			.collect::<Vec<_>>()
			.join(", ");

		let channels = (|| {
			// gray, red, green, blue, alpha
			let mut channels: [Option<usize>; 5] = [None, None, None, None, None];

			for (band_index, ci) in &bands {
				use ColorInterpretation::{AlphaBand, BlueBand, GrayIndex, GreenBand, RedBand, Undefined};
				let channel_index = match ci {
					GrayIndex => 0,
					RedBand => 1,
					GreenBand => 2,
					BlueBand => 3,
					AlphaBand => 4,
					Undefined => {
						if band_index > &4 {
							continue;
						}
						*band_index // 1 => red, 2 => green, 3 => blue, 4 => alpha
					}
					_ => bail!("GDAL band {band_index} has unsupported color interpretation: {ci:?}"),
				};

				ensure!(
					channels[channel_index].is_none(),
					"GDAL dataset band {band_index} uses the same channel ({}) as band {}",
					["grey", "red", "green", "blue", "alpha"][channel_index],
					channels[channel_index].expect("ensure guards that value is Some")
				);
				channels[channel_index] = Some(*band_index);
			}
			Ok::<_, anyhow::Error>(channels)
		})()
		.with_context(|| format!("Failed to compute channel mapping from bands [{band_string}]"))?;

		let (map, src_alpha_band): (Vec<usize>, Option<usize>) = match channels {
			[None, Some(red), Some(green), Some(blue), Some(alpha)] => {
				log::trace!("Found RGBA bands: red={red}, green={green}, blue={blue}, alpha={alpha}");
				(vec![red, green, blue], Some(alpha))
			}
			[None, Some(red), Some(green), Some(blue), None] => {
				log::trace!("Found RGB  band: red={red}, green={green}, blue={blue}");
				(vec![red, green, blue], None)
			}
			[Some(gray), None, None, None, Some(alpha)]
			| [None, Some(gray), None, None, Some(alpha)]
			| [None, Some(gray), Some(alpha), None, None] => {
				log::trace!("Found gray + alpha band: gray={gray}, alpha={alpha}");
				(vec![gray], Some(alpha))
			}
			[Some(gray), None, None, None, None] | [None, Some(gray), None, None, None] => {
				log::trace!("Found gray band: gray={gray}");
				(vec![gray], None)
			}
			_ => {
				bail!("The found bands ({channels:?}) cannot be interpreted as grey/RGB (+alpha)");
			}
		};
		log::trace!("Band mapping result: color_bands={map:?}, src_alpha_band={src_alpha_band:?}");

		Ok(BandMapping { map, src_alpha_band })
	}

	/// Number of output channels including the alpha channel.
	/// The output always has alpha (Grey→La, RGB→RGBA, La→La, RGBA→RGBA).
	pub fn len(&self) -> usize {
		// color channels + 1 alpha channel
		self.map.len() + 1
	}

	/// Number of color bands (excluding alpha).
	pub fn color_band_count(&self) -> usize {
		self.map.len()
	}

	/// Whether the source dataset has an alpha band.
	#[cfg(test)]
	pub fn has_src_alpha(&self) -> bool {
		self.src_alpha_band.is_some()
	}

	/// Maximum GDAL band index referenced by this mapping.
	#[expect(dead_code, reason = "completes the mapping's query API; nothing calls it today")]
	pub fn max_band_index(&self) -> usize {
		let color_max = *self.map.iter().max().expect("map always has at least one color band");
		self.src_alpha_band.map_or(color_max, |a| color_max.max(a))
	}

	/// Iterate over the color band mapping entries (excluding alpha),
	/// yielding [`BandMappingItem`] values in output channel order.
	pub fn iter(&self) -> impl Iterator<Item = BandMappingItem> + '_ {
		self
			.map
			.iter()
			.enumerate()
			.map(|(channel_index, &band_index)| BandMappingItem {
				band_index,
				channel_index,
			})
	}

	/// Create an in-memory GDAL dataset (using the `MEM` driver) with color bands
	/// plus an alpha band.
	///
	/// The destination always has an alpha channel so that areas outside the source
	/// image become transparent (alpha=0) rather than black.
	///
	/// The dataset is initialized with the Web Mercator (EPSG:3857) spatial
	/// reference.
	///
	/// # Errors
	/// Returns an error if the in-memory dataset cannot be created.
	#[context("Failed to create in-memory GDAL dataset ({width}x{height}) for band mapping")]
	pub fn create_mem_dataset(&self, width: usize, height: usize) -> Result<gdal::Dataset> {
		let driver = DriverManager::get_driver_by_name("MEM").context("Failed to get GDAL MEM driver")?;

		// Always create with color bands + alpha
		let total_bands = self.len(); // color_band_count + 1
		let mut dst = driver
			.create_with_band_type::<u8, _>("mem", width, height, total_bands)
			.context("Failed to create in-memory dataset")?;
		dst.set_spatial_ref(&get_spatial_ref(3857)?)?;

		use ColorInterpretation::{AlphaBand, BlueBand, GrayIndex, GreenBand, RedBand};

		match self.color_band_count() {
			1 => {
				dst.rasterband(1)?.set_color_interpretation(GrayIndex)?;
				dst.rasterband(2)?.set_color_interpretation(AlphaBand)?;
			}
			3 => {
				dst.rasterband(1)?.set_color_interpretation(RedBand)?;
				dst.rasterband(2)?.set_color_interpretation(GreenBand)?;
				dst.rasterband(3)?.set_color_interpretation(BlueBand)?;
				dst.rasterband(4)?.set_color_interpretation(AlphaBand)?;
			}
			_ => bail!(
				"Unsupported number of color bands in band mapping: {}",
				self.color_band_count()
			),
		}

		Ok(dst)
	}

	/// Setup GDAL warp options to apply this band mapping during reprojection.
	///
	/// Configures color band mapping and alpha band indices. The destination
	/// alpha band is always set so that areas outside the source become transparent.
	///
	/// # Safety
	/// This function modifies the provided `GDALWarpOptions` structure.
	#[expect(
		unsafe_code,
		reason = "fills GDAL warp options with arrays from CPLMalloc, which GDALDestroyWarpOptions frees"
	)]
	#[context("Failed to setup GDAL warp options for band mapping")]
	pub unsafe fn setup_gdal_warp_options(&self, options: &mut gdal_sys::GDALWarpOptions) -> Result<()> {
		let color_count = self.color_band_count();
		options.nBandCount = i32::try_from(color_count)?;

		unsafe {
			let n = std::mem::size_of::<i32>() * color_count;
			options.panSrcBands = gdal_sys::CPLMalloc(n).cast::<i32>();
			options.panDstBands = gdal_sys::CPLMalloc(n).cast::<i32>();

			for (i, &band_index) in self.map.iter().enumerate() {
				options.panSrcBands.add(i).write(i32::try_from(band_index)?);
				options.panDstBands.add(i).write(i32::try_from(i + 1)?);
			}
		}

		// Tell GDAL about alpha bands so outside areas get alpha=0.
		// The destination alpha band is always the last band.
		let dst_alpha_band = i32::try_from(color_count + 1)?;
		options.nDstAlphaBand = dst_alpha_band;

		if let Some(src_alpha) = self.src_alpha_band {
			options.nSrcAlphaBand = i32::try_from(src_alpha)?;
		}
		Ok(())
	}
}

impl Debug for BandMapping {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"BandMapping {{ map: {:?}, src_alpha_band: {:?} }}",
			self.map, self.src_alpha_band
		)
	}
}

#[cfg(test)]
mod tests {
	use rstest::rstest;

	use super::*;

	fn mem_dataset_with_bands(cis: Vec<ColorInterpretation>) -> Result<gdal::Dataset> {
		let driver = DriverManager::get_driver_by_name("MEM")?;
		let ds = driver.create_with_band_type::<u8, _>("", 2, 2, cis.len())?;
		for (i, ci) in cis.into_iter().enumerate() {
			ds.rasterband(i + 1)?.set_color_interpretation(ci)?;
		}
		Ok(ds)
	}

	fn parse_color_interpretations(text: &str) -> Vec<ColorInterpretation> {
		use ColorInterpretation::*;
		text
			.split(',')
			.filter_map(|s| {
				let t = s.trim().to_ascii_lowercase();
				Some(match t.as_str() {
					"grey" | "gray" => GrayIndex,
					"r" | "red" => RedBand,
					"g" | "green" => GreenBand,
					"b" | "blue" => BlueBand,
					"a" | "alpha" => AlphaBand,
					"u" | "undefined" => Undefined,
					"palette" | "pal" => PaletteIndex,
					_ => return None,
				})
			})
			.collect()
	}

	#[rstest]
	// color_bands: source band indices for color channels only (no alpha)
	// colors_out: expected color interpretations in destination (always includes alpha)
	#[case("Grey", "Grey,A", &[1], false)]
	#[case("Grey,A", "Grey,A", &[1], true)]
	#[case("R,G,B", "R,G,B,A", &[1,2,3], false)]
	#[case("B,G,R", "R,G,B,A", &[3,2,1], false)]
	#[case("R,G,B,A", "R,G,B,A", &[1,2,3], true)]
	#[case("A,R,G,B", "R,G,B,A", &[2,3,4], true)]
	fn bandmapping_ok_cases(
		#[case] colors_in: &str,
		#[case] colors_out: &str,
		#[case] color_bands: &[usize],
		#[case] has_src_alpha: bool,
	) -> Result<()> {
		let ds = mem_dataset_with_bands(parse_color_interpretations(colors_in))?;
		let bm = BandMapping::try_from(&ds)?;
		assert_eq!(bm.color_band_count(), color_bands.len());
		assert_eq!(bm.len(), color_bands.len() + 1); // always +1 for alpha
		assert_eq!(bm.has_src_alpha(), has_src_alpha);

		let got: Vec<_> = bm
			.iter()
			.enumerate()
			.map(|(i, it)| {
				assert_eq!(i, it.channel_index);
				it.band_index
			})
			.collect();
		assert_eq!(got, color_bands);

		// create_mem_dataset always includes alpha band
		let out = bm.create_mem_dataset(8, 8)?;
		let expected_colors = parse_color_interpretations(colors_out);
		assert_eq!(out.raster_count() as usize, expected_colors.len());
		for (i, ci) in expected_colors.into_iter().enumerate() {
			assert_eq!(out.rasterband(i + 1)?.color_interpretation(), ci);
		}
		Ok(())
	}

	#[rstest]
	#[case(
		"Palette",
		"Failed to compute channel mapping from bands [PaletteIndex]",
		"GDAL band 1 has unsupported color interpretation: PaletteIndex"
	)]
	#[case(
		"Red,Red",
		"Failed to compute channel mapping from bands [RedBand, RedBand]",
		"GDAL dataset band 2 uses the same channel (red) as band 1"
	)]
	#[case(
		"Undefined,Undefined,Green",
		"Failed to compute channel mapping from bands [Undefined, Undefined, GreenBand]",
		"GDAL dataset band 3 uses the same channel (green) as band 2"
	)]
	fn bandmapping_error_cases(#[case] colors_in: &str, #[case] msg1: &str, #[case] msg2: &str) -> Result<()> {
		let ds = mem_dataset_with_bands(parse_color_interpretations(colors_in))?;
		let err = BandMapping::try_from(&ds)
			.unwrap_err()
			.chain()
			.rev()
			.take(2)
			.map(std::string::ToString::to_string)
			.collect::<Vec<_>>();
		assert_eq!(err, [msg2, msg1]);
		Ok(())
	}

	#[test]
	fn debug_fmt_includes_map() -> Result<()> {
		use ColorInterpretation::*;
		let ds = mem_dataset_with_bands(vec![RedBand, GreenBand, BlueBand])?;
		let bm = BandMapping::try_from(&ds)?;
		assert_eq!(
			format!("{bm:?}"),
			"BandMapping { map: [1, 2, 3], src_alpha_band: None }"
		);
		Ok(())
	}
}
