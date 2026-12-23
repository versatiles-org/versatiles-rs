//! Arithmetic with colours.

/// Red, green and blue, in 0..=255.
pub type Color = [f64; 3];

/// A colour written as `0xRRGGBB`.
pub const fn rgb(hex: u32) -> Color {
	[
		((hex >> 16) & 0xff) as f64,
		((hex >> 8) & 0xff) as f64,
		(hex & 0xff) as f64,
	]
}

/// From `a` at `t = 0` to `b` at `t = 1`.
pub fn mix(a: Color, b: Color, t: f64) -> Color {
	[0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

/// Interpolates `stops`, which ascend by their first value, and holds their ends.
pub fn gradient(stops: &[(f64, Color)], value: f64) -> Color {
	let after = stops.partition_point(|(v, _)| *v <= value);
	if after == 0 {
		return stops[0].1;
	}
	let (v0, a) = stops[after - 1];
	match stops.get(after) {
		Some(&(v1, b)) => mix(a, b, (value - v0) / (v1 - v0)),
		None => a,
	}
}
