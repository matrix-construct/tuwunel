#![cfg(test)]

use serde_json::json;
use tuwunel_core::{Err, Result, err, itertools::Itertools, ruma::UserId, utils::BoolExt};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	appservice::{Bridge, register_appservice},
	client::{Client, field, register},
	fixture::boot,
};

mod appservice;
mod client;
mod fixture;

const SEARCHER_TOKEN: &str = "directory-searcher-test-token-0123456789abcdef";
const AGENT_TOKEN: &str = "directory-agent-test-token-0123456789abcdef";

const HUMAN: &str = "@directory_human:localhost";
const AGENT: &str = "@directory_agent:localhost";
const SENDER: &str = "@directory_sender:localhost";

const FIRST: &str = "@aa_mike:localhost";
const SECOND: &str = "@ab_mike:localhost";
const MIKE: &str = "@mike:localhost";

/// One visibility case for the prefix search.
///
/// The two knobs set the server config; `visible` and `visible_shared` list
/// the accounts the search returns before and after the agent shares a room
/// with the searcher.
struct Case {
	name: &'static str,
	show_appservices: Option<bool>,
	show_all: bool,
	visible: &'static [&'static str],
	visible_shared: &'static [&'static str],
}

const CASES: [Case; 4] = [
	Case {
		name: "hidden",
		show_appservices: None,
		show_all: false,
		visible: &[],
		visible_shared: &[],
	},
	Case {
		name: "default",
		show_appservices: None,
		show_all: true,
		visible: &[HUMAN],
		visible_shared: &[HUMAN],
	},
	Case {
		name: "enabled",
		show_appservices: Some(true),
		show_all: true,
		visible: &[AGENT, HUMAN, SENDER],
		visible_shared: &[AGENT, HUMAN, SENDER],
	},
	Case {
		name: "rooms",
		show_appservices: Some(true),
		show_all: false,
		visible: &[],
		visible_shared: &[AGENT],
	},
];

/// Drives `directory.users.show_appservice` end to end over the
/// client API.
///
/// Each case boots its own server on its own port and database. They run in
/// sequence with logging off, since the global tracing subscriber installs
/// once per process.
#[test]
fn appservice_users_follow_the_directory_knob() -> Result { CASES.iter().try_for_each(run_case) }

/// Serves the user a search term names ahead of users who sort before them.
///
/// `limited` counts that user once, so a page they fill alone is complete.
#[test]
fn exact_match_leads_the_page() -> Result {
	let options = ["logging.enable=false", "directory.users.show_all_local=true"];

	boot("user-directory-exact", options, async |services, base| {
		register(services, "searcher", SEARCHER_TOKEN).await?;

		for user in [FIRST, SECOND, MIKE] {
			services
				.users
				.create(user.try_into()?, None, None)
				.await?;
		}

		let client = Client { services, base, token: SEARCHER_TOKEN };
		let cases = [
			("mike", 1, &[MIKE][..], true),
			("mike", 3, &[MIKE, FIRST, SECOND], false),
			(MIKE, 1, &[MIKE], false),
			("MIKE", 1, &[MIKE], true),
		];

		for (term, limit, expected, limited) in cases {
			let (users, cut) = search(&client, term, limit).await?;

			assert_eq!(users, expected, "{term} at {limit}");
			assert_eq!(cut, limited, "{term} at {limit}");
		}

		Ok(())
	})
}

fn run_case(case: &Case) -> Result {
	let name = case.name;
	let show_all = format!("directory.users.show_all_local={}", case.show_all);
	let show_appservices = case
		.show_appservices
		.map(|enabled| format!("directory.users.show_appservice={enabled}"));

	let options = ["logging.enable=false", show_all.as_str()]
		.into_iter()
		.chain(show_appservices.as_deref());

	boot(&format!("user-directory-{name}"), options, async |services, base| {
		exercise(services, base, case).await
	})
	.map_err(|error| err!("directory case {name} failed: {error}"))
}

async fn exercise(services: &Services, base: &str, case: &Case) -> Result {
	let searcher = register(services, "searcher", SEARCHER_TOKEN).await?;
	let human: &UserId = HUMAN.try_into()?;

	services
		.users
		.create(human, Some("password"), None)
		.await?;

	let users = format!("^{AGENT}$");
	let bridge = Bridge {
		id: "directory-test",
		token: "directory-test-appservice-token-0123456789",
		sender_localpart: "directory_sender",
		users: Some(&users),
		aliases: None,
	};

	register_appservice(services, &bridge).await?;

	let agent: &UserId = AGENT.try_into()?;

	services.users.create(agent, None, None).await?;
	let new_device = NewDevice {
		access_token: Some(AGENT_TOKEN),
		..Default::default()
	};

	services
		.users
		.create_device(agent, new_device)
		.await?;

	assert_exclusive(services, agent, "did not register the agent into an exclusive namespace")
		.await?;

	let client = Client { services, base, token: SEARCHER_TOKEN };

	assert_visible(&client, "directory_", case.visible).await?;
	assert_visible_by_id(&client, case.visible).await?;
	assert_visible(&client, "no-matching-account", &[]).await?;
	assert_visible(&client, searcher.as_str(), &[]).await?;

	let agent_client = Client { token: AGENT_TOKEN, ..client };
	let room_id = agent_client
		.create_room(&json!({"preset": "private_chat", "invite": [searcher]}))
		.await?;

	client
		.post(&format!("rooms/{room_id}/join"), &json!({}))
		.await?;

	assert_visible(&client, "directory_", case.visible_shared).await?;
	assert_visible_by_id(&client, case.visible_shared).await?;
	assert_exclusive(services, agent, "lost the agent's exclusive namespace").await
}

async fn assert_exclusive(services: &Services, agent: &UserId, failure: &str) -> Result {
	let exclusive = services
		.appservice
		.is_exclusive_user_id(agent)
		.await;

	exclusive
		.into_option()
		.ok_or_else(|| err!("{failure}"))
}

/// Checks that a search for the agent's or the human's full ID finds them only
/// where `visible` lists them.
///
/// An exact match is served ahead of the scan, and must pass the same
/// visibility rules.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_visible_by_id(client: &Client<'_>, visible: &[&str]) -> Result {
	for user in [AGENT, HUMAN] {
		let expected = visible.contains(&user).then_some(user);

		assert_visible(client, user, expected.as_slice()).await?;
	}

	Ok(())
}

async fn assert_visible(client: &Client<'_>, term: &str, expected: &[&str]) -> Result {
	let (users, limited) = search(client, term, 100).await?;
	let users: Vec<_> = users.iter().sorted_unstable().collect();

	if users != expected {
		return Err!("search for {term} returned {users:?}, expected {expected:?}");
	}

	if limited {
		return Err!("search for {term} reported limited results");
	}

	Ok(())
}

/// Searches the directory for the users found and whether more were left out.
///
/// The users keep the order they were served in, since the exact match comes
/// first and a sorted list would hide its place.
#[tracing::instrument(level = "debug", skip_all)]
async fn search(client: &Client<'_>, term: &str, limit: u64) -> Result<(Vec<String>, bool)> {
	let body = client
		.post("user_directory/search", &json!({"search_term": term, "limit": limit}))
		.await?;

	let users = body["results"]
		.as_array()
		.ok_or_else(|| err!("search for {term} omitted results"))?
		.iter()
		.map(|user| field(user, "user_id").map(ToOwned::to_owned))
		.try_collect()?;

	let limited = body["limited"]
		.as_bool()
		.ok_or_else(|| err!("search for {term} omitted limited"))?;

	Ok((users, limited))
}
