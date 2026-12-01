//! CSV utilities.
//!
//! Reads delimited text with the `csv` crate, the parser `from_csv` uses too, so
//! a header read here names exactly the columns that operation finds. It handles
//! RFC 4180 quoting (`""` for a literal quote), `\n`, `\r\n` and lone `\r` line
//! endings, blank lines, and a leading UTF-8 byte order mark, which Excel writes.

use std::{io::BufRead, path::Path};

use anyhow::{Context, Result, anyhow};
use versatiles_derive::context;

/// Converts a position from the `csv` crate, which counts in `u64`.
fn to_usize(value: u64) -> usize {
	usize::try_from(value).unwrap_or(usize::MAX)
}

/// Describes a parse error by its row, since the `csv` crate's own messages
/// give a line number that is wrong after a blank line and in every file with
/// `\r\n` line endings.
fn describe_error(error: ::csv::Error, row: usize) -> anyhow::Error {
	match error.kind() {
		::csv::ErrorKind::UnequalLengths { expected_len, len, .. } => {
			anyhow!("row {row} has {len} fields, but the first row has {expected_len}")
		}
		::csv::ErrorKind::Utf8 { err, .. } => anyhow!(
			"row {row}, field {}: the text is not UTF-8; save the file as UTF-8",
			err.field() + 1
		),
		_ => anyhow!(error).context(format!("reading row {row}")),
	}
}

/// High‑level CSV iterator enforcing a constant column count.
///
/// Yields `(fields, row, byte_pos)`: `row` counts records from 1 for the
/// header, which is the row number a spreadsheet shows, and `byte_pos` is the
/// reader position *after* the record, short by the `\n` of a `\r\n` line
/// ending. All records must have as many fields as the first one.
///
/// The iterator ends after a failed read, since the input cannot be trusted to
/// continue after one. After any other error it goes on with the next record.
///
/// # Arguments
/// * `reader` — Any `BufRead` source.
/// * `separator` — Field separator byte (e.g., `b','`, `b'|'`).
///
/// # Errors
/// Yields an error if a record has a different number of fields, if a field is
/// not UTF‑8, or if reading fails. The message names the row.
///
/// # Example
/// ```
/// use std::io::Cursor;
/// use versatiles_core::utils::read_csv_iter;
/// # use anyhow::Result;
/// # fn main() -> Result<()> {
/// let input = "name,age\n\"Doe, Jane\",29\nJohn,30";
/// let mut it = read_csv_iter(Cursor::new(input), b',')?;
/// let (hdr, ln, _) = it.next().unwrap().unwrap();
/// assert_eq!(hdr, vec!["name","age"]);
/// assert_eq!(ln, 1);
/// # Ok(()) }
/// ```
pub fn read_csv_iter<'a>(
	reader: impl BufRead + Send + 'a,
	separator: u8,
) -> Result<impl Iterator<Item = Result<(Vec<String>, usize, usize)>> + 'a> {
	let mut reader = ::csv::ReaderBuilder::new()
		.delimiter(separator)
		.has_headers(false)
		.from_reader(reader);
	let mut record = ::csv::StringRecord::new();
	let mut row = 0usize;
	let mut done = false;

	Ok(std::iter::from_fn(move || {
		if done {
			return None;
		}
		match reader.read_record(&mut record) {
			Ok(true) => {
				row += 1;
				let byte_pos = to_usize(reader.position().byte());
				Some(Ok((record.iter().map(str::to_string).collect(), row, byte_pos)))
			}
			Ok(false) => {
				done = true;
				None
			}
			// A failed read is not the end of the file (#296). It is reported, and
			// nothing after it is: reading again would fail again, or worse, go on
			// from a point the reader never got to.
			Err(error) if error.is_io_error() => {
				done = true;
				Some(Err(
					anyhow!(error).context(format!("reading the input failed after row {row}")),
				))
			}
			// The record was read, it just is not valid, so it takes up a row.
			Err(error) => {
				row += 1;
				Some(Err(describe_error(error, row)))
			}
		}
	}))
}

/// Candidate separators tried when sniffing, in preference order.
///
/// Ties are broken by this order, so the most common separator wins when two
/// candidates split the header into the same number of fields.
pub const CSV_SEPARATOR_CANDIDATES: [u8; 4] = *b",;\t|";

/// A CSV file's first row, and the separator it was read with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvHeader {
	/// Column names, in file order.
	pub columns: Vec<String>,
	/// The separator the columns were split on — either the one supplied by the
	/// caller, or the one detected.
	pub separator: u8,
}

/// Reads a CSV/TSV file's header row, without parsing the body.
///
/// Uses the same parser as [`read_csv_iter`], so the columns reported here are
/// exactly the columns a subsequent read will produce — quoting, embedded
/// separators and embedded newlines included. Only the first record is parsed.
///
/// # Arguments
/// * `path` — Path to the CSV/TSV file.
/// * `separator` — The field separator, or `None` to detect it.
///
/// # Detection
/// When `separator` is `None`, each candidate in [`CSV_SEPARATOR_CANDIDATES`] is
/// tried and the one splitting the header into the most fields wins; ties go to
/// the earlier candidate. A candidate that leaves a `"` in a column name has
/// misread a quoted field, so any candidate that does not is preferred over it.
/// A file no candidate splits is a single-column file, and is reported with the
/// first candidate as its separator.
///
/// # Errors
/// Returns an error if the file cannot be opened, if it has no header row, or —
/// when `separator` was given explicitly — if the header cannot be parsed with it.
///
/// # Example
/// ```no_run
/// use std::path::Path;
/// use versatiles_core::utils::read_csv_header;
/// # use anyhow::Result;
/// # fn main() -> Result<()> {
/// let header = read_csv_header(Path::new("cities.csv"), None)?;
/// println!("{:?} separated by {:?}", header.columns, header.separator as char);
/// # Ok(()) }
/// ```
#[context("Reading the CSV header of {path:?}")]
pub fn read_csv_header(path: &Path, separator: Option<u8>) -> Result<CsvHeader> {
	if let Some(separator) = separator {
		return Ok(CsvHeader {
			columns: read_first_record(path, separator)?,
			separator,
		});
	}

	// The parser accepts text after a closing quote as part of the field, so a
	// wrong candidate does not fail on quoted fields. `"a,b";"c,d"` read with `,`
	// is two fields, `a,b;"c` and `d"`: as many as `;` gives. The quote left in a
	// name gives the misreading away, which is what the first part of the score
	// is for.
	let mut best: Option<((bool, usize), CsvHeader)> = None;
	for separator in CSV_SEPARATOR_CANDIDATES {
		let Ok(columns) = read_first_record(path, separator) else {
			continue;
		};
		let score = (!columns.iter().any(|column| column.contains('"')), columns.len());
		if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
			best = Some((score, CsvHeader { columns, separator }));
		}
	}

	best
		.map(|(_, header)| header)
		.ok_or_else(|| anyhow!("could not read a header row with any known separator"))
}

/// Reads just the first record of `path` using `separator`.
fn read_first_record(path: &Path, separator: u8) -> Result<Vec<String>> {
	let file = std::fs::File::open(path).with_context(|| format!("failed to open {path:?}"))?;
	// `read_csv_iter` is lazy, so taking one item parses only the first record —
	// which may span several physical lines if a field is quoted.
	read_csv_iter(std::io::BufReader::new(file), separator)?
		.next()
		.ok_or_else(|| anyhow!("file has no header row"))?
		.map(|(fields, _line, _byte)| fields)
}

#[cfg(test)]
mod tests {
	use std::io::{Cursor, Read};

	use super::*;

	/// A source whose every read fails.
	struct Broken;
	impl Read for Broken {
		fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
			Err(std::io::Error::other("disk on fire"))
		}
	}

	fn records_before_a_failed_read(text: &'static str) -> Vec<Result<Vec<String>>> {
		let reader = std::io::BufReader::new(Cursor::new(text).chain(Broken));
		read_csv_iter(reader, b',')
			.unwrap()
			.map(|r| r.map(|(fields, _, _)| fields))
			.collect()
	}

	/// All records, unwrapped.
	fn rows(input: &[u8], separator: u8) -> Vec<Vec<String>> {
		read_csv_iter(Cursor::new(input.to_vec()), separator)
			.unwrap()
			.map(|r| r.unwrap().0)
			.collect()
	}

	/// The reader used to treat a failed read as the end of the file, and the
	/// records before it as all there are (#296).
	#[test]
	fn a_failed_read_is_an_error_not_the_end_of_the_file() {
		// Cut mid-record: `3,4` may be the start of `3,45`, so it is not returned.
		// `collect` returning at all shows the iterator ends after the error.
		let records = records_before_a_failed_read("a,b\n1,2\n3,4");
		assert_eq!(records.len(), 3, "{records:?}");
		assert_eq!(records[0].as_ref().unwrap(), &["a", "b"]);
		assert_eq!(records[1].as_ref().unwrap(), &["1", "2"]);
		let error = format!("{:#}", records[2].as_ref().unwrap_err());
		assert!(error.contains("reading the input failed"), "{error}");
		assert!(error.contains("disk on fire"), "{error}");

		// Cut at a record boundary: the records are complete, the file is not.
		let records = records_before_a_failed_read("a,b\n1,2\n");
		assert_eq!(records.len(), 3, "{records:?}");
		assert!(records[2].is_err());
	}

	#[test]
	fn basic() {
		assert_eq!(
			rows(b"name,age\nJohn Doe,30\r\nJane Doe,29", b','),
			vec![vec!["name", "age"], vec!["John Doe", "30"], vec!["Jane Doe", "29"]]
		);
	}

	/// The line ending Excel writes on Windows, which is most of the CSV anyone
	/// will feed this. `basic` above mixes `\n` and `\r\n`; these are the cases
	/// it does not reach.
	#[test]
	fn crlf_line_endings() {
		// Every line, including the last.
		assert_eq!(
			rows(b"name,age\r\nJohn,30\r\nJane,29\r\n", b','),
			vec![vec!["name", "age"], vec!["John", "30"], vec!["Jane", "29"]]
		);

		// No terminator on the final record.
		assert_eq!(
			rows(b"name,age\r\nJohn,30", b','),
			vec![vec!["name", "age"], vec!["John", "30"]]
		);

		// A blank CRLF line is skipped, like a blank LF one.
		assert_eq!(
			rows(b"name,age\r\n\r\nJohn,30\r\n", b','),
			vec![vec!["name", "age"], vec!["John", "30"]]
		);

		// Inside a quoted field the CRLF is data, not a terminator, and is kept
		// verbatim — RFC 4180 allows it and normalising would corrupt the value.
		assert_eq!(
			rows(b"name,age\r\n\"John\r\nDoe\",30\r\n", b','),
			vec![vec!["name", "age"], vec!["John\r\nDoe", "30"]]
		);
	}

	/// The classic Mac line ending. The hand-written parser this replaced dropped
	/// a lone `\r` and then failed with a message about quoted fields.
	#[test]
	fn lone_carriage_returns_are_line_endings() {
		assert_eq!(rows(b"a,b\r1,2\r", b','), vec![vec!["a", "b"], vec!["1", "2"]]);
	}

	/// Excel's "CSV UTF-8" starts the file with a byte order mark. Left in, it
	/// becomes part of the first column's name, and a join on that column finds
	/// no key.
	#[test]
	fn a_byte_order_mark_is_not_part_of_the_first_column() {
		assert_eq!(
			rows(b"\xef\xbb\xbfid;name\n1;a\n", b';'),
			vec![vec!["id", "name"], vec!["1", "a"]]
		);
	}

	#[test]
	fn quoted_fields() {
		assert_eq!(
			rows(b"name,age\n\"John, A. Doe\",30\r\n\"Jane Doe\",29", b','),
			vec![vec!["name", "age"], vec!["John, A. Doe", "30"], vec!["Jane Doe", "29"]]
		);
		assert_eq!(
			rows(b"name,age\n\"John \"\"The Man\"\" Doe\",30\n\"na\nme\",29", b','),
			vec![
				vec!["name", "age"],
				vec!["John \"The Man\" Doe", "30"],
				vec!["na\nme", "29"]
			]
		);
	}

	#[test]
	fn empty_lines_are_skipped() {
		assert_eq!(
			rows(b"name,age\n\nJohn Doe,30\n\nJane Doe,29\n\n", b','),
			vec![vec!["name", "age"], vec!["John Doe", "30"], vec!["Jane Doe", "29"]]
		);
	}

	#[test]
	fn empty_fields() {
		assert_eq!(
			rows(b"a,b,c\n,,\n1,,3\n", b','),
			vec![vec!["a", "b", "c"], vec!["", "", ""], vec!["1", "", "3"]]
		);
	}

	#[test]
	fn different_separator() {
		assert_eq!(
			rows(b"name|age\nJohn Doe|30\nJane Doe|29", b'|'),
			vec![vec!["name", "age"], vec!["John Doe", "30"], vec!["Jane Doe", "29"]]
		);
	}

	#[test]
	fn empty_input() {
		assert_eq!(rows(b"", b','), Vec::<Vec<String>>::new());
	}

	/// `row` counts records, as a spreadsheet does: a quoted newline stays in its
	/// row and a blank line is no row. `byte_pos` is where the record ends.
	#[test]
	fn rows_and_byte_positions() {
		fn positions(input: &str) -> Vec<(usize, usize)> {
			read_csv_iter(Cursor::new(input.to_string()), b',')
				.unwrap()
				.map(|r| {
					let (_, row, byte) = r.unwrap();
					(row, byte)
				})
				.collect()
		}
		assert_eq!(
			positions("name,age\n\"multi\nline\",1\n\nJohn,30\n"),
			vec![(1, 9), (2, 24), (3, 33)]
		);
		// The `csv` crate's own line counter puts all of these on line 1. The
		// position is one byte short, between `\r` and `\n`.
		assert_eq!(
			positions("name,age\r\nJane,29\r\n\r\nJohn,30\r\n"),
			vec![(1, 9), (2, 18), (3, 29)]
		);
	}

	#[test]
	fn a_different_number_of_fields_names_the_row() {
		let mut iter = read_csv_iter(Cursor::new("a,b\r\nc,d\r\ne,f,g\r\nh,i\r\n"), b',').unwrap();
		assert!(iter.next().unwrap().is_ok());
		assert!(iter.next().unwrap().is_ok());
		let message = iter.next().unwrap().unwrap_err().to_string();
		assert_eq!(message, "row 3 has 3 fields, but the first row has 2");
		// The record after it is read as usual.
		assert_eq!(iter.next().unwrap().unwrap().0, vec!["h", "i"]);
		assert!(iter.next().is_none());
	}

	#[test]
	fn invalid_utf8_names_the_row_and_reading_goes_on() {
		let mut iter = read_csv_iter(Cursor::new(&b"id,name\n1,M\xfcnchen\n2,Berlin\n"[..]), b',').unwrap();
		assert!(iter.next().unwrap().is_ok());
		let message = iter.next().unwrap().unwrap_err().to_string();
		assert_eq!(message, "row 2, field 2: the text is not UTF-8; save the file as UTF-8");
		let (fields, row, _) = iter.next().unwrap().unwrap();
		assert_eq!((fields, row), (vec!["2".to_string(), "Berlin".to_string()], 3));
	}

	/// Text after a closing quote is kept as part of the field, as the `csv`
	/// crate does. So a separator that does not match the file is not an error:
	/// a `;`-separated German export read with `,` comes out as one column, and
	/// `CsvReader` in `versatiles_pipeline` turns that into a hint.
	#[test]
	fn a_wrong_separator_after_a_quoted_field_joins_the_fields() {
		assert_eq!(rows(b"\"a\",b\n", b';'), vec![vec!["a,b"]]);
		assert_eq!(rows(b"\"Name\";\"Ort\"\n", b','), vec![vec!["Name;\"Ort\""]]);
	}

	fn write_temp(name: &str, content: &[u8]) -> assert_fs::NamedTempFile {
		let file = assert_fs::NamedTempFile::new(name).unwrap();
		std::fs::write(&file, content).unwrap();
		file
	}

	#[test]
	fn test_read_csv_header_explicit_separator() {
		let file = write_temp("h.csv", b"name;age\nHans;35\n");
		let header = read_csv_header(file.path(), Some(b';')).unwrap();
		assert_eq!(header.columns, vec!["name", "age"]);
		assert_eq!(header.separator, b';');
	}

	#[test]
	fn test_read_csv_header_detects_semicolon() {
		let file = write_temp("h.csv", b"name;age;city\nHans;35;Hamburg\n");
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.columns, vec!["name", "age", "city"]);
		assert_eq!(header.separator, b';');
	}

	#[test]
	fn test_read_csv_header_detects_comma_tab_and_pipe() {
		for (content, sep) in [
			(&b"a,b,c\n1,2,3\n"[..], b','),
			(&b"a\tb\tc\n1\t2\t3\n"[..], b'\t'),
			(&b"a|b|c\n1|2|3\n"[..], b'|'),
		] {
			let file = write_temp("h.csv", content);
			let header = read_csv_header(file.path(), None).unwrap();
			assert_eq!(header.columns, vec!["a", "b", "c"], "content {content:?}");
			assert_eq!(header.separator, sep, "content {content:?}");
		}
	}

	#[test]
	fn test_read_csv_header_detects_separator_past_quoted_fields() {
		let file = write_temp("h.csv", b"\"Name, full\";\"Ort\"\n\"Doe, Jane\";Berlin\n");
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.columns, vec!["Name, full", "Ort"]);
		assert_eq!(header.separator, b';');
	}

	/// `,` splits this header into as many fields as `;` does, and wins ties, but
	/// leaves quotes in the names. The old parser failed on it instead.
	#[test]
	fn test_read_csv_header_prefers_a_separator_that_leaves_no_quotes() {
		let file = write_temp("h.csv", b"\"a,b\";\"c,d\"\n1;2\n");
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.columns, vec!["a,b", "c,d"]);
		assert_eq!(header.separator, b';');
	}

	#[test]
	fn test_read_csv_header_skips_a_byte_order_mark() {
		let file = write_temp("h.csv", b"\xef\xbb\xbflon;lat\n13.4;52.5\n");
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.columns, vec!["lon", "lat"]);
		assert_eq!(header.separator, b';');
	}

	#[test]
	fn test_read_csv_header_single_column_file() {
		let file = write_temp("h.csv", b"name\nHans\n");
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.columns, vec!["name"]);
		assert_eq!(header.separator, b',');
	}

	#[test]
	fn test_read_csv_header_does_not_read_the_body() {
		// A body that cannot be parsed at all must not affect the header, which
		// is what "parses only the first record" has to mean in practice.
		let file = write_temp("h.csv", b"a,b\nbroken,row,with,too,many,fields\n");
		let header = read_csv_header(file.path(), Some(b',')).unwrap();
		assert_eq!(header.columns, vec!["a", "b"]);
	}

	#[test]
	fn test_read_csv_header_missing_file_and_empty_file() {
		assert!(read_csv_header(Path::new("does_not_exist.csv"), Some(b',')).is_err());

		let file = write_temp("empty.csv", b"");
		assert!(read_csv_header(file.path(), Some(b',')).is_err());
		assert!(read_csv_header(file.path(), None).is_err());
	}

	#[test]
	fn test_read_csv_header_matches_read_csv_iter() {
		// The point of the function: the columns it reports are exactly the
		// columns a subsequent full read produces.
		let content = b"\"a;a\";b;\"c\nc\"\n1;2;3\n";
		let file = write_temp("h.csv", content);
		let header = read_csv_header(file.path(), None).unwrap();
		assert_eq!(header.separator, b';');
		assert_eq!(header.columns, rows(content, header.separator)[0]);
	}
}
