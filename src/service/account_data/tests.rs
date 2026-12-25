use std::{borrow::Cow, pin::pin, time::Duration};

use futures::{StreamExt, TryStreamExt, future::join};
use ruma::{
	RoomId, UserId,
	events::{
		GlobalAccountDataEventType::PushRules, RoomAccountDataEventType,
		push_rules::PushRulesEvent, tag::TagName,
	},
	push::{
		Actions, AnyPushRuleRef, NewPushRule, NewSimplePushRule, PredefinedOverrideRuleId,
		RuleKind, Ruleset,
	},
	room_id, user_id,
};
use serde_json::{Value as JsonValue, json};
use tokio::time::timeout;
use tuwunel_core::{
	Err, Error, Result, config::Figment, err, itertools::Itertools, utils::result::NotFound,
};
use tuwunel_database::{Deserialized, serialize_key};

use super::{Revision, Service};
use crate::test_utils::{
	RETIRED_RULE, disabled_room_rules, fixture, put_disabled_room_rules,
	put_retired_mention_rules, write_holding,
};

const WATCH_WINDOW: Duration = Duration::from_millis(500);

const KIND: &str = "org.example.revision";

const KEPT: &str = "u.kept";

const FIRST: &str = "u.first";

const SECOND: &str = "u.second";

const TRUNCATED: &[u8] = br#"{"type":"m.tag","content":"#;

/// Two updates of one type waiting on their user's lock leave one revision,
/// the last write's, which the pointer names.
///
/// Each update reads the pointer under the lock, so it replaces the revision
/// the other stored. Neither holds a sequence number while it waits, so the
/// sync frontier is not held behind the lock.
#[tokio::test]
async fn concurrent_updates_keep_one_revision() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@writer:localhost");
	let (initial, one, two) = (revision(0), revision(1), revision(2));

	account_data
		.update(None, user_id, KIND.into(), &initial)
		.await?;

	let updating = account_data.updating.lock(user_id).await;
	let mut first = pin!(account_data.update(None, user_id, KIND.into(), &one));
	let mut second = pin!(account_data.update(None, user_id, KIND.into(), &two));
	let (first_waited, second_waited) =
		join(timeout(WATCH_WINDOW, first.as_mut()), timeout(WATCH_WINDOW, second.as_mut())).await;

	assert!(
		first_waited.is_err() && second_waited.is_err(),
		"an update finished while its user's lock was held"
	);

	let frontier = timeout(WATCH_WINDOW, fixture.services.globals.wait_pending()).await;

	assert!(
		matches!(frontier, Ok(Ok(_))),
		"an update waiting on the lock holds a sequence number"
	);

	drop(updating);
	first.await?;
	second.await?;

	let revisions = account_data
		.changes_since(None, user_id, 0, None)
		.count()
		.await;

	assert_eq!(revisions, 1, "a superseded revision is left in the log");

	let stored: JsonValue = account_data
		.get_global(user_id, KIND.into())
		.await?;

	assert_eq!(stored, two);

	Ok(())
}

/// A revision staged twice with one count in one write stays current.
///
/// The first staged pointer names the same blob key the second staging uses.
/// The second staging must delete that key before putting its replacement.
#[tokio::test]
async fn a_revision_staged_twice_under_one_key_stays_current() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let user_id = user_id!("@writer:localhost");
	let (one, two) = (revision(1), revision(2));
	let staged = |data| Revision::new(None, user_id, KIND.into(), Cow::Borrowed(data));
	let count = services.globals.next_count();
	let updating = account_data.lock(user_id).await;
	let txn = account_data
		.stage(services.db.txn(), &updating, staged(&one)?, *count)
		.await;

	let txn = account_data
		.stage(txn, &updating, staged(&two)?, *count)
		.await;

	txn.execute();
	drop((updating, count));

	let stored: JsonValue = account_data
		.get_global(user_id, KIND.into())
		.await?;

	assert_eq!(stored, two, "the revision staged again lost its blob");

	Ok(())
}

/// Copying a room push rule over a destination rule with the same actions
/// writes no revision.
///
/// A room created from a predecessor copies its creator's rule twice, at the
/// creator's join and again from the creation route.
#[tokio::test]
async fn a_push_rule_copy_over_the_same_rule_writes_no_revision() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let user_id = user_id!("@writer:localhost");
	let (old, new) = (room_id!("!old:localhost"), room_id!("!new:localhost"));
	let pointer = serialize_key((None::<&RoomId>, user_id, "m.push_rules"))?;
	let current = || services.db["roomusertype_roomuserdataid"].get_blocking(&pointer);

	put_disabled_room_rules(services, user_id, [old]).await?;
	account_data
		.copy_room_push_rule(user_id, old, new)
		.await?;

	let copied = current().map(Vec::from)?;

	account_data
		.copy_room_push_rule(user_id, old, new)
		.await?;

	assert_eq!(*current()?, *copied, "the repeated copy wrote a revision");

	Ok(())
}

/// An erase takes its user's lock before it scans, so an update ahead of it
/// leaves nothing the scans miss.
///
/// The update holds the place ahead of the erase in the lock's queue. An erase
/// that scanned first would delete the pointer the update rewrote and keep the
/// new revision, which nothing would name.
#[tokio::test]
async fn erase_waits_for_a_running_update() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@eraser:localhost");
	let (initial, next) = (revision(0), revision(1));

	account_data
		.update(None, user_id, KIND.into(), &initial)
		.await?;

	let updating = account_data.updating.lock(user_id).await;
	let mut update = pin!(account_data.update(None, user_id, KIND.into(), &next));
	let mut erase = pin!(account_data.erase_user(user_id, None));
	let (update_waited, erase_waited) =
		join(timeout(WATCH_WINDOW, update.as_mut()), timeout(WATCH_WINDOW, erase.as_mut())).await;

	assert!(
		update_waited.is_err() && erase_waited.is_err(),
		"an update or an erase finished while its user's lock was held"
	);

	drop(updating);
	update.await?;
	erase.await;

	let revisions = account_data
		.changes_since(None, user_id, 0, None)
		.count()
		.await;

	assert_eq!(revisions, 0, "the erase left a value behind");

	let pointer = account_data
		.db
		.roomusertype_roomuserdataid
		.qry(&(None::<&RoomId>, user_id, KIND))
		.await;

	assert!(pointer.is_err(), "the erase left a pointer behind");

	Ok(())
}

/// Two tag writes waiting on their user's lock both land.
///
/// Each reads the stored set only once it holds the lock, so the second merges
/// into the set the first stored rather than into the one both would have read
/// before waiting.
#[tokio::test]
async fn concurrent_tag_writes_keep_every_tag() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@tagger:localhost");
	let room_id = room_id!("!tagged:localhost");

	account_data
		.set_room_tag(user_id, room_id, KEPT.into(), None)
		.await?;

	let updating = account_data.updating.lock(user_id).await;
	let mut first = pin!(account_data.set_room_tag(user_id, room_id, FIRST.into(), None));
	let mut second = pin!(account_data.set_room_tag(user_id, room_id, SECOND.into(), None));
	let (first_waited, second_waited) =
		join(timeout(WATCH_WINDOW, first.as_mut()), timeout(WATCH_WINDOW, second.as_mut())).await;

	assert!(
		first_waited.is_err() && second_waited.is_err(),
		"a tag write finished while its user's lock was held"
	);

	drop(updating);
	first.await?;
	second.await?;

	let tags = account_data
		.get_room_tags(user_id, room_id)
		.await?;

	assert!(
		[KEPT, FIRST, SECOND]
			.map(TagName::from)
			.iter()
			.all(|tag| tags.contains_key(tag)),
		"a concurrent tag write was lost: {tags:?}"
	);

	Ok(())
}

/// A tag write after the tag set was deleted starts from an empty set.
///
/// The MSC3391 tombstone's empty content does not read as a tag event, so a
/// merge taking it for an unreadable set would refuse every later tag.
#[tokio::test]
async fn tag_write_after_deletion_starts_empty() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@untagger:localhost");
	let room_id = room_id!("!untagged:localhost");

	account_data
		.set_room_tag(user_id, room_id, KEPT.into(), None)
		.await?;

	account_data
		.delete(Some(room_id), user_id, RoomAccountDataEventType::Tag)
		.await?;

	account_data
		.set_room_tag(user_id, room_id, FIRST.into(), None)
		.await?;

	let tags = account_data
		.get_room_tags(user_id, room_id)
		.await?;

	assert!(tags.keys().eq([&TagName::from(FIRST)]), "the deleted set came back: {tags:?}");

	Ok(())
}

/// A tag counts as placed whatever its value holds.
///
/// A server notices room is known by its tag, so a damaged value must not make
/// it an ordinary room, and a damaged set must not read as an empty one.
#[tokio::test]
async fn a_damaged_tag_still_counts_as_placed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@noticed:localhost");
	let room_id = room_id!("!notices:localhost");
	let tag = &TagName::ServerNotice;

	let placed = account_data
		.has_room_tag(user_id, room_id, tag)
		.await?;

	assert!(!placed, "a room without tags has one");

	for (content, placed) in [
		(json!({ "tags": { "m.server_notice": {} } }), Some(true)),
		(json!({ "tags": { "m.server_notice": { "order": [] } } }), Some(true)),
		(json!({ "tags": { "u.other": {} } }), Some(false)),
		(json!({}), Some(false)),
		(json!({ "tags": null }), Some(false)),
		(json!({ "tags": 5 }), None),
	] {
		let event = json!({ "type": "m.tag", "content": content });

		account_data
			.update(Some(room_id), user_id, RoomAccountDataEventType::Tag, &event)
			.await?;

		let found = account_data
			.has_room_tag(user_id, room_id, tag)
			.await
			.ok();

		assert_eq!(found, placed, "{content}");
	}

	Ok(())
}

/// Tag writes change only the named tag and keep fields the server does not model.
///
/// The stored event is edited as JSON, so another tag's extra metadata and a
/// sibling of the tag set survive an addition, and the removal that follows
/// leaves the event as it was stored.
#[tokio::test]
async fn tag_writes_keep_fields_they_do_not_model() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@annotator:localhost");
	let room_id = room_id!("!annotated:localhost");
	let stored = json!({
		"type": "m.tag",
		"content": {
			"tags": { "u.kept": { "order": 0.5, "org.example.color": "blue" } },
			"org.example.note": "kept",
		},
	});

	account_data
		.update(Some(room_id), user_id, RoomAccountDataEventType::Tag, &stored)
		.await?;

	account_data
		.set_room_tag(user_id, room_id, FIRST.into(), None)
		.await?;

	account_data
		.remove_room_tag(user_id, room_id, &FIRST.into())
		.await?;

	let merged: JsonValue = account_data
		.get_room(room_id, user_id, RoomAccountDataEventType::Tag)
		.await?;

	assert_eq!(merged, stored);

	Ok(())
}

/// A tag write refuses a stored set it cannot read and leaves it in place.
///
/// Starting from an empty set instead would replace whatever the unreadable
/// value held with the one new tag.
#[tokio::test]
async fn tag_write_keeps_an_unreadable_set() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@misfiler:localhost");
	let room_id = room_id!("!misfiled:localhost");
	let unreadable = json!({ "type": "m.tag", "content": { "tags": "unreadable" } });

	account_data
		.update(Some(room_id), user_id, RoomAccountDataEventType::Tag, &unreadable)
		.await?;

	let written = account_data
		.set_room_tag(user_id, room_id, FIRST.into(), None)
		.await;

	assert!(written.is_err(), "a tag write replaced an unreadable set");

	let stored: JsonValue = account_data
		.get_room(room_id, user_id, RoomAccountDataEventType::Tag)
		.await?;

	assert_eq!(stored, unreadable);

	Ok(())
}

/// A tag write refuses a stored value that does not decode and leaves it.
///
/// The failed read reaches the merge as an error, which the write returns
/// rather than starting the tag set over.
#[tokio::test]
async fn tag_write_keeps_an_undecodable_value() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@garbler:localhost");
	let room_id = room_id!("!garbled:localhost");

	account_data
		.set_room_tag(user_id, room_id, KEPT.into(), None)
		.await?;

	let pointer: Vec<u8> = account_data
		.db
		.roomusertype_roomuserdataid
		.qry(&(Some(room_id), user_id, "m.tag"))
		.await?
		.into();

	account_data
		.db
		.roomuserdataid_accountdata
		.insert(&pointer, TRUNCATED);

	let written = account_data
		.set_room_tag(user_id, room_id, FIRST.into(), None)
		.await;

	assert!(written.is_err(), "a tag write replaced an undecodable value");

	let stored = account_data
		.get_raw(Some(room_id), user_id, "m.tag")
		.await?;

	assert_eq!(&*stored, TRUNCATED);

	Ok(())
}

/// A read follows a moved pointer to the revision that replaced its own.
///
/// The update deletes the revision the pointer named in the transaction that
/// moves it, so a read stopping at the first miss would report an item that is
/// stored as missing.
#[tokio::test]
async fn a_read_racing_a_replacement_follows_the_moved_pointer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@reader:localhost");
	let pointer = serialize_key((None::<&RoomId>, user_id, KIND))?;
	let (one, two) = (revision(1), revision(2));

	account_data
		.update(None, user_id, KIND.into(), &one)
		.await?;

	let superseded = account_data
		.db
		.roomusertype_roomuserdataid
		.get(&pointer)
		.await?;

	account_data
		.update(None, user_id, KIND.into(), &two)
		.await?;

	let read = account_data
		.follow(&pointer, superseded)
		.await
		.deserialized::<JsonValue>()
		.map_err(|e| e.to_string());

	assert_eq!(read, Ok(two), "the read did not follow the pointer");

	Ok(())
}

/// A room returns the current revision of each type, and a deletion only when it
/// came after `since`.
///
/// Each type starts with a revision that an old write race left behind on
/// either side of its current count. Neither may appear in the result.
#[tokio::test]
async fn a_room_returns_the_current_revision_of_each_type() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let globals = &fixture.services.globals;
	let rows = &account_data.db.roomuserdataid_accountdata;
	let user_id = user_id!("@joiner:localhost");
	let room_id = room_id!("!joined:localhost");
	let [kept, deleted, deleted_later] = ["a.kept", "b.deleted", "c.deleted-later"];
	let revision = |kind, n| json!({ "type": kind, "content": { "n": n } });
	let deletion = |kind| json!({ "type": kind, "content": {} });
	let update = async |event: &JsonValue| {
		let kind = event["type"].as_str().expect("a type").into();

		account_data
			.update(Some(room_id), user_id, kind, event)
			.await
	};

	for (kind, next) in [
		(kept, revision(kept, 2)),
		(deleted, deletion(deleted)),
		(deleted_later, revision(deleted_later, 2)),
	] {
		update(&revision(kind, 1)).await?;

		let lower: Vec<u8> = account_data
			.db
			.roomusertype_roomuserdataid
			.qry(&(Some(room_id), user_id, kind))
			.await?
			.into();

		update(&next).await?;

		let count = globals.next_count();
		let higher = serialize_key((Some(room_id), user_id, *count, kind))?;

		rows.insert(&lower, revision(kind, 1).to_string());
		rows.insert(&higher, revision(kind, 3).to_string());
	}

	let since = globals.current_count();

	update(&deletion(deleted_later)).await?;

	let current: Vec<JsonValue> = account_data
		.current_in_room(room_id, user_id, since)
		.map(|event| serde_json::from_str(event.json().get()))
		.try_collect()
		.await?;

	// The reads finish in any order.
	let current = current
		.into_iter()
		.sorted_unstable_by_key(|event| event["type"].to_string());

	assert!(
		current
			.clone()
			.eq([revision(kept, 2), deletion(deleted_later)]),
		"the room gave {current:?}"
	);

	Ok(())
}

/// A pointer naming a revision that storage lacks reads as missing.
///
/// No update moves it, so a read that kept following it would never end.
#[tokio::test]
async fn a_pointer_to_a_missing_revision_reads_as_missing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@orphan:localhost");

	account_data
		.update(None, user_id, KIND.into(), &revision(1))
		.await?;

	let blob = account_data
		.db
		.roomusertype_roomuserdataid
		.qry(&(None::<&RoomId>, user_id, KIND))
		.await?;

	account_data
		.db
		.roomuserdataid_accountdata
		.remove(&blob);

	let read = timeout(WATCH_WINDOW, account_data.get_raw(None, user_id, KIND)).await;

	assert!(
		matches!(&read, Ok(read) if read.is_missing()),
		"a pointer to a missing revision did not read as missing: {read:?}"
	);

	Ok(())
}

/// A rule edit waiting on its user's lock keeps the rules written before it.
///
/// The edit reads the ruleset once it holds the lock, so it adds its rule to
/// the one stored meanwhile instead of saving the one it would have read before
/// waiting.
#[tokio::test]
async fn a_rule_edit_waiting_on_the_lock_keeps_the_rules_written_before_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let user_id = user_id!("@editor:localhost");
	let (stored, edited, meanwhile) = (
		room_id!("!stored:localhost"),
		room_id!("!edited:localhost"),
		room_id!("!meanwhile:localhost"),
	);

	put_disabled_room_rules(services, user_id, [stored]).await?;

	let updating = account_data.lock(user_id).await;
	let edit = account_data.modify_push_rules(user_id, |rules| insert_room_rule(rules, edited));
	let mut edit = pin!(edit);

	assert!(
		timeout(WATCH_WINDOW, edit.as_mut())
			.await
			.is_err(),
		"an edit finished while its user's lock was held"
	);

	let rules = disabled_room_rules([stored, meanwhile]);

	write_holding(services, updating, user_id, &PushRules, &rules).await?;
	edit.await?;

	let rules: PushRulesEvent = account_data
		.get_global(user_id, PushRules)
		.await?;

	assert!(
		[stored, edited, meanwhile]
			.into_iter()
			.all(|room_id| has_room_rule(&rules.content.global, room_id)),
		"a rule was lost: {rules:?}"
	);

	Ok(())
}

fn insert_room_rule(ruleset: &mut Ruleset, room_id: &RoomId) -> Result {
	let rule = NewSimplePushRule::new(room_id.to_owned(), Actions::new());

	ruleset
		.insert(NewPushRule::Room(rule), None, None)
		.map_err(|e| err!("{e}"))
}

fn has_room_rule(ruleset: &Ruleset, room_id: &RoomId) -> bool {
	ruleset.get(RuleKind::Room, room_id).is_some()
}

/// An edit for a user without stored rules starts from the server's defaults.
///
/// A refused edit still stores nothing.
#[tokio::test]
async fn a_rule_edit_without_stored_rules_starts_from_the_defaults() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@ruleless:localhost");
	let room_id = room_id!("!edited:localhost");
	let refused = account_data
		.modify_push_rules(user_id, |_| Err!(Request(NotFound("no such rule"))))
		.await;

	let stored = account_data
		.get_raw(None, user_id, "m.push_rules")
		.await;

	assert!(refused.is_missing(), "a refused edit answered {refused:?}");
	assert!(stored.is_missing(), "a refused edit stored rules");

	account_data
		.modify_push_rules(user_id, |rules| insert_room_rule(rules, room_id))
		.await?;

	let rules = stored_defaults(account_data, user_id).await?;

	assert!(has_room_rule(&rules, room_id), "the edit was lost: {rules:?}");

	Ok(())
}

/// Reads the user's stored rules, which must hold the server's defaults.
///
/// The default reply rule stands for them all, as it does for the upgrade.
async fn stored_defaults(account_data: &Service, user_id: &UserId) -> Result<Ruleset> {
	let rules: PushRulesEvent = account_data
		.get_global(user_id, PushRules)
		.await?;

	let rules = rules.content.global;
	let reply = rules.get(RuleKind::Override, PredefinedOverrideRuleId::Reply);

	assert!(reply.is_some(), "the defaults are missing: {rules:?}");

	Ok(rules)
}

/// An edit leaves the retired mention rules in place.
///
/// No event is judged by them any more, but a client that still holds one may
/// switch it off, and that request must not fail.
#[tokio::test]
async fn a_rule_edit_keeps_the_retired_mention_rules() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let user_id = user_id!("@retired:localhost");

	put_retired_mention_rules(services, user_id).await?;
	account_data
		.modify_push_rules(user_id, |rules| {
			rules
				.set_enabled(RuleKind::Override, RETIRED_RULE, false)
				.map_err(|e| err!("{e}"))
		})
		.await?;

	let rules: PushRulesEvent = account_data
		.get_global(user_id, PushRules)
		.await?;

	let enabled = rules
		.content
		.global
		.get(RuleKind::Override, RETIRED_RULE)
		.map(AnyPushRuleRef::enabled);

	assert_eq!(enabled, Some(false));

	Ok(())
}

/// Seeding gives the defaults to a user who has no rules and to nobody else.
///
/// Rules that cannot be read stay as they are, and are no error.
#[tokio::test]
async fn seeding_stores_the_defaults_only_where_no_rules_are() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let without = user_id!("@without:localhost");
	let holding = user_id!("@holding:localhost");
	let damaged = user_id!("@damaged:localhost");
	let unreadable = json!({ "type": PushRules, "content": { "global": "none" } });

	put_disabled_room_rules(services, holding, [room_id!("!kept:localhost")]).await?;
	account_data
		.update(None, damaged, "m.push_rules".into(), &unreadable)
		.await?;

	let rows = async || {
		let held = account_data
			.get_raw(None, holding, "m.push_rules")
			.await?;

		let damaged = account_data
			.get_raw(None, damaged, "m.push_rules")
			.await?;

		Ok::<_, Error>((held.to_vec(), damaged.to_vec()))
	};

	let before = rows().await?;

	for user_id in [without, holding, damaged] {
		account_data.seed_push_rules(user_id).await?;
	}

	assert_eq!(rows().await?, before, "seeding wrote over stored rules");

	stored_defaults(account_data, without).await?;

	Ok(())
}

/// A read that finds no rules keeps the ones written before it could seed.
///
/// The read decides again under the lock. The rules it finds there lack the
/// default reply rule, so it upgrades them rather than storing the defaults
/// over them.
#[tokio::test]
async fn a_ruleset_seeded_on_read_keeps_the_rules_written_meanwhile() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let account_data = &services.account_data;
	let user_id = user_id!("@seeded:localhost");
	let room_id = room_id!("!meanwhile:localhost");
	let updating = account_data.lock(user_id).await;
	let mut read = pin!(account_data.current_push_rules(user_id));

	assert!(
		timeout(WATCH_WINDOW, read.as_mut())
			.await
			.is_err(),
		"a read seeded rules while its user's lock was held"
	);

	let rules = disabled_room_rules([room_id]);

	write_holding(services, updating, user_id, &PushRules, &rules).await?;

	let served = read.await?;
	let stored: PushRulesEvent = account_data
		.get_global(user_id, PushRules)
		.await?;

	for ruleset in [&served, &stored.content.global] {
		assert!(has_room_rule(ruleset, room_id), "the rule was lost: {ruleset:?}");
		assert!(
			ruleset
				.get(RuleKind::Override, PredefinedOverrideRuleId::Reply)
				.is_some(),
			"the ruleset was not upgraded: {ruleset:?}"
		);
	}

	Ok(())
}

/// Stored rules that do not decode are refused by a read and an edit, and stay
/// in place.
///
/// Only the user could write them again, so neither may put the server's
/// defaults over them.
#[tokio::test]
async fn unreadable_push_rules_are_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let account_data = &fixture.services.account_data;
	let user_id = user_id!("@corrupted:localhost");
	let kind = "m.push_rules";
	let unreadable = json!({ "type": kind, "content": { "global": "unreadable" } });

	account_data
		.update(None, user_id, kind.into(), &unreadable)
		.await?;

	let read = account_data.current_push_rules(user_id).await;
	let edited = account_data
		.modify_push_rules(user_id, |_| Ok(()))
		.await;

	assert!(matches!(read, Err(Error::Database(_))), "a read answered {read:?}");
	assert!(matches!(edited, Err(Error::Database(_))), "an edit answered {edited:?}");

	let stored: JsonValue = account_data
		.get_global(user_id, PushRules)
		.await?;

	assert_eq!(stored, unreadable);

	Ok(())
}

fn revision(n: u8) -> JsonValue { json!({ "type": KIND, "content": { "n": n } }) }
