//! Tests who may see a room, by its join rule, its members and its visibility.
//!
//! The caller supplies the join rule and the visibility, from the summary. This
//! server looks up the membership.

use futures::future::join;
use ruma::{
	ServerName, events::room::member::MembershipState, room::RestrictedSummary, room_id,
	server_name, user_id,
};
use tuwunel_core::{Result, config::Figment, implement};

use super::{
	super::{Accessibility, Service, cache::Provenance},
	Identifier, JoinRuleSummary, fixture, parent_summary, seed_local_summary, transition,
};

const CHILD: &str = "!child:localhost";

/// A room is shown to a user who can join it or knock, or who is invited.
///
/// A restricted room admits a member of a room its rule names; a rule that names
/// none admits nobody.
#[tokio::test]
async fn join_rule_and_membership_open_a_room() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!child:localhost");
	let allowed_room = room_id!("!allowed:localhost");
	let user = user_id!("@member:localhost");
	let sender = Identifier::UserId(user);
	let world_readable = false;
	let shown = async |join_rule| {
		services
			.spaces
			.is_accessible_child(room, &join_rule, world_readable, &sender)
			.await
	};

	let nobody = RestrictedSummary { allowed_room_ids: Vec::new() };
	let members = RestrictedSummary {
		allowed_room_ids: vec![allowed_room.to_owned()],
	};

	assert!(shown(JoinRuleSummary::Public).await);
	assert!(shown(JoinRuleSummary::Knock).await);
	assert!(shown(JoinRuleSummary::KnockRestricted(members.clone())).await);
	assert!(!shown(JoinRuleSummary::Invite).await);
	assert!(!shown(JoinRuleSummary::Restricted(nobody)).await);
	assert!(!shown(JoinRuleSummary::Restricted(members.clone())).await);

	transition(services, room, user, MembershipState::Invite).await?;

	assert!(shown(JoinRuleSummary::Invite).await);

	transition(services, room, user, MembershipState::Leave).await?;
	transition(services, allowed_room, user, MembershipState::Join).await?;

	assert!(shown(JoinRuleSummary::Restricted(members)).await);

	Ok(())
}

#[tokio::test]
async fn a_server_acl_closes_a_fresh_and_a_cached_summary() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!acl:localhost");
	let user = user_id!("@member:localhost");
	let server = server_name!("blocked.example");
	let sender = Identifier::ServerName(server);
	let world_readable = true;
	let summary = parent_summary(room.as_str());

	seed_local_summary(services, room, user).await?;
	transition(services, room, user, MembershipState::Join).await?;

	assert!(
		!services
			.spaces
			.is_accessible_child(room, &JoinRuleSummary::Public, world_readable, &sender)
			.await
	);

	services
		.spaces
		.cache_put(room, Some(&summary), Provenance::Local);

	let cached = services
		.spaces
		.get_summary_and_children_local(room, &sender)
		.await?;

	assert!(matches!(cached, Accessibility::Inaccessible));

	Ok(())
}

/// World-readable history opens a room to everyone, whatever its join rule.
///
/// Without it, a room that admits nobody is hidden from a stranger and from a
/// server without a user in it.
#[tokio::test]
async fn a_world_readable_room_is_shown_to_everyone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let spaces = &fixture.services.spaces;
	let peer = server_name!("peer.example");
	let unmet = RestrictedSummary {
		allowed_room_ids: vec![room_id!("!allowed:localhost").to_owned()],
	};

	for join_rule in [JoinRuleSummary::Invite, JoinRuleSummary::Restricted(unmet)] {
		let hidden = spaces.shown(&join_rule, false, peer).await?;
		let readable = spaces.shown(&join_rule, true, peer).await?;

		assert_eq!(hidden, (false, false), "{join_rule:?}");
		assert_eq!(readable, (true, true), "{join_rule:?}, world readable");
	}

	Ok(())
}

/// Whether a room is shown to a user in no room at all, and to `server`.
///
/// The first value is for the user and the second for the server.
#[implement(Service)]
async fn shown(
	&self,
	join_rule: &JoinRuleSummary,
	world_readable: bool,
	server: &ServerName,
) -> Result<(bool, bool)> {
	let room = CHILD.try_into()?;
	let stranger = Identifier::UserId(user_id!("@stranger:localhost"));
	let server = Identifier::ServerName(server);
	let shown = join(
		self.is_accessible_child(room, join_rule, world_readable, &stranger),
		self.is_accessible_child(room, join_rule, world_readable, &server),
	)
	.await;

	Ok(shown)
}

/// A server sees an invite-only room while one of its users is in it or
/// invited.
///
/// It does not see one its user left, or one the user is banned from. A server
/// without such a user never does.
#[tokio::test]
async fn a_room_is_shown_to_the_servers_of_its_users() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let peer = server_name!("peer.example");
	let other = server_name!("other.example");
	let user = user_id!("@member:peer.example");
	let invite = JoinRuleSummary::Invite;

	for (membership, expected) in [
		(MembershipState::Leave, false),
		(MembershipState::Invite, true),
		(MembershipState::Join, true),
		(MembershipState::Ban, false),
	] {
		transition(services, CHILD.try_into()?, user, membership.clone()).await?;

		let to_peer = services
			.spaces
			.shown(&invite, false, peer)
			.await?;

		let to_other = services
			.spaces
			.shown(&invite, false, other)
			.await?;

		assert_eq!(to_peer, (false, expected), "{membership}");
		assert_eq!(to_other, (false, false), "{membership}, another server");
	}

	Ok(())
}
