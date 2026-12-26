//! Stands in for the module `styles` in builds without the feature `styles`:
//! it refuses a config with styles, and otherwise does nothing.

use std::sync::Arc;

use anyhow::{Result, bail};
use axum::Router;
use dashmap::DashMap;

use super::{
	handlers::StaticHandlerState,
	sources::{ServerTileSource, StaticSource},
};
use crate::config::StylesConfig;

/// Styles that cannot exist in this build.
pub(super) enum Styles {}

/// Offers no styles.
#[derive(Clone, Default)]
pub(super) struct StylesHandle {}

#[expect(
	clippy::unused_self,
	clippy::unused_async,
	clippy::unused_async_trait_impl,
	reason = "the signatures are those of the module this one stands in for"
)]
impl StylesHandle {
	/// Refuses a config with styles.
	pub(super) async fn prepare(&self, config: Option<&StylesConfig>) -> Result<Option<Arc<Styles>>> {
		if config.is_some() {
			bail!(
				"this versatiles cannot build styles, because it was compiled without the feature `styles`. Remove \
				 `styles` from the config and --styles-base-url from the command, or use a build with the feature"
			);
		}
		Ok(None)
	}

	pub(super) async fn install(
		&self,
		_styles: Option<Arc<Styles>>,
		_tile_sources: &Arc<DashMap<String, Arc<ServerTileSource>>>,
		_static_sources: &[StaticSource],
	) {
	}

	pub(super) fn add_to_app(
		&self,
		app: Router,
		_tile_sources: Arc<DashMap<String, Arc<ServerTileSource>>>,
		_static_files: StaticHandlerState,
		_with_index: bool,
	) -> Router {
		app
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_config_with_styles_is_refused() {
		assert!(StylesHandle::default().prepare(None).await.unwrap().is_none());
		let config = StylesConfig::default();
		let Err(error) = StylesHandle::default().prepare(Some(&config)).await else {
			panic!("styles without the feature");
		};
		assert!(error.to_string().contains("without the feature `styles`"), "{error}");
	}
}
