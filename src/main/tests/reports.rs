#![cfg(test)]

use futures::{TryFutureExt, future::ready};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{RoomId, UserId},
};
use tuwunel_matrix::Event;
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
	latest::latest,
	membership::room_path,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/event.rs"]
mod event;

#[path = "fixture/latest.rs"]
mod latest;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "client/refused.rs"]
mod refused;

const OPTIONS: [&str; 2] = ["logging.enable=false", "admin.room.create=true"];

const TOKEN: &str = "reports-reporter-access-token-for-the-test";
const OTHER_TOKEN: &str = "reports-other-user-access-token-for-the-test";

const UNJOINED: &str = "No local user has joined this room.";
const NO_ACCOUNT: &str = "No account with this ID exists here.";

// Longer than any reason or ID a notice shows whole.
const LONG: usize = 3000;

#[test]
fn reports_of_any_room_reach_the_administrators() -> Result {
	boot("reports-rooms", OPTIONS, rooms)
}

#[test]
fn reports_of_any_user_reach_the_administrators() -> Result {
	boot("reports-users", OPTIONS, users)
}

#[test]
fn a_room_report_needs_a_reason() -> Result { boot("reports-reason", OPTIONS, missing_reason) }

#[test]
fn long_reasons_are_cut() -> Result { boot("reports-long-reasons", OPTIONS, long_reasons) }

#[test]
fn events_out_of_reach_answer_alike() -> Result { boot("reports-events", OPTIONS, events) }

#[tracing::instrument(level = "debug", skip_all)]
async fn rooms(services: &Services, base: &str) -> Result {
	register(services, "reporter", TOKEN).await?;
	register(services, "other", OTHER_TOKEN).await?;

	let reporter = Client { services, base, token: TOKEN };
	let other = Client { services, base, token: OTHER_TOKEN };
	let room = other.create_room(&json!({})).await?;
	let path = room_path(&room, "report");
	let assert_unjoined = |notice: &str, room: &str| {
		assert!(notice.contains(&format!("\nRoom ID: {room}\n{UNJOINED}")), "{notice}");
	};

	let notice = reported(&reporter, &path, "joined by another").await?;

	assert!(notice.contains(&format!("\nRoom ID: {room}")), "{notice}");
	assert!(!notice.contains(UNJOINED), "{notice}");

	other.act(&room, "leave").await?;

	let notice = reported(&reporter, &path, "left by everyone").await?;

	assert_unjoined(&notice, room.as_str());

	let room = "!met-in-a-directory:remote.invalid";
	let notice = reported(&reporter, &format!("rooms/{room}/report"), "never seen").await?;

	assert_unjoined(&notice, room);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn users(services: &Services, base: &str) -> Result {
	register(services, "reporter", TOKEN).await?;

	let active = register(services, "other", OTHER_TOKEN).await?;
	let server = services.globals.server_name();
	let passwordless = UserId::parse(format!("@bridged:{server}"))?;

	services
		.users
		.create(&passwordless, None, None)
		.await?;

	let reporter = Client { services, base, token: TOKEN };
	let report = async |user: &str, reason: &str| {
		reported(&reporter, &format!("users/{user}/report"), reason).await
	};

	for user in [active.as_str(), passwordless.as_str(), "@spammer:remote.invalid"] {
		let notice = report(user, &format!("about {user}")).await?;

		assert!(notice.contains(&format!("\nReported User ID: {user}")), "{notice}");
		assert!(!notice.contains(NO_ACCOUNT), "{notice}");
	}

	let absent = format!("@nobody:{server}");
	let notice = report(&absent, "no such account").await?;

	assert!(
		notice.contains(&format!("\nReported User ID: {absent}\n{NO_ACCOUNT}")),
		"{notice}"
	);

	let long = "'".repeat(LONG * 10);
	let notice = report(&format!("@{long}:remote.invalid"), "overlong ID").await?;

	assert!(notice.contains("\nReported User ID: @'''"), "{notice}");
	assert!(notice.len() < LONG, "an overlong ID is shown whole");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn missing_reason(services: &Services, base: &str) -> Result {
	register(services, "reporter", TOKEN).await?;

	let reporter = Client { services, base, token: TOKEN };
	let room = reporter.create_room(&json!({})).await?;
	let path = room_path(&room, "report");

	reported(&reporter, &path, "").await?;

	let response = reporter
		.post_url(&reporter.url(&path), &json!({}))
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	// A fraction keeps the body from being canonical JSON.
	let content = json!({ "reason": "not canonical", "score": 0.5 });

	reporter.post(&path, &content).await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn long_reasons(services: &Services, base: &str) -> Result {
	let user = register(services, "reporter", TOKEN).await?;
	let reporter = Client { services, base, token: TOKEN };
	let room = reporter.create_room(&json!({})).await?;
	let event = reporter.send_text(&room, "sent", "sent").await?;
	let paths = [
		("room", room_path(&room, "report")),
		("user", format!("users/{user}/report")),
		("event", room_path(&room, &format!("report/{event}"))),
	];

	for (kind, path) in paths {
		let notice = reported(&reporter, &path, &format!("a short {kind}")).await?;

		assert!(!notice.contains("[cut]"), "{notice}");

		let reason = format!("{kind} {}", "a".repeat(LONG));
		let notice = post_report(&reporter, &path, &reason).await?;

		assert!(notice.contains(&format!("\nReport Reason: {kind} aaa")), "{notice}");
		assert!(notice.contains("aaa [cut]\n\n"), "{notice}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn events(services: &Services, base: &str) -> Result {
	register(services, "reporter", TOKEN).await?;
	register(services, "outsider", OTHER_TOKEN).await?;

	let member = Client { services, base, token: TOKEN };
	let outsider = Client { services, base, token: OTHER_TOKEN };
	let room = member.create_room(&json!({})).await?;
	let elsewhere = member.create_room(&json!({})).await?;
	let event = member.send_text(&room, "sent", "sent").await?;
	let event = event.as_str();
	let path = |room: &RoomId, event: &str| room_path(room, &format!("report/{event}"));
	let notice = reported(&member, &path(&room, event), "from a member").await?;

	assert!(notice.contains(&format!("\nEvent ID: {event}\nRoom ID: {room}\n")), "{notice}");

	let admin_room = services.admin.get_admin_room().await?;
	let before = latest(services, &admin_room).await?;
	let long = "a".repeat(LONG);
	let refusals = [
		(&outsider, path(&room, event), "spam"),
		(&outsider, path(&room, event), long.as_str()),
		(&outsider, path(&room, "$made-up"), "spam"),
		(&member, path(&room, "$made-up"), "spam"),
		(&member, path(&elsewhere, event), "spam"),
	];

	for (client, path, reason) in refusals {
		let response = client
			.post_url(&client.url(&path), &json!({ "reason": reason }))
			.await?;

		let body = refused(response, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;

		assert_eq!(
			body["error"],
			"M_NOT_FOUND: The event was not found or you are not joined to the room.",
			"{path}"
		);
	}

	assert_eq!(latest(services, &admin_room).await?, before, "a refused report made a notice");

	Ok(())
}

/// Files a report and returns the notice it made, which quotes the reason.
///
/// Each report of a test gives its own reason, so an earlier notice does not
/// pass for its own.
#[tracing::instrument(level = "debug", skip_all)]
async fn reported(client: &Client<'_>, path: &str, reason: &str) -> Result<String> {
	let notice = post_report(client, path, reason).await?;

	assert!(notice.contains(&format!("\nReport Reason: {reason}\n\n")), "{path}: {notice}");

	Ok(notice)
}

/// Files a report, which must be accepted, and returns the admin room's last
/// message.
///
/// The caller judges the message, which quotes a long reason only in part.
#[tracing::instrument(level = "debug", skip_all)]
async fn post_report(client: &Client<'_>, path: &str, reason: &str) -> Result<String> {
	let reply = client
		.post(path, &json!({ "reason": reason }))
		.await?;

	assert_eq!(reply, json!({}), "{path}");

	let services = client.services;
	let admin_room = services.admin.get_admin_room().await?;
	let content: Value = services
		.timeline
		.latest_pdu_in_room(&admin_room)
		.and_then(|pdu| ready(pdu.get_content()))
		.await?;

	field(&content, "body").map(ToOwned::to_owned)
}
