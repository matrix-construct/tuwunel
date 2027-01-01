mod in_order_tiebreak;
mod power_auth_walk;
mod power_event_projection;

use std::{
	collections::HashMap,
	future::ready,
	io::Error as IoError,
	iter::once,
	sync::atomic::{AtomicUsize, Ordering},
};

use futures::{StreamExt, TryStreamExt};
use maplit::hashmap;
use rand::seq::SliceRandom;
use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, UserId,
	api::error::ErrorKind::InvalidParam,
	events::{
		StateEventType, TimelineEventType,
		room::{
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			power_levels::UserPowerLevel,
		},
	},
	int,
	room_version_rules::RoomVersionRules,
	uint,
};
use serde_json::{json, value::to_raw_value as to_raw_json_value};
use tokio::sync::{Notify, watch::channel as watch_channel};
use tuwunel_core::{Err, Error, Result, debug, err, utils::stream::IterStream};

use super::{
	AuthSet, ConflictMap, ConflictedSet, StateMap,
	auth_difference::auth_difference,
	power_sort::{
		add_event_auth_chain, is_power_event_id, power_level_for_sender, power_sort as sort_power,
	},
	test_utils::{
		INITIAL_EVENTS, TestStore, alice, bob, charlie, do_check, ella, event_id,
		member_content_ban, member_content_join, not_found, room_id, to_init_pdu_event,
		to_pdu_event, zara,
	},
};
use crate::{Event, EventTypeExt, PduEvent};

async fn test_event_sort() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let rules = RoomVersionRules::V6;
	let events = INITIAL_EVENTS();

	let auth_chain = Default::default();

	let sorted_power_events = super::power_sort(&rules, &auth_chain, &async |id| {
		events.get(&id).cloned().ok_or_else(not_found)
	})
	.await
	.unwrap();

	let sorted_power_events = sorted_power_events
		.iter()
		.stream()
		.map(AsRef::as_ref);

	let resolved_power =
		super::iterative_auth_check(&rules, sorted_power_events, StateMap::new(), &async |id| {
			events.get(&id).cloned().ok_or_else(not_found)
		})
		.await
		.expect("iterative auth check failed on resolved events");

	// don't remove any events so we know it sorts them all correctly
	let mut events_to_sort = events.keys().cloned().collect::<Vec<_>>();

	events_to_sort.shuffle(&mut rand::rng());

	let power_level = resolved_power
		.get(&(StateEventType::RoomPowerLevels, "".into()))
		.cloned();

	let events_to_sort = events_to_sort.iter().stream().map(AsRef::as_ref);

	let sorted_event_ids = super::mainline_sort(power_level, events_to_sort, &async |id| {
		events.get(&id).cloned().ok_or_else(not_found)
	})
	.await
	.unwrap();

	assert_eq!(
		vec![
			"$CREATE:foo",
			"$IMA:foo",
			"$IPOWER:foo",
			"$IJR:foo",
			"$IMB:foo",
			"$IMC:foo",
			"$START:foo",
			"$END:foo"
		],
		sorted_event_ids
			.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
	);
}

#[tokio::test]
async fn sort() {
	for _ in 0..20 {
		// since we shuffle the eventIds before we sort them introducing randomness
		// seems like we should test this a few times
		test_event_sort().await;
	}
}

#[tokio::test]
async fn ban_vs_power_level() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = &[
		to_init_pdu_event(
			"PA",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"MA",
			alice(),
			TimelineEventType::RoomMember,
			Some(alice().to_string().as_str()),
			member_content_join(),
		),
		to_init_pdu_event(
			"MB",
			alice(),
			TimelineEventType::RoomMember,
			Some(bob().to_string().as_str()),
			member_content_ban(),
		),
		to_init_pdu_event(
			"PB",
			bob(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
	];

	let edges = vec![vec!["END", "MB", "MA", "PA", "START"], vec!["END", "PA", "PB"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec!["PA", "MA", "MB"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn topic_basic() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = vec![
		to_init_pdu_event(
			"T1",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"PA1",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"T2",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"PA2",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 0 } })).unwrap(),
		),
		to_init_pdu_event(
			"PB",
			bob(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"T3",
			bob(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
	];

	let edges =
		vec![vec!["END", "PA2", "T2", "PA1", "T1", "START"], vec!["END", "T3", "PB", "PA1"]]
			.into_iter()
			.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
			.collect::<Vec<_>>();

	let expected_state_ids = vec!["PA2", "T2"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(&events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn topic_reset() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = &[
		to_init_pdu_event(
			"T1",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"PA",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"T2",
			bob(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"MB",
			alice(),
			TimelineEventType::RoomMember,
			Some(bob().to_string().as_str()),
			member_content_ban(),
		),
	];

	let edges = vec![vec!["END", "MB", "T2", "PA", "T1", "START"], vec!["END", "T1"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec!["T1", "MB", "PA"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn join_rule_evasion() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = &[
		to_init_pdu_event(
			"JR",
			alice(),
			TimelineEventType::RoomJoinRules,
			Some(""),
			to_raw_json_value(&RoomJoinRulesEventContent::new(JoinRule::Private)).unwrap(),
		),
		to_init_pdu_event(
			"ME",
			ella(),
			TimelineEventType::RoomMember,
			Some(ella().to_string().as_str()),
			member_content_join(),
		),
	];

	let edges = vec![vec!["END", "JR", "START"], vec!["END", "ME", "START"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec![event_id("JR")];

	do_check(events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn offtopic_power_level() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = &[
		to_init_pdu_event(
			"PA",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"PB",
			bob(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50, charlie(): 50 } }))
				.unwrap(),
		),
		to_init_pdu_event(
			"PC",
			charlie(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50, charlie(): 0 } }))
				.unwrap(),
		),
	];

	let edges = vec![vec!["END", "PC", "PB", "PA", "START"], vec!["END", "PA"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec!["PC"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn topic_setting() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let events = vec![
		to_init_pdu_event(
			"T1",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"PA1",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"T2",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"PA2",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 0 } })).unwrap(),
		),
		to_init_pdu_event(
			"PB",
			bob(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
		),
		to_init_pdu_event(
			"T3",
			bob(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"MZ1",
			zara(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
		to_init_pdu_event(
			"T4",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			to_raw_json_value(&json!({})).unwrap(),
		),
	];

	let edges = vec![vec!["END", "T4", "MZ1", "PA2", "T2", "PA1", "T1", "START"], vec![
		"END", "MZ1", "T3", "PB", "PA1",
	]]
	.into_iter()
	.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
	.collect::<Vec<_>>();

	let expected_state_ids = vec!["T4", "PA2"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(&events, edges, expected_state_ids).await;
}

#[tokio::test]
async fn event_map_none() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let mut store = TestStore(hashmap! {});

	// build up the DAG
	let (state_at_bob, state_at_charlie, expected) = store.set_up();

	let ev_map = store.0.clone();
	let state_sets = [state_at_bob, state_at_charlie];
	let auth_chains = state_sets
		.iter()
		.map(|map| {
			store
				.auth_event_ids(room_id(), map.values().cloned().collect())
				.unwrap()
		})
		.collect::<Vec<_>>();

	let rules = RoomVersionRules::V1;
	let resolved = match super::resolve(
		&rules,
		state_sets.into_iter().stream(),
		auth_chains.into_iter().stream(),
		&ev_map,
		false,
	)
	.await
	{
		| Ok(state) => state,
		| Err(e) => panic!("{e}"),
	};

	assert_eq!(expected, resolved);
}

#[tokio::test]
#[expect(
	clippy::iter_on_single_items,
	clippy::iter_on_empty_collections
)]
async fn reverse_topological_power_sort() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let graph = hashmap! {
		event_id("l") => [event_id("o")].into_iter().collect(),
		event_id("m") => [event_id("n"), event_id("o")].into_iter().collect(),
		event_id("n") => [event_id("o")].into_iter().collect(),
		event_id("o") => [].into_iter().collect(), // "o" has zero outgoing edges but 4 incoming edges
		event_id("p") => [event_id("o")].into_iter().collect(),
	};

	let res = super::super::topological_sort(graph, &async |_id| {
		Ok((int!(0).into(), MilliSecondsSinceUnixEpoch(uint!(0))))
	})
	.await
	.unwrap();

	assert_eq!(
		vec!["o", "l", "n", "m", "p"],
		res.iter()
			.map(ToString::to_string)
			.map(|s| s.replace('$', "").replace(":foo", ""))
			.collect::<Vec<_>>()
	);
}

#[tokio::test]
#[expect(
	clippy::iter_on_single_items,
	clippy::iter_on_empty_collections
)]
async fn topological_sort_dangling_references() {
	// A dangling reference (absent "x") must not drop "a" or its dependent "b".
	let graph = hashmap! {
		event_id("a") => [event_id("x")].into_iter().collect(),
		event_id("b") => [event_id("a")].into_iter().collect(),
		event_id("c") => [].into_iter().collect(),
	};

	let res = super::super::topological_sort(graph, &async |_id| {
		Ok((int!(0).into(), MilliSecondsSinceUnixEpoch(uint!(0))))
	})
	.await
	.unwrap();

	assert_eq!(
		vec!["a", "b", "c"],
		res.iter()
			.map(ToString::to_string)
			.map(|s| s.replace('$', "").replace(":foo", ""))
			.collect::<Vec<_>>()
	);
}

#[tokio::test]
async fn ban_with_auth_chains() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);
	let ban = BAN_STATE_SET();

	let edges = vec![vec!["END", "MB", "PA", "START"], vec!["END", "IME", "MB"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec!["PA", "MB"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(&ban.values().cloned().collect::<Vec<_>>(), edges, expected_state_ids).await;
}

#[tokio::test]
async fn ban_with_auth_chains2() {
	_ = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);
	let init = INITIAL_EVENTS();
	let ban = BAN_STATE_SET();

	let mut inner = init.clone();
	inner.extend(ban);
	let store = TestStore(inner.clone());

	let state_set_a = [
		&inner[&event_id("CREATE")],
		&inner[&event_id("IJR")],
		&inner[&event_id("IMA")],
		&inner[&event_id("IMB")],
		&inner[&event_id("IMC")],
		&inner[&event_id("MB")],
		&inner[&event_id("PA")],
	]
	.iter()
	.map(|ev| {
		(
			ev.event_type()
				.with_state_key(ev.state_key().unwrap()),
			ev.event_id.clone(),
		)
	})
	.collect::<StateMap<_>>();

	let state_set_b = [
		&inner[&event_id("CREATE")],
		&inner[&event_id("IJR")],
		&inner[&event_id("IMA")],
		&inner[&event_id("IMB")],
		&inner[&event_id("IMC")],
		&inner[&event_id("IME")],
		&inner[&event_id("PA")],
	]
	.iter()
	.map(|ev| {
		(
			ev.event_type()
				.with_state_key(ev.state_key().unwrap()),
			ev.event_id.clone(),
		)
	})
	.collect::<StateMap<_>>();

	let ev_map = &store.0;
	let state_sets = [state_set_a, state_set_b];
	let auth_chains = state_sets
		.iter()
		.map(|map| {
			store
				.auth_event_ids(room_id(), map.values().cloned().collect())
				.unwrap()
		})
		.collect::<Vec<_>>();

	let resolved = match super::resolve(
		&RoomVersionRules::V6,
		state_sets.into_iter().stream(),
		auth_chains.into_iter().stream(),
		ev_map,
		false,
	)
	.await
	{
		| Ok(state) => state,
		| Err(e) => panic!("{e}"),
	};

	debug!(
		resolved = ?resolved
			.iter()
			.map(|((ty, key), id)| format!("(({ty}{key:?}), {id})"))
			.collect::<Vec<_>>(),
		"resolved state",
	);

	let expected = [
		"$CREATE:foo",
		"$IJR:foo",
		"$PA:foo",
		"$IMA:foo",
		"$IMB:foo",
		"$IMC:foo",
		"$MB:foo",
	];

	for id in expected.iter().map(|i| event_id(i)) {
		// make sure our resolved events are equal to the expected list
		assert!(resolved.values().any(|eid| eid == &id) || init.contains_key(&id), "{id}");
	}
	assert_eq!(expected.len(), resolved.len());
}

#[tokio::test]
async fn join_rule_with_auth_chain() {
	let join_rule = JOIN_RULE();

	let edges = vec![vec!["END", "JR", "START"], vec!["END", "IMZ", "START"]]
		.into_iter()
		.map(|list| list.into_iter().map(event_id).collect::<Vec<_>>())
		.collect::<Vec<_>>();

	let expected_state_ids = vec!["JR"]
		.into_iter()
		.map(event_id)
		.collect::<Vec<_>>();

	do_check(&join_rule.values().cloned().collect::<Vec<_>>(), edges, expected_state_ids).await;
}

#[expect(non_snake_case)]
fn BAN_STATE_SET() -> HashMap<OwnedEventId, PduEvent> {
	vec![
		to_pdu_event(
			"PA",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
			&["CREATE", "IMA", "IPOWER"], // auth_events
			&["START"],                   // prev_events
		),
		to_pdu_event(
			"PB",
			alice(),
			TimelineEventType::RoomPowerLevels,
			Some(""),
			to_raw_json_value(&json!({ "users": { alice(): 100, bob(): 50 } })).unwrap(),
			&["CREATE", "IMA", "IPOWER"],
			&["END"],
		),
		to_pdu_event(
			"MB",
			alice(),
			TimelineEventType::RoomMember,
			Some(ella().as_str()),
			member_content_ban(),
			&["CREATE", "IMA", "PB"],
			&["PA"],
		),
		to_pdu_event(
			"IME",
			ella(),
			TimelineEventType::RoomMember,
			Some(ella().as_str()),
			member_content_join(),
			&["CREATE", "IJR", "PA"],
			&["MB"],
		),
	]
	.into_iter()
	.map(|ev| (ev.event_id.clone(), ev))
	.collect()
}

#[expect(non_snake_case)]
fn JOIN_RULE() -> HashMap<OwnedEventId, PduEvent> {
	vec![
		to_pdu_event(
			"JR",
			alice(),
			TimelineEventType::RoomJoinRules,
			Some(""),
			to_raw_json_value(&json!({ "join_rule": "invite" })).unwrap(),
			&["CREATE", "IMA", "IPOWER"],
			&["START"],
		),
		to_pdu_event(
			"IMZ",
			zara(),
			TimelineEventType::RoomPowerLevels,
			Some(zara().as_str()),
			member_content_join(),
			&["CREATE", "JR", "IPOWER"],
			&["START"],
		),
	]
	.into_iter()
	.map(|ev| (ev.event_id.clone(), ev))
	.collect()
}

macro_rules! state_set {
    ($($kind:expr => $key:expr => $id:expr),* $(,)?) => {{
        let mut x = StateMap::new();
        $(
            x.insert(($kind, $key.into()), $id);
        )*
        x
    }};
}

#[tokio::test]
async fn split_conflicted_state_set_conflicted_unique_state_keys() {
	let (unconflicted, conflicted) = super::split_conflicted_state(
		[
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
			state_set![StateEventType::RoomMember => "@b:hs1" => 1],
			state_set![StateEventType::RoomMember => "@c:hs1" => 2],
		]
		.into_iter()
		.stream(),
	)
	.await;

	let (unconflicted, conflicted): (StateMap<_>, StateMap<_>) =
		(unconflicted.into_iter().collect(), conflicted.into_iter().collect());

	assert_eq!(unconflicted, StateMap::new());
	assert_eq!(conflicted, state_set![
		StateEventType::RoomMember => "@a:hs1" => once(0).collect(),
		StateEventType::RoomMember => "@b:hs1" => once(1).collect(),
		StateEventType::RoomMember => "@c:hs1" => once(2).collect(),
	],);
}

#[tokio::test]
async fn split_conflicted_state_set_conflicted_same_state_key() {
	let (unconflicted, conflicted) = super::split_conflicted_state(
		[
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
			state_set![StateEventType::RoomMember => "@a:hs1" => 1],
			state_set![StateEventType::RoomMember => "@a:hs1" => 2],
		]
		.into_iter()
		.stream(),
	)
	.await;

	let (unconflicted, mut conflicted): (StateMap<_>, StateMap<_>) =
		(unconflicted.into_iter().collect(), conflicted.into_iter().collect());

	// HashMap iteration order is random, so sort this before asserting on it
	for v in conflicted.values_mut() {
		v.sort_unstable();
	}

	assert_eq!(unconflicted, StateMap::new());
	assert_eq!(conflicted, state_set![
		StateEventType::RoomMember => "@a:hs1" => [0, 1, 2].into_iter().collect(),
	],);
}

#[tokio::test]
async fn split_conflicted_state_set_unconflicted() {
	let (unconflicted, conflicted) = super::split_conflicted_state(
		[
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
		]
		.into_iter()
		.stream(),
	)
	.await;

	let (unconflicted, conflicted): (StateMap<_>, StateMap<_>) =
		(unconflicted.into_iter().collect(), conflicted.into_iter().collect());

	assert_eq!(unconflicted, state_set![
		StateEventType::RoomMember => "@a:hs1" => 0,
	],);
	assert_eq!(conflicted, StateMap::new());
}

#[tokio::test]
async fn split_conflicted_state_set_mixed() {
	let (unconflicted, conflicted) = super::split_conflicted_state(
		[
			state_set![StateEventType::RoomMember => "@a:hs1" => 0],
			state_set![
				StateEventType::RoomMember => "@a:hs1" => 0,
				StateEventType::RoomMember => "@b:hs1" => 1,
			],
			state_set![
				StateEventType::RoomMember => "@a:hs1" => 0,
				StateEventType::RoomMember => "@c:hs1" => 2,
			],
		]
		.into_iter()
		.stream(),
	)
	.await;

	let (unconflicted, conflicted): (StateMap<_>, StateMap<_>) =
		(unconflicted.into_iter().collect(), conflicted.into_iter().collect());

	assert_eq!(unconflicted, state_set![
		StateEventType::RoomMember => "@a:hs1" => 0,
	],);
	assert_eq!(conflicted, state_set![
		StateEventType::RoomMember => "@b:hs1" => once(1).collect(),
		StateEventType::RoomMember => "@c:hs1" => once(2).collect(),
	],);
}

#[test]
fn auth_set_from_iter_deduplicates() {
	let duplicate = event_id("duplicate");
	let distinct = event_id("distinct");
	let ids: Vec<_> = [duplicate.clone(), distinct.clone(), duplicate.clone()]
		.into_iter()
		.collect::<AuthSet<_>>()
		.into_iter()
		.collect();

	assert_eq!(ids.len(), 2);
	assert!(ids.contains(&duplicate));
	assert!(ids.contains(&distinct));
}

// `auth_difference` returns events in fewer than every input chain
// (∪Cᵢ - ∩Cᵢ), per the v2 state-res spec.
#[tokio::test]
async fn auth_difference_counts_repeated_ids_once_per_set() {
	let result = auth_difference_result([
		AuthSet::from_distinct(vec![event_id("e"), event_id("e"), event_id("f")]),
		auth_set(&["f"]),
	])
	.await;

	assert_eq!(result, [event_id("e")]);
}

fn auth_set(ids: &[&str]) -> AuthSet<OwnedEventId> { ids.iter().copied().map(event_id).collect() }

async fn auth_difference_result(
	sets: impl IntoIterator<Item = AuthSet<OwnedEventId>, IntoIter: Send> + Send,
) -> Vec<OwnedEventId> {
	let mut out: Vec<OwnedEventId> = auth_difference(sets.stream()).collect().await;

	out.sort();
	out
}

#[tokio::test]
async fn auth_difference_three_sets_partial_overlap() {
	// `a` is in all three sets so it is excluded; the other three are each
	// missing from one set so they make up the difference.
	let result = auth_difference_result([
		auth_set(&["a", "b", "c"]),
		auth_set(&["a", "b", "d"]),
		auth_set(&["a", "c", "d"]),
	])
	.await;

	assert_eq!(result, [event_id("b"), event_id("c"), event_id("d")]);
}

#[tokio::test]
async fn auth_difference_three_sets_full_overlap() {
	let result =
		auth_difference_result([auth_set(&["a"]), auth_set(&["a"]), auth_set(&["a"])]).await;

	assert!(result.is_empty(), "{result:?}");
}

#[tokio::test]
async fn auth_difference_two_sets() {
	let result = auth_difference_result([auth_set(&["a", "b"]), auth_set(&["a", "c"])]).await;

	assert_eq!(result, [event_id("b"), event_id("c")]);
}

#[tokio::test]
async fn auth_difference_no_sets() {
	let result = auth_difference_result([]).await;

	assert!(result.is_empty(), "{result:?}");
}

#[tokio::test]
async fn auth_difference_single_set() {
	let result = auth_difference_result([auth_set(&["a", "b", "c"])]).await;

	assert!(result.is_empty(), "{result:?}");
}

// The subgraph is only events on `auth_events` paths between conflicted events
// (MSC4297); a visited side branch must not leak in via a later sibling's path.

#[tokio::test]
async fn conflicted_subgraph_excludes_visited_side_branch() {
	let topic = || to_raw_json_value(&json!({})).unwrap();

	let events: HashMap<OwnedEventId, PduEvent> = vec![
		to_init_pdu_event("CONF_X", alice(), TimelineEventType::RoomTopic, Some(""), topic()),
		to_init_pdu_event("GHOST", alice(), TimelineEventType::RoomTopic, Some(""), topic()),
		to_pdu_event(
			"MID_B",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			topic(),
			&["CONF_X"],
			&[],
		),
		to_pdu_event(
			"MID_A",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			topic(),
			&["MID_B", "GHOST"],
			&[],
		),
		to_pdu_event(
			"CONF_S",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			topic(),
			&["MID_A", "GHOST"],
			&[],
		),
	]
	.into_iter()
	.map(|event| (event.event_id().to_owned(), event))
	.collect();

	let conflicted = [event_id("CONF_S"), event_id("CONF_X")];
	let conflicted: Vec<_> = conflicted.iter().collect();

	let mut subgraph: Vec<OwnedEventId> =
		super::conflicted_subgraph_dfs(&conflicted, &async |id| {
			events.get(&id).cloned().ok_or_else(not_found)
		})
		.try_collect()
		.await
		.expect("conflicted subgraph should resolve");

	subgraph.sort_unstable();

	assert_eq!(subgraph, vec![
		event_id("CONF_S"),
		event_id("CONF_X"),
		event_id("MID_A"),
		event_id("MID_B"),
	]);
}

#[tokio::test]
async fn conflicted_subgraph_waits_for_inflight_convergence() {
	let topic = || to_raw_json_value(&json!({})).unwrap();
	let s1 = event_id("S1");
	let s2 = event_id("S2");
	let t = event_id("T");
	let x = event_id("X");
	let y = event_id("Y");

	let events: HashMap<OwnedEventId, PduEvent> = vec![
		to_pdu_event("S1", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["X"], &[]),
		to_pdu_event("S2", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["Y"], &[]),
		to_init_pdu_event("T", alice(), TimelineEventType::RoomTopic, Some(""), topic()),
		to_pdu_event("X", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["T"], &[]),
		to_pdu_event("Y", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["X"], &[]),
	]
	.into_iter()
	.map(|event| (event.event_id().to_owned(), event))
	.collect();

	let x_started = Notify::new();
	let (y_returned, y_gate) = watch_channel(false);
	let x_fetches = AtomicUsize::new(0);
	let conflicted = vec![&s1, &s2, &t];

	let mut subgraph: Vec<OwnedEventId> =
		super::conflicted_subgraph_dfs(&conflicted, &async |id| {
			if id == s2 {
				x_started.notified().await;
			}

			if id == x {
				x_fetches.fetch_add(1, Ordering::Relaxed);
				x_started.notify_one();
				y_gate
					.clone()
					.wait_for(|returned| *returned)
					.await
					.expect("the Y fetch gate should remain open");
			}

			if id == y {
				y_returned
					.send(true)
					.expect("the X fetch should still be waiting");
			}

			events.get(&id).cloned().ok_or_else(not_found)
		})
		.try_collect()
		.await
		.expect("conflicted subgraph should resolve");

	subgraph.sort_unstable();

	assert_eq!(subgraph, vec![s1, s2, t, x, y]);
	assert_eq!(x_fetches.load(Ordering::Relaxed), 1);
}

// A walker that owns an unresolved node must prune an edge back to it rather
// than park on itself, which would strand the walker and truncate the result.
#[tokio::test]
async fn conflicted_subgraph_prunes_self_referential_auth_edge() {
	let topic = || to_raw_json_value(&json!({})).unwrap();
	let s = event_id("S");
	let t = event_id("T");

	let events: HashMap<OwnedEventId, PduEvent> = vec![
		to_pdu_event("S", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["X"], &[]),
		to_init_pdu_event("T", alice(), TimelineEventType::RoomTopic, Some(""), topic()),
		to_pdu_event("X", alice(), TimelineEventType::RoomTopic, Some(""), topic(), &["X"], &[]),
	]
	.into_iter()
	.map(|event| (event.event_id().to_owned(), event))
	.collect();

	let conflicted = vec![&s, &t];

	let subgraph: Vec<OwnedEventId> = super::conflicted_subgraph_dfs(&conflicted, &async |id| {
		events.get(&id).cloned().ok_or_else(not_found)
	})
	.try_collect()
	.await
	.expect("conflicted subgraph should resolve");

	assert!(subgraph.is_empty(), "a cyclic auth edge lies on no conflicted path");
}

#[tokio::test]
async fn conflicted_subgraph_distinguishes_missing_from_failure() {
	let topic = || to_raw_json_value(&json!({})).unwrap();
	let s = event_id("S");
	let t = event_id("T");
	let missing = event_id("MISSING");

	let events: HashMap<OwnedEventId, PduEvent> = vec![
		to_pdu_event(
			"S",
			alice(),
			TimelineEventType::RoomTopic,
			Some(""),
			topic(),
			&["MISSING"],
			&[],
		),
		to_init_pdu_event("T", alice(), TimelineEventType::RoomTopic, Some(""), topic()),
	]
	.into_iter()
	.map(|event| (event.event_id().to_owned(), event))
	.collect();

	let conflicted = vec![&s, &t];
	let missing_result: Result<Vec<OwnedEventId>> =
		super::conflicted_subgraph_dfs(&conflicted, &async |id| {
			events.get(&id).cloned().ok_or_else(not_found)
		})
		.try_collect()
		.await;

	let missing_result = missing_result.expect("missing auth event should prune the path");

	assert!(missing_result.is_empty(), "{missing_result:?}");

	let failure =
		super::conflicted_subgraph_dfs(&conflicted, &async |id| match events.get(&id) {
			| Some(event) => Ok(event.clone()),
			| None if id == missing => Err(err!(Database("injected subgraph fetch failure"))),
			| None => Err(not_found()),
		})
		.try_collect::<Vec<OwnedEventId>>()
		.await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn full_conflicted_set_distinguishes_missing_from_failure() {
	let a = event_id("A");
	let b = event_id("B");
	let conflicted: ConflictMap<OwnedEventId> = [(
		(StateEventType::RoomTopic, "".into()),
		[a.clone(), b.clone()].into_iter().collect(),
	)]
	.into();

	let auth_sets = Vec::<AuthSet<OwnedEventId>>::new();
	let fetch = |_id| ready(Result::<PduEvent>::Err(not_found()));
	let exists = |id| ready(Ok(id != a));

	let filtered = super::full_conflicted_set(
		&RoomVersionRules::V6,
		conflicted.clone(),
		auth_sets.clone().into_iter().stream(),
		(&fetch, &exists),
		false,
	)
	.await
	.expect("missing conflicted event should be omitted");

	let expected: ConflictedSet = once(b.clone()).collect();

	assert_eq!(filtered, expected);

	let exists = |id| {
		ready(match id {
			| id if id == b => Err!(Database("injected existence failure")),
			| _ => Ok(true),
		})
	};

	let failure = super::full_conflicted_set(
		&RoomVersionRules::V6,
		conflicted,
		auth_sets.into_iter().stream(),
		(&fetch, &exists),
		false,
	)
	.await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

// `mainline_sort`: events with no power-levels ancestor in their auth chain
// must sort before events whose deepest power-levels ancestor is the oldest
// in the mainline. Pre-fix the two classes shared sort key 0 and tiebroke on
// origin_server_ts.

#[tokio::test]
async fn mainline_sort_no_pl_ancestor_sorts_first() {
	let _guard = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_test_writer()
			.finish(),
	);

	let create = to_init_pdu_event(
		"CREATE",
		alice(),
		TimelineEventType::RoomCreate,
		Some(""),
		to_raw_json_value(&json!({ "creator": alice() })).unwrap(),
	);

	let pl1 = to_pdu_event(
		"PL1",
		alice(),
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { alice(): 100 } })).unwrap(),
		&["CREATE"],
		&["CREATE"],
	);

	let pl2 = to_pdu_event(
		"PL2",
		alice(),
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { alice(): 100 } })).unwrap(),
		&["CREATE", "PL1"],
		&["PL1"],
	);

	let pl3 = to_pdu_event(
		"PL3",
		alice(),
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { alice(): 100 } })).unwrap(),
		&["CREATE", "PL2"],
		&["PL2"],
	);

	// Event whose deepest PL ancestor is the oldest mainline PL.
	let oldest_rooted = to_pdu_event(
		"OLDEST_ROOTED",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
		&["CREATE", "PL1"],
		&["PL1"],
	);

	// Event whose deepest PL ancestor is the current mainline PL.
	let current_rooted = to_pdu_event(
		"CURRENT_ROOTED",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
		&["CREATE", "PL3"],
		&["PL3"],
	);

	// Event with no PL in its auth chain.
	let no_pl = to_pdu_event(
		"NO_PL",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
		&["CREATE"],
		&["CREATE"],
	);

	let events: HashMap<OwnedEventId, PduEvent> =
		[&create, &pl1, &pl2, &pl3, &oldest_rooted, &current_rooted, &no_pl]
			.into_iter()
			.cloned()
			.map(|e| (e.event_id().to_owned(), e))
			.collect();

	let to_sort = [event_id("OLDEST_ROOTED"), event_id("CURRENT_ROOTED"), event_id("NO_PL")];

	let sorted = super::mainline_sort(
		Some(event_id("PL3")),
		to_sort.iter().map(AsRef::as_ref).stream(),
		&async |id| events.get(&id).cloned().ok_or_else(not_found),
	)
	.await
	.unwrap();

	assert_eq!(sorted, vec![
		event_id("NO_PL"),
		event_id("OLDEST_ROOTED"),
		event_id("CURRENT_ROOTED"),
	]);
}

#[tokio::test]
async fn mainline_sort_omits_missing_remaining_event() {
	let present = to_init_pdu_event(
		"PRESENT",
		alice(),
		TimelineEventType::RoomCreate,
		Some(""),
		to_raw_json_value(&json!({ "creator": alice() })).unwrap(),
	);

	let present_id = present.event_id().to_owned();
	let events: HashMap<OwnedEventId, PduEvent> = [(present_id.clone(), present)].into();
	let to_sort = [present_id.clone(), event_id("MISSING")];
	let sorted = mainline_without_power(&to_sort, &async |id| {
		events.get(&id).cloned().ok_or_else(not_found)
	})
	.await
	.unwrap();

	assert_eq!(sorted, vec![present_id]);
}

#[tokio::test]
async fn mainline_sort_propagates_remaining_event_failure() {
	let to_sort = [event_id("FAULT")];
	let result = mainline_without_power(&to_sort, &async |_id| {
		Err::<PduEvent, _>(err!(Database("injected remaining event failure")))
	})
	.await;

	assert!(matches!(result, Err(Error::Database(..))));
}

#[tokio::test]
async fn mainline_sort_omits_missing_position_auth_event() {
	let create = to_init_pdu_event(
		"CREATE_POSITION_MISS",
		alice(),
		TimelineEventType::RoomCreate,
		Some(""),
		to_raw_json_value(&json!({ "creator": alice() })).unwrap(),
	);

	let candidate = to_pdu_event(
		"POSITION_MISS",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
		&["MISSING_POSITION_AUTH"],
		&["CREATE_POSITION_MISS"],
	);

	let create_id = create.event_id().to_owned();
	let candidate_id = candidate.event_id().to_owned();
	let events: HashMap<OwnedEventId, PduEvent> = [create, candidate]
		.into_iter()
		.map(|event| (event.event_id().to_owned(), event))
		.collect();

	let to_sort = [create_id.clone(), candidate_id];
	let sorted = mainline_without_power(&to_sort, &async |id| {
		events.get(&id).cloned().ok_or_else(not_found)
	})
	.await
	.unwrap();

	assert_eq!(sorted, vec![create_id]);
}

#[tokio::test]
async fn mainline_sort_propagates_position_auth_event_failure() {
	let candidate = to_pdu_event(
		"POSITION_FAILURE",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
		&["FAULTY_POSITION_AUTH"],
		&["CREATE_POSITION_FAILURE"],
	);

	let candidate_id = candidate.event_id().to_owned();
	let failure_id = event_id("FAULTY_POSITION_AUTH");
	let events: HashMap<OwnedEventId, PduEvent> = [(candidate_id.clone(), candidate)].into();

	let fetch = async |id| match events.get(&id) {
		| Some(event) => Ok(event.clone()),
		| None if id == failure_id => Err(IoError::other("injected position failure").into()),
		| None => Err(not_found()),
	};

	let to_sort = [candidate_id];
	let result = mainline_without_power(&to_sort, &fetch).await;

	assert!(matches!(result, Err(Error::Io(..))));
}

#[tokio::test]
async fn iterative_auth_skips_candidate_without_state_key() {
	let candidate = to_init_pdu_event(
		"STATELESS_CANDIDATE",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
	);

	let candidate_id = candidate.event_id().to_owned();
	let events = events_with([candidate]);
	let state = auth_state();
	let expected = state.clone();
	let resolved =
		iterative_one(&candidate_id, state, &async |id| fetch_from_events(&events, &id))
			.await
			.unwrap();

	assert_eq!(resolved, expected);
}

#[tokio::test]
async fn iterative_auth_skips_malformed_candidate() {
	let candidate = to_init_pdu_event(
		"MALFORMED_MEMBER_CANDIDATE",
		alice(),
		TimelineEventType::RoomMember,
		Some(alice().as_str()),
		to_raw_json_value(&json!({})).unwrap(),
	);

	let candidate_id = candidate.event_id().to_owned();
	let events = events_with([candidate]);
	let state = auth_state();
	let expected = state.clone();
	let calls = AtomicUsize::new(0);
	let fetch = async |id: OwnedEventId| {
		calls.fetch_add(1, Ordering::SeqCst);

		fetch_from_events(&events, &id)
	};

	let resolved = iterative_one(&candidate_id, state, &fetch)
		.await
		.unwrap();

	assert_eq!(resolved, expected);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn iterative_auth_skips_clean_denial() {
	let candidate = join_rule_event_from("DENIED_JOIN_RULE", zara(), &["CREATE", "IPOWER"]);

	let candidate_id = candidate.event_id().to_owned();
	let events = events_with([candidate]);
	let state = auth_state();
	let resolved =
		iterative_one(&candidate_id, state, &async |id| fetch_from_events(&events, &id))
			.await
			.unwrap();

	let key = StateEventType::RoomJoinRules.with_state_key("");

	assert!(!resolved.contains_key(&key));
}

#[tokio::test]
async fn iterative_auth_state_fetch_distinguishes_missing_from_failure() {
	let candidate = join_rule_event("STATE_FETCH_CANDIDATE", &["CREATE", "IMA", "IPOWER"]);

	let candidate_id = candidate.event_id().to_owned();
	let missing_id = event_id("MISSING_STATE_CREATE");
	let events = events_with([candidate]);
	let state = state_set! {
		StateEventType::RoomCreate => "" => missing_id.clone(),
		StateEventType::RoomMember => alice().as_str() => event_id("IMA"),
		StateEventType::RoomPowerLevels => "" => event_id("IPOWER"),
	};

	let resolved =
		iterative_one(&candidate_id, state.clone(), &async |id| fetch_from_events(&events, &id))
			.await
			.unwrap();

	let key = StateEventType::RoomJoinRules.with_state_key("");

	assert_eq!(resolved.get(&key), Some(&candidate_id));

	let fetch = async |id| match events.get(&id) {
		| Some(event) => Ok(event.clone()),
		| None if id == missing_id => Err(err!(Database("injected state-derived auth failure"))),
		| None => Err(not_found()),
	};

	let failure = iterative_one(&candidate_id, state, &fetch).await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn iterative_auth_event_fetch_distinguishes_missing_from_failure() {
	let auth_events = ["MISSING_EVENT_AUTH", "CREATE", "IMA", "IPOWER"];
	let candidate = join_rule_event("EVENT_FETCH_CANDIDATE", &auth_events);

	let candidate_id = candidate.event_id().to_owned();
	let missing_id = event_id("MISSING_EVENT_AUTH");
	let events = events_with([candidate]);
	let state = auth_state();
	let resolved =
		iterative_one(&candidate_id, state.clone(), &async |id| fetch_from_events(&events, &id))
			.await
			.unwrap();

	let key = StateEventType::RoomJoinRules.with_state_key("");

	assert_eq!(resolved.get(&key), Some(&candidate_id));

	let fetch = async |id| match events.get(&id) {
		| Some(event) => Ok(event.clone()),
		| None if id == missing_id =>
			Err(IoError::other("injected event-owned auth failure").into()),
		| None => Err(not_found()),
	};

	let failure = iterative_one(&candidate_id, state, &fetch).await;

	assert!(matches!(failure, Err(Error::Io(..))));
}

#[tokio::test]
async fn iterative_auth_rejects_stateless_auth_dependency() {
	let auth_events = ["STATELESS_AUTH_DEPENDENCY", "CREATE", "IMA", "IPOWER"];
	let candidate = join_rule_event("STATELESS_DEPENDENCY_CANDIDATE", &auth_events);

	let dependency = to_init_pdu_event(
		"STATELESS_AUTH_DEPENDENCY",
		alice(),
		TimelineEventType::RoomMessage,
		None,
		to_raw_json_value(&json!({})).unwrap(),
	);

	let candidate_id = candidate.event_id().to_owned();
	let events = events_with([candidate, dependency]);
	let failure =
		iterative_one(&candidate_id, auth_state(), &async |id| fetch_from_events(&events, &id))
			.await;

	assert!(matches!(failure, Err(Error::Request(InvalidParam, ..))));
}

#[tokio::test]
async fn power_event_probe_distinguishes_missing_from_failure() {
	let event_id = event_id("MISSING_POWER_PROBE");
	let is_power = is_power_event_id(&event_id, &async |_id| Err::<PduEvent, _>(not_found()))
		.await
		.unwrap();

	assert!(!is_power);

	let failure = is_power_event_id(&event_id, &async |_id| {
		Err::<PduEvent, _>(err!(Database("injected power probe failure")))
	})
	.await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn power_auth_chain_distinguishes_missing_from_failure() {
	let root = to_pdu_event(
		"POWER_CHAIN_ROOT",
		alice(),
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { alice(): 100 } })).unwrap(),
		&["MISSING_POWER_CHAIN"],
		&["CREATE"],
	);

	let root_id = root.event_id().to_owned();
	let missing_id = event_id("MISSING_POWER_CHAIN");
	let conflicted: ConflictedSet = [root_id.clone(), missing_id.clone()]
		.into_iter()
		.collect();

	let fetch_missing = async |id| match id {
		| id if id == root_id => Ok(root.clone()),
		| _ => Err(not_found()),
	};

	let graph =
		add_event_auth_chain(&conflicted, HashMap::new(), root_id.clone(), &fetch_missing, 0)
			.await
			.unwrap();

	assert!(graph[&root_id].contains(&missing_id));
	assert!(!graph.contains_key(&missing_id));

	let fetch_failure = async |id| match id {
		| id if id == root_id => Ok(root.clone()),
		| _ => Err(err!(Database("injected power auth-chain failure"))),
	};

	let failure =
		add_event_auth_chain(&conflicted, HashMap::new(), root_id.clone(), &fetch_failure, 0)
			.await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn sender_power_initial_fetch_distinguishes_missing_from_failure() {
	let event_id = event_id("MISSING_SENDER_POWER_EVENT");
	let power = power_level_for_sender(&event_id, &RoomVersionRules::V6, &async |_id| {
		Err::<PduEvent, _>(not_found())
	})
	.await
	.unwrap();

	assert_eq!(power, UserPowerLevel::from(int!(0)));

	let failure = power_level_for_sender(&event_id, &RoomVersionRules::V6, &async |_id| {
		Err::<PduEvent, _>(err!(Database("injected sender-power failure")))
	})
	.await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn sender_power_auth_walk_distinguishes_missing_from_failure() {
	let auth_events = ["MISSING_SENDER_POWER_AUTH", "CREATE", "IPOWER"];
	let candidate = join_rule_event("SENDER_POWER_CANDIDATE", &auth_events);

	let candidate_id = candidate.event_id().to_owned();
	let missing_id = event_id("MISSING_SENDER_POWER_AUTH");
	let events = events_with([candidate]);
	let power = power_level_for_sender(&candidate_id, &RoomVersionRules::V6, &events)
		.await
		.unwrap();

	assert_eq!(power, UserPowerLevel::from(int!(100)));

	let fetch = async |id| match events.get(&id) {
		| Some(event) => Ok(event.clone()),
		| None if id == missing_id => Err(err!(Database("injected sender-power auth failure"))),
		| None => Err(not_found()),
	};

	let failure = power_level_for_sender(&candidate_id, &RoomVersionRules::V6, &fetch).await;

	assert!(matches!(failure, Err(Error::Database(..))));
}

#[tokio::test]
async fn sender_power_rejects_malformed_create_dependency() {
	let candidate =
		join_rule_event("MALFORMED_CREATE_CANDIDATE", &["MALFORMED_POWER_CREATE", "IPOWER"]);

	let malformed_create = to_init_pdu_event(
		"MALFORMED_POWER_CREATE",
		alice(),
		TimelineEventType::RoomCreate,
		Some(""),
		to_raw_json_value(&json!({ "creator": 7 })).unwrap(),
	);

	let candidate_id = candidate.event_id().to_owned();
	let events = events_with([candidate, malformed_create]);
	let failure = power_level_for_sender(&candidate_id, &RoomVersionRules::V6, &events).await;

	failure.expect_err("malformed create dependency must fail");
}

#[tokio::test]
async fn power_sort_preserves_sender_power_error_kind() {
	let root = to_init_pdu_event(
		"POWER_SORT_ERROR_ROOT",
		alice(),
		TimelineEventType::RoomPowerLevels,
		Some(""),
		to_raw_json_value(&json!({ "users": { alice(): 100 } })).unwrap(),
	);

	let root_id = root.event_id().to_owned();
	let conflicted: ConflictedSet = once(root_id).collect();
	let calls = AtomicUsize::new(0);
	let fetch = async |_id| match calls.fetch_add(1, Ordering::SeqCst) {
		| 0 | 1 => Ok(root.clone()),
		| _ => Err(err!(Database("injected caller-boundary failure"))),
	};

	let failure = sort_power(&RoomVersionRules::V6, &conflicted, &fetch).await;

	assert!(matches!(failure, Err(Error::Database(..))));
	assert_eq!(calls.load(Ordering::SeqCst), 3);
}

async fn iterative_one<Fetch, Fut>(
	event_id: &EventId,
	state: StateMap<OwnedEventId>,
	fetch: &Fetch,
) -> Result<StateMap<OwnedEventId>>
where
	Fetch: Fn(OwnedEventId) -> Fut + Sync,
	Fut: Future<Output = Result<PduEvent>> + Send,
{
	super::iterative_auth_check(&RoomVersionRules::V6, once(event_id).stream(), state, fetch)
		.await
}

async fn mainline_without_power<Fetch, Fut>(
	event_ids: &[OwnedEventId],
	fetch: &Fetch,
) -> Result<Vec<OwnedEventId>>
where
	Fetch: Fn(OwnedEventId) -> Fut + Sync,
	Fut: Future<Output = Result<PduEvent>> + Send,
{
	super::mainline_sort(None, event_ids.iter().map(AsRef::as_ref).stream(), fetch).await
}

fn events_with<const N: usize>(events: [PduEvent; N]) -> HashMap<OwnedEventId, PduEvent> {
	INITIAL_EVENTS()
		.into_iter()
		.chain(
			events
				.into_iter()
				.map(|event| (event.event_id().to_owned(), event)),
		)
		.collect()
}

fn fetch_from_events(
	events: &HashMap<OwnedEventId, PduEvent>,
	event_id: &EventId,
) -> Result<PduEvent> {
	events
		.get(event_id)
		.cloned()
		.ok_or_else(not_found)
}

fn auth_state() -> StateMap<OwnedEventId> {
	state_set! {
		StateEventType::RoomCreate => "" => event_id("CREATE"),
		StateEventType::RoomMember => alice().as_str() => event_id("IMA"),
		StateEventType::RoomPowerLevels => "" => event_id("IPOWER"),
	}
}

fn join_rule_event(id: &str, auth_events: &[&str]) -> PduEvent {
	join_rule_event_from(id, alice(), auth_events)
}

fn join_rule_event_from(id: &str, sender: &UserId, auth_events: &[&str]) -> PduEvent {
	to_pdu_event(
		id,
		sender,
		TimelineEventType::RoomJoinRules,
		Some(""),
		to_raw_json_value(&RoomJoinRulesEventContent::new(JoinRule::Public)).unwrap(),
		auth_events,
		&["IPOWER"],
	)
}
