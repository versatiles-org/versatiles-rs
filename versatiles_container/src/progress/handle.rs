use std::{
	io::IsTerminal,
	sync::{
		Arc, Once, Weak,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use versatiles_core::utils::float_to_int;

use super::speed::SpeedWindow;
use crate::{EventBus, ProgressId, ProgressState};

/// How often a bar looks whether the terminal was resized.
const RESIZE_CHECK: Duration = Duration::from_millis(200);

/// The least time between two frames of a bar.
const DRAW_INTERVAL: Duration = Duration::from_millis(500);

/// How long a bar may stay as it is without progress. Its speed falls in the
/// meantime, and the time remaining grows.
const STALLED_REDRAW: Duration = Duration::from_secs(1);

/// Set to `true` once we detect we are running inside a tmux session.
/// Written once in `install_osc_reset_hooks`; read (with Relaxed ordering)
/// from both normal code and the async-signal-safe signal handler.
static IN_TMUX: AtomicBool = AtomicBool::new(false);

/// Return `true` when the process is running inside a tmux session.
#[inline]
fn in_tmux() -> bool {
	IN_TMUX.load(Ordering::Relaxed)
}

/// Wrap an OSC sequence for the current terminal environment.
///
/// When inside tmux, the terminal multiplexer intercepts escape sequences
/// before they reach the outer terminal. The DCS passthrough prefix
/// `\x1bPtmux;\x1b` … `\x1b\\` tells tmux to forward the inner sequence
/// verbatim. Every `ESC` (`\x1b`) inside the payload must be doubled so
/// tmux does not misinterpret it as the end of the DCS string.
fn osc_wrap(seq: &str) -> String {
	if in_tmux() {
		// Double every ESC inside the payload, then wrap in DCS passthrough.
		let escaped = seq.replace('\x1b', "\x1b\x1b");
		format!("\x1bPtmux;\x1b{escaped}\x1b\\")
	} else {
		seq.to_string()
	}
}

/// Write the OSC 9;4 "clear progress" escape sequence to stderr.
///
/// Wraps the sequence for tmux when necessary.
fn osc_reset() {
	use std::io::Write;
	let seq = osc_wrap("\x1b]9;4;0;\x07");
	let _ = write!(std::io::stderr(), "{seq}");
	let _ = std::io::stderr().flush();
}

/// Whether [`install_terminal_reset_hooks`] has run, for tests and for
/// [`terminal_reset_hooks_installed`].
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Whether the process-wide terminal-reset hooks have been installed.
#[must_use]
pub fn terminal_reset_hooks_installed() -> bool {
	HOOKS_INSTALLED.load(Ordering::Relaxed)
}

/// Install the panic hook and (on Unix) signal handlers that reset the OSC
/// progress indicator before the process terminates abnormally.
///
/// **For applications only — never call this from a library.** Both the panic
/// hook and the signal disposition are process-wide, singular resources, and
/// installing them is a decision that belongs to whoever owns `main`:
///
/// - `libc::signal` *replaces* the existing SIGINT/SIGTERM disposition rather
///   than chaining to it. A host that shuts down gracefully on SIGTERM —
///   flushing a write, draining in-flight requests — loses that: this handler
///   restores `SIG_DFL` and re-raises, so the process dies immediately. Node,
///   which installs its own handlers, is the case that motivated pulling this
///   out of the library.
/// - `set_hook` chains to the previous hook, so it is better behaved, but the
///   result still depends on *when* it runs relative to the host's own
///   `set_hook`. Installed lazily from library code, that ordering was a
///   function of which container happened to draw a progress bar first.
///
/// Safe to call multiple times — the setup runs exactly once, and the first
/// call is the one that takes effect.
///
/// Note: SIGKILL cannot be caught by any process; only SIGTERM and SIGINT
/// (Ctrl+C) are covered here.
pub fn install_terminal_reset_hooks() {
	static ONCE: Once = Once::new();
	ONCE.call_once(|| {
		HOOKS_INSTALLED.store(true, Ordering::Relaxed);

		// Detect tmux once and cache the result in a static AtomicBool so
		// the signal handler (which must be allocation-free) can read it.
		if std::env::var_os("TMUX").is_some() {
			IN_TMUX.store(true, Ordering::Relaxed);
		}

		// Chain with any existing panic hook so existing behaviour is preserved.
		let prev = std::panic::take_hook();
		std::panic::set_hook(Box::new(move |info| {
			osc_reset();
			prev(info);
		}));

		// On Unix, install signal handlers for SIGTERM and SIGINT.
		// The handler writes the OSC reset directly via the async-signal-safe
		// `write(2)` syscall, then restores the default handler and re-raises
		// the signal so the process exits with the correct status/core dump.
		#[cfg(unix)]
		#[expect(
			unsafe_code,
			reason = "installs a signal handler that only calls async-signal-safe functions; see the SAFETY notes"
		)]
		{
			// SAFETY: signal handlers must be async-signal-safe.  We only call
			// `libc::write` (which is async-signal-safe) and `AtomicBool::load`
			// (a plain memory load), then restore the default handler and
			// re-raise.  No Rust allocations or locks are used.
			unsafe extern "C" fn handle_signal(sig: libc::c_int) {
				// Static byte sequences; choose at runtime based on IN_TMUX.
				// Both sequences terminate the OSC 9;4 progress indicator.
				const PLAIN: &[u8] = b"\x1b]9;4;0;\x07";
				// DCS passthrough: ESC P tmux; ESC ESC ] 9;4;0; BEL ESC \
				const TMUX: &[u8] = b"\x1bPtmux;\x1b\x1b]9;4;0;\x07\x1b\\";
				let seq = if IN_TMUX.load(Ordering::Relaxed) { TMUX } else { PLAIN };
				// SAFETY: fd 2 is always open; seq is a valid byte slice.
				unsafe {
					libc::write(2, seq.as_ptr().cast(), seq.len());
					libc::signal(sig, libc::SIG_DFL);
					libc::raise(sig);
				}
			}
			unsafe {
				libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
				libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
			}
		}
	});
}

/// Give SIGINT and SIGTERM back, after [`install_terminal_reset_hooks`] took
/// them: both get their default action again. The panic hook stays.
///
/// For an application that draws progress bars while it starts and then
/// turns into something that wants the signals for itself — a server that
/// shuts down gracefully. The two cannot hold them together: a handler
/// registered later still runs the reset handler first, and that one restores
/// the default action and re-raises, which ends the process on the spot. So
/// the reset handler has to be gone before the other one is registered.
///
/// Does nothing if the hooks were never installed, so it cannot take away a
/// handler that somebody else put there. **For applications only**, like the
/// function it undoes.
pub fn release_terminal_reset_signals() {
	if !terminal_reset_hooks_installed() {
		return;
	}
	#[cfg(unix)]
	// SAFETY: `signal` with `SIG_DFL` installs no handler of ours; it only
	// restores the action the process started with.
	#[expect(unsafe_code, reason = "restores the default signal action; see the SAFETY note")]
	unsafe {
		libc::signal(libc::SIGTERM, libc::SIG_DFL);
		libc::signal(libc::SIGINT, libc::SIG_DFL);
	}
}

/// The terminal line the bars of one factory share.
///
/// One bar draws on it at a time: the first one that is still running. Every
/// bar used to draw whenever it changed, so a bar that starts while another
/// one runs, such as each container reader's "reading the tile index" inside
/// `mosaic assemble`'s own bar, painted over it, and the line jumped from one
/// bar's numbers to the other's. A bar that doesn't hold the line still emits
/// its events; only the terminal doesn't show it.
#[derive(Clone, Default)]
pub(crate) struct TerminalLine(Arc<Mutex<LineState>>);

#[derive(Default)]
struct LineState {
	/// The bar that holds the line.
	owner: Option<u32>,
	/// The frame on the line, unless its bar has finished: other output may
	/// have followed since.
	frame: Option<Frame>,
}

/// The size of a frame that was drawn.
#[derive(Clone, Copy)]
struct Frame {
	/// Columns the frame takes up.
	columns: usize,
	/// Width of the terminal it was drawn for.
	terminal_width: usize,
}

impl TerminalLine {
	/// Whether bar `id` may draw: it holds the line, or takes it because it is free.
	fn claim(&self, id: u32) -> bool {
		*self.0.lock().owner.get_or_insert(id) == id
	}

	/// Frees the line if bar `id` holds it.
	fn release(&self, id: u32) {
		let mut line = self.0.lock();
		if line.owner == Some(id) {
			*line = LineState::default();
		}
	}

	/// Whether the terminal has another width than the frame was drawn for.
	fn is_resized(&self, terminal_width: usize) -> bool {
		self
			.0
			.lock()
			.frame
			.is_some_and(|frame| frame.terminal_width != terminal_width)
	}
}

/// A bar's place on its terminal line, given up when the bar finishes or the
/// last clone of its handle is dropped, so that a bar that never finishes
/// can't keep the line from every bar after it.
struct LineSeat {
	id: u32,
	line: TerminalLine,
	/// Started with the first frame drawn. See [`watch`].
	watcher: Once,
}

impl Drop for LineSeat {
	fn drop(&mut self) {
		self.line.release(self.id);
	}
}

/// Handle for tracking progress of an operation
///
/// Progress handles can be cloned and shared across threads. All clones
/// share the same underlying state and emit events to the same event bus.
#[derive(Clone)]
pub struct ProgressHandle {
	state: Arc<Mutex<ProgressState>>,
	/// Locked after `state`, never before it.
	speed: Arc<Mutex<SpeedWindow>>,
	event_bus: EventBus,
	silent: bool,
	seat: Arc<LineSeat>,
}

impl ProgressHandle {
	/// Starts a progress bar labelled `message`, counting up to `total`.
	///
	/// `silent` suppresses terminal drawing but not events, which is what a
	/// server or a test wants.
	///
	/// The bar has a terminal line of its own. Bars that a factory makes share
	/// one, so that only one of them draws at a time.
	#[must_use]
	pub fn new(id: ProgressId, message: String, total: u64, event_bus: EventBus, silent: bool) -> Self {
		Self::on_line(id, message, total, event_bus, silent, TerminalLine::default())
	}

	/// Starts a progress bar that draws on `line` when no other bar holds it.
	pub(crate) fn on_line(
		id: ProgressId,
		message: String,
		total: u64,
		event_bus: EventBus,
		silent: bool,
		line: TerminalLine,
	) -> Self {
		// Deliberately does *not* install the terminal-reset hooks: see
		// `install_terminal_reset_hooks`. Drawing a bar is not a reason to take
		// over the host process's panic hook and signal handlers.
		let start = Instant::now();
		let seat = Arc::new(LineSeat {
			id: id.0,
			line,
			watcher: Once::new(),
		});
		let handle = Self {
			state: Arc::new(Mutex::new(ProgressState {
				id,
				message,
				position: 0,
				total,
				start,
				speed: 0.0,
				next_draw: start,
				next_emit: start,
				finished: false,
			})),
			speed: Arc::new(Mutex::new(SpeedWindow::new(start))),
			event_bus,
			silent,
			seat,
		};

		// Draw and emit initial progress event
		handle.redraw(&mut handle.state.lock());
		handle.emit_update();
		handle
	}

	/// Set absolute position
	///
	/// The position will be clamped to the maximum value (total).
	pub fn set_position(&self, position: u64) {
		let mut state = self.state.lock();
		state.position = position.min(state.total);
		self.speed.lock().record(Instant::now(), state.position);
		self.redraw(&mut state);
		drop(state);
		self.emit_update();
	}

	/// Increment position by delta
	///
	/// The position will be clamped to the maximum value (total).
	pub fn inc(&self, delta: u64) {
		let mut state = self.state.lock();
		state.position = state.position.saturating_add(delta).min(state.total);
		self.speed.lock().record(Instant::now(), state.position);
		self.redraw(&mut state);
		drop(state);
		self.emit_update();
	}

	/// Set maximum value (total)
	///
	/// If the current position exceeds the new total, it will be clamped.
	pub fn set_max_value(&self, total: u64) {
		let mut state = self.state.lock();
		state.total = total;
		if state.position > state.total {
			state.position = state.total;
		}
		drop(state);
		self.emit_update();
	}

	/// Mark progress as finished
	///
	/// Sets position to total and marks the progress as complete.
	pub fn finish(&self) {
		let mut state = self.state.lock();
		state.position = state.total;
		state.finished = true;
		self.redraw(&mut state);
		drop(state);
		// The last frame stays on the line until the next bar draws over it.
		self.seat.line.release(self.seat.id);
		self.emit_update();
	}

	/// Get the progress ID
	#[must_use]
	pub fn id(&self) -> ProgressId {
		self.state.lock().id.clone()
	}

	/// Emit a progress update event (throttled to 10 per second)
	fn emit_update(&self) {
		let mut state = self.state.lock();
		let now = Instant::now();

		// Emit if:
		// 1. Progress is finished (always emit final state)
		// 2. Enough time has passed (10 ms, at most 100 updates per second)
		if state.finished || now >= state.next_emit {
			// Update next emit time
			if !state.finished {
				state.next_emit = now + Duration::from_millis(10);
			}

			update_speed(&mut state, &self.speed);

			// Clone state and release lock before emitting
			let state_clone = state.clone();
			drop(state);

			self.event_bus.progress(state_clone);
		}
	}

	/// Repaints the bar, unless it is silent or was drawn too recently.
	///
	/// Rate-limited to one repaint every 500 ms; a finished bar always draws, so
	/// the last frame shows the final count.
	pub fn redraw(&self, state: &mut ProgressState) {
		if self.silent || !self.seat.line.claim(self.seat.id) {
			return;
		}
		if state.next_draw > Instant::now() && !state.finished {
			return;
		}
		draw(state, &self.speed, &self.seat.line);
		self.seat.watcher.call_once(|| {
			if std::io::stderr().is_terminal() {
				watch(
					Arc::downgrade(&self.state),
					Arc::downgrade(&self.speed),
					Arc::downgrade(&self.seat),
				);
			}
		});
	}
}

/// Draws a bar again when the terminal is resized and while nothing progresses,
/// in a thread that ends with the bar. Otherwise it would keep its old width
/// and speed until the next progress, which can take long.
///
/// Asks for the width rather than waiting for SIGWINCH: Windows has no such
/// signal, and signal handlers are the application's to install.
fn watch(state: Weak<Mutex<ProgressState>>, speed: Weak<Mutex<SpeedWindow>>, seat: Weak<LineSeat>) {
	let run = move || {
		loop {
			std::thread::sleep(RESIZE_CHECK);
			let Some(state) = state.upgrade() else { return };
			let mut state = state.lock();
			if state.finished {
				return;
			}
			let (Some(speed), Some(seat)) = (speed.upgrade(), seat.upgrade()) else {
				return;
			};
			let is_stalled = Instant::now() + DRAW_INTERVAL >= state.next_draw + STALLED_REDRAW;
			if is_stalled || seat.line.is_resized(terminal_width()) {
				draw(&mut state, &speed, &seat.line);
			}
		}
	};
	// Without the thread, the bar still adapts with the next progress.
	let _ = std::thread::Builder::new()
		.name("progress-watch".to_string())
		.spawn(run);
}

/// Brings the speed in `state` up to date.
fn update_speed(state: &mut ProgressState, speed: &Mutex<SpeedWindow>) {
	state.speed = if state.finished {
		let elapsed = state.start.elapsed().as_secs_f64();
		if elapsed > 0.0 {
			state.position as f64 / elapsed
		} else {
			0.0
		}
	} else {
		speed.lock().speed(Instant::now())
	};
}

/// Draws the bar on `line`, over the frame that is there, at the width the
/// terminal has now.
fn draw(state: &mut ProgressState, speed: &Mutex<SpeedWindow>, line: &TerminalLine) {
	use std::io::Write;

	state.next_draw = Instant::now() + DRAW_INTERVAL;
	update_speed(state, speed);

	let terminal_width = terminal_width();
	let (text, percent) = render(state, terminal_width);
	let mut line = line.0.lock();
	let clear = clear_frame(line.frame, terminal_width, rewraps_lines());
	line.frame = Some(Frame {
		columns: text.chars().count(),
		terminal_width,
	});

	let osc = osc_wrap(&if state.finished {
		// Clear terminal progress indicator
		"\x1b]9;4;0;\x07".to_string()
	} else {
		// Set terminal progress indicator (OSC 9;4)
		format!("\x1b]9;4;1;{percent}\x07")
	});
	// stderr write errors are non-fatal: progress is best-effort UI.
	// If the user piped stderr into a closed reader (e.g. `head -1`),
	// dropping these writes is preferable to aborting the program.
	let mut output = std::io::stderr();
	let _ = write!(output, "{clear}{text}{osc}");
	let _ = output.flush();
}

/// The escape sequence that clears `frame` and puts the cursor at its start.
///
/// A terminal that became narrower has wrapped the frame onto several rows,
/// with the cursor in the last one, if it `rewraps` lines.
fn clear_frame(frame: Option<Frame>, terminal_width: usize, rewraps: bool) -> String {
	let rows = frame.map_or(1, |frame| frame.columns.div_ceil(terminal_width.max(1)));
	if rows > 1 && rewraps {
		format!("\x1b[{}A\r\x1b[J", rows - 1)
	} else {
		"\r\x1b[2K".to_string()
	}
}

/// Whether the terminal wraps existing lines anew when it is resized. Nearly
/// all do. In one that cuts them off instead, going up to clear the wrapped
/// rows would erase the output above the bar.
fn rewraps_lines() -> bool {
	let is_set = |name| std::env::var_os(name).is_some();
	if cfg!(windows) {
		is_set("WT_SESSION")
	} else {
		// xterm itself, and GNU Screen.
		!is_set("XTERM_VERSION") && !is_set("STY")
	}
}

/// The bar as text of at most `terminal_width` columns, and its percentage.
fn render(state: &ProgressState, terminal_width: usize) -> (String, u64) {
	let total = state.total.max(1); // avoid div by zero
	let pos = state.position.min(total);
	let msg = &state.message;
	let percent =
		float_to_int::<f64, u64>((pos as f64 * 100.0 / total as f64).floor()).expect("percent in 0..=100 fits in u64");
	let per_sec_str = format_rate(state.speed);
	let eta_str = state.remaining_time().map_or_else(|| "--".to_string(), format_eta);

	let get_line = |bar_str| format!("{msg}▕{bar_str}▏{pos}/{total} ({percent:>3}%) {per_sec_str:>5} {eta_str:>5}");

	// Saturating: a terminal narrower than the text around the bar used to
	// underflow here — a panic in a debug build, a huge bar in a release one.
	let available_bar_width = terminal_width.saturating_sub(get_line("").chars().count());
	let bar_str = make_bar(pos, total, available_bar_width);
	// Cut off where it doesn't fit: a line that wraps scrolls the terminal with
	// every update.
	let line = get_line(&bar_str).chars().take(terminal_width).collect();
	(line, percent)
}

fn format_rate(per_sec: f64) -> String {
	if per_sec.is_finite() {
		human_number(per_sec) + "/s"
	} else {
		"--/s".to_string()
	}
}

fn human_number(v: f64) -> String {
	let abs = v.abs();
	if abs >= 1_000_000_000.0 {
		format!("{:.1}G", v / 1_000_000_000.0)
	} else if abs >= 1_000_000.0 {
		format!("{:.1}M", v / 1_000_000.0)
	} else if abs >= 1_000.0 {
		format!("{:.1}k", v / 1_000.0)
	} else {
		format!("{v:.0}")
	}
}

fn format_eta(d: Duration) -> String {
	let total = d.as_secs();
	let days = total / 86_400; // 24*3600
	let hours = (total % 86_400) / 3_600;
	let minutes = (total % 3_600) / 60;
	let seconds = total % 60;

	if total < 60 {
		// Seconds only: e.g. "45s"
		format!("{seconds}s")
	} else if total < 3_600 {
		// Minutes:Seconds: e.g. "12:34"
		format!("{minutes:02}:{seconds:02}")
	} else if total < 86_400 {
		// Hours:Minutes:Seconds: e.g. "3:05:42"
		format!("{hours}:{minutes:02}:{seconds:02}")
	} else {
		// Days and hours: e.g. "2d03h"
		format!("{days}d{hours:02}h")
	}
}

/// The width of the terminal right now, or 80 if there is none. That of stderr
/// first, which is where the bar is drawn.
fn terminal_width() -> usize {
	let size = terminal_size::terminal_size_of(std::io::stderr()).or_else(terminal_size::terminal_size);
	if let Some((width, _)) = size {
		return width.0.max(10) as usize;
	}
	80
}

fn make_bar(pos: u64, len: u64, width: usize) -> String {
	let width = width.max(1);
	let frac = (pos as f64 / len.max(1) as f64).clamp(0.0, 1.0);
	let exact = frac * (width as f64);
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "`frac` is clamped to 0..=1, so `exact` lies in 0..=width"
	)]
	let whole = exact.floor() as usize;
	let rem = exact - whole as f64;

	// 8 partial steps from thinnest to fullest (index 0 = empty, 7 = nearly full).
	let partials = ["▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];

	let mut s = String::with_capacity(width);
	// Full cells
	for _ in 0..whole.min(width) {
		s.push('█');
	}
	if whole < width {
		// pick partial if there's any remainder
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "`rem` is a fractional part below 1, so this is 0..=7"
		)]
		let idx = (rem * 8.0).floor() as usize; // 0..=7
		if idx > 0 {
			s.push_str(partials[idx.min(7)]);
		} else {
			s.push(' ');
		}
		// pad rest with spaces
		let filled = whole + 1;
		for _ in filled..width {
			s.push(' ');
		}
	}
	s
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	/// One test, not two, because the hooks are process-global: a second test
	/// asserting they are *not* installed would race this one for which runs
	/// first. So both halves run here, in order.
	///
	/// The first half is the regression guard for S-30. `ProgressHandle::new`
	/// used to call the installer whenever `silent` was false, which meant any
	/// embedder using the default `TilesRuntime::new()` had its SIGINT and
	/// SIGTERM handlers replaced by whichever container drew a bar first.
	#[test]
	fn hooks_are_installed_by_the_application_and_never_by_a_handle() {
		assert!(
			!terminal_reset_hooks_installed(),
			"something installed the hooks before this test ran"
		);

		let handle = ProgressHandle::new(
			crate::ProgressId(1),
			"Test".to_string(),
			100,
			EventBus::new(),
			// Not silent: this is the path that used to install them.
			false,
		);
		assert!(
			!terminal_reset_hooks_installed(),
			"drawing a progress bar took over the process's panic hook and signal handlers"
		);
		// Leaves the terminal's OSC 9;4 indicator cleared, which `new` set.
		handle.finish();

		// An application asking for them explicitly still gets them.
		install_terminal_reset_hooks();
		assert!(terminal_reset_hooks_installed());

		// And can give the signals back: both have their default action
		// again, so that a handler registered next is not preceded by ours.
		// In this test, because it is the one that installs them — the check
		// above needs every other test to leave them alone.
		#[cfg(unix)]
		{
			#[expect(unsafe_code, reason = "reads the current signal disposition; see the SAFETY note")]
			fn current_action(signal: libc::c_int) -> libc::sighandler_t {
				// SAFETY: a null `act` only reads the current disposition.
				unsafe {
					let mut current: libc::sigaction = std::mem::zeroed();
					assert_eq!(libc::sigaction(signal, std::ptr::null(), &raw mut current), 0);
					current.sa_sigaction
				}
			}
			assert_ne!(current_action(libc::SIGTERM), libc::SIG_DFL);
			release_terminal_reset_signals();
			assert_eq!(current_action(libc::SIGTERM), libc::SIG_DFL);
			assert_eq!(current_action(libc::SIGINT), libc::SIG_DFL);
		}
	}

	fn bar(id: u32, line: &TerminalLine, silent: bool) -> ProgressHandle {
		ProgressHandle::on_line(
			ProgressId(id),
			format!("bar {id}"),
			10,
			EventBus::new(),
			silent,
			line.clone(),
		)
	}

	fn holder(line: &TerminalLine) -> Option<u32> {
		line.0.lock().owner
	}

	/// A bar that starts inside a running one, as a container reader's does
	/// inside `mosaic assemble`'s, used to paint over it on every update.
	#[test]
	fn only_the_first_running_bar_of_a_line_draws() {
		let line = TerminalLine::default();
		let outer = bar(1, &line, false);
		assert_eq!(holder(&line), Some(1));

		let inner = bar(2, &line, false);
		inner.inc(5);
		inner.finish();
		assert_eq!(holder(&line), Some(1), "the inner bar never takes the line");

		outer.finish();
		assert_eq!(holder(&line), None, "a finished bar gives the line up");

		let next = bar(3, &line, false);
		assert_eq!(holder(&line), Some(3));
		let clone = next.clone();
		drop(next);
		assert_eq!(holder(&line), Some(3), "a clone still holds it");
		drop(clone);
		assert_eq!(holder(&line), None, "the last handle dropped gives the line up");
	}

	#[test]
	fn a_silent_bar_never_takes_the_line() {
		let line = TerminalLine::default();
		let silent = bar(1, &line, true);
		silent.inc(3);
		assert_eq!(holder(&line), None);
		let _drawn = bar(2, &line, false);
		assert_eq!(holder(&line), Some(2));
	}

	/// Bars of one factory share a line; a bar made on its own has its own.
	#[test]
	fn a_factory_gives_its_bars_one_line() {
		let mut factory = crate::ProgressFactory::new(EventBus::new(), false);
		let first = factory.create("first", 10);
		let second = factory.create("second", 10);
		assert_eq!(holder(&first.seat.line), Some(1));
		assert!(Arc::ptr_eq(&first.seat.line.0, &second.seat.line.0));

		let alone = ProgressHandle::new(ProgressId(9), "alone".to_string(), 10, EventBus::new(), false);
		assert_eq!(holder(&alone.seat.line), Some(9));
	}

	#[test]
	fn test_progress_handle_new() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		assert_eq!(handle.id().0, 1);
	}

	#[test]
	fn test_progress_handle_set_position() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_position(50);
		let state = handle.state.lock();
		assert_eq!(state.position, 50);
	}

	#[test]
	fn test_progress_handle_set_position_clamps_to_max() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_position(150); // Exceeds total
		let state = handle.state.lock();
		assert_eq!(state.position, 100); // Should be clamped to total
	}

	#[test]
	fn test_progress_handle_inc() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.inc(10);
		handle.inc(15);
		handle.inc(25);

		let state = handle.state.lock();
		assert_eq!(state.position, 50);
	}

	#[test]
	fn test_progress_handle_inc_saturates() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_position(90);
		handle.inc(20); // Would go to 110, but should clamp to 100

		let state = handle.state.lock();
		assert_eq!(state.position, 100);
	}

	#[test]
	fn test_progress_handle_set_max_value() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_max_value(200);
		let state = handle.state.lock();
		assert_eq!(state.total, 200);
	}

	#[test]
	fn test_progress_handle_set_max_value_clamps_position() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_position(80);
		handle.set_max_value(50); // New max is less than current position

		let state = handle.state.lock();
		assert_eq!(state.total, 50);
		assert_eq!(state.position, 50); // Position should be clamped
	}

	#[test]
	fn test_progress_handle_finish() {
		let event_bus = EventBus::new();
		let handle = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle.set_position(50);
		handle.finish();

		let state = handle.state.lock();
		assert_eq!(state.position, 100);
		assert!(state.finished);
	}

	#[test]
	fn test_progress_handle_clone() {
		let event_bus = EventBus::new();
		let handle1 = ProgressHandle::new(crate::ProgressId(1), "Test".to_string(), 100, event_bus, true);

		handle1.set_position(50);

		let handle2 = handle1.clone();
		handle2.set_position(75);

		// Both handles share the same state - verify by checking separately
		{
			let state1 = handle1.state.lock();
			assert_eq!(state1.position, 75);
		}
		{
			let state2 = handle2.state.lock();
			assert_eq!(state2.position, 75);
		}
	}

	fn state(message: &str) -> ProgressState {
		let now = Instant::now();
		ProgressState {
			id: ProgressId(1),
			message: message.to_string(),
			position: 50,
			total: 100,
			start: now,
			speed: 5.0,
			next_draw: now,
			next_emit: now,
			finished: false,
		}
	}

	#[test]
	fn a_frame_fills_the_terminal_and_never_wraps() {
		let state = state("converting tiles");
		for width in [10, 20, 40, 41, 80, 200] {
			let (text, percent) = render(&state, width);
			assert_eq!(text.chars().count(), width, "{text:?}");
			assert_eq!(percent, 50);
		}
	}

	#[test]
	fn a_frame_shows_the_recent_speed_and_the_time_it_leaves() {
		let mut state = state("converting tiles");
		assert!(render(&state, 80).0.ends_with("50/100 ( 50%)   5/s   10s"));
		state.speed = 0.0;
		assert!(render(&state, 80).0.ends_with("50/100 ( 50%)   0/s    --"));
	}

	#[test]
	fn a_finished_bar_has_the_average_speed_of_the_run() {
		let handle = ProgressHandle::new(ProgressId(1), "Test".to_string(), 100, EventBus::new(), true);
		handle.state.lock().start -= Duration::from_secs(10);
		handle.finish();
		let speed = handle.state.lock().speed;
		assert!((9.0..=10.0).contains(&speed), "{speed}");
	}

	#[test]
	fn a_frame_that_was_wrapped_is_cleared_completely() {
		let frame = Some(Frame {
			columns: 100,
			terminal_width: 100,
		});
		let one_row = "\r\x1b[2K";
		assert_eq!(clear_frame(None, 50, true), one_row);
		assert_eq!(clear_frame(frame, 100, true), one_row);
		assert_eq!(clear_frame(frame, 200, true), one_row);
		assert_eq!(clear_frame(frame, 99, true), "\x1b[1A\r\x1b[J");
		assert_eq!(clear_frame(frame, 50, true), "\x1b[1A\r\x1b[J");
		assert_eq!(clear_frame(frame, 30, true), "\x1b[3A\r\x1b[J");
		assert_eq!(
			clear_frame(frame, 30, false),
			one_row,
			"the rows above are not the bar's"
		);
	}

	/// Whatever was printed after a finished bar must not be cleared with it.
	#[test]
	fn a_finished_bar_leaves_no_frame_to_clear() {
		let line = TerminalLine::default();
		let first = bar(1, &line, false);
		let width = terminal_width();
		assert!(!line.is_resized(width));
		assert!(line.is_resized(width + 1));
		first.finish();
		assert!(line.0.lock().frame.is_none());
		assert!(!line.is_resized(width + 1));
	}

	// Helper function tests
	#[test]
	fn test_format_rate() {
		assert_eq!(format_rate(0.0), "0/s");
		assert_eq!(format_rate(50.0), "50/s");
		assert_eq!(format_rate(1500.0), "1.5k/s");
		assert_eq!(format_rate(2_500_000.0), "2.5M/s");
		assert_eq!(format_rate(3_500_000_000.0), "3.5G/s");
		assert_eq!(format_rate(f64::INFINITY), "--/s");
		assert_eq!(format_rate(f64::NAN), "--/s");
	}

	#[test]
	fn test_human_number() {
		assert_eq!(human_number(0.0), "0");
		assert_eq!(human_number(5.0), "5");
		assert_eq!(human_number(999.0), "999");
		assert_eq!(human_number(1_000.0), "1.0k");
		assert_eq!(human_number(1_500.0), "1.5k");
		assert_eq!(human_number(1_000_000.0), "1.0M");
		assert_eq!(human_number(2_500_000.0), "2.5M");
		assert_eq!(human_number(1_000_000_000.0), "1.0G");
		assert_eq!(human_number(3_500_000_000.0), "3.5G");
		assert_eq!(human_number(-1_500.0), "-1.5k");
	}

	#[test]
	fn test_format_eta() {
		assert_eq!(format_eta(Duration::from_secs(0)), "0s");
		assert_eq!(format_eta(Duration::from_secs(45)), "45s");
		assert_eq!(format_eta(Duration::from_secs(59)), "59s");
		assert_eq!(format_eta(Duration::from_secs(60)), "01:00");
		assert_eq!(format_eta(Duration::from_secs(90)), "01:30");
		assert_eq!(format_eta(Duration::from_secs(754)), "12:34"); // 12 min 34 sec
		assert_eq!(format_eta(Duration::from_secs(3_599)), "59:59");
		assert_eq!(format_eta(Duration::from_secs(3_600)), "1:00:00"); // 1 hour
		assert_eq!(format_eta(Duration::from_secs(11_142)), "3:05:42"); // 3h 5m 42s
		assert_eq!(format_eta(Duration::from_secs(86_399)), "23:59:59");
		assert_eq!(format_eta(Duration::from_secs(86_400)), "1d00h"); // 1 day
		assert_eq!(format_eta(Duration::from_secs(97_200)), "1d03h"); // 1d 3h
		assert_eq!(format_eta(Duration::from_secs(183_600)), "2d03h"); // 2d 3h
	}

	#[test]
	fn test_make_bar_empty() {
		let bar = make_bar(0, 100, 10);
		assert_eq!(bar.chars().count(), 10);
		assert!(bar.starts_with(' '));
	}

	#[test]
	fn test_make_bar_full() {
		let bar = make_bar(100, 100, 10);
		assert_eq!(bar.chars().count(), 10);
		assert_eq!(bar, "██████████");
	}

	#[test]
	fn test_make_bar_half() {
		let bar = make_bar(50, 100, 10);
		assert_eq!(bar.chars().count(), 10);
		// Should have 5 full blocks
		let full_count = bar.chars().filter(|&c| c == '█').count();
		assert_eq!(full_count, 5);
	}

	#[test]
	fn test_make_bar_partial() {
		let bar = make_bar(25, 100, 10);
		assert_eq!(bar.chars().count(), 10);
		// Should have some full blocks and a partial
		let full_count = bar.chars().filter(|&c| c == '█').count();
		assert_eq!(full_count, 2); // 2.5 -> 2 full blocks + 1 partial
	}

	#[test]
	fn test_make_bar_minimum_width() {
		let bar = make_bar(50, 100, 0);
		assert_eq!(bar.chars().count(), 1); // width.max(1)
	}

	#[test]
	fn test_make_bar_zero_total() {
		// Should handle division by zero gracefully
		let bar = make_bar(0, 0, 10);
		assert_eq!(bar.chars().count(), 10);
	}

	#[test]
	fn test_terminal_width() {
		// Just verify it returns a reasonable value
		let width = terminal_width();
		assert!(width >= 10); // Minimum fallback is 10
	}
}
