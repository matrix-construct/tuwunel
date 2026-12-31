mod send_join;

use std::iter::empty;

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedServerName, RoomId, RoomVersionId, UserId,
	api::{error::ErrorKind, federation::membership::create_join_event::v2::RoomState},
	events::room::{
		create::RoomCreateEventContent,
		join_rules::{JoinRule, RoomJoinRulesEventContent},
		member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
	server_name, user_id,
};
use serde_json::{Value, from_value, json, to_value, to_vec, value::to_raw_value};
use tuwunel_core::{Error, Result, config::Figment};
use tuwunel_matrix::{
	event::gen_event_id,
	pdu::{PduBuilder, into_outgoing_federation},
	room_version::rules as room_version_rules,
};

use super::{Join, merge_member_content, merge_restricted_signature, parse_join};
use crate::{
	Services,
	membership::test_utils::{parsed_template, templates_with_unsigned},
	test_utils::{fixture, remote_key, remote_signed, signed_state, with_field},
};

const MAX_BYTES: usize = 4096;

#[tokio::test]
async fn fallback_authority_must_not_be_local() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let membership = &fixture.services.membership;
	let allowed = |user: &UserId| membership.fallback_authoriser_allowed(Some(user.to_owned()));

	assert!(membership.fallback_authoriser_allowed(None));
	assert!(allowed(user_id!("@member:example.test")));
	assert!(!allowed(user_id!("@member:localhost")));

	Ok(())
}

/// A join to a room this server holds nothing of, with no remote server to
/// ask, is refused as not found.
///
/// A room ID naming no server leaves no server at all, and one naming this
/// server leaves only this server. Neither builds an event here.
#[tokio::test]
async fn a_join_to_an_unknown_room_without_a_remote_server_is_not_found() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let joiner = user_id!("@joiner:localhost");
	let serverless = room_id!("!-HH3sxQGfqUqDC6KpDhKmpQuC2xuCnHBvGewVIrkkBk");
	let ours = [services.globals.server_name().to_owned()];
	let cases: [(&RoomId, &[OwnedServerName]); 3] =
		[(serverless, &[]), (serverless, &ours), (room_id!("!unknown:localhost"), &[])];

	for (room_id, servers) in cases {
		let error = services
			.membership
			.join(join_request(joiner, room_id, servers))
			.await
			.expect_err("a join with no server to go through must fail");

		let built = services
			.state
			.has_forward_extremities(room_id)
			.await?;

		assert!(
			matches!(error.kind(), ErrorKind::NotFound),
			"{room_id} via {servers:?}: {error}"
		);
		assert!(!built, "{room_id} via {servers:?} built an event");
	}

	Ok(())
}

fn join_request<'a>(
	sender_user: &'a UserId,
	room_id: &'a RoomId,
	servers: &'a [OwnedServerName],
) -> Join<'a> {
	Join {
		sender_user,
		room_id,
		orig_room_id: None,
		reason: None,
		servers,
		is_appservice: false,
		extra_content: None,
	}
}

/// A join with no remote server to ask is built on the state this server
/// holds, while it is in the room and after it has left.
///
/// The room ID names this server and no `via` is given, so no remote server
/// is asked. Once every member has left, this server is no longer resident
/// and the join is built on the room's last state.
#[tokio::test]
async fn a_join_without_a_remote_server_builds_on_held_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!held:localhost");
	let creator = user_id!("@creator:localhost");
	let member = user_id!("@member:localhost");

	public_room(services, room_id, creator).await?;
	services
		.membership
		.join(join_request(member, room_id, &[]))
		.await?;

	let joined = services
		.state_cache
		.is_joined(member, room_id)
		.await;

	assert!(joined, "a resident server builds the join");

	for user_id in [creator, member] {
		leave(services, room_id, user_id).await?;
	}

	let resident = services.state_cache.resident(room_id).await;

	assert!(!resident, "every member has left");

	services
		.membership
		.join(join_request(creator, room_id, &[]))
		.await?;

	let rejoined = services
		.state_cache
		.is_joined(creator, room_id)
		.await;

	assert!(rejoined, "a server that left builds the join on its last state");

	Ok(())
}

/// A join with no remote server to a room whose frontier is gone is not
/// refused as unknown.
///
/// The room's state is still stored here, so its empty frontier is damage, and
/// the join reports that rather than not found.
#[tokio::test]
async fn a_join_to_a_held_room_with_no_frontier_is_not_unknown() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!frontierless:localhost");
	let creator = user_id!("@creator:localhost");

	public_room(services, room_id, creator).await?;
	leave(services, room_id, creator).await?;

	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_forward_extremities(room_id, empty(), &state_lock)
		.await?;

	drop(state_lock);

	let error = services
		.membership
		.join(join_request(creator, room_id, &[]))
		.await
		.expect_err("a join on an empty frontier must fail");

	assert!(matches!(error, Error::InconsistentRoomState(..)), "{error}");

	Ok(())
}

/// Creates a public room whose creator is its only member.
///
/// Its join rule is public, so any local user may join it.
#[tracing::instrument(level = "debug", skip_all)]
async fn public_room(services: &Services, room_id: &RoomId, creator: &UserId) -> Result {
	let _shortroomid = services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let create = RoomCreateEventContent {
		room_version: RoomVersionId::V11,
		..RoomCreateEventContent::new_v11()
	};

	let join = RoomMemberEventContent::new(MembershipState::Join);
	let rules = RoomJoinRulesEventContent::new(JoinRule::Public);

	let events = [
		PduBuilder::state("", &create),
		PduBuilder::state(creator.as_str(), &join),
		PduBuilder::state("", &rules),
	];

	services
		.timeline
		.build_and_append_pdus(events, creator, room_id, &state_lock)
		.await
}

async fn leave(services: &Services, room_id: &RoomId, user_id: &UserId) -> Result {
	let state_lock = services.state.mutex.lock(room_id).await;
	let content = RoomMemberEventContent::new(MembershipState::Leave);
	let builder = PduBuilder::state(user_id.as_str(), &content);

	services
		.timeline
		.build_and_append_pdu(builder, user_id, room_id, &state_lock)
		.await
		.map(drop)
}

/// A resident's make_join template leaves no `unsigned` on the join built from
/// it.
///
/// A map would reach the stored join as this server's own annotations, and a
/// non-map would leave the stored `unsigned` unreadable.
#[tokio::test]
async fn a_make_join_template_leaves_no_unsigned_on_the_join() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let membership = &fixture.services.membership;
	let room_id = room_id!("!template:example.test");
	let joiner = user_id!("@joiner:localhost");
	let version = RoomVersionId::V11;

	for template in templates_with_unsigned(room_id, joiner, "join") {
		let parsed = parsed_template(&template, room_id, joiner, &MembershipState::Join)?;
		let (event, ..) = membership
			.create_join_event(room_id, joiner, parsed, &version, None, None)
			.await?;

		assert!(!event.contains_key("unsigned"), "{template}");
	}

	Ok(())
}

/// A stored profile avatar past its limit rides along a join with small extras.
///
/// The stored value predates the limit, so the join is not measured over it.
#[test]
fn stored_profile_fields_pass_beside_small_extras() -> Result {
	let avatar = oversized_avatar();
	let extra = extras(json!({ "com.example.key": "value" }));

	let merged = merge(member(Some("name"), Some(&avatar)), Some(&extra))?;

	assert_eq!(field(&merged, "avatar_url"), Some(avatar.as_str()));
	assert_eq!(field(&merged, "com.example.key"), Some("value"));

	Ok(())
}

#[test]
fn extras_past_the_cap_are_refused() {
	let extra = extras(json!({ "com.example.pad": "p".repeat(MAX_BYTES) }));

	assert!(refused(&extra));
}

#[test]
fn a_client_supplied_name_is_bounded_by_characters() -> Result {
	let long = extras(json!({ "displayname": "n".repeat(257) }));

	assert!(refused(&long));

	let fitting = extras(json!({ "displayname": "n".repeat(256) }));

	merge(member(None, None), Some(&fitting))?;

	Ok(())
}

/// A name the client supplies is bounded only while the profile has none.
///
/// Beside a stored name the client's name never reaches the merged event, so it
/// is not bounded.
#[test]
fn a_client_name_beside_a_stored_name_is_not_bounded() -> Result {
	let stored = oversized_name();
	let long = extras(json!({ "displayname": oversized_name() }));

	let merged = merge(member(Some(&stored), None), Some(&long))?;

	assert_eq!(field(&merged, "displayname"), Some(stored.as_str()));

	Ok(())
}

#[test]
fn a_stored_name_past_its_budget_passes_beside_extras() -> Result {
	let name = oversized_name();
	let extra = extras(json!({ "com.example.key": "value" }));

	let merged = merge(member(Some(&name), None), Some(&extra))?;

	assert_eq!(field(&merged, "displayname"), Some(name.as_str()));

	Ok(())
}

#[test]
fn without_extras_nothing_is_measured() -> Result {
	let name = oversized_name();
	let avatar = oversized_avatar();

	merge(member(Some(&name), Some(&avatar)), None)?;

	Ok(())
}

#[test]
fn a_client_avatar_past_its_budget_is_refused_without_a_profile_avatar() -> Result {
	let over = avatar_of_len(1001);
	let extra = extras(json!({ "avatar_url": over }));
	let error = merge(member(Some("name"), None), Some(&extra)).unwrap_err();

	assert!(bad_json(&error));

	let fitting = avatar_of_len(1000);
	let extra = extras(json!({ "avatar_url": fitting }));

	merge(member(Some("name"), None), Some(&extra))?;

	Ok(())
}

#[test]
fn a_stored_avatar_wins_over_the_clients_avatar() -> Result {
	let stored = oversized_avatar();
	let extra = extras(json!({ "avatar_url": avatar_of_len(2016) }));

	let merged = merge(member(Some("name"), Some(&stored)), Some(&extra))?;

	assert_eq!(field(&merged, "avatar_url"), Some(stored.as_str()));

	Ok(())
}

#[test]
fn reserved_join_keys_are_dropped_from_the_extras() -> Result {
	let extra = extras(json!({
		"reason": "client reason",
		"third_party_signed": { "sender": "@user:localhost" },
		"join_authorised_via_users_server": "@user:localhost",
		"com.example.key": "value",
	}));

	let merged = merge(member(Some("name"), None), Some(&extra))?;

	assert!(matches!(
		&merged,
		CanonicalJsonValue::Object(object)
			if !object.contains_key("reason")
				&& !object.contains_key("third_party_signed")
				&& !object.contains_key("join_authorised_via_users_server")
				&& object.contains_key("com.example.key")
	));

	Ok(())
}

#[test]
fn a_non_string_client_name_or_avatar_is_refused() {
	assert!(refused(&extras(json!({ "displayname": 123 }))));
	assert!(refused(&extras(json!({ "avatar_url": { "url": "mxc://localhost/a" } }))));

	merge(member(None, None), Some(&extras(json!({ "avatar_url": null }))))
		.expect("a null avatar is not a value to check");
}

fn extras(value: Value) -> CanonicalJsonObject { from_value(value).expect("a canonical object") }

fn refused(extra: &CanonicalJsonObject) -> bool {
	merge(member(None, None), Some(extra)).is_err_and(|error| bad_json(&error))
}

fn merge(
	content: RoomMemberEventContent,
	extra: Option<&CanonicalJsonObject>,
) -> Result<CanonicalJsonValue> {
	merge_member_content(MAX_BYTES, content, extra)
}

fn member(displayname: Option<&str>, avatar_url: Option<&str>) -> RoomMemberEventContent {
	from_value(json!({
		"membership": "join",
		"displayname": displayname,
		"avatar_url": avatar_url,
	}))
	.expect("a join member content")
}

fn field<'a>(merged: &'a CanonicalJsonValue, key: &str) -> Option<&'a str> {
	merged
		.as_object()
		.and_then(|object| object.get(key))
		.and_then(CanonicalJsonValue::as_str)
}

fn bad_json(error: &Error) -> bool { matches!(error.kind(), ErrorKind::BadJson) }

fn oversized_name() -> String { "n".repeat(300) }

fn oversized_avatar() -> String { avatar_of_len(1516) }

fn avatar_of_len(len: usize) -> String {
	const PREFIX: &str = "mxc://localhost/";

	format!("{PREFIX}{}", "a".repeat(len.saturating_sub(PREFIX.len())))
}

#[tokio::test]
async fn no_fetch_size_uses_received_form() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!size:localhost");
	let version = RoomVersionId::V11;
	let rules = room_version_rules(&version)?;
	let build =
		|pad| signed_state(services, room, "m.room.name", "", &json!({"name": "a".repeat(pad)}));

	let wire =
		|event, extra| Raw::<Value>::new(&with_field(event, "unsigned", json!({"x": extra})));

	let empty = wire(build(0)?.1, "")?.json().get().len();
	let (id, event) = build(65_536_usize.checked_sub(empty).unwrap())?;
	let fitting = wire(event.clone(), "")?;
	let large = wire(event, "x")?;

	assert_eq!(fitting.json().get().len(), 65_536);
	assert_eq!(large.json().get().len(), 65_537);

	let membership = &services.membership;
	let (_, pdu, stored, _) = membership
		.verified_pdu(room, &version, &rules, fitting.json())
		.await?;

	assert_eq!(pdu.event_id, id);
	assert!(!stored.contains_key("unsigned"));

	let result = membership
		.verified_pdu(room, &version, &rules, large.json())
		.await;

	assert_eq!(result.unwrap_err().kind(), ErrorKind::TooLarge);
	Ok(())
}

/// A resident that answers a restricted join without its signature changes
/// nothing about the join.
///
/// It has accepted the join by then, so refusing it here would leave the user
/// joined everywhere but on this server.
#[test]
fn a_restricted_join_answered_without_signatures_stands() -> Result {
	let room = room_id!("!join:remote.test");
	let remote = server_name!("remote.test").to_owned();
	let version = RoomVersionId::V11;
	let answered = restricted_join(room, 0);
	let ours = json!({ "localhost": { "ed25519:key": "signature" } });
	let join: CanonicalJsonObject = from_value(with_field(answered.clone(), "signatures", ours))?;

	let id = gen_event_id(&join, &version)?;
	let with_signatures = |signatures| with_field(answered.clone(), "signatures", signatures);

	for answer in [answered.clone(), with_signatures(json!([])), with_signatures(json!({}))] {
		let response = RoomState {
			event: Some(to_raw_value(&answer)?),
			..Default::default()
		};

		let mut merged = join.clone();

		merge_restricted_signature(&remote, &id, &version, &response, &mut merged)?;

		assert_eq!(merged, join, "{answer}");
	}

	Ok(())
}

#[tokio::test]
async fn restricted_join_size_includes_resident_signature() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!join:remote.test");
	let remote = server_name!("remote.test").to_owned();
	let key = remote_key(services, &remote)?;
	let version = RoomVersionId::V11;
	let rules = room_version_rules(&version)?;
	let build = |pad| -> Result<_> {
		let event = restricted_join(room, pad);

		let (join, id) = services
			.membership
			.signed_event(from_value(event)?, &version)?;

		let wire = into_outgoing_federation(join.clone(), &version);

		assert!(to_vec(&wire)?.len() <= 65_536);

		let (_, signed) = remote_signed(&remote, &key, &version, to_value(wire)?)?;
		let response = RoomState {
			event: Some(to_raw_value(&signed)?),
			..Default::default()
		};

		let merge = |mut event| -> Result<_> {
			merge_restricted_signature(&remote, &id, &version, &response, &mut event)?;
			Ok(event)
		};

		let merged = merge(join)?;
		let size = to_vec(&into_outgoing_federation(merged.clone(), &version))?.len();

		Ok((size, parse_join(room, &id, merged, &version, &rules)))
	};

	let empty = build(0)?.0;
	let at = |len: usize| -> Result<_> {
		let (size, parsed) = build(len.checked_sub(empty).unwrap())?;

		assert_eq!(size, len);
		parsed
	};

	assert_eq!(at(65_536)?.0.room_id, room);
	assert_eq!(at(65_537).unwrap_err().kind(), ErrorKind::TooLarge);
	Ok(())
}

fn restricted_join(room: &RoomId, pad: usize) -> Value {
	let sender = user_id!("@bob:localhost");
	let content =
		json!({"membership": "join", "join_authorised_via_users_server": "@alice:remote.test"});

	let event = json!({
		"type": "m.room.member", "room_id": room, "sender": sender,
		"state_key": sender, "origin_server_ts": 1, "depth": 3,
		"prev_events": ["$prev"], "auth_events": ["$auth"],
	});

	let content = with_field(content, "reason", Value::String("a".repeat(pad)));

	with_field(event, "content", content)
}
