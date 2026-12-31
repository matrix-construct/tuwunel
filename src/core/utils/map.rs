//! Helpers over ordered maps.
//!
//! [`raise`] keeps the greatest value seen for each key, and [`copied`] iterates
//! over copies of a map's entries.

use std::collections::BTreeMap;

/// Raises the value held for `key` to `value`, inserting it when none is held.
///
/// A lower value than the one held changes nothing, so the map keeps each key's
/// highest value whatever order the values arrive in.
pub fn raise<K, V>(map: &mut BTreeMap<K, V>, key: K, value: V)
where
	K: Ord,
	V: Copy + Ord,
{
	let held = map.entry(key).or_insert(value);

	*held = value.max(*held);
}

/// Iterates over copies of a map's entries, in the order of their keys.
///
/// The iterator borrows the map; the pairs it yields do not, so they can be
/// merged with another sequence's or outlive the map.
pub fn copied<K, V>(map: &BTreeMap<K, V>) -> impl Iterator<Item = (K, V)> + '_
where
	K: Copy,
	V: Copy,
{
	map.iter().map(|(&key, &value)| (key, value))
}
