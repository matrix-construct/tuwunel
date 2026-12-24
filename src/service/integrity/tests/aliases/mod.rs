//! Local aliases against the listings of the rooms they map to.
//!
//! A listing under any other room does not count, since readers skip it.

use futures::TryStreamExt;
use ruma::{room_alias_id, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Interfix;

use super::walk;
use crate::{migrations::fresh, test_utils::fixture};

/// Removing an alias once emptied its room's listing.
///
/// Each alias left behind is reported, a listing under another room included,
/// until it is set again.
#[tokio::test]
async fn an_unlisted_alias_is_reported_until_set_again() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let directory = &services.alias;
	let listing = &services.db["aliasid_alias"];
	let room = room_id!("!room:localhost");
	let first = room_alias_id!("#first:localhost");
	let second = room_alias_id!("#second:localhost");
	let removed = room_alias_id!("#removed:localhost");

	fresh(services).await?;
	for alias in [first, second, removed] {
		directory.set_alias(alias, room).await?;
	}

	assert_eq!(walk(services, "alias-listing").await?.findings(), 0);

	directory.remove_alias(removed).await?;

	let listed: Vec<_> = listing
		.keys_prefix_raw(&(room, Interfix))
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	for key in listed {
		listing.remove(&key);
	}

	listing.put_raw((room_id!("!other:localhost"), 1_u64), first);

	let summary = walk(services, "alias-listing").await?;

	assert_eq!(summary.counts.get("unlisted-alias"), Some(&2));
	assert_eq!(summary.findings(), 2);
	let is_named = summary
		.samples
		.iter()
		.any(|sample| sample.contains(second.as_str()) && sample.contains(room.as_str()));

	assert!(is_named, "{:?}", summary.samples);

	services.db["alias_roomid"].insert("unread", "not a room");

	let summary = walk(services, "alias-listing").await?;

	assert_eq!(summary.counts.get("unlisted-alias"), Some(&2));
	assert_eq!(summary.counts.get("unparsable-mapping"), Some(&1));

	for alias in [first, second, room_alias_id!("#unread:localhost")] {
		directory.set_alias(alias, room).await?;
	}

	assert_eq!(walk(services, "alias-listing").await?.findings(), 0);

	Ok(())
}
