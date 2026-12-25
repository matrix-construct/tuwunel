#![cfg(test)]

use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Error, Result, err,
	ruma::{
		OwnedUserId, UserId,
		events::{GlobalAccountDataEventType::PushRules, push_rules::PushRulesEvent},
		push::Ruleset,
	},
};
use tuwunel_service::{Services, account_data::MAX_RULES, users::NewDevice};

use self::{
	answered::answered,
	client::{Client, PASSWORD, register},
	fixture::boot,
	refused::refused,
};

#[expect(
	dead_code,
	reason = "Only registration and request helpers are shared with the client API harness."
)]
mod client;
mod fixture;

#[cfg(feature = "synapse_admin")]
#[path = "client/admin_api.rs"]
mod admin_api;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/refused.rs"]
mod refused;

struct Account {
	user_id: OwnedUserId,
	token: String,
}

#[derive(Clone, Copy, Debug)]
enum Sync {
	Legacy,
	Sliding,
}

const HELP: &str = "https://example.com/support";

const TOP_RULE: &str = "override/.m.rule.master";

// The mention rules MSC4210 retired, each under its kind.
const RETIRED: [&str; 3] = [
	"override/.m.rule.contains_display_name",
	"override/.m.rule.roomnotif",
	"content/.m.rule.contains_user_name",
];

// What follows a rule's path in the three requests that read it.
const READS: [&str; 3] = ["", "/actions", "/enabled"];

/// Push rules can be read and changed on every account.
///
/// The test covers accounts without stored rules, accounts with rules from
/// before MSC4210, and accounts at the rule limit. The error codes are those of
/// the specification.
#[test]
fn push_rule_routes() -> Result {
	let page = format!("well_known.support_page=\"{HELP}\"");

	boot("push-rules", ["logging.enable=false", &page], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	an_account_without_rules_has_the_defaults(services, base).await?;
	#[cfg(feature = "synapse_admin")]
	an_account_made_by_an_admin_has_rules(services, base).await?;
	a_pusher_without_a_kind_is_kept(services, base).await?;
	retired_rules_are_gone(services, base).await?;
	a_first_sync_has_current_rules(services, base).await?;
	unreadable_rules_are_kept(services, base).await?;
	an_unknown_anchor_is_unknown(services, base).await?;
	a_rule_moves_next_to_its_anchor(services, base).await?;
	a_full_ruleset_names_the_support_page(services, base).await
}

/// Any first request about the rules answers from the server's defaults.
///
/// Each request comes from an account of its own, since the first one of all
/// stores them.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_account_without_rules_has_the_defaults(services: &Services, base: &str) -> Result {
	let silent = json!({ "actions": [] });
	let account = without_rules(services, "ruleless_put").await?;
	let client = account.client(services, base);
	let put = client
		.request(Method::PUT, &rule_url(&client, "room/!muted:example.com"), &silent)
		.await?;

	answered(put, StatusCode::OK).await?;

	let rules = stored_rules(services, &account.user_id).await?;

	assert!(rules.room.contains("!muted:example.com"), "the rule was lost: {rules:?}");
	assert!(rules.override_.contains(".m.rule.master"), "no defaults: {rules:?}");

	for (index, read) in READS.into_iter().enumerate() {
		let account = without_rules(services, &format!("ruleless_get_{index}")).await?;
		let client = account.client(services, base);
		let reply = get(&client, &format!("{TOP_RULE}{read}")).await?;

		answered(reply, StatusCode::OK).await?;
	}

	let account = without_rules(services, "ruleless_data").await?;
	let client = account.client(services, base);
	let reply = account_data(&client, &account.user_id).await?;
	let content: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

	assert!(content["global"]["override"].is_array(), "{content}");

	Ok(())
}

// The rules are read from storage, since a sync or any request about them would store them too.
#[cfg(feature = "synapse_admin")]
#[tracing::instrument(level = "debug", skip_all)]
async fn an_account_made_by_an_admin_has_rules(services: &Services, base: &str) -> Result {
	let token = &access_token("admin");
	let admin_id = register(services, "push_admin", token).await?;

	services.admin.make_user_admin(&admin_id).await?;

	let admin = Client { services, base, token };
	let made = UserId::parse_with_server_name("made", services.globals.server_name())?;
	let account = json!({ "password": PASSWORD });

	admin
		.admin_api(Method::PUT, &format!("v2/users/{made}"), &account, 200)
		.await?;

	let rules = stored_rules(services, &made).await?;

	assert!(rules.override_.contains(".m.rule.master"), "no defaults: {rules:?}");

	Ok(())
}

/// A pusher request without a kind changes nothing, and `null` deletes.
///
/// The missing key used to read as `null`.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_pusher_without_a_kind_is_kept(services: &Services, base: &str) -> Result {
	let token = &access_token("pusher");
	let user_id = register(services, "pusher", token).await?;
	let client = Client { services, base, token };
	let url = client.url("pushers/set");
	let (app_id, pushkey) = ("org.example.app", "push-rules-key");
	let accepted = async |pusher: Value| {
		let reply = client
			.request(Method::POST, &url, &pusher)
			.await?;

		answered(reply, StatusCode::OK).await
	};

	accepted(json!({
		"app_id": app_id,
		"pushkey": pushkey,
		"kind": "http",
		"app_display_name": "App",
		"device_display_name": "Device",
		"lang": "en",
		"data": { "url": "https://push.example.com/_matrix/push/v1/notify" },
	}))
	.await?;

	let without = json!({ "app_id": app_id, "pushkey": pushkey });
	let reply = client
		.request(Method::POST, &url, &without)
		.await?;

	refused(reply, StatusCode::BAD_REQUEST, "M_MISSING_PARAM").await?;

	assert_eq!(services.pusher.get_pushers(&user_id).await.len(), 1);

	accepted(json!({ "app_id": app_id, "pushkey": pushkey, "kind": null })).await?;

	assert!(
		services
			.pusher
			.get_pushers(&user_id)
			.await
			.is_empty()
	);

	Ok(())
}

// The first read upgrades what is stored, so each one starts from old rules.
#[tracing::instrument(level = "debug", skip_all)]
async fn retired_rules_are_gone(services: &Services, base: &str) -> Result {
	let token = &access_token("retired");
	let user_id = register(services, "retired", token).await?;
	let client = Client { services, base, token };

	for rule in RETIRED {
		for read in READS {
			store_retired_rules(services, &user_id).await?;

			let reply = get(&client, &format!("{rule}{read}")).await?;

			refused(reply, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;
		}
	}

	Ok(())
}

/// The first sync serves the rules that events are judged by.
///
/// That holds for old rules and for an account without any, whichever sync the
/// client uses. Rules that cannot be read are served as they are.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_first_sync_has_current_rules(services: &Services, base: &str) -> Result {
	let account = without_rules(services, "first_sync").await?;
	let client = account.client(services, base);
	let user_id = &account.user_id;
	let unreadable = json!({ "global": "none" });

	for mode in [Sync::Legacy, Sync::Sliding] {
		services
			.account_data
			.erase_user(user_id, None)
			.await;

		let seeded = first_sync_rules(&client, mode).await?;

		assert!(seeded["global"]["override"].is_array(), "no rules: {seeded}");

		store_retired_rules(services, user_id).await?;

		let upgraded = first_sync_rules(&client, mode).await?.to_string();

		assert!(upgraded.contains(".m.rule.is_user_mention"), "no rules: {upgraded}");

		for retired in RETIRED {
			let rule_id = retired.rsplit('/').next().unwrap_or(retired);

			assert!(!upgraded.contains(rule_id), "{rule_id} is served: {upgraded}");
		}

		store(services, user_id, &unreadable).await?;

		assert_eq!(first_sync_rules(&client, mode).await?, unreadable);
	}

	Ok(())
}

/// Returns the push rules from a sync without a position.
///
/// An answer without any gives `null`.
#[tracing::instrument(level = "debug", skip(client))]
async fn first_sync_rules(client: &Client<'_>, mode: Sync) -> Result<Value> {
	let (method, url, body, events) = match mode {
		| Sync::Legacy =>
			(Method::GET, client.url("sync?timeout=0"), json!({}), "/account_data/events"),
		| Sync::Sliding => (
			Method::POST,
			client.client_url("unstable/org.matrix.simplified_msc3575/", "sync?timeout=0"),
			json!({ "extensions": { "account_data": { "enabled": true } } }),
			"/extensions/account_data/global",
		),
	};

	let reply = client.request(method, &url, &body).await?;
	let sync: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;
	let rules = sync
		.pointer(events)
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.find(|event| event["type"] == "m.push_rules")
		.map(|event| event["content"].clone())
		.unwrap_or_default();

	Ok(rules)
}

// A read of one rule must not mistake damaged rules for the rule's absence.
#[tracing::instrument(level = "debug", skip_all)]
async fn unreadable_rules_are_kept(services: &Services, base: &str) -> Result {
	let token = &access_token("unreadable");
	let user_id = register(services, "unreadable", token).await?;
	let client = Client { services, base, token };
	let content = json!({ "global": "none" });

	store(services, &user_id, &content).await?;

	let reply = account_data(&client, &user_id).await?;
	let served: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

	assert_eq!(served, content);

	for read in READS {
		let reply = get(&client, &format!("{TOP_RULE}{read}")).await?;

		answered(reply, StatusCode::INTERNAL_SERVER_ERROR).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn an_unknown_anchor_is_unknown(services: &Services, base: &str) -> Result {
	let token = &access_token("anchor");
	let client = Client { services, base, token };

	register(services, "anchor", token).await?;

	for anchor in ["before", "after"] {
		let rule = format!("room/!a:example.com?{anchor}=!missing:example.com");
		let reply = client
			.request(Method::PUT, &rule_url(&client, &rule), &json!({ "actions": [] }))
			.await?;

		refused(reply, StatusCode::BAD_REQUEST, "M_UNKNOWN").await?;
	}

	Ok(())
}

/// A rule that stood above its anchor lands directly before or after it.
///
/// The rules need no conditions, and a new one goes above the others.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_rule_moves_next_to_its_anchor(services: &Services, base: &str) -> Result {
	let token = &access_token("order");
	let user_id = register(services, "order", token).await?;
	let client = Client { services, base, token };
	let place = async |rule: &str| {
		let url = rule_url(&client, &format!("override/{rule}"));
		let reply = client
			.request(Method::PUT, &url, &json!({ "actions": ["notify"] }))
			.await?;

		answered(reply, StatusCode::OK).await?;

		let rules = stored_rules(services, &user_id).await?;
		let order = rules
			.override_
			.iter()
			.map(|rule| rule.rule_id.as_str())
			.filter(|rule_id| !rule_id.starts_with('.'))
			.collect::<String>();

		Ok::<_, Error>(order)
	};

	for rule in ["d", "c", "b"] {
		place(rule).await?;
	}

	assert_eq!(place("a").await?, "abcd");
	assert_eq!(place("a?before=d").await?, "bcad");
	assert_eq!(place("b?after=a").await?, "cabd");
	assert_eq!(place("d?before=a").await?, "cdab");
	assert_eq!(place("a?after=b&before=c").await?, "acdb", "before decides");

	Ok(())
}

// A rule that is there already can still be changed.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_full_ruleset_names_the_support_page(services: &Services, base: &str) -> Result {
	let token = &access_token("full");
	let user_id = register(services, "full", token).await?;
	let client = Client { services, base, token };
	let indexes = 0..MAX_RULES;
	let room_rule = |index| {
		json!({
			"rule_id": format!("!{index}:example.com"),
			"default": false,
			"enabled": true,
			"actions": [],
		})
	};

	let room: Value = indexes.map(room_rule).collect();

	store(services, &user_id, &json!({ "global": { "room": room } })).await?;

	let put = async |rule: &str| {
		client
			.request(Method::PUT, &rule_url(&client, rule), &json!({ "actions": ["notify"] }))
			.await
	};

	let reply = put("room/!late:example.com").await?;
	let limit = refused(reply, StatusCode::BAD_REQUEST, "M_USER_LIMIT_EXCEEDED").await?;

	assert_eq!(limit["info_uri"], HELP, "{limit}");

	answered(put("room/!0:example.com").await?, StatusCode::OK).await?;

	Ok(())
}

/// Creates an account with a device and no stored push rules.
///
/// The JWT, MAS and admin routes used to make such accounts.
#[tracing::instrument(level = "debug", skip(services))]
async fn without_rules(services: &Services, localpart: &str) -> Result<Account> {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;
	let token = access_token(localpart);

	services
		.users
		.create(&user_id, Some(PASSWORD), None)
		.await?;

	let device = NewDevice {
		access_token: Some(&token),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, device)
		.await?;

	Ok(Account { user_id, token })
}

impl Account {
	fn client<'a>(&'a self, services: &'a Services, base: &'a str) -> Client<'a> {
		Client { services, base, token: &self.token }
	}
}

// An older build stored the retired rules among the server's defaults.
#[tracing::instrument(level = "debug", skip_all)]
async fn store_retired_rules(services: &Services, user_id: &UserId) -> Result {
	let mut global = serde_json::to_value(Ruleset::server_default(user_id))?;

	for retired in RETIRED {
		let (kind, rule_id) = retired
			.split_once('/')
			.ok_or_else(|| err!("{retired} names no kind"))?;

		let rule = json!({
			"rule_id": rule_id,
			"default": true,
			"enabled": true,
			"conditions": [{ "kind": "contains_display_name" }],
			"pattern": user_id.localpart(),
			"actions": ["notify"],
		});

		// A kind without rules is left out of the defaults.
		let rules = global[kind]
			.as_array()
			.cloned()
			.unwrap_or_default();

		global[kind] = rules.into_iter().chain([rule]).collect();
	}

	store(services, user_id, &json!({ "global": global })).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store(services: &Services, user_id: &UserId, content: &Value) -> Result {
	let event = json!({ "type": PushRules, "content": content });

	services
		.account_data
		.update(None, user_id, "m.push_rules".into(), &event)
		.await
}

fn rule_url(client: &Client<'_>, rule: &str) -> String {
	client.url(&format!("pushrules/global/{rule}"))
}

// The server refuses an access token of fewer than 32 characters.
fn access_token(name: &str) -> String { format!("push-rules-boot-test-access-token-{name}") }

#[tracing::instrument(level = "debug", skip_all)]
async fn stored_rules(services: &Services, user_id: &UserId) -> Result<Ruleset> {
	services
		.account_data
		.get_global(user_id, PushRules)
		.await
		.map(|event: PushRulesEvent| event.content.global)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn get(client: &Client<'_>, rule: &str) -> Result<Response> {
	client
		.request(Method::GET, &rule_url(client, rule), &json!({}))
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account_data(client: &Client<'_>, user_id: &UserId) -> Result<Response> {
	let url = client.url(&format!("user/{user_id}/account_data/m.push_rules"));

	client
		.request(Method::GET, &url, &json!({}))
		.await
}
