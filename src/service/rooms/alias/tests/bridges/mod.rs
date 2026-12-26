use std::{ops::Range, time::Duration};

use ruma::{RoomAliasId, api::error::ErrorKind, room_alias_id};
use tokio::time::pause;
use tuwunel_core::{Error, Result, config::Figment};

use self::stand_in::{Reply, claim, lookup};
use crate::test_utils::loaded_fixture;

mod servers;
mod stand_in;

const AT_ONCE: Reply = Reply::Map(Duration::ZERO);

/// Expected duration in seconds of a lookup that uses its whole time limit.
///
/// The default `appservice_client.timeout` is 35.
const LIMIT: Range<u64> = 35..37;

/// A bridge that gives no answer is asked three times.
///
/// An answer on the third attempt still resolves the alias. A bridge that is
/// stopped takes the client a few seconds, not the whole limit.
#[tokio::test]
async fn a_bridge_is_asked_until_it_answers() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	pause();

	let recovered =
		lookup(services, "recovered", &[&[Reply::Close, Reply::Close, AT_ONCE]]).await?;

	recovered.resolved(&[3], 3..5);

	let closing = lookup(services, "closing", &[&[Reply::Close]]).await?;

	closing.unreachable(&[3], 3..5);

	let stopped = lookup(services, "stopped", &[&[]]).await?;

	stopped.unreachable(&[0], 3..5);

	Ok(())
}

/// A silent bridge holds a lookup no longer than `appservice_client.timeout`.
///
/// It is asked three times within it, and the client reads that the bridge did
/// not answer, not that the alias is unknown.
#[tokio::test]
async fn a_silent_bridge_ends_at_the_limit() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	pause();

	let silent = lookup(&fixture.services, "silent", &[&[Reply::Silence]]).await?;

	silent.unreachable(&[3], LIMIT);

	Ok(())
}

/// Before a timeout, any HTTP response ends the retries.
///
/// A `200` ends the lookup too, though the bridge mapped no room.
#[tokio::test]
async fn an_error_answer_is_final() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	pause();

	for (name, status) in [("unknown", 404), ("failed", 500), ("empty", 200)] {
		lookup(services, name, &[&[Reply::Status(status)]])
			.await?
			.absent(&[1], 0..1);
	}

	Ok(())
}

/// A bridge has the whole limit to make a room, however often it is asked.
///
/// It may refuse a second query while it is at work on the first, and stop that
/// work when we hang up. A room it made without an answer is found as well.
#[tokio::test]
async fn a_room_made_late_is_found() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let refused = Reply::Status(500);

	pause();

	let unanswered = lookup(services, "unanswered", &[&[Reply::MapSilently, refused]]).await?;

	unanswered.resolved(&[1], 11..14);

	for (name, delay, seconds) in [("slow", 15, 15..17), ("slowest", 30, 30..32)] {
		let delayed = Reply::Map(Duration::from_secs(delay));

		lookup(services, name, &[&[delayed, refused]])
			.await?
			.resolved(&[2], seconds);
	}

	let undecided = lookup(services, "undecided", &[&[Reply::Silence, refused]]).await?;

	undecided.unreachable(&[2], LIMIT);

	Ok(())
}

/// A bridge that gives its claim up is not asked again.
///
/// Its registration may be gone, or stay under the same ID with other aliases.
/// Nobody claims the alias then, so it is unknown.
#[tokio::test]
async fn a_bridge_without_a_claim_is_asked_no_more() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	pause();

	for (name, reply) in [("withdrawn", Reply::Withdraw), ("reclaimed", Reply::Reclaim)] {
		lookup(&fixture.services, name, &[&[reply]])
			.await?
			.absent(&[1], 1..3);
	}

	Ok(())
}

/// A stopped bridge hides no other bridge's room, nor passes for a refusal.
///
/// It may have a room for the alias, so the answer of the other one does not make
/// the alias unknown, whichever is asked first.
#[tokio::test]
async fn a_stopped_bridge_leaves_the_others_to_answer() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let unknown: &[Reply] = &[Reply::Status(404)];
	let stopped: &[Reply] = &[];

	pause();

	let refused = lookup(services, "refused", &[stopped, unknown]).await?;

	refused.unreachable(&[0, 1], 3..5);

	let reversed = lookup(services, "reversed", &[unknown, stopped]).await?;

	reversed.unreachable(&[1, 0], 3..5);

	let mapped = lookup(services, "mapped", &[stopped, &[AT_ONCE]]).await?;

	mapped.resolved(&[0, 1], 3..5);

	Ok(())
}

/// A bridge whose own claim is shared is kept out of another's exclusive one.
///
/// Two exclusive claims both stand, since nothing says which of them wins.
#[tokio::test]
async fn an_exclusive_alias_keeps_other_bridges_out() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let owned = room_alias_id!("#owned:localhost");
	let contested = room_alias_id!("#contested:localhost");
	let open = room_alias_id!("#open:localhost");

	let (exclusive, shared) = (true, false);

	claim(services, "owner", exclusive, "#(owned|contested):localhost").await?;
	claim(services, "rival", exclusive, "#contested:localhost").await?;
	claim(services, "guest", shared, "#.*:localhost").await?;

	let check = async |id: &str, alias: &RoomAliasId| {
		let info = services
			.appservice
			.get_registration_info(id)
			.await
			.expect("the bridge is registered");

		services
			.alias
			.appservice_checks(alias, Some(&info))
			.await
	};

	let anyone = services
		.alias
		.appservice_checks(owned, None)
		.await;

	let refused = [
		check("guest", owned).await,
		check("guest", contested).await,
		check("rival", owned).await,
		anyone,
	];

	for refusal in refused {
		assert!(matches!(refusal, Err(Error::Request(ErrorKind::Exclusive, ..))), "{refusal:?}");
	}

	check("owner", owned).await?;
	check("owner", contested).await?;
	check("rival", contested).await?;
	check("guest", open).await
}
