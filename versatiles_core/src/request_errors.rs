//! Telling whoever asked for one tile why there is none.
//!
//! In a stream, a tile that cannot be read is dropped, and its error is
//! reported on the side, since one bad tile must not end a whole run. For
//! someone who asked for a single tile, that looks the same as a tile that does
//! not exist: a server would answer 404, which caches keep.
//!
//! [`RequestErrors`] keeps the two apart. Whoever drops a tile calls
//! [`RequestErrors::record`], and whoever takes a single tile out of a stream
//! does so inside [`RequestErrors::tile_or_error`]. A cache that fills itself
//! from a stream reads it inside [`RequestErrors::complete`], so that it does
//! not remember a tile as missing because it could not be read once.
//!
//! The errors belong to a task-local scope, like the one of
//! [`CancelToken`](crate::CancelToken), which reaches the tasks started with
//! [`stage::spawn`](crate::stage::spawn) and
//! [`stage::spawn_blocking`](crate::stage::spawn_blocking). In others, and
//! outside of any request, recording does nothing.

use std::{
	future::Future,
	sync::{Arc, OnceLock},
};

use anyhow::{Result, bail};

tokio::task_local! {
	static CURRENT: RequestErrors;
}

/// The first error behind one request; later ones are often only its
/// consequences. See the [module docs](self).
///
/// Clones share one state.
#[derive(Clone, Debug, Default)]
pub struct RequestErrors(Arc<OnceLock<String>>);

impl RequestErrors {
	/// Notes an error for the request being worked on, if there is one.
	pub fn record(message: &str) {
		if let Some(errors) = Self::current() {
			errors.0.get_or_init(|| message.to_owned());
		}
	}

	/// Runs `future`, and turns "no tile" into an error if something could not
	/// be read on the way.
	///
	/// A tile that came out in spite of errors is passed on.
	///
	/// # Errors
	/// Returns the error of `future`, or the first one recorded in it.
	pub async fn tile_or_error<T>(future: impl Future<Output = Result<Option<T>>>) -> Result<Option<T>> {
		let errors = Self::default();
		let tile = errors.clone().scope(future).await?;
		match errors.first() {
			Some(error) if tile.is_none() => bail!("{error}"),
			_ => Ok(tile),
		}
	}

	/// Runs `future`, and fails if anything could not be read on the way.
	///
	/// Only while a request is being worked on. A bulk run such as a conversion
	/// goes on with what it has, and is told of its errors at the end.
	///
	/// # Errors
	/// Returns the error of `future`, or the first one recorded in it.
	pub async fn complete<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
		if Self::current().is_none() {
			return future.await;
		}
		let errors = Self::default();
		let result = errors.clone().scope(future).await?;
		match errors.first() {
			Some(error) => bail!("{error}"),
			None => Ok(result),
		}
	}

	fn first(&self) -> Option<&str> {
		self.0.get().map(String::as_str)
	}

	pub(crate) fn current() -> Option<Self> {
		CURRENT.try_with(Clone::clone).ok()
	}

	pub(crate) fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
		CURRENT.scope(self, future)
	}

	pub(crate) fn sync_scope<R>(self, f: impl FnOnce() -> R) -> R {
		CURRENT.sync_scope(self, f)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::stage;

	#[tokio::test]
	async fn the_first_error_is_kept_wherever_it_happens() {
		let result = RequestErrors::tile_or_error::<()>(async {
			stage::spawn(async { stage::spawn_blocking(|| RequestErrors::record("one")).await.unwrap() })
				.await
				.unwrap();
			RequestErrors::record("two");
			Ok(None)
		});
		assert_eq!(result.await.unwrap_err().to_string(), "one");
	}

	#[tokio::test]
	async fn only_a_missing_tile_becomes_an_error() {
		let request = |tile: Option<u8>, broken: bool| {
			RequestErrors::tile_or_error(async move {
				if broken {
					RequestErrors::record("broken");
				}
				Ok(tile)
			})
		};
		assert_eq!(request(None, false).await.unwrap(), None);
		assert_eq!(request(Some(1), true).await.unwrap(), Some(1));
		assert!(request(None, true).await.is_err());
	}

	#[tokio::test]
	async fn a_request_is_complete_or_fails_and_a_bulk_run_goes_on() {
		async fn read() -> Result<u8> {
			RequestErrors::complete(async {
				RequestErrors::record("broken");
				Ok(1)
			})
			.await
		}
		assert_eq!(read().await.unwrap(), 1);
		assert!(
			RequestErrors::tile_or_error(async { read().await.map(Some) })
				.await
				.is_err()
		);

		// Whoever gets the error decides what it means.
		let handled = RequestErrors::tile_or_error(async { Ok(read().await.ok()) }).await;
		assert_eq!(handled.unwrap(), None);
	}

	#[tokio::test]
	async fn requests_do_not_see_each_others_errors() {
		RequestErrors::record("outside");
		let (bad, good) = tokio::join!(
			RequestErrors::tile_or_error::<()>(async {
				tokio::task::yield_now().await;
				RequestErrors::record("broken");
				Ok(None)
			}),
			RequestErrors::tile_or_error::<()>(async {
				tokio::task::yield_now().await;
				tokio::task::yield_now().await;
				Ok(None)
			}),
		);
		assert!(bad.is_err());
		assert!(good.is_ok());
	}
}
