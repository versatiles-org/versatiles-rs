# Scripts

Development, testing, and CI/CD automation scripts for the VersaTiles Rust workspace.

Run any of them as `./scripts/<name>` from anywhere in the repository.

## Build

| Script                                                     | Purpose                                                                                                           |
| ---------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `build-debug-with-gdal.sh`                                 | Build the debug binary with GDAL support enabled                                                                  |
| [`build-release-with-gdal.sh`](#build-release-with-gdalsh) | Build the release binary with GDAL support. Optionally installs it to `/usr/local/bin`                            |
| `build-docker-gdal.sh`                                     | Build the GDAL-enabled Docker image (`versatiles-gdal`) from `docker/gdal-debian.Dockerfile`                      |
| `build-docker-images.sh`                                   | Build and smoke-test Docker images for all supported Linux base images (debian, alpine, scratch) on `linux/amd64` |
| `build-docs.sh`                                            | Generate Rust API documentation with `cargo doc`                                                                  |
| `build-docs-readme.sh`                                     | Regenerate the pipeline and config reference READMEs from the built binary                                        |
| `update-style-library.sh`                                  | Update the copy of `@versatiles/style` that the feature `styles` runs, and its reference data                     |
| `build-style-references.mjs`                               | Write the hashes of the styles that Node.js builds, for the tests; run by `update-style-library.sh`               |

## Check / Quality

| Script                     | Purpose                                                                                                                   |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `check.sh`                 | Run all quality checks: Rust, Node.js, and Markdown. Run this before committing or opening a pull request                 |
| `check-rust.sh`            | Run all Rust quality checks across the workspace                                                                          |
| `check-node.sh`            | Run all Node.js quality checks for the `versatiles_node` package                                                          |
| `check-markdown.sh`        | Lint all Markdown files in the repository with `markdownlint-cli2`                                                        |
| `check-reduce-cases.mjs`   | Check the features the `vector_reduce_to_style` cases say are drawn against MapLibre's style-spec; run by `check-rust.sh` |
| `check-release-profile.py` | Check that `versatiles/Cargo.toml` carries the workspace's release profile, for `cargo install`; run by `check-rust.sh`   |
| `check-crate-licenses.sh`  | Check that every crate the workspace publishes contains `LICENSE`; run by `check-rust.sh`                                 |
| `format.sh`                | Auto-format the codebase in place — the write-mode counterpart to `check.sh`                                              |

## Test

| Script                                             | Purpose                                                                                                                                    |
| -------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| [`test-unix.sh`](#test-unixsh)                     | Developer test script: format, lint, and test the Rust workspace on Unix                                                                   |
| [`test-windows.ps1`](#test-windowsps1)             | Run Rust quality checks on Windows (PowerShell equivalent of `test-unix.sh`)                                                               |
| [`test-coverage.sh`](#test-coveragesh)             | Generate code coverage reports with `cargo llvm-cov`                                                                                       |
| [`test-timing.sh`](#test-timingsh)                 | Measure and analyse per-test runtimes to identify slow tests                                                                               |
| `perf-benchmarks.sh`                               | Run all unit tests with per-test timing via libtest's `--report-time` flag                                                                 |
| `bench-lossless.sh`                                | Run lossless compression benchmarks for WebP and PNG image formats                                                                         |
| [`selftest-versatiles.sh`](#selftest-versatilessh) | Smoke-test the versatiles binary with a convert and serve command                                                                          |
| `smoke-test-release.sh`                            | Download a published release archive (and `.deb`), check its checksum and provenance, and run it: probe, convert, serve with HTTP requests |
| `smoke-test-npm.mjs`                               | Run the published npm package from an empty project: both entry points, read, convert, serve                                               |

## Install

| Script                                             | Purpose                                                                                                           |
| -------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| [`install-gdal.sh`](#install-gdalsh)               | Install GDAL development libraries via the system package manager                                                 |
| [`install-unix.sh`](#install-unixsh)               | Install the VersaTiles binary on Unix by downloading the correct precompiled release binary                       |
| [`install-from-source.sh`](#install-from-sourcesh) | Build the latest stable release from source with all features, GDAL included, and install it with `cargo install` |
| [`install-windows.ps1`](#install-windowsps1)       | Install the VersaTiles binary on Windows by downloading the correct precompiled release binary                    |

## Release & Maintenance

| Script                                     | Purpose                                                                                  |
| ------------------------------------------ | ---------------------------------------------------------------------------------------- |
| [`release-package.sh`](#release-packagesh) | Interactively create a versioned release by bumping the version, tagging, and committing |
| `sync-version.sh`                          | Validate and optionally sync the version between `Cargo.toml` and `package.json`         |
| `upgrade-deps.sh`                          | Upgrade the Rust, fuzz and npm dependencies and the copy of `@versatiles/style`          |
| `audit-unused-deps.sh`                     | Find unused dependencies in the workspace with `cargo machete`                           |
| [`clean-target.py`](#clean-targetpy)       | Reclaim disk space in `target/` without deleting what is still in use                    |

## Analysis & Profiling

| Script                                                                   | Purpose                                                                                                            |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------ |
| [`analyze-binary-size.sh`](#analyze-binary-sizesh)                       | Analyse the size of the release binary, breaking down contributions by crate and dependency                        |
| `doc-coverage-report.sh`                                                 | Generate a documentation coverage report for all public API items                                                  |
| `profile-macos.sh`                                                       | Profile the versatiles binary on macOS using Instruments (CPU Profiler)                                            |
| `stress-ddos.sh`                                                         | Load-test a local tile server with parallel HTTP requests                                                          |
| [`bench-container-initialisation.sh`](#bench-container-initialisationsh) | Measure how long each container reader takes to open, with and without a pyramid scan                              |
| [`benchmark_server.sh`](#benchmark_serversh)                             | Measure average server response time over a 21x21 grid of tile requests                                            |
| [`bench-raster-mask.sh`](#bench-raster-masksh)                           | Measure how `raster_mask` scales with GeoJSON complexity, separating fully-inside, fully-outside and partial tiles |

## CI / Workflow

| Script                                               | Purpose                                                                                                                                                                       |
| ---------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `workflow-create-release.sh`                         | Takes the newest version tag and the previous stable one, assembles a changelog from the commits between them, and creates a draft pre-release. For use inside GitHub Actions |
| [`workflow-pack-upload.sh`](#workflow-pack-uploadsh) | CI script: package a compiled binary as `.tar.gz` and upload it to a GitHub release                                                                                           |
| `workflow-pack-upload.ps1`                           | PowerShell equivalent of `workflow-pack-upload.sh` for Windows CI runners                                                                                                     |

## Usage notes

Scripts not listed here take no arguments.

### `build-release-with-gdal.sh`

```sh
./scripts/build-release-with-gdal.sh [--install]
```

Requires GDAL development libraries — install first with `install-gdal.sh`.

### `test-unix.sh`

```sh
./scripts/test-unix.sh [extra-cargo-args]
```

Runs `rustfmt`, `clippy` (binary + lib, multiple feature combinations), and `cargo test` (bins, lib, doc tests).

### `test-windows.ps1`

```powershell
./scripts/test-windows.ps1 [extra-cargo-args]
```

The PowerShell counterpart to `test-unix.sh`; extra arguments are forwarded to `cargo`.

### `test-coverage.sh`

```sh
./scripts/test-coverage.sh [extra-args]
```

Outputs `lcov.info` at the repo root. Skips e2e tests (`e2e_` prefix).

### `test-timing.sh`

```sh
./scripts/test-timing.sh [cargo-test-args]
./scripts/test-timing.sh --package versatiles_pipeline
./scripts/test-timing.sh -- my_specific_test
```

Requires the nightly toolchain (`rustup toolchain install nightly`). Outputs a ranked list of the 30 slowest tests and a per-module summary.

### `selftest-versatiles.sh`

```sh
./scripts/selftest-versatiles.sh [path-to-binary]
```

Defaults to `versatiles` on `PATH`. Used inside Docker image builds to verify the binary works in the target environment.

### `install-gdal.sh`

```sh
./scripts/install-gdal.sh [--testing]
```

`--testing` installs whatever GDAL version the Debian testing repository has
(Debian stable only; on Ubuntu it is ignored with a warning). If that fails, the
script stops instead of falling back to the GDAL of Debian stable.

### `install-unix.sh`

```sh
curl -Ls "https://github.com/versatiles-org/versatiles-rs/releases/latest/download/install-unix.sh" | sudo sh

# A particular release instead of the latest stable one (or set VERSATILES_VERSION)
curl -Ls "https://github.com/versatiles-org/versatiles-rs/releases/latest/download/install-unix.sh" | sudo sh -s v5.0.0-rc.3
```

### `install-from-source.sh`

```sh
./scripts/install-from-source.sh           # the latest stable release
./scripts/install-from-source.sh v5.12.0   # a particular release
```

Builds the release tag from GitHub rather than the crate from crates.io, because the `gdal` feature needs the GDAL bindings pinned in `versatiles_pipeline/Cargo.toml`. Installs into `~/.cargo/bin`, or `$CARGO_INSTALL_ROOT/bin`. Requires GDAL development libraries and libclang, so run `install-gdal.sh` first.

### `install-windows.ps1`

Installs the latest stable release, or the one given with `-Version`
(or `VERSATILES_VERSION`):

```powershell
Invoke-WebRequest -Uri "https://github.com/versatiles-org/versatiles-rs/releases/latest/download/install-windows.ps1" -OutFile "$env:TEMP\install-windows.ps1"
& "$env:TEMP\install-windows.ps1" -Version v5.0.0-rc.3
```

### `release-package.sh`

```sh
./scripts/release-package.sh              # interactive menu
./scripts/release-package.sh patch        # patch / minor / major / release / alpha / beta / rc / retry
./scripts/release-package.sh 3.0.0-rc.1   # or an explicit version
```

The script pushes `dev`, waits for CI, fast-forwards `main` and pushes the tag
itself; there is nothing left to push afterwards. See [RELEASING.md](../RELEASING.md).

### `clean-target.py`

```sh
./scripts/clean-target.py            # clean up if the last cleanup was 3 days ago or more
./scripts/clean-target.py --days 0   # delete all that is unused since the last cleanup
./scripts/clean-target.py --dry-run  # show what would be deleted
```

Each cleanup marks all build files, and Cargo removes the mark from those it uses.
The next one deletes what still has it, so the first cleanup frees nothing.
`check.sh` starts with this script. If `target/` has more than 60 GB or the disk
less than 50 GB free, one day is enough, and if that doesn't help, the script
recommends `cargo clean`.

### `analyze-binary-size.sh`

```sh
./scripts/analyze-binary-size.sh [--clean] [--crates-only] [--deps-only] [--workspace-only]
./scripts/analyze-binary-size.sh --filter <pattern> --features <list>
./scripts/analyze-binary-size.sh --save-baseline <name> | --compare <name>
```

`--help` lists every flag.

### `bench-container-initialisation.sh`

```sh
./scripts/bench-container-initialisation.sh [ITERATIONS]
ITERATIONS=10 ./scripts/bench-container-initialisation.sh
```

Defaults to 5 iterations.

### `bench-raster-mask.sh`

```sh
./scripts/bench-raster-mask.sh          # zooms 6 8 10
./scripts/bench-raster-mask.sh 8 12
```

Unpacks `testdata/germany.geojson.br` (84143 vertices) into the gitignored `testdata/bench/` on first run and builds the release binary if needed. The partial-tile case with the large mask takes tens of seconds per tile — that is the measurement, not a fault.

### `benchmark_server.sh`

```sh
./scripts/benchmark_server.sh [FILE] [PORT]
```

Requires the release build.

### `workflow-pack-upload.sh`

```sh
./scripts/workflow-pack-upload.sh <folder> <filename-stem> <tag>
```
