//! End-to-end tests that run the built binary as a command.
//!
//! One test target rather than several; see the note in `serve.rs`.

#![cfg(feature = "cli")]
#![expect(
	clippy::float_cmp,
	reason = "tile coordinates and bounds round-trip exactly, so they are compared exactly"
)]

// `#[macro_use]` so the submodules below see `assert_contains!`, which each
// file used to get for free by being its own crate root.
#[macro_use]
mod test_utilities;

#[path = "cli/command.rs"]
mod command;
#[path = "cli/convert.rs"]
mod convert;
#[path = "cli/convert_integrity.rs"]
mod convert_integrity;
#[path = "cli/credentials.rs"]
mod credentials;
#[path = "cli/export.rs"]
mod export;
#[path = "cli/help.rs"]
mod help;
#[cfg(feature = "gdal")]
#[path = "cli/mosaic.rs"]
mod mosaic;
#[path = "cli/reduce.rs"]
mod reduce;
