use std::{ffi::CStr, ptr::null_mut, sync::LazyLock};

use anyhow::Result;
use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use versatiles_derive::context;

#[context("Failed to get spatial reference for EPSG: {epsg}")]
pub fn get_spatial_ref(epsg: u32) -> Result<SpatialRef> {
	let mut srs = SpatialRef::from_epsg(epsg).map_err(|e| anyhow::anyhow!("Failed to get spatial reference: {e}"))?;
	srs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
	Ok(srs)
}

/// Web Mercator with ETRS89 in place of WGS 84. The coordinates are the same
/// numbers as in EPSG:3857.
///
/// The definition takes a detour, because GDAL replaces everything that is
/// called "Pseudo-Mercator" with the version for WGS 84. "Mercator (Spherical)"
/// is the same formula, but PROJ calculates it for a sphere with the polar
/// radius. The unit makes up for that: it is the polar divided by the
/// equatorial radius, so that the numbers come out as with the latter.
///
/// ETRS89 has to be an ensemble, as in the EPSG database: as a single datum,
/// PROJ misses the conversions to its versions, such as the best one of Hungary.
const MERCATOR_ON_ETRS89: &str = r#"PROJCRS["ETRS89 / Web Mercator",
	BASEGEOGCRS["ETRS89",
		ENSEMBLE["European Terrestrial Reference System 1989 ensemble",
			MEMBER["European Terrestrial Reference Frame 1989"],
			MEMBER["European Terrestrial Reference Frame 2000"],
			ELLIPSOID["GRS 1980",6378137,298.257222101,LENGTHUNIT["metre",1]],
			ENSEMBLEACCURACY[0.1]],
		PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],
		ID["EPSG",4258]],
	CONVERSION["Mercator on a sphere",
		METHOD["Mercator (Spherical)",ID["EPSG",1026]],
		PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],
		PARAMETER["Longitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],
		PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],
		PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],
	CS[Cartesian,2],
		AXIS["easting",east,ORDER[1],LENGTHUNIT["Web Mercator metre",0.9966471893188177]],
		AXIS["northing",north,ORDER[2],LENGTHUNIT["Web Mercator metre",0.9966471893188177]]]"#;

/// Whether the installed PROJ gives [`MERCATOR_ON_ETRS89`] the coordinates of
/// Web Mercator. The radius of the sphere is up to PROJ, so this isn't taken for
/// granted.
static ETRS89_WORKS: LazyLock<bool> = LazyLock::new(|| {
	let works = || -> Result<bool> {
		let convert = |from: u32, to: &SpatialRef| -> Result<[f64; 2]> {
			let (mut x, mut y) = ([10.0], [50.0]);
			CoordTransform::new(&get_spatial_ref(from)?, to)?.transform_coords(&mut x, &mut y, &mut [])?;
			Ok([x[0], y[0]])
		};
		let expected = convert(4326, &get_spatial_ref(3857)?)?;
		let actual = convert(4258, &mercator_on_etrs89()?)?;
		Ok(expected.iter().zip(actual).all(|(a, b)| (a - b).abs() < 1e-3))
	};
	let works = works().unwrap_or(false);
	if !works {
		log::warn!("this version of PROJ can't convert through ETRS89, so positions in Europe can be off by some metres");
	}
	works
});

fn mercator_on_etrs89() -> Result<SpatialRef> {
	let mut srs = SpatialRef::from_wkt(MERCATOR_ON_ETRS89)?;
	srs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
	Ok(srs)
}

/// Whether coordinates in `source` should be converted through ETRS89.
///
/// The most accurate conversions of the older European systems lead to ETRS89.
/// PROJ doesn't consider them when it is asked for WGS 84, and takes less
/// accurate ones that lead there directly: in Austria, they are off by up to
/// 0.9 m. ETRS89 and WGS 84 are then taken as equal, as is common for maps.
pub fn goes_through_etrs89(source: &SpatialRef) -> bool {
	/// Lisbon 1890 and FD54 of the Faroe Islands: the only ones for which EPSG
	/// has a better conversion to WGS 84 than to ETRS89.
	const EXCEPTIONS: [i32; 2] = [4666, 4741];

	let by_code = |srs: &SpatialRef| {
		let code = u32::try_from(srs.auth_code().ok()?).ok()?;
		get_spatial_ref(code).ok()?.area_of_use()
	};
	let geographic = source.geog_cs().ok();
	// A definition that comes from a file often lacks the area.
	let area = source
		.area_of_use()
		.or_else(|| by_code(source))
		.or_else(|| by_code(geographic.as_ref()?));

	// The area of ETRS89, rounded up. West is greater than east for areas across
	// the antimeridian.
	area.is_some_and(|area| {
		area.west_lon_degree >= -17.0
			&& area.west_lon_degree < area.east_lon_degree
			&& area.east_lon_degree <= 41.0
			&& area.south_lat_degree >= 32.0
			&& area.north_lat_degree <= 85.0
	}) && !geographic
		.and_then(|srs| srs.auth_code().ok())
		.is_some_and(|code| EXCEPTIONS.contains(&code))
		&& *ETRS89_WORKS
}

/// Web Mercator as the target for coordinates in `source`, defined so that the
/// conversion is as accurate as possible. Use it in place of EPSG:3857.
#[context("Failed to get Web Mercator for a spatial reference")]
pub fn web_mercator_for(source: &SpatialRef) -> Result<SpatialRef> {
	if goes_through_etrs89(source) {
		mercator_on_etrs89()
	} else {
		get_spatial_ref(3857)
	}
}

/// Longitude and latitude that match [`web_mercator_for`]. Use it in place of
/// EPSG:4326 to convert to or from `source`.
pub fn geographic_for(source: &SpatialRef) -> Result<SpatialRef> {
	get_spatial_ref(if goes_through_etrs89(source) { 4258 } else { 4326 })
}

/// The name of the file that PROJ lacks for the most accurate conversion of the
/// point `x`, `y` from `source` to Web Mercator.
///
/// PROJ itself takes a less accurate conversion then, and doesn't say so.
#[expect(
	unsafe_code,
	reason = "the `gdal` crate has no `OnlyBest` option; the handles are owned by this function and destroyed on every path"
)]
pub fn missing_grid(source: &SpatialRef, x: f64, y: f64) -> Option<String> {
	use gdal_sys::{
		CPLErrorReset, CPLGetLastErrorMsg, CPLPopErrorHandler, CPLPushErrorHandler, CPLQuietErrorHandler,
		OCTCoordinateTransformationOptionsSetOnlyBest, OCTDestroyCoordinateTransformation,
		OCTDestroyCoordinateTransformationOptions, OCTNewCoordinateTransformationEx,
		OCTNewCoordinateTransformationOptions, OCTTransform,
	};

	let target = web_mercator_for(source).ok()?;
	let (mut x, mut y) = (x, y);
	// The messages belong to the current thread, and nothing here awaits.
	let message = unsafe {
		CPLPushErrorHandler(Some(CPLQuietErrorHandler));
		CPLErrorReset();
		let options = OCTNewCoordinateTransformationOptions();
		OCTCoordinateTransformationOptionsSetOnlyBest(options, true);
		let transform = OCTNewCoordinateTransformationEx(source.to_c_hsrs(), target.to_c_hsrs(), options);
		if !transform.is_null() {
			OCTTransform(transform, 1, &raw mut x, &raw mut y, null_mut());
			OCTDestroyCoordinateTransformation(transform);
		}
		OCTDestroyCoordinateTransformationOptions(options);
		let message = CPLGetLastErrorMsg();
		let message = (!message.is_null()).then(|| CStr::from_ptr(message).to_string_lossy().into_owned());
		CPLErrorReset();
		CPLPopErrorHandler();
		message
	};
	grid_in_message(&message?)
}

/// Finds the file name in `… Grid uk_os_OSTN15.tif is not available. …`.
fn grid_in_message(message: &str) -> Option<String> {
	let (before, _) = message.split_once(" is not available")?;
	let (_, name) = before.rsplit_once("Grid ")?;
	Some(name.to_string())
}

#[cfg(test)]
mod tests {
	use anyhow::Result;
	use gdal::spatial_ref::{CoordTransform, SpatialRef};
	use rstest::rstest;
	use versatiles_core::EARTH_RADIUS;

	use super::*;

	// Reference values for (lon=10°, lat=50°) in EPSG:3857
	fn merc_x(lon_deg: f64) -> f64 {
		EARTH_RADIUS * lon_deg.to_radians()
	}
	fn merc_y(lat_deg: f64) -> f64 {
		let phi = lat_deg.to_radians();
		EARTH_RADIUS * ((std::f64::consts::FRAC_PI_4 + phi / 2.0).tan()).ln()
	}

	fn convert(source: &SpatialRef, target: &SpatialRef, point: [f64; 2]) -> Result<[f64; 2]> {
		let (mut x, mut y) = ([point[0]], [point[1]]);
		CoordTransform::new(source, target)?.transform_coords(&mut x, &mut y, &mut [])?;
		Ok([x[0], y[0]])
	}

	/// The conversion is the one that PROJ takes to ETRS89, with or without
	/// grids, and the numbers are those of Web Mercator.
	#[rstest]
	#[case::austria(31256, [0.0, 340_000.0])]
	#[case::netherlands(28992, [155_000.0, 463_000.0])]
	#[case::great_britain(27700, [600_000.0, 300_000.0])]
	#[case::hungary(23700, [460_000.0, 200_000.0])]
	#[case::germany(25832, [500_000.0, 5_700_000.0])]
	fn converts_through_etrs89(#[case] epsg: u32, #[case] point: [f64; 2]) -> Result<()> {
		let source = get_spatial_ref(epsg)?;
		assert_eq!(geographic_for(&source)?.auth_code()?, 4258);
		let [lon, lat] = convert(&source, &get_spatial_ref(4258)?, point)?;
		let [x, y] = convert(&source, &web_mercator_for(&source)?, point)?;
		assert!(
			(x - merc_x(lon)).abs() < 1e-3 && (y - merc_y(lat)).abs() < 1e-3,
			"{x}, {y} instead of {}, {}",
			merc_x(lon),
			merc_y(lat)
		);
		Ok(())
	}

	#[rstest]
	#[case::web_mercator(3857)]
	#[case::wgs84(4326)]
	#[case::wgs84_utm(32632)]
	#[case::usa(26918)]
	#[case::across_the_antimeridian(3338)]
	#[case::lisbon_1890(5017)]
	#[case::faroe_islands_1954(3144)]
	fn converts_directly(#[case] epsg: u32) -> Result<()> {
		let source = get_spatial_ref(epsg)?;
		assert_eq!(web_mercator_for(&source)?.auth_code()?, 3857);
		assert_eq!(geographic_for(&source)?.auth_code()?, 4326);
		Ok(())
	}

	/// The definition in a file has the code, but not always the area of use.
	#[test]
	fn recognises_a_definition_from_a_file() -> Result<()> {
		let source = SpatialRef::from_wkt(&get_spatial_ref(31256)?.to_wkt()?)?;
		assert_eq!(geographic_for(&source)?.auth_code()?, 4258);
		Ok(())
	}

	/// Whether the grid is installed depends on the computer, but nothing else
	/// may be reported.
	#[test]
	fn names_the_missing_grid() -> Result<()> {
		let grid = missing_grid(&get_spatial_ref(27700)?, 450_000.0, 90_000.0);
		assert!(grid.as_deref().is_none_or(|grid| grid.contains("OSTN15")), "{grid:?}");
		assert_eq!(missing_grid(&get_spatial_ref(25832)?, 500_000.0, 5_700_000.0), None);
		assert_eq!(missing_grid(&get_spatial_ref(4326)?, 10.0, 50.0), None);
		Ok(())
	}

	#[test]
	fn finds_the_grid_in_the_message_of_proj() {
		assert_eq!(
			grid_in_message(
				"PROJ: Attempt to use coordinate operation Inverse of RD + Amersfoort to ETRS89 (9) failed. \
				 Grid nl_nsgi_rdtrans2018.tif is not available. Consult https://proj.org/resource_files.html for guidance."
			)
			.as_deref(),
			Some("nl_nsgi_rdtrans2018.tif")
		);
		assert_eq!(grid_in_message("Point outside of projection domain"), None);
	}

	#[test]
	fn wgs84_to_mercator_axis_order_is_lonlat() -> Result<()> {
		let wgs84 = get_spatial_ref(4326)?; // Traditional GIS order enforced inside
		let merc = get_spatial_ref(3857)?;
		let ct = CoordTransform::new(&wgs84, &merc)?;

		let (lon, lat) = (10.0_f64, 50.0_f64);
		let mut coords = [lon, lat, 0.0];
		let (x_slice, rest) = coords.split_at_mut(1);
		let (y_slice, z_slice) = rest.split_at_mut(1);
		ct.transform_coords(x_slice, y_slice, z_slice)?;
		let (x, y) = (coords[0], coords[1]);

		let (x_exp, y_exp) = (merc_x(lon), merc_y(lat));
		assert!((x - x_exp).abs() < 5.0, "x mismatch: got {x}, want {x_exp}");
		assert!((y - y_exp).abs() < 5.0, "y mismatch: got {y}, want {y_exp}");
		Ok(())
	}

	#[test]
	fn roundtrip_wgs84_mercator() -> Result<()> {
		let wgs84 = get_spatial_ref(4326)?;
		let merc = get_spatial_ref(3857)?;
		let fwd = CoordTransform::new(&wgs84, &merc)?;
		let inv = CoordTransform::new(&merc, &wgs84)?;

		let (lon0, lat0) = (7.2_f64, 41.5_f64);
		let mut coords = [lon0, lat0, 0.0];
		let (x_slice, rest) = coords.split_at_mut(1);
		let (y_slice, z_slice) = rest.split_at_mut(1);
		fwd.transform_coords(x_slice, y_slice, z_slice)?;
		inv.transform_coords(x_slice, y_slice, z_slice)?;
		let (x, y) = (coords[0], coords[1]);

		assert!((x - lon0).abs() < 1e-8, "lon roundtrip mismatch: {x} vs {lon0}");
		assert!((y - lat0).abs() < 1e-8, "lat roundtrip mismatch: {y} vs {lat0}");
		Ok(())
	}

	/// `EpsgCode` is deliberately shallower than PROJ's register — it knows the
	/// range, not the contents — but it must not be *narrower*: a code GDAL
	/// resolves has to parse, or `check` would refuse a pipeline that builds.
	#[test]
	fn every_code_gdal_resolves_is_one_the_type_accepts() {
		for code in [2000, 3035, 3068, 3785, 3857, 4326, 25832, 32766] {
			assert!(get_spatial_ref(code).is_ok(), "EPSG:{code} should resolve");
			assert!(
				versatiles_core::EpsgCode::new(code).is_ok(),
				"GDAL resolves EPSG:{code} and the type refuses it"
			);
		}

		// The one documented exception. GDAL resolves the legacy Google spelling
		// of web mercator; the register has no such code, so the type refuses it
		// and the error names 3857 instead.
		assert!(get_spatial_ref(900_913).is_ok(), "GDAL still resolves the legacy code");
		let error = versatiles_core::EpsgCode::new(900_913).expect_err("not a register code");
		assert!(error.to_string().contains("use 3857"), "{error}");
	}

	#[test]
	fn invalid_epsg_yields_error() {
		// 0 is not a valid EPSG code; expect an error
		let res = get_spatial_ref(0);
		assert!(res.is_err(), "expected error for invalid EPSG code");
	}
}
