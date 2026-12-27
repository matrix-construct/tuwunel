#![cfg(test)]

use futures::{TryFutureExt, future::ready};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_matrix::Event;
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
	membership::room_path,
};

mod client;
mod fixture;

#[path = "client/event.rs"]
mod event;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

const OPTIONS: [&str; 2] = ["logging.enable=false", "admin.room.create=true"];

const TOKEN: &str = "reports-reporter-access-token-for-the-test";

// Longer than any reason or ID a notice shows whole.
const LONG: usize = 3000;

#[test]
fn long_reasons_are_cut() -> Result { boot("reports-long-reasons", OPTIONS, long_reasons) }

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
