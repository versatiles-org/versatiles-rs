use crate::test_utilities::*;

/// The input image is relative to where the command runs, not to its own
/// folder: `testdata/gradient.tif` used to be looked for at
/// `testdata/testdata/gradient.tif`.
#[test]
fn e2e_mosaic_tile_takes_a_path_relative_to_the_working_directory() {
	let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
	let (_dir, output) = get_temp_output("out.versatiles");
	let result = versatiles_cmd()
		.current_dir(root)
		.args(["mosaic", "tile", "-q", "--max-zoom", "1", "testdata/gradient.tif"])
		.arg(&output)
		.output()
		.unwrap();
	assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
	let tilejson = tilejson(&output);
	let maxzoom = tilejson
		.as_object()
		.unwrap()
		.get("maxzoom")
		.and_then(|v| v.as_number().ok());
	assert_eq!(maxzoom, Some(1.0));
}
