Reference documentation for [versatiles-rs](https://github.com/versatiles-org/versatiles-rs), the toolkit that converts, checks and serves map tiles. These pages are rebuilt with every release.

New to VersaTiles? Start with the guides on [docs.versatiles.org](https://docs.versatiles.org/).

## VPL

The [VPL reference](https://versatiles.org/versatiles-rs/vpl/) describes the VersaTiles Pipeline Language and every operation with its parameters.

Each operation has its own page, for example [`dem_hillshade`](https://versatiles.org/versatiles-rs/vpl/dem_hillshade.html). The same text is built into the command line tool: `versatiles help pipeline`.

## Node.js

The [Node.js documentation](https://versatiles.org/versatiles-rs/node/) covers the npm package [`@versatiles/versatiles-rs`](https://www.npmjs.com/package/@versatiles/versatiles-rs), which converts, reads and serves tiles from JavaScript and TypeScript.

## Rust

The Rust crates are documented on docs.rs:

| Crate                                                          | Content                                                   |
| -------------------------------------------------------------- | --------------------------------------------------------- |
| [`versatiles`](https://docs.rs/versatiles)                     | Command line tool and tile server                         |
| [`versatiles_container`](https://docs.rs/versatiles_container) | Reading, writing and converting tile containers           |
| [`versatiles_pipeline`](https://docs.rs/versatiles_pipeline)   | VPL parser and operations                                 |
| [`versatiles_geometry`](https://docs.rs/versatiles_geometry)   | Vector tiles, GeoJSON and geometry                        |
| [`versatiles_image`](https://docs.rs/versatiles_image)         | Raster tile formats and image processing                  |
| [`versatiles_ecw`](https://docs.rs/versatiles_ecw)             | Reading ECW images                                        |
| [`versatiles_core`](https://docs.rs/versatiles_core)           | Tile types, file and network access, compression and JSON |
| [`versatiles_derive`](https://docs.rs/versatiles_derive)       | Macros used by the other crates                           |
