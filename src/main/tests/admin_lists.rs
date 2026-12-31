#![cfg(test)]

use serde_json::json;
use tuwunel::Args;
use tuwunel_core::{Result, debug};
use tuwunel_service::Services;

use self::{
	admin::{accepted, refused},
	client::{Client, PASSWORD, register},
	fixture::{DatabasePath, boot},
	reply::replied,
};

mod admin;
mod client;
mod fixture;
#[path = "admin/reply.rs"]
mod reply;

const OWNER_TOKEN: &str = "admin-lists-room-owner-access-token";
const BANNED_TOKEN: &str = "admin-lists-banned-user-access-token";
const LISTED_TOKEN: &str = "admin-lists-listed-user-access-token";

const NO_BLOCK: &str = "Expected code block in command body";

/// Admin commands that take or compare a list do so in the same way.
///
/// A code block is needed whole, with both fences, and only the lines between
/// them are read. A bulk join counts who joined and who did not, and never
/// joins the server user. Two storage providers are listed and compared by the
/// paths of their objects.
#[test]
fn admin_commands_over_lists() -> Result {
	let stores =
		["first", "second"].map(|name| (name, DatabasePath(Args::test_database_path(name))));

	let options: Vec<_> = stores
		.iter()
		.flat_map(|(name, path)| {
			let local = format!("storage_provider.{name}.local");

			[
				format!("{local}.base_path=\"{}\"", path.0.display()),
				format!("{local}.create_if_missing=true"),
			]
		})
		.collect();

	boot("admin-lists", options.iter().map(String::as_str), exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	code_block(services).await?;
	bulk_join(services, base).await?;
	storage(services).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn code_block(services: &Services) -> Result {
	for body in ["", "\n```", "\n```\n{}", "\n{}\n```"] {
		refused(services, &format!("debug sign-json{body}"), NO_BLOCK).await?;
	}

	let event = "{\n\"type\": \"m.test\",\n\"sender\": \"@a:localhost\"\n}";
	let signed = replied(services, &format!("debug sign-json\n```json\n{event}\n```")).await?;
	let verified = replied(services, &format!("debug verify-json\n```\n{signed}\n```")).await?;

	assert_eq!(verified, "Signature correct");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn bulk_join(services: &Services, base: &str) -> Result {
	let _owner = register(services, "owner", OWNER_TOKEN).await?;
	let listed = register(services, "listed", LISTED_TOKEN).await?;
	let banned = register(services, "banned", BANNED_TOKEN).await?;
	let server_user = &services.globals.server_user;

	let owner = Client { services, base, token: OWNER_TOKEN };
	let room = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	owner
		.post(&format!("rooms/{room}/ban"), &json!({ "user_id": banned }))
		.await?;

	let command = format!("users force-join-list-of-local-users {room}");
	let body = format!("```\nlisted\nbanned\nnobody\n{server_user}\n```");

	refused(services, &command, NO_BLOCK).await?;
	refused(services, &format!("{command}\n{body}"), "--yes-i-want-to-do-this").await?;

	let joined = replied(services, &format!("{command} --yes-i-want-to-do-this\n{body}")).await?;

	assert!(
		joined.ends_with(&format!("1 local users have been joined to {room}. 1 joins failed.")),
		"the unknown name and the server user must be passed over: {joined}"
	);

	let failure = format!("Failed force joining {banned} to {room} during bulk join");

	assert_eq!(joined.contains(&failure), debug::logging(), "{joined}");

	assert!(
		services
			.state_cache
			.is_joined(&listed, &room)
			.await
	);

	// An emergency password is what puts the server user among the local users.
	services
		.users
		.set_password(server_user, Some(PASSWORD))
		.await?;

	let command = format!("users force-join-all-local-users {room}");
	let joined = replied(services, &format!("{command} --yes-i-want-to-do-this")).await?;

	assert!(
		joined.ends_with(&format!("2 local users have been joined to {room}. 1 joins failed.")),
		"{joined}"
	);

	let server_joined = services
		.state_cache
		.is_joined(server_user, &room)
		.await;

	assert!(!server_joined);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn storage(services: &Services) -> Result {
	let [first, second] = ["first", "second"].map(|name| services.storage.provider(name));
	let (first, second) = (first?, second?);

	first.put_one("both", b"one".to_vec()).await?;
	second.put_one("both", b"two".to_vec()).await?;
	first.put_one("alone", b"one".to_vec()).await?;

	let command = |name| format!("query storage {name} first second");

	let duplicates = replied(services, &command("duplicates")).await?;
	let differences = replied(services, &command("differences")).await?;
	let synced = replied(services, &command("sync")).await?;

	assert_eq!(duplicates.trim(), "both");
	assert_eq!(differences.trim(), "alone");
	assert!(synced.contains("Copied 1 objects"), "{synced}");

	// Nothing differs now, so the command succeeds without output.
	accepted(services, &command("differences")).await?;

	let duplicates = replied(services, &command("duplicates")).await?;

	assert!(duplicates.contains("alone") && duplicates.contains("both"));

	refused(services, "query storage differences first third", "No instance of provider").await
}
