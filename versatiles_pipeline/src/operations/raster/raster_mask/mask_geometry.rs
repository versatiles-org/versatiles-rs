//! Mask geometry processing for raster mask operations.
//!
//! This module provides geometry handling for applying polygon masks to raster tiles,
//! including:
//! - Loading and parsing GeoJSON files
//! - Converting WGS84 coordinates to Web Mercator
//! - Building R-tree spatial indices for efficient distance queries
//! - Computing signed distances and alpha values for pixel masking

use std::{ops::Range, sync::Arc};

use anyhow::{Result, ensure};
use geo::{BooleanOps, BoundingRect, MapCoords, Orient, Translate, orient::Direction, unary_union};
use geo_types::{Coord, Geometry, LineString, MultiPolygon, Polygon, Rect};
use rstar::{AABB, PointDistance, RTree, RTreeObject};
use versatiles_core::{EARTH_RADIUS, GeoBBox, WORLD_SIZE};
use versatiles_geometry::{
	ext::{MercatorExt, ensure_wgs84_degrees},
	geojson::read_geojson,
};

use super::blur_function::BlurFunction;

/// Classification of a tile's relationship to the mask geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileClassification {
	/// Tile is entirely within the mask - pass through unchanged
	FullyInside,
	/// Tile is entirely outside the mask - skip tile (filter from stream)
	FullyOutside,
	/// Tile overlaps the mask edge - compute per-pixel alpha
	Partial,
}

/// A line segment used for R-tree spatial indexing.
#[derive(Clone, Debug)]
pub struct EdgeSegment {
	/// Start point of the segment [x, y] in Mercator meters
	pub start: [f64; 2],
	/// End point of the segment [x, y] in Mercator meters
	pub end: [f64; 2],
}

impl EdgeSegment {
	/// Create a new edge segment.
	#[must_use]
	pub fn new(start: [f64; 2], end: [f64; 2]) -> Self {
		Self { start, end }
	}

	/// Compute the squared distance from a point to this line segment.
	#[must_use]
	pub fn distance_squared_to_point(&self, point: [f64; 2]) -> f64 {
		let [ax, ay] = self.start;
		let [bx, by] = self.end;
		let [px, py] = point;

		let abx = bx - ax;
		let aby = by - ay;
		let apx = px - ax;
		let apy = py - ay;

		let ab_sq = abx * abx + aby * aby;

		if ab_sq == 0.0 {
			// Degenerate segment (single point)
			return apx * apx + apy * apy;
		}

		// Project point onto line, clamped to segment
		let t = ((apx * abx + apy * aby) / ab_sq).clamp(0.0, 1.0);

		// Closest point on segment
		let cx = ax + t * abx;
		let cy = ay + t * aby;

		// Distance squared
		let dx = px - cx;
		let dy = py - cy;
		dx * dx + dy * dy
	}

	/// Where this edge crosses the horizontal line `y = py`, if it crosses at all.
	///
	/// The span test is half-open — an endpoint exactly on the line counts for one
	/// of the two edges meeting there, never both — which is what keeps a shared
	/// vertex from being double-counted by parity.
	#[must_use]
	pub fn crossing_x(&self, py: f64) -> Option<f64> {
		let [x1, y1] = self.start;
		let [x2, y2] = self.end;

		// The edge must span the y coordinate (one endpoint above, one below or on)
		if (y1 > py) == (y2 > py) {
			return None;
		}

		Some(x1 + (x2 - x1) * (py - y1) / (y2 - y1))
	}

	/// Check if a horizontal ray from point (px, py) going to +∞ crosses this edge.
	/// Uses the ray casting algorithm logic for point-in-polygon testing.
	#[must_use]
	pub fn ray_crosses(&self, px: f64, py: f64) -> bool {
		// Ray crosses if the intersection is to the right of the point.
		self.crossing_x(py).is_some_and(|x_intersect| px < x_intersect)
	}
}

impl RTreeObject for EdgeSegment {
	type Envelope = AABB<[f64; 2]>;

	fn envelope(&self) -> Self::Envelope {
		AABB::from_corners(
			[self.start[0].min(self.end[0]), self.start[1].min(self.end[1])],
			[self.start[0].max(self.end[0]), self.start[1].max(self.end[1])],
		)
	}
}

/// Lets the R-tree find the nearest edge itself, by its real distance rather
/// than by its bounding box.
impl PointDistance for EdgeSegment {
	fn distance_2(&self, point: &[f64; 2]) -> f64 {
		self.distance_squared_to_point(*point)
	}
}

/// Pre-computed mask geometry with spatial index for efficient distance queries.
///
/// The polygons and their index are shared between clones, so a mask per zoom
/// level, each with its own buffer and blur, holds the geometry once.
#[derive(Clone)]
pub struct MaskGeometry {
	/// Geometry in Web Mercator (EPSG:3857) for meter-based calculations
	#[expect(
		dead_code,
		reason = "kept beside the R-tree it was built from; nothing reads it back"
	)]
	polygon_mercator: Arc<MultiPolygon<f64>>,

	/// R-tree index of polygon edges for fast distance queries
	edge_rtree: Arc<RTree<EdgeSegment>>,

	/// Bounding box in Mercator meters [x_min, y_min, x_max, y_max]
	bounds_mercator: [f64; 4],

	/// The bounding box of what lies in the world or reaches its edge, in
	/// Mercator meters. Unlike [`Self::bounds_mercator`], it leaves out the
	/// copies of polygons beyond the antimeridian that lie entirely outside
	/// the world (see [`wrapped_across_the_antimeridian`]), which only serve
	/// to measure distances across it.
	world_bounds_mercator: [f64; 4],

	/// Buffer distance in meters (positive = expand, negative = shrink):
	/// Web Mercator meters, or meters on the ground if `ground` is set.
	buffer_meters: f64,

	/// Blur distance in meters for edge softening, measured as `buffer_meters`.
	blur_meters: f64,

	/// Whether `buffer_meters` and `blur_meters` are meters on the ground. Web
	/// Mercator stretches the map by `1 / cos(latitude)`, so towards the poles
	/// such a distance is longer in Mercator meters, and covers more pixels.
	ground: bool,

	/// Blur interpolation function
	blur_function: BlurFunction,

	/// How far beyond the polygon's bounds the ramp still reaches: `blur` plus
	/// the buffer, which grows the kept area outward when not inverted and
	/// inward when inverted (for tile classification).
	outer_threshold: f64,

	/// Whether the area outside the polygon is kept instead of the inside.
	invert: bool,
}

impl std::fmt::Debug for MaskGeometry {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("MaskGeometry")
			.field("bounds_mercator", &self.bounds_mercator)
			.field("buffer_meters", &self.buffer_meters)
			.field("blur_meters", &self.blur_meters)
			.field("blur_function", &self.blur_function)
			.field("outer_threshold", &self.outer_threshold)
			.field("invert", &self.invert)
			.field("ground", &self.ground)
			.field("edge_count", &self.edge_rtree.size())
			.finish()
	}
}

impl MaskGeometry {
	/// Load mask geometry from a GeoJSON document.
	///
	/// # Arguments
	/// * `geojson` - The GeoJSON text, containing Polygon or MultiPolygon geometries
	/// * `buffer_meters` - Buffer distance in meters (positive = expand, negative = shrink)
	/// * `blur_meters` - Blur distance in meters for edge softening
	/// * `blur_function` - Interpolation function for blur
	///
	/// # Errors
	/// Returns an error if the document cannot be parsed, or if no valid polygons are found.
	#[cfg(test)]
	#[versatiles_derive::context("Loading mask geometry from GeoJSON")]
	pub fn from_geojson(
		geojson: &[u8],
		buffer_meters: f64,
		blur_meters: f64,
		blur_function: BlurFunction,
	) -> Result<Self> {
		let multi_polygon = read_mask_polygons(geojson)?;
		Self::from_mercator(multi_polygon, buffer_meters, blur_meters, blur_function)
	}

	/// Build the mask from polygons already in Web Mercator metres.
	///
	/// # Errors
	/// Returns an error if the geometry is empty.
	pub fn from_mercator(
		multi_polygon: MultiPolygon<f64>,
		buffer_meters: f64,
		blur_meters: f64,
		blur_function: BlurFunction,
	) -> Result<Self> {
		// Build R-tree from edges
		let edges = extract_edges(&multi_polygon);
		let edge_rtree = RTree::bulk_load(edges);

		// Compute bounding box
		let rect = multi_polygon
			.bounding_rect()
			.ok_or_else(|| anyhow::anyhow!("Mask geometry is empty - no polygons found"))?;
		let bounds_mercator = [rect.min().x, rect.min().y, rect.max().x, rect.max().y];
		let world_bounds_mercator = world_bounds(&multi_polygon).unwrap_or(bounds_mercator);

		let blur_meters = blur_meters.max(0.0);
		let outer_threshold = buffer_meters + blur_meters;

		Ok(Self {
			polygon_mercator: Arc::new(multi_polygon),
			edge_rtree: Arc::new(edge_rtree),
			bounds_mercator,
			world_bounds_mercator,
			buffer_meters,
			blur_meters,
			blur_function,
			outer_threshold,
			invert: false,
			ground: false,
		})
	}

	/// The same mask keeping what lies outside the polygon instead, when
	/// `invert` is set.
	///
	/// The inside and outside swap before the buffer applies, so the buffer
	/// always grows the area that is kept: inverted, a positive buffer shrinks
	/// the polygon's transparent hole. The blur band stays where it is, its ramp
	/// reversed.
	#[must_use]
	pub fn inverted(mut self, invert: bool) -> Self {
		self.invert = invert;
		// Outside the bounds a point is outside the polygon, at least as far from
		// its edge as from the bounds. Inverted, that is the kept side, and the
		// buffer moves the ramp's end towards the polygon instead of away from it.
		let buffer = if invert {
			-self.buffer_meters
		} else {
			self.buffer_meters
		};
		self.outer_threshold = self.blur_meters + buffer;
		self
	}

	/// The same mask with `buffer` and `blur` measured on the ground, when
	/// `ground` is set, rather than in Web Mercator meters.
	#[must_use]
	pub fn measured_on_ground(mut self, ground: bool) -> Self {
		self.ground = ground;
		self
	}

	/// How many Web Mercator meters one meter of `buffer` and `blur` is at the
	/// Mercator `y`: 1, or `1 / cos(latitude)` if they are measured on the
	/// ground, which in spherical Mercator is `cosh(y / R)`.
	fn scale_at(&self, y: f64) -> f64 {
		if self.ground { (y / EARTH_RADIUS).cosh() } else { 1.0 }
	}

	/// The smallest and the largest [`scale_at`](Self::scale_at) between the
	/// Mercator `y_min` and `y_max`.
	fn scale_range(&self, y_min: f64, y_max: f64) -> (f64, f64) {
		let nearest = if y_min <= 0.0 && y_max >= 0.0 {
			0.0
		} else {
			y_min.abs().min(y_max.abs())
		};
		(self.scale_at(nearest), self.scale_at(y_min.abs().max(y_max.abs())))
	}

	/// The same polygons with another buffer and blur, inverted and measured
	/// on the ground if this mask is. The polygons and their index are shared,
	/// not copied.
	#[must_use]
	pub fn with_edge(&self, buffer_meters: f64, blur_meters: f64) -> Self {
		let mask = Self {
			buffer_meters,
			blur_meters: blur_meters.max(0.0),
			..self.clone()
		};
		let invert = mask.invert;
		mask.inverted(invert)
	}
}

/// Reads the Polygons and MultiPolygons of a GeoJSON document, projects them
/// to Web Mercator metres and merges them, so that overlapping polygons cover
/// their overlap.
///
/// Other geometry types are skipped with a warning.
///
/// # Errors
/// Returns an error if the document cannot be parsed, holds no polygon with an
/// area, or its coordinates are not lon/lat degrees.
pub fn read_mask_polygons(geojson: &[u8]) -> Result<MultiPolygon<f64>> {
	let collection = read_geojson(geojson)?;

	// Collect all polygons from the GeoJSON
	let mut polygons_wgs84: Vec<Polygon<f64>> = Vec::new();

	for feature in collection.features {
		match feature.geometry {
			Geometry::Polygon(poly) => {
				polygons_wgs84.push(poly);
			}
			Geometry::MultiPolygon(multi) => {
				for poly in multi.0 {
					polygons_wgs84.push(poly);
				}
			}
			_ => {
				// Skip non-polygon geometries
				log::warn!("Skipping non-polygon geometry in GeoJSON mask file");
			}
		}
	}

	ensure!(
		!polygons_wgs84.is_empty(),
		"No polygon geometries found in GeoJSON file"
	);

	// Convert to Web Mercator, but only once the coordinates have been shown to
	// be lon/lat degrees. Projecting first would clamp a northing in metres to
	// the north edge of the world, and the mask would come out as a shape
	// nobody drew — either a hard error four layers down in the pyramid clip,
	// or, for a mask whose numbers happen to be in range, silently the wrong
	// part of the planet.
	let multi_polygon = MultiPolygon(polygons_wgs84);
	ensure_wgs84_degrees(multi_polygon.bounding_rect())?;
	let multi_polygon = multi_polygon.to_mercator();

	// Both the inside test and the distance to the edge treat every ring of
	// every polygon as a boundary, so where two polygons overlap their crossings
	// cancel out and their inner edges blur. Merging them first makes "covered
	// by any polygon" the rule.
	//
	// The merge tells holes from outer rings by winding, which GeoJSON in the
	// wild often gets wrong despite RFC 7946, so the rings are wound by their
	// role first. Without that, a hole wound like its exterior is filled in.
	let merged = unary_union(&multi_polygon.orient(Direction::Default).0);
	ensure!(!merged.0.is_empty(), "The mask polygons have no area");
	Ok(merged)
}

/// Adds to `polygons`, merged and in Web Mercator meters as
/// [`read_mask_polygons`] returns them, a copy of what lies within `reach` of
/// the antimeridian, moved by the width of the world to its other side, and
/// merges the copy with what lies there.
///
/// Masks are usually cut at ±180°, as OSM's land polygons are. Without the
/// copies, the meridian was an edge of the mask like any coast, and a buffer,
/// a blur or the pixel of antialiasing faded the image out along it (#355).
/// With them, a polygon that continues on the other side has no edge there,
/// and the distance to a coast across the meridian is measured across it.
///
/// Only the polygons that reach the meridian are merged again, which is all
/// the copies can touch. The others are left as they are, both to keep huge
/// polygons elsewhere from costing anything, and because merging moves every
/// vertex to the grid it rounds to.
#[must_use]
pub fn wrapped_across_the_antimeridian(polygons: MultiPolygon<f64>, reach: f64) -> MultiPolygon<f64> {
	let half = WORLD_SIZE / 2.0;
	let reach = reach.clamp(0.0, half);
	let Some(bounds) = polygons.bounding_rect() else {
		return polygons;
	};
	if reach == 0.0 {
		return polygons;
	}
	let strip = |x_min: f64, x_max: f64| {
		Rect::new(
			Coord {
				x: x_min,
				y: bounds.min().y,
			},
			Coord {
				x: x_max,
				y: bounds.max().y,
			},
		)
		.to_polygon()
	};

	// Both sides have to meet at exactly the same x to be merged. But merging
	// rounds to a grid, at the size of the world about 6 cm, so 180° comes from
	// `read_mask_polygons` a few centimeters off. Within a meter of it, a
	// coordinate is put on it.
	let at_the_meridian = |polygons: MultiPolygon<f64>| {
		polygons.map_coords(|Coord { x, y }| {
			let x = if (x - half).abs() < 1.0 {
				half
			} else if (x + half).abs() < 1.0 {
				-half
			} else {
				x
			};
			Coord { x, y }
		})
	};
	let near = |polygon: &Polygon<f64>, distance: f64| {
		polygon
			.bounding_rect()
			.is_some_and(|rect| rect.max().x >= half - distance || rect.min().x <= distance - half)
	};

	let in_reach = at_the_meridian(MultiPolygon(
		polygons
			.0
			.iter()
			.filter(|polygon| near(polygon, reach))
			.cloned()
			.collect(),
	));
	let mut copies = in_reach
		.intersection(&strip(half - reach, half))
		.translate(-WORLD_SIZE, 0.0)
		.0;
	copies.extend(
		in_reach
			.intersection(&strip(-half, reach - half))
			.translate(WORLD_SIZE, 0.0)
			.0,
	);
	if copies.is_empty() {
		return polygons;
	}
	let copies = at_the_meridian(MultiPolygon(copies)).0;

	// The copies lie outside the world, so they can only touch the polygons
	// that reach its edge. Only those are merged again: merging moves every
	// vertex to its grid.
	let (touching, mut merged): (Vec<_>, Vec<_>) = polygons.0.into_iter().partition(|polygon| near(polygon, 1.0));
	let touching = at_the_meridian(MultiPolygon(touching));
	merged.extend(unary_union(touching.0.iter().chain(&copies)).0);
	MultiPolygon(merged)
}

/// The bounding box of the polygons that lie in the world or reach its edge,
/// each limited to the world, in Mercator meters; `None` if there is none.
fn world_bounds(polygons: &MultiPolygon<f64>) -> Option<[f64; 4]> {
	let half = WORLD_SIZE / 2.0;
	polygons
		.0
		.iter()
		.filter_map(BoundingRect::bounding_rect)
		.filter(|rect| rect.max().x >= -half && rect.min().x <= half)
		.map(|rect| {
			[
				rect.min().x.max(-half),
				rect.min().y,
				rect.max().x.min(half),
				rect.max().y,
			]
		})
		.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
}

impl MaskGeometry {
	/// Classify a tile based on its relationship to the mask geometry.
	///
	/// # Arguments
	/// * `tile_bbox_mercator` - Tile bounding box in Mercator meters [x_min, y_min, x_max, y_max]
	///
	/// # Returns
	/// Classification indicating whether the tile is fully inside, fully outside, or partial.
	#[must_use]
	pub fn classify_tile(&self, tile_bbox_mercator: [f64; 4]) -> TileClassification {
		let [tx_min, ty_min, tx_max, ty_max] = tile_bbox_mercator;
		let [mx_min, my_min, mx_max, my_max] = self.bounds_mercator;
		// Measured on the ground, buffer and blur reach differently far across
		// the tile. Each test below takes whichever end of that range makes it
		// harder to pass, so that no tile is decided that should not be.
		let (scale_min, scale_max) = self.scale_range(ty_min, ty_max);
		let widest = |distance: f64| (distance * scale_min).max(distance * scale_max);

		// Quick answer: the tile is far outside the polygon's bounds (accounting for
		// buffer and blur), which is dropped, or kept when inverted.
		let reach = widest(self.outer_threshold);
		if tx_max < mx_min - reach || tx_min > mx_max + reach || ty_max < my_min - reach || ty_min > my_max + reach {
			return if self.invert {
				TileClassification::FullyInside
			} else {
				TileClassification::FullyOutside
			};
		}

		// The blur ramp is centred on the boundary and reaches `blur` metres to *both*
		// sides of it: a pixel is fully opaque at a signed distance of `+blur` and only
		// fully transparent at `-blur`. Both tests below therefore have to clear the
		// whole band; testing the outside against 0 instead of `-blur` would classify a
		// tile sitting in the outer half of the ramp as `FullyOutside`, and the
		// operation drops such tiles — punching tile-shaped holes into the gradient.
		let corners = [[tx_min, ty_min], [tx_min, ty_max], [tx_max, ty_min], [tx_max, ty_max]];

		let mut all_inside = true;
		let mut all_outside = true;

		for corner in &corners {
			let signed_dist = self.signed_distance(*corner);
			let blur = self.blur_meters * self.scale_at(corner[1]);

			if signed_dist >= blur {
				// Corner is fully opaque (past the inner end of the ramp)
				all_outside = false;
			} else if signed_dist <= -blur {
				// Corner is fully transparent (past the outer end of the ramp)
				all_inside = false;
			} else {
				// Corner is somewhere in the ramp
				all_inside = false;
				all_outside = false;
			}
		}

		// Also check center point for better classification
		let center = [f64::midpoint(tx_min, tx_max), f64::midpoint(ty_min, ty_max)];
		let center_dist = self.signed_distance(center);
		let center_blur = self.blur_meters * self.scale_at(center[1]);

		if center_dist >= center_blur {
			all_outside = false;
		} else if center_dist <= -center_blur {
			all_inside = false;
		} else {
			all_inside = false;
			all_outside = false;
		}

		// Corners and centre are five samples of a continuous field, so agreeing among
		// themselves is not enough: the boundary can pass between them. Only a centre
		// further from the boundary than the tile's own half-diagonal — plus the half
		// of the ramp that lies on the tile's side of it — rules that out.
		//
		// A pixel is within the half-diagonal of the centre, so its raw distance
		// to the boundary is within that of the centre's. It is fully opaque if
		// that distance plus its buffer is at least its blur, and fully
		// transparent if it is at most minus its blur, both scaled at its row.
		let tile_half_diagonal = ((tx_max - tx_min).powi(2) + (ty_max - ty_min).powi(2)).sqrt() / 2.0;
		let center_raw = center_dist - self.buffer_meters * self.scale_at(center[1]);

		if all_inside && center_raw > tile_half_diagonal + widest(self.blur_meters - self.buffer_meters) {
			return TileClassification::FullyInside;
		}

		if all_outside && center_raw < -(tile_half_diagonal + widest(self.blur_meters + self.buffer_meters)) {
			return TileClassification::FullyOutside;
		}

		TileClassification::Partial
	}

	/// Compute the signed distance from a point to the mask boundary.
	///
	/// # Arguments
	/// * `point` - Point in Mercator meters [x, y]
	///
	/// # Returns
	/// Signed distance in meters:
	/// - Positive: in the kept area, inside the polygon or outside it when
	///   inverted (adjusted by buffer)
	/// - Negative: in the dropped area (adjusted by buffer)
	#[must_use]
	pub fn signed_distance(&self, point: [f64; 2]) -> f64 {
		// Find distance to nearest edge using R-tree
		let unsigned_dist = self.distance_to_nearest_edge(point);

		// Determine if point is kept using R-tree accelerated ray casting
		let is_inside = self.contains_point_rtree(point[0], point[1]) != self.invert;

		// Apply buffer offset and return signed distance
		// Positive buffer = expand mask = shift threshold outward
		// Negative buffer = shrink mask = shift threshold inward
		let raw_signed = if is_inside { unsigned_dist } else { -unsigned_dist };
		raw_signed + self.buffer_meters * self.scale_at(point[1])
	}

	/// Convert signed distance to alpha value using the configured blur.
	#[must_use]
	#[cfg(test)]
	pub fn distance_to_alpha(&self, signed_dist: f64) -> u8 {
		self.distance_to_alpha_with_blur(signed_dist, self.blur_meters)
	}

	/// Convert signed distance to alpha value with an explicit blur distance.
	///
	/// Used by `compute_alpha_grid` to apply per-tile antialiasing
	/// (effective blur = max of configured blur and 1 pixel size).
	///
	/// # Arguments
	/// * `signed_dist` - Signed distance in meters
	/// * `blur` - Blur distance in meters
	///
	/// # Returns
	/// Alpha value in range [0, 255]
	#[must_use]
	fn distance_to_alpha_with_blur(&self, signed_dist: f64, blur: f64) -> u8 {
		if blur <= 0.0 {
			return if signed_dist > 0.0 { 255 } else { 0 };
		}

		// Normalize to [0, 1] over blur range
		// At signed_dist = blur: t = 1.0 (fully inside)
		// At signed_dist = 0: t = 0.5 (halfway)
		// At signed_dist = -blur: t = 0.0 (fully outside)
		let t = f64::midpoint(signed_dist / blur, 1.0);
		let t = t.clamp(0.0, 1.0);

		let alpha = self.blur_function.interpolate(t);

		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "`t` is clamped to 0..=1 and the blur function keeps it there, so this is 0..=255"
		)]
		{
			(alpha * 255.0).round() as u8
		}
	}

	/// Get the mask bounds in Mercator coordinates.
	#[must_use]
	#[expect(dead_code, reason = "completes the mask's bounds API; nothing calls it today")]
	pub fn bounds_mercator(&self) -> [f64; 4] {
		self.bounds_mercator
	}

	/// Get the area the mask can still tint, as a WGS84 geographic bounding box.
	///
	/// This is the polygon's own bounds grown by [`Self::outer_threshold`], the distance
	/// the buffer and the blur ramp together reach *outside* the geometry. The caller
	/// clips the tile pyramid to it, so anything left out here is never rendered: bounding
	/// the raw polygon would cut the outer half of the blur ramp off along a straight
	/// line, which is exactly the artefact the ramp exists to avoid.
	///
	/// Converts the resulting Mercator bounds back to longitude/latitude degrees.
	///
	/// `None` when inverted: then the whole world outside the polygon is kept,
	/// so there is nothing to clip to.
	#[must_use]
	pub fn geo_bbox(&self) -> Option<GeoBBox> {
		if self.invert {
			return None;
		}
		// A negative buffer larger than the blur pulls the tinted area inside the
		// polygon's bounds, but shrinking the box risks clipping a coastline that the
		// bounds only just contain, so only growth is applied.
		let reach = self.reach_beyond_bounds();
		let [mx_min, my_min, mx_max, my_max] = self.world_bounds_mercator;
		let (mx_min, my_min) = (mx_min - reach, my_min - reach);
		let (mx_max, my_max) = (mx_max + reach, my_max + reach);

		// Inverse spherical Mercator: x (meters) → longitude (degrees)
		let lon_min = (mx_min / EARTH_RADIUS).to_degrees();
		let lon_max = (mx_max / EARTH_RADIUS).to_degrees();

		// Inverse spherical Mercator: y (meters) → latitude (degrees)
		// lat = 2 * atan(exp(y / R)) - PI/2
		let lat_min = (2.0 * (my_min / EARTH_RADIUS).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
		let lat_max = (2.0 * (my_max / EARTH_RADIUS).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();

		// Growing by the reach can push the box past the antimeridian or the poles;
		// clamping keeps it a valid geographic box instead of failing the check and
		// silently skipping the clip.
		Some(GeoBBox::new_normalized(lon_min, lat_min, lon_max, lat_max))
	}

	/// How far, in Web Mercator meters, the buffer and the blur together reach
	/// beyond the polygon's bounds; never less than 0.
	///
	/// Measured on the ground, the reach is longest at the poleward edge of
	/// what it reaches, which lies further out the longer the reach is. So it
	/// is grown until it stops growing, and capped where the map ends.
	fn reach_beyond_bounds(&self) -> f64 {
		let reach = self.outer_threshold.max(0.0);
		if !self.ground || reach == 0.0 {
			return reach;
		}
		let [_, my_min, _, my_max] = self.bounds_mercator;
		let edge = my_min.abs().max(my_max.abs());
		let map_edge = WORLD_SIZE / 2.0;
		let at = |grown: f64| reach * self.scale_at((edge + grown).min(map_edge));
		let mut grown = at(0.0);
		for _ in 0..64 {
			let next = at(grown);
			if next - grown < 1.0 {
				return next;
			}
			grown = next;
		}
		at(map_edge)
	}

	/// Check if a point is inside the polygon using R-tree accelerated ray casting.
	///
	/// This is much faster than the naive O(n) algorithm because it only checks
	/// edges that could potentially intersect with the horizontal ray.
	///
	/// Complexity: O(log n + k) where k is the number of edges at the query y-level
	#[must_use]
	fn contains_point_rtree(&self, x: f64, y: f64) -> bool {
		// Query the R-tree for edges that span the y coordinate
		// We create a thin horizontal envelope at height y extending from -∞ to x
		// But since R-tree needs a bounded envelope, we use the mask bounds
		let [mx_min, _, mx_max, _] = self.bounds_mercator;

		// Create envelope for edges that could intersect a horizontal ray at y
		let envelope = AABB::from_corners([mx_min, y], [mx_max, y]);

		let mut crossings = 0;

		for edge in self.edge_rtree.locate_in_envelope_intersecting(envelope) {
			// Only count edges that actually span y (the envelope query might include
			// edges that just touch y at their endpoints)
			if edge.ray_crosses(x, y) {
				crossings += 1;
			}
		}

		// Odd number of crossings means inside
		crossings % 2 == 1
	}

	/// Compute alpha values for a tile.
	///
	/// The work is split so that neither half is quadratic:
	///
	/// * **Inside/outside** comes from a single scanline pass. Parity is seeded at
	///   the tile's right border — [`EdgeSegment::ray_crosses`] casts toward +∞ —
	///   and then walked leftwards across that row's own crossings, so a pixel
	///   costs a binary search instead of a fresh ray cast against every edge.
	/// * **Distance** is computed only where it can still change the answer. The
	///   alpha ramp has saturated once a pixel is further than `|buffer| + blur`
	///   from the boundary, so each edge stamps its own neighbourhood and every
	///   pixel that no edge reached is decided by its sign alone.
	///
	/// Together that makes the cost proportional to *edges + covered pixels*
	/// rather than *pixels × edges*. The previous version sampled five points per
	/// 32×32 block to skip whole blocks, which both missed slivers that crossed a
	/// block without touching a sample point and still left every surviving pixel
	/// paying a full [`Self::distance_to_nearest_edge`] scan.
	///
	/// Applies automatic antialiasing: the effective blur is at least 1 pixel wide,
	/// producing smooth edges even when no explicit blur is configured.
	///
	/// # Arguments
	/// * `tile_bbox` - Tile bounding box in Mercator meters [x_min, y_min, x_max, y_max]
	/// * `width` - Tile width in pixels
	/// * `height` - Tile height in pixels
	///
	/// # Returns
	/// A vector of alpha values (0-255) for each pixel, in row-major order.
	#[must_use]
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "pixel indices and alpha values, both bounded by the grid size and 255"
	)]
	pub fn compute_alpha_grid(&self, tile_bbox: [f64; 4], width: u32, height: u32) -> Vec<u8> {
		let [x_min, y_min, x_max, y_max] = tile_bbox;
		let (w, h) = (width as usize, height as usize);
		let px_width = (x_max - x_min) / f64::from(width);
		let px_height = (y_max - y_min) / f64::from(height);

		// Use at least 1 pixel of blur for antialiasing
		let pixel_size = px_width.max(px_height);
		// Measured on the ground, buffer and blur are scaled at each row; the
		// band below takes the largest scale in the tile.
		let (_, scale_max) = self.scale_range(y_min, y_max);
		let row_edge = |scale: f64| (self.buffer_meters * scale, (self.blur_meters * scale).max(pixel_size));

		// Past this distance from the boundary the ramp has saturated and only the
		// sign still matters. `buffer` slides the ramp away from the boundary in
		// either direction, so it widens the band that needs a real distance.
		let (buffer_max, blur_max) = row_edge(scale_max);
		let band = buffer_max.abs() + blur_max;

		// One R-tree query feeds both halves. It reaches `band` beyond the tile on
		// three sides — enough for any edge that can be a pixel's nearest — and all
		// the way to the mask's right edge, because seeding parity on the right has
		// to see every edge out there. Nothing further left is needed: those edges
		// lie left of every pixel in the tile and so never flip one's parity.
		let [_, _, mask_x_max, _] = self.bounds_mercator;
		let envelope = AABB::from_corners(
			[x_min - band, y_min - band],
			[mask_x_max.max(x_max + band), y_max + band],
		);

		// Pixel centres, and the rows/columns a Mercator span covers. Both clamp
		// before casting so a far-away edge cannot produce an out-of-range index.
		let center_x = |px: usize| x_min + (px as f64 + 0.5) * px_width;
		let center_y = |py: usize| y_max - (py as f64 + 0.5) * px_height;
		let rows_between = |lo: f64, hi: f64| -> Range<usize> {
			// Rows run top to bottom, so a larger y means a smaller index.
			let first = ((y_max - hi) / px_height - 0.5).ceil().clamp(0.0, h as f64);
			let last = ((y_max - lo) / px_height - 0.5).floor().clamp(-1.0, h as f64 - 1.0);
			if last < 0.0 {
				return 0..0;
			}
			first as usize..last as usize + 1
		};
		let cols_between = |lo: f64, hi: f64| -> Range<usize> {
			let first = ((lo - x_min) / px_width - 0.5).ceil().clamp(0.0, w as f64);
			let last = ((hi - x_min) / px_width - 0.5).floor().clamp(-1.0, w as f64 - 1.0);
			if last < 0.0 {
				return 0..0;
			}
			first as usize..last as usize + 1
		};

		// Where each row's edges cross it, how many crossings sit right of the
		// tile, and the squared distance to the nearest edge that reached a pixel.
		let mut crossings: Vec<Vec<f64>> = vec![Vec::new(); h];
		let mut seed_parity = vec![0u32; h];
		let mut dist_sq = vec![f64::INFINITY; w * h];

		for edge in self.edge_rtree.locate_in_envelope_intersecting(envelope) {
			let (ex_lo, ex_hi) = (edge.start[0].min(edge.end[0]), edge.start[0].max(edge.end[0]));
			let (ey_lo, ey_hi) = (edge.start[1].min(edge.end[1]), edge.start[1].max(edge.end[1]));

			// Sign: note where this edge crosses each row it spans. Crossings right
			// of the tile go into the seed; the rest are walked through below.
			for py in rows_between(ey_lo, ey_hi) {
				if let Some(cx) = edge.crossing_x(center_y(py)) {
					if cx > x_max {
						seed_parity[py] += 1;
					} else {
						crossings[py].push(cx);
					}
				}
			}

			// Distance: stamp the pixels this edge could still be nearest to. A
			// point within `band` of the segment is within `band` of the segment's
			// envelope too, so widening the envelope misses nothing.
			let cols = cols_between(ex_lo - band, ex_hi + band);
			for py in rows_between(ey_lo - band, ey_hi + band) {
				let cy = center_y(py);
				for px in cols.clone() {
					let d = edge.distance_squared_to_point([center_x(px), cy]);
					let slot = &mut dist_sq[py * w + px];
					if d < *slot {
						*slot = d;
					}
				}
			}
		}

		let mut alpha = vec![0u8; w * h];
		for (py, row) in crossings.iter_mut().enumerate() {
			row.sort_unstable_by(f64::total_cmp);
			let seeded_inside = seed_parity[py] % 2 == 1;
			let (buffer, blur) = row_edge(self.scale_at(center_y(py)));

			for px in 0..w {
				let i = py * w + px;
				// Parity at the right border, flipped once per crossing passed
				// while walking left to this pixel.
				let to_the_right = row.len() - row.partition_point(|&c| c <= center_x(px));
				let inside = seeded_inside ^ (to_the_right % 2 == 1) ^ self.invert;

				let d = dist_sq[i];
				if d.is_infinite() {
					// Further than `band` from every edge, so the ramp is saturated
					// and the sign alone gives the same answer the formula would.
					alpha[i] = u8::from(inside) * 255;
					continue;
				}

				let raw = d.sqrt();
				let raw_signed = if inside { raw } else { -raw };
				alpha[i] = self.distance_to_alpha_with_blur(raw_signed + buffer, blur);
			}
		}

		alpha
	}

	/// Find the distance to the nearest edge using the R-tree.
	fn distance_to_nearest_edge(&self, point: [f64; 2]) -> f64 {
		// The search has to be exact. Measuring only the edges whose bounding
		// boxes lie near the point misses a closer edge whenever a long diagonal
		// edge's box covers the point, and the distance then comes out too
		// large: large enough for `classify_tile` to call a tile that the
		// boundary crosses fully inside or outside.
		self
			.edge_rtree
			.nearest_neighbor_with_distance_2(point)
			.map_or(f64::INFINITY, |(_, dist_sq)| dist_sq.sqrt())
	}
}

/// Extract all edges from a MultiPolygon as EdgeSegments.
fn extract_edges(multi_poly: &MultiPolygon<f64>) -> Vec<EdgeSegment> {
	let mut edges = Vec::new();

	for poly in &multi_poly.0 {
		extract_ring_edges(poly.exterior(), &mut edges);
		for interior in poly.interiors() {
			extract_ring_edges(interior, &mut edges);
		}
	}

	edges
}

/// Extract edges from a ring and add them to the edges vector.
fn extract_ring_edges(ring: &LineString<f64>, edges: &mut Vec<EdgeSegment>) {
	let coords = &ring.0;

	for window in coords.windows(2) {
		if let [c1, c2] = window {
			edges.push(EdgeSegment::new([c1.x, c1.y], [c2.x, c2.y]));
		}
	}
}

#[cfg(test)]
#[expect(clippy::cast_lossless, reason = "test data is built from literal values")]
mod tests {
	use assert_fs::prelude::*;
	use versatiles_core::TileCoord;

	use super::*;

	/// The same reference shape the operation's own tests use: a body with a
	/// notch cut out of the top, an interior ring, and a detached polygon.
	/// Rectangles that meet at the antimeridian are merged across it, so it is
	/// no edge of the mask. A polygon far from it is left as it is (#355).
	#[test]
	fn polygons_that_meet_at_the_antimeridian_are_merged_across_it() {
		let json = r#"{"type": "MultiPolygon", "coordinates": [
			[[[150, -40], [180, -40], [180, 40], [150, 40], [150, -40]]],
			[[[-180, -40], [-150, -40], [-150, 40], [-180, 40], [-180, -40]]],
			[[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]]
		]}"#;
		let polygons = read_mask_polygons(json.as_bytes()).unwrap();
		assert_eq!(wrapped_across_the_antimeridian(polygons.clone(), 0.0), polygons);

		let far = polygons
			.0
			.iter()
			.find(|p| p.exterior().0[0].x.abs() < 2e6)
			.unwrap()
			.clone();
		let wrapped = wrapped_across_the_antimeridian(polygons, 1_000_000.0);
		assert_eq!(wrapped.0.len(), 3, "{wrapped:?}");
		assert!(wrapped.0.contains(&far));
		let half = WORLD_SIZE / 2.0;
		for polygon in &wrapped.0 {
			assert!(
				polygon.exterior().0.iter().all(|c| (c.x.abs() - half).abs() > 1.0),
				"a vertex at the antimeridian: {polygon:?}"
			);
		}
	}

	fn oracle_mask(buffer: f64, blur: f64) -> MaskGeometry {
		let file = assert_fs::NamedTempFile::new("oracle.geojson").unwrap();
		file
			.write_str(
				r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
				"geometry":{"type":"MultiPolygon","coordinates":[
				[[[2,2],[18,2],[18,18],[12,18],[12,9],[8,9],[8,18],[2,18],[2,2]],
				 [[5,5],[9,5],[9,7],[5,7],[5,5]]],
				[[[20,12],[24,12],[24,16],[20,16],[20,12]]]]}}]}"#,
			)
			.unwrap();
		MaskGeometry::from_geojson(
			&std::fs::read(file.path()).unwrap(),
			buffer,
			blur,
			BlurFunction::default(),
		)
		.unwrap()
	}

	/// The definition of the answer, with no shortcuts at all: every edge is
	/// measured against every point. Deliberately not built on `signed_distance`,
	/// whose R-tree radius makes it exact only near the boundary.
	fn brute_force_alpha(mask: &MaskGeometry, point: [f64; 2], blur: f64) -> u8 {
		let mut min_sq = f64::INFINITY;
		for edge in mask.edge_rtree.iter() {
			min_sq = min_sq.min(edge.distance_squared_to_point(point));
		}
		let dist = min_sq.sqrt();
		let raw_signed = if mask.contains_point_rtree(point[0], point[1]) {
			dist
		} else {
			-dist
		};
		mask.distance_to_alpha_with_blur(raw_signed + mask.buffer_meters, blur)
	}

	/// `compute_alpha_grid` gets its answer from scanline parity plus distances
	/// stamped only near an edge. Both are shortcuts, and both are supposed to be
	/// free rather than approximate: every pixel must equal the brute-force value.
	///
	/// The tiles are chosen to reach the cases a single tile cannot. Parity is
	/// seeded at the tile's right border, so a tile whose right border falls
	/// *inside* the shape is the one that catches a seed left at zero; the
	/// interior ring catches a fill that treats a hole's edges as entries; and
	/// the negative buffer catches a band computed without an absolute value,
	/// which would put the shifted boundary outside the stamped region and drop
	/// the buffer silently.
	#[test]
	fn the_alpha_grid_matches_a_brute_force_reference() {
		for (buffer, blur) in [(0.0, 0.0), (0.0, 60_000.0), (80_000.0, 0.0), (-80_000.0, 20_000.0)] {
			let mask = oracle_mask(buffer, blur);

			for (z, lon, lat) in [
				(4, 10.0, 10.0), // the whole shape inside one tile
				(6, 14.0, 12.0), // right border inside the body: the seed is 1
				(6, 4.0, 10.0),  // left border outside, the body to the right
				(7, 7.0, 6.0),   // straddling the interior ring
				(6, 22.0, 14.0), // the detached polygon
				(6, 30.0, 30.0), // clear of everything
			] {
				let coord = TileCoord::from_geo(lon, lat, z).unwrap();
				let bbox = coord.to_mercator_bbox();
				let [x_min, _, x_max, y_max] = bbox;

				// Both a coarse grid, where a pixel dwarfs the blur and nearly
				// every pixel lands in the stamped band, and a full-size one,
				// where most pixels are past it and decided by sign alone.
				for size in [64u32, 256] {
					let px_width = (x_max - x_min) / f64::from(size);
					let px_height = (y_max - bbox[1]) / f64::from(size);
					let effective_blur = mask.blur_meters.max(px_width.max(px_height));

					let actual = mask.compute_alpha_grid(bbox, size, size);

					for py in 0..size as usize {
						for px in 0..size as usize {
							let point = [
								x_min + (px as f64 + 0.5) * px_width,
								y_max - (py as f64 + 0.5) * px_height,
							];
							let expected = brute_force_alpha(&mask, point, effective_blur);
							assert_eq!(
								actual[py * size as usize + px],
								expected,
								"buffer={buffer} blur={blur} z{z} ({lon},{lat}) {size}px at ({px},{py})"
							);
						}
					}
				}
			}
		}
	}

	/// A mask saved as a single Feature or as a bare Polygon / MultiPolygon is
	/// read like the same outline wrapped in a FeatureCollection.
	#[test]
	fn a_mask_can_be_a_single_feature_or_a_bare_geometry() {
		let ring = "[[13.0,52.0],[14.0,52.0],[14.0,53.0],[13.0,53.0],[13.0,52.0]]";
		let polygon = format!(r#"{{"type":"Polygon","coordinates":[{ring}]}}"#);
		let expected = read_mask_polygons(
			format!(
				r#"{{"type":"FeatureCollection","features":[{{"type":"Feature","properties":{{}},"geometry":{polygon}}}]}}"#
			)
			.as_bytes(),
		)
		.unwrap();

		for json in [
			format!(r#"{{"type":"Feature","properties":{{}},"geometry":{polygon}}}"#),
			polygon.clone(),
			format!(r#"{{"type":"MultiPolygon","coordinates":[[{ring}]]}}"#),
		] {
			let got = read_mask_polygons(json.as_bytes()).unwrap_or_else(|e| panic!("{json}: {e:#}"));
			assert_eq!(got, expected, "{json}");
		}
	}

	/// A mask in the wrong CRS is refused where the mistake is.
	///
	/// The mask is projected on load, and projection clamps: metre-scale
	/// coordinates used to collapse to a degenerate box at the corner of the world
	/// and fail four layers on, in the pyramid clip, with "x (180.0000000001) must
	/// be <= 180" — a message that says nothing about the actual mistake.
	#[test]
	fn a_mask_in_the_wrong_crs_is_refused_by_name() {
		let file = assert_fs::NamedTempFile::new("utm.geojson").unwrap();
		file
			.write_str(
				r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
				"geometry":{"type":"Polygon","coordinates":[[[389298,5819938],[565932,5819938],
				[565932,5933496],[389298,5933496],[389298,5819938]]]}}]}"#,
			)
			.unwrap();

		let err = MaskGeometry::from_geojson(&std::fs::read(file.path()).unwrap(), 0.0, 0.0, BlurFunction::default())
			.unwrap_err();
		let msg = format!("{err:#}");
		assert!(msg.contains("389298"), "{msg}");
		assert!(msg.contains("EPSG:4326"), "{msg}");
		assert!(!msg.contains("TileBBox"), "should fail before the pyramid clip: {msg}");
	}

	/// A mask declaring a non-WGS84 CRS is refused even when its coordinates are
	/// in range — the file says what it is.
	#[test]
	fn a_mask_declaring_another_crs_is_refused() {
		let file = assert_fs::NamedTempFile::new("declared.geojson").unwrap();
		file
			.write_str(
				r#"{"type":"FeatureCollection",
				"crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:EPSG::25832"}},
				"features":[{"type":"Feature","properties":{},
				"geometry":{"type":"Polygon","coordinates":[[[2,2],[4,2],[4,4],[2,4],[2,2]]]}}]}"#,
			)
			.unwrap();

		let msg = format!(
			"{:#}",
			MaskGeometry::from_geojson(&std::fs::read(file.path()).unwrap(), 0.0, 0.0, BlurFunction::default())
				.unwrap_err()
		);
		assert!(msg.contains("EPSG::25832"), "{msg}");
	}

	/// An axis-swapped mask still loads, because nothing can tell it apart.
	///
	/// Pinned so the range check is not later mistaken for protection against it:
	/// both numbers are in range, and the mask lands in the wrong place quietly.
	#[test]
	fn an_axis_swapped_mask_is_not_detectable() {
		let file = assert_fs::NamedTempFile::new("swapped.geojson").unwrap();
		file
			.write_str(
				r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
				"geometry":{"type":"Polygon","coordinates":[[[52.5,9.9],[53.6,9.9],[53.6,13.5],
				[52.5,13.5],[52.5,9.9]]]}}]}"#,
			)
			.unwrap();

		assert!(
			MaskGeometry::from_geojson(&std::fs::read(file.path()).unwrap(), 0.0, 0.0, BlurFunction::default()).is_ok()
		);
	}

	/// A tile lying in the *outer* half of the blur ramp must not be classified
	/// `FullyOutside`.
	///
	/// The ramp is centred on the boundary: alpha only reaches 0 at `-blur`, so a tile
	/// that is entirely outside the polygon can still be visibly tinted. The operation
	/// drops whatever this call reports as `FullyOutside`, so getting it wrong deletes
	/// whole tiles out of the gradient and leaves a staircase of tile-sized holes along
	/// the mask edge — the artefact grows with the blur radius and with the zoom level,
	/// because the test it used to fail compared the centre distance against the tile's
	/// own half-diagonal, which shrinks as tiles do.
	#[test]
	fn a_tile_in_the_outer_blur_band_is_not_dropped() {
		let mask = oracle_mask(0.0, 200_000.0);
		// Roughly 2° east of the shape's eastern edge at lon 18: outside the polygon,
		// well inside a 200 km ramp, and small enough at z7 to clear its own diagonal.
		let coord = TileCoord::from_geo(20.0, 17.0, 7).unwrap();
		let bbox = coord.to_mercator_bbox();

		assert_eq!(mask.classify_tile(bbox), TileClassification::Partial);
		assert!(mask.compute_alpha_grid(bbox, 64, 64).iter().any(|&a| a > 0));
	}

	/// The classification must never disagree with the pixels it stands in for.
	///
	/// `FullyInside` passes the tile through untouched and `FullyOutside` deletes it, so
	/// each is a claim about every pixel of the grid. This sweeps the tiles around the
	/// shape's edge at the zoom and blur where the two shortcuts are tightest, and holds
	/// them to that claim, inverted too, where they swap.
	#[rstest::rstest]
	fn classification_agrees_with_the_alpha_grid(
		#[values(false, true)] invert: bool,
		#[values(-100_000.0, 0.0, 100_000.0)] buffer: f64,
		#[values(false, true)] ground: bool,
	) {
		for blur in [0.0, 50_000.0, 200_000.0] {
			let mask = oracle_mask(buffer, blur).inverted(invert).measured_on_ground(ground);
			for x in 126..150 {
				for y in 104..132 {
					let coord = TileCoord::new(8, x, y).unwrap();
					let bbox = coord.to_mercator_bbox();
					let class = mask.classify_tile(bbox);
					if class == TileClassification::Partial {
						continue;
					}
					let alpha = mask.compute_alpha_grid(bbox, 32, 32);
					match class {
						TileClassification::FullyInside => {
							assert!(
								alpha.iter().all(|&a| a == 255),
								"{coord:?} blur={blur} buffer={buffer} invert={invert} ground={ground} is not opaque"
							);
						}
						TileClassification::FullyOutside => {
							assert!(
								alpha.iter().all(|&a| a == 0),
								"{coord:?} blur={blur} buffer={buffer} invert={invert} ground={ground} is not empty"
							);
						}
						TileClassification::Partial => unreachable!(),
					}
				}
			}
		}
	}

	/// A right triangle with a narrow notch reaching up from its bottom edge to
	/// (10°, 8°). The hypotenuse's bounding box covers the whole triangle, while
	/// the notch's edges are short.
	fn notched_triangle() -> MaskGeometry {
		MaskGeometry::from_geojson(
			br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
			"geometry":{"type":"Polygon","coordinates":[
				[[0,0],[9,0],[10,8],[11,0],[40,0],[0,40],[0,0]]]}}]}"#,
			0.0,
			0.0,
			BlurFunction::default(),
		)
		.unwrap()
	}

	/// The nearest edge is not always among the edges whose bounding boxes lie
	/// near the point: here the hypotenuse's box covers every point inside, while
	/// the notch is closer.
	#[test]
	fn the_distance_is_to_the_nearest_edge_even_beside_a_long_diagonal_one() {
		let mask = notched_triangle();
		for (lon, lat) in [(8.0, 8.0), (12.0, 6.0), (5.0, 20.0), (30.0, 5.0)] {
			let point = geo_types::Point::new(lon, lat).to_mercator();
			let point = [point.x(), point.y()];
			let brute = mask
				.edge_rtree
				.iter()
				.map(|e| e.distance_squared_to_point(point))
				.fold(f64::INFINITY, f64::min)
				.sqrt();
			assert!(
				(mask.distance_to_nearest_edge(point) - brute).abs() < 1e-6,
				"({lon}, {lat})"
			);
		}
	}

	/// A tile with the notch's tip in it must not be passed through as inside.
	#[test]
	fn a_notch_beside_a_long_diagonal_edge_is_not_missed() {
		let mask = notched_triangle();
		let coord = TileCoord::from_geo(8.0, 8.0, 6).unwrap();
		assert_eq!(
			mask.classify_tile(coord.to_mercator_bbox()),
			TileClassification::Partial
		);

		// And no tile around the triangle is classified against its pixels.
		for x in 32..40 {
			for y in 23..33 {
				let coord = TileCoord::new(6, x, y).unwrap();
				let bbox = coord.to_mercator_bbox();
				let alpha = mask.compute_alpha_grid(bbox, 32, 32);
				match mask.classify_tile(bbox) {
					TileClassification::FullyInside => assert!(alpha.iter().all(|&a| a == 255), "{coord:?}"),
					TileClassification::FullyOutside => assert!(alpha.iter().all(|&a| a == 0), "{coord:?}"),
					TileClassification::Partial => {}
				}
			}
		}
	}

	/// The clipping box has to include the ground the blur and buffer reach.
	///
	/// It is used to trim the tile pyramid, so a box drawn around the bare polygon stops
	/// the outer half of the ramp from ever being rendered — a straight-edged cut across
	/// the gradient wherever the shape approaches its own bounding box.
	#[test]
	fn the_geo_bbox_covers_the_blur_and_buffer_reach() {
		let plain = oracle_mask(0.0, 0.0).geo_bbox().unwrap();
		let blurred = oracle_mask(0.0, 200_000.0).geo_bbox().unwrap();
		let buffered = oracle_mask(200_000.0, 0.0).geo_bbox().unwrap();

		// 200 km is a bit under 2° of longitude at this latitude.
		for grown in [blurred, buffered] {
			assert!(grown.x_min < plain.x_min - 1.5, "{grown:?} vs {plain:?}");
			assert!(grown.y_min < plain.y_min - 1.5, "{grown:?} vs {plain:?}");
			assert!(grown.x_max > plain.x_max + 1.5, "{grown:?} vs {plain:?}");
			assert!(grown.y_max > plain.y_max + 1.5, "{grown:?} vs {plain:?}");
		}
	}

	/// A square from 0° to 10° east, between `lat_min` and `lat_max`.
	fn square_at(lat_min: f64, lat_max: f64, blur: f64) -> MaskGeometry {
		let geojson = format!(
			r#"{{"type":"Polygon","coordinates":[[[0,{lat_min}],[10,{lat_min}],[10,{lat_max}],[0,{lat_max}],[0,{lat_min}]]]}}"#
		);
		MaskGeometry::from_geojson(geojson.as_bytes(), 0.0, blur, BlurFunction::default()).unwrap()
	}

	/// The largest difference between two alpha grids.
	fn max_difference(a: &[u8], b: &[u8]) -> u8 {
		a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap()
	}

	/// Web Mercator stretches the map by `1 / cos(latitude)`: at 60° by 2.
	#[test]
	fn on_the_ground_a_distance_at_60_degrees_is_twice_as_long_in_mercator() {
		let bbox = TileCoord::from_geo(10.0, 60.0, 9).unwrap().to_mercator_bbox();
		let ground = square_at(50.0, 70.0, 10_000.0).measured_on_ground(true);
		let mercator = square_at(50.0, 70.0, 20_000.0);
		let not_scaled = square_at(50.0, 70.0, 10_000.0);

		let alpha = ground.compute_alpha_grid(bbox, 256, 256);
		assert!(
			alpha.iter().any(|&a| a > 0 && a < 255),
			"the tile should lie in the ramp"
		);
		// The tile spans 0.3° of latitude, across which the scale changes by 1 %.
		assert!(max_difference(&alpha, &mercator.compute_alpha_grid(bbox, 256, 256)) <= 3);
		assert!(max_difference(&alpha, &not_scaled.compute_alpha_grid(bbox, 256, 256)) > 30);
	}

	#[test]
	fn on_the_ground_a_distance_at_the_equator_is_the_same_in_mercator() {
		let bbox = TileCoord::from_geo(10.0, 0.0, 9).unwrap().to_mercator_bbox();
		let ground = square_at(-10.0, 10.0, 10_000.0).measured_on_ground(true);
		let mercator = square_at(-10.0, 10.0, 10_000.0);
		let alpha = ground.compute_alpha_grid(bbox, 256, 256);
		assert!(
			alpha.iter().any(|&a| a > 0 && a < 255),
			"the tile should lie in the ramp"
		);
		assert!(max_difference(&alpha, &mercator.compute_alpha_grid(bbox, 256, 256)) <= 1);
	}

	/// Measured on the ground, the reach beyond the bounds grows towards the
	/// pole, and the pyramid is clipped to it: every tile outside must be empty.
	#[test]
	fn on_the_ground_the_geo_bbox_covers_the_longer_reach() {
		let blur = 100_000.0;
		let ground = square_at(55.0, 65.0, blur).measured_on_ground(true);
		let mercator = square_at(55.0, 65.0, blur);
		let (grown, plain) = (ground.geo_bbox().unwrap(), mercator.geo_bbox().unwrap());
		// 100 km on the ground are 0.9° of latitude, and in Mercator meters
		// they are 0.4° at 65°.
		assert!((grown.y_max - 65.9).abs() < 0.05, "{grown:?}");
		assert!((plain.y_max - 65.4).abs() < 0.05, "{plain:?}");

		for lat in [grown.y_max + 0.05, grown.y_min - 0.05] {
			let bbox = TileCoord::from_geo(5.0, lat, 10).unwrap().to_mercator_bbox();
			assert!(ground.compute_alpha_grid(bbox, 64, 64).iter().all(|&a| a == 0), "{lat}");
		}
		for lat in [grown.y_max - 0.3, grown.y_min + 0.3] {
			let bbox = TileCoord::from_geo(5.0, lat, 10).unwrap().to_mercator_bbox();
			assert!(ground.compute_alpha_grid(bbox, 64, 64).iter().any(|&a| a > 0), "{lat}");
		}
	}

	#[test]
	fn test_edge_segment_distance() {
		let edge = EdgeSegment::new([0.0, 0.0], [10.0, 0.0]);

		// Point on the segment
		let dist = edge.distance_squared_to_point([5.0, 0.0]);
		assert!((dist - 0.0).abs() < 1e-10);

		// Point perpendicular to segment
		let dist = edge.distance_squared_to_point([5.0, 3.0]).sqrt();
		assert!((dist - 3.0).abs() < 1e-10);

		// Point beyond segment end
		let dist = edge.distance_squared_to_point([15.0, 0.0]).sqrt();
		assert!((dist - 5.0).abs() < 1e-10);
	}

	#[test]
	fn test_blur_function_alpha() {
		// Create a simple test case
		let blur_func = BlurFunction::Linear;

		// Test with no blur
		let mask = MaskGeometry {
			polygon_mercator: Arc::new(MultiPolygon(vec![])),
			edge_rtree: Arc::new(RTree::new()),
			bounds_mercator: [0.0, 0.0, 0.0, 0.0],
			world_bounds_mercator: [0.0, 0.0, 0.0, 0.0],
			buffer_meters: 0.0,
			blur_meters: 0.0,
			blur_function: blur_func,
			outer_threshold: 0.0,
			invert: false,
			ground: false,
		};

		assert_eq!(mask.distance_to_alpha(1.0), 255);
		assert_eq!(mask.distance_to_alpha(-1.0), 0);
		assert_eq!(mask.distance_to_alpha(0.0), 0); // Zero is considered outside
	}

	#[test]
	fn test_blur_function_alpha_with_blur() {
		let mask = MaskGeometry {
			polygon_mercator: Arc::new(MultiPolygon(vec![])),
			edge_rtree: Arc::new(RTree::new()),
			bounds_mercator: [0.0, 0.0, 0.0, 0.0],
			world_bounds_mercator: [0.0, 0.0, 0.0, 0.0],
			buffer_meters: 0.0,
			blur_meters: 100.0,
			blur_function: BlurFunction::Linear,
			outer_threshold: 100.0,
			invert: false,
			ground: false,
		};

		// At blur distance, should be fully opaque
		assert_eq!(mask.distance_to_alpha(100.0), 255);

		// At edge (0 distance), should be 50%
		let alpha = mask.distance_to_alpha(0.0);
		assert!((alpha as f64 - 127.5).abs() < 1.5);

		// Beyond blur on outside, should be transparent
		assert_eq!(mask.distance_to_alpha(-100.0), 0);
	}

	#[test]
	fn test_ray_crosses() {
		// Horizontal edge from (0, 5) to (10, 5)
		let edge = EdgeSegment::new([0.0, 5.0], [10.0, 5.0]);

		// Ray at y=5 is exactly on the edge - behavior depends on implementation
		// Ray at y=4 or y=6 should not cross (both endpoints on same side)
		assert!(!edge.ray_crosses(5.0, 4.0));
		assert!(!edge.ray_crosses(5.0, 6.0));

		// Vertical edge from (5, 0) to (5, 10)
		let edge = EdgeSegment::new([5.0, 0.0], [5.0, 10.0]);

		// Point at (3, 5) - ray goes right, should cross edge at x=5
		assert!(edge.ray_crosses(3.0, 5.0));

		// Point at (7, 5) - ray goes right, edge is to the left, should not cross
		assert!(!edge.ray_crosses(7.0, 5.0));

		// Point at (3, 15) - ray goes right but y=15 is outside edge's y range
		assert!(!edge.ray_crosses(3.0, 15.0));
	}

	#[test]
	fn test_contains_point_rtree() {
		// Create a simple square polygon: (0,0) to (100,100)
		let ring = LineString::from(vec![[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0], [0.0, 0.0]]);
		let poly = Polygon::new(ring, vec![]);
		let multi = MultiPolygon(vec![poly]);

		let edges = extract_edges(&multi);
		let edge_rtree = RTree::bulk_load(edges);

		let mask = MaskGeometry {
			polygon_mercator: Arc::new(multi),
			edge_rtree: Arc::new(edge_rtree),
			bounds_mercator: [0.0, 0.0, 100.0, 100.0],
			world_bounds_mercator: [0.0, 0.0, 100.0, 100.0],
			buffer_meters: 0.0,
			blur_meters: 0.0,
			blur_function: BlurFunction::Linear,
			outer_threshold: 0.0,
			invert: false,
			ground: false,
		};

		// Point inside
		assert!(mask.contains_point_rtree(50.0, 50.0));
		assert!(mask.contains_point_rtree(10.0, 10.0));
		assert!(mask.contains_point_rtree(90.0, 90.0));

		// Point outside
		assert!(!mask.contains_point_rtree(-10.0, 50.0));
		assert!(!mask.contains_point_rtree(110.0, 50.0));
		assert!(!mask.contains_point_rtree(50.0, -10.0));
		assert!(!mask.contains_point_rtree(50.0, 110.0));
	}

	#[test]
	fn test_compute_alpha_grid_fully_inside() {
		// Create a large polygon that fully contains the test tile
		let ring = LineString::from(vec![
			[-1000.0, -1000.0],
			[1000.0, -1000.0],
			[1000.0, 1000.0],
			[-1000.0, 1000.0],
			[-1000.0, -1000.0],
		]);
		let poly = Polygon::new(ring, vec![]);
		let multi = MultiPolygon(vec![poly]);

		let edges = extract_edges(&multi);
		let edge_rtree = RTree::bulk_load(edges);

		let mask = MaskGeometry {
			polygon_mercator: Arc::new(multi),
			edge_rtree: Arc::new(edge_rtree),
			bounds_mercator: [-1000.0, -1000.0, 1000.0, 1000.0],
			world_bounds_mercator: [-1000.0, -1000.0, 1000.0, 1000.0],
			buffer_meters: 0.0,
			blur_meters: 0.0,
			blur_function: BlurFunction::Linear,
			outer_threshold: 0.0,
			invert: false,
			ground: false,
		};

		// Tile fully inside the polygon
		let alpha = mask.compute_alpha_grid([0.0, 0.0, 100.0, 100.0], 16, 16);

		// All pixels should be opaque
		assert!(alpha.iter().all(|&a| a == 255));
	}

	#[test]
	fn test_compute_alpha_grid_fully_outside() {
		// Create a polygon far from the test tile
		let ring = LineString::from(vec![
			[10000.0, 10000.0],
			[11000.0, 10000.0],
			[11000.0, 11000.0],
			[10000.0, 11000.0],
			[10000.0, 10000.0],
		]);
		let poly = Polygon::new(ring, vec![]);
		let multi = MultiPolygon(vec![poly]);

		let edges = extract_edges(&multi);
		let edge_rtree = RTree::bulk_load(edges);

		let mask = MaskGeometry {
			polygon_mercator: Arc::new(multi),
			edge_rtree: Arc::new(edge_rtree),
			bounds_mercator: [10000.0, 10000.0, 11000.0, 11000.0],
			world_bounds_mercator: [10000.0, 10000.0, 11000.0, 11000.0],
			buffer_meters: 0.0,
			blur_meters: 0.0,
			blur_function: BlurFunction::Linear,
			outer_threshold: 0.0,
			invert: false,
			ground: false,
		};

		// Tile fully outside the polygon
		let alpha = mask.compute_alpha_grid([0.0, 0.0, 100.0, 100.0], 16, 16);

		// All pixels should be transparent
		assert!(alpha.iter().all(|&a| a == 0));
	}

	/// A mask per zoom level holds the geometry once (#352).
	#[test]
	fn a_mask_with_another_edge_shares_the_geometry() {
		let square = MultiPolygon(vec![Polygon::new(
			LineString::from(vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0), (0.0, 0.0)]),
			vec![],
		)]);
		let mask = MaskGeometry::from_mercator(square, 0.0, 0.0, BlurFunction::default())
			.unwrap()
			.inverted(true);
		let other = mask.with_edge(30.0, -5.0);
		assert!(Arc::ptr_eq(&mask.edge_rtree, &other.edge_rtree));
		assert_eq!(
			(other.buffer_meters, other.blur_meters),
			(30.0, 0.0),
			"a negative blur is none"
		);
		assert!(other.invert, "it stays inverted");
		assert_eq!(
			other.outer_threshold, -30.0,
			"inverted, the buffer pulls the ramp's end inwards"
		);
	}
}
