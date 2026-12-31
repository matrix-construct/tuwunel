mod bridges;
mod servers;

use std::{
	io::ErrorKind as IoErrorKind,
	mem::discriminant,
	pin::{Pin, pin},
	sync::Arc,
	time::{Duration, SystemTime},
};

use futures::{StreamExt, TryStreamExt, future::try_join, poll};
use http::{Response, StatusCode};
use ruma::{
	OwnedEventId, OwnedRoomAliasId, RoomAliasId, RoomId, UserId,
	api::{
		EndpointError,
		appservice::{Namespaces, Registration},
		error::{Error as RumaError, ErrorKind},
	},
	events::{StateEventType, room::member::MembershipState},
	owned_server_name, room_alias_id, room_id, server_name, user_id,
};
use serde_json::{Value as JsonValue, json};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
	time::{Instant, pause, timeout},
};
use tuwunel_core::{
	Error, Result,
	config::Figment,
	err,
	smallvec::SmallVec,
	utils::{IterStream, random_string, result::NotFound, stream::WidebandExt},
};
use tuwunel_database::Interfix;

use super::{QUERY_LIMIT, Service, gateway_error, with_named};
use crate::{
	Services,
	resolver::{cache::CachedDest, fed::FedDest},
	test_utils::{
		Warnings, appservice_registration, as_token_accepted, asked, fixture, loaded_fixture,
		membership_update, namespace, pdu_json, save_room_state, store_outlier, with_state_key,
	},
};

type Aliases = SmallVec<[OwnedRoomAliasId; 2]>;

const FORBIDDEN_BODY: &str = r#"{"errcode": "M_FORBIDDEN", "error": "Not allowed."}"#;
const UNKNOWN_BODY: &str = r#"{"errcode": "M_UNKNOWN", "error": "Internal error."}"#;
const INCOMPATIBLE_BODY: &str = r#"{"errcode": "M_INCOMPATIBLE_ROOM_VERSION", "error": "Unsupported version", "room_version": "11"}"#;

const ALIAS_RESPONSE: &[u8] =
	b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
const RELOAD_TIMEOUT: Duration = Duration::from_secs(5);

/// A moderator removes the room's aliases only while joined.
///
/// Their power entry outlasts their membership, a moderator who never joined is
/// refused as well, and the alias owner removes the alias without ever joining.
#[tokio::test]
async fn room_authority_requires_membership_but_alias_ownership_does_not() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alias = room_alias_id!("#local:localhost");
	let owner = user_id!("@owner:localhost");
	let creator = user_id!("@creator:localhost");
	let moderator = user_id!("@moderator:localhost");
	let absent = user_id!("@absent:localhost");
	let power_levels = json!({
		"users": { creator.as_str(): 100, moderator.as_str(): 50, absent.as_str(): 50 },
		"events": { "m.room.canonical_alias": 50 },
	});

	let events = [
		(StateEventType::RoomCreate, json!({ "room_version": "11" })),
		(StateEventType::RoomPowerLevels, power_levels),
	];

	seed_aliased(services, room, creator, events, alias, owner).await?;

	let can_remove = async |user: &UserId| {
		services
			.alias
			.user_can_remove_alias(alias, user)
			.await
	};

	transition(services, room, moderator, MembershipState::Join).await?;
	assert!(can_remove(moderator).await?, "a joined moderator could not remove the alias");

	transition(services, room, moderator, MembershipState::Leave).await?;
	assert!(!can_remove(moderator).await?, "a moderator who left removed the alias");

	let power_levels = services
		.state_accessor
		.get_power_levels(room)
		.await?;

	assert!(
		power_levels.user_can_send_state(moderator, StateEventType::RoomCanonicalAlias),
		"the moderator who left lost their power entry",
	);

	assert!(!can_remove(absent).await?, "a moderator who never joined removed the alias");
	assert!(can_remove(owner).await?, "the alias owner could not remove the alias");

	Ok(())
}

/// A joined member removes an alias only at the room's canonical alias level.
///
/// The room raises that level to 75, so a joined moderator at 50, enough for the
/// default level, is refused. A stranger who never joined is refused as well.
#[tokio::test]
async fn joined_members_need_the_canonical_alias_level() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alias = room_alias_id!("#local:localhost");
	let owner = user_id!("@owner:localhost");
	let creator = user_id!("@creator:localhost");
	let member = user_id!("@member:localhost");
	let moderator = user_id!("@moderator:localhost");
	let senior = user_id!("@senior:localhost");
	let stranger = user_id!("@stranger:localhost");
	let power_levels = json!({
		"users": { creator.as_str(): 100, moderator.as_str(): 50, senior.as_str(): 75 },
		"events": { "m.room.canonical_alias": 75 },
	});

	let events = [
		(StateEventType::RoomCreate, json!({ "room_version": "11" })),
		(StateEventType::RoomPowerLevels, power_levels),
	];

	seed_aliased(services, room, creator, events, alias, owner).await?;

	for user in [member, moderator, senior] {
		transition(services, room, user, MembershipState::Join).await?;
	}

	let can_remove = async |user: &UserId| {
		services
			.alias
			.user_can_remove_alias(alias, user)
			.await
	};

	assert!(!can_remove(member).await?, "a joined member with no power removed the alias");
	assert!(
		!can_remove(moderator).await?,
		"a joined member below the level removed the alias"
	);
	assert!(
		can_remove(senior).await?,
		"a joined member at the level could not remove the alias"
	);
	assert!(!can_remove(stranger).await?, "a stranger removed the alias");

	Ok(())
}

/// The alias owner removes the alias whatever their membership.
///
/// Ownership does not rest on membership, so neither a leave nor a ban takes
/// the owner's removal away.
#[tokio::test]
async fn alias_owner_removes_after_leaving_and_after_a_ban() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alias = room_alias_id!("#local:localhost");
	let owner = user_id!("@owner:localhost");
	let creator = user_id!("@creator:localhost");

	let events = [(StateEventType::RoomCreate, json!({ "room_version": "11" }))];

	seed_aliased(services, room, creator, events, alias, owner).await?;

	for membership in [MembershipState::Join, MembershipState::Leave, MembershipState::Ban] {
		transition(services, room, owner, membership.clone()).await?;

		let allowed = services
			.alias
			.user_can_remove_alias(alias, owner)
			.await?;

		assert!(allowed, "the owner could not remove the alias after a {membership:?}");
	}

	Ok(())
}

/// A room creator removes the room's aliases only while joined.
///
/// Version 11 grants the create event's sender power by default, and version 12
/// makes every listed creator's power permanent, so its case acts as an
/// additional creator; in both, leaving ends the creator's use of that power.
#[tokio::test]
async fn creator_power_over_aliases_requires_membership() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let owner = user_id!("@owner:localhost");
	let creator = user_id!("@creator:localhost");
	let cocreator = user_id!("@cocreator:localhost");
	let v12 = json!({ "room_version": "12", "additional_creators": [cocreator] });
	let rooms = [("11", creator, json!({ "room_version": "11" })), ("12", cocreator, v12)];

	for (version, actor, create) in rooms {
		let room = RoomId::parse(format!("!v{version}:localhost"))?;
		let alias = RoomAliasId::parse(format!("#v{version}:localhost"))?;
		let events = [(StateEventType::RoomCreate, create)];

		seed_aliased(services, &room, creator, events, &alias, owner).await?;

		let can_remove = async || {
			services
				.alias
				.user_can_remove_alias(&alias, actor)
				.await
		};

		transition(services, &room, actor, MembershipState::Join).await?;
		assert!(can_remove().await?, "a joined v{version} creator could not remove the alias");

		transition(services, &room, actor, MembershipState::Leave).await?;
		assert!(!can_remove().await?, "a v{version} creator who left removed the alias");
	}

	Ok(())
}

#[tokio::test]
async fn selective_deletion_preserves_other_aliases() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let other = room_id!("!other:localhost");
	let removed = room_alias_id!("#removed:localhost");
	let survivor = room_alias_id!("#survivor:localhost");
	let unrelated = room_alias_id!("#unrelated:localhost");
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");

	service.set_alias_by(removed, room, alice).await?;
	service.set_alias_by(survivor, room, bob).await?;
	service
		.set_alias_by(unrelated, other, alice)
		.await?;

	listing(service, room, &[removed, survivor]).await;
	listing(service, other, &[unrelated]).await;
	present(service, removed, room, alice).await?;
	present(service, survivor, room, bob).await?;
	present(service, unrelated, other, alice).await?;
	assert_eq!(service.remove_alias(removed).await?, room);
	listing(service, room, &[survivor]).await;
	listing(service, other, &[unrelated]).await;
	absent(service, removed).await?;
	present(service, survivor, room, bob).await?;
	present(service, unrelated, other, alice).await?;

	Ok(())
}

#[tokio::test]
async fn last_alias_and_missing_deletions_preserve_other_rooms() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let other = room_id!("!other:localhost");
	let last = room_alias_id!("#last:localhost");
	let unrelated = room_alias_id!("#unrelated:localhost");
	let never = room_alias_id!("#never:localhost");
	let creator = user_id!("@creator:localhost");

	service.set_alias_by(last, room, creator).await?;
	service
		.set_alias_by(unrelated, other, creator)
		.await?;

	listing(service, room, &[last]).await;
	listing(service, other, &[unrelated]).await;
	present(service, last, room, creator).await?;
	present(service, unrelated, other, creator).await?;
	assert_eq!(service.remove_alias(last).await?, room);
	listing(service, room, &[]).await;
	absent(service, last).await?;

	for missing in [last, never] {
		let error = service
			.remove_alias(missing)
			.await
			.expect_err("missing alias must reject deletion");

		assert_eq!(error.kind(), ErrorKind::NotFound);
		listing(service, room, &[]).await;
		listing(service, other, &[unrelated]).await;
		absent(service, missing).await?;
		present(service, unrelated, other, creator).await?;
	}

	Ok(())
}

#[tokio::test]
async fn deleted_alias_can_be_recreated_in_another_room() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let other = room_id!("!other:localhost");
	let moved = room_alias_id!("#moved:localhost");
	let unrelated = room_alias_id!("#unrelated:localhost");
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");

	service.set_alias_by(moved, room, alice).await?;
	service
		.set_alias_by(unrelated, other, alice)
		.await?;

	listing(service, room, &[moved]).await;
	listing(service, other, &[unrelated]).await;
	present(service, moved, room, alice).await?;
	present(service, unrelated, other, alice).await?;
	assert_eq!(service.remove_alias(moved).await?, room);
	listing(service, room, &[]).await;
	absent(service, moved).await?;
	service.set_alias_by(moved, other, bob).await?;
	listing(service, room, &[]).await;
	listing(service, other, &[moved, unrelated]).await;
	present(service, moved, other, bob).await?;
	present(service, unrelated, other, alice).await?;
	assert_eq!(service.remove_alias(moved).await?, other);
	listing(service, room, &[]).await;
	listing(service, other, &[unrelated]).await;
	absent(service, moved).await?;
	present(service, unrelated, other, alice).await?;

	Ok(())
}

#[tokio::test]
async fn deletion_removes_every_matching_legacy_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let duplicated = room_alias_id!("#duplicated:localhost");
	let survivor = room_alias_id!("#survivor:localhost");
	let creator = user_id!("@creator:localhost");

	service
		.set_alias_by(duplicated, room, creator)
		.await?;

	plant(service, duplicated, room);
	service
		.set_alias_by(survivor, room, creator)
		.await?;

	listing(service, room, &[duplicated, duplicated, survivor]).await;
	present(service, duplicated, room, creator).await?;
	present(service, survivor, room, creator).await?;
	assert_eq!(service.remove_alias(duplicated).await?, room);
	listing(service, room, &[survivor]).await;
	absent(service, duplicated).await?;
	present(service, survivor, room, creator).await?;

	Ok(())
}

/// Moving an alias removes it from its old room's listing.
///
/// Setting it again on its own room lists it there once, and so does setting it
/// on a room where an older version left a row for it.
#[tokio::test]
async fn an_overwritten_alias_leaves_its_old_room() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let (moved, room, other, alice) = moving();
	let returning = room_alias_id!("#returning:localhost");
	let bob = user_id!("@bob:localhost");

	service.set_alias_by(moved, room, alice).await?;
	service.set_alias_by(moved, other, bob).await?;
	present(service, moved, other, bob).await?;
	listing(service, room, &[]).await;
	listing(service, other, &[moved]).await;
	assert_eq!(rows(service, room).await, 0, "the old room keeps a row");

	service.set_alias_by(moved, other, bob).await?;
	assert_eq!(rows(service, other).await, 1, "setting it again added a row");

	plant(service, returning, room);
	service
		.set_alias_by(returning, room, alice)
		.await?;

	listing(service, room, &[returning]).await;

	Ok(())
}

/// An alias moved on another user's behalf keeps its creator, who alone may
/// still delete it when neither has joined the room.
///
/// The move changes the listings as setting the alias does, and an alias stored
/// without a creator stays without one.
#[tokio::test]
async fn a_moved_alias_keeps_its_creator() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let (moved, room, other, alice) = moving();
	let unowned = room_alias_id!("#unowned:localhost");
	let bob = user_id!("@bob:localhost");

	service.set_alias_by(moved, room, alice).await?;
	service.move_alias_by(moved, other, bob).await?;

	present(service, moved, other, alice).await?;
	listing(service, room, &[]).await;
	listing(service, other, &[moved]).await;
	assert_eq!(rows(service, room).await, 0, "the old room keeps a row");
	assert_eq!(rows(service, other).await, 1, "the new room lists it once");

	let creator_can = service
		.user_can_remove_alias(moved, alice)
		.await?;

	let mover_can = service.user_can_remove_alias(moved, bob).await?;

	assert!(creator_can, "the creator lost the alias");
	assert!(!mover_can, "whoever moved it gained the alias");

	service.set_alias_by(unowned, room, alice).await?;
	service.db.alias_userid.remove(unowned.alias());
	service.move_alias_by(unowned, other, bob).await?;

	let creator = service
		.who_created_alias(unowned)
		.await
		.optional()?;

	assert_eq!(service.resolve_local_alias(unowned).await?, other);
	assert_eq!(creator, None, "the move gave it a creator");

	Ok(())
}

/// Only the server user moves the admin room's alias.
///
/// A refused move leaves both the room it maps to and its creator as they were.
#[tokio::test]
async fn only_the_server_user_moves_the_admin_alias() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let service = &services.alias;
	let admins = &services.admin.admin_alias;
	let server_user = &services.globals.server_user;
	let (_, room, other, alice) = moving();

	service.set_alias(admins, room).await?;

	let error = service
		.move_alias_by(admins, other, alice)
		.await
		.expect_err("a user must not move the admin room's alias");

	assert_eq!(error.kind(), ErrorKind::Forbidden);
	present(service, admins, room, server_user).await?;

	service
		.move_alias_by(admins, other, server_user)
		.await?;

	present(service, admins, other, server_user).await
}

/// A row left under a room its alias moved from lists nothing there.
///
/// So shutting that room down leaves the alias on the room it maps to.
#[tokio::test]
async fn a_stale_row_is_never_listed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let service = &services.alias;
	let (moved, room, other, alice) = moving();

	service.set_alias_by(moved, other, alice).await?;
	plant(service, moved, room);
	listing(service, room, &[]).await;

	let state_lock = services.state.mutex.lock(room).await;
	let shutdown = services
		.delete
		.shutdown_room(room, &state_lock)
		.await;

	assert!(shutdown.local_aliases.is_empty(), "the shutdown reports the moved alias");
	present(service, moved, other, alice).await?;
	listing(service, other, &[moved]).await;

	Ok(())
}

/// Setting an alias replaces a mapping no read decodes.
///
/// No removal finds such a mapping, so this is its only repair.
#[tokio::test]
async fn an_unreadable_mapping_can_be_replaced() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let alias = room_alias_id!("#broken:localhost");
	let alice = user_id!("@alice:localhost");

	service
		.db
		.alias_roomid
		.insert(alias.alias(), b"\xFF\xFE");

	service
		.remove_alias(alias)
		.await
		.expect_err("the mapping does not decode");

	service.set_alias_by(alias, room, alice).await?;
	present(service, alias, room, alice).await?;
	listing(service, room, &[alias]).await;

	Ok(())
}

/// A creation never replaces an alias that already maps a room.
///
/// The refused creation writes nothing, neither its creator nor a listing
/// under its room, and a free alias is still created.
#[tokio::test]
async fn a_taken_alias_is_never_replaced() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let other = room_id!("!other:localhost");
	let taken = room_alias_id!("#taken:localhost");
	let free = room_alias_id!("#free:localhost");
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");
	let create = async |alias: &RoomAliasId, room: &RoomId| {
		service.create_alias_by(alias, room, alice).await
	};

	service.set_alias_by(taken, room, bob).await?;
	assert!(!create(taken, other).await?, "a taken alias was replaced");
	present(service, taken, room, bob).await?;
	listing(service, room, &[taken]).await;
	listing(service, other, &[]).await;
	assert!(create(free, other).await?, "a free alias was refused");
	present(service, free, other, alice).await?;
	listing(service, other, &[free]).await;

	Ok(())
}

/// A creation waits out a reservation of its alias, then reads what its
/// holder wrote.
///
/// So the read that finds an alias free is made under the reservation,
/// however the read itself is scheduled.
#[tokio::test]
async fn a_creation_waits_for_the_reservation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let service = &fixture.services.alias;
	let room = room_id!("!room:localhost");
	let other = room_id!("!other:localhost");
	let alias = room_alias_id!("#contested:localhost");
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");
	let reservation = service
		.reserve_alias(alias)
		.await?
		.ok_or_else(|| err!("the free alias was not reserved"))?;

	let creation = pin!(service.create_alias_by(alias, other, alice));
	let creation = pending(creation).await;

	service.set_alias_by(alias, room, bob).await?;
	drop(reservation);
	assert!(service.reservations.contains(&alias.to_owned()), "the creation is not queued");
	assert!(!creation.await?, "the creation replaced the reserved alias");
	assert!(service.reservations.is_empty(), "a reservation outlived its holder");
	present(service, alias, room, bob).await?;
	listing(service, other, &[]).await;

	Ok(())
}

/// A reload completes while an appservice is still being asked for an alias.
///
/// An appservice provisions the alias through this server before it answers, so
/// a reload queued behind the query would hold up the calls it waits for.
#[tokio::test]
async fn a_reload_never_waits_on_an_alias_query() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alias = room_alias_id!("#bridged:localhost");
	let namespaces = Namespaces {
		aliases: namespace("#bridged:localhost"),
		..Namespaces::new()
	};

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);
	let registration = appservice_registration("bridge", namespaces);
	let token = registration.as_token.clone();

	services
		.appservice
		.register_appservice(Registration { url: Some(url), ..registration })
		.await?;

	let bridge = async {
		let (mut stream, _) = listener.accept().await?;
		let mut query = [0_u8; 4096]; // read out-param

		assert_ne!(stream.read(&mut query).await?, 0, "the query is empty");

		timeout(RELOAD_TIMEOUT, services.appservice.reload())
			.await
			.map_err(|_| err!("the reload waits on the query"))??;

		assert!(as_token_accepted(services, &token).await);

		services
			.alias
			.set_alias_by(alias, room, user_id!("@bridge_bot:localhost"))
			.await?;

		stream.write_all(ALIAS_RESPONSE).await?;

		Ok(stream)
	};

	let ((resolved, _), _) = try_join(services.alias.resolve_alias(alias), bridge).await?;

	assert_eq!(resolved, room);

	Ok(())
}

#[test]
fn gateway_error_keeps_answers_and_refusals() {
	let refused = err!(Request(Forbidden("Federation is disabled.")));
	let shutdown = Error::Io(IoErrorKind::Interrupted.into());

	let remote_refusal = remote_answer(StatusCode::FORBIDDEN, FORBIDDEN_BODY);
	let remote_failure = remote_answer(StatusCode::INTERNAL_SERVER_ERROR, UNKNOWN_BODY);
	let proxy_not_found = remote_answer(StatusCode::NOT_FOUND, "<html>Not Found</html>");

	passes_through(refused, StatusCode::FORBIDDEN);
	passes_through(shutdown, StatusCode::SERVICE_UNAVAILABLE);
	passes_through(remote_refusal, StatusCode::FORBIDDEN);
	passes_through(remote_failure, StatusCode::INTERNAL_SERVER_ERROR);
	passes_through(proxy_not_found, StatusCode::NOT_FOUND);
}

/// A remote's 404 with a JSON body answers as our own not found.
///
/// The remote's errcode and text are dropped when the errcode is missing, is
/// `M_NOT_FOUND`, or is one we do not relay.
#[test]
fn gateway_error_answers_a_remote_404_as_not_found() {
	let bodies = [
		r#"{"errcode": "M_NOT_FOUND", "error": "Room alias not found."}"#,
		UNKNOWN_BODY,
		r#"{"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}"#,
		r#"{"error": "No such alias"}"#,
	];

	for body in bodies {
		let error = gateway_error(
			server_name!("remote.example"),
			remote_answer(StatusCode::NOT_FOUND, body),
		);

		assert!(matches!(error, Error::Request(ErrorKind::NotFound, ..)), "{error:?}");
		assert_eq!(error.status_code(), StatusCode::NOT_FOUND, "{error:?}");
		assert_eq!(error.client_body().message, "M_NOT_FOUND: Room with alias not found.");
	}
}

/// A remote's 404 under an errcode we relay keeps that errcode.
///
/// Such a 404 is a refusal or a room-version error, not the alias's absence,
/// so it passes through as before instead of reading as not found.
#[test]
fn gateway_error_keeps_a_relayed_404() {
	let refused = remote_answer(StatusCode::NOT_FOUND, FORBIDDEN_BODY);
	let incompatible = remote_answer(StatusCode::NOT_FOUND, INCOMPATIBLE_BODY);
	let refused = gateway_error(server_name!("remote.example"), refused);
	let incompatible = gateway_error(server_name!("remote.example"), incompatible);

	assert!(matches!(refused.client_body().kind, ErrorKind::Forbidden), "{refused:?}");
	assert!(
		matches!(incompatible.client_body().kind, ErrorKind::IncompatibleRoomVersion(_)),
		"{incompatible:?}"
	);

	for error in [refused, incompatible] {
		assert!(matches!(error, Error::Federation(..)), "{error:?}");
		assert_eq!(error.status_code(), StatusCode::NOT_FOUND, "{error:?}");
	}
}

#[test]
fn gateway_error_reports_a_resolver_failure() { reports_a_gateway(err!("DNS error")); }

#[test]
fn gateway_error_reports_an_unusable_answer() {
	reports_a_gateway(err!(BadServerResponse(
		"Server returned bad 200 response: missing field `room_id`"
	)));

	reports_a_gateway(err!(ResponseTooLarge("Response body exceeds the 1 byte limit")));
}

/// A server the IP range denylist covers is refused as forbidden.
///
/// Both a denied name and a name whose cached route is denied are refused
/// before any request is sent.
#[tokio::test]
async fn denied_alias_server_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let logical = server_name!("logical.example");
	let address = "10.0.0.1:8448"
		.parse()
		.expect("test socket parses");

	let route = CachedDest {
		dest: FedDest::Literal(address),
		host: logical.as_str().into(),
		expire: CachedDest::default_expire(),
		since: SystemTime::now(),
		srv: false,
	};

	services
		.resolver
		.cache
		.set_destination(logical, &route);

	let denied = [room_alias_id!("#room:10.0.0.1"), room_alias_id!("#room:logical.example")];

	for alias in denied {
		let server = alias.server_name();
		let error = services
			.alias
			.resolve_alias(alias)
			.await
			.expect_err("a denied server is refused");

		let refusal = format!(
			"M_FORBIDDEN: This server's configuration does not permit contacting {server}."
		);

		assert!(matches!(error, Error::Request(ErrorKind::Forbidden, ..)), "{error:?}");
		assert_eq!(error.status_code(), StatusCode::FORBIDDEN, "{error:?}");
		assert_eq!(error.client_body().message, refusal);
	}

	Ok(())
}

/// A query to an alias's server ends at the query limit.
///
/// The server accepts the connection and never answers, and the connect and
/// transport timeouts are far longer, so only that limit ends the query. The
/// clock is paused, so it jumps to the limit once the query is idle. The route
/// is then forgotten, and no failure recorded, as for any client's lookup.
#[tokio::test]
async fn an_alias_query_ends_at_its_limit() -> Result {
	let config = Figment::new()
		.merge(("network.http.ip_range_denylist", Vec::<String>::new()))
		.merge(("network.http.conn_timeout", 60))
		.merge(("federation.transport.timeout", 60));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
	let alias = RoomAliasId::parse(format!("#room:{}", listener.local_addr()?))?;
	let server = alias.server_name();
	let services = &fixture.services;
	let resolver = &services.resolver;

	resolver.get_actual_dest(server).await?;
	assert!(resolver.cache.has_destination(server).await, "the route is cached");

	pause();

	let started = Instant::now();
	let error = services
		.alias
		.resolve_alias(&alias)
		.await
		.expect_err("the server never answers");

	let elapsed = started.elapsed();

	assert!(matches!(error, Error::Request(ErrorKind::ConnectionFailed, ..)), "{error:?}");
	assert_eq!(error.status_code(), StatusCode::BAD_GATEWAY, "{error:?}");
	assert!(elapsed >= QUERY_LIMIT, "the query ended early, after {elapsed:?}");
	assert!(elapsed < QUERY_LIMIT * 2, "the query outlasted its limit: {elapsed:?}");
	assert!(!resolver.cache.has_destination(server).await, "the route outlived the query");
	assert!(!asked(services, server.as_str()).await?, "the query recorded a failure");

	Ok(())
}

/// Saves a room's state from its state events, then maps an alias to it.
///
/// The alias is the owner's; `sender` sends the events.
async fn seed_aliased<Events>(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	events: Events,
	alias: &RoomAliasId,
	owner: &UserId,
) -> Result
where
	Events: IntoIterator<Item = (StateEventType, JsonValue)> + Send,
	Events::IntoIter: Send,
{
	seed_room(services, room, sender, events).await?;

	services
		.alias
		.set_alias_by(alias, room, owner)
		.await
}

/// Saves a room's state from its state events.
///
/// Each event takes an empty state key and `sender` as its sender.
async fn seed_room<Events>(
	services: &Services,
	room: &RoomId,
	sender: &UserId,
	events: Events,
) -> Result
where
	Events: IntoIterator<Item = (StateEventType, JsonValue)> + Send,
	Events::IntoIter: Send,
{
	let state = events
		.stream()
		.wide_then(async |(kind, content)| -> Result<_> {
			let id: OwnedEventId = format!("${}", random_string(16)).try_into()?;
			let event = pdu_json(&id, room, sender, &kind, &content);

			store_outlier(services, &kind, "", &id, with_state_key(event, "")).await
		})
		.try_collect()
		.await?;

	save_room_state(services, room, Arc::new(state))
		.await
		.map(drop)
}

/// Records a membership transition in the membership indexes.
///
/// The transition takes a fresh count, so it is the room's newest.
async fn transition(
	services: &Services,
	room: &RoomId,
	user: &UserId,
	membership: MembershipState,
) -> Result {
	let count = services.globals.next_count();

	services
		.state_cache
		.update_membership(membership_update(room, user, membership, *count))
		.await
}

async fn pending<F: Future>(mut future: Pin<&mut F>) -> Pin<&mut F> {
	assert!(poll!(future.as_mut()).is_pending(), "the future did not wait");

	future
}

/// The alias that moves, the room it leaves, the room it joins and its owner.
fn moving() -> (&'static RoomAliasId, &'static RoomId, &'static RoomId, &'static UserId) {
	(
		room_alias_id!("#moved:localhost"),
		room_id!("!room:localhost"),
		room_id!("!other:localhost"),
		user_id!("@alice:localhost"),
	)
}

/// Inserts a listing row alone.
///
/// Older versions left such a row under each room an alias moved from.
fn plant(service: &Service, alias: &RoomAliasId, room: &RoomId) {
	service
		.db
		.aliasid_alias
		.put_raw((room, 0_u64), alias.as_bytes());
}

#[tracing::instrument(level = "debug", skip_all)]
async fn rows(service: &Service, room: &RoomId) -> usize {
	service
		.db
		.aliasid_alias
		.count_prefix(&(room, Interfix))
		.await
}

async fn listing(service: &Service, room: &RoomId, expected: &[&RoomAliasId]) {
	let aliases = service
		.local_aliases_for_room(room)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	assert_eq!(sorted(aliases).as_slice(), expected);
}

fn sorted(mut aliases: Aliases) -> Aliases {
	aliases.sort_unstable();
	aliases
}

async fn present(
	service: &Service,
	alias: &RoomAliasId,
	room: &RoomId,
	creator: &UserId,
) -> Result {
	assert_eq!(service.resolve_local_alias(alias).await?, room);
	assert_eq!(service.who_created_alias(alias).await?, creator);

	Ok(())
}

async fn absent(service: &Service, alias: &RoomAliasId) -> Result {
	assert_eq!(
		service
			.resolve_local_alias(alias)
			.await
			.optional()?,
		None
	);

	assert_eq!(
		service
			.who_created_alias(alias)
			.await
			.optional()?,
		None
	);

	Ok(())
}

fn passes_through(error: Error, status: StatusCode) {
	let variant = discriminant(&error);
	let error = gateway_error(server_name!("remote.example"), error);

	assert_eq!(discriminant(&error), variant, "{error:?}");
	assert_eq!(error.status_code(), status, "{error:?}");
}

fn remote_answer(status: StatusCode, body: &str) -> Error {
	let origin = owned_server_name!("remote.example");
	let response = Response::builder()
		.status(status)
		.body(body.as_bytes())
		.expect("test response builds");

	Error::Federation(origin, RumaError::from_http_response(response))
}

fn reports_a_gateway(error: Error) {
	let cause = error.to_string();
	let warnings = Warnings::capture();
	let error = gateway_error(server_name!("remote.example"), error);

	assert!(
		warnings.warned("message", "Alias query failed without a usable answer.")
			&& warnings.warned("server", "remote.example")
			&& warnings.warned("error", &cause),
		"the cause is logged with its server"
	);

	assert!(!warnings.warned("_debug", "true"), "a release build keeps the cause");
	assert!(matches!(error, Error::Request(ErrorKind::ConnectionFailed, ..)), "{error:?}");
	assert_eq!(error.status_code(), StatusCode::BAD_GATEWAY, "{error:?}");
	assert_eq!(
		error.client_body().message,
		"M_CONNECTION_FAILED: Failed to fetch alias from remote.example."
	);
}

/// Caller-supplied servers follow alias lookup results, with duplicates removed.
///
/// The lookup of a local alias finds no servers. If this server has left the
/// room, only the caller's can bring it back.
#[tokio::test]
async fn named_servers_follow_the_lookup() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!left:localhost");
	let alias = room_alias_id!("#local:localhost");
	let owner = user_id!("@owner:localhost");
	let [first, second] =
		[server_name!("first.example"), server_name!("second.example")].map(ToOwned::to_owned);

	let events = [(StateEventType::RoomCreate, json!({ "room_version": "11" }))];

	seed_aliased(services, room, owner, events, alias, owner).await?;

	let resolve = async |named: Option<&[_]>| {
		services
			.alias
			.maybe_resolve_with_servers(alias.into(), named)
			.await
	};

	let named = [first.clone(), second.clone(), first.clone()];
	let resolved = resolve(Some(&named)).await?;
	let unnamed = resolve(None).await?;
	let found = [second.clone()];
	let joined: Vec<_> = with_named(found, Some(&named)).collect();

	assert_eq!(resolved, (room.to_owned(), vec![first.clone(), second.clone()]));
	assert_eq!(unnamed, (room.to_owned(), Vec::new()));
	assert_eq!(joined, [second, first]);

	Ok(())
}
