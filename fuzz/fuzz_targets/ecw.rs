//! Open arbitrary bytes as an ECW file and decode a part of every resolution.
//!
//! The header claims the size of the image and of its blocks, and the streams
//! contain code trees and runs of zeros. All of these are lengths and positions
//! that must be checked before they are used.

#![no_main]

use libfuzzer_sys::fuzz_target;
use versatiles_ecw::{Area, Ecw};

fuzz_target!(|data: &[u8]| {
	let Ok(ecw) = Ecw::from_reader(data.to_vec()) else {
		return;
	};
	for raster in ecw.rasters() {
		let bands: Vec<usize> = (1..=raster.bands()).collect();
		for reduction in 0..=raster.max_reduction() {
			let (width, height) = raster.size(reduction).expect("the resolution exists");
			let (x, y) = (width / 3, height / 3);
			let area = Area {
				x,
				y,
				width: (width - x).min(200),
				height: (height - y).min(200),
			};
			let _ = raster.read(reduction, area, &bands);
		}
	}
});
