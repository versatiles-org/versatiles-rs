//! server implementation

mod cors;
pub mod encoding;
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing;
mod handlers;
mod listener;
mod reload;
mod routes;
mod sources;
#[cfg(feature = "styles")]
mod styles;
#[cfg(not(feature = "styles"))]
#[path = "styles_disabled.rs"]
mod styles;
mod tile_server;
mod utils;

pub use reload::{ReloadHandle, spawn_sighup_handler};
pub use tile_server::*;
pub use utils::Url;
