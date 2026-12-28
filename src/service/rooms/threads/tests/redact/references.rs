//! The `m.reference` summary read from rows a client cannot leave behind.
//!
//! Each row is planted through the relation index's own writer.

use ruma::{
	EventId, OwnedEventId, UserId,
	events::relation::RelationType::{self, Reference, Replacement},
	user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment, implement};
use tuwunel_matrix::pdu::PduCount;

use super::{Room, edit, event, id, reply, sender, text, thread};
use crate::test_utils::fixture;

/// A reference whose row outlives it is not listed.
///
/// A purge that keeps local events leaves the rows of the remote references it
/// deletes, and a redacted reference may be stored with its row still there.
/// A limit of `usize::MAX` reads every row.
#[tokio::test]
async fn a_purged_or_redacted_reference_is_not_listed() -> Result {
	let config = bundling().merge(("rooms.relations.reference_search_limit", usize::MAX));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = Room::new(services).await?;
	let [parent, remote, local, redacted] = ["parent", "remote", "local", "redacted"].map(id);

	room.append(1, &parent, text()).await?;
	room.relate(2, &remote, &parent, user_id!("@bob:remote.example"), Reference)
		.await?;

	room.relate(3, &local, &parent, sender(), Reference)
		.await?;

	room.relate(4, &redacted, &parent, sender(), Reference)
		.await?;

	assert_eq!(room.references(&parent).await?, json!([&remote, &local, &redacted].map(listed)));

	let delete_local_events = false;
	let purged = services
		.timeline
		.purge_history(room.2, PduCount::Normal(5), delete_local_events)
		.await?;

	assert_eq!(purged, 1, "the remote reference alone");
	assert_eq!(room.references(&parent).await?, json!([&local, &redacted].map(listed)));

	let redaction = json!({ "redacted_because": { "event_id": "$redaction:localhost" } });

	room.set_unsigned(&redacted, &redaction).await?;

	assert_eq!(room.references(&parent).await?, json!([listed(&local)]));

	Ok(())
}

fn bundling() -> Figment { Figment::new().merge(("rooms.relations.bundle_references", true)) }

/// Store an edit of `parent` or a reference to it, with its index row.
///
/// Only the typed row is written, which the summaries read.
#[implement(Room, params = "<'_>")]
async fn relate(
	&self,
	count: u64,
	event_id: &EventId,
	parent: &EventId,
	user: &UserId,
	kind: RelationType,
) -> Result {
	let content = match kind {
		| Replacement => edit(parent),
		| _ => reply(parent, "m.reference"),
	};

	let mut child = event(self.2, event_id, "m.room.message", content);

	child["sender"] = json!(user);

	let count = PduCount::Normal(count);
	let (_, child) = self.store_event(count, event_id, child)?;

	self.0
		.pdu_metadata
		.add_typed_relation(self.1, count, parent, &child, kind)
		.await;

	Ok(())
}

#[implement(Room, params = "<'_>")]
async fn references(&self, event_id: &EventId) -> Result<Value> {
	let mut served = self.served(event_id, sender()).await?;
	let chunk = served["unsigned"]["m.relations"]["m.reference"]["chunk"].take();

	Ok(chunk)
}

fn listed(event_id: &OwnedEventId) -> Value { json!({ "event_id": event_id }) }

/// A search limit of zero lists nothing.
///
/// The setting accepts it, and the one row is already past it.
#[tokio::test]
async fn a_limit_of_zero_lists_no_reference() -> Result {
	let config = bundling().merge(("rooms.relations.reference_search_limit", 0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let room = Room::new(&fixture.services).await?;
	let [parent, child] = ["parent", "child"].map(id);

	room.append(1, &parent, text()).await?;
	room.relate(2, &child, &parent, sender(), Reference)
		.await?;

	assert_eq!(room.references(&parent).await?, Value::Null);

	Ok(())
}

/// With both settings on, a thread's latest reply carries its edit, its
/// references, or both.
///
/// Neither bundle may wait for the other or take its place.
#[tokio::test]
async fn latest_reply_carries_its_edit_and_its_references() -> Result {
	let config = bundling().merge(("rooms.relations.bundle_edits", true));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let room = Room::new(&fixture.services).await?;

	for (name, count, edited, referenced) in [
		("both", 10, true, true),
		("edit", 20, true, false),
		("reference", 30, false, true),
	] {
		let [root, latest, edit, reference] =
			["root", "latest", "edit", "reference"].map(|part| id(&format!("{part}-{name}")));

		room.append(count, &root, text()).await?;
		room.append(count.saturating_add(1), &latest, thread(&root))
			.await?;

		if edited {
			room.relate(count.saturating_add(2), &edit, &latest, sender(), Replacement)
				.await?;
		}

		if referenced {
			room.relate(count.saturating_add(3), &reference, &latest, sender(), Reference)
				.await?;
		}

		let served = room.served(&root, sender()).await?;
		let latest = &served["unsigned"]["m.relations"]["m.thread"]["latest_event"];
		let relations = &latest["unsigned"]["m.relations"];

		assert_eq!(
			relations["m.replace"]["event_id"].as_str(),
			edited.then_some(edit.as_str()),
			"{name}: the edit of the latest reply",
		);

		let expected = referenced.then(|| vec![listed(&reference)]);

		assert_eq!(
			relations["m.reference"]["chunk"].as_array(),
			expected.as_ref(),
			"{name}: the references of the latest reply",
		);
	}

	Ok(())
}
