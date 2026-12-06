//! A crash on either side of a federated event's write leaves the event's state
//! wholly committed or wholly absent.
//!
//! Each test lays one template down as a twin, which receives the target
//! uninterrupted, and a crashed room, whose process ends at the target's first
//! write before or after the WAL holds it, or right after its receive returns.
//! A crash before the write also lays down a room the target never reaches.
//! The next phase reopens the database before any worker or redelivery runs:
//! the crashed room must match the unreached room after a crash before the
//! write and the twin otherwise. Where a later phase redelivers the target,
//! the crashed room must then match the twin.

use futures::TryStreamExt;
use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, UserId,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
};
use serde_json::from_value;
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_database::{SEP, keyval::KeyBuf, serialize_key};
use tuwunel_matrix::pdu::PduBuilder;

use super::{SignedEvent, bob, carol, dave, join_rules, member, opened, remote};
use crate::{
	Services,
	test_utils::{
		Crash, WatchedRow, alice, crash_at_write, phased_fixture, receive, remote_create,
		remote_key, remote_signed, timeline_room, view,
	},
};

/// One room's events from a template, signed as their servers sign them.
///
/// A branch template also carries a join the room soft-fails before the
/// target arrives; the target, soft-failed by an earlier arrival, is promoted
/// when the room accepts it and replays that join.
struct Template {
	/// The events laid down in the room's timeline, in order.
	laid: Vec<SignedEvent>,

	/// A join received after them, which the room soft-fails.
	soft_failed: Option<SignedEvent>,

	/// The event the crash interrupts.
	target: SignedEvent,

	/// The member whose join the target's write applies.
	joiner: &'static UserId,

	/// Whether the target was soft-failed earlier, so its acceptance promotes
	/// it.
	promoted: bool,
}

type BuildTemplate = fn(&Services, &RoomId) -> Result<Template>;

/// A crash before a remote join's write leaves the room as the join found it,
/// and redelivery then accepts the join as the twin did.
///
/// The join extends the frontier and changes the room's state, membership and
/// count: the shape a crash between an event's row and its state install once
/// tore.
#[tokio::test]
async fn a_crash_before_a_joins_write_leaves_the_room_unchanged() -> Result {
	crashed_at(Crash::Before, joined).await
}

/// A crash after a remote join's write leaves the join whole without
/// redelivery, which then finds it accepted.
///
/// A later local state event in each room builds on the join, and the readers
/// of an incremental sync from before it report the join once.
#[tokio::test]
async fn a_crash_after_a_joins_write_keeps_the_join_whole() -> Result {
	let Some((phase, fixture)) = phased_fixture(4, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_receiving(services, joined, Crash::After).await,
		| 1 => recovered(services, joined, Crash::After).await,
		| 2 => redelivered(services, joined, Crash::After).await,
		| _ => built_on(services).await,
	}
}

/// A crash before a promoted change's write leaves its branch's join
/// soft-failed and the change marked, and redelivery then promotes it.
///
/// The restart finds the change still soft-failed with its sticky candidate
/// withheld, the join unreplayed and the room's count and state as before.
#[tokio::test]
async fn a_crash_before_a_promoted_events_write_keeps_its_branch_unreplayed() -> Result {
	crashed_at(Crash::Before, branch).await
}

/// A crash after a promoted change's write keeps its replay, the room's count
/// and state, and both promotion deletes whole.
///
/// The restart finds the join replayed and the change's soft-fail marker and
/// sticky candidate gone, as the twin has them, before any redelivery.
#[tokio::test]
async fn a_crash_after_a_promoted_events_write_keeps_its_replay_whole() -> Result {
	crashed_at(Crash::After, branch).await
}

/// A remote join is durable once its receive returns.
///
/// The process ends right after the call with no flush of its own, as a crash
/// would, and the restart finds the join whole.
#[tokio::test]
async fn a_received_join_is_durable_when_its_receive_returns() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		return ended_after_receiving(services).await;
	}

	let target = joined(services, crashed())?.target.0;
	let accepted = services.timeline.get_pdu_id(&target).await;

	assert!(accepted.is_ok(), "the join survives the restart");
	assert_eq!(view(services, crashed()).await?, view(services, twin()).await?, "whole");

	Ok(())
}

async fn crashed_at(crash: Crash, build_template: BuildTemplate) -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_receiving(services, build_template, crash).await,
		| 1 => recovered(services, build_template, crash).await,
		| _ => redelivered(services, build_template, crash).await,
	}
}

/// Lays the template down, delivers the target to the twin, then ends the
/// process at the crashed room's copy of the target's write.
///
/// The room the target never reaches is laid down only for a crash before the
/// write, the one compared with it.
async fn crash_receiving(
	services: &Services,
	build_template: BuildTemplate,
	crash: Crash,
) -> Result {
	create_alice(services).await?;

	if matches!(crash, Crash::Before) {
		lay(services, build_template, unreached()).await?;
	}

	let twin_target = lay(services, build_template, twin())
		.await?
		.target;

	receive(services, remote(), twin(), twin_target).await?;

	let template = lay(services, build_template, crashed()).await?;
	let rows = core_rows(services, crashed(), &template).await?;
	let received = async move {
		receive(services, remote(), crashed(), template.target)
			.await
			.map(drop)
	};

	crash_at_write(services, &rows, crash, received).await
}

/// Compares the crashed room, reopened before anything runs, with the room it
/// must match.
///
/// `Crash::Before` leaves the target an outlier and the room matching the one
/// the target never reached. `Crash::After` leaves the room matching the twin,
/// including the records the twin's write left outstanding.
async fn recovered(services: &Services, build_template: BuildTemplate, crash: Crash) -> Result {
	let Template { target: (target, _), promoted, .. } = build_template(services, crashed())?;
	let placed = services.timeline.get_pdu_id(&target).await;
	let association = services.state.pdu_shortstatehash(&target).await;
	let outlier = services.db["eventid_outlierpdu"].get_blocking(target.as_bytes());
	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&target)
		.await;

	let candidate = candidate(services, crashed(), &target).await?;
	let withheld = services.db["roomid_softfailedsticky"].get_blocking(&candidate);

	let matched = match crash {
		| Crash::Before => unreached(),
		| Crash::After => twin(),
	};

	let expected = view(services, matched).await?;

	assert_eq!(view(services, crashed()).await?, expected, "the room matches {matched}");

	match crash {
		| Crash::Before => {
			assert!(placed.is_missing() && association.is_missing(), "no row and no state");
			assert!(outlier.is_ok(), "the target stays an outlier");
			assert_eq!((marked, withheld.is_ok()), (promoted, promoted), "marked if promoted");
		},
		| Crash::After => {
			assert!(placed.is_ok() && association.is_ok(), "the target has its row and state");
			assert!(outlier.is_missing(), "and is no longer an outlier");
			assert!(!marked && withheld.is_missing(), "a promoted target lost its marks");
		},
	}

	Ok(())
}

/// Redelivers the target to the crashed room, which then matches the twin.
///
/// After `Crash::Before` the redelivery places the target; after
/// `Crash::After` it finds the target placed.
async fn redelivered(services: &Services, build_template: BuildTemplate, crash: Crash) -> Result {
	let target = build_template(services, crashed())?.target;
	let target_id = target.0.clone();
	let handled = receive(services, remote(), crashed(), target).await?;
	let pdu_id = services.timeline.get_pdu_id(&target_id).await?;
	let placed = matches!(crash, Crash::Before);

	assert_eq!(handled, Some((pdu_id, placed)), "the redelivery's report");
	assert_eq!(
		view(services, crashed()).await?,
		view(services, twin()).await?,
		"the twin's room"
	);

	Ok(())
}

/// A later local state event builds on the join in the crashed room and the
/// twin alike, and the readers an incremental sync uses report the join once.
///
/// From the last laid event's count, a token from before the join, the
/// timeline holds the join once and then the local event; the joined member's
/// count is the join's, and the current state names the join.
async fn built_on(services: &Services) -> Result {
	let Template { laid, target: (target, _), .. } = joined(services, crashed())?;
	let (last, _) = laid
		.last()
		.expect("the template lays events down");

	for room in [twin(), crashed()] {
		set_displayname(services, room).await?;
	}

	let since = services.timeline.get_pdu_count(last).await?;
	let count = services.timeline.get_pdu_count(&target).await?;
	let latest = services
		.timeline
		.latest_pdu_in_room(crashed())
		.await?;

	let synced: Vec<OwnedEventId> = services
		.timeline
		.pdus(None, crashed(), Some(since))
		.map_ok(|(_, pdu)| pdu.event_id)
		.try_collect()
		.await?;

	let member_count = services
		.state_cache
		.get_joined_count(crashed(), carol())
		.await?;

	let member = services
		.state_accessor
		.room_state_get_id(crashed(), &StateEventType::RoomMember, carol().as_str())
		.await?;

	assert!(latest.prev_events.iter().eq([&target]), "the local event cites the join");
	assert_eq!(synced, [target.clone(), latest.event_id], "the sync's timeline holds it once");
	assert_eq!(member_count, count.into_unsigned(), "the member's count is the join's");
	assert_eq!(member, target, "and the room's state names it");
	assert_eq!(view(services, crashed()).await?, view(services, twin()).await?, "as the twin's");

	Ok(())
}

/// Delivers the join template's target to the twin and to the crashed room,
/// then ends the process with no flush.
///
/// Laying the crashed room down flushes the twin's write, so only the crashed
/// room's rests on the receive path's own flush.
async fn ended_after_receiving(services: &Services) -> Result {
	create_alice(services).await?;

	let twin_target = lay(services, joined, twin()).await?.target;

	receive(services, remote(), twin(), twin_target).await?;

	let target = lay(services, joined, crashed()).await?.target;

	receive(services, remote(), crashed(), target).await?;

	Crash::Before.kill(&services.db.engine)
}

/// Lays the template `build_template` builds down as `room` and returns it.
///
/// Its events go to the timeline, then a branch template's join arrives and
/// soft-fails. A target whose acceptance promotes it is marked soft-failed and
/// its sticky candidate withheld, as an earlier arrival would have left it,
/// under the room's state lock as every soft-fail marker's writer holds it.
async fn lay(
	services: &Services,
	build_template: BuildTemplate,
	room: &RoomId,
) -> Result<Template> {
	let template = build_template(services, room)?;

	timeline_room(services, room, template.laid.iter().cloned()).await?;

	if let Some(join) = &template.soft_failed {
		receive(services, remote(), room, join.clone()).await?;

		let soft_failed = services
			.pdu_metadata
			.is_event_soft_failed(&join.0)
			.await;

		assert!(soft_failed, "the template's join is soft-failed");
	}

	if template.promoted {
		let target = &template.target.0;
		let candidate = candidate(services, room, target).await?;
		let state_lock = services.state.mutex.lock(room).await;

		services
			.pdu_metadata
			.mark_event_soft_failed(target);

		services.db["roomid_softfailedsticky"].insert(&candidate, u64::MAX.to_be_bytes());
		drop(state_lock);
	}

	Ok(template)
}

/// Returns the rows of `room` the target's write commits.
///
/// The association's key is the target's short ID, created here as the write's
/// preparations would. The room's leaves are watched by its prefix, so a write
/// of any of them, an old leaf's delete included, notifies.
async fn core_rows(
	services: &Services,
	room: &RoomId,
	template: &Template,
) -> Result<Vec<WatchedRow>> {
	let (target, event) = &template.target;
	let in_room =
		|id: &EventId| KeyBuf::from_slice(&[room.as_bytes(), &[SEP], id.as_bytes()].concat());

	let room_key = || KeyBuf::from_slice(room.as_bytes());
	let prev_events: Vec<OwnedEventId> = from_value(event["prev_events"].clone())?;
	let shorteventid = services
		.short
		.get_or_create_shorteventid(target)
		.await;

	let rows = [
		("eventid_pduid", KeyBuf::from_slice(target.as_bytes())),
		("roomid_pduleaves", KeyBuf::from_slice(&[room.as_bytes(), &[SEP]].concat())),
		("shorteventid_shortstatehash", KeyBuf::from_slice(&shorteventid.to_be_bytes())),
		("roomid_shortstatehash", room_key()),
		("roomuserid_joined", serialize_key((room, template.joiner))?),
		("roomid_joinedcount", room_key()),
	];

	let references = prev_events
		.iter()
		.map(|prev| ("referencedevents", in_room(prev)));

	let promotion = match template.promoted {
		| false => Vec::new(),
		| true => vec![
			("softfailedeventids", KeyBuf::from_slice(target.as_bytes())),
			("roomid_softfailedsticky", candidate(services, room, target).await?),
		],
	};

	let watched = rows
		.into_iter()
		.chain(references)
		.chain(promotion)
		.collect();

	Ok(watched)
}

/// Returns the key of `target`'s withheld sticky candidate in `room`.
async fn candidate(services: &Services, room: &RoomId, target: &EventId) -> Result<KeyBuf> {
	let shortroomid = services.short.get_shortroomid(room).await?;

	serialize_key((shortroomid, target, 0_u8))
}

/// Builds the join template for `room`.
///
/// A remote creator's room that a local member joined, so a later phase can
/// send a local state event in it, and a remote user's join extending its
/// frontier as the target.
fn joined(services: &Services, room: &RoomId) -> Result<Template> {
	let key = remote_key(services, remote())?;
	let sign = |event| remote_signed(remote(), &key, &RoomVersionId::V11, event);
	let create = sign(remote_create(room, bob()))?;
	let [creator_join, public] = opened(&sign, room, &create.0)?;
	let auth = [&create.0, &public.0];
	let local_join = sign(member(room, alice(), &public.0, &auth, (4, 4)))?;
	let target = sign(member(room, carol(), &local_join.0, &auth, (5, 5)))?;

	Ok(Template {
		laid: vec![create, creator_join, public, local_join],
		soft_failed: None,
		target,
		joiner: carol(),
		promoted: false,
	})
}

/// Builds the branch template for `room`.
///
/// The room's join rules go invite-only after a remote user's join followed
/// their public rules, so the room soft-fails the join. The target, the
/// creator's change back to public on that join's branch, restores the rules
/// the join followed, so accepting it promotes it and replays the join.
fn branch(services: &Services, room: &RoomId) -> Result<Template> {
	let key = remote_key(services, remote())?;
	let sign = |event| remote_signed(remote(), &key, &RoomVersionId::V11, event);
	let create = sign(remote_create(room, bob()))?;
	let [creator_join, public] = opened(&sign, room, &create.0)?;
	let creator_auth = [&create.0, &creator_join.0];
	let invite = sign(join_rules(room, "invite", &public.0, creator_auth, (4, 10)))?;
	let join = sign(member(room, dave(), &public.0, &[&create.0, &public.0], (4, 11)))?;
	let change = sign(join_rules(room, "public", &join.0, creator_auth, (5, 30)))?;

	Ok(Template {
		laid: vec![create, creator_join, public, invite],
		soft_failed: Some(join),
		target: change,
		joiner: dave(),
		promoted: true,
	})
}

/// Sets the local member's display name in the room.
///
/// With no power levels in the room, a topic needs a level the member lacks,
/// but any member may update its own membership.
async fn set_displayname(services: &Services, room: &RoomId) -> Result {
	let state_lock = services.state.mutex.lock(room).await;
	let content = RoomMemberEventContent {
		displayname: Some("Alice".into()),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let builder = PduBuilder::state(alice().as_str(), &content);

	services
		.timeline
		.build_and_append_pdu(builder, alice(), room, &state_lock)
		.await
		.map(drop)
}

async fn create_alice(services: &Services) -> Result {
	services
		.users
		.create(alice(), Some("password"), None)
		.await
}

fn unreached() -> &'static RoomId { room_id!("!unreached:remote.example") }

fn twin() -> &'static RoomId { room_id!("!twin:remote.example") }

fn crashed() -> &'static RoomId { room_id!("!crashed:remote.example") }
