#![cfg(test)]
#![cfg(feature = "ldap")]

use std::fmt::Display;

use reqwest::StatusCode;
use serde_json::json;
use tuwunel_core::{
	Err, Result,
	ruma::{MilliSecondsSinceUnixEpoch, OwnedUserId, UserId, thirdparty::Medium},
};
use tuwunel_service::Services;

use self::{
	directory::{Directory, LISTED, PASSWORD as DIRECTORY_PASSWORD},
	fixture::boot,
	login::{expect_error, expect_signed_in, login, password_login},
};

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;
#[path = "fixture/directory.rs"]
mod directory;
mod fixture;
#[path = "fixture/login.rs"]
mod login;

const PASSWORD: &str = "local-secret";
const WRONG_PASSWORD: &str = "wrong-guess";
const FORBIDDEN: &str = "M_FORBIDDEN";
const LIMITED: &str = "M_LIMIT_EXCEEDED";

/// The failed-attempt burst for one account and address.
///
/// A loopback peer has no address budget, so this is the limit the attempts
/// meet first; three leaves room for a sign-in between wrong passwords.
const BURST: u32 = 3;

/// A password sign-in through LDAP takes the login limits.
///
/// Each attempt takes its failed-attempt token before the directory is
/// contacted, a successful bind returns it, and a name the directory does not
/// find is checked locally under that same token. The requests come from a
/// loopback peer, which has no address budget, so only the failed-attempt
/// and successful-sign-in limits apply.
#[test]
#[tracing::instrument(level = "debug")]
fn ldap_sign_in_takes_the_login_limits() -> Result {
	let directory = Directory::start()?;
	let uri = directory.uri_option();
	let burst = format!("rate_limiting.login.failed.burst_count={BURST}");
	let common = [
		"logging.global_default=false",
		"ldap.enable=true",
		&uri,
		&burst,
		"rate_limiting.login.failed.per_second=0.000001",
		"authentication.argon2.m_cost=64",
		"authentication.argon2.t_cost=1",
	];

	// Every name binds directly, so none falls back to a local password.
	let bind_dn = ["ldap.bind_dn=\"uid={username},ou=people,dc=example,dc=org\""];

	boot("ldap-login-bind", common.into_iter().chain(bind_dn), async |services, base| {
		direct_bind(services, base, &directory).await
	})?;

	// Only the listed name is found; the others fall back to a local password.
	boot("ldap-login-search", common, async |services, base| {
		search(services, base, &directory).await
	})
}

#[tracing::instrument(level = "debug", skip(services, directory))]
async fn direct_bind(services: &Services, base: &str, directory: &Directory) -> Result {
	let owner = local_user(services, "owner")?;
	let migrated = local_user(services, "migrated")?;
	let guessed = local_user(services, "guessed")?;

	// An account that had a local password first signs in with the directory's.
	services
		.users
		.create(&migrated, Some(PASSWORD), None)
		.await?;

	signs_in_inside_the_burst(services, base, &owner, DIRECTORY_PASSWORD).await?;
	signs_in_inside_the_burst(services, base, &migrated, DIRECTORY_PASSWORD).await?;
	limited_past_the_burst(services, base, directory, &guessed).await
}

#[tracing::instrument(level = "debug", skip(services, directory))]
async fn search(services: &Services, base: &str, directory: &Directory) -> Result {
	let nobody = local_user(services, "nobody")?;
	let local = local_user(services, "local")?;
	let listed = local_user(services, LISTED)?;

	for user_id in [&local, &listed] {
		services
			.users
			.create(user_id, Some(PASSWORD), None)
			.await?;
	}

	limited_past_the_burst(services, base, directory, &nobody).await?;
	address_reaches_the_directory(services, base, directory, &listed).await?;
	signs_in_inside_the_burst(services, base, &local, PASSWORD).await?;
	signs_in_inside_the_burst(services, base, &listed, DIRECTORY_PASSWORD).await
}

/// A bound email address is looked up as its user, and any other not at all.
///
/// The stand-in counts its connections, so an unknown address must open none.
#[tracing::instrument(level = "debug", skip(services, directory))]
async fn address_reaches_the_directory(
	services: &Services,
	base: &str,
	directory: &Directory,
	listed: &UserId,
) -> Result {
	let now = MilliSecondsSinceUnixEpoch::now();
	let sign_in = async |address: &str| {
		let identifier =
			json!({"type": "m.id.thirdparty", "medium": "email", "address": address});

		let body = json!({
			"type": "m.login.password",
			"identifier": identifier,
			"password": DIRECTORY_PASSWORD,
		});

		login(services, base, &body).await
	};

	services
		.threepid
		.put_binding(listed, "listed@example.test", Medium::Email, now, now)
		.await?;

	let connections = directory.connections();
	let (status, body) = sign_in("unknown@example.test").await?;

	expect_error("an unknown address", status, &body, StatusCode::FORBIDDEN, FORBIDDEN)?;
	assert_eq!(directory.connections(), connections, "no lookup for an unknown address");

	let (status, body) = sign_in("listed@example.test").await?;

	expect_signed_in("a bound address", status, &body)?;
	assert!(directory.connections() > connections, "the directory checks the password");
	assert_eq!(body["user_id"], listed.as_str());

	Ok(())
}

fn local_user(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	Ok(UserId::parse_with_server_name(localpart, services.globals.server_name())?)
}

/// A sign-in after all but one of the burst still leaves one wrong password.
///
/// It returns its own token, so the next wrong password is refused as wrong,
/// not limited.
#[tracing::instrument(level = "debug", skip(services))]
async fn signs_in_inside_the_burst(
	services: &Services,
	base: &str,
	user_id: &UserId,
	password: &str,
) -> Result {
	for attempt in 1..BURST {
		refused_as_wrong(services, base, user_id, format!("wrong password {attempt}")).await?;
	}

	let (status, body) = password_login(services, base, user_id, password).await?;

	expect_signed_in("the password inside the burst", status, &body)?;
	refused_as_wrong(services, base, user_id, "a wrong password after it").await
}

/// Wrong passwords use up the burst, one directory connection each.
///
/// Past it, any password is refused before the directory is contacted.
#[tracing::instrument(level = "debug", skip(services, directory))]
async fn limited_past_the_burst(
	services: &Services,
	base: &str,
	directory: &Directory,
	user_id: &UserId,
) -> Result {
	for attempt in 0..BURST {
		let connections = directory.connections();
		let context = format!("wrong password {attempt}");

		refused_as_wrong(services, base, user_id, &context).await?;
		expect_connections(context, directory, connections.saturating_add(1))?;
	}

	for password in [WRONG_PASSWORD, DIRECTORY_PASSWORD] {
		let connections = directory.connections();
		let (status, body) = password_login(services, base, user_id, password).await?;
		let context = format_args!("{password:?} past the burst");

		expect_error(context, status, &body, StatusCode::TOO_MANY_REQUESTS, LIMITED)?;
		expect_connections(context, directory, connections)?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(services, context))]
async fn refused_as_wrong<Context>(
	services: &Services,
	base: &str,
	user_id: &UserId,
	context: Context,
) -> Result
where
	Context: Display + Send,
{
	let (status, body) = password_login(services, base, user_id, WRONG_PASSWORD).await?;

	expect_error(context, status, &body, StatusCode::FORBIDDEN, FORBIDDEN)
}

fn expect_connections<Context>(context: Context, directory: &Directory, expected: usize) -> Result
where
	Context: Display,
{
	let connections = directory.connections();

	if connections != expected {
		return Err!("{context}: expected {expected} directory connections, got {connections}");
	}

	Ok(())
}
