//! Decodes an ECW image to a PPM or PGM file, using all cores.
//!
//! ```sh
//! cargo run --release -p versatiles_ecw --example ecw_to_pnm -- input.ecw output.ppm [reduction] [raster] [bands]
//! ```
//!
//! `reduction` halves the resolution that many times, `raster` starts at 1, and
//! `bands` is one number or three, such as `4,3,2`.

use std::{
	fs::File,
	io::{BufWriter, Write},
	thread,
};

use anyhow::{Context, Result, ensure};
use versatiles_ecw::{Area, Ecw};

/// Rows per thread at a time.
const ROWS: u32 = 512;

fn main() -> Result<()> {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let [input, output, options @ ..] = &args[..] else {
		anyhow::bail!("usage: ecw_to_pnm INPUT OUTPUT [REDUCTION] [RASTER] [BANDS]");
	};
	let number = |i: usize, default: usize| options.get(i).map_or(Ok(default), |text| text.parse());
	let (reduction, raster) = (number(0, 0)?, number(1, 1)?);

	let ecw = Ecw::open(input)?;
	let raster = raster
		.checked_sub(1)
		.and_then(|i| ecw.rasters().get(i))
		.context("the file has no such raster")?;
	eprintln!("{raster:?}");
	let bands: Vec<usize> = match options.get(2) {
		Some(text) => text.split(',').map(str::parse).collect::<Result<_, _>>()?,
		None if raster.bands() == 1 => vec![1],
		None => vec![1, 2, 3],
	};
	ensure!(bands.len() == 1 || bands.len() == 3, "PNM files have one band or three");
	let (width, height) = raster.size(reduction).context("the file has no such resolution")?;

	let mut file = BufWriter::new(File::create(output)?);
	let kind = if bands.len() == 1 { 5 } else { 6 };
	write!(file, "P{kind}\n{width} {height}\n255\n")?;

	let threads = thread::available_parallelism()?.get();
	let rows: Vec<u32> = (0..height).step_by(ROWS as usize).collect();
	for batch in rows.chunks(threads) {
		let parts = thread::scope(|scope| {
			let workers: Vec<_> = batch
				.iter()
				.map(|&y| {
					let area = Area {
						x: 0,
						y,
						width,
						height: ROWS.min(height - y),
					};
					let bands = &bands;
					scope.spawn(move || raster.read(reduction, area, bands))
				})
				.collect();
			workers
				.into_iter()
				.map(|worker| worker.join().expect("a worker panicked"))
				.collect::<Result<Vec<_>>>()
		})?;
		for part in parts {
			file.write_all(&part)?;
		}
	}
	file.flush()?;
	Ok(())
}
