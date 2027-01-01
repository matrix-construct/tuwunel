//! What a user's own event leaves of their unread counts in its room.
//!
//! With `push.send_clears_on_every_event` on, every event clears them. With it
//! off, a state event, a redaction, a reaction and an edit leave them alone.

use std::collections::BTreeMap;

use ruma::{
	EventId, OwnedEventId, RoomId,
	events::room::{member::MembershipState, topic::RoomTopicEventContent},
	room_id, user_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment, utils::BoolExt};
use tuwunel_matrix::pdu::{PduBuilder, RawPduId};

use super::{
	super::{PUSHKEY, seed_counts},
	SENDER_HTTP, alice, bob, http_pusher, join, message, plain_redaction, queued, recorded,
	redact, renamed, room_with, send, text,
};
use crate::{
	Services,
	rooms::timeline::RoomMutexGuard,
	test_utils::{
		accounts, amend, badges, damage, fixture, invite, membership, rename, set_membership,
	},
};

struct Room<'a> {
	services: &'a Services,
	room: &'a RoomId,
	state_lock: &'a RoomMutexGuard,

	/// The message alice's held push is for, which also roots her unread thread.
	older: &'a EventId,

	/// Whether every event clears the counts.
	every: bool,
}

/// One of alice's events.
///
/// It is expected to clear her counts while every event does.
struct Own {
	name: &'static str,
	builder: PduBuilder,

	/// Whether it leaves her counts alone once not every event clears them.
	keeps: bool,
}

#[derive(Debug, Default, PartialEq)]
struct Unread {
	/// The room's notification and highlight counts.
	counts: (u64, u64),

	/// The same two for each thread.
	threads: BTreeMap<OwnedEventId, (u64, u64)>,

	/// The pushes held back while alice was active.
	held: Vec<RawPduId>,

	/// The position her counts were last cleared through.
	stamp: Option<u64>,

	/// The position of her private marker.
	marker: Option<u64>,
}

/// Each kind of own event clears the counts and the held pushes and moves the
/// marker to itself, or does none of the three.
///
/// The rejoin follows a leave recorded without an event, so the room's state
/// still holds alice's join, as it does for a new display name.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn own_events_keep_or_clear_their_senders_counts() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (alice, bob) = (alice(), bob());

	for (room_id, every) in settings() {
		clear_on_every_event(services, every)?;
		room_with(services, room_id, alice, &[bob]).await?;

		let state_lock = &services.state.mutex.lock(room_id).await;
		let older = &send(services, room_id, bob, text("Older"), state_lock).await?;
		let own = &send(services, room_id, alice, text("Own"), state_lock).await?;
		let room = Room {
			services,
			room: room_id,
			state_lock,
			older,
			every,
		};

		let topic = RoomTopicEventContent::new("Topic".to_owned());
		let invited = membership(user_id!("@carol:localhost"), MembershipState::Invite);
		let reaction = event("m.reaction", relation("m.annotation", older))?;
		let vote = event("m.poll.response", relation("m.reference", older))?;
		let encrypted = |content| event("m.room.encrypted", content);
		let keeps = [
			("a reaction", reaction),
			("an edit", message(relation("m.replace", own))?),
			("an encrypted edit", encrypted(relation("m.replace", own))?),
			("a redaction", PduBuilder::redaction(own, None)),
			("a topic", PduBuilder::state("", &topic)),
			("a new display name", renamed(alice, Some("Renamed"))),
			("an invite", invited),
		];

		let clears = [
			("a message", message(text("Message"))?),
			("a thread reply", message(relation("m.thread", older))?),
			("a poll response", vote),
			("an encrypted message", encrypted(json!({}))?),
		];

		let moves = [
			("a rejoin", membership(alice, MembershipState::Join)),
			("a leave", membership(alice, MembershipState::Leave)),
		];

		let own = |keeps| move |(name, builder)| Own { name, builder, keeps };
		let keeps = keeps.into_iter().map(own(true));
		let clears = clears.into_iter().map(own(false));

		for event in keeps.chain(clears) {
			room.assert_left_by(event).await?;
		}

		set_membership(services, room_id, alice, MembershipState::Leave).await?;

		for event in moves.into_iter().map(own(false)) {
			room.assert_left_by(event).await?;
		}
	}

	Ok(())
}

/// Each value of `push.send_clears_on_every_event`, with a room of its own.
///
/// The option is changed in the running server, so a test also shows that it
/// needs no restart.
fn settings() -> [(&'static RoomId, bool); 2] {
	[(room_id!("!every:localhost"), true), (room_id!("!some:localhost"), false)]
}

fn clear_on_every_event(services: &Services, every: bool) -> Result {
	amend(services, |mut config| {
		config.push.send_clears_on_every_event = every;
		config
	})
	.map(drop)
}

fn event(kind: &str, content: JsonValue) -> Result<PduBuilder> {
	Ok(PduBuilder {
		event_type: kind.into(),
		..message(content)?
	})
}

fn relation(rel_type: &str, target: &EventId) -> JsonValue {
	json!({ "m.relates_to": { "rel_type": rel_type, "event_id": target, "key": "+1" } })
}

impl Room<'_> {
	/// Appends alice's event over seeded counts and a held push, and asserts
	/// what it did to them.
	///
	/// The event leaves all of her unread state as it was, or clears it and
	/// moves her position in the room to itself.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn assert_left_by(&self, Own { name, builder, keeps }: Own) -> Result {
		let Self { services, room, state_lock, older, every } = *self;
		let Services { pusher, timeline, .. } = services;
		let alice = alice();
		let older_id = timeline.get_pdu_id(older).await?;

		seed_counts(&pusher.db, alice, room, older);
		pusher.queue_suppressed_push(alice, PUSHKEY, room, older_id);

		let before = unread(services, room).await;
		let event = timeline
			.build_and_append_pdu(builder, alice, room, state_lock)
			.await?;

		let position = timeline.get_pdu_count(&event).await?;
		let read = Some(position.into_unsigned());
		let expected = if keeps && every.is_false() {
			before
		} else {
			Unread {
				stamp: read,
				marker: read,
				..Unread::default()
			}
		};

		assert_eq!(unread(services, room).await, expected, "{name}, with the option {every}");

		Ok(())
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unread(services: &Services, room: &RoomId) -> Unread {
	let Services { pusher, read_receipt, .. } = services;
	let alice = alice();
	let notifications = pusher.notification_count(alice, room).await;
	let highlights = pusher.highlight_count(alice, room).await;
	let threads = pusher
		.thread_notification_counts(alice, room)
		.await;

	let stamp = pusher.last_notification_read(alice, room).await;
	let marker = read_receipt
		.private_read_get_count(room, alice)
		.await;

	Unread {
		counts: (notifications, highlights),
		threads,
		held: queued(services, alice, room),
		stamp: stamp.ok(),
		marker: marker.map(|(count, _)| count).ok(),
	}
}

/// A rename whose sender's join record cannot be read is refused, and clears
/// nothing.
///
/// Treating the failed read as an absent record would make the rename look like
/// a join, which clears the counts.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn an_unreadable_join_record_clears_nothing() -> Result {
	let config = Figment::new()
		.merge(("push.send_clears_on_every_event", false))
		.merge(("rocksdb.cache_capacity_mb", 0.0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unreadable:localhost");
	let (alice, bob) = (alice(), bob());

	room_with(services, room, alice, &[bob]).await?;

	let state_lock = services.state.mutex.lock(room).await;

	send(services, room, bob, text("Unread"), &state_lock).await?;
	drop(state_lock);

	let before = unread(services, room).await;
	let damage = damage(services, "userroomid_joined").await?;
	let renamed = rename(services, room, alice, Some("Renamed")).await;

	damage.repair()?;

	assert_eq!(before.counts, (1, 0), "a message to lose");
	assert!(renamed.is_err(), "the rename is refused");
	assert_eq!(unread(services, room).await, before, "and clears nothing");

	Ok(())
}

/// A redaction that leaves its sender's counts alone still takes off the
/// notification of the event it redacts.
///
/// The stamp stays, since the redactor has read no further, and the redactor's
/// pusher is owed a badge for the lower count.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_redactor_keeps_the_rest_of_its_counts() -> Result {
	let config = Figment::new().merge(("push.send_clears_on_every_event", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let room = room_id!("!redactor:localhost");
	let (alice, bob) = (alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	http_pusher(services, alice, SENDER_HTTP);

	let state_lock = services.state.mutex.lock(room).await;
	let first = send(services, room, bob, text("First"), &state_lock).await?;
	let second = send(services, room, bob, text("Second"), &state_lock).await?;
	let stamp = pusher.last_notification_read(alice, room).await?;

	assert_eq!(pusher.notification_count(alice, room).await, 2, "both messages count");
	assert_eq!(badges(services, alice, SENDER_HTTP).await, 0, "no badge is owed yet");

	redact(services, plain_redaction(room, &first), &state_lock).await?;

	let second = services.timeline.get_pdu_count(&second).await?;
	let records = recorded(services, alice).await;
	let read = pusher.last_notification_read(alice, room).await?;

	assert_eq!(pusher.notification_count(alice, room).await, 1, "the other one still counts");
	assert_eq!(records, [second.into_unsigned()], "and keeps its record alone");
	assert_eq!(read, stamp, "alice has read no further");
	assert_eq!(badges(services, alice, SENDER_HTTP).await, 1, "one is owed for the lower count");

	Ok(())
}

/// Joining clears what the invite counted, whether or not every event clears
/// the counts.
///
/// Nothing else would: the invited user has read nothing in the room, and its
/// count first shows once they are in it.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn joining_clears_what_an_invite_counted() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (alice, bob) = (alice(), bob());

	accounts(services).await?;

	for (room, every) in settings() {
		clear_on_every_event(services, every)?;
		invite(services, room, alice, bob).await?;

		assert_eq!(pusher.notification_count(bob, room).await, 1, "the invite counts");

		let state_lock = services.state.mutex.lock(room).await;
		let joined = join(services, room, bob, &state_lock).await?;
		let joined = services.timeline.get_pdu_count(&joined).await?;
		let read = pusher.last_notification_read(bob, room).await?;

		assert_eq!(pusher.notification_count(bob, room).await, 0, "the join clears it");
		assert_eq!(read, joined.into_unsigned(), "through itself, with the option {every}");
	}

	Ok(())
}
