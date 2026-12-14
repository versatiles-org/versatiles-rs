//! This module provides functions for reading GeoJSON and newline-delimited GeoJSON (NDJSON/NDGeoJSON) data into internal geometry types.
//! It supports full-file parsing, line-by-line iteration, and asynchronous streaming via `futures`.
//! It integrates with the crate’s custom `ByteIterator` and the `#[context]` macro for detailed error handling.

use std::{
	io::{BufRead, Cursor, Read},
	sync::Arc,
};

use anyhow::{Error, Result, anyhow};
use futures::{Stream, StreamExt, future::ready, stream};
use versatiles_core::byte_iterator::ByteIterator;
use versatiles_derive::context;

use super::{
	parse::{Unlocated, parse_feature},
	parse_geojson,
};
use crate::geo::{GeoCollection, GeoFeature};

/// Reads an entire GeoJSON document from any `Read` source and parses it into a [`GeoCollection`].
///
/// This function loads the full input into memory and uses [`parse_geojson`] for parsing.
/// Returns an error if the input cannot be read or parsed.
#[context("reading full GeoJSON document")]
pub fn read_geojson(mut reader: impl Read) -> Result<GeoCollection> {
	let mut buffer = String::new();
	reader.read_to_string(&mut buffer)?;
	parse_geojson(&buffer)
}

/// Internal helper that processes a single NDGeoJSON line.
///
/// Skips empty lines and features without a location, parses valid GeoJSON features, and wraps
/// errors with line number context.
#[context("processing GeoJSON line {}", index + 1)]
fn process_line(line: std::io::Result<String>, index: usize, unlocated: &Unlocated) -> Result<Option<GeoFeature>> {
	match line {
		Ok(line) if line.trim().is_empty() => Ok(None), // Skip empty or whitespace-only lines
		Ok(line) => parse_feature(&mut ByteIterator::from_reader(Cursor::new(line), true))
			.map(|feature| unlocated.count(feature))
			.map_err(|e| anyhow!("line {}: {}", index + 1, e)),
		Err(e) => Err(anyhow!("line {}: {}", index + 1, e)),
	}
}

/// Returns an iterator over [`GeoFeature`] values parsed from newline-delimited GeoJSON (NDGeoJSON).
///
/// Each line of input is expected to be a valid GeoJSON feature.
/// Empty lines are ignored, and parsing errors include the offending line number.
/// Features whose `geometry` is `null` are skipped with a warning.
pub fn read_ndgeojson_iter(reader: impl BufRead) -> impl Iterator<Item = Result<GeoFeature>> {
	let unlocated = Unlocated::default();
	reader
		.lines()
		.enumerate()
		.filter_map(move |(index, line)| process_line(line, index, &unlocated).transpose())
}

/// Returns an iterator over [`GeoFeature`] values parsed from a GeoJSON Text
/// Sequence (RFC 8142): records are separated by the record-separator byte
/// `U+001E` and each record holds one JSON-encoded feature. Unlike NDJSON the
/// JSON inside a record may span multiple physical lines, so we split on the
/// RS byte rather than on newlines.
///
/// Features whose `geometry` is `null` are skipped with a warning.
pub fn read_geojson_seq_iter(mut reader: impl BufRead) -> impl Iterator<Item = Result<GeoFeature>> {
	// Skip everything before the first RS so leading garbage / a stray BOM
	// doesn't confuse the first record.
	let mut prelude = Vec::new();
	let _ = reader.read_until(0x1E, &mut prelude);

	let mut index = 0_usize;
	let unlocated = Unlocated::default();
	std::iter::from_fn(move || {
		loop {
			let mut buf = Vec::new();
			match reader.read_until(0x1E, &mut buf) {
				Ok(0) => return None,
				Ok(_) => {
					index += 1;
					// Drop the trailing RS (if any) — it belongs to the next record.
					if buf.last() == Some(&0x1E) {
						buf.pop();
					}
					let text = match std::str::from_utf8(&buf) {
						Ok(s) => s,
						Err(e) => return Some(Err(anyhow!("record {index}: invalid UTF-8: {e}"))),
					};
					// RFC 8142 allows blank records (e.g. trailing whitespace); skip.
					if text.trim().is_empty() {
						continue;
					}
					match parse_feature(&mut ByteIterator::from_reader(Cursor::new(text.to_string()), true)) {
						Ok(feature) => {
							if let Some(feature) = unlocated.count(feature) {
								return Some(Ok(feature));
							}
						}
						Err(e) => return Some(Err(anyhow!("record {index}: parsing GeoJSON Feature: {e}"))),
					}
				}
				Err(e) => return Some(Err(anyhow!("record {}: {e}", index + 1))),
			}
		}
	})
}

/// Returns an iterator over [`GeoFeature`] values from either NDGeoJSON or
/// RFC 8142 GeoJSON Text Sequences. Format is auto-detected from the first
/// non-whitespace byte: a leading `U+001E` selects the sequence parser,
/// anything else selects the line-based parser.
pub fn read_line_delimited_geojson_iter(
	mut reader: impl BufRead + Send + 'static,
) -> Result<Box<dyn Iterator<Item = Result<GeoFeature>> + Send>> {
	let buf = reader.fill_buf()?;
	let leads_with_rs = buf
		.iter()
		.find(|&&b| !b.is_ascii_whitespace())
		.is_some_and(|&b| b == 0x1E);
	if leads_with_rs {
		Ok(Box::new(read_geojson_seq_iter(reader)))
	} else {
		Ok(Box::new(read_ndgeojson_iter(reader)))
	}
}

/// Returns an asynchronous stream of [`GeoFeature`] values parsed from NDGeoJSON input.
///
/// Uses `tokio::spawn` to parallelize parsing across CPU cores.
/// Each item in the stream is a [`Result<GeoFeature>`], and errors contain contextual information.
/// Features whose `geometry` is `null` are skipped with a warning.
pub fn read_ndgeojson_stream(reader: impl BufRead) -> impl Stream<Item = Result<GeoFeature>> {
	let unlocated = Arc::new(Unlocated::default());
	stream::iter(reader.lines().enumerate())
		.map(move |(index, line)| {
			let unlocated = Arc::clone(&unlocated);
			tokio::spawn(async move { process_line(line, index, &unlocated).transpose() })
		})
		.buffered(num_cpus::get())
		.filter_map(|f| {
			ready(match f {
				Ok(value) => value,
				Err(e) => Some(Err(Error::from(e))),
			})
		})
}

#[cfg(test)]
mod tests {
	use std::io::{BufReader, Cursor};

	use futures::StreamExt;

	use super::*;
	use crate::ext::type_name;

	#[test]
	fn test_read_geojson_basic() -> Result<()> {
		let json = r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}]}"#;
		let collection = read_geojson(Cursor::new(json))?;
		assert_eq!(collection.features.len(), 1);
		assert_eq!(type_name(&collection.features[0].geometry), "Point");
		Ok(())
	}

	#[test]
	fn test_read_ndgeojson_iter_with_empty_lines() {
		let json = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[1,1]},"properties":{}}"#;
		let input = format!("{json}\n\n{json}");
		let iter = read_ndgeojson_iter(BufReader::new(Cursor::new(input)));
		let results: Vec<_> = iter.collect();
		assert_eq!(results.len(), 2);
		for res in results {
			let feature = res.unwrap();
			assert_eq!(type_name(&feature.geometry), "Point");
		}
	}

	/// A feature without a location is skipped, and what follows it is read.
	#[tokio::test]
	async fn features_without_a_location_are_skipped_by_every_reader() -> Result<()> {
		let null = r#"{"type":"Feature","geometry":null,"properties":{}}"#;
		let point = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[1,1]},"properties":null}"#;

		let lines = format!("{null}\n{point}\n{null}\n{point}\n");
		let reader = || BufReader::new(Cursor::new(lines.clone()));
		assert_eq!(read_ndgeojson_iter(reader()).collect::<Result<Vec<_>>>()?.len(), 2);
		let streamed: Vec<_> = read_ndgeojson_stream(reader()).collect().await;
		assert_eq!(streamed.into_iter().collect::<Result<Vec<_>>>()?.len(), 2);

		let records = format!("\u{1E}{null}\n\u{1E}{point}\n\u{1E}{null}\n\u{1E}{point}\n\u{1E}{null}\n");
		let features = read_geojson_seq_iter(BufReader::new(Cursor::new(records))).collect::<Result<Vec<_>>>()?;
		assert_eq!(features.len(), 2);
		Ok(())
	}

	#[test]
	fn read_geojson_seq_iter_with_multiline_records() {
		// RFC 8142: records start with U+001E and the JSON inside a record
		// may span multiple physical lines.
		let single = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}"#;
		let multi = "{\n  \"type\": \"Feature\",\n  \"geometry\": { \"type\": \"Point\", \"coordinates\": [1, 1] },\n  \"properties\": {}\n}";
		let input = format!("\u{1E}{single}\n\u{1E}{multi}\n");
		let iter = read_geojson_seq_iter(BufReader::new(Cursor::new(input)));
		let results: Vec<_> = iter.collect();
		assert_eq!(results.len(), 2);
		for res in results {
			let feature = res.unwrap();
			assert_eq!(type_name(&feature.geometry), "Point");
		}
	}

	#[test]
	fn read_line_delimited_dispatch_picks_format_from_leading_byte() {
		let nd = "{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{}}\n";
		let seq = format!(
			"\u{1E}{}",
			"{\"type\":\"Feature\",\"geometry\":{\"type\":\"Point\",\"coordinates\":[0,0]},\"properties\":{}}\n"
		);
		let iter = read_line_delimited_geojson_iter(BufReader::new(Cursor::new(nd))).unwrap();
		assert_eq!(iter.count(), 1);
		let iter = read_line_delimited_geojson_iter(BufReader::new(Cursor::new(seq))).unwrap();
		assert_eq!(iter.count(), 1);
	}

	#[test]
	fn read_geojson_seq_iter_reports_invalid_utf8() {
		// One valid record followed by a record carrying an invalid UTF-8 byte.
		// The first must succeed, the second must surface a UTF-8 error tagged
		// with a record index.
		let valid = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}"#;
		let mut bytes: Vec<u8> = Vec::new();
		bytes.push(0x1E);
		bytes.extend_from_slice(valid.as_bytes());
		bytes.push(0x1E);
		bytes.push(0xFF); // lone continuation byte → not valid UTF-8
		let mut iter = read_geojson_seq_iter(BufReader::new(Cursor::new(bytes)));
		assert!(iter.next().unwrap().is_ok());
		let err = iter.next().unwrap().unwrap_err();
		let msg = format!("{err:#}");
		assert!(msg.contains("invalid UTF-8"), "{msg}");
		assert!(msg.contains("record"), "{msg}");
		assert!(iter.next().is_none());
	}

	#[test]
	fn read_geojson_seq_iter_skips_blank_records() {
		// Trailing RS / extra whitespace creates blank records — they must not
		// produce a parse error.
		let f = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}"#;
		let input = format!("\u{1E}{f}\n\u{1E}\n\u{1E}   \n\u{1E}{f}\n");
		let iter = read_geojson_seq_iter(BufReader::new(Cursor::new(input)));
		let results: Vec<_> = iter.collect();
		assert_eq!(results.len(), 2);
		assert!(results.iter().all(Result::is_ok));
	}

	#[test]
	fn read_line_delimited_dispatch_skips_leading_whitespace() {
		// Whitespace before the first RS must still dispatch to the sequence
		// parser — auto-detection ignores leading whitespace.
		let f = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}"#;
		let input = format!("   \n\u{1E}{f}\n");
		let iter = read_line_delimited_geojson_iter(BufReader::new(Cursor::new(input))).unwrap();
		assert_eq!(iter.count(), 1);
	}

	#[test]
	fn read_ndgeojson_iter_reports_line_number_on_parse_error() {
		// Second line is malformed JSON; the error message must point at line 2.
		let good = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}"#;
		let input = format!("{good}\nnot json\n{good}");
		let mut iter = read_ndgeojson_iter(BufReader::new(Cursor::new(input)));
		assert!(iter.next().unwrap().is_ok());
		let err = iter.next().unwrap().unwrap_err();
		let msg = format!("{err:#}");
		assert!(msg.contains("line 2"), "{msg}");
		// Subsequent good lines still parse — one bad line doesn't poison the iterator.
		assert!(iter.next().unwrap().is_ok());
	}

	#[tokio::test]
	async fn test_read_ndgeojson_stream() {
		let json = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[2,2]},"properties":{}}"#;
		let input = format!("{json}\n{json}");
		let mut stream = read_ndgeojson_stream(BufReader::new(Cursor::new(input)));
		let mut count = 0;
		while let Some(res) = stream.next().await {
			let feature = res.unwrap();
			assert_eq!(type_name(&feature.geometry), "Point");
			count += 1;
		}
		assert_eq!(count, 2);
	}
}
