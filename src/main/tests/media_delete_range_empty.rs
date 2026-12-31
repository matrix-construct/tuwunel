#![cfg(test)]

use std::collections::BTreeSet;

use futures::TryStreamExt;
use serde_json::{from_value, json};
use tuwunel_admin::{fini, init};
use tuwunel_core::{
	Err, Result, err,
	ruma::{
		CanonicalJsonObject, EventId, Mxc, OwnedEventId, OwnedMxcUri, OwnedUserId, RoomId,
		UserId, events::StateEventType, room_id, user_id,
	},
	utils::{
		BoolExt,
		time::{now, timepoint_from_epoch},
	},
};
use tuwunel_matrix::{EventTypeExt, room::state::resolution::StateMap};
use tuwunel_service::{Services, users::Register};

use self::{maintain::maintain, reply::replied};

#[path = "fixture/maintain.rs"]
mod maintain;

#[path = "admin/reply.rs"]
mod reply;

type Row<'a> = (&'a str, &'a [u8], &'a [u8]);

const DANGLING_EVENT: &str = "$media-delete-dangling:localhost";

/// An empty eligible set is zero deletions, not an error: `delete_range` with
/// the purge_media_cache argument shape returns Ok(0), and the `media
/// delete-range` admin command reports zero deleted files.
///
/// With `keep_profiles`, the date and size delete spares the avatars of
/// passwordless local accounts such as bridge users. An account, avatar or room
/// row it cannot read fails that delete.
///
/// The same boot checks that `debug database-stats` prints the database's own
/// statistics once.
#[test]
fn media_delete_range_empty_set() -> Result {
	maintain(
		"media-delete-range-empty",
		["rooms.redaction.save_unredacted_events=true"],
		exercise,
	)
}

async fn exercise(services: &Services) -> Result {
	init(&services.admin);

	let outcome = async {
		empty_delete_range_is_zero(services).await?;
		delete_by_event_uses_retained_original(services).await?;
		date_size_delete_spares_passwordless_avatars(services).await?;
		database_statistics_print_once(services).await
	}
	.await;

	fini(&services.admin);

	outcome
}

async fn empty_delete_range_is_zero(services: &Services) -> Result {
	let cutoff = timepoint_from_epoch(now())?;

	let deleted = services
		.media
		.delete_range(cutoff, true, false, false)
		.await?;

	if deleted != 0 {
		return Err!("expected zero deletions over an empty media set: {deleted}");
	}

	match services
		.admin
		.command_in_place("media delete-range 7d --older-than".into())
		.await
	{
		| Ok(Some(output)) if output.as_str().contains("Deleted 0 total files.") => Ok(()),
		| Ok(None) => Err!("delete-range command produced no output"),
		| Ok(Some(output)) | Err(output) => {
			let output = output.as_str();

			Err!("unexpected delete-range output: {output}")
		},
	}
}

async fn delete_by_event_uses_retained_original(services: &Services) -> Result {
	let room = room_id!("!media-delete:localhost");
	let lock = services.state.mutex.lock(room).await;

	for (case, redacted, retained, media, expected) in [
		("live", false, false, true, "Deleted 1 total MXCs"),
		("retained", true, true, true, "Deleted 1 total MXCs"),
		("missing", true, false, true, "original unavailable"),
		("no-media", false, false, false, "found no MXC URLs"),
	] {
		let event_id = EventId::parse(format!("$media-delete-{case}:localhost"))?;
		let url = format!("mxc://{}/{case}", services.globals.server_name());
		let mxc: Mxc<'_> = url.as_str().try_into()?;
		let content = if media {
			json!({"msgtype": "m.file", "body": case, "url": url})
		} else {
			json!({"msgtype": "m.text", "body": case})
		};

		services
			.media
			.create(&mxc, None, None, Some("text/plain"), b"media-delete")
			.await?;

		let original: CanonicalJsonObject = from_value(json!({"content": content}))?;

		retained
			.then_async(async || {
				services
					.retention
					.save_original_pdu(&event_id, &original, &lock)
					.await;
			})
			.await;

		let live: CanonicalJsonObject = from_value(json!({
			"event_id": event_id,
			"room_id": room,
			"sender": services.globals.server_user,
			"type": "m.room.message",
			"content": if redacted { json!({}) } else { content },
			"unsigned": if redacted { json!({"redacted_because": {}}) } else { json!({}) },
			"prev_events": [], "auth_events": [], "depth": 1,
			"origin_server_ts": 1, "hashes": {"sha256": ""},
		}))?;

		services
			.timeline
			.add_pdu_outlier(&event_id, &live);

		let output = services
			.admin
			.command_in_place(format!("media delete-by-event --event-id {event_id}").into())
			.await;

		let (Ok(Some(output)) | Err(output)) = output else {
			return Err!("delete-by-event produced no output for {case}");
		};

		let output = output.as_str();

		if !output.contains(expected) {
			return Err!("unexpected delete-by-event output for {case}: {output}");
		}

		let stored = services.media.get_stored(&mxc).await;
		let deleted = media && (!redacted || retained);

		match stored {
			| Err(error) if deleted && error.is_not_found() => {},
			| Ok(_) if !deleted => {},
			| result => return Err!("unexpected media state for {case}: {result:?}"),
		}
	}

	Ok(())
}

async fn date_size_delete_spares_passwordless_avatars(services: &Services) -> Result {
	let server_name = services.globals.server_name();
	let bridge = UserId::parse_with_server_name("media-delete-bridge", server_name)?;
	let remote = user_id!("@media-delete:remote.test");

	services
		.users
		.full_register(Register {
			user_id: Some(&bridge),
			is_appservice: true,
			..Default::default()
		})
		.await?;

	services
		.users
		.create_if_absent(remote, None, None)
		.await?;

	let local: BTreeSet<OwnedUserId> = services
		.users
		.stream_local()
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	if !local.contains(&bridge) || local.contains(remote) {
		return Err!("bridge user unlisted or remote user listed: {local:?}");
	}

	let [avatar, stray]: [OwnedMxcUri; 2] =
		["bridge-avatar", "stray"].map(|name| format!("mxc://{server_name}/{name}").into());

	for url in [&avatar, &stray] {
		let mxc: Mxc<'_> = url.as_str().try_into()?;

		services
			.media
			.create(&mxc, None, None, Some("text/plain"), b"media-delete")
			.await?;
	}

	services
		.profile
		.set_avatar_url(&bridge, Some(&avatar), None)
		.await?;

	let deleted = services
		.media
		.delete_by_date_size(u64::MAX, 0, true)
		.await?;

	if deleted.contains(&avatar) || !deleted.contains(&stray) {
		return Err!("avatar deleted or stray upload kept: {deleted:?}");
	}

	let room = room_id!("!media-delete-avatar:localhost");
	let dangling = dangling_avatar_state(services, room)
		.await?
		.to_be_bytes();

	let avatar_row = [bridge.as_bytes(), b"\xffavatar_url"].concat();
	let room = room.as_bytes();
	let faults: [&[Row<'_>]; 6] = [
		&[("userid_password", b"\xff", b"")],
		&[("roomid_shortroomid", b"\xff", &[0; 8])],
		&[
			("roomid_shortroomid", room, &[0xFF; 8]),
			("roomid_shortstatehash", room, &[0; 4]),
		],
		&[
			("roomid_shortroomid", room, &[0xFF; 8]),
			("roomid_shortstatehash", room, &dangling),
		],
		&[
			("roomid_shortroomid", room, &[0xFF; 8]),
			("roomid_shortstatehash", room, &dangling),
			("eventid_pduid", DANGLING_EVENT.as_bytes(), &[0; 3]),
		],
		&[("useridprofilekey_value", &avatar_row, b"\xff")],
	];

	let mxc: Mxc<'_> = avatar.as_str().try_into()?;

	for rows in faults {
		refused_over(services, &mxc, rows).await?;
	}

	services
		.profile
		.set_avatar_url(&bridge, Some(&avatar), None)
		.await?;

	let deleted = services
		.media
		.delete_by_date_size(u64::MAX, 0, false)
		.await?;

	if !deleted.contains(&avatar) {
		return Err!("without keep_profiles the avatar must be deleted: {deleted:?}");
	}

	Ok(())
}

/// Saves a state whose room avatar names an event no row holds, returning its
/// short state hash.
///
/// The state loads and its avatar entry resolves to an event ID, so only the
/// event read fails: a reader taking that missing event for a missing avatar
/// would drop the avatar from the spare set. The room's state pointer is removed
/// again, so each fault writes its own.
async fn dangling_avatar_state(services: &Services, room_id: &RoomId) -> Result<u64> {
	let kind = &StateEventType::RoomAvatar;
	let dangling: OwnedEventId = DANGLING_EVENT.try_into()?;
	let state: StateMap<_> = [(kind.with_state_key(""), dangling.clone())].into();
	let lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.force_state(room_id, &state, &lock)
		.await?;

	let shortstatehash = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	services.db["roomid_shortstatehash"].remove(room_id);

	let named = services
		.state_accessor
		.state_get_id(shortstatehash, kind, "")
		.await;

	let dangles = named
		.as_ref()
		.is_ok_and(|named| named.eq(&dangling));

	assert!(dangles, "the saved state does not name the dangling avatar: {named:?}");

	Ok(shortstatehash)
}

/// A `keep_profiles` delete over rows it cannot read fails and keeps the
/// avatar.
///
/// Each row is written raw as (column, key, value) and removed again before
/// judging, so one case's fault never reaches the next. The avatar still being
/// stored shows the delete refused before deleting it.
async fn refused_over(services: &Services, avatar: &Mxc<'_>, rows: &[Row<'_>]) -> Result {
	for &(map, key, val) in rows {
		services.db[map].insert(key, val);
	}

	let refused = services
		.media
		.delete_by_date_size(u64::MAX, 0, true)
		.await;

	for &(map, key, _) in rows {
		services.db[map].remove(key);
	}

	let kept = services.media.get_stored(avatar).await;

	if refused.is_ok() || kept.is_err() {
		return Err!(
			"a delete over unreadable {rows:?} must fail and keep the avatar: {refused:?}"
		);
	}

	Ok(())
}

/// `debug database-stats` prints the statistics RocksDB keeps for the whole
/// database once, with real counts, and the per-map part under each map.
///
/// Asked for the database's statistics alone, it prints no map, even one named.
async fn database_statistics_print_once(services: &Services) -> Result {
	const HEADING: &str = "** DB Stats **";

	let report = replied(services, "debug database-stats").await?;
	let (database, maps) = report
		.strip_prefix("##### database:\n")
		.and_then(|report| report.split_once("#####"))
		.ok_or_else(|| err!("the database's statistics do not come first: {report}"))?;

	assert!(database.contains("Cumulative writes: "), "{database}");
	assert!(!database.contains("Cumulative writes: 0 writes"), "{database}");
	assert_eq!(report.matches(HEADING).count(), 1, "database statistics repeated");
	assert!(maps.contains(" global:\n"), "no block for the global map");

	let database = replied(services, "debug database-stats rocksdb.dbstats --map global").await?;

	assert_eq!(database.matches(HEADING).count(), 1, "{database}");
	assert!(!database.contains("##### global:"), "{database}");

	Ok(())
}
