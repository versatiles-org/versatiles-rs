//! Reads areas of ECW images, at any of the resolutions stored in them.
//!
//! ECW is a wavelet format for large aerial and satellite images. An [`Ecw`] file
//! holds one or more [`Raster`]s. [`Raster::read`] decodes only the blocks that an
//! [`Area`] depends on, so its cost follows from the size of the area, not from
//! that of the image. It can be called from several threads at once.
//!
//! Supported is version 2 of the format, with 8 bits per band: greyscale, YUV
//! (returned as RGB), and three to five bands. Version 3 is not supported.
//!
//! ```no_run
//! use versatiles_ecw::{Area, Ecw};
//!
//! let ecw = Ecw::open("orthophoto.ecw")?;
//! let raster = &ecw.rasters()[0];
//!
//! // The top left corner in a quarter of the full resolution, as RGB bytes.
//! let area = Area { x: 0, y: 0, width: 512, height: 512 };
//! let pixels = raster.read(2, area, &[1, 2, 3])?;
//! assert_eq!(pixels.len(), 512 * 512 * 3);
//! # Ok::<(), anyhow::Error>(())
//! ```

// The README's examples are compiled and run with the other doctests, so they
// cannot drift from the API unnoticed.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod header;
mod raster;
mod read_at;
mod sample;
mod stream;
mod wavelet;

use std::{fs::File, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
pub use header::Georeference;
use header::Header;
pub use raster::Raster;
pub use read_at::ReadAt;

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
	/// First column.
	pub x: u32,
	/// First row.
	pub y: u32,
	/// Number of columns.
	pub width: u32,
	/// Number of rows.
	pub height: u32,
}

impl Area {
	pub(crate) fn pixels(&self) -> Result<usize> {
		(self.width as usize)
			.checked_mul(self.height as usize)
			.context("the area is too large")
	}
}

/// An ECW file.
#[derive(Debug)]
pub struct Ecw {
	rasters: Vec<Raster>,
}

impl Ecw {
	/// Opens a file and reads its headers.
	pub fn open(path: impl AsRef<Path>) -> Result<Ecw> {
		let path = path.as_ref();
		File::open(path)
			.map_err(Into::into)
			.and_then(Ecw::from_reader)
			.with_context(|| format!("failed to open the ECW file {}", path.display()))
	}

	/// Reads the headers from another source of bytes.
	pub fn from_reader(reader: impl ReadAt + 'static) -> Result<Ecw> {
		let reader: Arc<dyn ReadAt> = Arc::new(reader);
		let size = reader.size()?;
		let mut rasters = vec![];
		let mut start = 0;
		while start < size || rasters.is_empty() {
			let header = Header::read(&*reader, start, size)
				.with_context(|| format!("failed to read raster {} at byte {start}", rasters.len() + 1))?;
			ensure!(header.end() > start, "an ECW raster is empty");
			start = header.end();
			rasters.push(Raster::new(reader.clone(), header));
		}
		Ok(Ecw { rasters })
	}

	/// The rasters in the file, at least one.
	///
	/// Some files hold a second one, with a mask for the first.
	#[must_use]
	pub fn rasters(&self) -> &[Raster] {
		&self.rasters
	}
}
