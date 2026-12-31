use futures::TryStreamExt;
use tuwunel_core::{
	Err, Error, Result, err,
	ruma::{EventId, OwnedEventId, RoomId, UserId, events::StateEventType},
	utils::result::NotFound,
};
use tuwunel_matrix::{
	EventTypeExt, pdu::into_outgoing_federation, room::state::resolution::StateMap,
};
use tuwunel_service::{
	Services,
	rooms::{short::ShortStateHash, state_accessor::Route},
};

use super::{
	helpers::{
		ExpectedWalkOutcome, append_message, assert_one_settled_walk, counter_delta,
		set_forward_extremities, set_forward_extremity, sign_outlier_message, sign_state,
		suppress_upgrade,
	},
	states::record_state_before,
};

pub(super) async fn positional_rejection_stays_uncommitted(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let base = append_message(services, user_id, room_id, "position base").await?;
	let (denied_left, denied_left_json) =
		sign_state(services, user_id, room_id, "denied left").await?;

	let (denied_right, denied_right_json) =
		sign_state(services, user_id, room_id, "denied right").await?;

	replace_state_before_without(
		services,
		room_id,
		&base,
		&StateEventType::RoomMember,
		user_id.as_str(),
	)
	.await?;

	let room_version = services.state.get_room_version(room_id).await?;
	let is_timeline_event = true;

	for (denied, denied_json) in
		[(&denied_left, denied_left_json), (&denied_right, denied_right_json)]
	{
		let event_id: &EventId = denied.event_id.as_ref();
		let denied_json = into_outgoing_federation(denied_json, &room_version);
		let result = services
			.event_handler
			.handle_incoming_pdu(
				services.globals.server_name(),
				room_id,
				event_id,
				denied_json,
				is_timeline_event,
			)
			.await;

		assert!(
			matches!(&result, Err(Error::AuthCheck(..))),
			"positionally invalid event had an unexpected result: {result:?}"
		);

		let retained = services.timeline.pdu_exists(event_id).await;

		assert!(retained, "positionally rejected event was not retained as an outlier");

		let state_row = services.state.pdu_shortstatehash(event_id).await;

		assert!(state_row.is_not_found(), "positionally rejected event gained a state row");

		suppress_upgrade(services, event_id)?;
	}

	set_forward_extremities(services, room_id, [
		denied_left.event_id.as_ref(),
		denied_right.event_id.as_ref(),
	])
	.await;

	let (top, top_json) = sign_outlier_message(services, user_id, room_id, "denial top").await?;

	let before_report = services.event_handler.state_local_metrics();

	let report = services
		.event_handler
		.local_state_report(top.event_id.as_ref())
		.await?;

	let after_report = services.event_handler.state_local_metrics();

	assert_eq!(after_report, before_report, "local state diagnostic changed production metrics");

	assert_eq!(report.visited, 2, "local traversal missed a denied event");
	assert_eq!(report.forks, 1, "local traversal missed the denied fork");
	assert_eq!(report.gate_drops, 2, "gate denials were not counted exactly once each");
	assert_eq!(report.fallback, None, "clean gate denial triggered a fetch");
	assert!(report.state_len.is_some(), "clean gate denial lost the built state");

	let before = services.event_handler.state_local_metrics();
	let top_json = into_outgoing_federation(top_json, &room_version);

	let result = services
		.event_handler
		.handle_incoming_pdu(
			services.globals.server_name(),
			room_id,
			top.event_id.as_ref(),
			top_json,
			is_timeline_event,
		)
		.await;

	assert!(
		matches!(&result, Err(Error::AuthCheck(..))),
		"event over denied membership had an unexpected result: {result:?}",
	);

	let after = services.event_handler.state_local_metrics();

	assert_one_settled_walk(before, after, ExpectedWalkOutcome::Resolved, "clean gate denial");

	let resolved = counter_delta(after.walk_resolved, before.walk_resolved, "clean gate denial");

	assert_eq!(resolved, 1, "clean gate denial did not resolve locally");

	let denials = counter_delta(after.gate_denials, before.gate_denials, "clean gate denial");
	let drops = u64::try_from(report.gate_drops).expect("gate denial count should fit in u64");

	assert_eq!(denials, drops, "clean gate denials were not aggregated exactly once each");

	Ok(())
}

pub(super) async fn missing_create_falls_through_to_fetch(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let base = append_message(services, user_id, room_id, "missing create base").await?;
	let (held, held_json) = sign_state(services, user_id, room_id, "missing create").await?;

	replace_state_before_without(services, room_id, &base, &StateEventType::RoomCreate, "")
		.await?;

	services
		.timeline
		.add_pdu_outlier(&held.event_id, &held_json);

	suppress_upgrade(services, held.event_id.as_ref())?;
	set_forward_extremity(services, room_id, held.event_id.as_ref()).await;

	let (top, top_json) =
		sign_outlier_message(services, user_id, room_id, "missing create top").await?;

	let report = services
		.event_handler
		.local_state_report(top.event_id.as_ref())
		.await?;

	assert_eq!(report.gate_drops, 0, "missing create was counted as a denial");
	assert_eq!(
		report.fallback.as_deref(),
		Some("unevaluable"),
		"missing create used the wrong fallback"
	);

	assert_eq!(report.state_len, None, "missing create produced a state");

	let room_version = services.state.get_room_version(room_id).await?;
	let top_json = into_outgoing_federation(top_json, &room_version);
	let Err(error) = services
		.event_handler
		.handle_incoming_pdu(
			services.globals.server_name(),
			room_id,
			top.event_id.as_ref(),
			top_json,
			true,
		)
		.await
	else {
		return Err!("missing create did not fall through to federation fetch");
	};

	assert!(
		error
			.to_string()
			.contains("no candidate servers available"),
		"missing create failed before federation fetch: {error}"
	);

	Ok(())
}

async fn replace_state_before_without(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result {
	let shortstatehash = services
		.state
		.pdu_shortstatehash(event_id)
		.await?;

	let entries = services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.await?;

	let selected = event_type.with_state_key(state_key);

	if !entries.iter().any(|(key, _)| *key == selected) {
		return Err!("state-before fixture lacks the selected key");
	}

	let state: StateMap<OwnedEventId> = entries
		.into_iter()
		.filter(|(key, _)| *key != selected)
		.collect();

	match services
		.state_accessor
		.route(shortstatehash)
		.await?
	{
		| Route::Legacy(_) => {
			let compressed = services
				.state_compressor
				.compress_state_map(&state)
				.await?;

			services
				.state
				.set_event_state(event_id, room_id, compressed)
				.await
				.map(drop)
		},
		| Route::Manifold(_) => {
			let reduced = store_side_state(services, room_id, shortstatehash, &state).await?;

			record_state_before(services, event_id, reduced).await
		},
	}
}

/// Stores a state as a side version over a version of the room's chain.
///
/// A side version leaves the room's pointer, and the chain it follows, as they
/// are.
async fn store_side_state(
	services: &Services,
	room_id: &RoomId,
	anchor: ShortStateHash,
	state: &StateMap<OwnedEventId>,
) -> Result<ShortStateHash> {
	let shorteventids: Vec<_> = services
		.short
		.multi_get_or_create_shorteventid(state.values().map(AsRef::as_ref))
		.try_collect()
		.await?;

	let grouped = services
		.manifold
		.prepare_group(room_id, anchor, state.keys().zip(shorteventids))
		.await?
		.ok_or_else(|| err!("state-before fixture changed no entry"))?;

	let (txn, shortstatehash, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	txn.execute();
	drop(count);

	Ok(shortstatehash)
}
