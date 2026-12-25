//! Which files a source was opened from, and whether they were replaced since.

use std::{
	collections::BTreeMap,
	path::{Path, PathBuf},
	sync::{Mutex, PoisonError},
	time::Duration,
};

use anyhow::{Context, Result};
use futures::future::join_all;
use reqwest::Url;
use versatiles_core::io::{DataReader, FileVersion, url_for_display};

use super::open_url_reader;
use crate::TilesRuntime;

/// How long a server may take to say which version of a file it has.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// The files a source was opened from: a container, or a VPL file and every
/// file its operations opened.
///
/// Filled by the runtime of [`TilesRuntime::with_inputs`] while a source is
/// opened with it. [`changes`](Self::changes) then tells which of the files are
/// other ones now, so that a server knows which sources to open again (#360).
#[derive(Debug, Default)]
pub struct SourceInputs {
	files: Mutex<Vec<Input>>,
	/// The text of every pipeline.
	pipelines: Mutex<Vec<String>>,
}

#[derive(Clone, Debug)]
enum Input {
	/// `None` if the version of a path cannot be told, as for a directory:
	/// its own date says nothing about files deeper inside.
	Local {
		path: PathBuf,
		version: Option<LocalVersion>,
	},
	/// `None` if the server did not tell.
	Remote {
		url: Url,
		ssh_identity: Option<PathBuf>,
		version: Option<FileVersion>,
	},
}

/// What tells one local file from another that took its place.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalVersion {
	size: u64,
	modified: Option<std::time::SystemTime>,
	/// Device and inode, which differ for a file that was moved here, even if
	/// it has the size and date of the old one.
	#[cfg(unix)]
	id: (u64, u64),
}

impl LocalVersion {
	/// Follows links, so that a link that points to another file counts too.
	fn of(metadata: &std::fs::Metadata) -> Self {
		Self {
			size: metadata.len(),
			modified: metadata.modified().ok(),
			#[cfg(unix)]
			id: {
				use std::os::unix::fs::MetadataExt;
				(metadata.dev(), metadata.ino())
			},
		}
	}
}

impl SourceInputs {
	/// Notes a local file or directory. To be called before it is opened, so
	/// that a file replaced in between counts as changed.
	///
	/// Anything else, such as a pipe, can be read only once and is left out,
	/// and so is a path that does not exist.
	pub(crate) fn note_path(&self, path: &Path) {
		let Ok(metadata) = std::fs::metadata(path) else { return };
		let version = if metadata.is_file() {
			Some(LocalVersion::of(&metadata))
		} else if metadata.is_dir() {
			None
		} else {
			return;
		};

		let mut inputs = self.files.lock().unwrap_or_else(PoisonError::into_inner);
		// The first one counts: something was opened from it already.
		if !inputs
			.iter()
			.any(|input| matches!(input, Input::Local { path: other, .. } if other == path))
		{
			inputs.push(Input::Local {
				path: path.to_owned(),
				version,
			});
		}
	}

	/// Notes the file `reader` is about to read from `url`.
	pub(crate) async fn note_url(&self, url: &Url, ssh_identity: Option<&Path>, reader: &DataReader) {
		let version = match remote_version(reader).await {
			Ok(version) => version,
			Err(error) => {
				log::debug!("cannot tell the version of '{}': {error:#}", url_for_display(url));
				None
			}
		};

		let mut inputs = self.files.lock().unwrap_or_else(PoisonError::into_inner);
		if !inputs
			.iter()
			.any(|input| matches!(input, Input::Remote { url: other, .. } if other == url))
		{
			inputs.push(Input::Remote {
				url: url.clone(),
				ssh_identity: ssh_identity.map(Path::to_owned),
				version,
			});
		}
	}

	pub(crate) fn note_pipeline(&self, vpl: &str) {
		let mut pipelines = self.pipelines.lock().unwrap_or_else(PoisonError::into_inner);
		pipelines.push(vpl.to_owned());
	}

	/// The text of every pipeline, in an order that does not depend on which one
	/// was opened first.
	pub(crate) fn pipelines(&self) -> Vec<String> {
		let mut pipelines = self.pipelines.lock().unwrap_or_else(PoisonError::into_inner).clone();
		pipelines.sort();
		pipelines
	}

	/// The files read, without the pipelines, each with its version as far as it
	/// is known.
	pub(crate) fn versions(&self) -> BTreeMap<String, FileVersion> {
		let inputs = self.files.lock().unwrap_or_else(PoisonError::into_inner);
		let versions = inputs.iter().map(|input| match input {
			Input::Local { path, version } => {
				let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
				let version = version.as_ref();
				(
					path.display().to_string(),
					version.map_or_else(FileVersion::default, |v| FileVersion::of_local_file(v.size, v.modified)),
				)
			}
			Input::Remote { url, version, .. } => (url_for_display(url), version.clone().unwrap_or_default()),
		});
		versions.filter(|(name, _)| !is_vpl(name)).collect()
	}

	/// Which files changed since they were noted, each with the reason, for a
	/// log message.
	///
	/// A file whose version could not be told when it was opened counts as
	/// changed. One that is gone or cannot be asked about now does not: opening
	/// it again would fail.
	pub async fn changes(&self, runtime: &TilesRuntime) -> Vec<String> {
		let inputs = self.files.lock().unwrap_or_else(PoisonError::into_inner).clone();
		join_all(inputs.iter().map(|input| input.change(runtime)))
			.await
			.into_iter()
			.flatten()
			.collect()
	}
}

fn is_vpl(name: &str) -> bool {
	Path::new(name)
		.extension()
		.is_some_and(|extension| extension.eq_ignore_ascii_case("vpl"))
}

impl Input {
	async fn change(&self, runtime: &TilesRuntime) -> Option<String> {
		match self {
			Input::Local { path, version } => {
				let name = path.display();
				let now = match std::fs::metadata(path) {
					Ok(metadata) => LocalVersion::of(&metadata),
					Err(error) => {
						log::warn!("cannot tell whether '{name}' was replaced: {error}");
						return None;
					}
				};
				match version {
					None => Some(format!("'{name}' is a directory, whose files may have changed")),
					Some(version) if *version != now => Some(format!("'{name}' was replaced or changed")),
					Some(_) => None,
				}
			}
			Input::Remote {
				url,
				ssh_identity,
				version,
			} => {
				let name = url_for_display(url);
				let now = async {
					let reader = open_url_reader(url, ssh_identity.as_deref(), runtime).await?;
					remote_version(&reader).await
				}
				.await;
				match (version, now) {
					(_, Err(error)) => {
						log::warn!("cannot tell whether '{name}' was replaced: {error:#}");
						None
					}
					(Some(version), Ok(Some(now))) => version
						.change_to(&now)
						.map(|change| format!("'{name}' was replaced: {change}")),
					(_, Ok(_)) => Some(format!("'{name}' may have been replaced: its version was not known")),
				}
			}
		}
	}
}

async fn remote_version(reader: &DataReader) -> Result<Option<FileVersion>> {
	tokio::time::timeout(VERSION_TIMEOUT, reader.file_version())
		.await
		.with_context(|| format!("no answer within {} seconds", VERSION_TIMEOUT.as_secs()))?
}
