//! Joining what several styles need into one requirement.
//!
//! The result keeps everything that at least one of the styles draws, so each of them draws the
//! same from the reduced tiles as from the original ones. That needs nothing beyond the unions here:
//! a style's own requirement already lists every property its filters read, so a feature that
//! another style contributed answers this style's filters as before.

use std::collections::btree_map::Entry;

use super::{
	ir::{KeepEntry, LayerRequirement, Predicate, Properties, Requirement},
	simplify::simplify,
};

impl Requirement {
	/// Adds what `other` needs.
	///
	/// Styles of one family repeat most of their filters. Joining them per zoom range, rather than
	/// listing them after each other, lets the repetition go: 25 themes need no longer a filter than
	/// one.
	pub fn merge(&mut self, other: Requirement) {
		for (name, layer) in other.layers {
			match self.layers.entry(name) {
				Entry::Vacant(entry) => {
					entry.insert(layer);
				}
				Entry::Occupied(mut entry) => entry.get_mut().merge(layer),
			}
		}
	}
}

impl LayerRequirement {
	fn merge(&mut self, other: LayerRequirement) {
		self.properties.merge(other.properties);

		// No entry at all means that every feature is kept (see `feature_expressions`), which the
		// entries of the other style must not narrow.
		if self.keep.is_empty() || other.keep.is_empty() {
			self.keep.clear();
			return;
		}
		for entry in other.keep {
			let same_zooms = |e: &&mut KeepEntry| e.minzoom == entry.minzoom && e.maxzoom == entry.maxzoom;
			match self.keep.iter_mut().find(same_zooms) {
				None => self.keep.push(entry),
				// An entry without a predicate keeps everything, whatever the other one asks for.
				Some(existing) => {
					existing.predicate = match (existing.predicate.take(), entry.predicate) {
						(Some(a), Some(b)) => Some(simplify(Predicate::Or(vec![a, b]))),
						_ => None,
					};
				}
			}
		}
	}
}

impl Properties {
	fn merge(&mut self, other: Properties) {
		match (&mut *self, other) {
			(Properties::Listed(names), Properties::Listed(others)) => {
				for (name, zooms) in others {
					names
						.entry(name)
						.and_modify(|range| {
							*range = (*range.start()).min(*zooms.start())..=(*range.end()).max(*zooms.end());
						})
						.or_insert(zooms);
				}
			}
			_ => *self = Properties::All,
		}
	}
}

// ───────────────────────── TESTS ─────────────────────────
#[cfg(test)]
mod tests {
	use std::collections::BTreeSet;

	use pretty_assertions::assert_eq;

	use super::*;
	use crate::reduce::{feature_expressions, from_style};

	fn requirement(layers: &str) -> Requirement {
		from_style(&format!("{{\"layers\":{layers}}}"), 14, &[], &BTreeSet::new()).unwrap()
	}

	fn merged(a: &str, b: &str) -> Requirement {
		let mut requirement_a = requirement(a);
		requirement_a.merge(requirement(b));
		requirement_a
	}

	#[test]
	fn a_style_merged_with_itself_stays_as_it_is() {
		let style = r#"[
			{"id":"a","source-layer":"water","filter":["any",["==","kind","lake"],["has","name"]],"minzoom":5},
			{"id":"b","source-layer":"streets","filter":["==","kind","path"],"paint":{"c":["get","surface"]}}
		]"#;
		assert_eq!(merged(style, style), requirement(style));
	}

	#[test]
	fn filters_for_the_same_zooms_become_one() {
		let result = merged(
			r#"[{"id":"a","source-layer":"streets","filter":["==","kind","path"]}]"#,
			r#"[{"id":"a","source-layer":"streets","filter":["==","kind","track"]}]"#,
		);
		let single = requirement(
			r#"[
				{"id":"a","source-layer":"streets","filter":["==","kind","path"]},
				{"id":"b","source-layer":"streets","filter":["==","kind","track"]}
			]"#,
		);
		assert_eq!(feature_expressions(&result), feature_expressions(&single));
		assert_eq!(result.layers["streets"].keep.len(), 1);
	}

	#[test]
	fn a_style_that_keeps_everything_wins() {
		let all = r#"[{"id":"a","source-layer":"water","paint":{"c":["properties"]}}]"#;
		let some = r#"[{"id":"a","source-layer":"water","filter":["==","kind","lake"]}]"#;
		for (a, b) in [(all, some), (some, all)] {
			let layer = merged(a, b).layers["water"].clone();
			assert_eq!(layer.properties, Properties::All);
			assert_eq!(layer.keep[0].predicate, None);
		}
	}

	#[test]
	fn a_layer_without_entries_keeps_everything() {
		let some = requirement(r#"[{"id":"a","source-layer":"water","filter":["==","kind","lake"]}]"#);
		let mut undescribed = some.clone();
		undescribed.layers.get_mut("water").unwrap().keep.clear();
		for (mut a, b) in [(some.clone(), undescribed.clone()), (undescribed, some)] {
			a.merge(b);
			assert_eq!(feature_expressions(&a), []);
		}
	}
}
