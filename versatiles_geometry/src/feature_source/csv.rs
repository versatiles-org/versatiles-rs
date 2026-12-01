//! CSV [`FeatureSource`] adapter.
//!
//! Reads a CSV file with explicit longitude/latitude columns. Each row
//! becomes a [`GeoFeature`] with a `Point` geometry. Remaining columns
//! become properties, as numbers where they look like numbers (see
//! [`GeoValue::parse_str_with_decimal_separator`]) unless they are named as
//! string columns. An optional `id_column` is exposed as the feature's `id`.
//!
//! v1 only supports the lon/lat path — WKT geometry columns are out of
//! scope. The `lon_column` and `lat_column` fields are both required.

use std::{collections::HashSet, io::BufReader, path::Path};

use anyhow::{Context, Result, bail};
use futures::stream::{self, BoxStream, StreamExt};
use geo_types::{Geometry, Point};
use versatiles_core::utils::read_csv_iter;

use super::{FeatureSource, ProgressCallback, ProgressReader, SourceInput};
use crate::geo::{GeoFeature, GeoProperties, GeoValue};

/// Reads point features from a CSV file using explicit lon/lat columns.
#[derive(Clone)]
pub struct CsvSource {
	input: SourceInput,
	name: String,
	lon_column: String,
	lat_column: String,
	id_column: Option<String>,
	delimiter: u8,
	decimal_separator: char,
	string_columns: HashSet<String>,
	has_header: bool,
	progress: Option<ProgressCallback>,
}

impl std::fmt::Debug for CsvSource {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("CsvSource")
			.field("input", &self.input)
			.field("name", &self.name)
			.field("lon_column", &self.lon_column)
			.field("lat_column", &self.lat_column)
			.field("id_column", &self.id_column)
			.field("delimiter", &self.delimiter)
			.field("decimal_separator", &self.decimal_separator)
			.field("string_columns", &self.string_columns)
			.field("has_header", &self.has_header)
			.field("progress", &self.progress.as_ref().map(|_| "<callback>"))
			.finish()
	}
}

/// Builder for [`CsvSource`]. `path`, `lon_column`, and `lat_column` are required.
#[derive(Clone)]
pub struct CsvSourceBuilder {
	input: SourceInput,
	lon_column: String,
	lat_column: String,
	id_column: Option<String>,
	delimiter: u8,
	decimal_separator: char,
	string_columns: HashSet<String>,
	has_header: bool,
	progress: Option<ProgressCallback>,
}

impl CsvSourceBuilder {
	/// Construct a builder pointing at `path` with the required lon/lat columns.
	#[must_use]
	pub fn new(path: impl AsRef<Path>, lon_column: impl Into<String>, lat_column: impl Into<String>) -> Self {
		Self::from_input(SourceInput::from(path.as_ref()), lon_column, lat_column)
	}

	/// Construct a builder reading `input` — a path or bytes already in
	/// memory — with the required lon/lat columns.
	#[must_use]
	pub fn from_input(input: SourceInput, lon_column: impl Into<String>, lat_column: impl Into<String>) -> Self {
		Self {
			input,
			lon_column: lon_column.into(),
			lat_column: lat_column.into(),
			id_column: None,
			delimiter: b',',
			decimal_separator: '.',
			string_columns: HashSet::new(),
			has_header: true,
			progress: None,
		}
	}

	/// Attach a [`ProgressCallback`] reporting bytes consumed from the CSV file.
	#[must_use]
	pub fn with_progress(mut self, callback: ProgressCallback) -> Self {
		self.progress = Some(callback);
		self
	}

	/// Override the column whose value becomes the feature's `id` (numeric or string).
	#[must_use]
	pub fn id_column(mut self, name: impl Into<String>) -> Self {
		self.id_column = Some(name.into());
		self
	}

	/// Override the field delimiter (default `,`).
	#[must_use]
	pub fn delimiter(mut self, delimiter: u8) -> Self {
		self.delimiter = delimiter;
		self
	}

	/// Override the decimal separator of numbers (default `.`), in properties
	/// and coordinates alike. With `,`, `1.234,56` reads as 1234.56.
	#[must_use]
	pub fn decimal_separator(mut self, decimal_separator: char) -> Self {
		self.decimal_separator = decimal_separator;
		self
	}

	/// Keep this column's values as text, though they look like numbers, as
	/// postcodes and municipality keys do.
	#[must_use]
	pub fn string_column(mut self, name: impl Into<String>) -> Self {
		self.string_columns.insert(name.into());
		self
	}

	/// Whether the first row contains column names (default `true`). Header-less
	/// CSVs aren't supported in v1; `false` is rejected at [`build`](Self::build).
	#[must_use]
	pub fn has_header(mut self, has_header: bool) -> Self {
		self.has_header = has_header;
		self
	}

	/// Finalize the builder.
	pub fn build(self) -> Result<CsvSource> {
		if !self.has_header {
			bail!("CSV inputs without a header row are not supported in v1");
		}
		let name = self.input.file_stem().unwrap_or_else(|| "features".to_string());
		Ok(CsvSource {
			input: self.input,
			name,
			lon_column: self.lon_column,
			lat_column: self.lat_column,
			id_column: self.id_column,
			delimiter: self.delimiter,
			decimal_separator: self.decimal_separator,
			string_columns: self.string_columns,
			has_header: self.has_header,
			progress: self.progress,
		})
	}
}

/// Rows a load skipped: how many, and why the first one was.
#[derive(Debug, PartialEq)]
struct Skipped {
	count: u64,
	first_error: String,
}

impl FeatureSource for CsvSource {
	fn load(&self) -> Result<BoxStream<'static, Result<GeoFeature>>> {
		let (features, skipped) = self.read_features()?;
		if let Some(skipped) = skipped {
			log::warn!(
				"CSV {} had {} unreadable row(s); first error: {}",
				self.input.label(),
				skipped.count,
				skipped.first_error,
			);
		}
		Ok(stream::iter(features.into_iter().map(Ok)).boxed())
	}

	fn name(&self) -> &str {
		&self.name
	}
}

fn column_index(headers: &[String], name: &str) -> Result<usize> {
	headers
		.iter()
		.position(|h| h == name)
		.ok_or_else(|| anyhow::anyhow!("CSV header is missing required column '{name}'"))
}

impl CsvSource {
	/// Reads every row into a feature.
	///
	/// A row that can't be read, or has no valid coordinates, is skipped and
	/// counted; one bad row never aborts the whole load. This mirrors the lossy
	/// DBF reading in `ShapefileSource`.
	fn read_features(&self) -> Result<(Vec<GeoFeature>, Option<Skipped>)> {
		let label = self.input.label();
		let file = self.input.open().with_context(|| format!("opening CSV file {label}"))?;
		let reader = BufReader::new(ProgressReader::maybe(file, self.progress.clone()));
		let mut records = read_csv_iter(reader, self.delimiter)?;

		let header_names = records
			.next()
			.ok_or_else(|| anyhow::anyhow!("CSV file {label} has no header row"))?
			.with_context(|| format!("reading CSV header from {label}"))?
			.0;
		let lon_idx = column_index(&header_names, &self.lon_column)?;
		let lat_idx = column_index(&header_names, &self.lat_column)?;
		let id_idx = self
			.id_column
			.as_deref()
			.map(|name| column_index(&header_names, name))
			.transpose()?;

		let mut features = Vec::new();
		let mut skipped: Option<Skipped> = None;
		for record in records {
			// A record the reader rejects already names its row.
			let feature = record.and_then(|(fields, row, _)| {
				self
					.build_feature(&fields, lon_idx, lat_idx, id_idx, &header_names)
					.with_context(|| format!("row {row}"))
			});
			match feature {
				Ok(feature) => features.push(feature),
				Err(error) => {
					skipped
						.get_or_insert_with(|| Skipped {
							count: 0,
							first_error: format!("{error:#}"),
						})
						.count += 1;
				}
			}
		}
		Ok((features, skipped))
	}

	/// Turns one row into a point feature.
	fn build_feature(
		&self,
		record: &[String],
		lon_idx: usize,
		lat_idx: usize,
		id_idx: Option<usize>,
		header_names: &[String],
	) -> Result<GeoFeature> {
		let lon_str = record
			.get(lon_idx)
			.map(String::as_str)
			.ok_or_else(|| anyhow::anyhow!("missing lon column value"))?;
		let lat_str = record
			.get(lat_idx)
			.map(String::as_str)
			.ok_or_else(|| anyhow::anyhow!("missing lat column value"))?;
		let lon =
			parse_coordinate(lon_str, self.decimal_separator).with_context(|| format!("parsing lon value '{lon_str}'"))?;
		let lat =
			parse_coordinate(lat_str, self.decimal_separator).with_context(|| format!("parsing lat value '{lat_str}'"))?;

		let mut properties = GeoProperties::new();
		for (idx, name) in header_names.iter().enumerate() {
			// Skip the geometry columns; their values are encoded in the geometry.
			if idx == lon_idx || idx == lat_idx {
				continue;
			}
			// id_column is captured separately; don't duplicate it as a property.
			if Some(idx) == id_idx {
				continue;
			}
			let value = record.get(idx).map_or("", String::as_str);
			let value = if self.string_columns.contains(name) {
				GeoValue::from(value)
			} else {
				GeoValue::parse_str_with_decimal_separator(value, self.decimal_separator)
			};
			properties.insert(name.clone(), value);
		}

		let id = id_idx.and_then(|i| record.get(i)).map(String::as_str).map(parse_id);

		Ok(GeoFeature {
			id,
			geometry: Geometry::Point(Point::new(lon, lat)),
			properties,
		})
	}
}

/// Parses a coordinate written with `decimal_separator`, such as `13,4`.
fn parse_coordinate(raw: &str, decimal_separator: char) -> Result<f64> {
	let value = if decimal_separator == '.' {
		raw.parse()
	} else {
		raw.replace(decimal_separator, ".").parse()
	};
	Ok(value?)
}

/// Parse an id-column value as a `u64` if it parses cleanly; otherwise as a string.
fn parse_id(raw: &str) -> GeoValue {
	if let Ok(n) = raw.parse::<u64>() {
		return GeoValue::from(n);
	}
	GeoValue::from(raw)
}

#[cfg(test)]
mod tests {
	use futures::StreamExt;

	use super::*;
	use crate::ext::type_name;

	const FIXTURE: &str = "../testdata/quakes.csv";

	#[tokio::test]
	async fn loads_fixture_features() -> Result<()> {
		let source = CsvSourceBuilder::new(FIXTURE, "longitude", "latitude")
			.id_column("event_id")
			.build()?;
		assert_eq!(source.name(), "quakes");

		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?);
		}

		assert_eq!(features.len(), 3);
		assert_eq!(type_name(&features[0].geometry), "Point");
		assert_eq!(features[0].id, Some(GeoValue::from(1u64)));
		assert_eq!(features[0].properties.get("magnitude"), Some(&GeoValue::Double(4.2)));
		// Geometry columns are NOT in the property map.
		assert!(features[0].properties.get("longitude").is_none());
		assert!(features[0].properties.get("latitude").is_none());
		// id column is NOT in the property map either.
		assert!(features[0].properties.get("event_id").is_none());
		Ok(())
	}

	/// `versatiles_core`'s reader tests CRLF itself. It is pinned here too,
	/// because the damage would show up here: a `\r` surviving into a coordinate
	/// would fail to parse, and one surviving into a property would be invisible.
	#[tokio::test]
	async fn reads_a_file_with_crlf_line_endings() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("crlf.csv");
		std::fs::write(
			&path,
			"id,longitude,latitude,name\r\n1,13.4,52.5,Berlin\r\n2,9.9,53.5,Hamburg\r\n",
		)?;

		let source = CsvSourceBuilder::new(&path, "longitude", "latitude").build()?;
		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?);
		}

		assert_eq!(features.len(), 2);
		// The last column of each row is where a stray `\r` would end up.
		assert_eq!(features[0].properties.get("name"), Some(&GeoValue::from("Berlin")));
		assert_eq!(features[1].properties.get("name"), Some(&GeoValue::from("Hamburg")));
		assert_eq!(type_name(&features[0].geometry), "Point");
		Ok(())
	}

	#[tokio::test]
	async fn missing_lon_column_errors() -> Result<()> {
		let source = CsvSourceBuilder::new(FIXTURE, "lon_missing", "latitude").build()?;
		let result = source.load();
		assert!(result.is_err());
		let err_str = format!("{:#}", result.err().unwrap());
		assert!(err_str.contains("lon_missing"), "{err_str}");
		Ok(())
	}

	#[tokio::test]
	async fn missing_id_column_errors() -> Result<()> {
		let source = CsvSourceBuilder::new(FIXTURE, "longitude", "latitude")
			.id_column("does_not_exist")
			.build()?;
		let result = source.load();
		assert!(result.is_err());
		let err_str = format!("{:#}", result.err().unwrap());
		assert!(err_str.contains("does_not_exist"), "{err_str}");
		Ok(())
	}

	#[test]
	fn header_less_csv_rejected() {
		let result = CsvSourceBuilder::new(FIXTURE, "longitude", "latitude")
			.has_header(false)
			.build();
		assert!(result.is_err());
	}

	#[tokio::test]
	async fn unparseable_lon_skipped_with_warning() -> Result<()> {
		// One bad row should be silently skipped (with a single log::warn) so
		// downstream consumers (drain loops, FeatureImport) see a partial load.
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("bad.csv");
		std::fs::write(&path, "lon,lat,name\n1.0,2.0,A\nnot_a_number,3.0,B\n3.0,4.0,C\n")?;

		let source = CsvSourceBuilder::new(&path, "lon", "lat").build()?;
		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?); // No bad row leaks as an Err item.
		}
		assert_eq!(features.len(), 2, "expected the two parseable rows");
		Ok(())
	}

	/// The warning used to number data rows from 1 and quote the `csv` crate's
	/// line, which is wrong after a blank line and in every CRLF file. Rows now
	/// count as a spreadsheet does, with the header as row 1.
	#[test]
	fn the_first_skipped_row_is_named_by_its_spreadsheet_row() -> Result<()> {
		let dir = tempfile::tempdir()?;
		let skipped = |content: &str| -> Result<(usize, Option<Skipped>)> {
			let path = dir.path().join("bad.csv");
			std::fs::write(&path, content)?;
			let (features, skipped) = CsvSourceBuilder::new(&path, "lon", "lat").build()?.read_features()?;
			Ok((features.len(), skipped))
		};

		assert_eq!(
			skipped("lon,lat,name\r\n1.0,2.0,A\r\n\r\nnot_a_number,3.0,B\r\n3.0,4.0\r\n5.0,6.0,C\r\n")?,
			(
				2,
				Some(Skipped {
					count: 2,
					first_error: "row 3: parsing lon value 'not_a_number': invalid float literal".into(),
				})
			)
		);
		assert_eq!(
			skipped("lon,lat,name\r\n1.0,2.0,A\r\n3.0,4.0\r\n")?,
			(
				1,
				Some(Skipped {
					count: 1,
					first_error: "row 3 has 2 fields, but the first row has 3".into(),
				})
			)
		);
		assert_eq!(skipped("\u{feff}lon,lat\r\n1.0,2.0\r\n")?, (1, None));
		Ok(())
	}

	async fn load(content: &str, builder: impl FnOnce(CsvSourceBuilder) -> CsvSourceBuilder) -> Result<Vec<GeoFeature>> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("cities.csv");
		std::fs::write(&path, content)?;
		let source = builder(CsvSourceBuilder::new(&path, "lon", "lat")).build()?;
		let mut stream = source.load()?;
		let mut features = Vec::new();
		while let Some(item) = stream.next().await {
			features.push(item?);
		}
		Ok(features)
	}

	/// Properties used to be text whatever they held, so a filter such as
	/// `population > 2000000` matched nothing.
	#[tokio::test]
	async fn cells_that_look_like_numbers_become_numbers() -> Result<()> {
		let features = load(
			"lon,lat,name,population,share,capital,plz\n13.4,52.5,Berlin,3700000,-0.5,true,10115\n11.6,48.1,Munich,1500000,,false,01067\n",
			|b| b,
		)
		.await?;
		let berlin = &features[0].properties;
		assert_eq!(berlin.get("name"), Some(&GeoValue::from("Berlin")));
		assert_eq!(berlin.get("population"), Some(&GeoValue::from(3_700_000)));
		assert_eq!(berlin.get("share"), Some(&GeoValue::Double(-0.5)));
		assert_eq!(berlin.get("capital"), Some(&GeoValue::Bool(true)));
		assert_eq!(berlin.get("plz"), Some(&GeoValue::from(10115)));
		let munich = &features[1].properties;
		assert_eq!(munich.get("share"), Some(&GeoValue::from("")));
		// A leading zero marks a code, not a number.
		assert_eq!(munich.get("plz"), Some(&GeoValue::from("01067")));
		Ok(())
	}

	#[tokio::test]
	async fn a_string_column_stays_text() -> Result<()> {
		let features = load("lon,lat,plz,population\n13.4,52.5,10115,3700000\n", |b| {
			b.string_column("plz")
		})
		.await?;
		assert_eq!(features[0].properties.get("plz"), Some(&GeoValue::from("10115")));
		assert_eq!(
			features[0].properties.get("population"),
			Some(&GeoValue::from(3_700_000))
		);
		Ok(())
	}

	#[tokio::test]
	async fn a_decimal_comma_applies_to_coordinates_and_properties() -> Result<()> {
		let features = load("lon;lat;name;area\n13,4;52,5;Berlin, Mitte;1.234,56\n", |b| {
			b.delimiter(b';').decimal_separator(',')
		})
		.await?;
		assert_eq!(features.len(), 1);
		let Geometry::Point(point) = &features[0].geometry else {
			panic!("expected a point");
		};
		assert_eq!((point.x(), point.y()), (13.4, 52.5));
		assert_eq!(
			features[0].properties.get("name"),
			Some(&GeoValue::from("Berlin, Mitte"))
		);
		assert_eq!(features[0].properties.get("area"), Some(&GeoValue::Double(1234.56)));
		Ok(())
	}

	#[test]
	fn parse_id_prefers_numeric() {
		assert_eq!(parse_id("42"), GeoValue::from(42u64));
		assert_eq!(parse_id("not-a-number"), GeoValue::from("not-a-number"));
	}
}
