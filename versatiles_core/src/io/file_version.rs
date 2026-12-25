use std::{
	fmt,
	time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

use crate::json::JsonObject;

/// What a server tells about the version of a file, enough to notice that the
/// file was replaced.
///
/// Two parts of a file may only be put together if they come from the same
/// version. A container that was replaced would otherwise be read with the
/// index of the old file and the tiles of the new one, which gives arbitrary
/// bytes and no error (#360).
#[derive(Clone, Debug, Default)]
pub struct FileVersion {
	/// The length of the whole file in bytes.
	pub(crate) size: Option<u64>,
	/// The `ETag` of an HTTP response, without the mark of a weak one.
	pub(crate) etag: Option<String>,
	/// When the file was last changed, as the server writes it.
	pub(crate) last_modified: Option<String>,
}

impl FileVersion {
	/// The version an HTTP response says it is, or is a part of.
	pub(crate) fn of_response(response: &reqwest::Response) -> Self {
		let header = |name: &str| Some(response.headers().get(name)?.to_str().ok()?.trim().to_owned());
		let size = if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
			header("content-range").and_then(|value| value.rsplit_once('/')?.1.parse().ok())
		} else {
			response.content_length()
		};
		Self {
			size,
			// Whether the tag is a weak one may differ between a server and a
			// cache in front of it; the tag itself does not.
			etag: header("etag").map(|tag| tag.strip_prefix("W/").unwrap_or(&tag).to_owned()),
			last_modified: header("last-modified"),
		}
	}

	/// The version of a local file, by its size and date.
	#[must_use]
	pub fn of_local_file(size: u64, modified: Option<SystemTime>) -> Self {
		let since_epoch = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
		Self {
			size: Some(size),
			etag: None,
			last_modified: since_epoch.map(|time| format!("{}.{:09}", time.as_secs(), time.subsec_nanos())),
		}
	}

	/// This version as JSON, to compare it with one in a later run.
	#[must_use]
	pub fn to_json(&self) -> JsonObject {
		let mut json = JsonObject::new();
		// As text, since a JSON number is not exact for every size.
		json.set_optional("size", &self.size.map(|size| size.to_string()));
		json.set_optional("etag", &self.etag);
		json.set_optional("last_modified", &self.last_modified);
		json
	}

	/// Reads what [`to_json`](Self::to_json) returned.
	///
	/// # Errors
	/// Returns an error if a field has the wrong type.
	pub fn from_json(json: &JsonObject) -> Result<Self> {
		Ok(Self {
			size: json.string("size")?.map(|size| size.parse()).transpose()?,
			etag: json.string("etag")?,
			last_modified: json.string("last_modified")?,
		})
	}

	/// How `later` shows that the file was replaced, if it does.
	///
	/// Only what both versions tell is compared. An `ETag` alone does not count
	/// if size and date stayed the same, nor does a date if the `ETag` did:
	/// several servers behind one address can each have their own for the same
	/// file.
	#[must_use]
	pub fn change_to(&self, later: &Self) -> Option<String> {
		fn differ<T: PartialEq + fmt::Display>(name: &str, a: Option<&T>, b: Option<&T>) -> Option<String> {
			let (a, b) = (a?, b?);
			(a != b).then(|| format!("{name} was {a} and is now {b}"))
		}
		fn same(a: Option<&String>, b: Option<&String>) -> bool {
			a.is_some() && a == b
		}

		let (etag, date) = (self.etag.as_ref(), self.last_modified.as_ref());
		let (later_etag, later_date) = (later.etag.as_ref(), later.last_modified.as_ref());

		if let Some(change) = differ("its size", self.size.as_ref(), later.size.as_ref()) {
			return Some(change);
		}
		if same(etag, later_etag) || same(date, later_date) {
			return None;
		}
		differ("its ETag", etag, later_etag).or_else(|| differ("its date", date, later_date))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn version(size: u64, etag: &str, last_modified: &str) -> FileVersion {
		let header = |value: &str| (!value.is_empty()).then(|| value.to_owned());
		FileVersion {
			size: Some(size),
			etag: header(etag),
			last_modified: header(last_modified),
		}
	}

	#[rstest::rstest]
	#[case::nothing_changed((9, "a", "Mon"), (9, "a", "Mon"), None)]
	#[case::size((9, "a", "Mon"), (8, "a", "Mon"), Some("its size was 9 and is now 8"))]
	#[case::etag((9, "a", ""), (9, "b", ""), Some("its ETag was a and is now b"))]
	#[case::date((9, "", "Mon"), (9, "", "Tue"), Some("its date was Mon and is now Tue"))]
	#[case::etag_and_date((9, "a", "Mon"), (9, "b", "Tue"), Some("its ETag was a and is now b"))]
	#[case::two_servers_with_their_own_tags((9, "a", "Mon"), (9, "b", "Mon"), None)]
	#[case::two_servers_with_their_own_dates((9, "a", "Mon"), (9, "a", "Tue"), None)]
	#[case::a_header_is_missing((9, "a", "Mon"), (9, "", ""), None)]
	#[case::no_headers((9, "", ""), (9, "", ""), None)]
	fn a_replaced_file_is_recognised(
		#[case] first: (u64, &str, &str),
		#[case] later: (u64, &str, &str),
		#[case] change: Option<&str>,
	) {
		let first = version(first.0, first.1, first.2);
		let later = version(later.0, later.1, later.2);
		assert_eq!(first.change_to(&later).as_deref(), change);
	}
}
