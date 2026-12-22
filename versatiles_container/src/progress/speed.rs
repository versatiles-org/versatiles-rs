//! How fast a progress bar moves at the moment.

use std::{
	collections::VecDeque,
	time::{Duration, Instant},
};

/// The time the speed is measured over.
///
/// Long enough to even out bursts of tiles, and short enough to show within
/// minutes that a run of several days has slowed down.
const WINDOW: Duration = Duration::from_secs(5 * 60);

/// The least time between two samples, so a window has about 60 of them.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// Measures the speed of a progress over the last [`WINDOW`], or since the
/// start if that is less.
///
/// The average since the start hides a slowdown: after three days at 400 tiles
/// per second, it still says 400 an hour after the speed fell to 1.
#[derive(Debug)]
pub(crate) struct SpeedWindow {
	/// When which position was reached, oldest first and never empty. The first
	/// one is at the start of the window or before it.
	samples: VecDeque<(Instant, u64)>,
	/// The highest position so far, and when it was reached.
	latest: (Instant, u64),
}

impl SpeedWindow {
	/// A progress that begins at `start` with position 0.
	pub(crate) fn new(start: Instant) -> Self {
		Self {
			samples: VecDeque::from([(start, 0)]),
			latest: (start, 0),
		}
	}

	/// Notes that `position` is reached at `now`.
	///
	/// Only a new highest position counts. One can go back for a moment, and
	/// the way up to where it was is not progress.
	pub(crate) fn record(&mut self, now: Instant, position: u64) {
		if position <= self.latest.1 {
			return;
		}
		self.latest = (now, position);
		let last = self.samples.back().map_or(now, |sample| sample.0);
		if now.saturating_duration_since(last) < SAMPLE_INTERVAL {
			return;
		}
		self.samples.push_back(self.latest);
		while self
			.samples
			.get(1)
			.is_some_and(|second| now.saturating_duration_since(second.0) >= WINDOW)
		{
			self.samples.pop_front();
		}
	}

	/// Units per second at `now`. Falls while nothing is recorded, down to 0
	/// after a whole window without progress.
	pub(crate) fn speed(&self, now: Instant) -> f64 {
		let start = self.samples[0].0;
		let window = now.saturating_duration_since(start).min(WINDOW);
		if window.is_zero() {
			return 0.0;
		}
		let progress = self.latest.1 as f64 - self.position_before(now, window);
		progress.max(0.0) / window.as_secs_f64()
	}

	/// The position at `age` before `now`, interpolated between samples, so
	/// that the speed doesn't jump whenever a sample leaves the window.
	fn position_before(&self, now: Instant, age: Duration) -> f64 {
		let mut newer = (now.saturating_duration_since(self.latest.0), self.latest.1);
		if newer.0 >= age {
			return newer.1 as f64;
		}
		for &(time, position) in self.samples.iter().rev() {
			let older = (now.saturating_duration_since(time), position);
			if older.0 >= age {
				let span = older.0.saturating_sub(newer.0).as_secs_f64();
				if span <= 0.0 {
					return older.1 as f64;
				}
				let share = older.0.saturating_sub(age).as_secs_f64() / span;
				return older.1 as f64 + share * (newer.1 as f64 - older.1 as f64);
			}
			newer = older;
		}
		newer.1 as f64
	}
}

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;

	use super::*;

	/// A progress that is told its time, in seconds since its start.
	struct Run {
		start: Instant,
		window: SpeedWindow,
		time: f64,
		position: f64,
	}

	impl Run {
		fn new() -> Self {
			let start = Instant::now();
			Self {
				start,
				window: SpeedWindow::new(start),
				time: 0.0,
				position: 0.0,
			}
		}

		fn at(&self, seconds: f64) -> Instant {
			self.start + Duration::from_secs_f64(seconds)
		}

		/// Goes on for `seconds` at `speed`, in steps of `step` seconds.
		fn go(&mut self, seconds: f64, speed: f64, step: f64) -> &mut Self {
			let end = self.time + seconds;
			while self.time + step <= end + 1e-6 {
				self.time += step;
				self.position += speed * step;
				#[expect(
					clippy::cast_possible_truncation,
					clippy::cast_sign_loss,
					reason = "test positions are small and positive"
				)]
				self.window.record(self.at(self.time), self.position.round() as u64);
			}
			self
		}

		fn speed(&self) -> f64 {
			self.window.speed(self.at(self.time))
		}
	}

	#[test]
	fn nothing_has_no_speed() {
		let run = Run::new();
		assert_relative_eq!(run.speed(), 0.0);
		assert_relative_eq!(run.window.speed(run.at(10.0)), 0.0);
	}

	#[rstest::rstest]
	#[case::first_second(1.0)]
	#[case::within_the_window(100.0)]
	#[case::a_full_window(300.0)]
	#[case::long_run(5000.0)]
	fn a_steady_speed_is_that_speed(#[case] seconds: f64) {
		let mut run = Run::new();
		run.go(seconds, 40.0, 0.5);
		assert_relative_eq!(run.speed(), 40.0, epsilon = 0.1);
	}

	/// The run behind #357: hours at 400 tiles per second, then 1.5.
	#[test]
	fn a_slowdown_shows_within_one_window() {
		let mut run = Run::new();
		run.go(4.0 * 3600.0, 400.0, 1.0);
		run.go(150.0, 1.5, 2.0);
		assert_relative_eq!(run.speed(), 200.75, epsilon = 1.0);
		run.go(150.0, 1.5, 2.0);
		assert_relative_eq!(run.speed(), 1.5, epsilon = 0.1);
	}

	#[test]
	fn a_stall_lets_the_speed_fall_to_zero() {
		let mut run = Run::new();
		run.go(1000.0, 10.0, 1.0);
		let speed_after = |seconds| run.window.speed(run.at(1000.0 + seconds));
		assert_relative_eq!(speed_after(0.0), 10.0, epsilon = 0.1);
		assert_relative_eq!(speed_after(150.0), 5.0, epsilon = 0.1);
		assert_relative_eq!(speed_after(300.0), 0.0);
		assert_relative_eq!(speed_after(100_000.0), 0.0);
	}

	/// Blocks of tiles that arrive once a minute.
	#[test]
	fn bursts_are_evened_out() {
		let mut run = Run::new();
		run.go(3600.0, 100.0, 60.0);
		for seconds in [0.0, 1.0, 30.0, 59.0] {
			let speed = run.window.speed(run.at(3600.0 + seconds));
			assert!((79.0..=101.0).contains(&speed), "{speed} after {seconds} s");
		}
	}

	#[test]
	fn going_back_is_not_progress() {
		let mut run = Run::new();
		run.go(100.0, 10.0, 1.0);
		for position in [500, 900, 1000] {
			run.window.record(run.at(100.0), position);
		}
		assert_relative_eq!(run.speed(), 10.0, epsilon = 0.1);
	}

	#[test]
	fn a_long_run_keeps_few_samples() {
		let mut run = Run::new();
		run.go(10_000.0, 10.0, 0.5);
		assert!(run.window.samples.len() <= 63, "{}", run.window.samples.len());
	}
}
