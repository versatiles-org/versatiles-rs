//! What operations keep between the steps of a [`ReadPlan`](super::ReadPlan).
//!
//! See [`KeptBlocks`].

use std::sync::{Mutex, PoisonError};

use versatiles_core::{Blob, TileCoord};

/// A block of tiles that an operation keeps, shared with that operation.
pub type KeptBlock = std::sync::Arc<Vec<(TileCoord, Option<Blob>)>>;

/// Returns the blocks an operation keeps at the moment, by a key of its choice.
type Current = Box<dyn Fn() -> Vec<(TileCoord, KeptBlock)> + Send + Sync>;

/// The blocks that operations need again in later steps of a
/// [`ReadPlan`](super::ReadPlan), so that a conversion can be continued.
///
/// An overview builds each zoom level from blocks it has scaled down before.
/// Without them, a conversion that continues would have to read most of the
/// source again. A plan of a conversion that saves its progress therefore
/// carries this, and every operation that keeps blocks calls
/// [`register`](Self::register) in
/// [`TileSource::prepare`](crate::TileSource::prepare).
///
/// Operations are told apart by the order in which they register, which is the
/// order of the pipeline.
#[derive(Default)]
pub struct KeptBlocks {
	/// For each operation, what it kept when the progress was saved.
	saved: Mutex<Vec<Vec<(TileCoord, KeptBlock)>>>,
	operations: Mutex<Vec<Current>>,
}

impl KeptBlocks {
	/// With the blocks that [`current`](Self::current) returned in an earlier
	/// run.
	#[must_use]
	pub fn new(saved: Vec<Vec<(TileCoord, KeptBlock)>>) -> Self {
		Self {
			saved: Mutex::new(saved),
			operations: Mutex::default(),
		}
	}

	/// Registers an operation. `current` returns the blocks it needs in the
	/// current step or later, and is called between two steps.
	///
	/// Returns the blocks this operation kept in the run that is being
	/// continued.
	pub fn register(
		&self,
		current: impl Fn() -> Vec<(TileCoord, KeptBlock)> + Send + Sync + 'static,
	) -> Vec<(TileCoord, KeptBlock)> {
		let mut operations = self.operations.lock().unwrap_or_else(PoisonError::into_inner);
		let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
		let blocks = saved.get_mut(operations.len()).map(std::mem::take);
		operations.push(Box::new(current));
		blocks.unwrap_or_default()
	}

	/// Whether no operation has registered.
	#[must_use]
	pub fn is_unused(&self) -> bool {
		let operations = self.operations.lock().unwrap_or_else(PoisonError::into_inner);
		operations.is_empty()
	}

	/// The blocks of each operation at the moment.
	#[must_use]
	pub fn current(&self) -> Vec<Vec<(TileCoord, KeptBlock)>> {
		let operations = self.operations.lock().unwrap_or_else(PoisonError::into_inner);
		operations.iter().map(|current| current()).collect()
	}
}
