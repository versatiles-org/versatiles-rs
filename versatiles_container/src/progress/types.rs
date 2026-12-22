//! The values a progress bar is made of.
//!
//! [`ProgressState`] is a snapshot rather than a live handle: it is what
//! [`ProgressHandle`](crate::ProgressHandle) publishes on the event bus, so a
//! listener sees a consistent set of numbers without holding the handle's lock.

use std::time::Duration;

/// Identifies one progress bar, so a listener can tell concurrent bars apart.
#[derive(Debug, Clone)]
pub struct ProgressId(pub u32);

/// A snapshot of one progress bar.
#[derive(Debug, Clone)]
pub struct ProgressState {
	/// Which bar this snapshot belongs to.
	pub id: ProgressId,
	/// Label shown beside the bar.
	pub message: String,
	/// Units completed so far.
	pub position: u64,
	/// Units expected in total. Zero means the total is not known.
	pub total: u64,
	/// When the bar was created.
	pub start: std::time::Instant,
	/// Units per second over the last five minutes, or since the start if that
	/// is less. Once finished, the average of the whole run.
	pub speed: f64,
	/// Earliest time the bar may repaint the terminal. Redrawing is throttled
	/// to roughly 2 Hz, because a terminal write is far more expensive than an
	/// increment.
	pub next_draw: std::time::Instant,
	/// Earliest time the bar may publish another event. Throttled separately
	/// from `next_draw`, and about 50× more often, so a non-terminal consumer
	/// gets a usable stream without paying for redraws.
	pub next_emit: std::time::Instant,
	/// Whether the work this bar tracks has finished.
	pub finished: bool,
}

impl ProgressState {
	/// How long the rest takes at the present [`speed`](Self::speed), or `None`
	/// while there is no progress to tell it from.
	#[must_use]
	pub fn remaining_time(&self) -> Option<Duration> {
		let remaining = self.total.saturating_sub(self.position);
		if self.finished {
			return Some(Duration::ZERO);
		}
		if self.speed <= 0.0 {
			return None;
		}
		// Fails for a time that doesn't fit into a `Duration`.
		Duration::try_from_secs_f64(remaining as f64 / self.speed).ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_remaining_time_follows_from_the_speed() {
		let now = std::time::Instant::now();
		let mut state = ProgressState {
			id: ProgressId(1),
			message: "Testing".to_string(),
			position: 50,
			total: 100,
			start: now,
			speed: 5.0,
			next_draw: now,
			next_emit: now,
			finished: false,
		};
		assert_eq!(state.remaining_time(), Some(Duration::from_secs(10)));
		state.speed = 0.0;
		assert_eq!(state.remaining_time(), None);
		state.speed = f64::MIN_POSITIVE;
		assert_eq!(state.remaining_time(), None, "too long for a `Duration`");
		state.finished = true;
		assert_eq!(state.remaining_time(), Some(Duration::ZERO));
	}

	#[test]
	fn test_progress_id_creation() {
		let id1 = ProgressId(1);
		let id2 = ProgressId(2);
		assert_eq!(id1.0, 1);
		assert_eq!(id2.0, 2);
	}

	#[test]
	fn test_progress_id_clone() {
		let id1 = ProgressId(42);
		let id2 = id1.clone();
		assert_eq!(id1.0, id2.0);
	}

	#[test]
	fn test_progress_state_creation() {
		let now = std::time::Instant::now();
		let state = ProgressState {
			id: ProgressId(1),
			message: "Testing".to_string(),
			position: 50,
			total: 100,
			start: now,
			speed: 1.0,
			next_draw: now,
			next_emit: now,
			finished: false,
		};

		assert_eq!(state.id.0, 1);
		assert_eq!(state.message, "Testing");
		assert_eq!(state.position, 50);
		assert_eq!(state.total, 100);
		assert!(!state.finished);
	}

	#[test]
	fn test_progress_state_clone() {
		let now = std::time::Instant::now();
		let state1 = ProgressState {
			id: ProgressId(5),
			message: "Clone test".to_string(),
			position: 25,
			total: 50,
			start: now,
			speed: 1.0,
			next_draw: now,
			next_emit: now,
			finished: true,
		};

		let state2 = state1.clone();
		assert_eq!(state1.id.0, state2.id.0);
		assert_eq!(state1.message, state2.message);
		assert_eq!(state1.position, state2.position);
		assert_eq!(state1.total, state2.total);
		assert_eq!(state1.finished, state2.finished);
	}

	#[test]
	fn test_progress_state_finished_flag() {
		let now = std::time::Instant::now();
		let mut state = ProgressState {
			id: ProgressId(10),
			message: "Finish test".to_string(),
			position: 0,
			total: 100,
			start: now,
			speed: 1.0,
			next_draw: now,
			next_emit: now,
			finished: false,
		};

		assert!(!state.finished);
		state.finished = true;
		assert!(state.finished);
	}
}
