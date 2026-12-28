//! The admin command that makes a room alias keeps to the length limit.
//!
//! An alias of 255 bytes is made and a longer one refused, unless the longer
//! one is there already.

#![cfg(test)]

use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{ID_MAX_BYTES, OwnedRoomAliasId, RoomAliasId},
};
use tuwunel_service::Services;

use self::{
	admin::{accepted, refused},
	client::{Client, register},
	fixture::boot,
};

mod admin;
mod client;
mod fixture;

const TOKEN: &str = "admin-alias-length-owner-client-access-token";

#[test]
fn an_admin_makes_no_alias_over_the_limit() -> Result {
	boot("admin_alias_length", ["admin.room.create=true"], exercise)
}

/// The limit counts bytes, sigil and server name included.
///
/// An older version could make a longer alias, and listing it again stays
/// possible.
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "owner", TOKEN).await?;

	let owner = Client { services, base, token: TOKEN };
	let room = owner.create_room(&json!({})).await?;
	let server_name = services.globals.server_name();
	let affixes = format!("#:{server_name}").len();
	let longest = "x".repeat(ID_MAX_BYTES.saturating_sub(affixes));
	let over = longest.replacen('x', "\u{e9}", 1);
	let alias = |name: &str| -> Result<OwnedRoomAliasId> {
		Ok(RoomAliasId::parse(format!("#{name}:{server_name}"))?)
	};

	let set = |force: &str, name: &str| format!("rooms alias set {force} {room} {name}");
	let over_alias = alias(&over)?;

	for force in ["", "--force"] {
		refused(services, &set(force, &over), "longer than 255 bytes").await?;
	}

	let resolved = services
		.alias
		.resolve_local_alias(&over_alias)
		.await;

	assert!(resolved.is_err(), "the refused alias resolves");

	accepted(services, &set("", &longest)).await?;
	services
		.alias
		.resolve_local_alias(&alias(&longest)?)
		.await?;

	services
		.alias
		.set_alias(&over_alias, &room)
		.await?;

	accepted(services, &set("--force", &over)).await
}
