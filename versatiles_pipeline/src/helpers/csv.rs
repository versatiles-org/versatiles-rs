//! CSV/TSV file reader with configurable separators.
//!
//! This module provides [`CsvReader`], a flexible reader for CSV and TSV files
//! that supports different regional formats commonly used in Europe.
//!
//! # Features
//!
//! - **Auto-detection**: Automatically uses tab separator for `.tsv` files
//! - **Configurable field separator**: Support for comma (`,`), semicolon (`;`), tab (`\t`), or any character
//! - **Configurable decimal separator**: Support for dot (`.`) or comma (`,`) in numeric values
//! - **Progress reporting**: Integrates with the tiles runtime for progress feedback
//!
//! # Examples
//!
//! ## Standard CSV (US/UK format)
//! ```no_run
//! # use std::path::Path;
//! # use versatiles_container::TilesRuntime;
//! # use versatiles_pipeline::CsvReader;
//! # async fn example() -> anyhow::Result<()> {
//! # let runtime = TilesRuntime::default();
//! let data = CsvReader::new(Path::new("data.csv"), runtime)
//!     .read()
//!     .await?;
//! # Ok(()) }
//! ```
//!
//! ## German CSV (semicolon + comma decimal)
//! ```no_run
//! # use std::path::Path;
//! # use versatiles_container::TilesRuntime;
//! # use versatiles_pipeline::CsvReader;
//! # async fn example() -> anyhow::Result<()> {
//! # let runtime = TilesRuntime::default();
//! let data = CsvReader::new(Path::new("data.csv"), runtime)
//!     .with_field_separator(';')
//!     .with_decimal_separator(',')
//!     .read()
//!     .await?;
//! # Ok(()) }
//! ```
//!
//! ## TSV file (auto-detected)
//! ```no_run
//! # use std::path::Path;
//! # use versatiles_container::TilesRuntime;
//! # use versatiles_pipeline::CsvReader;
//! # async fn example() -> anyhow::Result<()> {
//! # let runtime = TilesRuntime::default();
//! // Tab separator is auto-detected from .tsv extension
//! let data = CsvReader::new(Path::new("data.tsv"), runtime)
//!     .read()
//!     .await?;
//! # Ok(()) }
//! ```

use std::{collections::HashSet, io::BufReader, path::Path};

use anyhow::{Result, bail};
use versatiles_container::TilesRuntime;
use versatiles_core::utils::{CSV_SEPARATOR_CANDIDATES, CsvHeader, read_csv_header, read_csv_iter};
use versatiles_derive::context;
use versatiles_geometry::{
	feature_source::SourceInput,
	geo::{GeoProperties, GeoValue},
};

/// A configurable CSV/TSV file reader.
///
/// `CsvReader` reads delimited text files and converts each row into [`GeoProperties`],
/// which can then be used to update vector tile features.
///
/// The reader automatically detects TSV files by extension and supports configurable
/// field and decimal separators for international CSV formats.
///
/// # Example
///
/// ```no_run
/// use std::path::Path;
/// use versatiles_pipeline::CsvReader;
/// # use versatiles_container::TilesRuntime;
/// # async fn example() -> anyhow::Result<()> {
/// # let runtime = TilesRuntime::default();
///
/// // Read a German CSV file with semicolon separator and comma decimals
/// let data = CsvReader::new(Path::new("german_data.csv"), runtime)
///     .with_field_separator(';')
///     .with_decimal_separator(',')
///     .read()
///     .await?;
///
/// // Each row becomes a GeoProperties map
/// for row in &data {
///     println!("{:?}", row.get("column_name"));
/// }
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct CsvReader {
	/// Field separator byte. Defaults to `b','` for `.csv` files and `b'\t'` for `.tsv` files.
	pub field_separator: u8,

	/// Decimal separator for parsing floating-point numbers.
	/// - `None` (default): Uses `.` as decimal separator
	/// - `Some(',')`: Uses `,` as decimal separator (common in German/French locales)
	pub decimal_separator: Option<char>,

	runtime: TilesRuntime,
	input: SourceInput,
	string_fields: HashSet<String>,
}

impl CsvReader {
	/// Creates a new `CsvReader` for the given file path.
	///
	/// The field separator is automatically detected based on the file extension:
	/// - `.tsv` files use tab (`\t`) as separator
	/// - All other files use comma (`,`) as separator
	///
	/// # Arguments
	///
	/// * `path` - Path to the CSV/TSV file to read
	/// * `runtime` - Tiles runtime for progress reporting
	///
	/// # Example
	///
	/// ```no_run
	/// # use std::path::Path;
	/// # use versatiles_container::TilesRuntime;
	/// use versatiles_pipeline::CsvReader;
	///
	/// let runtime = TilesRuntime::default();
	/// let reader = CsvReader::new(Path::new("data.csv"), runtime);
	/// ```
	#[must_use]
	pub fn new(path: &Path, runtime: TilesRuntime) -> Self {
		Self::from_input(SourceInput::from(path), runtime)
	}

	/// Creates a new `CsvReader` for `input`: a path, or a file already in
	/// memory, such as one fetched from a URL.
	///
	/// The separator is detected from the extension as in [`new`](Self::new);
	/// for bytes, from the extension of the label's last segment.
	#[must_use]
	pub fn from_input(input: SourceInput, runtime: TilesRuntime) -> Self {
		let field_separator = if input.extension().as_deref() == Some("tsv") {
			b'\t'
		} else {
			b','
		};

		Self {
			field_separator,
			decimal_separator: None,
			runtime,
			input,
			string_fields: HashSet::new(),
		}
	}

	/// Sets a custom field separator character.
	///
	/// Use this to override the auto-detected separator. Common values:
	/// - `,` (comma) - Standard CSV format (US/UK)
	/// - `;` (semicolon) - European CSV format (Germany, France)
	/// - `\t` (tab) - TSV format
	///
	/// # Example
	///
	/// ```no_run
	/// # use std::path::Path;
	/// # use versatiles_container::TilesRuntime;
	/// # use versatiles_pipeline::CsvReader;
	/// # let (path, runtime) = (Path::new("data.csv"), TilesRuntime::default());
	/// // Parse a German CSV file with semicolon separator
	/// let reader = CsvReader::new(path, runtime)
	///     .with_field_separator(';');
	/// ```
	#[must_use]
	pub fn with_field_separator(mut self, sep: char) -> Self {
		self.field_separator = sep as u8;
		self
	}

	/// Sets a custom decimal separator for parsing numbers.
	///
	/// By default, numbers are parsed with `.` as the decimal separator.
	/// Use this for files where numbers use `,` as the decimal separator
	/// (common in German, French, and other European locales).
	///
	/// # Example
	///
	/// ```no_run
	/// # use std::path::Path;
	/// # use versatiles_container::TilesRuntime;
	/// # use versatiles_pipeline::CsvReader;
	/// # let (path, runtime) = (Path::new("data.csv"), TilesRuntime::default());
	/// // Parse German numbers like "3,14" as 3.14
	/// let reader = CsvReader::new(path, runtime)
	///     .with_decimal_separator(',');
	/// ```
	///
	/// # Note
	///
	/// Setting the decimal separator to `.` is a no-op (keeps default behavior).
	#[must_use]
	pub fn with_decimal_separator(mut self, sep: char) -> Self {
		self.decimal_separator = if sep == '.' { None } else { Some(sep) };
		self
	}

	/// Reads this column as text, without trying to parse it as a number.
	#[must_use]
	pub fn with_string_field(mut self, field_name: &str) -> Self {
		self.string_fields.insert(field_name.to_string());
		self
	}

	/// Reads only the header row, using this reader's configured field separator.
	///
	/// Same parser as [`read`](Self::read), so the columns reported here are exactly
	/// the property names a full read will produce. Use this to offer column names
	/// (for `lon_column`, `id_field_data`, …) without paying for the whole file.
	///
	/// To detect the separator rather than rely on the extension default, call
	/// [`versatiles_core::utils::read_csv_header`] with `None` directly.
	///
	/// # Errors
	/// Returns an error if the file cannot be opened, has no header row, or cannot
	/// be parsed with the configured separator.
	///
	/// # Example
	///
	/// ```no_run
	/// # use std::path::Path;
	/// # use versatiles_container::TilesRuntime;
	/// # use versatiles_pipeline::CsvReader;
	/// # fn example() -> anyhow::Result<()> {
	/// # let runtime = TilesRuntime::default();
	/// let columns = CsvReader::new(Path::new("data.csv"), runtime)
	///     .with_field_separator(';')
	///     .read_header()?
	///     .columns;
	/// # Ok(()) }
	/// ```
	pub fn read_header(&self) -> Result<CsvHeader> {
		match &self.input {
			SourceInput::Path(path) => read_csv_header(path, Some(self.field_separator)),
			SourceInput::Bytes { .. } => {
				let reader = BufReader::new(self.input.open()?);
				let columns = read_csv_iter(reader, self.field_separator)?
					.next()
					.ok_or_else(|| anyhow::anyhow!("CSV file has no header row"))??
					.0;
				Ok(CsvHeader {
					columns,
					separator: self.field_separator,
				})
			}
		}
	}

	/// Converts a string value to a [`GeoValue`], applying decimal separator conversion if needed.
	///
	/// With a decimal separator set, `.` may group thousands (`1.234.567,89`), but
	/// only in groups of three. The converted cell is used only if it is a number:
	/// any other cell, such as `Berlin, Mitte`, is kept exactly as it was (#340).
	fn convert_value(&self, value: &str) -> GeoValue {
		let Some(decimal_sep) = self.decimal_separator else {
			return GeoValue::parse_str(value);
		};
		let ungrouped = strip_thousands_dots(value, decimal_sep);
		let converted = ungrouped.as_deref().unwrap_or(value).replace(decimal_sep, ".");
		match GeoValue::parse_str(&converted) {
			number @ (GeoValue::Double(_) | GeoValue::Float(_) | GeoValue::Int(_) | GeoValue::UInt(_)) => number,
			_ => GeoValue::parse_str(value),
		}
	}

	/// Refuses a header that is one column holding another separator, such as
	/// `"Name";"Ort"` read with `,`: the file is almost certainly separated by
	/// that one, and a join on a single column has nothing to add anyway.
	fn check_header_is_split(&self, header: &[String]) -> Result<()> {
		let [column] = header else {
			return Ok(());
		};
		if let Some(&separator) = CSV_SEPARATOR_CANDIDATES
			.iter()
			.find(|&&candidate| candidate != self.field_separator && column.contains(char::from(candidate)))
		{
			bail!(
				"read with the separator {:?}, the header is one column, {column:?}; the file looks separated by {:?}",
				char::from(self.field_separator),
				char::from(separator),
			);
		}
		Ok(())
	}

	/// Reads the CSV/TSV file and returns all rows as [`GeoProperties`].
	///
	/// The first row is treated as the header and defines the property names.
	/// Each subsequent row becomes a [`GeoProperties`] map where keys are
	/// column names and values are automatically parsed as numbers, booleans,
	/// or strings.
	///
	/// # Returns
	///
	/// A vector of [`GeoProperties`], one for each data row (excluding the header).
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be opened or read, if its header is
	/// one column that holds another separator, or at the first row with a
	/// different number of fields than the header or with text that is not
	/// UTF-8. The error names that row.
	///
	/// # Example
	///
	/// ```no_run
	/// # use std::path::Path;
	/// # use versatiles_container::TilesRuntime;
	/// # use versatiles_pipeline::CsvReader;
	/// # async fn example() -> anyhow::Result<()> {
	/// # let runtime = TilesRuntime::default();
	/// let data = CsvReader::new(Path::new("data.csv"), runtime)
	///     .read()
	///     .await?;
	///
	/// for row in &data {
	///     if let Some(name) = row.get("name") {
	///         println!("Name: {name}");
	///     }
	/// }
	/// # Ok(()) }
	/// ```
	#[context("Failed to read CSV file {}", self.input.label())]
	pub async fn read(&self) -> Result<Vec<GeoProperties>> {
		let file = self.input.open()?;
		let progress = self.runtime.create_progress("read csv", self.input.len());

		let reader = BufReader::new(file);

		let mut iter = read_csv_iter(reader, self.field_separator)?;
		let header: Vec<String> = iter
			.next()
			.ok_or_else(|| anyhow::anyhow!("CSV file has no header row"))??
			.0;
		self.check_header_is_split(&header)?;

		// The first bad row ends the read, and its error, which names the row, is
		// the error. Going on would only add errors that follow from it, and a
		// join that silently lacks some rows is worse than none.
		let mut data = Vec::new();
		for record in iter {
			let (fields, _row, byte_pos) = record?;
			progress.set_position(byte_pos as u64);
			data.push(
				fields
					.into_iter()
					.zip(&header)
					.map(|(value, key)| {
						let value = if self.string_fields.contains(key) {
							GeoValue::String(value)
						} else {
							self.convert_value(&value)
						};
						(key.clone(), value)
					})
					.collect(),
			);
		}

		progress.finish();
		Ok(data)
	}
}

/// Removes the `.` thousands separators from a number written like `-1.234.567,89`.
///
/// Returns `None` unless `value` is grouped correctly: a first group of one to
/// three digits without a leading zero, then at least one `.` followed by
/// exactly three digits, then optionally `decimal_sep` and digits. So `1.5` and
/// `1.234.56` are not grouped numbers and stay as they are.
fn strip_thousands_dots(value: &str, decimal_sep: char) -> Option<String> {
	let (sign, unsigned) = match value.strip_prefix('-') {
		Some(rest) => ("-", rest),
		None => ("", value),
	};
	let (integer, fraction) = match unsigned.split_once(decimal_sep) {
		Some((integer, fraction)) => (integer, Some(fraction)),
		None => (unsigned, None),
	};

	let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
	let mut groups = integer.split('.');
	let first = groups.next()?;
	if !all_digits(first) || first.len() > 3 || first.starts_with('0') {
		return None;
	}
	let rest: Vec<&str> = groups.collect();
	if rest.is_empty() || !rest.iter().all(|group| group.len() == 3 && all_digits(group)) {
		return None;
	}
	if fraction.is_some_and(|fraction| !all_digits(fraction)) {
		return None;
	}

	let mut result = format!("{sign}{first}{}", rest.concat());
	if let Some(fraction) = fraction {
		result.push(decimal_sep);
		result.push_str(fraction);
	}
	Some(result)
}

#[cfg(test)]
mod tests {
	use std::{fs::File, io::Write};

	use assert_fs::NamedTempFile;

	use super::*;

	fn make_temp_file(name: &str, content: &str) -> Result<NamedTempFile> {
		let temp_file = NamedTempFile::new(name)?;
		let mut file = File::create(&temp_file)?;
		writeln!(&mut file, "{content}")?;
		drop(file);
		Ok(temp_file)
	}

	fn make_temp_csv(content: &str) -> Result<NamedTempFile> {
		make_temp_file("test.csv", content)
	}

	fn runtime() -> TilesRuntime {
		TilesRuntime::new_silent()
	}

	#[tokio::test]
	async fn test_read_csv_file() -> Result<()> {
		let file_path =
			make_temp_csv("name,age,city\nJohn Doe,30,New York\nJane Smith,25,Los Angeles\nAlice Johnson,28,Chicago")?;
		let data = CsvReader::new(file_path.path(), runtime()).read().await?;

		assert_eq!(data.len(), 3);

		let john = &data[0];
		assert_eq!(john.get("name").unwrap(), &GeoValue::from("John Doe"));
		assert_eq!(john.get("age").unwrap(), &GeoValue::from(30));
		assert_eq!(john.get("city").unwrap(), &GeoValue::from("New York"));

		let jane = &data[1];
		assert_eq!(jane.get("name").unwrap(), &GeoValue::from("Jane Smith"));
		assert_eq!(jane.get("age").unwrap(), &GeoValue::from(25));
		assert_eq!(jane.get("city").unwrap(), &GeoValue::from("Los Angeles"));

		let alice = &data[2];
		assert_eq!(alice.get("name").unwrap(), &GeoValue::from("Alice Johnson"));
		assert_eq!(alice.get("age").unwrap(), &GeoValue::from(28));
		assert_eq!(alice.get("city").unwrap(), &GeoValue::from("Chicago"));

		Ok(())
	}

	/// The reader `vector_update_properties` uses, on the line ending Excel
	/// writes. `versatiles_core::utils::csv` covers the parser underneath; this
	/// covers the layer that turns its fields into properties, where a `\r` left
	/// on the end of a value would quietly become part of the data.
	#[tokio::test]
	async fn reads_a_file_with_crlf_line_endings() -> Result<()> {
		let file_path = make_temp_csv("name;price\r\nApfel;1,99\r\nBirne;2,49\r\n")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.with_decimal_separator(',')
			.read()
			.await?;

		assert_eq!(data.len(), 2);
		assert_eq!(data[0].get("name"), Some(&GeoValue::from("Apfel")));
		assert_eq!(data[0].get("price"), Some(&GeoValue::from(1.99)));
		assert_eq!(data[1].get("name"), Some(&GeoValue::from("Birne")));

		// The header keys carry no `\r` either, or every lookup above would miss.
		let header = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read_header()?;
		assert_eq!(header.columns, vec!["name".to_string(), "price".to_string()]);
		Ok(())
	}

	/// The ordinary German export, `;`-separated with quoted fields, read with
	/// the `,` that `.csv` defaults to. The parser joins it into one column, so
	/// the reader has to say what went wrong.
	#[tokio::test]
	async fn a_one_column_header_with_another_separator_names_it() -> Result<()> {
		let file_path = make_temp_csv("\"Name\";\"Ort\"\n\"Doe, Jane\";Berlin")?;
		let error = CsvReader::new(file_path.path(), runtime()).read().await.unwrap_err();
		let message = format!("{error:#}");
		assert!(
			message.contains(
				r#"read with the separator ',', the header is one column, "Name;\"Ort\""; the file looks separated by ';'"#
			),
			"{message}"
		);

		// A real single-column file is fine.
		let file_path = make_temp_csv("name\nBerlin")?;
		assert_eq!(CsvReader::new(file_path.path(), runtime()).read().await?.len(), 1);
		Ok(())
	}

	/// The error used to be "found 1 error(s) while reading csv", with the
	/// cause printed to stderr in the middle of the progress bar.
	#[tokio::test]
	async fn a_short_row_is_the_error_and_names_its_row() -> Result<()> {
		let file_path = make_temp_csv("id;name;value\r\n1;Berlin;1,5\r\n2;Hamburg\r\n3;Bremen;2\r\n")?;
		let error = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read()
			.await
			.unwrap_err();
		let message = format!("{error:#}");
		assert!(
			message.ends_with("row 3 has 2 fields, but the first row has 3"),
			"{message}"
		);
		Ok(())
	}

	/// German statistics exports are often Windows-1252, where `ü` is one byte
	/// that is not UTF-8.
	#[tokio::test]
	async fn a_file_that_is_not_utf8_says_so() -> Result<()> {
		let file_path = NamedTempFile::new("test.csv")?;
		std::fs::write(&file_path, b"id;name\n1;M\xfcnchen\n")?;
		let error = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read()
			.await
			.unwrap_err();
		let message = format!("{error:#}");
		assert!(
			message.ends_with("row 2, field 2: the text is not UTF-8; save the file as UTF-8"),
			"{message}"
		);
		Ok(())
	}

	/// Excel's "CSV UTF-8" starts with a byte order mark, which used to become
	/// part of the first column's name, so a join on it found no key.
	#[tokio::test]
	async fn a_byte_order_mark_is_not_part_of_the_first_column() -> Result<()> {
		let file_path = make_temp_csv("\u{feff}id;name\r\n1;Berlin\r\n")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read()
			.await?;
		assert_eq!(data[0].get("id"), Some(&GeoValue::from(1)));
		Ok(())
	}

	#[tokio::test]
	async fn test_read_empty_csv_file() -> Result<()> {
		let file_path = make_temp_csv("name,age,city")?;
		let data = CsvReader::new(file_path.path(), runtime()).read().await?;
		assert_eq!(data, []);
		Ok(())
	}

	#[tokio::test]
	async fn test_read_csv_file_missing_values() -> Result<()> {
		let file_path = make_temp_csv("name,age,city\nJohn Doe,,New York\n,25,Los Angeles\nAlice Johnson,28,")?;

		let data = CsvReader::new(file_path.path(), runtime()).read().await?;

		assert_eq!(data.len(), 3);

		let john = &data[0];
		assert_eq!(john.get("name").unwrap(), &GeoValue::from("John Doe"));
		assert_eq!(john.get("age").unwrap(), &GeoValue::from(""));
		assert_eq!(john.get("city").unwrap(), &GeoValue::from("New York"));

		let jane = &data[1];
		assert_eq!(jane.get("name").unwrap(), &GeoValue::from(""));
		assert_eq!(jane.get("age").unwrap(), &GeoValue::from(25));
		assert_eq!(jane.get("city").unwrap(), &GeoValue::from("Los Angeles"));

		let alice = &data[2];
		assert_eq!(alice.get("name").unwrap(), &GeoValue::from("Alice Johnson"));
		assert_eq!(alice.get("age").unwrap(), &GeoValue::from(28));
		assert_eq!(alice.get("city").unwrap(), &GeoValue::from(""));

		Ok(())
	}

	#[tokio::test]
	async fn test_read_csv_file_incorrect_path() {
		let path = Path::new("non_existent.csv");
		let result = CsvReader::new(path, runtime()).read().await;
		assert!(result.is_err());
	}

	// ───────────────────────── TSV Tests ─────────────────────────

	#[tokio::test]
	async fn test_read_tsv_file_auto_detect() -> Result<()> {
		// TSV file should auto-detect tab separator based on .tsv extension
		let file_path = make_temp_file("test.tsv", "name\tage\tcity\nJohn\t30\tBerlin\nJane\t25\tMunich")?;
		let data = CsvReader::new(file_path.path(), runtime()).read().await?;

		assert_eq!(data.len(), 2);

		let john = &data[0];
		assert_eq!(john.get("name").unwrap(), &GeoValue::from("John"));
		assert_eq!(john.get("age").unwrap(), &GeoValue::from(30));
		assert_eq!(john.get("city").unwrap(), &GeoValue::from("Berlin"));

		let jane = &data[1];
		assert_eq!(jane.get("name").unwrap(), &GeoValue::from("Jane"));
		assert_eq!(jane.get("age").unwrap(), &GeoValue::from(25));
		assert_eq!(jane.get("city").unwrap(), &GeoValue::from("Munich"));

		Ok(())
	}

	#[tokio::test]
	async fn test_read_tsv_with_explicit_separator() -> Result<()> {
		// Even a .csv file can be parsed with tab separator if specified
		let file_path = make_temp_csv("name\tage\nAlice\t42")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator('\t')
			.read()
			.await?;

		assert_eq!(data.len(), 1);
		assert_eq!(data[0].get("name").unwrap(), &GeoValue::from("Alice"));
		assert_eq!(data[0].get("age").unwrap(), &GeoValue::from(42));

		Ok(())
	}

	// ───────────────────────── Semicolon Separator Tests ─────────────────────────

	#[tokio::test]
	async fn test_read_csv_semicolon_separator() -> Result<()> {
		// German CSV files often use semicolon as field separator
		let file_path = make_temp_csv("name;age;city\nHans;35;Hamburg\nGreta;28;Frankfurt")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read()
			.await?;

		assert_eq!(data.len(), 2);

		let hans = &data[0];
		assert_eq!(hans.get("name").unwrap(), &GeoValue::from("Hans"));
		assert_eq!(hans.get("age").unwrap(), &GeoValue::from(35));
		assert_eq!(hans.get("city").unwrap(), &GeoValue::from("Hamburg"));

		let greta = &data[1];
		assert_eq!(greta.get("name").unwrap(), &GeoValue::from("Greta"));
		assert_eq!(greta.get("age").unwrap(), &GeoValue::from(28));
		assert_eq!(greta.get("city").unwrap(), &GeoValue::from("Frankfurt"));

		Ok(())
	}

	// ───────────────────────── Decimal Separator Tests ─────────────────────────

	#[tokio::test]
	async fn test_read_csv_german_decimal_separator() -> Result<()> {
		// German CSV files use comma as decimal separator and semicolon as field separator
		let file_path = make_temp_csv("name;price;quantity\nApfel;1,99;100\nBirne;2,49;50")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.with_decimal_separator(',')
			.read()
			.await?;

		assert_eq!(data.len(), 2);

		let apfel = &data[0];
		assert_eq!(apfel.get("name").unwrap(), &GeoValue::from("Apfel"));
		// Price should be parsed as float with comma converted to dot
		assert_eq!(apfel.get("price").unwrap(), &GeoValue::Double(1.99));
		assert_eq!(apfel.get("quantity").unwrap(), &GeoValue::from(100));

		let birne = &data[1];
		assert_eq!(birne.get("name").unwrap(), &GeoValue::from("Birne"));
		assert_eq!(birne.get("price").unwrap(), &GeoValue::Double(2.49));
		assert_eq!(birne.get("quantity").unwrap(), &GeoValue::from(50));

		Ok(())
	}

	#[tokio::test]
	async fn test_read_csv_german_negative_numbers() -> Result<()> {
		// Test negative numbers with German decimal separator
		let file_path = make_temp_csv("item;change\nStock A;-3,5\nStock B;12,75")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.with_decimal_separator(',')
			.read()
			.await?;

		assert_eq!(data.len(), 2);

		assert_eq!(data[0].get("change").unwrap(), &GeoValue::Double(-3.5));
		assert_eq!(data[1].get("change").unwrap(), &GeoValue::Double(12.75));

		Ok(())
	}

	#[tokio::test]
	async fn test_read_csv_federal_statistical_office_format() -> Result<()> {
		// Simulating format from Federal Statistical Office Germany (Destatis)
		// Uses semicolon field separator and comma decimal separator
		let content = "Bundesland;Einwohner;Fläche_km2\nBayern;13140183;70541,57\nNRW;17925570;34112,31";
		let file_path = make_temp_csv(content)?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.with_decimal_separator(',')
			.read()
			.await?;

		assert_eq!(data.len(), 2);

		let bayern = &data[0];
		assert_eq!(bayern.get("Bundesland").unwrap(), &GeoValue::from("Bayern"));
		assert_eq!(bayern.get("Einwohner").unwrap(), &GeoValue::from(13140183_u64));
		assert_eq!(bayern.get("Fläche_km2").unwrap(), &GeoValue::Double(70541.57));

		let nrw = &data[1];
		assert_eq!(nrw.get("Bundesland").unwrap(), &GeoValue::from("NRW"));
		assert_eq!(nrw.get("Einwohner").unwrap(), &GeoValue::from(17925570_u64));
		assert_eq!(nrw.get("Fläche_km2").unwrap(), &GeoValue::Double(34112.31));

		Ok(())
	}

	// ───────────────────────── Header Tests ─────────────────────────

	#[test]
	fn test_read_header_uses_configured_separator() -> Result<()> {
		let file_path = make_temp_csv("name;age;city\nHans;35;Hamburg")?;
		let header = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.read_header()?;
		assert_eq!(header.columns, vec!["name", "age", "city"]);
		assert_eq!(header.separator, b';');
		Ok(())
	}

	#[test]
	fn test_read_header_auto_detects_tsv_from_extension() -> Result<()> {
		let file_path = make_temp_file("test.tsv", "name\tage\nJohn\t30")?;
		let header = CsvReader::new(file_path.path(), runtime()).read_header()?;
		assert_eq!(header.columns, vec!["name", "age"]);
		assert_eq!(header.separator, b'\t');
		Ok(())
	}

	#[tokio::test]
	async fn test_read_header_matches_the_keys_read_produces() -> Result<()> {
		// The reason this exists: a form filled in from read_header() must not be
		// able to offer a column that the pipeline then cannot find.
		let file_path = make_temp_csv("\"Name, full\";Ort\n\"Doe, Jane\";Berlin")?;
		let reader = CsvReader::new(file_path.path(), runtime()).with_field_separator(';');

		let header = reader.read_header()?;
		let rows = reader.read().await?;

		assert_eq!(header.columns, vec!["Name, full", "Ort"]);
		for column in &header.columns {
			assert!(rows[0].get(column).is_some(), "read() lost column {column:?}");
		}
		Ok(())
	}

	#[test]
	fn test_read_header_missing_file() {
		let result = CsvReader::new(Path::new("non_existent.csv"), runtime()).read_header();
		assert!(result.is_err());
	}

	// ───────────────────────── CsvReader Unit Tests ─────────────────────────

	#[test]
	fn test_csv_reader_auto_detect_csv() {
		let path = Path::new("data.csv");
		let reader = CsvReader::new(path, runtime());
		assert_eq!(reader.field_separator, b',');
		assert!(reader.decimal_separator.is_none());
	}

	#[test]
	fn test_csv_reader_auto_detect_tsv() {
		let path = Path::new("data.tsv");
		let reader = CsvReader::new(path, runtime());
		assert_eq!(reader.field_separator, b'\t');
	}

	#[test]
	fn test_csv_reader_builder() {
		let path = Path::new("data.csv");
		let reader = CsvReader::new(path, runtime())
			.with_field_separator(';')
			.with_decimal_separator(',');
		assert_eq!(reader.field_separator, b';');
		assert_eq!(reader.decimal_separator, Some(','));
	}

	#[test]
	fn test_csv_reader_explicit_overrides_extension() {
		let path = Path::new("data.tsv"); // Would normally be tab-separated
		let reader = CsvReader::new(path, runtime()).with_field_separator(';');
		assert_eq!(reader.field_separator, b';');
	}

	#[test]
	fn test_csv_reader_convert_value_default() {
		let path = Path::new("data.csv");
		let reader = CsvReader::new(path, runtime());
		assert_eq!(reader.convert_value("1.618"), GeoValue::Double(1.618));
		assert_eq!(reader.convert_value("42"), GeoValue::from(42));
		assert_eq!(reader.convert_value("hello"), GeoValue::from("hello"));
	}

	#[test]
	fn test_csv_reader_convert_value_german_decimal() {
		let path = Path::new("data.csv");
		let reader = CsvReader::new(path, runtime()).with_decimal_separator(',');
		assert_eq!(reader.convert_value("1,618"), GeoValue::Double(1.618));
		assert_eq!(reader.convert_value("-2,5"), GeoValue::Double(-2.5));
		assert_eq!(reader.convert_value("42"), GeoValue::from(42)); // Integers unaffected
		assert_eq!(reader.convert_value("hello"), GeoValue::from("hello")); // Strings unaffected
	}

	/// The reproduction from #340: a text cell holding the separator used to
	/// come back with every `,` turned into `.`, and `1.234,56` became the text
	/// `1.234.56` instead of a number.
	#[tokio::test]
	async fn decimal_separator_keeps_text_and_reads_thousands() -> Result<()> {
		let file_path = make_temp_csv("id;name;value;total\n1;Berlin, Mitte;1,5;1.234,56")?;
		let data = CsvReader::new(file_path.path(), runtime())
			.with_field_separator(';')
			.with_decimal_separator(',')
			.read()
			.await?;

		assert_eq!(data[0].get("name"), Some(&GeoValue::from("Berlin, Mitte")));
		assert_eq!(data[0].get("value"), Some(&GeoValue::Double(1.5)));
		assert_eq!(data[0].get("total"), Some(&GeoValue::Double(1234.56)));
		Ok(())
	}

	#[test]
	fn convert_value_with_decimal_comma_keeps_cells_that_are_not_numbers() {
		let reader = CsvReader::new(Path::new("data.csv"), runtime()).with_decimal_separator(',');
		for text in ["Berlin, Mitte", "a,b", "1,2,3", "1.234.56", ",", "1,", "true,", "01,5"] {
			assert_eq!(reader.convert_value(text), GeoValue::from(text), "{text:?}");
		}
		assert_eq!(reader.convert_value("true"), GeoValue::Bool(true));
		assert_eq!(reader.convert_value(""), GeoValue::from(""));
	}

	#[test]
	fn convert_value_with_decimal_comma_reads_thousands_dots() {
		let reader = CsvReader::new(Path::new("data.csv"), runtime()).with_decimal_separator(',');
		assert_eq!(reader.convert_value("1.234,56"), GeoValue::Double(1234.56));
		assert_eq!(reader.convert_value("-1.234.567,8"), GeoValue::Double(-1_234_567.8));
		assert_eq!(reader.convert_value("1.234"), GeoValue::from(1234));
		assert_eq!(reader.convert_value("-12.345"), GeoValue::from(-12345));
		// Not grouped in threes, so the `.` is read as a decimal point, as before.
		assert_eq!(reader.convert_value("1.5"), GeoValue::Double(1.5));
		assert_eq!(reader.convert_value("0.123"), GeoValue::Double(0.123));
	}

	#[test]
	fn strip_thousands_dots_accepts_only_groups_of_three() {
		assert_eq!(strip_thousands_dots("1.234,56", ','), Some("1234,56".into()));
		assert_eq!(strip_thousands_dots("-999.000", ','), Some("-999000".into()));
		assert_eq!(strip_thousands_dots("12.345.678", ','), Some("12345678".into()));
		for value in [
			"1234", "1,5", "1.5", "1.2345", "1234.567", "0.123", ".123", "1..234", "1.234,", "1.234,5a", "a.234",
		] {
			assert_eq!(strip_thousands_dots(value, ','), None, "{value:?}");
		}
	}

	#[test]
	fn test_csv_reader_decimal_dot_is_normalized() {
		let path = Path::new("data.csv");
		// Setting decimal separator to '.' should result in None (default behavior)
		let reader = CsvReader::new(path, runtime()).with_decimal_separator('.');
		assert!(reader.decimal_separator.is_none());
	}
}
