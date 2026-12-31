use ruma::{
	events::room::member::MembershipState, owned_server_name, room_alias_id, room_id, user_id,
};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};

use crate::test_utils::{fixture, set_membership};

/// The servers of an alias lead with this one while it is in the room, and with
/// the alias's own once it is not.
///
/// The lookup names a server the room's members share, which must still be
/// listed once.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn the_servers_of_an_alias_lead_with_ours_or_its_own() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!servers:localhost");
	let alias = room_alias_id!("#room:named.example");
	let ours = user_id!("@ours:localhost");
	let found = vec![owned_server_name!("named.example"), owned_server_name!("found.example")];

	for member in [ours, user_id!("@one:one.example"), user_id!("@two:named.example")] {
		set_membership(services, room_id, member, MembershipState::Join).await?;
	}

	for (membership, first, expected) in [
		(MembershipState::Join, "localhost", 4),
		(MembershipState::Leave, "named.example", 3),
	] {
		set_membership(services, room_id, ours, membership).await?;

		let servers = services
			.alias
			.available_servers(room_id, alias, found.clone())
			.await;

		assert_eq!(servers[0], first);
		assert_eq!(servers.iter().unique().count(), expected, "{servers:?}");
		assert_eq!(servers.len(), expected, "each server is named once");
	}

	Ok(())
}
