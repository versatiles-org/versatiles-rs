//! GeoJSON [`FeatureSource`] adapter.
//!
//! Supports two on-disk shapes:
//!
//! - [`Format::FeatureCollection`] — a single GeoJSON document: a
//!   `FeatureCollection`, a single `Feature` or a bare geometry. Read in full
//!   with [`crate::geojson::read_geojson`].
//! - [`Format::LineDelimited`] — line-delimited GeoJSON: NDGeoJSON / GeoJSONL
//!   (one feature per physical line) or RFC 8142 GeoJSON Text Sequences
//!   (records prefixed with `U+001E`, may span multiple physical lines).
//!   The two shapes are auto-detected from the file's leading byte; see
//!   [`crate::geojson::read_line_delimited_geojson_iter`].

use std::{io::BufReader, path::Path};

use anyhow::{Context, Result};
use futures::stream::{self, BoxStream, StreamExt};

use super::{FeatureSource, ProgressCallback, ProgressReader, SourceInput};
use crate::{
	geo::GeoFeature,
	geojson::{read_geojson, read_line_delimited_geojson_iter},
};

/// On-disk shape of a GeoJSON file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
	/// A single JSON document, usually a `FeatureCollection`. A single `Feature`
	/// or a bare geometry is read as a collection of one.
	FeatureCollection,
	/// One GeoJSON feature per line (NDGeoJSON / GeoJSONL).
	LineDelimited,
}

/// Reads features from a GeoJSON file.
#[derive(Clone)]
pub struct GeoJsonSource {
	input: SourceInput,
	name: String,
	format: Format,
	progress: Option<ProgressCallback>,
}

impl std::fmt::Debug for GeoJsonSource {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GeoJsonSource")
			.field("input", &self.input)
			.field("name", &self.name)
			.field("format", &self.format)
			.field("progress", &self.progress.as_ref().map(|_| "<callback>"))
			.finish()
	}
}

impl GeoJsonSource {
	/// Construct a new source for a file holding one GeoJSON document, in
	/// [`Format::FeatureCollection`].
	///
	/// `name()` returns the filename stem of `path`.
	#[must_use]
	pub fn new(path: impl AsRef<Path>) -> Self {
		Self::with_format(path, Format::FeatureCollection)
	}

	/// Construct a new source for a newline-delimited GeoJSON file
	/// (one feature per line).
	#[must_use]
	pub fn new_line_delimited(path: impl AsRef<Path>) -> Self {
		Self::with_format(path, Format::LineDelimited)
	}

	/// Reads `path` in an explicitly chosen format.
	///
	/// The layer name defaults to the file stem, or `"features"` when the path
	/// has none.
	#[must_use]
	pub fn with_format(path: impl AsRef<Path>, format: Format) -> Self {
		Self::from_input(SourceInput::from(path.as_ref()), format)
	}

	/// Reads `input` — a path or bytes already in memory — in an explicitly
	/// chosen format.
	///
	/// The layer name defaults to the file stem, or `"features"` when there is
	/// none.
	#[must_use]
	pub fn from_input(input: SourceInput, format: Format) -> Self {
		let name = input.file_stem().unwrap_or_else(|| "features".to_string());
		Self {
			input,
			name,
			format,
			progress: None,
		}
	}

	/// Attach a [`ProgressCallback`] that will be invoked with the number of
	/// bytes read from the underlying file on every successful read.
	#[must_use]
	pub fn with_progress(mut self, callback: ProgressCallback) -> Self {
		self.progress = Some(callback);
		self
	}
}

impl FeatureSource for GeoJsonSource {
	fn load(&self) -> Result<BoxStream<'static, Result<GeoFeature>>> {
		let label = self.input.label();
		let file = self
			.input
			.open()
			.with_context(|| format!("opening GeoJSON file {label}"))?;
		let reader = ProgressReader::maybe(file, self.progress.clone());
		match self.format {
			Format::FeatureCollection => {
				let collection =
					read_geojson(BufReader::new(reader)).with_context(|| format!("parsing GeoJSON file {label}"))?;
				Ok(stream::iter(collection.features.into_iter().map(Ok)).boxed())
			}
			Format::LineDelimited => {
				// Auto-detect NDGeoJSON vs RFC 8142 GeoJSON Text Sequences from
				// the leading byte; RFC 8142 records can span physical lines, so
				// the line-based reader splits them in the wrong place.
				let iter = read_line_delimited_geojson_iter(BufReader::new(reader))
					.with_context(|| format!("opening line-delimited GeoJSON file {label}"))?;
				// Wrap the parser iterator directly — pulling features one-at-a-time
				// avoids materialising the full Vec<GeoFeature> in the source on top
				// of whatever the consumer is building. Critical for multi-GB inputs.
				Ok(stream::iter(
					iter.map(move |item| item.with_context(|| format!("parsing line-delimited GeoJSON file {label}"))),
				)
				.boxed())
			}
		}
	}

	fn name(&self) -> &str {
		&self.name
	}
}

#[cfg(test)]
mod tests {
	use futures::StreamExt;

	use super::*;
	use crate::ext::type_name;

	const FIXTURE: &str = "../testdata/places.geojson";

	#[tokio::test]
	async fn loads_fixture_features() -> Result<()> {
		let source = GeoJsonSource::new(FIXTURE);
		assert_eq!(source.name(), "places");

		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?);
		}

		assert_eq!(features.len(), 4, "fixture has 4 features");
		assert_eq!(type_name(&features[0].geometry), "Point");
		assert_eq!(type_name(&features[1].geometry), "LineString");
		assert_eq!(type_name(&features[2].geometry), "Polygon");
		assert_eq!(type_name(&features[3].geometry), "MultiPolygon");
		Ok(())
	}

	#[test]
	fn name_falls_back_for_extensionless_path() {
		let s = GeoJsonSource::new("foo");
		assert_eq!(s.name(), "foo");
	}

	#[test]
	fn missing_file_errors() {
		let s = GeoJsonSource::new("/nonexistent/does-not-exist.geojson");
		assert!(s.load().is_err());
	}

	#[tokio::test]
	async fn loads_line_delimited_fixture() -> Result<()> {
		let source = GeoJsonSource::new_line_delimited("../testdata/places.geojsonl");
		assert_eq!(source.name(), "places");

		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?);
		}

		assert_eq!(features.len(), 4, "fixture has 4 features");
		assert_eq!(type_name(&features[0].geometry), "Point");
		assert_eq!(type_name(&features[1].geometry), "LineString");
		assert_eq!(type_name(&features[2].geometry), "Polygon");
		assert_eq!(type_name(&features[3].geometry), "MultiPolygon");
		Ok(())
	}

	#[tokio::test]
	async fn line_delimited_skips_blank_lines() -> Result<()> {
		// Line-delimited fixture with a blank line between features — should
		// yield 2 features, not error.
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("blanks.geojsonl");
		std::fs::write(
			&path,
			"{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{}}\n\
			 \n\
			 {\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[1,1]},\"properties\":{}}\n",
		)?;

		let source = GeoJsonSource::new_line_delimited(&path);
		let mut stream = source.load()?;
		let mut count = 0;
		while let Some(item) = stream.next().await {
			item?;
			count += 1;
		}
		assert_eq!(count, 2);
		Ok(())
	}

	#[tokio::test]
	async fn line_delimited_handles_rfc8142_text_sequences() -> Result<()> {
		// RFC 8142 GeoJSON Text Sequences: records are separated by U+001E
		// and the JSON inside a record may contain newlines (pretty-printed
		// or just whitespace). Verify both single-line and multi-line records.
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("rs.geojsonseq");
		std::fs::write(
			&path,
			"\u{1E}{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{}}\n\
			 \u{1E}{\n  \"type\": \"Feature\",\n  \"geometry\": { \"type\": \"Point\", \"coordinates\": [1, 1] },\n  \"properties\": {}\n}\n",
		)?;

		let source = GeoJsonSource::new_line_delimited(&path);
		let mut stream = source.load()?;
		let mut count = 0;
		while let Some(item) = stream.next().await {
			item?;
			count += 1;
		}
		assert_eq!(count, 2, "both single-line and multi-line records should parse");
		Ok(())
	}

	#[tokio::test]
	async fn line_delimited_errors_on_bad_line() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("bad.geojsonl");
		std::fs::write(
			&path,
			"{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{}}\n\
			 {not valid json}\n",
		)?;

		let source = GeoJsonSource::new_line_delimited(&path);
		let mut stream = source.load()?;
		let mut had_error = false;
		while let Some(item) = stream.next().await {
			if item.is_err() {
				had_error = true;
			}
		}
		assert!(had_error, "malformed line should surface as a stream error");
		Ok(())
	}
}
