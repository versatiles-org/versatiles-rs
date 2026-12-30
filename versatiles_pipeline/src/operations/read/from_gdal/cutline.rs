use std::path::Path;

use anyhow::{Context, Result, bail};
use gdal::{
	GeoTransform, GeoTransformEx,
	spatial_ref::SpatialRef,
	vector::{Geometry, LayerAccess, OGRwkbGeometryType, geometry_type_flatten, geometry_type_to_name},
};
use versatiles_core::GeoBBox;

use super::{geographic_for, get_spatial_ref};

/// A cutline polygon that clips GDAL warp output.
///
/// Stores the geometry as WKT, which is `Send + Sync` and is what the `CUTLINE`
/// warp option takes, rather than as an OGR `Geometry`, which is not `Send`.
#[derive(Clone, Debug)]
pub struct Cutline {
	/// WKT in the pixel and line coordinates of the source dataset, which is
	/// what GDAL expects of the `CUTLINE` warp option.
	wkt_in_source_pixels: String,
	/// Bounding box of the cutline in WGS84.
	bbox_wgs84: GeoBBox,
}

impl Cutline {
	/// Build a `Cutline` from a GeoJSON file.
	///
	/// All features from the first layer are unioned into a single polygon,
	/// the WGS84 bounding box is computed, and the geometry is transformed
	/// into the pixel and line coordinates of the source dataset, given by
	/// its spatial reference and geotransform.
	pub fn from_geojson(path: &Path, source_srs: &SpatialRef, source_geo_transform: &GeoTransform) -> Result<Cutline> {
		let ds = gdal::Dataset::open(path).with_context(|| format!("failed to open cutline file: {path:?}"))?;
		let mut layer = ds.layer(0).context("cutline file has no layers")?;

		// Union all feature geometries into one
		let mut result: Option<Geometry> = None;
		for feature in layer.features() {
			if let Some(geom) = feature.geometry() {
				result = Some(match result {
					None => geom.clone(),
					Some(existing) => existing.union(geom).context("failed to union cutline geometries")?,
				});
			}
		}
		let geom = result.context("cutline file contains no geometries")?;

		// Compute WGS84 bounding box
		let wgs84 = get_spatial_ref(4326)?;
		let geom_wgs84 = geom.transform_to(&wgs84)?;
		let env = geom_wgs84.envelope();
		let bbox_wgs84 = GeoBBox::new_normalized(env.MinX, env.MinY, env.MaxX, env.MaxY);

		// Transform to the source dataset's SRS, on the same way as its pixels, then
		// to its pixels, and export as WKT
		let mut geom_src = geom_wgs84;
		geom_src.set_spatial_ref(geographic_for(source_srs)?);
		let geom_src = geom_src.transform_to(source_srs)?;
		let to_pixels = source_geo_transform
			.invert()
			.context("the geotransform of the dataset can't be inverted")?;
		let wkt_in_source_pixels = polygons_in_pixels(&geom_src, &to_pixels)?
			.wkt()
			.context("failed to export cutline geometry to WKT")?;

		Ok(Cutline {
			wkt_in_source_pixels,
			bbox_wgs84,
		})
	}

	/// Bounding box of the cutline in WGS84.
	pub fn bbox_wgs84(&self) -> &GeoBBox {
		&self.bbox_wgs84
	}

	/// The cutline as WKT in the pixel and line coordinates of the source
	/// dataset, for the `CUTLINE` warp option.
	pub fn wkt_in_source_pixels(&self) -> &str {
		&self.wkt_in_source_pixels
	}

	/// The same for a dataset that holds a part of the source, whose pixel and
	/// line coordinates result from `from_source_pixels`.
	pub fn wkt_in_window_pixels(&self, from_source_pixels: &GeoTransform) -> Result<String> {
		let geom = Geometry::from_wkt(&self.wkt_in_source_pixels)?;
		polygons_in_pixels(&geom, from_source_pixels)?
			.wkt()
			.context("failed to export cutline geometry to WKT")
	}
}

/// Returns `geom`, a polygon or multipolygon, with every vertex moved by
/// `to_pixels`, which turns georeferenced coordinates into pixel and line
/// coordinates. Errors for any other type of geometry, since a cutline must
/// enclose an area.
fn polygons_in_pixels(geom: &Geometry, to_pixels: &GeoTransform) -> Result<Geometry> {
	use OGRwkbGeometryType::{wkbLinearRing, wkbMultiPolygon, wkbPolygon};

	let geometry_type = geometry_type_flatten(geom.geometry_type());
	if geometry_type == wkbMultiPolygon {
		let mut out = Geometry::empty(wkbMultiPolygon)?;
		for index in 0..geom.geometry_count() {
			out.add_geometry(polygons_in_pixels(&geom.get_geometry(index), to_pixels)?)?;
		}
		Ok(out)
	} else if geometry_type == wkbPolygon {
		let mut out = Geometry::empty(wkbPolygon)?;
		let mut points = Vec::new();
		for index in 0..geom.geometry_count() {
			let mut ring = Geometry::empty(wkbLinearRing)?;
			points.clear();
			geom.get_geometry(index).get_points(&mut points);
			for &(x, y, _) in &points {
				ring.add_point_2d(to_pixels.apply(x, y));
			}
			out.add_geometry(ring)?;
		}
		Ok(out)
	} else {
		bail!(
			"a cutline must consist of polygons, not of {}",
			geometry_type_to_name(geometry_type)
		)
	}
}

#[cfg(test)]
mod tests {
	use assert_fs::NamedTempFile;

	use super::*;

	/// 0.1° pixels, with the top-left corner at 0° E, 60° N.
	const DEGREES: GeoTransform = [0.0, 0.1, 0.0, 60.0, 0.0, -0.1];

	/// Reads the WKT of `cutline` back as vertices, one list per ring.
	fn rings(cutline: &Cutline) -> Vec<Vec<(f64, f64)>> {
		fn collect(geom: &Geometry, out: &mut Vec<Vec<(f64, f64)>>) {
			if geom.geometry_count() == 0 {
				let mut points = Vec::new();
				geom.get_points(&mut points);
				out.push(
					points
						.into_iter()
						.map(|(x, y, _)| ((x * 1000.0).round() / 1000.0, (y * 1000.0).round() / 1000.0))
						.collect(),
				);
			}
			for index in 0..geom.geometry_count() {
				collect(&geom.get_geometry(index), out);
			}
		}
		let mut out = Vec::new();
		collect(&Geometry::from_wkt(cutline.wkt_in_source_pixels()).unwrap(), &mut out);
		out
	}

	fn write_geojson(content: &str) -> NamedTempFile {
		let f = NamedTempFile::new("cutline.geojson").unwrap();
		std::fs::write(f.path(), content).unwrap();
		f
	}

	#[test]
	fn test_from_geojson_simple_polygon() {
		let geojson = r#"{
			"type": "FeatureCollection",
			"features": [{
				"type": "Feature",
				"geometry": {
					"type": "Polygon",
					"coordinates": [[[10.0, 48.0], [15.0, 48.0], [15.0, 52.0], [10.0, 52.0], [10.0, 48.0]]]
				},
				"properties": {}
			}]
		}"#;
		let f = write_geojson(geojson);
		let srs = get_spatial_ref(4326).unwrap();
		let cutline = Cutline::from_geojson(f.path(), &srs, &DEGREES).unwrap();

		let bbox = cutline.bbox_wgs84();
		assert!((bbox.x_min - 10.0).abs() < 0.001);
		assert!((bbox.y_min - 48.0).abs() < 0.001);
		assert!((bbox.x_max - 15.0).abs() < 0.001);
		assert!((bbox.y_max - 52.0).abs() < 0.001);
	}

	#[test]
	fn test_from_geojson_multiple_features() {
		let geojson = r#"{
			"type": "FeatureCollection",
			"features": [
				{
					"type": "Feature",
					"geometry": {
						"type": "Polygon",
						"coordinates": [[[5.0, 45.0], [10.0, 45.0], [10.0, 50.0], [5.0, 50.0], [5.0, 45.0]]]
					},
					"properties": {}
				},
				{
					"type": "Feature",
					"geometry": {
						"type": "Polygon",
						"coordinates": [[[8.0, 48.0], [15.0, 48.0], [15.0, 55.0], [8.0, 55.0], [8.0, 48.0]]]
					},
					"properties": {}
				}
			]
		}"#;
		let f = write_geojson(geojson);
		let srs = get_spatial_ref(4326).unwrap();
		let cutline = Cutline::from_geojson(f.path(), &srs, &DEGREES).unwrap();

		let bbox = cutline.bbox_wgs84();
		// Union of the two polygons: x=[5,15], y=[45,55]
		assert!((bbox.x_min - 5.0).abs() < 0.001);
		assert!((bbox.y_min - 45.0).abs() < 0.001);
		assert!((bbox.x_max - 15.0).abs() < 0.001);
		assert!((bbox.y_max - 55.0).abs() < 0.001);
	}

	/// GDAL takes the `CUTLINE` warp option in the pixels of the source, not in
	/// its coordinates.
	#[test]
	fn the_wkt_is_in_source_pixels() {
		let f = write_geojson(
			r#"{"type": "Polygon", "coordinates": [[[10.0, 48.0], [15.0, 48.0], [15.0, 52.0], [10.0, 52.0], [10.0, 48.0]]]}"#,
		);
		let cutline = Cutline::from_geojson(f.path(), &get_spatial_ref(4326).unwrap(), &DEGREES).unwrap();
		assert_eq!(
			rings(&cutline),
			[[
				(100.0, 120.0),
				(150.0, 120.0),
				(150.0, 80.0),
				(100.0, 80.0),
				(100.0, 120.0)
			]]
		);
	}

	/// The cutline is moved into the SRS of the source first, then into its pixels.
	#[test]
	fn the_wkt_is_in_the_pixels_of_a_projected_source() {
		let f =
			write_geojson(r#"{"type": "Polygon", "coordinates": [[[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 0.0]]]}"#);
		// 1 km pixels, with the top-left corner at 0 m, 2000 km in Web Mercator.
		let geo_transform = [0.0, 1000.0, 0.0, 2_000_000.0, 0.0, -1000.0];
		let cutline = Cutline::from_geojson(f.path(), &get_spatial_ref(3857).unwrap(), &geo_transform).unwrap();
		// 10° is 1113.195 km in both directions at the equator, and 1118.890 km north.
		assert_eq!(
			rings(&cutline),
			[[(0.0, 2000.0), (1113.195, 2000.0), (1113.195, 881.11), (0.0, 2000.0)]]
		);
	}

	/// Holes and separate parts stay what they are.
	#[test]
	fn holes_and_parts_are_kept() {
		let f = write_geojson(
			r#"{"type": "MultiPolygon", "coordinates": [
				[[[10.0, 40.0], [20.0, 40.0], [20.0, 50.0], [10.0, 40.0]], [[15.0, 42.0], [18.0, 42.0], [18.0, 45.0], [15.0, 42.0]]],
				[[[30.0, 40.0], [31.0, 40.0], [31.0, 41.0], [30.0, 40.0]]]
			]}"#,
		);
		let cutline = Cutline::from_geojson(f.path(), &get_spatial_ref(4326).unwrap(), &DEGREES).unwrap();
		assert!(
			cutline.wkt_in_source_pixels().starts_with("MULTIPOLYGON"),
			"{}",
			cutline.wkt_in_source_pixels()
		);
		assert_eq!(rings(&cutline).iter().map(Vec::len).collect::<Vec<_>>(), [4, 4, 4]);
	}

	#[test]
	fn a_line_is_no_cutline() {
		let f = write_geojson(r#"{"type": "LineString", "coordinates": [[10.0, 48.0], [15.0, 52.0]]}"#);
		let error = Cutline::from_geojson(f.path(), &get_spatial_ref(4326).unwrap(), &DEGREES).unwrap_err();
		assert_eq!(
			error.to_string(),
			"a cutline must consist of polygons, not of Line String"
		);
	}

	#[test]
	fn test_empty_geojson_fails() {
		let geojson = r#"{
			"type": "FeatureCollection",
			"features": []
		}"#;
		let f = write_geojson(geojson);
		let srs = get_spatial_ref(4326).unwrap();
		let result = Cutline::from_geojson(f.path(), &srs, &DEGREES);
		assert!(result.is_err());
	}

	#[test]
	fn test_cutline_is_send_sync() {
		fn assert_send_sync<T: Send + Sync>() {}
		assert_send_sync::<Cutline>();
	}
}
