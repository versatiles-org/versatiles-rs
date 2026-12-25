use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use geo_types::{Geometry, Point};
use versatiles_container::{SourceType, Tile, TileSource, TileSourceMetadata, Traversal};
use versatiles_core::{TileBBox, TileCompression, TileCoord, TileFormat, TileJSON, TilePyramid, TileStream};
use versatiles_geometry::{
	geo::GeoFeature,
	vector_tile::{VectorTile, VectorTileLayer},
};

#[derive(Debug)]
pub struct DummyVectorSource {
	#[expect(
		clippy::type_complexity,
		reason = "layers of features of key/value pairs; the shape is the documentation"
	)]
	data: Arc<Vec<(String, Vec<Vec<(String, String)>>)>>,
	metadata: TileSourceMetadata,
	tilejson: TileJSON,
	/// Extent of every layer.
	extent: u32,
	/// Whether `tile_stream` fails, for tests of the error paths around it.
	failing_streams: bool,
}

impl DummyVectorSource {
	#[expect(
		clippy::type_complexity,
		reason = "layers of features of key/value pairs; the shape is the documentation"
	)]
	pub fn new(layers: &[(&str, &[&[(&str, &str)]])], pyramid: Option<TilePyramid>) -> Self {
		// Convert the layers input into the required data structure
		let data: Vec<(String, Vec<Vec<(String, String)>>)> = layers
			.iter()
			.map(|(name, layer)| {
				let converted_layer = layer
					.iter()
					.map(|feature| {
						feature
							.iter()
							.map(|(key, value)| (key.to_string(), value.to_string()))
							.collect()
					})
					.collect();
				(name.to_string(), converted_layer)
			})
			.collect();

		// Initialize the parameters with the given bounding box or a default one
		let tile_pyramid = pyramid.unwrap_or_else(|| TilePyramid::new_full_up_to(8));
		let metadata = TileSourceMetadata::new(
			TileFormat::MVT,
			TileCompression::Uncompressed,
			Traversal::ANY,
			Some(tile_pyramid),
		);

		let mut tilejson = TileJSON::default();
		tilejson
			.set_string("name", "dummy vector source")
			.expect("tilejson accepts string name");
		metadata.update_tilejson(&mut tilejson);

		DummyVectorSource {
			data: Arc::new(data),
			metadata,
			tilejson,
			extent: 4096,
			failing_streams: false,
		}
	}

	#[allow(dead_code, reason = "a test-support builder; used only under cfg(test)")]
	/// Builder helper to give the dummy source a TileJSON `attribution`, used by
	/// tests that exercise multi-source metadata merging.
	#[must_use]
	pub fn with_attribution(mut self, attribution: &str) -> Self {
		self
			.tilejson
			.set_string("attribution", attribution)
			.expect("tilejson accepts string attribution");
		self
	}

	#[allow(dead_code, reason = "a test-support setter; used only under cfg(test)")]
	pub fn set_traversal(&mut self, traversal: Traversal) {
		self.metadata.set_traversal(traversal);
	}

	#[allow(dead_code, reason = "a test-support setter; used only under cfg(test)")]
	pub fn set_preferred_traversal(&mut self, traversal: Traversal) {
		self.metadata.set_preferred_traversal(traversal);
	}

	#[allow(dead_code, reason = "a test-support setter; used only under cfg(test)")]
	/// Gives every layer this extent instead of 4096.
	pub fn set_extent(&mut self, extent: u32) {
		self.extent = extent;
	}

	#[allow(dead_code, reason = "a test-support setter; used only under cfg(test)")]
	/// Makes `tile_stream` fail, as a source whose storage is unreadable does.
	pub fn set_failing_streams(&mut self) {
		self.failing_streams = true;
	}
}

#[async_trait]
impl TileSource for DummyVectorSource {
	fn source_type(&self) -> Arc<SourceType> {
		SourceType::new_container("dummy vector source", "dummy")
	}

	fn metadata(&self) -> &TileSourceMetadata {
		&self.metadata
	}

	fn tilejson(&self) -> &TileJSON {
		&self.tilejson
	}

	async fn tile(&self, coord: &TileCoord) -> Result<Option<Tile>> {
		if let Some(pyramid) = self.metadata.tile_pyramid()
			&& !pyramid.includes_coord(coord)
		{
			return Ok(None);
		}

		let mut layers = vec![];

		// Iterate over each layer and convert features
		for (name, features_def) in self.data.as_ref() {
			let mut features: Vec<GeoFeature> = vec![];

			// Create features for the current layer
			for properties in features_def {
				let mut feature = GeoFeature::new(Geometry::Point(Point::new(1.0, 2.0)));
				feature.set_property("x".to_string(), coord.x);
				feature.set_property("y".to_string(), coord.y);
				feature.set_property("z".to_string(), coord.level);

				for (key, value) in properties {
					feature.set_property(key.clone(), value.clone());
				}

				features.push(feature);
			}

			// Add the layer to the layers vector
			layers.push(VectorTileLayer::from_features(name.clone(), features, self.extent, 1)?);
		}

		let vector_tile = VectorTile::new(layers);
		let tile = Tile::from_vector(vector_tile, TileFormat::MVT)?;

		// Create a vector tile from the layers and convert it to a blob
		Ok(Some(tile))
	}

	async fn tile_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, Tile>> {
		log::trace!("dummy_vector_source::tile_stream {bbox:?}");
		anyhow::ensure!(!self.failing_streams, "dummy vector source: the disk is on fire");
		let data = Arc::clone(&self.data);
		let extent = self.extent;
		let tile_pyramid = self.metadata.tile_pyramid();

		Ok(TileStream::from_bbox_parallel(bbox, move |coord| {
			if let Some(pyramid) = &tile_pyramid
				&& !pyramid.includes_coord(&coord)
			{
				return None;
			}

			let mut layers = vec![];

			for (name, features_def) in data.as_ref() {
				let mut features: Vec<GeoFeature> = vec![];

				for properties in features_def {
					let mut feature = GeoFeature::new(Geometry::Point(Point::new(1.0, 2.0)));
					feature.set_property("x".to_string(), coord.x);
					feature.set_property("y".to_string(), coord.y);
					feature.set_property("z".to_string(), coord.level);

					for (key, value) in properties {
						feature.set_property(key.clone(), value.clone());
					}

					features.push(feature);
				}

				layers.push(VectorTileLayer::from_features(name.clone(), features, extent, 1).ok()?);
			}

			let vector_tile = VectorTile::new(layers);
			let tile = Tile::from_vector(vector_tile, TileFormat::MVT).ok()?;

			Some(tile)
		}))
	}

	async fn tile_coord_stream(&self, bbox: TileBBox) -> Result<TileStream<'static, ()>> {
		let bbox = self.metadata.intersection_bbox(&bbox);
		// The pyramid's own coordinates, as `tile_stream` yields them: its
		// bounding box also holds the gaps of a sparse pyramid.
		let tile_pyramid = self.metadata.tile_pyramid();
		Ok(TileStream::from_iter_coord(
			bbox.into_iter_coords_zorder(),
			move |coord| {
				tile_pyramid
					.as_ref()
					.is_none_or(|pyramid| pyramid.includes_coord(&coord))
					.then_some(())
			},
		))
	}
}

#[cfg(test)]
mod tests {
	use versatiles_core::GeoBBox;

	use super::*;

	#[tokio::test]
	async fn test_tile() {
		let source = DummyVectorSource::new(
			&[("layer1", &[&[("key1", "value1"), ("key2", "value2")]])],
			Some(TilePyramid::from_geo_bbox(0, 8, &GeoBBox::new(-180.0, -90.0, 0.0, 0.0).unwrap()).unwrap()),
		);

		assert!(
			source
				.metadata()
				.tile_pyramid()
				.unwrap()
				.includes_coord(&TileCoord::new(8, 0, 200).unwrap())
		);

		let coord = TileCoord::new(8, 0, 150).unwrap();
		let tile_data = source.tile(&coord).await.unwrap();

		assert!(tile_data.is_some());

		let coord = TileCoord::new(8, 100, 100).unwrap();
		let tile_data = source.tile(&coord).await.unwrap();

		assert!(tile_data.is_none());
	}

	#[test]
	fn test_dummy_vector_source_tilejson() {
		let source = DummyVectorSource::new(
			&[("layer1", &[&[("key1", "value1")]])],
			Some(TilePyramid::from_geo_bbox(3, 15, &GeoBBox::new(-180.0, -90.0, 0.0, 0.0).unwrap()).unwrap()),
		);
		assert_eq!(
			source.tilejson().to_pretty_lines(100),
			[
				"{",
				"  \"bounds\": [-180, -85.051129, 0, 0],",
				"  \"maxzoom\": 15,",
				"  \"minzoom\": 3,",
				"  \"name\": \"dummy vector source\",",
				"  \"tile_format\": \"application/vnd.mapbox-vector-tile\",",
				"  \"tile_schema\": \"other\",",
				"  \"tile_type\": \"vector\",",
				"  \"tilejson\": \"3.0.0\"",
				"}"
			]
		);
	}
}
