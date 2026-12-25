//! What a resumable conversion was started with.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use versatiles_core::{io::FileVersion, json::JsonObject};

/// Everything that decides what a conversion writes. A run can be continued only
/// by one that would write the same.
#[derive(Clone, Debug, Default)]
pub struct Job {
	/// The `VersaTiles` version: another one may encode tiles differently.
	pub version: String,
	/// Fingerprints of the pipelines. Not their text, which can contain
	/// passwords in URLs.
	pub pipelines: Vec<String>,
	/// The options of the conversion that change its output.
	pub options: String,
	/// Fingerprint of the blocks that are read, in order.
	pub plan: String,
	/// The files read, with their versions as far as they are known.
	pub sources: BTreeMap<String, FileVersion>,
	/// The sources that changed while the conversion was interrupted.
	pub changes: Vec<String>,
}

impl Job {
	pub fn to_json(&self) -> String {
		let mut sources = JsonObject::new();
		for (name, version) in &self.sources {
			sources.set(name, version.to_json());
		}
		let mut json = JsonObject::new();
		json.set("version", self.version.clone());
		json.set("pipelines", self.pipelines.clone());
		json.set("options", self.options.clone());
		json.set("plan", self.plan.clone());
		json.set("sources", sources);
		json.set("changes", self.changes.clone());
		json.stringify_pretty_multi_line(100, 0)
	}

	pub fn from_json(text: &str) -> Result<Self> {
		let json = JsonObject::parse_str(text)?;
		let string = |key: &str| json.string(key)?.with_context(|| format!("'{key}' is missing"));
		let strings = |key: &str| json.string_vec(key)?.with_context(|| format!("'{key}' is missing"));
		let mut sources = BTreeMap::new();
		for (name, version) in json.object("sources")?.context("'sources' is missing")?.iter() {
			sources.insert(name.clone(), FileVersion::from_json(version.as_object()?)?);
		}
		Ok(Self {
			version: string("version")?,
			pipelines: strings("pipelines")?,
			options: string("options")?,
			plan: string("plan")?,
			sources,
			changes: strings("changes")?,
		})
	}

	/// Why `now` cannot continue this job, if it can't.
	pub fn conflict(&self, now: &Self) -> Option<String> {
		if self.version != now.version {
			return Some(format!(
				"it was started with VersaTiles {}, and this is {}",
				self.version, now.version
			));
		}
		if self.pipelines != now.pipelines {
			return Some("the pipeline is another one".to_string());
		}
		if !self.sources.keys().eq(now.sources.keys()) {
			let names = |job: &Self| job.sources.keys().cloned().collect::<Vec<_>>().join(", ");
			return Some(format!("it reads {}, not {}", names(self), names(now)));
		}
		if self.options != now.options {
			return Some(format!(
				"its options were {}, and now are {}",
				self.options, now.options
			));
		}
		if self.plan != now.plan {
			return Some("the source covers another area or other zoom levels now".to_string());
		}
		None
	}

	/// How the sources changed since this job was saved.
	pub fn source_changes(&self, now: &Self) -> Vec<String> {
		self
			.sources
			.iter()
			.filter_map(|(name, version)| {
				version.change_to(now.sources.get(name)?)?;
				Some(format!("'{name}' changed"))
			})
			.collect()
	}
}
