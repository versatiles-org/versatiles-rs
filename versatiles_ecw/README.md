# versatiles_ecw

Reads areas of ECW images, at any of the resolutions stored in them. Pure Rust, without the ECW SDK.

## Overview

ECW is a wavelet format for large aerial and satellite images. This crate decodes only the blocks that the requested area depends on, so a small area of a huge image is cheap to read, and so is a small version of the whole image.

Supported:

- ECW version 2 with 8 bits per band
- greyscale, YUV (returned as RGB), and three to five bands
- several rasters in one file
- pixel size, origin, datum and projection from the header

Not supported:

- ECW version 3
- translating the projection names of the ER Mapper software, such as `LMCC46Z5`, to EPSG codes
- writing ECW files

## Usage

```rust,no_run
use versatiles_ecw::{Area, Ecw};

fn main() -> anyhow::Result<()> {
    let ecw = Ecw::open("orthophoto.ecw")?;
    let raster = &ecw.rasters()[0];
    println!("{:?} pixels, {:?}", raster.size(0), raster.georeference());

    // The top left corner in a quarter of the full resolution, as RGB bytes.
    let area = Area { x: 0, y: 0, width: 512, height: 512 };
    let pixels = raster.read(2, area, &[1, 2, 3])?;
    assert_eq!(pixels.len(), 512 * 512 * 3);
    Ok(())
}
```

The example `ecw_to_pnm` converts a whole image:

```sh
cargo run --release -p versatiles_ecw --example ecw_to_pnm -- input.ecw output.ppm
```

## Origin

The decoder follows an ECW decoder in C that its authors dedicated to the public domain (CC0), and returns the same pixels.

## Part of VersaTiles

This crate is part of the [VersaTiles](https://github.com/versatiles-org/versatiles-rs) project.

## License

MIT License - see [LICENSE](https://github.com/versatiles-org/versatiles-rs/blob/main/LICENSE) for details.
