use std::{fmt::Debug, sync::Arc};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use versatiles_container::{ReadPlan, SourceType, Tile, TileSource, TileSourceMetadata};
use versatiles_core::{
	GeoBBox, GeoCenter, TileBBox, TileJSON, TilePyramid, TileSchema, TileStream, VectorLayers, ZoomLevel,
};
use versatiles_derive::context;

use crate::{PipelineFactory, helpers::location::FileLocation, vpl::VPLNode};

#[derive(versatiles_derive::VPLDecode, Clone, Debug)]
/// Overwrites fields of the source's TileJSON metadata.
///
/// Three ways to supply the new values, applied in that order: a whole document
/// via `tilejson` or `tilejson_file` replaces the source's, `tilejson_update` or
/// `tilejson_update_file` is laid over it, and the individual parameters below
/// override whatever the first two produced.
///
/// Each of those pairs is mutually exclusive: `tilejson` with `tilejson_file`,
/// `tilejson_update` with `tilejson_update_file`, `vector_layers` with
/// `vector_layers_file`. The `_file` form exists to avoid quoting JSON inline.
///
/// Every field the update carries replaces the one below it, including
/// `bounds` and the zoom range — an update that could only widen them would not
/// be able to narrow a tileset's declared extent. Fields the update does not
/// mention are left as they were. `vector_layers` named in the update replace
/// the ones below; layers it does not name are kept.
///
/// A `schema` need not be one of the listed values. Any other written as
/// `<family>[/<subtype>][@<version>]` in lowercase is kept as it is, with a
/// warning in case it is a typo, as it is when it comes from a TileJSON document.
///
/// The fields and their meaning follow the TileJSON 3.0.0 specification:
/// <https://github.com/mapbox/tilejson-spec/tree/master/3.0.0>
struct Args {
	/// Attribution text. Defaults to the source's.
	attribution: Option<String>,
	/// Area covered, in WGS84 degrees. Defaults to the source's.
	bounds: Option<GeoBBox>,
	/// Where a client should open the map, as `[lon, lat, zoom]`. Defaults to the source's.
	center: Option<GeoCenter>,
	/// Description text. Defaults to the source's.
	description: Option<String>,
	/// Zoom level from which clients should fill from the parent tile. Defaults to the source's.
	fillzoom: Option<ZoomLevel>,
	/// Legend text. Defaults to the source's.
	legend: Option<String>,
	/// Name of the tileset. Defaults to the source's.
	name: Option<String>,
	/// What the tiles contain. Defaults to the source's.
	schema: Option<TileSchema>,
	/// Complete TileJSON document, as a JSON string. Defaults to the source's metadata.
	tilejson: Option<TileJSON>,
	/// Path or URL of a complete TileJSON document. Defaults to the source's metadata.
	#[vpl(accepts = "json")]
	tilejson_file: Option<FileLocation>,
	/// Partial TileJSON document to merge on, as a JSON string. Defaults to merging nothing.
	tilejson_update: Option<TileJSON>,
	/// Path or URL of a partial TileJSON document. Defaults to merging nothing.
	#[vpl(accepts = "json")]
	tilejson_update_file: Option<FileLocation>,
	/// The `vector_layers` array as a JSON string. Defaults to the source's.
	vector_layers: Option<VectorLayers>,
	/// Path or URL of the `vector_layers` array as JSON. Defaults to the source's.
	#[vpl(accepts = "json")]
	vector_layers_file: Option<FileLocation>,
}

#[derive(Debug)]
struct Operation {
	source: Box<dyn TileSource>,
	/// The source's, with the pyramid narrowed to an overridden zoom range.
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
}

impl Operation {
	#[context("Building meta_update operation in VPL node {:?}", vpl_node.name)]
	async fn build(vpl_node: VPLNode, source: Box<dyn TileSource>, factory: &PipelineFactory) -> Result<Operation>
	where
		Self: Sized + TileSource,
	{
		let args = Args::from_vpl_node(&vpl_node)?;

		// Each JSON document may be supplied inline or via a `*_file` path; normalize
		// both forms into a single optional JSON string before parsing.
		let tilejson_arg = load_json_arg(args.tilejson, args.tilejson_file, factory, "tilejson").await?;
		let tilejson_update_arg = load_json_arg(
			args.tilejson_update,
			args.tilejson_update_file,
			factory,
			"tilejson_update",
		)
		.await?;
		let vector_layers_arg =
			load_json_arg(args.vector_layers, args.vector_layers_file, factory, "vector_layers").await?;

		// Only what this operation is told to set: a schema the source already
		// declares is not this pipeline's typo.
		for schema in [
			args.schema.as_ref(),
			tilejson_arg.as_ref().and_then(|t| t.tile_schema.as_ref()),
		] {
			if let Some(schema) = schema.filter(|schema| !schema.is_known()) {
				log::warn!(
					"meta_update sets the tile schema '{schema}', which this version does not know. It is kept as it is. Known schemas are: {}",
					TileSchema::variants().join(", ")
				);
			}
		}

		let mut tilejson = match tilejson_arg {
			Some(tilejson) => tilejson,
			None => source.tilejson().clone(),
		};

		// Overlay the update document before the scalar parameters, so the latter win.
		//
		// `overlay`, not `merge`: this document is authoritative over the
		// source's, where `merge` treats its two sides as peers. Through `merge`
		// a `description` in the update was appended to the source's rather than
		// replacing it, and `bounds` could only ever widen — neither of which is
		// what "update" means, or what this operation documents.
		if let Some(update) = tilejson_update_arg {
			tilejson.overlay(&update).context("applying 'tilejson_update'")?;
		}

		if let Some(attribution) = args.attribution {
			tilejson.set_string("attribution", &attribution)?;
		}

		if let Some(bounds) = args.bounds {
			tilejson.bounds = Some(bounds);
		}

		if let Some(center) = args.center {
			tilejson.center = Some(center);
		}

		if let Some(description) = args.description {
			tilejson.set_string("description", &description)?;
		}

		if let Some(fillzoom) = args.fillzoom {
			tilejson.set_byte("fillzoom", u8::from(fillzoom))?;
		}

		if let Some(legend) = args.legend {
			tilejson.set_string("legend", &legend)?;
		}

		if let Some(name) = args.name {
			tilejson.set_string("name", &name)?;
		}

		if let Some(schema) = args.schema {
			tilejson.tile_schema = Some(schema);
		}

		if let Some(vector_layers) = vector_layers_arg {
			// Already validated: `VectorLayers` is what the argument parses into,
			// so there is nothing left for `set_vector_layers` to decide.
			tilejson.vector_layers = vector_layers;
		}

		// The zoom range is derived again from the pyramid by every operation
		// downstream (`update_from_pyramid`), so an override that left the
		// pyramid alone was undone one step later. The pyramid follows it
		// instead. It can only narrow: a range wider than the source's adds no
		// tiles, and downstream reports the levels that exist.
		let mut metadata = source.metadata().clone();
		let zoom = (tilejson.zoom_min(), tilejson.zoom_max());
		if zoom != (source.tilejson().zoom_min(), source.tilejson().zoom_max()) {
			let mut pyramid = source.tile_pyramid().await?.as_ref().clone();
			if let Some(zoom_min) = zoom.0 {
				pyramid.set_level_min(zoom_min);
			}
			if let Some(zoom_max) = zoom.1 {
				pyramid.set_level_max(zoom_max);
			}
			metadata.set_tile_pyramid(pyramid);
		}

		Ok(Self {
			source,
			metadata,
			tilejson,
		})
	}
}

/// Resolves the `X` / `X_file` pair into one parsed document.
///
/// The inline half arrives already parsed — its type did that where the value
/// was decoded, so `check` reports a malformed document without building
/// anything (#260). The file half cannot: reading a file or a URL is I/O, which
/// `check` promises not to do, so it is read here and parsed by the same
/// `TryFrom`. A relative path is resolved against the VPL file. Providing both
/// halves is an error.
async fn load_json_arg<T>(
	inline: Option<T>,
	file: Option<FileLocation>,
	factory: &PipelineFactory,
	name: &str,
) -> Result<Option<T>>
where
	T: for<'a> TryFrom<&'a str, Error = anyhow::Error> + Send,
{
	match (inline, file) {
		(Some(_), Some(_)) => bail!("'{name}' and '{name}_file' are mutually exclusive; provide only one"),
		(Some(value), None) => Ok(Some(value)),
		(None, Some(location)) => {
			let content = location
				.read_to_string(factory)
				.await
				.with_context(|| format!("reading '{name}_file' from {location}"))?;
			let parsed = T::try_from(content.as_str()).with_context(|| format!("parsing '{name}_file'"))?;
			Ok(Some(parsed))
		}
		(None, None) => Ok(None),
	}
}

#[async_trait]
impl TileSource for Operation {
	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_processor("meta_update", self.source.source_type())
	}

	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	async fn tile_pyramid(&self) -> Result<Arc<TilePyramid>> {
		match self.metadata.tile_pyramid() {
			Some(pyramid) => Ok(pyramid),
			None => self.source.tile_pyramid().await,
		}
	}

	async fn prepare(&self, plan: &ReadPlan) -> Result<()> {
		let clipped = plan.map_boxes(|bbox| self.metadata.intersection_bbox(&bbox));
		self.source.prepare(&clipped).await
	}

	#[context("Failed to get tile stream for bbox: {:?}", bbox)]
	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("meta_update::tile_stream {bbox:?}");
		self.source.tile_stream(self.metadata.intersection_bbox(&bbox)).await
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		self
			.source
			.tile_coord_stream(self.metadata.intersection_bbox(&bbox))
			.await
	}
}

crate::operations::macros::define_transform_factory!("meta_update", Args, Operation);

#[cfg(test)]
mod tests {
	use approx::assert_relative_eq;
	use assert_fs::prelude::*;

	use super::*;
	use crate::PipelineFactory;

	fn get_str(o: &TileJSON, k: &str) -> Option<String> {
		o.as_object().string(k).ok().flatten()
	}
	fn get_num(o: &TileJSON, k: &str) -> Option<f64> {
		o.as_object().number(k).ok().flatten()
	}

	/// Escapes a path for embedding inside a VPL double-quoted string. The VPL
	/// parser treats `\` and `"` as escapes, so Windows paths (which contain
	/// backslashes) must be escaped or parsing fails.
	fn vpl_quote(path: &std::path::Path) -> String {
		path.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"")
	}

	/// A zoom range narrowed by `meta_update` used to be undone by the next
	/// operation, which derives the range from the pyramid again. The pyramid
	/// and the streams now follow the override.
	#[tokio::test]
	async fn a_narrowed_zoom_range_survives_the_next_operation() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				r#"from_debug format=mvt | filter level_max=8
                 | meta_update tilejson_update="{\"minzoom\":3,\"maxzoom\":5}"
                 | vector_filter_layers filter=none"#,
			)
			.await?;

		assert_eq!(op.tilejson().zoom_min(), Some(3));
		assert_eq!(op.tilejson().zoom_max(), Some(5));
		let pyramid = op.tile_pyramid().await?;
		assert_eq!((pyramid.level_min(), pyramid.level_max()), (Some(3), Some(5)));
		assert_eq!(op.tile_stream(TileBBox::new_full(6)?).await?.to_vec().await.len(), 0);
		assert_eq!(op.tile_stream(TileBBox::new_full(2)?).await?.to_vec().await.len(), 0);
		assert_eq!(op.tile_stream(TileBBox::new_full(3)?).await?.to_vec().await.len(), 64);
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_sets_fields_and_preserves_others() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt \
                 | filter bbox=[0,0,10,10] level_min=2 level_max=7 \
                 | meta_update name=\"Test Layer\" description=\"My desc\" attribution=\"CC-BY\" \
                   bounds=[-10,-5,10,5] center=[1.5,2.5,8] fillzoom=12 legend=\"My legend\" \
                   schema=\"shortbread@1.0\"",
			)
			.await?;

		let tj = op.tilejson();

		// Updated keys are present
		assert_eq!(get_str(tj, "name").as_deref(), Some("Test Layer"));
		assert_eq!(get_str(tj, "description").as_deref(), Some("My desc"));
		assert_eq!(get_str(tj, "attribution").as_deref(), Some("CC-BY"));
		assert_eq!(get_num(tj, "fillzoom"), Some(12.0));
		assert_eq!(get_str(tj, "legend").as_deref(), Some("My legend"));

		// Bounds
		assert_eq!(tj.bounds.unwrap().as_tuple(), (-10.0, -5.0, 10.0, 5.0));

		// Center
		let center = tj.center.unwrap();
		assert_relative_eq!(center.0, 1.5);
		assert_relative_eq!(center.1, 2.5);
		assert_eq!(center.2, 8);

		// Tile Content was parsed into typed field
		assert_eq!(tj.tile_schema, Some(TileSchema::try_from("shortbread@1.0")?));

		// Pre-existing zooms from the filter should remain intact
		assert_relative_eq!(tj.as_object().number("minzoom")?.unwrap(), 2.0);
		assert_relative_eq!(tj.as_object().number("maxzoom")?.unwrap(), 7.0);
		Ok(())
	}

	/// Both ways of naming a schema take one this version does not know, which
	/// lets a dataset declare it before versatiles has heard of it.
	#[rstest::rstest]
	#[case(r#"schema="acme/hillshade@1.0""#)]
	#[case(r#"tilejson="{\"tilejson\":\"3.0.0\",\"tile_schema\":\"acme/hillshade@1.0\"}""#)]
	#[tokio::test]
	async fn a_schema_this_version_does_not_know_is_set(#[case] args: &str) -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!("from_debug format=mvt | meta_update {args}"))
			.await?;
		assert_eq!(
			op.tilejson().tile_schema.as_ref().map(TileSchema::as_str),
			Some("acme/hillshade@1.0")
		);
		Ok(())
	}

	#[tokio::test]
	async fn a_malformed_schema_is_refused_by_check_and_build_alike() {
		let factory = PipelineFactory::new_dummy();
		let vpl = r#"from_debug format=mvt | meta_update schema="Not A Schema""#;
		let error = factory.operation_from_vpl(vpl).await.unwrap_err();
		assert!(format!("{error:#}").contains("Invalid tile schema"), "{error:#}");

		let problems = factory.check(&crate::vpl::parse_vpl(vpl).unwrap());
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert!(problems[0].message.contains("does not accept"), "{problems:?}");

		// `check` goes by the parser and not by the list of values it shows.
		let well_formed = r#"from_debug format=mvt | meta_update schema="acme/hillshade@1.0""#;
		let problems = factory.check(&crate::vpl::parse_vpl(well_formed).unwrap());
		assert!(problems.is_empty(), "{problems:?}");
	}

	/// Heights stay heights under a name this version does not know: what goes
	/// by the schema still refuses to treat them as colours or encode them
	/// with loss.
	#[rstest::rstest]
	#[case("raster_overscale", "cannot upscale tiles of the schema 'dem/future'")]
	#[case("raster_format format=jpg", "cannot encode elevation tiles ('dem/future')")]
	#[tokio::test]
	async fn an_elevation_schema_this_version_does_not_know_keeps_its_protection(
		#[case] operation: &str,
		#[case] reason: &str,
	) {
		let factory = PipelineFactory::new_dummy();
		let vpl = format!(r#"from_debug format=png | meta_update schema="dem/future" | {operation}"#);
		let error = factory.operation_from_vpl(&vpl).await.unwrap_err();
		assert!(format!("{error:#}").contains(reason), "{error:#}");
	}

	#[tokio::test]
	async fn test_meta_update_uses_tilejson_as_basis() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | meta_update \
				 tilejson='{\"tilejson\":\"3.0.0\",\"name\":\"Base\",\"attribution\":\"Base attr\"}' \
				 name=\"Override\"",
			)
			.await?;

		let tj = op.tilejson();
		// `name` from the basis is overridden by the explicit parameter ...
		assert_eq!(get_str(tj, "name").as_deref(), Some("Override"));
		// ... while other fields from the basis survive.
		assert_eq!(get_str(tj, "attribution").as_deref(), Some("Base attr"));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_overlays_tilejson_update() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | meta_update \
				 tilejson='{\"tilejson\":\"3.0.0\",\"name\":\"Base\",\"attribution\":\"Base attr\"}' \
				 tilejson_update='{\"name\":\"Updated\",\"description\":\"Added\"}' \
				 attribution=\"Final attr\"",
			)
			.await?;

		let tj = op.tilejson();
		// Overlaid field wins over the basis ...
		assert_eq!(get_str(tj, "name").as_deref(), Some("Updated"));
		// ... a new field from the overlay is added ...
		assert_eq!(get_str(tj, "description").as_deref(), Some("Added"));
		// ... a basis field not touched by the overlay survives ...
		// (here it is also overridden by the explicit `attribution` parameter, which wins last)
		assert_eq!(get_str(tj, "attribution").as_deref(), Some("Final attr"));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_tilejson_update_keeps_source_fields() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		// Without `tilejson=`, the overlay is applied onto the source's TileJSON.
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | filter bbox=[0,0,10,10] level_min=2 level_max=7 \
				 | meta_update tilejson_update='{\"name\":\"Just the name\"}'",
			)
			.await?;

		let tj = op.tilejson();
		assert_eq!(get_str(tj, "name").as_deref(), Some("Just the name"));
		// The source-derived zoom range survives because the update does not
		// mention it. An update that *does* mention it replaces it — see
		// `test_meta_update_can_narrow_the_zoom_range`.
		assert_relative_eq!(tj.as_object().number("minzoom")?.unwrap(), 2.0);
		assert_relative_eq!(tj.as_object().number("maxzoom")?.unwrap(), 7.0);
		Ok(())
	}

	/// `tilejson_update` replaces a value rather than appending to it.
	///
	/// This went through `TileJSON::merge`, which combines `description` so no
	/// peer's text is lost — right for merging two tilesets, wrong for an
	/// update, which produced "source description\nnew description" against
	/// this operation's own documentation.
	#[tokio::test]
	async fn test_meta_update_replaces_description_rather_than_appending() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | meta_update \
				 tilejson='{\"tilejson\":\"3.0.0\",\"description\":\"old\",\"attribution\":\"old attr\"}' \
				 tilejson_update='{\"description\":\"new\",\"attribution\":\"new attr\"}'",
			)
			.await?;

		let tj = op.tilejson();
		assert_eq!(get_str(tj, "description").as_deref(), Some("new"));
		assert_eq!(get_str(tj, "attribution").as_deref(), Some("new attr"));
		Ok(())
	}

	/// An update that can only widen a range is not an override. Through
	/// `merge` the zoom range took the union, so `tilejson_update` could never
	/// narrow it.
	#[tokio::test]
	async fn test_meta_update_can_narrow_the_zoom_range() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | filter bbox=[0,0,10,10] level_min=2 level_max=7 \
				 | meta_update tilejson_update='{\"minzoom\":4,\"maxzoom\":5}'",
			)
			.await?;

		let tj = op.tilejson();
		assert_relative_eq!(tj.as_object().number("minzoom")?.unwrap(), 4.0);
		assert_relative_eq!(tj.as_object().number("maxzoom")?.unwrap(), 5.0);
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_rejects_malformed_tilejson_update() {
		let factory = PipelineFactory::new_dummy();
		let err = factory
			.operation_from_vpl("from_debug format=mvt | meta_update tilejson_update='{not valid'")
			.await
			.unwrap_err();
		// Refused where the value is decoded now, not when the document is merged.
		assert!(
			format!("{err:#}").contains("the parameter 'tilejson_update' has an invalid value"),
			"got: {err:#}"
		);
	}

	#[tokio::test]
	async fn test_meta_update_rejects_malformed_tilejson() {
		let factory = PipelineFactory::new_dummy();
		let err = factory
			.operation_from_vpl("from_debug format=mvt | meta_update tilejson='{not valid'")
			.await
			.unwrap_err();
		assert!(
			format!("{err:#}").contains("the parameter 'tilejson' has an invalid value"),
			"got: {err:#}"
		);
	}

	#[tokio::test]
	async fn test_meta_update_sets_vector_layers_from_json() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(
				"from_debug format=mvt | meta_update \
				 vector_layers='[{\"id\":\"place_labels\",\"minzoom\":0,\"maxzoom\":14,\
				 \"fields\":{\"name\":\"String\",\"population\":\"Number\"}}]'",
			)
			.await?;

		let layers = &op.tilejson().vector_layers;
		let place_labels = layers.find("place_labels").expect("place_labels should be set");
		assert_eq!(place_labels.fields.get("name").map(String::as_str), Some("String"));
		assert_eq!(
			place_labels.fields.get("population").map(String::as_str),
			Some("Number")
		);
		assert_eq!(place_labels.minzoom, Some(0));
		assert_eq!(place_labels.maxzoom, Some(14));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_rejects_malformed_json() {
		let factory = PipelineFactory::new_dummy();
		let err = factory
			.operation_from_vpl("from_debug format=mvt | meta_update vector_layers='[{not valid json'")
			.await
			.unwrap_err();
		assert!(
			format!("{err:#}").contains("the parameter 'vector_layers' has an invalid value"),
			"got: {err:#}"
		);
	}

	#[tokio::test]
	async fn test_meta_update_rejects_invalid_vector_layers() {
		let factory = PipelineFactory::new_dummy();
		// Structurally valid JSON, but a layer entry is missing the required `id`.
		let err = factory
			.operation_from_vpl("from_debug format=mvt | meta_update vector_layers='[{\"fields\":{}}]'")
			.await
			.unwrap_err();
		// The structure is the type's business too, not just the JSON syntax.
		assert!(format!("{err:#}").contains("missing `id`"), "got: {err:#}");
	}

	#[tokio::test]
	async fn test_meta_update_reads_tilejson_from_file() -> Result<()> {
		let dir = assert_fs::TempDir::new()?;
		let file = dir.child("base.tilejson.json");
		file.write_str(r#"{"tilejson":"3.0.0","name":"Base","attribution":"Base attr"}"#)?;
		let path = vpl_quote(file.path());

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=mvt | meta_update tilejson_file=\"{path}\" name=\"Override\""
			))
			.await?;

		let tj = op.tilejson();
		// Basis loaded from the file, scalar parameter still overrides it.
		assert_eq!(get_str(tj, "name").as_deref(), Some("Override"));
		assert_eq!(get_str(tj, "attribution").as_deref(), Some("Base attr"));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_reads_tilejson_update_and_vector_layers_from_files() -> Result<()> {
		let dir = assert_fs::TempDir::new()?;
		let update = dir.child("update.json");
		update.write_str(r#"{"name":"Updated","description":"Added"}"#)?;
		let layers = dir.child("layers.json");
		layers.write_str(r#"[{"id":"place_labels","minzoom":0,"maxzoom":14,"fields":{"name":"String"}}]"#)?;

		let factory = PipelineFactory::new_dummy();
		let op = factory
			.operation_from_vpl(&format!(
				"from_debug format=mvt | meta_update tilejson_update_file=\"{}\" vector_layers_file=\"{}\"",
				vpl_quote(update.path()),
				vpl_quote(layers.path()),
			))
			.await?;

		let tj = op.tilejson();
		assert_eq!(get_str(tj, "name").as_deref(), Some("Updated"));
		assert_eq!(get_str(tj, "description").as_deref(), Some("Added"));
		let place_labels = tj.vector_layers.find("place_labels").expect("place_labels set");
		assert_eq!(place_labels.fields.get("name").map(String::as_str), Some("String"));
		assert_eq!(place_labels.maxzoom, Some(14));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_rejects_inline_and_file_together() {
		let factory = PipelineFactory::new_dummy();
		let err = factory
			.operation_from_vpl(
				"from_debug format=mvt | meta_update \
				 tilejson='{\"tilejson\":\"3.0.0\"}' tilejson_file=\"some.json\"",
			)
			.await
			.unwrap_err();
		assert!(
			format!("{err:#}").contains("'tilejson' and 'tilejson_file' are mutually exclusive"),
			"got: {err:#}"
		);
	}

	#[tokio::test]
	async fn test_meta_update_reads_a_file_from_a_url() -> Result<()> {
		let base =
			crate::helpers::test_server::serve_files(vec![("/update.json", br#"{"name":"from a URL"}"#.to_vec())]).await;
		let op = PipelineFactory::new_dummy()
			.operation_from_vpl(&format!(
				"from_debug format=mvt | meta_update tilejson_update_file=\"{base}/update.json\""
			))
			.await?;
		assert_eq!(get_str(op.tilejson(), "name").as_deref(), Some("from a URL"));
		Ok(())
	}

	#[tokio::test]
	async fn test_meta_update_reports_missing_file() {
		let factory = PipelineFactory::new_dummy();
		let err = factory
			.operation_from_vpl("from_debug format=mvt | meta_update tilejson_file=\"does-not-exist.json\"")
			.await
			.unwrap_err();
		assert!(format!("{err:#}").contains("reading 'tilejson_file'"), "got: {err:#}");
	}

	#[tokio::test]
	async fn test_meta_update_is_noop_when_no_args() -> Result<()> {
		let factory = PipelineFactory::new_dummy();
		let op1 = factory
			.operation_from_vpl("from_debug format=mvt | filter bbox=[-5,-5,5,5] level_min=1 level_max=4")
			.await?;
		let op2 = factory
			.operation_from_vpl("from_debug format=mvt | filter bbox=[-5,-5,5,5] level_min=1 level_max=4 | meta_update")
			.await?;

		let t1 = op1.tilejson().clone();
		let t2 = op2.tilejson().clone();

		// With no args, the operation should not alter TileJSON
		assert_eq!(t1, t2);
		Ok(())
	}
}
