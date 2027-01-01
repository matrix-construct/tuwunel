//! The walk from a power event through an auth chain whose events share their
//! own auth events.
//!
//! Each reference may cost one fetch, and each root one more. Without that bound
//! the fetches double at every layer of the chain.

use std::{
	collections::HashMap,
	future::ready,
	sync::atomic::{AtomicUsize, Ordering},
};

use ruma::{OwnedEventId, UserId, events::TimelineEventType};
use serde_json::{json, value::to_raw_value as to_raw_json_value};

use super::{
	super::{ConflictedSet, power_sort::add_event_auth_chain},
	alice, bob, event_id, member_content_join, not_found, to_pdu_event,
};
use crate::{Event, PduEvent};

const LAYERS: usize = 10;

/// Each pair of joins cites the pair before it.
///
/// Every join but the last two then has two referrers, and a walk that repeats
/// one join repeats everything below it.
#[tokio::test]
async fn an_event_with_two_referrers_is_walked_once() {
	let roots = ["FIRST", "LATER"].map(power_levels);
	let layers = 0..=LAYERS;
	let events: HashMap<OwnedEventId, PduEvent> = layers
		.flat_map(|layer| [join("A", layer, alice()), join("B", layer, bob())])
		.chain(roots)
		.map(|event| (event.event_id().to_owned(), event))
		.collect();

	let conflicted: ConflictedSet = events.keys().cloned().collect();
	let fetches = AtomicUsize::new(0);
	let fetch = |id: OwnedEventId| {
		fetches.fetch_add(1, Ordering::Relaxed);
		ready(events.get(&id).cloned().ok_or_else(not_found))
	};

	let walk = async |graph, root| {
		add_event_auth_chain(&conflicted, graph, event_id(root), &fetch, 0)
			.await
			.unwrap()
	};

	let graph = walk(HashMap::new(), "FIRST").await;
	let first = fetches.load(Ordering::Relaxed);
	let references = graph.values().flatten().count();

	assert_eq!(graph.len(), events.len() - 1, "the walk reaches every event below its root");
	assert!(first <= references + 1, "{first} fetches for {references} references");

	let graph = walk(graph, "LATER").await;

	assert_eq!(graph.len(), events.len());
	assert_eq!(fetches.into_inner(), first + 1, "a later root fetches only itself");

	for (id, references) in &graph {
		assert!(references.iter().eq(events[id].auth_events()), "{id} keeps what it cites");
	}
}

fn power_levels(name: &str) -> PduEvent {
	let user = alice();

	to_pdu_event(
		name,
		user,
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { user: 100 } })).unwrap(),
		&pair(LAYERS),
		&[],
	)
}

fn join(name: &str, layer: usize, user: &UserId) -> PduEvent {
	let below = layer.checked_sub(1).map(pair);
	let auth_events = below.as_slice().as_flattened();

	to_pdu_event(
		&format!("{name}{layer}"),
		user,
		TimelineEventType::RoomMember,
		Some(user.as_str()),
		member_content_join(),
		auth_events,
		&[],
	)
}

fn pair(layer: usize) -> [String; 2] { ["A", "B"].map(|name| format!("{name}{layer}")) }
