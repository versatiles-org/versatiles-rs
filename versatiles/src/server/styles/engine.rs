//! Runs our style library, `@versatiles/style`, in the JavaScript engine QuickJS.
//!
//! The engine has a thread of its own, so JavaScript never runs on the threads
//! that answer requests. It also compresses the styles, which takes longer than
//! building them, so that styles never use more than one CPU core.
//!
//! What it runs is the library and nothing else. A client only ever chooses
//! between values the server knows, so it cannot get code in here. The limits
//! below are for mistakes: in the library, or in the `options` of the config.
//! QuickJS itself comes without its `std` and `os` modules, so a script has no
//! files, no network, no processes and no environment.

use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
		mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
	},
	thread,
	time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use rquickjs::{CatchResultExt, Context, Ctx, Function, Runtime, function::Args};
use tokio::sync::oneshot;
use versatiles_core::{Blob, compression::compress_brotli};

const LIBRARY: &str = include_str!("library/versatiles-style.js");
const SHIM: &str = include_str!("shim.js");
const ENTRY: &str = include_str!("entry.js");

/// The version of the library.
pub const LIBRARY_VERSION: &str = include_str!("library/VERSION").trim_ascii();

/// How long, how large and how many: what a style may use.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
	/// Time to build one style, without compressing it. It takes about 13 ms on
	/// a fast machine, and compressing it another 25 ms.
	pub time: Duration,
	/// Memory of the whole engine, the library included, in bytes.
	pub memory: usize,
	/// Stack for JavaScript calls, in bytes.
	pub stack: usize,
	/// Styles that may wait to be built. More are refused.
	pub waiting: usize,
}

impl Default for Limits {
	fn default() -> Self {
		Limits {
			time: Duration::from_secs(2),
			memory: 64 << 20,
			stack: 1 << 20,
			waiting: 32,
		}
	}
}

/// Why there is no style.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineError {
	/// Too many styles are waiting. Trying again later helps.
	Busy,
	/// It took too long, or the engine is gone. Trying again may help.
	Failed(String),
	/// The library refused the options. Trying again gives the same answer.
	Refused(String),
}

impl std::fmt::Display for EngineError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			EngineError::Busy => f.write_str("too many styles are waiting to be built"),
			EngineError::Failed(message) | EngineError::Refused(message) => f.write_str(message),
		}
	}
}

struct Job {
	function: &'static str,
	arguments: Vec<String>,
	/// Whether to compress the result with brotli.
	compress: bool,
	reply: oneshot::Sender<Result<Blob, EngineError>>,
}

/// A handle to the engine's thread, which ends when the handle is dropped.
#[derive(Debug)]
pub struct Engine {
	jobs: SyncSender<Job>,
	themes: Vec<String>,
}

impl Engine {
	/// Starts the thread and loads the library, which takes about 50 ms.
	pub async fn start(limits: Limits) -> Result<Engine> {
		Self::start_with(LIBRARY, limits).await
	}

	async fn start_with(library: &'static str, limits: Limits) -> Result<Engine> {
		let (jobs, receiver) = sync_channel(limits.waiting);
		let (ready, is_ready) = oneshot::channel();
		thread::Builder::new()
			.name("styles".into())
			// Room for the JavaScript stack, and for QuickJS itself.
			.stack_size(limits.stack + (3 << 20))
			.spawn(move || run(library, limits, &receiver, ready))
			.context("starting the thread of the style engine")?;
		is_ready
			.await
			.context("the style engine stopped while it was starting")?
			.with_context(|| format!("loading @versatiles/style {LIBRARY_VERSION}"))?;

		let mut engine = Engine {
			jobs,
			themes: Vec::new(),
		};
		let themes = engine
			.call("versatilesThemes", Vec::new(), false)
			.await
			.map_err(|error| anyhow!("listing the themes of @versatiles/style: {error}"))?;
		engine.themes = serde_json::from_slice(themes.as_slice())?;
		Ok(engine)
	}

	/// The names of the themes the library has.
	pub fn themes(&self) -> &[String] {
		&self.themes
	}

	/// Builds a style with one of the library's builders. `options` is JSON,
	/// and so is the result, compressed with brotli.
	pub async fn build(&self, builder: &'static str, options: String) -> Result<Blob, EngineError> {
		self
			.call("versatilesBuildStyle", vec![builder.to_owned(), options], true)
			.await
	}

	async fn call(&self, function: &'static str, arguments: Vec<String>, compress: bool) -> Result<Blob, EngineError> {
		let (reply, answer) = oneshot::channel();
		let gone = || EngineError::Failed("the style engine has stopped".to_owned());
		self
			.jobs
			.try_send(Job {
				function,
				arguments,
				compress,
				reply,
			})
			.map_err(|error| match error {
				TrySendError::Full(_) => EngineError::Busy,
				TrySendError::Disconnected(_) => gone(),
			})?;
		answer.await.unwrap_or_else(|_| Err(gone()))
	}
}

/// When the current job has to be done, as milliseconds since `start`.
struct Deadline {
	start: Instant,
	at: AtomicU64,
}

impl Deadline {
	fn set(&self, time: Duration) {
		let at = u64::try_from((self.start.elapsed() + time).as_millis()).unwrap_or(u64::MAX);
		self.at.store(at, Ordering::Relaxed);
	}

	fn is_over(&self) -> bool {
		self.start.elapsed().as_millis() > u128::from(self.at.load(Ordering::Relaxed))
	}
}

/// The engine's thread: loads the library, then does one job after the other.
fn run(library: &str, limits: Limits, jobs: &Receiver<Job>, ready: oneshot::Sender<Result<()>>) {
	let deadline = Arc::new(Deadline {
		start: Instant::now(),
		at: AtomicU64::new(u64::MAX),
	});
	let context = match load(library, limits, &deadline) {
		Ok(context) => context,
		Err(error) => {
			let _ = ready.send(Err(error));
			return;
		}
	};
	if ready.send(Ok(())).is_err() {
		return;
	}

	while let Ok(job) = jobs.recv() {
		// Whoever asked has gone away.
		if job.reply.is_closed() {
			continue;
		}
		deadline.set(limits.time);
		let result = context.with(|ctx| call(&ctx, job.function, job.arguments));
		let result = result.map_err(|message| {
			if deadline.is_over() {
				EngineError::Failed(format!("building the style took longer than {:?}", limits.time))
			} else {
				EngineError::Refused(message)
			}
		});
		let result = result.map(Blob::from).and_then(|blob| {
			if job.compress {
				compress_brotli(&blob).map_err(|error| EngineError::Failed(format!("{error:#}")))
			} else {
				Ok(blob)
			}
		});
		let _ = job.reply.send(result);
	}
}

fn load(library: &str, limits: Limits, deadline: &Arc<Deadline>) -> Result<Context> {
	let runtime = Runtime::new()?;
	runtime.set_memory_limit(limits.memory);
	runtime.set_max_stack_size(limits.stack);
	let deadline = Arc::clone(deadline);
	runtime.set_interrupt_handler(Some(Box::new(move || deadline.is_over())));

	// The context keeps the runtime alive.
	let context = Context::full(&runtime)?;
	context.with(|ctx| {
		for script in [SHIM, library, ENTRY] {
			ctx.eval::<(), _>(script)
				.catch(&ctx)
				.map_err(|error| anyhow!("{}", describe(&error)))?;
		}
		anyhow::Ok(())
	})?;
	Ok(context)
}

fn call(ctx: &Ctx<'_>, function: &str, arguments: Vec<String>) -> Result<String, String> {
	let call = || {
		let function: Function = ctx.globals().get(function)?;
		let mut args = Args::new(ctx.clone(), arguments.len());
		args.push_args(arguments)?;
		function.call_arg::<String>(args)
	};
	call().catch(ctx).map_err(|error| describe(&error))
}

/// The message of an error, without the stack trace: that one points into the
/// minified library, which helps nobody who wrote a config.
fn describe(error: &rquickjs::CaughtError<'_>) -> String {
	match error {
		rquickjs::CaughtError::Exception(exception) => exception.message().unwrap_or_else(|| "unknown error".to_owned()),
		other => other.to_string().trim().to_owned(),
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::compression::decompress_brotli;

	use super::*;

	/// A library that does what the options say.
	const FAKE: &str = r"
		globalThis.deep = () => deep() + 1;
		globalThis.VersaTilesStyle = { osm: Object.assign(({ act }) => {
			if (act === 'loop') for (;;);
			if (act === 'eat') { const a = []; for (;;) a.push('x'.repeat(1e6) + a.length); }
			if (act === 'deep') return deep();
			if (act === 'refuse') throw new Error('no such option');
			return { act, globals: Object.getOwnPropertyNames(globalThis) };
		}, { palettes: ['a', 'b'] }) };
	";

	async fn fake(limits: Limits) -> Engine {
		Engine::start_with(FAKE, limits).await.unwrap()
	}

	async fn act(engine: &Engine, act: &str) -> Result<String, EngineError> {
		let style = engine.build("osm", format!(r#"{{"act":"{act}"}}"#)).await?;
		Ok(decompress_brotli(&style).unwrap().as_str().to_owned())
	}

	#[tokio::test]
	async fn the_library_loads_and_lists_its_themes() {
		let engine = Engine::start(Limits::default()).await.unwrap();
		assert!(engine.themes().iter().any(|theme| theme == "colorful"), "{engine:?}");
	}

	#[tokio::test]
	async fn an_endless_script_is_stopped_and_the_engine_survives() {
		let engine = fake(Limits {
			time: Duration::from_millis(300),
			..Limits::default()
		})
		.await;

		assert!(
			matches!(act(&engine, "loop").await, Err(EngineError::Failed(message)) if message.contains("took longer than 300ms"))
		);
		assert!(act(&engine, "work").await.unwrap().contains(r#""act":"work""#));
	}

	#[tokio::test]
	async fn failing_scripts_are_refused_and_the_engine_survives() {
		// Plenty of time, so that a slow machine reaches the other limits first.
		let engine = fake(Limits {
			time: Duration::from_secs(30),
			..Limits::default()
		})
		.await;

		for (name, expected) in [
			("eat", "out of memory"),
			("deep", "call stack"),
			("refuse", "no such option"),
		] {
			match act(&engine, name).await {
				Err(EngineError::Refused(message)) => assert!(message.contains(expected), "{name}: {message}"),
				other => panic!("{name}: {other:?}"),
			}
		}
		assert!(act(&engine, "work").await.unwrap().contains(r#""act":"work""#));
	}

	#[tokio::test]
	async fn scripts_cannot_reach_anything_outside() {
		let style = act(&fake(Limits::default()).await, "work").await.unwrap();
		let style: serde_json::Value = serde_json::from_str(&style).unwrap();
		let globals: Vec<&str> = style["globals"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|v| v.as_str())
			.collect();
		assert!(globals.contains(&"JSON"), "{globals:?}");
		for name in [
			"std",
			"os",
			"process",
			"require",
			"fetch",
			"XMLHttpRequest",
			"Deno",
			"Bun",
			"setTimeout",
		] {
			assert!(!globals.contains(&name), "{name}");
		}
	}

	#[tokio::test]
	async fn more_than_may_wait_is_refused() {
		let engine = fake(Limits {
			time: Duration::from_millis(300),
			waiting: 2,
			..Limits::default()
		})
		.await;
		// One is being built, two wait.
		let results = futures::future::join_all((0..6).map(|_| act(&engine, "loop"))).await;
		let busy = results.iter().filter(|r| **r == Err(EngineError::Busy)).count();
		assert!((3..=4).contains(&busy), "{results:?}");
	}

	#[tokio::test]
	async fn a_library_that_does_not_load_is_an_error() {
		let error = Engine::start_with("throw new Error('broken')", Limits::default())
			.await
			.unwrap_err();
		assert!(format!("{error:#}").contains("broken"), "{error:#}");
	}

	/// The replacement for `URL` gives what a browser gives.
	#[tokio::test]
	async fn urls_are_resolved() {
		let context = load(
			FAKE,
			Limits::default(),
			&Arc::new(Deadline {
				start: Instant::now(),
				at: AtomicU64::new(u64::MAX),
			}),
		)
		.unwrap();
		for (url, base, expected) in [
			("/a/b", "https://x.org", "https://x.org/a/b"),
			("/a/b", "https://x.org/maps/c", "https://x.org/a/b"),
			("a/b", "https://x.org", "https://x.org/a/b"),
			("a/b", "https://x.org/maps/c", "https://x.org/maps/a/b"),
			("//y.org/a", "https://x.org", "https://y.org/a"),
			("https://y.org/a", "https://x.org", "https://y.org/a"),
			("/{z}/{x}/{y}", "https://x.org:81", "https://x.org:81/{z}/{x}/{y}"),
		] {
			let href: String = context.with(|ctx| ctx.eval(format!("new URL('{url}', '{base}').href")).unwrap());
			assert_eq!(href, expected, "{url} on {base}");
		}
	}
}
