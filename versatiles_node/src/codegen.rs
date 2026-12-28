use std::fmt::Write;

use napi_derive::napi;
use versatiles::pipeline::{OperationMeta, all_operation_metadata, vpl::VPLFieldMeta};

/// Generate the VPL TypeScript builder source code from Rust operation metadata.
///
/// Returns the complete TypeScript source as a string. Write it to a `.ts` file
/// and compile with `tsc` to produce `.js` + `.d.ts`.
#[napi]
pub fn generate_vpl_typescript() -> String {
	let ops = all_operation_metadata();
	generate_typescript(&ops)
}

/// Convert a snake_case string to camelCase.
fn to_camel_case(s: &str) -> String {
	let mut result = String::new();
	let mut capitalize_next = false;
	for c in s.chars() {
		if c == '_' {
			capitalize_next = true;
		} else if capitalize_next {
			result.extend(c.to_uppercase());
			capitalize_next = false;
		} else {
			result.push(c);
		}
	}
	result
}

/// Convert a snake_case string to PascalCase.
fn to_pascal_case(s: &str) -> String {
	let mut result = String::new();
	let mut capitalize_next = true;
	for c in s.chars() {
		if c == '_' {
			capitalize_next = true;
		} else if capitalize_next {
			result.extend(c.to_uppercase());
			capitalize_next = false;
		} else {
			result.push(c);
		}
	}
	result
}

/// Map a VPL field's Rust type to a TypeScript type expression.
///
/// Enum-typed fields (carrying a non-empty `enum_variants`) become a TS
/// string-literal union (`"a" | "b" | "c"`), of the values a form should offer
/// rather than all the parser accepts: `TileSchema` also takes names it does
/// not know, which TS callers can reach through a TileJSON document. Everything
/// else falls back to the static type-string match below.
fn rust_type_to_ts(field: &VPLFieldMeta) -> String {
	// A closed set of numbers rather than of words. `tile_size=512` is written
	// unquoted in VPL and is a number in TS, so its variants render as `256 |
	// 512` and not as the string union the branch below would give it.
	if matches!(field.rust_type.as_str(), "TileSize" | "Option<TileSize>") {
		return field.enum_variants.join(" | ");
	}
	if !field.enum_variants.is_empty() {
		return field
			.enum_variants
			.iter()
			.map(|v| format!(r#""{v}""#))
			.collect::<Vec<_>>()
			.join(" | ");
	}
	let ts: &'static str = match field.rust_type.as_str() {
		// The separators and the zoom-dependent quality list land here: each has
		// a format TS cannot express, so the narrowing they gained lives in
		// `check`, not in the type.
		"String"
		| "Option<String>"
		| "Option<CsvDelimiter>"
		| "Option<SeparatorChar>"
		| "Option<QualityByZoom>"
		| "Option<ColorRamp>"
		| "Option<SlopeRamp>"
		| "Option<ContourIntervals>"
		| "Option<CrsExtent>"
		| "Option<RasterTransform>"
		| "Option<BandIndices>"
		| "Option<NodataValues>"
		| "RegexPattern"
		| "CelExpression"
		| "FilePath"
		| "Option<FilePath>"
		| "FileLocation"
		| "Option<FileLocation>"
		| "GeoDataLocation"
		| "TileFileLocation"
		| "ContainerLocation"
		| "Option<ContainerLocation>"
		| "HttpUrl"
		| "Option<TileJSON>"
		| "Option<VectorLayers>" => "string",
		// Two spellings of one colour, both accepted: `"FF5733"` and
		// `[255, 87, 51]`.
		"Option<HexColor>" => "string | [number, number, number]",
		"bool" | "Option<bool>" => "boolean",
		// `ZoomLevel` is a range, not a closed set, so TS says `number` and the
		// bound stays with `check` — the same split as the separators above.
		"u8"
		| "u16"
		| "u32"
		| "f32"
		| "f64"
		| "Option<u8>"
		| "Option<u16>"
		| "Option<u32>"
		| "Option<f32>"
		| "Option<f64>"
		| "Option<ZoomLevel>"
		| "Option<Effort>"
		| "Option<Brightness>"
		| "Option<Contrast>"
		| "Option<Gamma>"
		| "Option<Saturation>"
		| "Option<Exaggeration>"
		| "Option<DemPixels>"
		| "H3Resolution"
		| "EpsgCode"
		| "Option<EpsgCode>" => "number",
		"[f64;4]" | "Option<[f64;4]>" | "GeoBBox" | "Option<GeoBBox>" => "[number, number, number, number]",
		"[f64;2]" | "Option<[f64;2]>" => "[number, number]",
		// A list of names — layers to act on, properties to keep or drop. VPL
		// takes one value or several (`filter=ocean` as well as
		// `filter=["a","b"]`), so the single string is part of the type rather
		// than a shorthand a consumer has to wrap.
		"Vec<String>" | "Option<Vec<String>>" | "FileLocations" => "string | string[]",

		"[f64;3]" | "Option<[f64;3]>" | "[u8;3]" | "Option<[u8;3]>" | "Option<GeoCenter>" => "[number, number, number]",
		"Vec<VPLPipeline>" => "VPL[]",
		// Not a closed variant set, so it carries no `enum_variants`: a byte
		// count, or the literal "none" to switch the cap off.
		"Option<MaxTileBytes>" => r#"number | "none""#,
		// One number for every zoom level, or a list such as
		// `"0:-2446,8:1500"`, whose format stays with `check`.
		"Option<DistanceByZoom>" | "Option<ExaggerationByZoom>" => "number | string",
		_ => "unknown",
	};
	ts.to_string()
}

/// Check if an operation has a `sources` field.
fn has_sources(op: &OperationMeta) -> bool {
	op.fields.iter().any(|f| f.is_sources)
}

/// Get non-sources fields.
fn non_source_fields(op: &OperationMeta) -> Vec<&VPLFieldMeta> {
	op.fields.iter().filter(|f| !f.is_sources).collect()
}

/// Check if all non-source fields are optional.
fn all_fields_optional(op: &OperationMeta) -> bool {
	non_source_fields(op).iter().all(|f| !f.is_required)
}

/// Generate the complete TypeScript source for the VPL builder.
fn generate_typescript(ops: &[OperationMeta]) -> String {
	let mut out = String::new();

	// Header
	out.push_str("// AUTO-GENERATED — DO NOT EDIT\n");
	out.push_str("// Generated from Rust VPL operation metadata\n\n");
	out.push_str(
		"import { TileSource, formatVplCst, parseVpl, parseVplCst, stringifyVpl, stringifyVplCst } from \
		 './index.js';\n\n",
	);
	generate_parse_types(&mut out);
	generate_cst_types(&mut out);

	// Generate interfaces for all operations
	for op in ops {
		generate_interface(&mut out, op);
	}

	// Generate VPL class
	generate_vpl_class(&mut out, ops);

	out
}

/// Generate the types describing what the native parser hands back.
fn generate_parse_types(out: &mut String) {
	out.push_str("/** A pipeline step in the JSON form the native bindings exchange. */\n");
	out.push_str("export interface VplStep {\n");
	out.push_str("\tname: string;\n");
	out.push_str("\tparams: Record<string, unknown>;\n");
	out.push_str("\tsources?: VplStep[][];\n");
	out.push_str("}\n\n");

	out.push_str("/** A VPL syntax error. `span` and `offset` are **byte** offsets into the parsed text. */\n");
	out.push_str("export interface VplSyntaxError {\n");
	out.push_str("\tspan: { start: number; end: number };\n");
	out.push_str("\tmessage: string;\n");
	out.push_str("\tcontext: { label: string; offset: number }[];\n");
	out.push_str("\t/** The caret-annotated rendering, as printed by the CLI. */\n");
	out.push_str("\ttrace: string;\n");
	out.push_str("}\n\n");

	out.push_str("type VplParseResult =\n");
	out.push_str("\t| { ok: true; pipeline: VplStep[] }\n");
	out.push_str("\t| { ok: false; error: VplSyntaxError };\n\n");
}

/// Generate the lossless syntax tree types and the functions that read and write them.
fn generate_cst_types(out: &mut String) {
	out.push_str(
		"/**\n\
		 * A stretch of source text, with the whitespace and comments immediately before it.\n\
		 *\n\
		 * `span` holds **byte** offsets into the text this was parsed from, and covers `text`\n\
		 * only. It is absent for tokens you build yourself, and stale after an edit.\n\
		 */\n",
	);
	out.push_str("export interface CstToken {\n");
	out.push_str("\tleading?: string;\n");
	out.push_str("\ttext: string;\n");
	out.push_str("\tspan?: { start: number; end: number };\n");
	out.push_str("}\n\n");

	out.push_str("/** An element of a separated list. The first element has no separator. */\n");
	out.push_str("export interface CstItem<T> {\n");
	out.push_str("\tseparator?: CstToken;\n");
	out.push_str("\tvalue: T;\n");
	out.push_str("}\n\n");

	out.push_str("/** How a value was spelled: unquoted, `'single'`, or `\\\"double\\\"`. */\n");
	out.push_str("export type CstQuote = 'bare' | 'single' | 'double';\n\n");

	out.push_str("/** A value, keeping its quotes and escapes exactly as written. */\n");
	out.push_str("export interface CstString {\n");
	out.push_str("\ttoken: CstToken;\n");
	out.push_str("\tquote: CstQuote;\n");
	out.push_str("}\n\n");

	out.push_str("/** The right-hand side of a parameter: one value, or a bracketed list. */\n");
	out.push_str("export type CstValue =\n");
	out.push_str("\t| ({ kind: 'single' } & CstString)\n");
	out.push_str("\t| { kind: 'array'; open: CstToken; items: CstItem<CstString>[]; close: CstToken };\n\n");

	out.push_str("/** A single `key=value` parameter. */\n");
	out.push_str("export interface CstProperty {\n");
	out.push_str("\tkey: CstToken;\n");
	out.push_str("\tequals: CstToken;\n");
	out.push_str("\tvalue: CstValue;\n");
	out.push_str("}\n\n");

	out.push_str("/** A bracketed list of child pipelines. */\n");
	out.push_str("export interface CstSources {\n");
	out.push_str("\topen: CstToken;\n");
	out.push_str("\tpipelines: CstItem<CstPipeline>[];\n");
	out.push_str("\tclose: CstToken;\n");
	out.push_str("}\n\n");

	out.push_str("/** One operation, with its parameters in the order they were written. */\n");
	out.push_str("export interface CstNode {\n");
	out.push_str("\tname: CstToken;\n");
	out.push_str("\tproperties?: CstProperty[];\n");
	out.push_str("\tsources?: CstSources;\n");
	out.push_str("}\n\n");

	out.push_str("/** Nodes separated by `|`. */\n");
	out.push_str("export interface CstPipeline {\n");
	out.push_str("\tnodes: CstItem<CstNode>[];\n");
	out.push_str("}\n\n");

	out.push_str(
		"/**\n\
		 * A whole VPL file, losslessly.\n\
		 *\n\
		 * Printing an unedited tree reproduces the source byte for byte — comments, indentation,\n\
		 * parameter order and quote style included — so editing one value leaves the rest of a\n\
		 * hand-written file untouched.\n\
		 */\n",
	);
	out.push_str("export interface CstFile {\n");
	out.push_str("\tpipeline: CstPipeline;\n");
	out.push_str("\ttrailing?: string;\n");
	out.push_str("}\n\n");

	out.push_str("type CstParseResult = { ok: true; cst: CstFile } | { ok: false; error: VplSyntaxError };\n\n");

	out.push_str("/** Parse VPL text into a lossless syntax tree, returning the error rather than throwing. */\n");
	out.push_str("export function parseCstResult(vpl: string): CstParseResult {\n");
	out.push_str("\treturn JSON.parse(parseVplCst(vpl)) as CstParseResult;\n");
	out.push_str("}\n\n");

	out.push_str("/** Parse VPL text into a lossless syntax tree, throwing on a syntax error. */\n");
	out.push_str("export function parseCst(vpl: string): CstFile {\n");
	out.push_str("\tconst result = parseCstResult(vpl);\n");
	out.push_str("\tif (!result.ok) {\n");
	out.push_str("\t\tconst error = new SyntaxError(result.error.message) as SyntaxError & { vpl: VplSyntaxError };\n");
	out.push_str("\t\terror.vpl = result.error;\n");
	out.push_str("\t\tthrow error;\n");
	out.push_str("\t}\n");
	out.push_str("\treturn result.cst;\n");
	out.push_str("}\n\n");

	out.push_str("/** Write a lossless syntax tree back out as VPL text. */\n");
	out.push_str("export function stringifyCst(cst: CstFile): string {\n");
	out.push_str("\treturn stringifyVplCst(JSON.stringify(cst));\n");
	out.push_str("}\n\n");

	out.push_str(
		"/**\n\
		 * Reformat a syntax tree, keeping its comments.\n\
		 *\n\
		 * Whitespace and nothing else is rewritten: parameters keep the order they were written in\n\
		 * and values keep the quotes the author chose. Every comment keeps the token it was attached\n\
		 * to and takes that token's line and indentation. The returned tree carries fresh spans.\n\
		 */\n",
	);
	out.push_str("export function formatCst(cst: CstFile): CstFile {\n");
	out.push_str("\treturn JSON.parse(formatVplCst(JSON.stringify(cst))) as CstFile;\n");
	out.push_str("}\n\n");
}

/// Generate a TypeScript interface for an operation's options.
fn generate_interface(out: &mut String, op: &OperationMeta) {
	let fields = non_source_fields(op);

	if fields.is_empty() {
		return;
	}

	let interface_name = format!("{}Options", to_pascal_case(&op.tag_name));
	writeln!(out, "export interface {interface_name} {{").expect("writing to string never fails");

	for field in &fields {
		let ts_type = rust_type_to_ts(field);
		let camel_name = to_camel_case(&field.name);
		let optional = if field.is_required { "" } else { "?" };

		// A `@default` tag rather than prose, so an editor shows it beside the
		// property instead of burying it at the end of the description. The
		// value is VPL's spelling of it, which is what a caller would write.
		match (field.doc.is_empty(), field.default.as_deref()) {
			(true, None) => (),
			(true, Some(default)) => {
				writeln!(out, "\t/** @default {default} */").expect("writing to string never fails");
			}
			(false, None) => {
				writeln!(out, "\t/** {} */", field.doc.replace("*/", "* /")).expect("writing to string never fails");
			}
			(false, Some(default)) => {
				writeln!(
					out,
					"\t/**\n\t * {}\n\t *\n\t * @default {default}\n\t */",
					field.doc.replace("*/", "* /")
				)
				.expect("writing to string never fails");
			}
		}

		writeln!(out, "\t{camel_name}{optional}: {ts_type};").expect("writing to string never fails");
	}

	out.push_str("}\n\n");
}

/// Generate the VPL class.
fn generate_vpl_class(out: &mut String, ops: &[OperationMeta]) {
	out.push_str("interface Step {\n");
	out.push_str("\tname: string;\n");
	out.push_str("\tparams: Record<string, unknown>;\n");
	out.push_str("\tsources?: VPL[];\n");
	out.push_str("}\n\n");

	out.push_str("export class VPL {\n");
	out.push_str("\tprivate steps: Step[];\n\n");

	out.push_str("\tprivate constructor(steps: Step[]) {\n");
	out.push_str("\t\tthis.steps = steps;\n");
	out.push_str("\t}\n\n");

	// Static read methods
	for op in ops.iter().filter(|o| o.kind == "read") {
		generate_read_method(out, op);
	}

	if ops.iter().any(|op| op.fields.iter().any(|f| f.sources_are_branches)) {
		generate_branch_method(out);
	}

	// Instance transform methods
	for op in ops.iter().filter(|o| o.kind == "transform") {
		generate_transform_method(out, op);
	}

	// toString
	generate_to_string_method(out);

	// toJSON
	generate_to_json_method(out);

	// open
	generate_parse_methods(out);
	out.push_str("\t/** Execute this VPL pipeline and return a TileSource. */\n");
	out.push_str("\tasync fromPath(dir?: string): Promise<TileSource> {\n");
	out.push_str("\t\treturn TileSource.fromPipeline(JSON.stringify(this.toJSON()), dir);\n");
	out.push_str("\t}\n");

	out.push_str("}\n");
}

/// Generate a static read method on the VPL class.
fn generate_read_method(out: &mut String, op: &OperationMeta) {
	generate_method(out, op, true);
}

/// Generate an instance transform method on the VPL class.
fn generate_transform_method(out: &mut String, op: &OperationMeta) {
	generate_method(out, op, false);
}

/// Generate a method on the VPL class: `static` for a read operation, which
/// starts a pipeline, and an instance method for a transform, which appends to
/// one.
///
/// Either may take sources. For a read operation they are pipelines of their
/// own; for a transform such as `vector_branch` they are branches, made with
/// `VPL.branch()`.
fn generate_method(out: &mut String, op: &OperationMeta, is_read: bool) {
	let method_name = to_camel_case(&op.tag_name);
	let interface_name = format!("{}Options", to_pascal_case(&op.tag_name));
	let has_src = has_sources(op);
	let fields = non_source_fields(op);
	let has_opts = !fields.is_empty();
	let all_optional = all_fields_optional(op);
	let tag = &op.tag_name;
	let prefix = if is_read { "static " } else { "" };

	// JSDoc. Use the summary rather than slicing `doc`: a summary that wraps
	// onto a second line would otherwise be emitted truncated mid-sentence.
	if !op.summary.is_empty() {
		writeln!(out, "\t/** {} */", op.summary.replace("*/", "* /")).expect("writing to string never fails");
	}

	// Method signature
	match (has_src, has_opts) {
		// With sources the options are optional only when every field is: a
		// required parameter on a sources operation used to be typed optional.
		(true, true) => {
			let optional = if all_optional { "?" } else { "" };
			writeln!(
				out,
				"\t{prefix}{method_name}(sources: VPL[], options{optional}: Omit<{interface_name}, 'sources'>): VPL {{"
			)
			.expect("writing to string never fails");
		}
		(true, false) => {
			writeln!(out, "\t{prefix}{method_name}(sources: VPL[]): VPL {{").expect("writing to string never fails");
		}
		(false, true) if all_optional => {
			writeln!(out, "\t{prefix}{method_name}(options?: {interface_name}): VPL {{")
				.expect("writing to string never fails");
		}
		(false, true) => {
			writeln!(out, "\t{prefix}{method_name}(options: {interface_name}): VPL {{")
				.expect("writing to string never fails");
		}
		(false, false) => {
			writeln!(out, "\t{prefix}{method_name}(): VPL {{").expect("writing to string never fails");
		}
	}

	// Method body
	out.push_str("\t\tconst params: Record<string, unknown> = {};\n");
	for field in &fields {
		let camel = to_camel_case(&field.name);
		let snake = &field.name;
		if field.is_required && !all_optional {
			writeln!(out, "\t\tparams['{snake}'] = options.{camel};").expect("writing to string never fails");
		} else {
			let accessor = if all_optional { "?" } else { "" };
			writeln!(
				out,
				"\t\tif (options{accessor}.{camel} !== undefined) params['{snake}'] = options{accessor}.{camel};"
			)
			.expect("writing to string never fails");
		}
	}

	let before = if is_read { "" } else { "...this.steps, " };
	let sources = if has_src { ", sources" } else { "" };
	writeln!(
		out,
		"\t\treturn new VPL([{before}{{ name: '{tag}', params{sources} }}]);"
	)
	.expect("writing to string never fails");

	out.push_str("\t}\n\n");
}

/// Generate `VPL.branch()`, which starts a chain of transforms with no read
/// in front, for the operations whose sources are branches.
fn generate_branch_method(out: &mut String) {
	out.push_str("\t/**\n");
	out.push_str("\t * Starts a branch: a chain of transforms with no read in front of it, for an operation\n");
	out.push_str("\t * that runs it on its own tiles, such as `vectorBranch`. A branch is not a pipeline on\n");
	out.push_str("\t * its own.\n");
	out.push_str("\t */\n");
	out.push_str("\tstatic branch(): VPL {\n");
	out.push_str("\t\treturn new VPL([]);\n");
	out.push_str("\t}\n\n");
}

/// Generate the toString method, which delegates to the Rust serialiser.
///
/// Writing VPL by hand here is what produced invalid pipelines before: sources were emitted
/// ahead of the parameters, and array items were joined without quoting. The grammar decides
/// both, so the grammar's own serialiser is the only correct source of the answer.
fn generate_to_string_method(out: &mut String) {
	out.push_str("\t/** Serialize this VPL pipeline to a string. */\n");
	out.push_str("\ttoString(): string {\n");
	out.push_str("\t\treturn stringifyVpl(JSON.stringify(this.toJSON()));\n");
	out.push_str("\t}\n\n");
}

/// Generate the static `parse` and `diagnose` methods.
///
/// The native binding reports a syntax error as data, because an editor re-parses on every
/// keystroke and a broken pipeline there is an expected state rather than an exception. Both
/// idioms are offered: `parse` throws, `diagnose` hands back the error.
fn generate_parse_methods(out: &mut String) {
	out.push_str("\t/** A syntax error, with byte offsets into the parsed text. */\n");
	out.push_str("\tstatic parseError(vpl: string): VplSyntaxError | undefined {\n");
	out.push_str("\t\tconst result = JSON.parse(parseVpl(vpl)) as VplParseResult;\n");
	out.push_str("\t\treturn result.ok ? undefined : result.error;\n");
	out.push_str("\t}\n\n");

	out.push_str("\t/** Rebuild a pipeline from the JSON form, nesting child pipelines as VPL. */\n");
	out.push_str("\tstatic fromJSON(steps: VplStep[]): VPL {\n");
	out.push_str("\t\treturn new VPL(steps.map(step => ({\n");
	out.push_str("\t\t\tname: step.name,\n");
	out.push_str("\t\t\tparams: step.params,\n");
	out.push_str("\t\t\tsources: step.sources?.map(source => VPL.fromJSON(source)),\n");
	out.push_str("\t\t})));\n");
	out.push_str("\t}\n\n");

	out.push_str("\t/** Parse VPL text, throwing on a syntax error. */\n");
	out.push_str("\tstatic parse(vpl: string): VPL {\n");
	out.push_str("\t\tconst result = JSON.parse(parseVpl(vpl)) as VplParseResult;\n");
	out.push_str("\t\tif (!result.ok) {\n");
	out.push_str(
		"\t\t\tconst error = new SyntaxError(result.error.message) as SyntaxError & { vpl: VplSyntaxError };\n",
	);
	out.push_str("\t\t\terror.vpl = result.error;\n");
	out.push_str("\t\t\tthrow error;\n");
	out.push_str("\t\t}\n");
	out.push_str("\t\treturn VPL.fromJSON(result.pipeline);\n");
	out.push_str("\t}\n\n");
}

/// Generate the toJSON method for structured pipeline serialization.
fn generate_to_json_method(out: &mut String) {
	out.push_str("\t/** Convert this VPL pipeline to a JSON-serializable array of steps. */\n");
	out.push_str("\ttoJSON(): object[] {\n");
	out.push_str("\t\treturn this.steps.map(step => {\n");
	out.push_str("\t\t\tconst obj: Record<string, unknown> = { name: step.name, params: step.params };\n");
	out.push_str("\t\t\tif (step.sources && step.sources.length > 0) {\n");
	out.push_str("\t\t\t\tobj.sources = step.sources.map(s => s.toJSON());\n");
	out.push_str("\t\t\t}\n");
	out.push_str("\t\t\treturn obj;\n");
	out.push_str("\t\t});\n");
	out.push_str("\t}\n\n");
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_to_camel_case() {
		assert_eq!(to_camel_case("from_container"), "fromContainer");
		assert_eq!(to_camel_case("raster_format"), "rasterFormat");
		assert_eq!(to_camel_case("level_min"), "levelMin");
		assert_eq!(to_camel_case("filename"), "filename");
	}

	/// Every parameter renders as a TypeScript type, not as `unknown`.
	///
	/// `rust_type_to_ts` falls through to `"unknown"` for a type it has never
	/// been told about, which is silent: the generated `.d.ts` still builds and
	/// still type-checks, having quietly stopped describing one parameter. A
	/// new newtype is exactly the change that lands there — `GeoDataLocation` and
	/// `TileFileLocation` both would have, and nothing would have said so.
	#[test]
	fn every_parameter_renders_as_a_typescript_type() {
		let mut missing = Vec::new();
		for op in all_operation_metadata() {
			for field in &op.fields {
				if field.is_sources {
					continue;
				}
				if rust_type_to_ts(field) == "unknown" {
					missing.push(format!("{}.{} ({})", op.tag_name, field.name, field.rust_type));
				}
			}
		}
		assert!(
			missing.is_empty(),
			"no TypeScript type for: {}\nAdd the Rust type to the match in `rust_type_to_ts`.",
			missing.join(", ")
		);
	}

	#[test]
	fn test_to_pascal_case() {
		assert_eq!(to_pascal_case("from_container"), "FromContainer");
		assert_eq!(to_pascal_case("raster_format"), "RasterFormat");
	}

	fn plain_field(rust_type: &str) -> VPLFieldMeta {
		VPLFieldMeta {
			name: "x".to_string(),
			rust_type: rust_type.to_string(),
			is_required: false,
			is_sources: false,
			doc: String::new(),
			enum_variants: Vec::new(),
			validate: None,
			bounds: None,
			step: None,
			refers_to: None,
			accepts: None,
			default: None,
			min_sources: 0,
			max_sources: None,
			sources_are_branches: false,
		}
	}

	fn enum_field(rust_type: &str, variants: Vec<&'static str>) -> VPLFieldMeta {
		VPLFieldMeta {
			enum_variants: variants,
			validate: None,
			bounds: None,
			step: None,
			refers_to: None,
			default: None,
			min_sources: 0,
			max_sources: None,
			sources_are_branches: false,
			..plain_field(rust_type)
		}
	}

	#[test]
	fn test_rust_type_to_ts_basic_types() {
		assert_eq!(rust_type_to_ts(&plain_field("String")), "string");
		assert_eq!(rust_type_to_ts(&plain_field("bool")), "boolean");
		assert_eq!(rust_type_to_ts(&plain_field("u8")), "number");
		assert_eq!(rust_type_to_ts(&plain_field("Option<u8>")), "number");
		assert_eq!(rust_type_to_ts(&plain_field("Option<String>")), "string");
		assert_eq!(
			rust_type_to_ts(&plain_field("[f64;4]")),
			"[number, number, number, number]"
		);
		assert_eq!(
			rust_type_to_ts(&plain_field("Option<[f64;3]>")),
			"[number, number, number]"
		);
		assert_eq!(rust_type_to_ts(&plain_field("Vec<VPLPipeline>")), "VPL[]");
		assert_eq!(
			rust_type_to_ts(&plain_field("Option<MaxTileBytes>")),
			r#"number | "none""#
		);
	}

	#[test]
	fn test_rust_type_to_ts_emits_string_literal_union_for_enums() {
		// Enum-typed fields become a TS string-literal union driven by
		// `enum_variants` — not the `rust_type` string.
		let f = enum_field("Option<TileCompression>", vec!["none", "gzip", "brotli", "zstd"]);
		assert_eq!(rust_type_to_ts(&f), r#""none" | "gzip" | "brotli" | "zstd""#);
	}

	#[test]
	fn test_generate_typescript_read_op() {
		let ops = vec![OperationMeta {
			tag_name: "from_container".to_string(),
			kind: "read",
			doc: "Reads a tile container.".to_string(),
			summary: "Reads a tile container.".to_string(),
			details: String::new(),
			fields: vec![VPLFieldMeta {
				name: "filename".to_string(),
				rust_type: "String".to_string(),
				is_required: true,
				is_sources: false,
				doc: "The filename of the tile container.".to_string(),
				enum_variants: Vec::new(),
				validate: None,
				bounds: None,
				step: None,
				refers_to: None,
				accepts: None,
				default: None,
				min_sources: 0,
				max_sources: None,
				sources_are_branches: false,
			}],
		}];

		let ts = generate_typescript(&ops);
		assert!(ts.contains("AUTO-GENERATED"));
		assert!(ts.contains("export interface FromContainerOptions"));
		assert!(ts.contains("filename: string;"));
		assert!(ts.contains("static fromContainer(options: FromContainerOptions): VPL"));
		assert!(ts.contains("params['filename'] = options.filename;"));
		assert!(ts.contains("stringifyVpl(JSON.stringify(this.toJSON()))"));
		assert!(ts.contains("export interface VplSyntaxError"));
		assert!(ts.contains("export interface CstFile"));
		assert!(ts.contains("export function stringifyCst"));
	}

	/// A default reaches the generated interface as a `@default` tag, so an
	/// editor shows it beside the property rather than at the end of the prose.
	#[test]
	fn a_declared_default_becomes_a_jsdoc_tag() {
		let mut with_default = plain_field("Option<String>");
		with_default.name = "color".to_string();
		with_default.doc = "Hex colour, `RRGGBB` or `RRGGBBAA`.".to_string();
		with_default.default = Some("000000".to_string());

		let mut without = plain_field("Option<String>");
		without.name = "lon_column".to_string();
		without.doc = "Column holding the longitude.".to_string();

		let ops = vec![OperationMeta {
			tag_name: "from_color".to_string(),
			kind: "read",
			doc: "Generates tiles.".to_string(),
			summary: "Generates tiles.".to_string(),
			details: String::new(),
			fields: vec![with_default, without],
		}];

		let ts = generate_typescript(&ops);
		assert!(ts.contains("@default 000000"), "{ts}");
		// A field with no default says nothing rather than inventing one.
		assert!(ts.contains("/** Column holding the longitude. */"), "{ts}");
	}

	/// The live metadata carries the defaults too, not just a hand-built
	/// `VPLFieldMeta` — this is the wiring the derive is responsible for.
	#[test]
	fn live_metadata_carries_declared_defaults() {
		let color = find_field(&all_operation_metadata(), "from_color", "color");
		assert_eq!(color.default.as_deref(), Some("000000"));

		let filename = find_field(&all_operation_metadata(), "from_container", "filename");
		assert_eq!(filename.default, None, "a required parameter has no default");
	}

	/// A transform whose sources are branches takes them, and `VPL.branch()`
	/// exists to start one, since every other way in begins with a read.
	#[test]
	fn a_transform_with_branches_takes_them() {
		let ts = generate_vpl_typescript();
		assert!(ts.contains("\tstatic branch(): VPL {"), "no VPL.branch()");
		assert!(
			ts.contains("\tvectorBranch(sources: VPL[], options: Omit<VectorBranchOptions, 'sources'>): VPL {"),
			"vectorBranch does not take its branches"
		);
		assert!(ts.contains("{ name: 'vector_branch', params, sources }"));
	}

	#[test]
	fn test_generate_typescript_transform_op() {
		let ops = vec![OperationMeta {
			tag_name: "filter".to_string(),
			kind: "transform",
			doc: "Filter tiles.".to_string(),
			summary: "Filter tiles.".to_string(),
			details: String::new(),
			fields: vec![
				VPLFieldMeta {
					name: "level_min".to_string(),
					rust_type: "Option<u8>".to_string(),
					is_required: false,
					is_sources: false,
					doc: "minimal zoom level".to_string(),
					enum_variants: Vec::new(),
					validate: None,
					bounds: None,
					step: None,
					refers_to: None,
					accepts: None,
					default: None,
					min_sources: 0,
					max_sources: None,
					sources_are_branches: false,
				},
				VPLFieldMeta {
					name: "level_max".to_string(),
					rust_type: "Option<u8>".to_string(),
					is_required: false,
					is_sources: false,
					doc: "maximal zoom level".to_string(),
					enum_variants: Vec::new(),
					validate: None,
					bounds: None,
					step: None,
					refers_to: None,
					accepts: None,
					default: None,
					min_sources: 0,
					max_sources: None,
					sources_are_branches: false,
				},
			],
		}];

		let ts = generate_typescript(&ops);
		assert!(ts.contains("export interface FilterOptions"));
		assert!(ts.contains("levelMin?: number;"));
		assert!(ts.contains("levelMax?: number;"));
		// All optional => options param is optional
		assert!(ts.contains("filter(options?: FilterOptions): VPL"));
	}

	#[test]
	fn test_generate_typescript_sources_op() {
		let ops = vec![OperationMeta {
			tag_name: "from_stacked_raster".to_string(),
			kind: "read",
			doc: "Stack raster sources.".to_string(),
			summary: "Stack raster sources.".to_string(),
			details: String::new(),
			fields: vec![
				VPLFieldMeta {
					name: "sources".to_string(),
					rust_type: "Vec<VPLPipeline>".to_string(),
					is_required: true,
					is_sources: true,
					doc: "Raster sources.".to_string(),
					enum_variants: Vec::new(),
					validate: None,
					bounds: None,
					step: None,
					refers_to: None,
					accepts: None,
					default: None,
					min_sources: 1,
					max_sources: None,
					sources_are_branches: false,
				},
				VPLFieldMeta {
					name: "format".to_string(),
					rust_type: "Option<TileFormat>".to_string(),
					is_required: false,
					is_sources: false,
					doc: "Output format.".to_string(),
					enum_variants: vec!["avif", "jpg", "png", "webp"],
					validate: None,
					bounds: None,
					step: None,
					refers_to: None,
					accepts: None,
					default: None,
					min_sources: 0,
					max_sources: None,
					sources_are_branches: false,
				},
			],
		}];

		let ts = generate_typescript(&ops);
		assert!(ts.contains(
			"static fromStackedRaster(sources: VPL[], options?: Omit<FromStackedRasterOptions, 'sources'>): VPL"
		));
		// Enum-typed field is rendered as a TS string-literal union, not `string`.
		assert!(
			ts.contains(r#"format?: "avif" | "jpg" | "png" | "webp";"#),
			"expected literal union for format field, got:\n{ts}"
		);
	}

	/// A required parameter on an operation with sources makes the options
	/// required too, and is read without optional chaining.
	#[test]
	fn test_generate_typescript_sources_op_with_a_required_field() {
		let mut required = plain_field("String");
		required.name = "layer".to_string();
		required.is_required = true;
		let ops = vec![OperationMeta {
			tag_name: "from_example".to_string(),
			kind: "read",
			doc: String::new(),
			summary: String::new(),
			details: String::new(),
			fields: vec![
				VPLFieldMeta {
					name: "sources".to_string(),
					rust_type: "Vec<VPLPipeline>".to_string(),
					is_required: true,
					is_sources: true,
					doc: String::new(),
					enum_variants: Vec::new(),
					validate: None,
					bounds: None,
					step: None,
					refers_to: None,
					accepts: None,
					default: None,
					min_sources: 1,
					max_sources: None,
					sources_are_branches: false,
				},
				required,
			],
		}];

		let ts = generate_typescript(&ops);
		assert!(
			ts.contains("static fromExample(sources: VPL[], options: Omit<FromExampleOptions, 'sources'>): VPL"),
			"{ts}"
		);
		assert!(ts.contains("params['layer'] = options.layer;"), "{ts}");
	}

	#[test]
	fn live_metadata_emits_string_literal_union_for_existing_enum_op() {
		// from_stacked_raster::format is already typed `Option<TileFormat>`, so
		// after Chunk A this real op should produce a literal union — without
		// any per-op migration. Guards against the derive losing the
		// `enum_variants` wiring.
		let ops = versatiles::pipeline::all_operation_metadata();
		let op = ops
			.iter()
			.find(|o| o.tag_name == "from_stacked_raster")
			.expect("from_stacked_raster registered");
		let format_field = op.fields.iter().find(|f| f.name == "format").expect("format field");
		assert!(
			!format_field.enum_variants.is_empty(),
			"Option<TileFormat> field should carry enum_variants"
		);
		assert!(format_field.enum_variants.contains(&"png"));
	}

	/// The five tile sizes are one closed set, and TypeScript can say so: a
	/// numeric union, not `number` and not a union of quoted digits (#260).
	#[test]
	fn every_tile_size_renders_as_the_same_numeric_union() {
		let ops = versatiles::pipeline::all_operation_metadata();
		let sizes: Vec<&VPLFieldMeta> = ops
			.iter()
			.flat_map(|op| &op.fields)
			.filter(|f| matches!(f.rust_type.as_str(), "TileSize" | "Option<TileSize>"))
			.collect();

		// A rule keyed on a type matches nothing once that type stops existing,
		// and passes while it does so. The floor is what turns that green into a
		// red.
		//
		// Three, not five: this crate builds `versatiles` without `gdal`, so
		// `from_gdal_raster` and `from_gdal_dem` are not in the registry here.
		// All five are pinned by name in `versatiles_pipeline`'s metadata
		// snapshot, which does run with the feature on.
		assert!(
			sizes.len() >= 3,
			"expected at least 3 tile-size fields, found {} — did they stop sharing a type?",
			sizes.len()
		);
		for field in sizes {
			assert_eq!(rust_type_to_ts(field), "256 | 512", "{} renders wrong", field.name);
		}
	}

	/// Both colour parameters answer "what is this?" the same way, which is
	/// what #260 asked for: one type, one TS surface, and no downstream table
	/// mapping `raster_flatten.color` back to a colour by its name. The union
	/// carries both spellings the type accepts.
	#[test]
	fn both_colour_fields_render_as_the_same_typescript_type() {
		let ops = versatiles::pipeline::all_operation_metadata();
		for op_name in ["from_color", "raster_flatten"] {
			let color = find_field(&ops, op_name, "color");
			assert_eq!(color.rust_type, "Option<HexColor>", "{op_name}.color is not a HexColor");
			assert_eq!(
				rust_type_to_ts(&color),
				"string | [number, number, number]",
				"{op_name}.color renders the wrong TS type"
			);
		}
	}

	/// Look up `(op_name, field_name)` in the live VPL metadata.
	fn find_field(ops: &[OperationMeta], op_name: &str, field_name: &str) -> VPLFieldMeta {
		let op = ops
			.iter()
			.find(|o| o.tag_name == op_name)
			.unwrap_or_else(|| panic!("operation `{op_name}` not registered"));
		op.fields
			.iter()
			.find(|f| f.name == field_name)
			.unwrap_or_else(|| panic!("field `{field_name}` not found on `{op_name}`"))
			.clone()
	}

	/// All VPL fields that should produce a TS string-literal union after
	/// Chunk B. One row per migrated arg; the canonical-variants list is
	/// pinned here so the test fails loudly if a new variant is added to an
	/// enum but the migration doc / TS surface forgets to follow.
	//
	// `from_color` and `from_debug` are typed to a subset of `TileFormat` rather
	// than to `TileFormat` itself: neither can produce `bin`, `json`, `svg`,
	// `geojson` or `topojson`, so offering them in the TS union was offering
	// values that fail at build time.
	const ENUM_FIELDS: &[(&str, &str, &[&str])] = &[
		("from_color", "format", &["avif", "jpg", "png", "webp"]),
		("from_debug", "format", &["mvt", "avif", "jpg", "png", "webp"]),
		("from_planet", "output", &["dem", "rgb"]),
		("from_planet", "encoding", &["mapbox", "terrarium"]),
		("from_geo", "compression", &["none", "gzip", "brotli", "zstd"]),
		("from_geo", "point_reduction", &["none", "drop_rate", "min_distance"]),
		("from_csv", "compression", &["none", "gzip", "brotli", "zstd"]),
		("from_csv", "point_reduction", &["none", "drop_rate", "min_distance"]),
		("raster_format", "format", &["avif", "jpg", "png", "webp"]),
		("raster_mask", "blur_function", &["linear", "cosine"]),
		("dem_colorize", "encoding", &["mapbox", "terrarium"]),
		("dem_contour", "encoding", &["mapbox", "terrarium"]),
		("dem_contour", "unit", &["meters", "feet"]),
		("dem_hillshade", "encoding", &["mapbox", "terrarium"]),
		("dem_overscale", "encoding", &["mapbox", "terrarium"]),
		("dem_quantize", "encoding", &["mapbox", "terrarium"]),
	];

	#[test]
	fn migrated_fields_carry_canonical_enum_variants_in_metadata() {
		// One pinned canonical-variants list per migrated field. Catches both
		// "field accidentally not migrated" (empty enum_variants) and "enum
		// variant added without updating the TS surface".
		let ops = versatiles::pipeline::all_operation_metadata();
		for (op_name, field_name, expected) in ENUM_FIELDS {
			let f = find_field(&ops, op_name, field_name);
			assert_eq!(
				f.enum_variants.as_slice(),
				*expected,
				"{op_name}::{field_name} variants drifted",
			);
		}
	}

	#[test]
	fn migrated_fields_render_as_string_literal_union_in_generated_typescript() {
		// End-to-end check: the .ts output for each migrated op carries a real
		// string-literal union, not `string`. Pulls the same TS that the napi
		// entry point (`generate_vpl_typescript`) returns.
		let ts = generate_vpl_typescript();
		for (op_name, field_name, variants) in ENUM_FIELDS {
			let camel = to_camel_case(field_name);
			let union = variants
				.iter()
				.map(|v| format!(r#""{v}""#))
				.collect::<Vec<_>>()
				.join(" | ");
			let needle = format!("\t{camel}?: {union};");
			assert!(
				ts.contains(&needle),
				"{op_name}::{field_name} should render as `{needle}` in the generated TS",
			);
		}
	}
}
