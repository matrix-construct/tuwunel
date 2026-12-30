#![cfg(test)]

use std::any::TypeId;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result,
	ruma::{UserId, api::client::device::delete_devices::v3::Request as DeleteRequest},
};
use tuwunel_service::{
	Services,
	oauth::{Session, UserInfo},
	registration_tokens::{TokenExpires, TokenInfo},
	users::{NewDevice, PASSWORD_SENTINEL},
};

#[cfg(feature = "oidc")]
use self::uiaa_signing::approval::exercise as exercise_approval;
use self::{
	Link::{Missing, Pending, Resolved, Unreadable},
	config::amend,
	fixture::boot,
	restore::restore,
	uiaa_signing::exercise as exercise_signing,
};

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;
#[path = "fixture/config.rs"]
mod config;
#[path = "fixture/cross_signing.rs"]
mod cross_signing;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;
mod uiaa_signing;

/// How a session seeded for an account reads back when the challenge is built.
///
/// `Unreadable` and `Missing` sessions start out resolved, so only being
/// skipped keeps them from linking their provider.
#[derive(Clone, Copy)]
enum Link {
	/// The provider resolved the account's identity.
	Resolved,

	/// The sign-in is still waiting at the provider.
	Pending,

	/// Resolved, but the stored session no longer decodes.
	Unreadable,

	/// Resolved, but only the account's index still names the session.
	Missing,
}

/// LDAP may supply password UIAA only for LDAP-origin accounts. A real local
/// password remains usable regardless of origin or whether LDAP is enabled.
#[test]
fn uiaa_password_flows_match_account_credentials() -> Result {
	for ldap_enabled in [false, true] {
		if ldap_enabled && !cfg!(feature = "ldap") {
			continue;
		}

		exercise_server(ldap_enabled)?;
	}

	Ok(())
}

/// SSO re-authentication binds an untagged device to a provider its account links.
///
/// With several providers configured, a link by exact client ID outranks one by
/// brand, and within each the default wins, then the first in configured order;
/// a device's own OIDC tag wins over all while its provider is configured, and
/// names it by client ID alone. A session whose provider never resolved an
/// identity links nothing. An account with neither a tag nor a link to a
/// configured provider is offered no SSO flow. A brand two providers share links
/// neither, and an unreadable or missing session is passed over without hiding
/// the account's other links. No challenge's stored session starts with a stage
/// completed.
#[test]
fn uiaa_sso_binds_a_linked_provider() -> Result {
	let brands = [("alpha", "alpha"), ("beta", "beta"), ("gamma", "gamma"), ("delta", "alpha")];
	let providers = brands.into_iter().flat_map(|(name, brand)| {
		[
			format!("identity_provider.{name}.client_id=\"{name}\""),
			format!("identity_provider.{name}.client_secret=\"test-secret\""),
			format!("identity_provider.{name}.brand=\"{brand}-brand\""),
			format!("identity_provider.{name}.issuer_url=\"https://{name}.invalid\""),
			format!("identity_provider.{name}.discovery=false"),
		]
	});

	let options: Vec<_> = [
		"logging.global_default=false".to_owned(),
		"jwt.enable=false".to_owned(),
		"identity_provider.gamma.default=true".to_owned(),
	]
	.into_iter()
	.chain(providers)
	.collect();

	boot("uiaa-linked-provider", options.iter().map(String::as_str), exercise_linked)
}

/// The approval of a key reset counts for the key upload alone.
///
/// Other endpoints refuse both the stage the client sends and the one the
/// single sign-on callback completes. Once the approval has run out, the upload
/// asks for authentication again.
#[cfg(feature = "oidc")]
#[test]
fn uiaa_key_reset_approval_passes_the_upload_alone() -> Result {
	let options = [
		"logging.global_default=false",
		"well_known.client=\"https://localhost\"",
		"authentication.oidc.native_auth=true",
		"identity_provider.test.client_id=\"test\"",
		"identity_provider.test.client_secret=\"test-secret\"",
		"identity_provider.test.brand=\"test\"",
		"identity_provider.test.issuer_url=\"https://idp.invalid\"",
		"identity_provider.test.discovery=false",
	];

	let email =
		["smtp.connection_uri=\"smtp://127.0.0.1:1\"", "smtp.sender=\"server@localhost\""];

	let options = options.into_iter().chain(
		email
			.into_iter()
			.filter(|_| cfg!(feature = "email")),
	);

	boot("uiaa-key-reset-approval", options, exercise_approval)
}

fn exercise_server(ldap_enabled: bool) -> Result {
	let ldap = format!("ldap.enable={ldap_enabled}");

	let options = [
		"logging.global_default=false",
		ldap.as_str(),
		"jwt.enable=false",
		"identity_provider.test.client_id=\"uiaa-test-idp\"",
		"identity_provider.test.client_secret=\"test-secret\"",
		"identity_provider.test.brand=\"test\"",
		"identity_provider.test.issuer_url=\"https://idp.invalid\"",
	];

	boot(
		&format!("uiaa-password-flows-ldap-{ldap_enabled}"),
		options,
		async |services, base| exercise(services, base, ldap_enabled).await,
	)
}

async fn exercise(services: &Services, base: &str, ldap_enabled: bool) -> Result {
	let password = json!([{"stages": ["m.login.password"]}]);
	let sso = json!([{"stages": ["m.login.sso"]}]);
	let password_and_sso = json!([
		{"stages": ["m.login.password"]},
		{"stages": ["m.login.sso"]},
	]);
	let no_flows = json!([]);
	let ldap = if ldap_enabled { &password } else { &no_flows };

	for (localpart, credential, origin, expected_flows) in [
		("local", "test-password", "password", &password),
		("ldap", PASSWORD_SENTINEL, "ldap", ldap),
		("sso", PASSWORD_SENTINEL, "sso", &sso),
		("sso-local", "test-password", "sso", &password_and_sso),
		("passwordless", "test-password", "password", &no_flows),
	] {
		let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;
		services
			.users
			.create(&user_id, Some(credential), Some(origin))
			.await?;

		// Setting a real password changes the origin to password. Retain an
		// SSO origin here to cover accounts with both persisted credentials.
		if origin == "sso" && credential != PASSWORD_SENTINEL {
			services.db["userid_origin"].insert(&user_id, origin);
		}

		// Only a reactivation leaves a password-origin account without a password.
		if localpart == "passwordless" {
			services
				.users
				.set_password(&user_id, None)
				.await?;

			services
				.users
				.reactivate_account(&user_id)
				.await?;
		}

		let challenge = deactivate_challenge(services, base, &user_id, None).await?;

		if challenge["flows"] != *expected_flows {
			return Err!(
				"{localpart}, LDAP enabled={ldap_enabled}: expected flows {expected_flows}, got \
				 {}",
				challenge["flows"]
			);
		}

		if challenge["session"]
			.as_str()
			.is_none_or(str::is_empty)
		{
			return Err!("{localpart}: UIAA challenge omitted its session");
		}

		if origin == "sso"
			&& challenge["params"]["m.login.sso"]["identity_providers"]
				!= json!([{"id": "uiaa-test-idp"}])
		{
			return Err!("{localpart}: SSO challenge lost the configured provider binding");
		}
	}

	exercise_retention(services, base).await?;
	registration_stages_stay_there(services, base).await?;

	// With LDAP on, `/login` asks a directory, which this server does not have.
	if !ldap_enabled {
		short_password_changes(services, base).await?;
	}

	exercise_signing(services, base).await
}

/// Request account deactivation from a new device of the user, without auth.
///
/// The device carries the OIDC provider tag given, if any. Anything but a 401
/// carrying the UIAA challenge is an error.
#[tracing::instrument(level = "debug", skip_all)]
async fn deactivate_challenge(
	services: &Services,
	base: &str,
	user_id: &UserId,
	tag: Option<&str>,
) -> Result<Value> {
	let localpart = user_id.localpart();
	let token = format!("uiaa-password-flow-test-access-token-{localpart}");
	let new_device = NewDevice {
		access_token: Some(&token),
		..Default::default()
	};

	let device_id = services
		.users
		.create_device(user_id, new_device)
		.await?;

	if let Some(idp_id) = tag {
		services
			.users
			.mark_oidc_device(user_id, &device_id, idp_id);
	}

	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/account/deactivate"))
		.bearer_auth(&token)
		.json(&json!({}))
		.send()
		.await?;

	if response.status() != StatusCode::UNAUTHORIZED {
		return Err!("{localpart}: expected a UIAA challenge, got {}", response.status());
	}

	Ok(response.json().await?)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise_retention(services: &Services, base: &str) -> Result {
	let user_id = UserId::parse_with_server_name("retention", services.globals.server_name())?;
	let password = "retention-password";
	let token = "uiaa-retention-test-access-token-valid";

	services
		.users
		.create(&user_id, Some(password), Some("password"))
		.await?;

	let new_device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	let sender = services
		.users
		.create_device(&user_id, new_device)
		.await?;

	let client = &services.client.clients.default;
	let url = format!("{base}/_matrix/client/v3/delete_devices");

	// An auth-only retry, a body too large to retain, and an emptied list.
	for (padding, emptied) in [(0, false), (8192, false), (0, true)] {
		let target = services
			.users
			.create_device(&user_id, NewDevice::default())
			.await?;

		let initial = json!({"devices": [target], "padding": "x".repeat(padding)});
		let response = client
			.post(&url)
			.bearer_auth(token)
			.json(&initial)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

		let challenge: Value = response.json().await?;
		let session = challenge["session"]
			.as_str()
			.expect("UIAA session");

		let route = TypeId::of::<DeleteRequest>();
		let retained = services
			.uiaa
			.get_uiaa_request(&user_id, Some(&sender), session, route);

		assert_eq!(retained.is_some(), padding == 0);
		assert!(
			services
				.users
				.device_exists(&user_id, &target)
				.await
		);

		let auth = json!({
			"type": "m.login.password",
			"identifier": {"type": "m.id.user", "user": user_id},
			"password": password,
			"session": session
		});

		let retry = match (padding, emptied) {
			| (_, true) => json!({"devices": [], "auth": auth}),
			| (0, _) => json!({"auth": auth}),
			| _ => json!({"devices": [target], "auth": auth}),
		};

		let response = client
			.post(&url)
			.bearer_auth(token)
			.json(&retry)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::OK);

		let exists = services
			.users
			.device_exists(&user_id, &target)
			.await;

		assert_eq!(exists, emptied);

		assert!(
			services
				.uiaa
				.get_uiaa_request(&user_id, Some(&sender), session, route)
				.is_none()
		);
	}

	Ok(())
}

/// A signed-in user's request takes no stage of a registration.
///
/// The refusal records nothing and spends no use of the token, whether or not the
/// client sends the session it was given.
#[tracing::instrument(level = "debug", skip_all)]
async fn registration_stages_stay_there(services: &Services, base: &str) -> Result {
	let user_id = UserId::parse_with_server_name("stages", services.globals.server_name())?;
	let access_token = "uiaa-registration-stages-test-access-token";
	let expires = TokenExpires { max_uses: Some(8), max_age: None };
	let (token, _) = services
		.registration_tokens
		.create_token(None, None, expires)
		.await?;

	services
		.users
		.create(&user_id, Some("stages-password"), None)
		.await?;

	let new_device = NewDevice {
		access_token: Some(access_token),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, new_device)
		.await?;

	let deactivate = async |body: &Value| {
		services
			.client
			.clients
			.default
			.post(format!("{base}/_matrix/client/v3/account/deactivate"))
			.bearer_auth(access_token)
			.json(body)
			.send()
			.await
	};

	let challenge: Value = deactivate(&json!({})).await?.json().await?;
	let session = &challenge["session"];

	for auth in [
		json!({"type": "m.login.registration_token", "token": token}),
		json!({"type": "m.login.registration_token", "token": token, "session": session}),
		json!({"type": "m.login.terms", "session": session}),
		json!({"type": "m.login.dummy", "session": session}),
	] {
		let response = deactivate(&json!({"auth": auth})).await?;
		let status = response.status();
		let answer: Value = response.json().await?;

		assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth}: {answer}");
		assert_eq!(answer["errcode"], "M_FORBIDDEN", "{auth}: {answer}");
		assert_eq!(answer["completed"], Value::Null, "{auth}: {answer}");
	}

	let info = services
		.registration_tokens
		.get_token_info(&token)
		.await?;

	assert!(matches!(info, TokenInfo::Database(info) if info.uses == 0));
	assert!(services.users.is_active_local(&user_id).await);

	Ok(())
}

/// A short password still signs in and confirms, but cannot be chosen anew.
///
/// The refusal comes before the old password is asked for, and again when a
/// request under way swaps its password for a short one. With the minimum at
/// zero the same password is taken.
#[tracing::instrument(level = "debug", skip_all)]
async fn short_password_changes(services: &Services, base: &str) -> Result {
	const OLD: &str = "abc";
	const SHORT: &str = "seven77";
	const LONG: &str = "eight888";

	let user_id = UserId::parse_with_server_name("short", services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some(OLD), None)
		.await?;

	let client = &services.client.clients.default;
	let confirm = |password: &str, session: &Value| {
		json!({
			"type": "m.login.password",
			"identifier": {"type": "m.id.user", "user": user_id},
			"password": password,
			"session": session,
		})
	};

	let login: Value = client
		.post(format!("{base}/_matrix/client/v3/login"))
		.json(&confirm(OLD, &Value::Null))
		.send()
		.await?
		.json()
		.await?;

	let token = login["access_token"]
		.as_str()
		.expect("a short password signs in");

	let change = async |body: Value| -> Result<(StatusCode, Value)> {
		let response = client
			.post(format!("{base}/_matrix/client/v3/account/password"))
			.bearer_auth(token)
			.json(&body)
			.send()
			.await?;

		let status = response.status();
		let answer = response.json().await?;

		Ok((status, answer))
	};

	let assert_weak = |status, answer: &Value| {
		assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
		assert_eq!(answer["errcode"], "M_WEAK_PASSWORD", "{answer}");
	};

	let (status, answer) = change(json!({"new_password": SHORT})).await?;

	assert_weak(status, &answer);
	assert_eq!(answer.get("session"), None, "{answer}");

	let (status, challenge) = change(json!({"new_password": LONG})).await?;
	let session = &challenge["session"];

	assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");

	let auth = confirm(OLD, session);
	let (status, answer) = change(json!({"new_password": SHORT, "auth": auth})).await?;

	assert_weak(status, &answer);

	let (status, answer) = change(json!({"new_password": LONG, "auth": auth})).await?;

	assert_eq!(status, StatusCode::OK, "{answer}");

	let original = amend(services, |mut config| {
		config.authentication.password_min_length = 0;
		config
	})?;

	let (status, challenge) = change(json!({"new_password": SHORT})).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");

	let auth = confirm(LONG, &challenge["session"]);
	let (status, answer) = change(json!({"new_password": SHORT, "auth": auth})).await?;

	assert_eq!(status, StatusCode::OK, "{answer}");

	restore(services, &original)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise_linked(services: &Services, base: &str) -> Result {
	let password = json!({"stages": ["m.login.password"]});
	let sso = json!({"stages": ["m.login.sso"]});

	let alpha = ("alpha", Resolved);
	let beta = ("beta", Resolved);
	let gamma = ("gamma", Resolved);
	let pending_gamma = ("gamma", Pending);
	let unreadable_gamma = ("gamma", Unreadable);
	let missing_gamma = ("gamma", Missing);
	let gamma_brand = ("gamma-brand", Resolved);

	// Session ids sort in list order, so `ordered` stores beta's session first.
	for (localpart, credential, tag, linked, bound) in [
		("brand", PASSWORD_SENTINEL, None, &[("beta-brand", Resolved)][..], Some("beta")),
		("default", PASSWORD_SENTINEL, None, &[alpha, gamma][..], Some("gamma")),
		("ordered", PASSWORD_SENTINEL, None, &[beta, alpha][..], Some("alpha")),
		("tagged", PASSWORD_SENTINEL, Some("alpha"), &[gamma][..], Some("alpha")),
		("retagged", PASSWORD_SENTINEL, Some("gone"), &[gamma][..], Some("gamma")),
		("orphaned", PASSWORD_SENTINEL, Some("gone"), &[][..], None),
		("namesake", PASSWORD_SENTINEL, Some("gamma-brand"), &[beta][..], Some("beta")),
		("pending", PASSWORD_SENTINEL, None, &[beta, pending_gamma][..], Some("beta")),
		("exact", PASSWORD_SENTINEL, None, &[beta, gamma_brand][..], Some("beta")),
		("unlinked", PASSWORD_SENTINEL, None, &[][..], None),
		("unresolved", PASSWORD_SENTINEL, None, &[pending_gamma][..], None),
		("shared", PASSWORD_SENTINEL, None, &[("alpha-brand", Resolved)][..], None),
		("corrupt", PASSWORD_SENTINEL, None, &[unreadable_gamma, beta][..], Some("beta")),
		("missing", PASSWORD_SENTINEL, None, &[missing_gamma, beta][..], Some("beta")),
		("unconfigured", PASSWORD_SENTINEL, None, &[("gone", Resolved)][..], None),
		("password", "test-password", None, &[beta][..], Some("beta")),
	] {
		let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

		services
			.users
			.create(&user_id, Some(credential), Some("sso"))
			.await?;

		for (index, &(idp_id, link)) in linked.iter().enumerate() {
			seed(services, &user_id, format!("{localpart}-{index}"), idp_id, link).await;
		}

		let challenge = deactivate_challenge(services, base, &user_id, tag).await?;
		let flows: Vec<_> = credential
			.ne(PASSWORD_SENTINEL)
			.then_some(&password)
			.into_iter()
			.chain(bound.map(|_| &sso))
			.collect();

		if challenge["flows"] != json!(flows) {
			return Err!("{localpart}: expected flows {flows:?}, got {}", challenge["flows"]);
		}

		let providers = &challenge["params"]["m.login.sso"]["identity_providers"];
		let expected = bound.map_or(Value::Null, |id| json!([{"id": id}]));

		if *providers != expected {
			return Err!("{localpart}: expected binding {expected}, got {providers}");
		}

		let session = challenge["session"].as_str().unwrap_or_default();
		let stored = services
			.uiaa
			.get_uiaa_session_by_session_id(session)
			.await;

		if stored.is_none_or(|(.., uiaa)| !uiaa.completed.is_empty()) {
			return Err!("{localpart}: expected a stored UIAA session with no stage completed");
		}
	}

	Ok(())
}

async fn seed(services: &Services, user_id: &UserId, sess_id: String, idp_id: &str, link: Link) {
	let user_info = matches!(link, Resolved | Unreadable | Missing).then(|| UserInfo {
		sub: sess_id.clone(),
		..Default::default()
	});

	let session = Session {
		idp_id: Some(idp_id.to_owned()),
		sess_id: Some(sess_id),
		user_id: Some(user_id.to_owned()),
		user_info,
		..Default::default()
	};

	services.oauth.sessions.put(&session).await;

	let stored = &services.db["oauthid_session"];
	let sess_id = session
		.sess_id
		.as_deref()
		.expect("the seeded session's id");

	match link {
		// A reserved CBOR head: the session no longer decodes, yet is not absent.
		| Unreadable => stored.insert(sess_id, [0x1C]),
		| Missing => stored.remove(sess_id),
		| Resolved | Pending => (),
	}
}
