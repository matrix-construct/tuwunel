//! These tests resolve an accepted state event against the state whose cell it
//! replaced.
//!
//! The two forks are the ones `resolve_state` hands over for an event received
//! in order: the room's state, holding the replaced event at the topic, and the
//! same state with the incoming event there instead.

use ruma::{
	OwnedEventId, UserId,
	events::{StateEventType, TimelineEventType},
	room_version_rules::RoomVersionRules,
};
use serde_json::{
	json,
	value::{RawValue as RawJsonValue, to_raw_value as to_raw_json_value},
};
use tuwunel_core::utils::stream::IterStream;

use super::super::{
	StateMap, resolve,
	test_utils::{
		INITIAL_EVENTS, INITIAL_HYDRA_EVENTS, TestStore, alice, bob, room_id, to_hydra_pdu_event,
		to_pdu_event,
	},
};
use crate::{Event, EventTypeExt, PduEvent, TypeStateKey};

/// The flag is the `hydra_backports` setting the resolution runs with.
type RuleSet = (&'static str, RoomVersionRules, bool);

const RULE_SETS: [RuleSet; 3] = [
	("v11", RoomVersionRules::V11, false),
	("v11 with hydra_backports", RoomVersionRules::V11, true),
	("v12", RoomVersionRules::V12, false),
];

#[derive(Debug, Eq, PartialEq)]
enum Holder {
	Replaced,
	Incoming,
}

/// The incoming event cites one of three power-levels events.
enum Power {
	/// Both topic events cite the same power-levels event.
	Same,

	/// The incoming event cites newer power levels that no other state event
	/// cites.
	Newer,

	/// The incoming event cites newer power levels that a later state event in
	/// both forks also cites.
	NewerCited,
}

struct Shape {
	replaced_ts: u32,
	incoming_ts: u32,
	power: Power,
}

struct Fixture {
	store: TestStore,
	forks: [StateMap<OwnedEventId>; 2],
	replaced: OwnedEventId,
	incoming: OwnedEventId,
}

struct Spec<'a> {
	id: &'a str,
	sender: &'a UserId,
	kind: TimelineEventType,
	content: Box<RawJsonValue>,
	auth: &'a [&'a str],
	prev: &'a [&'a str],
}

#[tokio::test]
async fn earlier_incoming_event_loses_its_cell() {
	let shape = Shape {
		replaced_ts: 2000,
		incoming_ts: 1000,
		power: Power::Same,
	};

	assert_holders(&shape, [Holder::Replaced, Holder::Replaced, Holder::Replaced]).await;
}

#[tokio::test]
async fn later_incoming_event_keeps_its_cell() {
	let shape = Shape {
		replaced_ts: 1000,
		incoming_ts: 2000,
		power: Power::Same,
	};

	assert_holders(&shape, [Holder::Incoming, Holder::Incoming, Holder::Incoming]).await;
}

// The newer power levels are in the auth difference, so every rule set resolves
// them into the mainline that ranks the incoming event last.
#[tokio::test]
async fn newer_power_levels_only_it_cites_keep_the_cell() {
	let shape = Shape {
		replaced_ts: 2000,
		incoming_ts: 1000,
		power: Power::Newer,
	};

	assert_holders(&shape, [Holder::Incoming, Holder::Incoming, Holder::Incoming]).await;
}

// With no power levels in the conflicted set, starting from the empty state
// leaves no mainline, so the timestamp decides however new they are.
#[tokio::test]
async fn newer_power_levels_already_cited_keep_the_cell_from_the_unconflicted_start() {
	let shape = Shape {
		replaced_ts: 2000,
		incoming_ts: 1000,
		power: Power::NewerCited,
	};

	assert_holders(&shape, [Holder::Incoming, Holder::Replaced, Holder::Replaced]).await;
}

async fn assert_holders(shape: &Shape, expected: [Holder; 3]) {
	for ((label, rules, hydra_backports), expected) in RULE_SETS.into_iter().zip(expected) {
		let holder = topic_holder(&rules, hydra_backports, shape).await;

		assert_eq!(holder, expected, "{label}");
	}
}

async fn topic_holder(rules: &RoomVersionRules, hydra_backports: bool, shape: &Shape) -> Holder {
	let Fixture { store, forks, replaced, incoming } = fixture(rules, shape);
	let auth_set = |fork: &StateMap<OwnedEventId>| {
		// The chain starts at the auth events: a fork's event counts only when cited.
		let starts = fork
			.values()
			.flat_map(|event_id| store.0[event_id].auth_events())
			.map(ToOwned::to_owned)
			.collect();

		store
			.auth_event_ids(room_id(), starts)
			.expect("fixture auth chains are complete")
	};

	let auth_sets: Vec<_> = forks.iter().map(auth_set).collect();

	let resolved = resolve(
		rules,
		forks.into_iter().stream(),
		auth_sets.into_iter().stream(),
		&store.0,
		hydra_backports,
	)
	.await
	.expect("fixture state resolves");

	match resolved.get(&(StateEventType::RoomTopic, "".into())) {
		| Some(holder) if *holder == replaced => Holder::Replaced,
		| Some(holder) if *holder == incoming => Holder::Incoming,
		| holder => panic!("the topic is held by {holder:?}"),
	}
}

fn fixture(rules: &RoomVersionRules, shape: &Shape) -> Fixture {
	let auth = &rules.authorization;
	let hydra = auth.room_create_event_id_as_room_id;
	let initial = if hydra {
		INITIAL_HYDRA_EVENTS()
	} else {
		INITIAL_EVENTS()
	};

	let build = |Spec { id, sender, kind, content, auth, prev }: Spec<'_>| {
		if hydra {
			// Since room version 12 the room ID implies the create event.
			let auth: Vec<_> = auth
				.iter()
				.copied()
				.filter(|&auth_event| auth_event.ne("CREATE"))
				.collect();

			to_hydra_pdu_event(id, sender, kind, Some(""), content, &auth, prev)
		} else {
			to_pdu_event(id, sender, kind, Some(""), content, auth, prev)
		}
	};

	// Since room version 12 a creator's power is implicit and may not be listed.
	let users = if auth.explicitly_privilege_room_creators {
		json!({ bob(): 50 })
	} else {
		json!({ alice(): 100, bob(): 50 })
	};

	let power = || to_raw_json_value(&json!({ "users": users })).unwrap();
	let topic = || to_raw_json_value(&json!({})).unwrap();
	let power_levels = build(Spec {
		id: "PL1",
		sender: alice(),
		kind: TimelineEventType::RoomPowerLevels,
		content: power(),
		auth: &["CREATE", "IMA", "IPOWER"],
		prev: &["IMC"],
	});

	let replaced = build(Spec {
		id: "R",
		sender: alice(),
		kind: TimelineEventType::RoomTopic,
		content: topic(),
		auth: &["CREATE", "IMA", "PL1"],
		prev: &["PL1"],
	});

	let replaced = PduEvent {
		origin_server_ts: shape.replaced_ts.into(),
		..replaced
	};

	let newer_power_levels = build(Spec {
		id: "PL2",
		sender: alice(),
		kind: TimelineEventType::RoomPowerLevels,
		content: power(),
		auth: &["CREATE", "IMA", "PL1"],
		prev: &[replaced.event_id().as_str()],
	});

	let name = build(Spec {
		id: "NAME",
		sender: alice(),
		kind: TimelineEventType::RoomName,
		content: to_raw_json_value(&json!({ "name": "" })).unwrap(),
		auth: &["CREATE", "IMA", "PL2"],
		prev: &["PL2"],
	});

	let (cited, prev, named) = match shape.power {
		| Power::Same => (&power_levels, &replaced, None),
		| Power::Newer => (&newer_power_levels, &newer_power_levels, None),
		| Power::NewerCited => (&newer_power_levels, &name, Some(&name)),
	};

	let incoming = build(Spec {
		id: "E",
		sender: bob(),
		kind: TimelineEventType::RoomTopic,
		content: topic(),
		auth: &["CREATE", "IMB", cited.event_id().as_str()],
		prev: &[prev.event_id().as_str()],
	});

	let incoming = PduEvent {
		origin_server_ts: shape.incoming_ts.into(),
		..incoming
	};

	let room_basics = |pdu: &&PduEvent| {
		matches!(
			pdu.event_type(),
			TimelineEventType::RoomCreate
				| TimelineEventType::RoomMember
				| TimelineEventType::RoomJoinRules
		)
	};

	let fork = |topic: &PduEvent| -> StateMap<OwnedEventId> {
		initial
			.values()
			.filter(room_basics)
			.chain([cited, topic])
			.chain(named)
			.map(state_entry)
			.collect()
	};

	let forks = [fork(&replaced), fork(&incoming)];
	let [replaced_id, incoming_id] = [&replaced, &incoming].map(|pdu| pdu.event_id().to_owned());
	let pdus = vec![power_levels, newer_power_levels, name, replaced, incoming]
		.into_iter()
		.map(|pdu| (pdu.event_id().to_owned(), pdu));

	Fixture {
		store: TestStore(initial.into_iter().chain(pdus).collect()),
		forks,
		replaced: replaced_id,
		incoming: incoming_id,
	}
}

fn state_entry(pdu: &PduEvent) -> (TypeStateKey, OwnedEventId) {
	let state_key = pdu
		.state_key()
		.expect("fixture events are state events");

	(pdu.event_type().with_state_key(state_key), pdu.event_id().to_owned())
}
