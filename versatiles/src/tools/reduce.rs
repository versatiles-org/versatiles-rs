//! `versatiles reduce` — strip a tileset down to what one or several styles draw.
//!
//! Takes MapLibre styles, renders the VPL pipeline that reduces a tileset to them, and either prints
//! that pipeline or runs it.
//!
//! The work itself belongs to the `vector_reduce_to_style` operation, not here: reading the style
//! and choosing the filters is something a VPL document should be able to do without a subcommand,
//! and having one implementation means the CLI and a hand-written pipeline cannot disagree. What
//! this adds is the convenience of naming an input and an output.
//!
//! `--print` composes with what already exists, since inline VPL is a first-class input:
//!
//! ```text
//! versatiles reduce --print -s style.json in.versatiles | versatiles convert "[,vpl]-" out.versatiles
//! versatiles reduce --print -s style.json in.versatiles | versatiles convert --dry-run "[,vpl]-" x
//! ```

use std::path::PathBuf;

use anyhow::{Result, bail};
use versatiles_container::{TileSource, TilesConverterParameters, TilesRuntime, convert_tiles_container_to_str};
use versatiles_core::io::location_for_display;
use versatiles_derive::context;
use versatiles_pipeline::{PipelineReader, VPLNode, VPLPipeline};

#[derive(clap::Args, Debug)]
#[command(arg_required_else_help = true, disable_version_flag = true)]
pub struct Subcommand {
	/// Input tile container (path, URL, or data source expression).
	/// Run `versatiles help source` for syntax details.
	#[arg(verbatim_doc_comment)]
	input_file: String,

	/// Output tile container path or SFTP URL. Required unless --print is given.
	/// Supported formats: *.versatiles, *.tar, *.pmtiles, *.mbtiles or a directory.
	#[arg(verbatim_doc_comment)]
	output_file: Option<String>,

	/// MapLibre style JSON file the tileset should be reduced to.
	/// Can be repeated, to keep everything that at least one of the styles draws.
	#[arg(long, short = 's', value_name = "file", required = true, verbatim_doc_comment)]
	style: Vec<PathBuf>,

	/// ID of the style's source that the input tileset is, e.g. "versatiles-shortbread".
	/// Required when a style draws more than one vector tileset. Can be repeated.
	#[arg(long, value_name = "id", verbatim_doc_comment)]
	source: Vec<String>,

	/// print the rendered VPL pipeline and exit, without reading or writing any tiles
	#[arg(long, verbatim_doc_comment)]
	print: bool,
}

#[tokio::main]
pub async fn run(arguments: &Subcommand, runtime: &TilesRuntime) -> Result<()> {
	let pipeline = build_pipeline(arguments)?;

	if arguments.print {
		println!("{pipeline}");
		return Ok(());
	}

	let Some(output_file) = &arguments.output_file else {
		bail!("an output file is required unless --print is given");
	};

	log::info!(
		"reduce {:?} to {:?}",
		location_for_display(&arguments.input_file),
		location_for_display(output_file)
	);

	// Same reasoning as `convert`: a tile dropped by a read error would make the reduced output
	// indistinguishable from a correct one, and the whole point is that the output is trustworthy.
	runtime.set_abort_on_error(true);

	let _memory_heartbeat = super::memory::start();

	// Built from the pipeline itself rather than from its text. `reader_from_str` would want the
	// `[,vpl](…)` wrapper, and re-parsing an expression that contains its own parentheses and
	// quotes is a round-trip with nothing to gain — the structure is already here.
	let reader = PipelineReader::from_pipeline(pipeline, "reduce", &std::env::current_dir()?, runtime.clone())
		.await?
		.into_shared();

	convert_tiles_container_to_str(
		reader,
		TilesConverterParameters::default(),
		output_file,
		runtime.clone(),
	)
	.await?;

	log::info!("finished reducing tiles");
	Ok(())
}

/// Renders the whole pipeline, source included.
///
/// The source node is part of the output because the text has to be runnable on its own — piped
/// into `convert`, or pasted into a VPL document — and a transform with nothing to transform is
/// neither.
///
/// Note that this reads no files and opens no container: it renders the *text*, and the style is
/// read when the pipeline is built. That is what lets `--print` answer without touching the input,
/// and it is why a style that does not parse is reported by the run rather than by the print.
#[context("Failed to build the reduction pipeline")]
fn build_pipeline(arguments: &Subcommand) -> Result<VPLPipeline> {
	let styles = arguments
		.style
		.iter()
		.map(|style| {
			style
				.to_str()
				.map(ToString::to_string)
				.ok_or_else(|| anyhow::anyhow!("the style path is not valid UTF-8: {}", style.display()))
		})
		.collect::<Result<_>>()?;

	let mut reduce = vec![("style", styles)];
	if !arguments.source.is_empty() {
		reduce.push(("source", arguments.source.clone()));
	}

	Ok(VPLPipeline::new(vec![
		node("from_container", vec![("filename", vec![arguments.input_file.clone()])]),
		node("vector_reduce_to_style", reduce),
	]))
}

/// A VPL node with the given properties.
fn node(name: &str, properties: Vec<(&str, Vec<String>)>) -> VPLNode {
	VPLNode {
		name: name.to_string(),
		properties: properties
			.into_iter()
			.map(|(key, values)| (key.to_string(), values))
			.collect(),
		sources: Vec::new(),
	}
}

// ───────────────────────── TESTS ─────────────────────────
#[cfg(test)]
mod tests {
	use pretty_assertions::assert_eq;

	use super::*;
	use crate::tests::run_command;

	fn testdata(name: &str) -> String {
		format!("{}/../testdata/{name}", env!("CARGO_MANIFEST_DIR"))
	}

	/// The pipeline `--print` would write, without going through stdout.
	fn pipeline_for(input: &str, style: &str) -> String {
		pipeline_with_source(input, style, &[])
	}

	fn pipeline_with_source(input: &str, style: &str, source: &[&str]) -> String {
		let arguments = Subcommand {
			input_file: input.to_string(),
			output_file: None,
			style: vec![PathBuf::from(style)],
			source: source.iter().map(ToString::to_string).collect(),
			print: true,
		};
		build_pipeline(&arguments).unwrap().to_string()
	}

	#[test]
	fn the_pipeline_is_a_source_and_one_operation() {
		// The source node is part of the output so the text runs on its own — piped into
		// `convert`, or pasted into a VPL document.
		let text = pipeline_for(&testdata("berlin.versatiles"), &testdata("styles/colorful.json"));
		assert!(text.starts_with("from_container filename="), "got: {text}");
		assert!(text.contains("| vector_reduce_to_style style="), "got: {text}");
	}

	#[test]
	fn the_pipeline_passes_check() {
		// What `convert --dry-run` would say about it, asked directly: every operation resolves and
		// every parameter validates against the operation's own metadata.
		let text = pipeline_for(&testdata("berlin.versatiles"), &testdata("styles/colorful.json"));
		let pipeline = versatiles_pipeline::vpl::parse_vpl(&text).unwrap();
		let problems: Vec<String> = versatiles_pipeline::check_pipeline(&pipeline)
			.into_iter()
			.map(|p| p.message)
			.collect();
		assert_eq!(problems, Vec::<String>::new(), "in: {text}");
	}

	#[test]
	fn the_source_is_passed_on_only_when_given() {
		let style = testdata("styles/colorful.json");
		let without = pipeline_for("in.versatiles", &style);
		assert!(!without.contains("source="), "got: {without}");

		let with = pipeline_with_source("in.versatiles", &style, &["versatiles-shortbread"]);
		assert!(with.contains("source=versatiles-shortbread"), "got: {with}");
		assert!(versatiles_pipeline::vpl::parse_vpl(&with).is_ok(), "got: {with}");

		let two = pipeline_with_source("in.versatiles", &style, &["map", "labels"]);
		assert!(two.contains("source=[map, labels]"), "got: {two}");
		assert!(versatiles_pipeline::vpl::parse_vpl(&two).is_ok(), "got: {two}");
	}

	#[test]
	fn several_styles_become_a_list() {
		use clap::Parser;
		let cli = crate::Cli::try_parse_from(["versatiles", "reduce", "-s", "a.json", "-s", "b.json", "in.versatiles"]);
		let crate::Commands::Reduce(arguments) = cli.unwrap().command else {
			panic!("not a reduce command");
		};
		let text = build_pipeline(&arguments).unwrap().to_string();
		assert!(text.contains("style=[a.json, b.json]"), "got: {text}");
	}

	#[test]
	fn paths_needing_quotes_survive() {
		// Both paths go through the VPL serializer like any other value, so a space in one is the
		// serializer's problem rather than a broken pipeline.
		let text = pipeline_for("/tmp/my tiles.versatiles", "/tmp/my style.json");
		assert!(text.contains("filename='/tmp/my tiles.versatiles'"), "got: {text}");
		assert!(text.contains("style='/tmp/my style.json'"), "got: {text}");
		assert!(versatiles_pipeline::vpl::parse_vpl(&text).is_ok(), "got: {text}");
	}

	#[test]
	fn running_without_print_needs_an_output_file() {
		let err = run_command(vec![
			"versatiles",
			"reduce",
			"-s",
			&testdata("styles/colorful.json"),
			&testdata("berlin.versatiles"),
		])
		.unwrap_err();
		assert!(err.to_string().contains("output file is required"), "got: {err}");
	}

	#[test]
	fn printing_does_not_read_the_style() {
		// `--print` renders text and opens nothing, so a style that does not exist yet still prints
		// a pipeline. The run mode is where it is read, and where a bad one is reported.
		let text = pipeline_for(&testdata("berlin.versatiles"), "does-not-exist.json");
		assert!(text.contains("style=does-not-exist.json"), "got: {text}");
	}
}
