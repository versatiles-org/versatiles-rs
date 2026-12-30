[![Crates.io version](https://img.shields.io/crates/v/versatiles?label=crates.io)](https://crates.io/crates/versatiles)
[![Crates.io downloads](https://img.shields.io/crates/d/versatiles?label=downloads)](https://crates.io/crates/versatiles)
[![Code coverage](https://codecov.io/gh/versatiles-org/versatiles-rs/branch/main/graph/badge.svg?token=IDHAI13M0K)](https://codecov.io/gh/versatiles-org/versatiles-rs)
[![CI status](https://img.shields.io/github/actions/workflow/status/versatiles-org/versatiles-rs/ci.yml)](https://github.com/versatiles-org/versatiles-rs/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

# VersaTiles

VersaTiles is a Rust-based tool for processing and serving tile data efficiently. It supports multiple tile formats and offers functionalities for seamless tile handling.

## Table of Contents

- [Installation](#installation)
  - [Linux](#linux)
  - [MacOS](#macos)
  - [NixOS](#nixos)
  - [Docker](#docker)
  - [npm (Node.js)](#npm-nodejs)
  - [Building with Cargo](#building-with-cargo)
  - [Building from Source](#building-from-source)
  - [Verifying a Release Download](#verifying-a-release-download)
- [Quick Start](#quick-start)
- [Usage](#usage)
  - [Core Concepts](#core-concepts)
  - [Commands](#commands)
  - [VersaTiles Pipeline Language](#versatiles-pipeline-language)
  - [Data Source Syntax](#data-source-syntax)
- [Configuration](#configuration)
- [GDAL Support](#gdal-support)
- [Development](#development)
  - [Prerequisites](#prerequisites)
  - [Setup](#setup)
  - [Development Workflow](#development-workflow)
  - [Pre-commit Hooks (Recommended)](#pre-commit-hooks-recommended)
  - [Node.js Bindings Development](#nodejs-bindings-development)
  - [Contributing](#contributing)
- [Repository Structure](#repository-structure)
- [Using as a Library](#using-as-a-library)
- [Versioning](#versioning)
- [Additional Information](#additional-information)
- [For Maintainers](#for-maintainers)
- [Sponsors](#sponsors)
- [License](#license)

---

## Installation

### Linux

Install VersaTiles using the provided [installation script](https://github.com/versatiles-org/versatiles-rs/blob/main/scripts/install-unix.sh) (that downloads the correct [precompiled binary](https://github.com/versatiles-org/versatiles-rs/releases/latest/)):

```sh
curl -Ls "https://github.com/versatiles-org/versatiles-rs/releases/latest/download/install-unix.sh" | sudo sh
```

That installs the latest stable release. To install a particular one — say, a release candidate — append its tag: `… | sudo sh -s v5.0.0-rc.3`.

### MacOS

Install VersaTiles via [Homebrew](https://docs.versatiles.org/guides/install_versatiles#homebrew-for-macos):

```sh
brew tap versatiles-org/versatiles
brew trust versatiles-org/versatiles
brew install versatiles
```

### NixOS

VersaTiles is available via `nixpkgs` (starting from version 24.05):

[![nixpkgs unstable](https://repology.org/badge/version-for-repo/nix_unstable/versatiles.svg?header=nixpkgs%20unstable)](https://repology.org/project/versatiles/versions)
[![nixpkgs stable 25.11](https://repology.org/badge/version-for-repo/nix_stable_25_11/versatiles.svg?header=nixpkgs%20stable%2025.11)](https://repology.org/project/versatiles/versions)
[![nixpkgs stable 25.05](https://repology.org/badge/version-for-repo/nix_stable_25_05/versatiles.svg?header=nixpkgs%20stable%2025.05)](https://repology.org/project/versatiles/versions)
[![nixpkgs stable 24.11](https://repology.org/badge/version-for-repo/nix_stable_24_11/versatiles.svg?header=nixpkgs%20stable%2024.11)](https://repology.org/project/versatiles/versions)
[![nixpkgs stable 24.05](https://repology.org/badge/version-for-repo/nix_stable_24_05/versatiles.svg?header=nixpkgs%20stable%2024.05)](https://repology.org/project/versatiles/versions)

Add this snippet to `configuration.nix`:

```nix
environment.systemPackages = with pkgs; [ versatiles ];
```

Alternatively, use it in a shell environment:

```nix
{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  buildInputs = with pkgs; [ versatiles ];
}
```

Find more details on [Nix search](https://search.nixos.org/packages?show=versatiles).

### Docker

Pull the latest [Docker image](https://github.com/versatiles-org/versatiles-docker) for easy deployment:

```sh
docker pull versatiles/versatiles
```

### npm (Node.js)

Install the Node.js bindings for use in JavaScript/TypeScript projects:

```sh
npm install @versatiles/versatiles-rs
```

#### Prerelease Versions

Test upcoming features with prerelease tags:

```sh
# Alpha (bleeding edge)
npm install @versatiles/versatiles-rs@alpha

# Beta (feature complete, testing)
npm install @versatiles/versatiles-rs@beta

# Release Candidate (final testing)
npm install @versatiles/versatiles-rs@rc
```

See all available versions:

```sh
npm view @versatiles/versatiles-rs versions
```

### Building with Cargo

Ensure you have [Rust installed](https://doc.rust-lang.org/cargo/getting-started/installation.html), then run:

```sh
cargo install versatiles
```

### Building from Source

Clone the repository and build VersaTiles manually:

```sh
git clone https://github.com/versatiles-org/versatiles-rs.git
cd versatiles-rs
cargo build --bin versatiles --release
cp ./target/release/versatiles /usr/local/bin/
```

### Building from Source on Debian/Ubuntu (with GDAL)

```sh
# Install system dependencies and Rust
sudo apt-get update
sudo apt-get install -y build-essential pkg-config git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# Clone, install GDAL, and build
git clone https://github.com/versatiles-org/versatiles-rs.git
cd versatiles-rs
./scripts/install-gdal.sh
cargo build --bin versatiles --release -F gdal

# Add to PATH
sudo ln -sf "$(pwd)/target/release/versatiles" /usr/local/bin/versatiles
```

### Verifying a Release Download

Every released tarball ships with a `.sha256` beside it, which both install scripts check before unpacking. A checksum only proves the archive arrived intact, though — it is served from the same place as the archive, so it does not tell you who built it.

Each tarball also carries a signed [build provenance attestation](https://docs.github.com/actions/security-guides/using-artifact-attestations): a Sigstore keyless signature recording the commit, workflow and runner that produced it. To check one:

```sh
gh attestation verify --owner versatiles-org versatiles-linux-gnu-x86_64.tar.gz
```

That fails on an archive someone rebuilt or modified, even if its checksum file was replaced to match.

---

## Quick Start

Get started with VersaTiles in 3 steps:

### 1. Verify Installation

```sh
versatiles --version
```

### 2. Download Sample Data

```sh
# Download a small region (Berlin, ~60MB)
versatiles convert --bbox=13.0,52.3,13.8,52.7 --bbox-border=3 https://download.versatiles.org/osm-vector/osm-vector.versatiles berlin.versatiles
```

### 3. Explore Your Data

```sh
# View tile information
versatiles probe berlin.versatiles

# Serve tiles locally
versatiles serve berlin.versatiles

# Access at http://localhost:8080
```

### Common Workflows

**Convert tile formats:**

```sh
versatiles convert input.mbtiles output.versatiles
```

**Filter by zoom level:**

```sh
versatiles convert --min-zoom=5 --max-zoom=12 input.versatiles output.versatiles
```

**Extract a region:**

```sh
versatiles convert --bbox=13.0,52.3,13.8,52.7 world.versatiles berlin.versatiles
```

---

## Usage

### Core Concepts

VersaTiles works with **tile containers** - files or directories containing map tiles organized by zoom level (z), column (x), and row (y).

**Supported formats:**

| Feature      | `.versatiles` | `.pmtiles` | `.mbtiles` | `.tar` | directory |
| ------------ | :-----------: | :--------: | :--------: | :----: | :-------: |
| Read         |      ✅       |     ✅     |     ✅     |   ✅   |    ✅     |
| Write        |      ✅       |     ✅     |     ✅     |   ✅   |    ✅     |
| Local file   |      ✅       |     ✅     |     ✅     |   ✅   |    ✅     |
| HTTP(S) read |      ✅       |     ✅     |     ❌     |   ❌   |    ❌     |
| SFTP read    |      ✅       |     ✅     |     ❌     |   ❌   |    ❌     |
| SFTP write   |      ✅       |     ✅     |     ❌     |   ✅   |    ❌     |

✅ = supported, ❌ = not supported. Remote read over HTTP/HTTPS and SFTP read require the streamable single-file formats (`.versatiles`, `.pmtiles`). SFTP write also takes `.tar`. SFTP needs the `sftp` feature. All formats store opaque tile blobs, so each works with both vector and raster tiles.

**Remote access:** VersaTiles can read remote `.versatiles` and `.pmtiles` files via HTTPS, and write to remote servers via SFTP (requires `sftp` feature):

```sh
versatiles serve https://download.versatiles.org/osm-vector/osm-vector.versatiles
```

#### SFTP host keys

SFTP connections verify the server's host key against `~/.ssh/known_hosts` before authenticating, following OpenSSH's `accept-new` policy:

- **Host already known, key matches** — connect.
- **Host not known yet** — record the key and connect, so a first connection is not a dead end. The new entry is appended; the rest of the file is left untouched.
- **Host known, key differs** — refuse to connect. Either the server was rebuilt, or the connection is being intercepted. If the change was expected, remove the stale line from `known_hosts`.

`VERSATILES_SFTP_KNOWN_HOSTS` points at a different file, or disables verification entirely when set to `off` — appropriate only for a host whose key changes by design, and it gives up the protection against a man-in-the-middle, including the password sent by URL authentication.

### Commands

Run `versatiles` to see available commands:

```text
Usage: versatiles [OPTIONS] <COMMAND>

Commands:
  convert  Convert between different tile containers
  merge    Merge many tile containers into one
  probe    Show information about a tile container
  export   Export tiles as ordinary files
  reduce   Reduce a tileset to what a style actually draws
  serve    Serve tiles via HTTP
  help     Show detailed help
  mosaic   Tile and assemble image mosaics
  dev      Some unstable developer tools
```

#### convert - Convert Between Tile Formats

Convert tiles between formats, filter by region or zoom, and transform coordinates.

**Basic conversion:**

```sh
versatiles convert input.mbtiles output.versatiles
```

**Advanced options:**

| Option                     | Description                                                                                                    | Example                                  |
| -------------------------- | -------------------------------------------------------------------------------------------------------------- | ---------------------------------------- |
| `--min-zoom`, `--max-zoom` | Filter zoom levels                                                                                             | `--min-zoom=5 --max-zoom=12`             |
| `--bbox`                   | Extract region (lon_min,lat_min,lon_max,lat_max)                                                               | `--bbox=13.0,52.3,13.8,52.7`             |
| `--bbox-border`            | Add border tiles around bbox                                                                                   | `--bbox-border=3`                        |
| `--compress`               | Set compression (uncompressed, gzip, brotli, zstd)                                                             | `--compress=brotli`                      |
| `--tile-format`            | Re-encode raster tiles (avif, jpg, png, webp), optionally with `,quality[,effort]`, or vector tiles (mvt, mlt) | `--tile-format=webp,80`                  |
| `--swap-xy`                | Swap X/Y coordinates (z/x/y → z/y/x)                                                                           | `--swap-xy`                              |
| `--flip-y`                 | Flip tiles vertically                                                                                          | `--flip-y`                               |
| `--dry-run`                | Check the pipeline and exit, reading no tiles                                                                  | `--dry-run`                              |
| `--writer-option`          | Format-specific output option (repeatable)                                                                     | `--writer-option=allow_unclustered=true` |
| `--force`                  | Replace a destination directory that is not empty                                                              | `--force`                                |
| `--resume`                 | Save the progress about every minute, and continue from there                                                  | `--resume`                               |
| `--stats`                  | Report CPU, memory and disk usage every 10 seconds and at the end                                              | `--stats`                                |
| `--stats-file`             | Write CPU, memory and disk usage once a second, as JSON Lines                                                  | `--stats-file=stats.jsonl`               |

**Elevation tiles.** Tiles whose tile schema says they hold heights (`dem/mapbox`, `dem/terrarium`, `dem/versatiles`) are re-encoded without loss when `--tile-format` names a format and no quality: a lossy encoder changes the color bytes a little, and each byte is part of a height. `webp` and `png` can do that; `avif` and `jpg` cannot, so `--tile-format=avif` on such tiles is refused unless you name a quality yourself (`--tile-format=avif,90`) and accept the loss. Other tiles get the encoder's default quality, as before.

**Measuring a run.** `--stats` logs how busy the cores are, how much memory is resident, and how much is read from and written to disk: every 10 seconds, and in total at the end. When the CPU share stays low, the iowait share (Linux only) tells whether the cores are waiting on storage. For a pipeline, the summary also has a row per operation: the tiles it delivered, the cores its own work kept busy, and how many requests waited for its tiles on average ("waited on"). The operation that is waited on much more than it waits on its own input is the one holding the others up, and the summary names it. Encoding tiles into their output format, including the format `raster_format` asks for, happens in the row "encode & write". `--stats-file` writes the same readings once a second as JSON Lines, to compare runs or to attach to an issue. To leave the destination out of the measurement, convert to `/dev/null`: every tile is still read, processed and encoded as for a `.versatiles` file, but nothing is written.

**How the output is written.** A conversion builds its output beside the destination, under a `.<name>.tmp` name, and moves it into place as the last step. The destination therefore only ever holds a complete container: a conversion that fails part-way leaves whatever was there before exactly as it was, and leaves nothing new behind. (A crash leaves the `.tmp` behind; the next run to that destination clears it.) Writing to a _new_ path costs no extra disk — the bytes live under one name and the move is free — but overwriting an existing output holds both copies until the move completes.

Writing to a directory replaces its entire contents, so a re-run over a smaller area cannot leave tiles from a previous run mixed in with the new ones. Because that deletes whatever else is inside, an existing non-empty directory is refused unless you pass `--force`. Overwriting a _file_ needs no such flag: that is atomic, and the previous output survives until the new one is complete.

If a conversion finishes writing but could not read every tile, the output is complete and readable but missing tiles. It is kept as `<name>.incomplete.<ext>` rather than published or deleted — the destination is untouched, and nothing downstream can mistake the partial result for the conversion that was asked for.

The output path can also be an SFTP URL (`sftp://[user[:pass]@]host[:port]/path`) to write directly to a remote server. This requires the `sftp` feature. Only formats that support streaming writes (`.versatiles`, `.pmtiles`, `.tar`) are supported over SFTP.

Remote writes follow the same rule: the upload goes to `.<name>.tmp` beside the destination and is moved into place at the end, so a failed upload never leaves a corrupt file under the name clients are fetching. Replacing an existing remote file is not a single step — SFTP's `rename` refuses an existing target — so the old one is moved to `.old` first and removed once the new one is in place. There is a brief moment where the destination does not exist; what cannot happen is losing the previous upload, which is restored if the move fails.

<a id="resuming-a-long-conversion"></a>

**Resuming a long conversion.** With `--resume`, a conversion saves its progress about every minute. If a server goes down, the disk fills up, the process is killed or the machine restarts, run the same command again and it continues:

```sh
versatiles convert --resume planet.vpl planet.versatiles
```

- The progress is kept in `.<name>.resume` beside the output. That directory is removed once the output is complete, and never because of an error. In a container, the output directory has to be a volume.
- A tile that cannot be read stops the run, naming the tile and the cause. It is asked for again next time, so repair or replace the source and continue. A tile the source simply does not have is no error.
- The pipeline, the options, the covered area and the VersaTiles version have to stay the same. Otherwise the run is refused; delete the directory to start over.
- A source file that changed in the meantime is only a warning, at the start and again at the end: tiles saved before that come from the old version. This compares size and date, or what a server tells about the file, so a change is not always noticed.
- It needs a local `.versatiles` output. For another format, convert that file afterwards.
- Pipelines with `raster_overview` or `dem_overview` also save what these need for the lower zoom levels. That is only possible if nothing but operations that work tile by tile follow, such as `filter`, `meta_update` or `raster_flatten`. Otherwise, for example in a stack, the run is refused at the start: write the part with the overview to a file first.
- If a pipeline builds the higher zoom levels of an overview but leaves them out (`raster_overview | filter level_max=8`), much is read between two saves, and lost when the run stops. A warning at the start tells how much. Write all levels and leave some out in a second conversion.
- A plain `convert` to the same output is refused while saved progress exists.

> [!WARNING]
> Once a conversion is finished, running the same command again starts a new one and replaces the output. So if something restarts it automatically, that has to stop after a success: with Docker, use `--restart on-failure`, not `always` or `unless-stopped`.

**Real-world examples:**

```sh
# Extract city region from world tiles
versatiles convert --bbox=13.0,52.3,13.8,52.7 \
  world.versatiles berlin.versatiles

# Compress tiles with maximum compression
versatiles convert --compress=brotli \
  uncompressed.tar compressed.versatiles

# Convert image format for smaller file size
versatiles convert --tile-format=webp \
  tiles.mbtiles tiles-webp.versatiles

# Fix coordinate system (TMS to XYZ)
versatiles convert --flip-y \
  tms-tiles.mbtiles xyz-tiles.versatiles

# Remote conversion with zoom filtering
versatiles convert --min-zoom=1 --max-zoom=10 \
  https://download.versatiles.org/osm-vector/osm-vector.versatiles \
  local-osm-filtered.versatiles

# Write directly to a remote server via SFTP (requires sftp feature)
versatiles convert tiles.mbtiles \
  sftp://user@host/path/to/output.versatiles
```

#### merge - Join Tile Containers

Merge many tile containers into one, without writing a VPL pipeline. Where more than one input has a tile, the earlier input takes priority. Inputs are anything `convert` reads, plus globs (quoted, matches sorted), `.txt` files and `@file` arguments listing one input per line.

```sh
versatiles merge -o merged.versatiles 'regions/*.versatiles' extra.pmtiles
```

| Option             | Description                                                                                                                       | Example             |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------------- | ------------------- |
| `--output`, `-o`   | Output tile container (required)                                                                                                  | `-o out.versatiles` |
| `--strategy`       | `first`: the first input's tile, as it is; `blend`: raster tiles composited; `layers`: vector tiles with the layers of all inputs | `--strategy=layers` |
| `--auto-overscale` | With `blend`: fill each input's gaps from its lower zoom levels                                                                   | `--auto-overscale`  |
| `--dry-run`        | List the inputs and exit, opening none                                                                                            | `--dry-run`         |

The output options of `convert` apply as well: `--min-zoom`, `--max-zoom`, `--bbox`, `--bbox-border`, `--compress`, `--tile-format`, `--writer-option` and `--force`.

Every input is opened, and its tile type checked, before any tile is read. Raster and vector inputs cannot be merged, `first` needs every input in the same tile format, `blend` takes only raster tiles and `layers` only vector tiles; the error names the input that differs. All inputs stay open until the output is written, so above 256 inputs `merge` warns about the open-file limit.

`merge` builds the same pipeline as a hand-written `from_stacked`, `from_stacked_raster` or `from_merged_vector`. For large raster mosaics, `versatiles mosaic assemble` reads the inputs in two passes and keeps memory within `--max-buffer-size`.

```sh
# Put an overlay's layers into a basemap's tiles
versatiles merge -o out.versatiles --strategy=layers basemap.versatiles overlay.mbtiles

# Inputs listed in a file, cut at zoom 14
versatiles merge -o out.pmtiles --max-zoom=14 @inputs.txt
```

#### probe - Inspect Tile Containers

Analyze tile containers to understand their contents and structure.

**Basic usage:**

```sh
versatiles probe tiles.versatiles
```

**Depth levels:**

| Level | Flag   | Scans              | Use Case                                                                                                                          |
| ----- | ------ | ------------------ | --------------------------------------------------------------------------------------------------------------------------------- |
| 1     | `-d`   | Container metadata | Quick info (zoom range, tile format)                                                                                              |
| 2     | `-dd`  | All tile sizes     | Find actual tile coverage and biggest tiles                                                                                       |
| 3     | `-ddd` | Tile contents      | Validate MVT 2.1 conformance; reports missing `extent`/`version`, duplicate layer names, polygon winding issues, degenerate rings |

**Probe options:**

| Option               | Description                                                                               | Example       |
| -------------------- | ----------------------------------------------------------------------------------------- | ------------- |
| `-d, --deep`         | Scan depth; repeat for more (`-d`, `-dd`, `-ddd`), as in the table above                  | `-dd`         |
| `--sample <PERCENT>` | With `-ddd`, read only that share of the deepest zoom level, in contiguous square windows | `--sample 10` |

**Examples:**

```sh
# Quick metadata check
versatiles probe tiles.versatiles -d

# Find actual zoom range with tiles
versatiles probe tiles.versatiles -dd

# Deep inspection with MVT validation
versatiles probe tiles.versatiles -ddd

# Probe remote container
versatiles probe https://download.versatiles.org/osm-vector/osm-vector.versatiles -d
```

When `-ddd` reports MVT spec issues the output includes a `fix:` line suggesting the correct `vector_repair` invocation. To apply repairs:

```sh
# fix structural issues and polygon winding in one pass
versatiles convert \
  '[,vpl](from_container filename="bad.versatiles" | vector_repair)' \
  fixed.versatiles

# also drop features whose geometry cannot be decoded
versatiles convert \
  '[,vpl](from_container filename="bad.versatiles" | vector_repair drop_offenders=true)' \
  fixed.versatiles
```

#### export - Take Tiles Out of a Container

`convert` keeps data as tiles. `export` writes it as ordinary files, and the extension of an output file says what it holds.

`export tile` writes one tile, decompressed unless `--raw` is given. Address it as `z/x/y`, or as the tile at a point with `--at lon,lat --zoom z`:

```sh
# One vector tile
versatiles export tile tiles.versatiles 14/8801/5373 -o tile.pbf

# The satellite tile at zoom 17 that contains a point
versatiles export tile satellite.versatiles --at 13.40,52.52 --zoom 17 -o berlin.webp

# The tile a pipeline produces, without writing a container
versatiles export tile pipeline.vpl 16/35210/21490 -o tile.webp
```

`export area` puts the raster tiles of a bbox together into one image, cropped to the bbox, at the resolution of `--zoom`. The format follows the extension: `.png`, `.webp` or `.jpg`. A world file (`.pgw`, `.wpw` or `.jgw`) next to it places the image in EPSG:3857. An image larger than `--max-pixels` (64 million by default) is refused rather than scaled down:

```sh
# Central Berlin at zoom 16, read from the server
versatiles export area https://download.versatiles.org/satellite.versatiles --bbox 13.37,52.505,13.385,52.515 --zoom 16 -o berlin.webp
```

Vector tiles export as GeoJSON: with `--as geojson` or a `.geojson` output file for one tile, and with a `.geojson` output file for an area. Coordinates are in degrees, and each feature gains the properties `$layer` and `$tile`. `--layer` keeps only the layers named. Tiles cut their features at the edge, so a feature that crosses tiles comes out in pieces, one per tile. In an area, `--clip` cuts every feature to the bbox:

```sh
# The buildings of one tile, on the terminal
versatiles export tile tiles.versatiles 14/8801/5373 --as geojson --layer buildings

# The buildings of an area, cut to the bbox
versatiles export area tiles.versatiles --bbox 13.39,52.515,13.41,52.525 --zoom 14 --layer buildings --clip -o buildings.geojson
```

#### reduce - Strip a Tileset to What a Style Draws

A tileset carries every layer, property and feature any style might ask for. A map that ships one style, or a few, needs far less than that. The VersaTiles `colorful` style reads `name` and no `name_*` at all, so every translation in a Shortbread tileset can go; several layers are drawn as plain geometry and need no properties whatsoever.

`reduce` reads a MapLibre style, works out what it actually draws, and renders a VPL pipeline that keeps only that.

**Basic usage:**

```sh
versatiles reduce --style colorful.json tiles.versatiles reduced.versatiles
```

**Reduce options:**

| Option          | Description                                                                                     | Example                          |
| --------------- | ----------------------------------------------------------------------------------------------- | -------------------------------- |
| `--style`, `-s` | MapLibre style JSON to reduce the tileset to (required). Repeatable                             | `-s colorful.json`               |
| `--source`      | ID of the style source the tileset is; required if the style draws several tilesets. Repeatable | `--source versatiles-shortbread` |
| `--print`       | Print the rendered VPL pipeline and exit, touching no tiles                                     | `--print`                        |

Only the style layers drawing the tileset count. A style that draws one vector tileset needs nothing more; style sources with the same `url` or `tiles` are one tileset, even under different IDs. A style that draws several, say a basemap and an overlay, is refused until `--source` names the one the tileset is, and so is a style that draws none of the tileset's layers: both would otherwise strip the tileset of what the map shows. Hidden style layers (`"visibility": "none"`) count for nothing; a map that shows one at runtime needs a style with it visible for the reduction.

**Several styles:**

A server that offers several themes or languages needs tiles that work for all of them. Repeat `--style`, and the result keeps everything that at least one of the styles draws:

```sh
versatiles reduce -s colorful.de.json -s colorful.fr.json -s gray.de.json tiles.versatiles reduced.versatiles
```

If the styles call the tileset's source by different IDs, repeat `--source` with all of them.

**Seeing the pipeline before running it:**

`--print` writes the pipeline rather than executing it, so the reduction can be reviewed, edited, or kept in a `.vpl` file as the source of truth:

```sh
versatiles reduce --print -s colorful.json tiles.versatiles
```

Because inline VPL is a first-class input, the printed pipeline pipes straight into `convert`:

```sh
versatiles reduce --print -s colorful.json tiles.versatiles \
  | versatiles convert "[,vpl]-" reduced.versatiles
```

The work is done by the `vector_reduce_to_style` pipeline operation, so the same reduction can be written directly in VPL without going through this subcommand:

```sh
versatiles convert \
  '[,vpl](from_container filename="tiles.versatiles" | vector_reduce_to_style style="colorful.json")' \
  reduced.versatiles
```

**What it guarantees:** the reduction may keep features the style never draws, but never drops one it does. Anything in the style that cannot be interpreted — an expression outside the filter vocabulary, say — widens to "keep" rather than being ignored. Zoom levels are clamped to the tileset's own pyramid, so a style drawing a layer from z17 against a tileset that stops at z14 keeps that layer's features in the z14 tiles rather than dropping them.

#### serve - HTTP Tile Server

Run a local or production tile server with advanced configuration.

**Basic usage:**

```sh
versatiles serve tiles.versatiles
# Access at http://localhost:8080
```

**Server options:**

| Option                    | Description                                            | Default |
| ------------------------- | ------------------------------------------------------ | ------- |
| `-i, --ip`                | Bind IP address                                        | 0.0.0.0 |
| `-p, --port`              | Port number; `0` picks a free one                      | 8080    |
| `-c, --config`            | YAML configuration file                                | -       |
| `-s, --static`            | Serve static content from a folder or tar (repeatable) | -       |
| `--minimal-recompression` | Fast serving (less compression)                        | false   |
| `--disable-api`           | Do not serve the source list at `/tiles/index.json`    | false   |
| `--follow-symlinks`       | Let a symlink in a static folder point outside it      | false   |
| `--cache-control`         | `Cache-Control` header for tiles and `tiles.json`      | 4 weeks |
| `--immutable`             | Versioned paths in `--static` sources (repeatable)     | -       |
| `--auto-shutdown`         | Shut down automatically after N milliseconds           | -       |
| `--styles-base-url`       | Public URL; offers styles (only with feature `styles`) | -       |

`--cache-control` defaults to `public, max-age=2419200, no-transform`: four
weeks, right for a public tile server. Set something shorter when the tiles
behind a URL change. The header is sent with tiles, the 204 of an empty tile
and `tiles.json`. It is not sent with a 404 or an error. The list of tile
sources at `/tiles/index.json` is the exception: it always carries the default
of four weeks.

Static files are sent with `Cache-Control: no-cache`, whatever
`--cache-control` says. Their URLs stay the same when the files change, so a
browser that kept them for weeks would mix a new `index.html` with old scripts
after an update. With `no-cache` it asks every time, and an unchanged file
costs an empty `304`. Set another value per static source with
`cache_control` in the configuration file, and mark versioned paths with
`immutable` to have them cached for a year (see "Static Content" below).

On the command line, `--immutable` marks versioned paths in every source given
with `--static`, for example the frontend's library folders:

```sh
versatiles serve -s frontend.br.tar --immutable 'assets/lib/*@*/**' osm.versatiles
```

It can be given several times. It doesn't apply to the `static` entries of a
configuration file, which have their own `immutable`, and without a `--static`
source it is refused.

**Tiles without data:**

A tile inside a tile source's zoom range that holds no data (open sea, or
outside the covered area) is answered by tile type:

| Request                                         | Vector | Raster |
| ----------------------------------------------- | ------ | ------ |
| Tile inside the zoom range, with data           | 200    | 200    |
| Tile inside the zoom range, without data        | 204    | 404    |
| Zoom level outside the tile source's zoom range | 404    | 404    |
| Coordinates that cannot exist, unknown source   | 404    | 404    |
| The tile cannot be read                         | 500    | 500    |
| The answer takes longer than 15 s, or overload  | 503    | 503    |

- A vector tile without data gets `204 No Content` and the `Cache-Control` of
  a tile. A map shows the same either way, and unlike a 404 it leaves no
  "Failed to load resource" line in the browser console.
- A raster tile without data gets `404 Not Found`, because MapLibre GL JS
  then shows the tile from a lower zoom level in its place; a 204 would be
  drawn as a transparent tile. A raster source with gaps at its high zoom
  levels keeps working that way. To fill such gaps on the server instead, see
  `raster_overscale` in `versatiles help pipeline`.
- A tile that exists but cannot be read (a damaged file, a remote source
  that refuses the request) gets `500 Internal Server Error`, without the
  `Cache-Control` of a tile, and the reason goes to the log. It is not a
  missing tile, and must not be kept as one by a proxy.
- A request that is not answered within 15 seconds, or that arrives while the
  server has more requests than it can queue, gets `503 Service Unavailable`
  with `Retry-After: 2`. That is what a remote source looks like that stopped
  answering, and also one that answers with a server error: the request to it
  is repeated until the 15 seconds are over.

Headers set under `extra_response_headers` in the configuration file are added
to every response, the 404, 500 and 503 included. A `Cache-Control` set there
replaces the one described here and puts it on errors too, so set the cache
header with `--cache-control` or `server.cache_control` instead.

`--minimal-recompression`, `--disable-api` and `--follow-symlinks` can be given
on their own or with `true`/`false`; left out, the configuration file decides.
Put a bare switch after the tile sources or before another option — a tile
source directly after it would be read as its value.

With `--port 0` the server binds a free port chosen by the operating system and
prints it to stdout as `VERSATILES_PORT=<port>` before serving, so a wrapper
script can discover where it landed.

By default a symlink in a folder served with `--static` may not resolve outside
that folder: `ln -s /etc/passwd public/passwd` makes `GET /passwd` a request for
a file the operator never put there, and the path is only checked as text.
Symlinks that stay inside the folder work either way — their target is being
served anyway. Pass `--follow-symlinks` to serve a tree of links deliberately.

Tiles and static files are sent with an `ETag`, so a client or cache whose copy
has expired can revalidate it with `If-None-Match` and get an empty
`304 Not Modified` while the data is unchanged. The tag is weak: it is derived
from the stored bytes, so it changes whenever the data does. Recompressing on
the fly keeps it, so one tile or file has one tag for every content encoding —
except for static files stored precompressed (`file.br` beside `file`, in a
folder or a tar): each stored variant is its own bytes, with its own tag.

**Custom tile IDs:**

Assign custom IDs to tile sources using bracket syntax:

```sh
# Bracket prefix: [id]source
versatiles serve [osm]tiles.versatiles

# Bracket suffix: source[id]
versatiles serve tiles.versatiles[osm]
```

Access tiles at `http://localhost:8080/tiles/{id}/{z}/{x}/{y}` (a file
extension such as `.pbf` may be appended to `{y}`; nothing else may) and the
TileJSON at
`http://localhost:8080/tiles/{id}/tiles.json`.

**Static content serving:**

```sh
# Serve tar archive at root
versatiles serve -s "static.tar.br" tiles.versatiles

# Serve with custom prefix
versatiles serve -s "[/assets]static.tar.gz" tiles.versatiles
# Access: http://localhost:8080/assets/...

# Multiple static sources (first match wins)
versatiles serve \
  -s "[/styles]styles.tar.br" \
  -s "[/fonts]fonts.tar.gz" \
  tiles.versatiles
```

**Styles:**

A build with the Cargo feature `styles` can also build MapLibre styles for its
tiles, in every theme and language of
[@versatiles/style](https://github.com/versatiles-org/versatiles-style). The
release binaries don't have this feature, because it adds a JavaScript engine.

```sh
versatiles serve --styles-base-url https://maps.example.org \
  -s frontend.br.tar "[osm-vector]osm.versatiles"
# e.g. /assets/styles/colorful/style.json, the same in German as de.json,
# and the list at /assets/styles/index.json
```

[CONFIG.md](versatiles/CONFIG.md#styles) describes how to choose the styles.

**Supported static formats:** `.tar`, `.tar.gz`, `.tar.br`, `.tar.zst`, directories

**Remote serving:**

`.versatiles` and `.pmtiles` containers can be served from `https://`, `http://`
or `sftp://` URLs; `.mbtiles`, `.tar` and directories have to be local.

```sh
# Serve remote tiles directly
versatiles serve https://download.versatiles.org/osm-vector/osm-vector.versatiles

# Mix local and remote sources
versatiles serve \
  [local]local.versatiles \
  [osm]https://download.versatiles.org/osm-vector/osm-vector.versatiles
```

**Configuration file:**

For production deployments, use YAML configuration (see [Configuration](#configuration) section):

```sh
versatiles serve -c production.yaml
```

For a full description of all configuration options:

```sh
versatiles help config
```

**Hot-reload (Linux/macOS):**

When started with `-c`, the server reloads its configuration without downtime on `SIGHUP`:

```sh
# Reload after editing production.yaml or replacing a container
kill -HUP $(pidof versatiles)
```

Tile sources are updated incrementally: an unchanged source is left alone, and one whose config or files changed is opened first and then swapped in, so it stays available throughout. If a source cannot be opened, the previous one keeps serving, the error is logged, and the next reload tries again. Static sources are handled the same way, and the new list is swapped in at once; where several static sources share a URL prefix and one of them cannot be built, none of the old ones is kept for it, because the prefix does not say which one it replaces. In-flight requests always complete against the version they started with.

Tile and static sources given on the command line stay, and so do the command line's settings: a reload applies them on top of the file again, as the start did. Of the settings, only `follow_symlinks` takes effect on a reload; the others need a restart. A config that names two tile sources for the same URL is refused as a whole: the error is logged and the server keeps running as it is.

**Replacing a container:**

A running server doesn't notice a replaced container by itself. To put a new version into service without a restart or failed requests:

1. Upload the new file under another name, next to the old one.
2. Rename it to the name of the old one (`mv new.versatiles tiles.versatiles`). Never overwrite the old file in place: the server is still reading it and would send wrong bytes as tiles. `versatiles convert` writes a local file this way already.
3. Send `SIGHUP`. The server opens the new file, swaps it in, and closes the old one.

This includes the VPL file of a pipeline and the files it names. A file that is only referred to by another one, such as the images of a GDAL `.vrt`, isn't checked, and neither are static sources; restart the server for those. A directory of tiles is opened again on every reload.

A container on an HTTP(S) server can't be kept open, so requests fail between its replacement and the reload. To avoid that, give each version its own URL, and change the config before the reload.

`versatiles convert` doesn't notice either when a local source is overwritten in place, and would mix both versions. So replace its sources by renaming as well, or wait until it has finished. On a network drive (NFS, SMB) or in a Docker bind mount of a single file, a replaced file may appear late or not at all; mount the folder instead of the file. A source read over HTTP(S) or SFTP gives an error if it turns out to be another version.

**Graceful shutdown:**

On `SIGTERM` (sent by `docker stop`, systemd and Kubernetes) and `SIGINT` (Ctrl+C) the server stops accepting connections, finishes the requests it is answering, and exits. It waits up to 5 seconds for them; a second signal exits at once.

#### dev - Developer Tools (Unstable)

Experimental tools for tile analysis and debugging.

**measure-tile-sizes** - Generate a visual heatmap of tile sizes:

```sh
versatiles dev measure-tile-sizes tiles.versatiles output.png

# With options
versatiles dev measure-tile-sizes \
  --level=14 \
  --scale=4 \
  tiles.versatiles output.png
```

Output: PNG image where brightness = 10*log2(tile_size). Use to identify large tiles or data quality issues.

**export-outline** - Export tile coverage as GeoJSON:

```sh
versatiles dev export-outline tiles.versatiles coverage.geojson

# Specify zoom level (default: max zoom)
versatiles dev export-outline --level=10 tiles.versatiles coverage.geojson
```

Output: GeoJSON polygon showing which areas have tiles. Useful for visualizing coverage in QGIS/Mapbox.

**print-tilejson** - Print TileJSON metadata:

```sh
# Compact JSON
versatiles dev print-tilejson tiles.versatiles

# Pretty-printed JSON
versatiles dev print-tilejson -p tiles.versatiles
```

Output: Standard TileJSON 3.0.0 format with attribution, bounds, zoom levels, etc.

#### help - Detailed Help Topics

Get detailed help for specific topics:

```sh
# Pipeline language reference
versatiles help pipeline

# Configuration file reference
versatiles help config

# Data source syntax (bracket notation, inline VPL, JSON)
versatiles help source

# Raw markdown output (for documentation)
versatiles help pipeline --raw
```

### VersaTiles Pipeline Language

The VersaTiles Pipeline Language (VPL) allows you to define tile-processing pipelines. Operations include merging multiple tile sources, filtering, and modifying tile content.

**Example of combining multiple vector tile sources:**

```text
from_merged_vector [
   from_container filename="world.versatiles",
   from_container filename="europe.versatiles" | filter level_min=5,
   from_container filename="germany.versatiles"
]
```

**Run a pipeline** from a `.vpl` file or inline via the `[,vpl](…)` source syntax, writing the result to a local or remote target or serving it live:

```sh
# read a remote pmtiles, drop high zoom levels, write the result back to SFTP
versatiles convert \
  '[,vpl](from_container filename="https://example.org/planet.pmtiles" | filter level_max=8)' \
  sftp://user@fileserver.example.org/tiles/overview.versatiles

# merge a remote base map with a local overlay and serve it live
versatiles serve '[,vpl](from_merged_vector [
  from_container filename="https://download.versatiles.org/osm-vector/osm-vector.versatiles",
  from_container filename="local-overlay.versatiles"
])'
```

See [Data Source Syntax](#data-source-syntax) for inline pipelines and `versatiles help source` for remote/SFTP details.

More details can be found in [versatiles_pipeline/README.md](https://github.com/versatiles-org/versatiles-rs/blob/main/versatiles_pipeline/README.md).

### Data Source Syntax

All commands accept flexible data source expressions. You can override the auto-detected name and container type using bracket notation:

```text
[name,type]path     # prefix notation
path[name,type]     # postfix notation
```

This also enables **inline VPL pipelines** — define a pipeline directly on the command line without creating a `.vpl` file:

```sh
versatiles convert \
  "[,vpl](from_container filename='input.versatiles' | filter level_max=12)" \
  output.versatiles
```

Run `versatiles help source` for the full syntax reference including JSON format.

---

## Configuration

For production deployments, use YAML configuration files for fine-grained control over the tile server.

### Basic Configuration

```yaml
server:
  ip: 0.0.0.0
  port: 8080
  minimal_recompression: false # true = faster, larger responses
  disable_api: false # true = no /tiles/index.json listing of the tile sources

tiles:
  - name: osm
    src: "./tiles/osm.versatiles"
  - name: satellite
    src: "https://tiles.example.com/sat.versatiles"

static:
  - src: "./static"
    prefix: "/"
```

**Start with config:**

```sh
versatiles serve -c config.yaml
```

### Key Features

**CORS Configuration** - Control cross-origin access:

```yaml
cors:
  allowed_origins:
    - "https://example.org" # Exact origin
    - "https://*.dev.example.org" # Any subdomain
    - "https://example.org:*" # Any port on that host
    - "null" # Sandboxed iframes, file://
    - "/^https://.*\\.example\\.org$/" # Regex, anchored
  max_age_seconds: 86400
```

The first four forms are matched on the parts of an origin — scheme, host labels, port — so they cannot be extended from either end.

Any other use of `*` is refused at startup, and the error names a replacement. Versions before 5.0 accepted open-ended globs that matched on raw string edges: `https://example.*` also allowed `https://example.attacker.test`, `*example.org` allowed `https://notexample.org`, and a scheme-less `*.example.org` allowed `http://` as well as `https://`. Use `https://*.example.org` for subdomains and `https://example.org:*` for ports. A regex must be anchored with `^...$`; `/example\.org/` is refused.

**Caching** - Set the `Cache-Control` of tiles and `tiles.json`:

```yaml
server:
  cache_control: "public, max-age=86400"
```

**Custom Response Headers** - Add headers to every response:

```yaml
extra_response_headers:
  Timing-Allow-Origin: "*"
  X-Robots-Tag: "noindex"
```

These are added to every response, errors included, and replace a header of the same name the server would have set. That makes this the wrong place for `Cache-Control`: a 404 or a 500 would then be cached like a tile. The same goes for a CDN's own cache header (`CDN-Cache-Control`, `Surrogate-Control`) unless your CDN ignores it on errors.

Every response carries `X-Content-Type-Options: nosniff` by default, so a browser uses the `Content-Type` the server sent instead of guessing from the bytes — a file with an unknown extension is served as `application/octet-stream`, and a browser left to guess may decide it is HTML. Setting the header in `extra_response_headers` overrides the default.

**Multiple Tile Sources** - Serve multiple tile sets:

```yaml
tiles:
  # Local file
  - name: city
    src: "./city.versatiles"

  # Remote HTTPS
  - name: osm
    src: "https://download.versatiles.org/osm-vector/osm-vector.versatiles"

  # MBTiles format
  - name: elevation
    src: "./terrain.mbtiles"

  # VPL pipeline (processed on-the-fly)
  - name: processed
    src: "./pipeline.vpl"
```

Access tiles at: `http://localhost:8080/tiles/{name}/{z}/{x}/{y}`

**Static Content** - Serve styles, fonts, and sprites:

```yaml
static:
  # Tar archive at root
  - src: "./static.tar.br"
    prefix: "/"
    cache_control: "no-cache" # the default
    immutable: ["assets/lib/*@*/**"] # versioned folders: cached for a year

  # Directory at custom path
  - src: "./public"
    prefix: "/assets"
```

Supported formats: directories, `.tar`, `.tar.gz`, `.tar.br`, `.tar.zst`

`immutable` lists the paths whose URL contains a version, so that their
content never changes under that URL. Those files are sent with
`Cache-Control: public, max-age=31536000, immutable`: a browser keeps them for
a year and does not ask again, not even on a reload. A pattern is a path inside
the source, without its `prefix`, so a pattern from a bundle's documentation
works wherever the bundle is mounted. `*` matches within one path segment, and
`**` as a whole segment matches any number of segments. Let a pattern match only
versioned folders, `assets/lib/*@*/**` rather than `assets/lib/**`: if the
bundle changes its layout, an outdated pattern then matches nothing, and the
files fall back to `cache_control` instead of staying in browsers for a year.

### Complete Example

```yaml
server:
  ip: 0.0.0.0
  port: 8080
  minimal_recompression: false
  cache_control: "public, max-age=86400"

cors:
  allowed_origins:
    - "https://myapp.com"
    - "https://*.myapp.dev"
  max_age_seconds: 86400

tiles:
  - name: basemap
    src: "https://download.versatiles.org/osm-vector/osm-vector.versatiles"
  - name: satellite
    src: "./satellite.mbtiles"

static:
  - src: "./styles.tar.br"
    prefix: "/styles"
  - src: "./fonts.tar.gz"
    prefix: "/fonts"
```

### Full Reference

For complete configuration documentation, see:

- [versatiles/CONFIG.md](https://github.com/versatiles-org/versatiles-rs/blob/main/versatiles/CONFIG.md) - Full reference (auto-generated)

Or run:

```sh
versatiles help config
```

### Global Options

These accept the same values on every subcommand:

| Option           | Description                                                 | Environment variable       |
| ---------------- | ----------------------------------------------------------- | -------------------------- |
| `-v, --verbose`  | More logging: `-v` debug, `-vv` trace (default: info)       | -                          |
| `-q, --quiet`    | Less logging: `-q` warnings, `-qq` errors, `-qqq` none      | -                          |
| `--cache-dir`    | Directory for temporary cache files                         | `VERSATILES_CACHE_DIR`     |
| `--ssh-identity` | SSH identity file for SFTP authentication                   | `VERSATILES_SSH_IDENTITY`  |
| `--netrc`        | Passwords for HTTP URLs naming only a user, from `~/.netrc` | `VERSATILES_HTTP_NETRC=on` |

The flag wins where both are set.

### Environment Variables

VersaTiles supports the following environment variables:

- `VERSATILES_CACHE_DIR` - Enable disk-based tile caching. This is useful if you want to convert large tile sets with the `from_gdal_raster`, `raster_overview` or `dem_overview` VPL operations but have limited memory. With an overview, `convert --resume` also keeps these tiles on disk. Example: `VERSATILES_CACHE_DIR=/tmp/versatiles_cache`
- `VERSATILES_SSH_IDENTITY` - SSH identity (private key) file used for SFTP authentication.
- `VERSATILES_HTTP_NETRC` - Set to `on` to let an HTTP(S) URL that names a user but no password, such as `https://alice@dav.example.org/tiles.pmtiles`, take the password from `~/.netrc` (or the file `NETRC` names), from the entry whose `machine` is the host and whose `login` is the user. Sent only over `https`, or over `http` to this machine. Off by default, so that a pipeline someone else wrote cannot sign in with your password. See `versatiles help source`.
- `VERSATILES_MAX_TILES` - Refuse a conversion whose pyramid holds more than this many tiles (default `10000000000`). Guards against a source advertising a pyramid too deep to ever finish. Set to `0` to disable.
- `VERSATILES_MEMORY_LOG_SECS` - Interval in seconds for logging the process's resident memory during long commands (default `60`); set to `0` to disable. Reads `/proc/self/status`, so it is Linux-only and a no-op elsewhere. Useful when a conversion is being killed by the OOM killer, which the process cannot report itself.

Network resilience for remote reads/writes (HTTP and SFTP) over long-running transfers:

- `VERSATILES_NET_MAX_RETRIES` - Retries after the first attempt for each network read/write (default `32`).
- `VERSATILES_NET_RETRY_BASE_MS` - Initial retry backoff in milliseconds; doubles each retry (default `1000`).
- `VERSATILES_NET_RETRY_MAX_MS` - Upper bound for a single retry backoff in milliseconds (default `60000`). With the defaults, a single operation tolerates roughly 25–30 minutes of continuous failure before giving up, so a long unattended transfer survives a storage/CDN outage instead of aborting.

SFTP connection tuning:

- `VERSATILES_SFTP_TIMEOUT_MS` - Per-operation SFTP API timeout in milliseconds (default `30000`). Raise it if you see "API timeout expired" / "draining incoming flow" errors on congested links.
- `VERSATILES_SFTP_KEEPALIVE_SECS` - TCP and SSH keepalive interval in seconds (default `15`), keeping connections alive across idle gaps.
- `VERSATILES_SFTP_MAX_CONNECTIONS` - Maximum number of pooled SFTP connections per server.
- `VERSATILES_SFTP_KNOWN_HOSTS` - Known-hosts file used to verify SFTP server keys (default `~/.ssh/known_hosts`). Set it to `off` to skip verification, which also skips the protection against a man-in-the-middle. See [SFTP host keys](#sftp-host-keys).

Memory for tile-gathering operations:

- `VERSATILES_MAX_TILES_IN_FLIGHT` - Upper bound on the number of raw source tiles held in memory at once by operations that combine sources (`from_merged_vector`, `from_stacked`, `from_stacked_raster`); default `2048`. Peak memory ≈ this × the largest tile size, so lower it for very large tiles or many sources (e.g. `512`), or raise it for more read-ahead on small tiles.
- `VERSATILES_OVERVIEW_CACHE_MB` - Memory in megabytes for the block cache `raster_overview` and `dem_overview` build lower zoom levels through (default `2048`). Half of it is reserved for blocks a traversal has already scheduled a consumer for, which is what lets a depth-first conversion build every tile exactly once; the rest is split evenly across zoom levels, keeping the low zooms — the ones that cost the most to rebuild — resident. Raise it if a conversion warns that the reserved half is full, which means some blocks are being built twice.
- `VERSATILES_OVERVIEW_REQUEST_TILES` - Ceiling on how many source tiles one _single-tile_ request may read while `raster_overview` or `dem_overview` builds it (default `16384`); `0` removes it. The cost is counted before anything is read, so a request over the ceiling is refused at once. Building a low zoom level on demand costs up to `256 x 4^(levels below the base)` source tiles, and the whole base level for zoom 0, so over a dense source a request for a very low zoom is work for a conversion rather than for someone waiting on a response. Bulk streaming — what a conversion does — is never limited.

Memory for reading containers (PMTiles / VersaTiles):

- `VERSATILES_CHUNK_MAX_BYTES` - Maximum size of a single coalesced byte-range read when streaming tiles, in bytes (default `67108864` = 64 MiB). Each chunk is read as one in-memory blob.
- `VERSATILES_CHUNK_READ_MEMORY` - Budget for total in-flight chunk-read bytes (default `268435456` = 256 MiB). The number of chunks read concurrently is `budget / chunk_size`, so peak read memory stays near this value regardless of CPU count. Lower it on memory-constrained machines, or raise it to read further ahead on fast links. `mosaic assemble` scans up to 8 inputs at the same time and splits the budget between them.
- `VERSATILES_MAX_DECOMPRESSED_BYTES` - Ceiling on the result of a single decompression, in bytes (default `268435456` = 256 MiB); `0` removes it. Compressed data in a container is untrusted input, and gzip, Brotli and Zstd all expand zeroes by a factor of a thousand or more, so without a ceiling a small crafted file decides how much memory the process asks for. The ceiling is far above anything the formats produce in practice — the largest blob VersaTiles decompresses in one call is a `.versatiles` block index, under a megabyte — so raise it only if a legitimate input hits it.
- `VERSATILES_MAX_HTTP_BODY_BYTES` - Ceiling on a whole HTTP response body read from a remote source, in bytes (default `268435456` = 256 MiB). Applies to reads that fetch an entire document — a remote `.vpl`, a file a pipeline names by URL, a TileJSON, a file served from a remote static folder — where nothing in the request says how much to expect. Range reads are not covered by it: they are bounded by the range they asked for, and a response carrying a different number of bytes is refused regardless of this setting.

Memory for writing `.versatiles` containers:

- `VERSATILES_WRITE_TILE_BUFFER` - Number of compressed tiles buffered between the parallel compressor and the serial writer (default `64`). Tiles are streamed straight to the output, so peak writer memory is ≈ this × the tile size — independent of how large a block is. Lower it for very large tiles on memory-constrained machines, or raise it for more write-ahead.

**Example usage:**

```sh
# In one line
VERSATILES_CACHE_DIR=/var/cache/versatiles versatiles serve tiles.versatiles

# or
export VERSATILES_CACHE_DIR=/tmp/versatiles_cache
versatiles serve https://download.versatiles.org/osm-vector/osm-vector.versatiles
```

### Running a Public Server

`versatiles serve` protects itself from overload, but it does not tell clients apart. It applies these limits to everyone together:

| Limit                        | Value | Past it                             |
| ---------------------------- | ----- | ----------------------------------- |
| Open connections             | 2048  | new connections wait to be accepted |
| Requests in progress         | 256   | requests queue, then get a 503      |
| Time to send request headers | 20 s  | the connection is closed            |
| Idle keep-alive connection   | 20 s  | the connection is closed            |
| Connection with no traffic   | 60 s  | the connection is closed            |
| Time to answer one request   | 15 s  | the request gets a 503              |

So a single client can still use up the shared limits. On a server that is reachable from the internet:

- **Put a reverse proxy or CDN in front** (nginx, Caddy, or similar). It adds TLS, which `versatiles serve` doesn't have, and per-client rate and connection limits, which it doesn't do either. Then bind VersaTiles to the loopback interface with `--ip 127.0.0.1`, so it can only be reached through the proxy. The default, `0.0.0.0`, listens on every interface.
- **Run it as an unprivileged user** that can read the tile files and nothing else. Ports above 1024 need no root, and the proxy can listen on 80 and 443.
- **Raise the open-file limit** above the connection limit, for example `LimitNOFILE=8192` in a systemd unit. Many systems default to 1024.
- **Don't serve pipelines you didn't write.** A `.vpl` can make the server fetch any URL, including ones on your local network. See [SECURITY.md](SECURITY.md).
- **Keep it up to date.** Security fixes come as patch releases, and the release binaries can be scanned for vulnerable dependencies; see [Checking a deployed binary](SECURITY.md#checking-a-deployed-binary).

---

## GDAL support

`versatiles` supports GDAL since v1.0.0. However, this is still experimental.

For older national coordinate systems, such as those of Great Britain, Austria and the Netherlands, PROJ needs [grid files](https://proj.org/resource_files.html) to place the images accurately. Many GDAL packages lack them, so for European systems, `versatiles` downloads a missing file from `cdn.proj.org` once and keeps it in PROJ's user folder. Elsewhere, or without a connection, it warns and uses a less accurate conversion. Set `PROJ_NETWORK=OFF` to turn the downloads off, and install the files yourself with `projsync --file <name>`.

ECW images (version 2) can be read in these builds too, although GDAL itself needs a proprietary SDK for them.

### Building with GDAL support

If you require GDAL support:

1. Install GDAL via your system package manager: `./scripts/install-gdal.sh`
   (Supports Debian/Ubuntu, Alpine, and macOS via Homebrew)
2. Build with the `gdal` feature: `cargo build -F gdal --release`

---

## Development

VersaTiles is built with Rust and includes Node.js bindings (NAPI-RS).

### Prerequisites

**Required:**

- Rust 1.98+ ([installation](https://www.rust-lang.org/tools/install))
- Node.js 22.12+ (for Node.js bindings)

**Optional:**

- [Lefthook](https://github.com/evilmartians/lefthook) - Pre-commit hooks
- GDAL 3.x - For GDAL support ([build instructions](#building-with-gdal-support))

### Setup

```bash
# Clone repository
git clone https://github.com/versatiles-org/versatiles-rs.git
cd versatiles-rs

# Build debug version
cargo build --bin versatiles

# Run tests
cargo test

# Run binary
./target/debug/versatiles --version
```

### Development Workflow

#### Running All Checks

Verify code quality before committing:

```bash
./scripts/check.sh
```

This runs:

- **Rust:** formatting (rustfmt), linting (clippy), type-checking, tests, doc tests
- **Node.js:** formatting (Prettier), linting (ESLint), type-checking (TypeScript), tests (Vitest)

#### Quick Fixes

**Rust:**

```bash
# Auto-format
cargo fmt-all

# Auto-fix clippy warnings
cargo clippy --fix

# Run specific tests
cargo test raster_overscale
cargo test --package versatiles_pipeline
```

**Node.js:**

```bash
cd versatiles_node

# Auto-fix all issues
npm run fix

# Individual tasks
npm run format        # Prettier
npm run lint:fix      # ESLint auto-fix
npm run typecheck     # TypeScript check
npm test              # Vitest
```

#### Building

**Debug build (fast compilation, slow execution):**

```bash
cargo build --bin versatiles
# Output: ./target/debug/versatiles
```

**Release build (slow compilation, fast execution):**

```bash
cargo build --bin versatiles --release
# Output: ./target/release/versatiles
```

**With GDAL support:**

```bash
# Install GDAL (via system package manager)
./scripts/install-gdal.sh

# Build with GDAL feature
cargo build --bin versatiles --release -F gdal
```

#### Testing

```bash
# All tests
cargo test

# Specific package
cargo test --package versatiles_core
cargo test --package versatiles_pipeline

# Specific test
cargo test raster_overscale

# With output
cargo test -- --nocapture

# Ignored tests (long-running)
cargo test -- --ignored
```

#### Documentation

```bash
# Generate docs
cargo doc --no-deps --open

# Test docs
cargo test --doc
```

### Pre-commit Hooks (Recommended)

Install [Lefthook](https://github.com/evilmartians/lefthook) for automatic quality checks:

```bash
# macOS
brew install lefthook

# Linux
curl -fsSL https://raw.githubusercontent.com/evilmartians/lefthook/main/install.sh | sh

# Windows
scoop install lefthook

# Enable hooks
lefthook install
```

**Hook behavior:**

- **pre-commit:** Fast checks (formatting, basic linting)
- **pre-push:** Full checks (all tests, clippy, type-checking)

**Skip hooks when needed:**

```bash
# Skip pre-commit
LEFTHOOK=0 git commit -m "message"

# Skip pre-push
git push --no-verify
```

### Node.js Bindings Development

See [versatiles_node/CONTRIBUTING.md](versatiles_node/CONTRIBUTING.md) for detailed workflow.

**Quick reference:**

```bash
cd versatiles_node

# Install dependencies
npm install

# Build Rust bindings
npm run build

# Build debug (faster compilation)
npm run build:debug

# Run tests
npm test

# Full check before commit
npm run check
```

### Contributing

We welcome contributions! Please:

1. **Fork and create a feature branch:**

   ```bash
   git checkout -b feature/my-feature
   ```

2. **Make changes and test:**

   ```bash
   ./scripts/check.sh
   ```

3. **Commit with clear messages:**

   ```bash
   git commit -m "feat: add new feature"
   ```

4. **Push and create pull request:**

   ```bash
   git push origin feature/my-feature
   ```

**Commit message format:**

- `feat:` New feature
- `fix:` Bug fix
- `docs:` Documentation only
- `style:` Formatting, no code change
- `refactor:` Code restructuring
- `test:` Adding tests
- `chore:` Maintenance tasks

---

## Repository Structure

### Code

- **/versatiles/** - Main library and binary
- **/versatiles_container/** - Handles tile containers (`*.versatiles`, `*.mbtiles`, `*.pmtiles`, etc.)
- **/versatiles_core/** - Core data types and utilities
- **/versatiles_derive/** - Derive macros for the library
- **/versatiles_ecw/** - Reads ECW images
- **/versatiles_geometry/** - Handles geometric data (OSM, GeoJSON, vector tiles, etc.)
- **/versatiles_image/** - Manages image data (PNG, JPEG, WEBP)
- **/versatiles_pipeline/** - VersaTiles Pipeline for efficient tile processing

Dependencies of the versatiles packages:

```mermaid
---
config:
  layout: elk
---
flowchart TB
    versatiles --> versatiles_container
    versatiles --> versatiles_core
    versatiles --> versatiles_derive
    versatiles --> versatiles_geometry
    versatiles --> versatiles_image
    versatiles --> versatiles_pipeline
    versatiles_container --> versatiles_core
    versatiles_container --> versatiles_derive
    versatiles_container --> versatiles_geometry
    versatiles_container --> versatiles_image
    versatiles_core --> versatiles_derive
    versatiles_geometry --> versatiles_core
    versatiles_geometry --> versatiles_derive
    versatiles_image --> versatiles_core
    versatiles_image --> versatiles_derive
    versatiles_node --> versatiles
    versatiles_node --> versatiles_container
    versatiles_node --> versatiles_core
    versatiles_node --> versatiles_geometry
    versatiles_pipeline --> versatiles_container
    versatiles_pipeline --> versatiles_core
    versatiles_pipeline --> versatiles_derive
    versatiles_pipeline --> versatiles_ecw
    versatiles_pipeline --> versatiles_geometry
    versatiles_pipeline --> versatiles_image
```

### Helpers

- **/docker/** - Dockerfile for Linux builds
- **/testdata/** - Test files for validation
- **/scripts/** - Development and CI/CD automation scripts — see [scripts/README.md](scripts/README.md) for the full reference. Most commonly used: `check.sh`, `build-release-with-gdal.sh`.

---

## Using as a Library

VersaTiles can be used as a command-line tool or integrated into Rust projects as a library. Check out [crates.io](https://crates.io/crates/versatiles) and [docs.rs](https://docs.rs/versatiles/latest/versatiles/) for more details.

---

## Versioning

Version numbers follow semantic versioning for what you build on: the container formats, the commands `convert`, `probe` and `serve` with their documented options, and the URLs of tiles and TileJSON as documented (`/tiles/{name}/{z}/{x}/{y}`, `/tiles/{name}/tiles.json`). These change in a major release only.

The pipeline language and its operations, the status codes of everything but a tile with data and the Rust API may change in a minor release. Such a change is listed under "Upgrading" in the [release notes](https://github.com/versatiles-org/versatiles-rs/releases), and a removed parameter is an error that names its replacement. If you depend on the Rust crates, pin the minor version (`versatiles = "~5.1"`). The details are in [RELEASING.md](./RELEASING.md#version-strategy).

---

## Additional Information

For advanced usage, guides, and detailed documentation, visit the [official documentation](https://docs.versatiles.org/).

---

## For Maintainers

### Creating a Release

See [RELEASING.md](./RELEASING.md) for the complete release process.

Quick version:

```bash
# Interactive mode - select release type from menu
./scripts/release-package.sh

# Or use command-line argument
./scripts/release-package.sh patch  # or minor/major/alpha/beta/rc/dev

# Push to trigger automated release
git push origin main --follow-tags
```

The GitHub Actions workflow will automatically:

- Build CLI binaries for 8 platforms (Linux gnu/musl x64/arm64, macOS x64/arm64, Windows x64/arm64)
- Build NAPI-RS bindings for Node.js (8 platform-specific packages)
- Publish to npmjs.com (@versatiles/versatiles-rs + 8 platform-specific packages)
- Create GitHub release with CLI binaries
- Trigger Docker and Homebrew updates

---

## Contributing

VersaTiles is actively developed, and contributions are welcome! If you find bugs, need features, or want to contribute, please check the [GitHub repository](https://github.com/versatiles-org/versatiles-rs) and submit an issue or pull request.

---

## Sponsors

VersaTiles is free and open source, and its sponsors fund its servers and development. If you or your organisation rely on it, please support it through [GitHub Sponsors](https://github.com/sponsors/versatiles-org) or [Open Collective](https://opencollective.com/versatiles).

[![VersaTiles sponsors](https://versatiles.org/sponsors/sponsors-readme.png)](https://versatiles.org/sponsors/)

---

## License

This project is licensed under the MIT License. See the [LICENSE](LICENSE) file for details.
