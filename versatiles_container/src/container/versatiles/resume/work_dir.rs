//! The directory a resumable conversion keeps its state in.

use std::{
	collections::HashSet,
	ffi::OsString,
	fs::{File, TryLockError},
	io::Write,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};

const SUFFIX: &str = ".resume";
const LOCK: &str = "lock";
const JOB: &str = "job.json";
const JOURNAL: &str = "journal";
const OUTPUT: &str = "output";
/// Tiles of unfinished blocks, one file each.
pub const BUFFER: &str = "buffer";
/// Blocks that overviews keep, in one directory per overview.
pub const OVERVIEW: &str = "overview";

/// How long to wait for the lock. While this process starts another one, that
/// one holds a copy of every lock for a moment, even of one just released.
const LOCK_TIMEOUT: Duration = Duration::from_secs(1);

/// `.<name>.resume` beside the destination, so that publishing the output stays
/// an atomic rename.
///
/// Holds the lock while it exists, so that two processes cannot work on one
/// output. Nothing here is ever deleted because of an error.
#[derive(Debug)]
pub struct WorkDir {
	path: PathBuf,
	lock: File,
}

/// The directory for `destination`, whether it exists or not.
pub fn work_dir_path(destination: &Path) -> Result<PathBuf> {
	let name = destination
		.file_name()
		.ok_or_else(|| anyhow!("cannot write to {destination:?}: it does not name a file"))?;
	let mut dir = OsString::from(".");
	dir.push(name);
	dir.push(SUFFIX);
	Ok(destination.with_file_name(dir))
}

/// Refuses to write `destination` from scratch while a resumable conversion to
/// it is unfinished: that may be days of work, and forgetting `--resume` is
/// more likely than wanting to lose it.
pub fn ensure_no_unfinished_run(destination: &Path) -> Result<()> {
	let dir = work_dir_path(destination)?;
	ensure!(
		!dir.join(JOURNAL).exists(),
		"an unfinished conversion to {destination:?} is saved in {dir:?}. Continue it with --resume (in Node.js: \
		 `resume: true`), or delete that directory to start over"
	);
	Ok(())
}

impl WorkDir {
	/// Creates the directory for `destination`, or opens the one that is there.
	pub fn open(destination: &Path) -> Result<Self> {
		let path = work_dir_path(destination)?;
		std::fs::create_dir_all(&path).with_context(|| format!("creating {path:?}"))?;
		let lock = File::create(path.join(LOCK)).with_context(|| format!("creating the lock in {path:?}"))?;
		let start = Instant::now();
		loop {
			match lock.try_lock() {
				Ok(()) => return Ok(Self { path, lock }),
				Err(TryLockError::WouldBlock) if start.elapsed() < LOCK_TIMEOUT => {
					std::thread::sleep(Duration::from_millis(10));
				}
				Err(TryLockError::WouldBlock) => bail!("another process is already writing {destination:?}"),
				Err(TryLockError::Error(error)) => return Err(error).with_context(|| format!("locking {path:?}")),
			}
		}
	}

	pub fn path(&self) -> &Path {
		&self.path
	}

	/// Where the container is built.
	pub fn output(&self) -> PathBuf {
		self.path.join(OUTPUT)
	}

	/// The saved job and journal, or `None` if nothing was saved yet.
	pub fn load(&self) -> Result<Option<(String, Vec<u8>)>> {
		let journal = self.path.join(JOURNAL);
		if !journal.exists() {
			return Ok(None);
		}
		let journal = std::fs::read(&journal).with_context(|| format!("reading {journal:?}"))?;
		let job = self.path.join(JOB);
		let job = std::fs::read_to_string(&job).with_context(|| format!("reading {job:?}"))?;
		Ok(Some((job, journal)))
	}

	pub fn save_job(&self, job: &str) -> Result<()> {
		self.replace(JOB, job.as_bytes())
	}

	pub fn save_journal(&self, journal: &[u8]) -> Result<()> {
		self.replace(JOURNAL, journal)
	}

	/// Replaces a file so that, whenever the power fails, either the old or the
	/// new version is there, complete.
	fn replace(&self, name: &str, content: &[u8]) -> Result<()> {
		let path = self.path.join(name);
		let new = self.path.join(format!("{name}.new"));
		let write = || -> std::io::Result<()> {
			let mut file = File::create(&new)?;
			file.write_all(content)?;
			file.sync_all()?;
			std::fs::rename(&new, &path)?;
			sync_dir(&self.path)
		};
		write().with_context(|| format!("writing {path:?}"))
	}

	/// The path of the file `name`, whose directory is created.
	pub fn create_parent(&self, name: &str) -> Result<PathBuf> {
		let path = self.path.join(name);
		if let Some(parent) = path.parent() {
			std::fs::create_dir_all(parent).with_context(|| format!("creating {parent:?}"))?;
		}
		Ok(path)
	}

	/// The directories below this one, each before those inside it.
	fn sub_dirs(&self) -> Result<Vec<PathBuf>> {
		let mut dirs: Vec<PathBuf> = [BUFFER, OVERVIEW].map(|name| self.path.join(name)).into();
		dirs.retain(|dir| dir.is_dir());
		let overview = self.path.join(OVERVIEW);
		if overview.is_dir() {
			for entry in std::fs::read_dir(&overview)? {
				let entry = entry?;
				if entry.file_type()?.is_dir() {
					dirs.push(entry.path());
				}
			}
		}
		Ok(dirs)
	}

	/// Makes sure that new files survive a power failure, once they are synced.
	pub fn sync_dirs(&self) -> Result<()> {
		let mut dirs = self.sub_dirs()?;
		dirs.push(self.path.clone());
		for dir in dirs {
			sync_dir(&dir).with_context(|| format!("syncing {dir:?}"))?;
		}
		Ok(())
	}

	/// Deletes the buffers and overview blocks that are not in `files`.
	pub fn delete_unlisted(&self, files: &[(String, u64)]) -> Result<()> {
		let listed: HashSet<PathBuf> = files.iter().map(|(name, _)| self.path.join(name)).collect();
		for dir in self.sub_dirs()? {
			for entry in std::fs::read_dir(&dir)? {
				let entry = entry?;
				let path = entry.path();
				if entry.file_type()?.is_file() && !listed.contains(&path) {
					std::fs::remove_file(&path).with_context(|| format!("deleting {path:?}"))?;
				}
			}
		}
		Ok(())
	}

	/// Moves the finished output to `destination` and removes the directory.
	pub fn publish(self, destination: &Path) -> Result<()> {
		std::fs::rename(self.output(), destination).with_context(|| format!("moving the output to {destination:?}"))?;
		if let Some(parent) = destination.parent() {
			sync_dir(parent).with_context(|| format!("syncing {parent:?}"))?;
		}
		self.remove();
		Ok(())
	}

	/// Removes the directory with the files that belong to it. If something else
	/// is in there, the directory stays.
	///
	/// The output is in place by now, so a failure is only worth a warning.
	pub fn remove(self) {
		// The journal goes first: it lists what is deleted here.
		let journal = self.path.join(JOURNAL);
		if let Err(error) = std::fs::remove_file(&journal) {
			log::warn!("could not remove {journal:?}: {error}");
			return;
		}
		if let Err(error) = self.remove_sub_dirs() {
			log::warn!("could not remove everything in {:?}: {error:#}", self.path);
		}
		let Self { path, lock } = self;
		// Windows cannot delete an open file.
		drop(lock);
		for name in [JOB, "journal.new", "job.json.new", LOCK] {
			let file = path.join(name);
			if file.exists()
				&& let Err(error) = std::fs::remove_file(&file)
			{
				log::warn!("could not remove {file:?}: {error}");
			}
		}
		if let Err(error) = std::fs::remove_dir(&path) {
			log::warn!("could not remove {path:?}: {error}");
		}
	}
}

impl WorkDir {
	fn remove_sub_dirs(&self) -> Result<()> {
		self.delete_unlisted(&[])?;
		for dir in self.sub_dirs()?.into_iter().rev() {
			std::fs::remove_dir(dir)?;
		}
		Ok(())
	}
}

/// Makes a rename inside `dir` survive a power failure. Windows has no such call
/// for directories.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
	#[cfg(unix)]
	File::open(dir)?.sync_all()?;
	#[cfg(not(unix))]
	let _ = dir;
	Ok(())
}
