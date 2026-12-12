#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

#[path = "oidc_completion/browser_session.rs"]
mod browser_session;

#[path = "oidc_completion/session_selection.rs"]
mod session_selection;

use std::{
	iter::{once, repeat_n},
	net::TcpListener,
	time::Duration,
};

use futures::{
	StreamExt, TryStreamExt,
	future::{join, join_all, try_join},
	pin_mut, poll,
};
use reqwest::{
	Client, Response, StatusCode, Url,
	header::{HeaderName, HeaderValue, SET_COOKIE},
	redirect::Policy,
};
use serde_json::{Value, from_value, json};
use serde_urlencoded::from_str;
use tokio::task::{JoinSet, consume_budget, coop::has_budget_remaining};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{Config, Result, itertools::Itertools, ruma::UserId, utils::IterStream};
use tuwunel_service::{
	Services,
	oauth::server::AuthRequest,
	users::{LoginTokenPurpose, PASSWORD_SENTINEL, Register},
};

use self::{
	browser_session::browser_session, client::wait_until_ready,
	session_selection::session_selection,
};

struct Case<'a> {
	redirect: &'a str,
	native: bool,
	waived: bool,
	automatic: bool,
}

/// The status and page of each attempt, in order.
type Attempts = Vec<(StatusCode, String)>;

const USERNAME: &str = "oidccompletion";
const PASSWORD: &str = "oidc-completion-test-password";
const REGISTRATION_TOKEN: &str = "oidc-registration-test";
const STATE: &str = "state&<quoted>\"'";

#[test]
fn native_completion_ends_form_navigation() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let args = Args::default_test(&["fresh", "cleanup"])
		.with_loopback_listener(port)
		.with_option("listening=true")
		.with_option("http.ip_source=\"x_real_ip\"")
		.with_option("well_known.client=\"https://localhost\"")
		.with_option("registration.enable=true")
		.with_option(format!("registration.token=\"{REGISTRATION_TOKEN}\""))
		.with_option("authentication.oidc.native_auth=true")
		.with_option("authentication.oidc.require_pkce=false")
		.with_option("authentication.oidc.require_client_approval=true")
		.with_option("authentication.oidc.rc_per_second=0")
		.with_option("authentication.refresh_token.reuse_grace=3600")
		.with_option("rate_limiting.login.account.burst_count=1000")
		.with_option("rate_limiting.login.address.burst_count=1000")
		.with_option("rate_limiting.login.failed.burst_count=3")
		.with_option("rate_limiting.login.failed.per_second=0.000001")
		.with_option(
			"authentication.oidc.registration_allowed_redirect_hosts=[\"trusted.example\",\"127.\
			 0.0.1\"]",
		)
		.with_option("authentication.oidc.approved_redirect_hosts=[\"approved.example\"]");

	let args = [("first", "First SSO"), ("second", "Second SSO")]
		.into_iter()
		.fold(args, with_provider);

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;

	runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://127.0.0.1:{port}");

		drop(listener);

		let exercise = async {
			let outcome = exercise(&services, &base).await;
			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (run, outcome) = join(async_run(&server), exercise).await;

		drop(services);
		async_stop(&server).await?;
		run?;

		outcome
	})
}

fn with_provider(args: Args, (brand, name): (&str, &str)) -> Args {
	let option = |key: &str, value: &str| format!("identity_provider.{brand}.{key}=\"{value}\"");

	args.with_option(option("client_id", &format!("{brand}-idp")))
		.with_option(option("client_secret", "test-secret"))
		.with_option(option("brand", brand))
		.with_option(option("name", name))
		.with_option(option("issuer_url", &format!("https://{brand}.invalid")))
}

async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;

	let user = UserId::parse_with_server_name(USERNAME, services.globals.server_name())?;

	services
		.users
		.full_register(Register {
			user_id: Some(&user),
			password: Some(PASSWORD),
			..Default::default()
		})
		.await?;

	let client = Client::builder()
		.redirect(Policy::none())
		.timeout(Duration::from_secs(10))
		.default_headers(
			once((HeaderName::from_static("x-real-ip"), HeaderValue::from_static("127.0.0.1")))
				.collect(),
		)
		.build()?;

	check_password_limits(services, &client, base).await?;
	check_refusals_alike(services, &client, base).await?;
	check_historical_localpart(services, &client, base).await?;

	check_provider_choices(services, &client, base).await?;
	check_local_resubmission(services, &client, base).await?;
	check_branch_race(services, &client, base).await?;
	check_registration_claim(services, &client, base).await?;
	concurrent_completion_only_once(services, &client, base).await?;
	concurrent_authorization_code_exchange_is_single_use(services, &client, base, &user).await?;
	stale_refusal_burns_token(services, &client, base).await?;
	account_state(services, &client, base, &user).await?;
	session_selection(services, &client, base, &user).await?;
	browser_session(services, base, &user).await?;

	for (redirect, native, waived, automatic) in [
		("https://trusted.example/callback?existing=a%26b", false, true, true),
		("https://untrusted.example/callback?existing=a%26b", false, false, true),
		("https://approved.example/callback?existing=a%26b", false, true, true),
		("http://127.0.0.1:49152/callback?existing=a%26b", true, true, true),
		("https://untrusted.example/universal", true, false, false),
		("io.example.app:/callback", true, false, false),
	] {
		for mode in ["query", "fragment"] {
			let case = Case { redirect, native, waived, automatic };

			complete(services, &client, base, case, mode, &user).await?;
		}
	}

	for action in ["deny", "Approve", ""] {
		let redirect = "https://untrusted.example/denied";
		let registration = json!({ "redirect_uris": [redirect], "application_type": "web" });
		let oidc = services.oauth.get_server()?;
		let registration = oidc
			.register_client(from_value(registration)?)
			.await?;

		let completion = login(&client, base, &registration.client_id, redirect, "query").await?;
		let response = approve(&client, base, &completion, action).await?;

		assert_eq!(response.status(), StatusCode::OK);
		assert!(!response.headers().contains_key("location"));

		let html = response.text().await?;

		assert!(!html.contains("http-equiv=\"refresh\""));
		assert!(!html.contains(redirect));
		assert_eq!(
			client
				.get(completion.as_str())
				.send()
				.await?
				.status(),
			StatusCode::NOT_FOUND
		);

		services
			.users
			.find_from_login_token(
				&parameter(&completion, "loginToken"),
				LoginTokenPurpose::Complete,
			)
			.await
			.expect_err("refused login token was consumed");
	}

	for redirect in
		["https://trusted.example/unavailable", "javascript:alert(1)", "data:text/html,x"]
	{
		let original = "https://trusted.example/unavailable";
		let registration = json!({ "redirect_uris": [original], "application_type": "web" });
		let oidc = services.oauth.get_server()?;
		let registration = oidc
			.register_client(from_value(registration)?)
			.await?;

		let completion = login(&client, base, &registration.client_id, original, "query").await?;
		let req_id = parameter(&completion, "oidc_req_id");
		let request = oidc.peek_auth_request(&req_id).await?;
		let request = AuthRequest {
			client_id: "missing-client-registration".to_owned(),
			redirect_uri: redirect.to_owned(),
			..request
		};

		oidc.store_auth_request(&req_id, &request);

		let response = approve(&client, base, &completion, "approve").await?;

		assert!(response.status().is_client_error() || response.status().is_server_error());
		assert!(!response.headers().contains_key("location"));
		assert!(
			!response
				.text()
				.await?
				.contains("http-equiv=\"refresh\"")
		);

		oidc.peek_auth_request(&req_id)
			.await
			.expect("request survives failed completion");

		let resolved = services
			.users
			.find_from_login_token(
				&parameter(&completion, "loginToken"),
				LoginTokenPurpose::Complete,
			)
			.await?;

		assert_eq!(resolved, user);
	}

	check_password_disabled(services, &client, base).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn check_password_limits(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/limited";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let grant = services
		.oauth
		.get_server()?
		.create_device_grant(&client_id, "openid");

	let missing = Client::builder()
		.redirect(Policy::none())
		.timeout(Duration::from_secs(10))
		.build()?;

	for (context, source) in [
		(("oidc_req_id", req_id.as_str()), "127.0.0.2"),
		(("user_code", grant.user_code.as_str()), "127.0.0.3"),
	] {
		let fields = [context, ("username", USERNAME), ("password", PASSWORD)];
		let wrong = [context, ("username", USERNAME), ("password", "wrong-password")];
		let response = client
			.post(format!("{base}/_tuwunel/oidc/native"))
			.header("x-real-ip", source)
			.form(&wrong)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::FORBIDDEN);

		for _ in 0..2 {
			let response =
				matrix_password(client, base, source, USERNAME, "wrong-password").await?;

			assert_eq!(response.status(), StatusCode::FORBIDDEN);
		}

		let response = matrix_password(client, base, source, USERNAME, PASSWORD).await?;

		assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

		let response = client
			.post(format!("{base}/_tuwunel/oidc/native"))
			.header("x-real-ip", source)
			.form(&fields)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

		let response = post_form(&missing, base, "native", &fields).await?;

		assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

		let response = post_form(client, base, "native", &fields).await?;

		assert_eq!(response.status(), StatusCode::SEE_OTHER);

		let completion = location(&response)?;

		assert_ne!(parameter(&completion, "loginToken"), "");
	}

	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let response =
		submit_registration(&missing, base, &req_id, "no-limiter-address", REGISTRATION_TOKEN)
			.await?;

	assert_eq!(response.status(), StatusCode::SEE_OTHER);

	let user =
		UserId::parse_with_server_name("no-limiter-address", services.globals.server_name())?;

	assert!(services.users.exists(&user).await);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn matrix_password(
	client: &Client,
	base: &str,
	source: &str,
	user: &str,
	password: &str,
) -> Result<Response> {
	let body = json!({
		"type": "m.login.password",
		"identifier": {"type": "m.id.user", "user": user},
		"password": password,
	});

	client
		.post(format!("{base}/_matrix/client/v3/login"))
		.header("x-real-ip", source)
		.json(&body)
		.send()
		.await
		.map_err(Into::into)
}

/// A refused password gets the same login page and uses up the same allowance
/// whatever account, if any, the name belongs to.
///
/// Each kind posts from its own address, so each has its own allowance.
#[tracing::instrument(level = "debug", skip_all)]
async fn check_refusals_alike(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/refused";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let server_name = services.globals.server_name();
	let deactivated = UserId::parse_with_server_name("refused-deactivated", server_name)?;
	let provider = UserId::parse_with_server_name("refused-provider", server_name)?;

	services
		.users
		.create(&deactivated, Some(PASSWORD), None)
		.await?;

	services
		.users
		.deactivate_account(&deactivated)
		.await?;

	services
		.users
		.create(&provider, Some(PASSWORD_SENTINEL), Some("sso"))
		.await?;

	let kinds = [
		("refused-nobody", "wrong-password", "127.0.0.20"),
		(USERNAME, "wrong-password", "127.0.0.21"),
		(deactivated.localpart(), PASSWORD, "127.0.0.22"),
		(provider.localpart(), PASSWORD, "127.0.0.23"),
	];

	let limit = &services.config.rate_limiting.login.failed;
	let burst = limit.burst_count;
	let pages = kinds.map(|(username, password, source)| {
		let fields =
			[("oidc_req_id", req_id.as_str()), ("username", username), ("password", password)];

		(0..=burst)
			.stream()
			.then(move |_| native_attempt(client, base, source, fields))
			.try_collect()
	});

	let pages: Vec<Attempts> = join_all(pages).await.into_iter().try_collect()?;
	let unknown = pages
		.first()
		.map(Vec::as_slice)
		.unwrap_or_default();

	let statuses = unknown.iter().map(|(status, _)| *status);
	let expected = repeat_n(StatusCode::FORBIDDEN, burst.try_into()?)
		.chain(once(StatusCode::TOO_MANY_REQUESTS));

	assert!(pages.iter().all_equal(), "login page refusals differ by account: {pages:#?}");
	assert!(statuses.eq(expected), "unexpected login page refusals: {unknown:#?}");
	assert!(
		unknown
			.iter()
			.filter(|(status, _)| *status == StatusCode::FORBIDDEN)
			.all(|(_, page)| page.contains("Invalid username or password")),
		"a refusal did not name the credentials"
	);

	Ok(())
}

/// A historical localpart starting with `@`, typed in another case, still signs
/// in on the login page and on `/login`.
///
/// Both sign in to the account as stored, under its lowercase localpart.
#[tracing::instrument(level = "debug", skip_all)]
async fn check_historical_localpart(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/historical";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let server_name = services.globals.server_name();
	let historical = UserId::parse(format!("@@historical:{server_name}"))?;

	services
		.users
		.create(&historical, Some(PASSWORD), None)
		.await?;

	let typed = format!("@@Historical:{server_name}");
	let fields = [
		("oidc_req_id", req_id.as_str()),
		("username", typed.as_str()),
		("password", PASSWORD),
	];

	let response = post_form(client, base, "native", &fields).await?;

	assert_eq!(response.status(), StatusCode::SEE_OTHER, "{typed} did not sign in");

	let response = matrix_password(client, base, "127.0.0.24", &typed, PASSWORD).await?;
	let status = response.status();
	let login: Value = response.json().await?;

	assert_eq!(status, StatusCode::OK, "{typed} did not sign in on /login: {login}");
	assert_eq!(login["user_id"], historical.as_str(), "{typed} signed in to another account");

	Ok(())
}

async fn native_attempt(
	client: &Client,
	base: &str,
	source: &str,
	fields: [(&str, &str); 3],
) -> Result<(StatusCode, String)> {
	let response = client
		.post(format!("{base}/_tuwunel/oidc/native"))
		.header("x-real-ip", source)
		.form(&fields)
		.send()
		.await?;

	let status = response.status();
	let page = response.text().await?;

	Ok((status, page))
}

async fn concurrent_authorization_code_exchange_is_single_use(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let redirect = "https://trusted.example/code-once";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let request = peek_request(services, &req_id).await?;
	let oauth = services.oauth.clone();
	let code = oauth
		.get_server()?
		.create_auth_code(&request, user.to_owned());

	let mut tasks = JoinSet::new();

	tasks.spawn_on(
		async move {
			let oidc = oauth.get_server()?;
			let exchange = || oidc.exchange_auth_code(&code, &client_id, redirect, None, false);
			let first = exchange();
			let second = exchange();

			pin_mut!(first, second);

			// Exhaust the task budget so cached reads yield before consuming the code.
			while has_budget_remaining() {
				consume_budget().await;
			}

			assert!(poll!(first.as_mut()).is_pending());
			assert!(poll!(second.as_mut()).is_pending());

			let (first, second) = join(first, second).await;

			assert_ne!(first.is_ok(), second.is_ok(), "exactly one exchange succeeds");
			exchange()
				.await
				.expect_err("authorization code is single use");

			Ok(())
		},
		services.server.runtime(),
	);

	tasks.join_next().await.expect("exchange task")?
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account_state(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let redirect = "https://trusted.example/account-state";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;

	services.users.set_locked(user, user);

	let wrong = [("oidc_req_id", req_id.as_str()), ("username", USERNAME), ("password", "wrong")];
	let response = post_form(client, base, "native", &wrong).await?;

	account_error(response, StatusCode::FORBIDDEN, "Invalid username or password").await?;

	let response = submit_password(client, base, &req_id).await?;

	account_error(response, StatusCode::UNAUTHORIZED, "This account has been locked").await?;

	services.users.clear_locked(user);

	let completion = login(client, base, &client_id, redirect, "query").await?;

	services.users.set_locked(user, user);

	let response = approve(client, base, &completion, "approve").await?;

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
	services.users.clear_locked(user);
	device_account_state(services, client, base, user, &client_id).await?;

	let code = account_code(client, base, &client_id, redirect).await?;

	services.users.set_locked(user, user);

	let response = exchange(client, base, &client_id, redirect, &code).await?;

	invalid_grant(response).await?;
	services.users.clear_locked(user);
	services.users.set_suspended(user, user);

	let code = account_code(client, base, &client_id, redirect).await?;
	let response = exchange(client, base, &client_id, redirect, &code).await?;
	let tokens: Value = response.error_for_status()?.json().await?;
	let refresh = tokens["refresh_token"]
		.as_str()
		.expect("refresh token");

	services.users.set_locked(user, user);

	let fields = [("grant_type", "refresh_token"), ("refresh_token", refresh)];
	let response = post_form(client, base, "token", &fields).await?;
	let rotated: Value = response.error_for_status()?.json().await?;
	let response = client
		.get(format!("{base}/_matrix/client/v3/account/whoami"))
		.bearer_auth(
			rotated["access_token"]
				.as_str()
				.expect("access token"),
		)
		.send()
		.await?;

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

	let error: Value = response.json().await?;

	assert_eq!(error["errcode"], "M_USER_LOCKED");
	assert_eq!(error["soft_logout"], true);

	let replay = post_form(client, base, "token", &fields).await?;

	assert_eq!(replay.status(), StatusCode::OK);
	services.users.clear_locked(user);
	services.users.clear_suspended(user);

	let completion = login(client, base, &client_id, redirect, "query").await?;

	// Preserve refresh rows to exercise the gate independently of device removal.
	services.users.set_password(user, None).await?;

	let response = approve(client, base, &completion, "approve").await?;

	account_error(response, StatusCode::FORBIDDEN, "This user has been deactivated").await?;

	let current = rotated["refresh_token"]
		.as_str()
		.expect("rotated refresh token");

	let current_fields = [("grant_type", "refresh_token"), ("refresh_token", current)];

	invalid_grant(post_form(client, base, "token", &current_fields).await?).await?;
	invalid_grant(post_form(client, base, "token", &fields).await?).await?;
	services
		.users
		.set_password(user, Some(PASSWORD))
		.await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account_error(response: Response, status: StatusCode, message: &str) -> Result {
	assert_eq!(response.status(), status);
	assert!(response.text().await?.contains(message));

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn device_account_state(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
	client_id: &str,
) -> Result {
	let grant = services
		.oauth
		.get_server()?
		.create_device_grant(client_id, "openid");

	let token = "account-state-device-login";
	let fields = [
		("user_code", grant.user_code.as_str()),
		("loginToken", token),
		("action", "approve"),
	];

	let _expires_in = services
		.users
		.create_login_token(user, token, LoginTokenPurpose::Device);

	services.users.set_locked(user, user);

	let response = post_form(client, base, "device_callback", &fields).await?;

	account_error(response, StatusCode::UNAUTHORIZED, "This account has been locked").await?;

	services.users.clear_locked(user);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn account_code(
	client: &Client,
	base: &str,
	client_id: &str,
	redirect: &str,
) -> Result<String> {
	let completion = login(client, base, client_id, redirect, "query").await?;
	let response = approve(client, base, &completion, "approve").await?;
	let html = response.error_for_status()?.text().await?;
	let destination = html
		.split("href=\"")
		.filter_map(|part| part.split('"').next())
		.find(|candidate| candidate.starts_with(redirect))
		.expect("callback link");

	let destination = Url::parse(&destination.replace("&amp;", "&"))?;

	Ok(parameter(&destination, "code"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exchange(
	client: &Client,
	base: &str,
	client_id: &str,
	redirect: &str,
	code: &str,
) -> Result<Response> {
	let fields = [
		("grant_type", "authorization_code"),
		("client_id", client_id),
		("redirect_uri", redirect),
		("code", code),
	];

	post_form(client, base, "token", &fields).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn invalid_grant(response: Response) -> Result {
	assert_eq!(response.status(), StatusCode::BAD_REQUEST);

	let body: Value = response.json().await?;

	assert_eq!(body["error"], "invalid_grant");

	Ok(())
}

async fn check_provider_choices(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/callback";
	let client_id = register_client(services, redirect).await?;

	for (provider, other_provider) in [("first-idp", "second-idp"), ("second-idp", "first-idp")] {
		let req_id = new_native_request(client, base, &client_id, redirect).await?;
		let html = native_page(client, base, &req_id).await?;

		assert!(html.contains("First SSO"));
		assert!(html.contains("Second SSO"));
		assert!(html.contains(r#"name="password""#));

		let selection = select_provider(client, base, &req_id, provider)
			.await?
			.error_for_status()?;

		let sso_url = location(&selection)?;

		assert!(sso_url.path().ends_with(provider));

		let callback = Url::parse(&parameter(&sso_url, "redirectUrl"))?;
		let selected_req_id = parameter(&callback, "oidc_req_id");

		assert_eq!(selected_req_id, req_id);

		let selected = peek_request(services, &req_id).await?;

		assert_eq!(selected.idp_id.as_deref(), Some(provider));
		assert!(!selected.local_auth_selected);
		assert_eq!(selected.redirect_uri, redirect);

		let repeated = select_provider(client, base, &req_id, provider).await?;

		assert!(
			repeated.status().is_redirection(),
			"repeating the chosen provider still redirects"
		);

		let second_selection = select_provider(client, base, &req_id, other_provider).await?;

		assert!(second_selection.status().is_client_error());

		let password_attempt = submit_password(client, base, &req_id).await?;

		assert_eq!(password_attempt.status(), StatusCode::FORBIDDEN);

		let returned = native_page(client, base, &req_id).await?;

		assert!(returned.contains(&format!("idp_id={provider}")));
		assert!(!returned.contains(&format!("idp_id={other_provider}")));
		assert!(!returned.contains(r#"name="password""#));
	}

	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let first = select_provider(client, base, &req_id, "first-idp");
	let second = select_provider(client, base, &req_id, "second-idp");
	let (first, second) = try_join(first, second).await?;
	let statuses = [first.status(), second.status()];
	let selected = statuses
		.iter()
		.copied()
		.filter(StatusCode::is_redirection)
		.count();

	assert_eq!(selected, 1, "only one concurrent provider selection may succeed");
	assert!(statuses.iter().any(StatusCode::is_client_error));

	Ok(())
}

async fn register_client(services: &Services, redirect: &str) -> Result<String> {
	let registration = json!({ "redirect_uris": [redirect] });

	services
		.oauth
		.get_server()?
		.register_client(from_value(registration)?)
		.await
		.map(|registration| registration.client_id)
}

async fn new_native_request(
	client: &Client,
	base: &str,
	client_id: &str,
	redirect: &str,
) -> Result<String> {
	let response = client
		.get(format!("{base}/_tuwunel/oidc/authorize"))
		.query(&[
			("client_id", client_id),
			("redirect_uri", redirect),
			("response_type", "code"),
			("scope", "openid"),
		])
		.send()
		.await?
		.error_for_status()?;

	let native = location(&response)?;

	assert_eq!(native.path(), "/_tuwunel/oidc/native");

	Ok(parameter(&native, "oidc_req_id"))
}

async fn native_page(client: &Client, base: &str, req_id: &str) -> Result<String> {
	client
		.get(format!("{base}/_tuwunel/oidc/native"))
		.query(&[("oidc_req_id", req_id)])
		.send()
		.await?
		.error_for_status()?
		.text()
		.await
		.map_err(Into::into)
}

async fn select_provider(
	client: &Client,
	base: &str,
	req_id: &str,
	provider: &str,
) -> Result<Response> {
	client
		.get(format!("{base}/_tuwunel/oidc/native"))
		.query(&[("oidc_req_id", req_id), ("idp_id", provider)])
		.send()
		.await
		.map_err(Into::into)
}

fn location(response: &Response) -> Result<Url> {
	let location = response.headers()["location"]
		.to_str()
		.expect("location header");

	Url::parse(location).map_err(Into::into)
}

async fn peek_request(services: &Services, req_id: &str) -> Result<AuthRequest> {
	services
		.oauth
		.get_server()?
		.peek_auth_request(req_id)
		.await
}

async fn submit_password(client: &Client, base: &str, req_id: &str) -> Result<Response> {
	let fields = [("oidc_req_id", req_id), ("username", USERNAME), ("password", PASSWORD)];

	post_form(client, base, "native", &fields).await
}

async fn post_form(
	client: &Client,
	base: &str,
	route: &str,
	fields: &[(&str, &str)],
) -> Result<Response> {
	client
		.post(format!("{base}/_tuwunel/oidc/{route}"))
		.form(fields)
		.send()
		.await
		.map_err(Into::into)
}

async fn check_local_resubmission(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/resubmission";
	let client_id = register_client(services, redirect).await?;
	let completion = login(client, base, &client_id, redirect, "query").await?;
	let req_id = parameter(&completion, "oidc_req_id");
	let local = peek_request(services, &req_id).await?;

	assert!(local.local_auth_selected);
	assert!(local.idp_id.is_none());

	let resubmitted = submit_password(client, base, &req_id).await?;

	assert_eq!(
		resubmitted.status(),
		StatusCode::SEE_OTHER,
		"a resubmitted local form still completes"
	);

	assert!(
		resubmitted.headers().contains_key(SET_COOKIE),
		"a local sign-in starts a browser session"
	);

	let late_selection = select_provider(client, base, &req_id, "first-idp").await?;

	assert!(late_selection.status().is_client_error());

	Ok(())
}

async fn check_branch_race(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/race";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let password_attempt = submit_password(client, base, &req_id);
	let selection = select_provider(client, base, &req_id, "first-idp");
	let (password_attempt, selection) = try_join(password_attempt, selection).await?;

	assert_ne!(
		password_attempt.status().is_redirection(),
		selection.status().is_redirection(),
		"password and provider branches cannot both succeed",
	);

	Ok(())
}

async fn check_registration_claim(services: &Services, client: &Client, base: &str) -> Result {
	let redirect = "https://trusted.example/registration";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let server_name = services.globals.server_name();
	let username = "oidcregistration";
	let user = UserId::parse_with_server_name(username, server_name)?;
	let rejected = submit_registration(client, base, &req_id, username, "invalid-token").await?;

	assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
	assert!(!services.users.exists(&user).await);

	let pending = peek_request(services, &req_id).await?;

	assert!(!pending.local_auth_selected);
	assert!(pending.idp_id.is_none());

	let registered =
		submit_registration(client, base, &req_id, username, REGISTRATION_TOKEN).await?;

	assert_eq!(registered.status(), StatusCode::SEE_OTHER);
	assert!(
		registered.headers().contains_key(SET_COOKIE),
		"a native registration starts a browser session"
	);

	assert!(services.users.exists(&user).await);

	let claimed = peek_request(services, &req_id).await?;

	assert!(claimed.local_auth_selected);
	assert!(claimed.idp_id.is_none());

	let late_selection = select_provider(client, base, &req_id, "first-idp").await?;

	assert!(late_selection.status().is_client_error());

	let race_req_id = new_native_request(client, base, &client_id, redirect).await?;
	let race_username = "oidcregistrationrace";
	let race_user = UserId::parse_with_server_name(race_username, server_name)?;
	let registration =
		submit_registration(client, base, &race_req_id, race_username, REGISTRATION_TOKEN);

	let selection = select_provider(client, base, &race_req_id, "first-idp");
	let (registration, selection) = try_join(registration, selection).await?;

	assert_ne!(registration.status().is_redirection(), selection.status().is_redirection());

	let created = services.users.exists(&race_user).await;

	assert_eq!(
		created,
		registration.status() == StatusCode::SEE_OTHER,
		"a rejected registration must not create an account",
	);

	Ok(())
}

async fn submit_registration(
	client: &Client,
	base: &str,
	req_id: &str,
	username: &str,
	token: &str,
) -> Result<Response> {
	let fields = [
		("oidc_req_id", req_id),
		("mode", "register"),
		("username", username),
		("password", PASSWORD),
		("registration_token", token),
	];

	post_form(client, base, "native", &fields).await
}

async fn concurrent_completion_only_once(
	services: &Services,
	client: &Client,
	base: &str,
) -> Result {
	let redirect = "https://trusted.example/one-shot";
	let client_id = register_client(services, redirect).await?;
	let completion = login(client, base, &client_id, redirect, "query").await?;
	let fetch = || client.get(completion.as_str()).send();
	let (first, second) = try_join(fetch(), fetch()).await?;
	let statuses = [first.status(), second.status()];
	let minted = statuses
		.iter()
		.filter(|status| **status == StatusCode::OK)
		.count();

	assert_eq!(minted, 1, "only one concurrent completion may mint a code");
	assert!(statuses.contains(&StatusCode::NOT_FOUND));

	Ok(())
}

async fn stale_refusal_burns_token(services: &Services, client: &Client, base: &str) -> Result {
	let user = UserId::parse_with_server_name(USERNAME, services.globals.server_name())?;
	let token = "oidc-stale-refusal-token";
	let fields = [("oidc_req_id", "stale"), ("loginToken", token), ("action", "deny")];

	_ = services
		.users
		.create_login_token(&user, token, LoginTokenPurpose::Complete);

	let refused = post_form(client, base, "_complete", &fields).await?;
	let burned = services
		.users
		.peek_login_token(token, LoginTokenPurpose::Complete)
		.await
		.is_err();

	assert_eq!(refused.status(), StatusCode::OK);
	assert!(burned, "a refusal burns the login token even when the request is gone");

	Ok(())
}

async fn complete(
	services: &Services,
	client: &Client,
	base: &str,
	Case { redirect, native, waived, automatic }: Case<'_>,
	mode: &str,
	user: &UserId,
) -> Result {
	let registered_redirect = match redirect {
		| "http://127.0.0.1:49152/callback?existing=a%26b" =>
			"http://127.0.0.1/callback?existing=a%26b",
		| _ => redirect,
	};

	let registration = json!({
		"redirect_uris": [registered_redirect],
		"application_type": if native { "native" } else { "web" },
		"client_name": "{redirect}<script>bad()</script>",
		"client_uri": "https://metadata.invalid/not-a-callback",
	});

	let oidc = services.oauth.get_server()?;
	let registration = oidc
		.register_client(from_value(registration)?)
		.await?;

	let client_id = &registration.client_id;
	let completion = login(client, base, client_id, redirect, mode).await?;
	let response = client.get(completion.as_str()).send().await?;
	let response = if waived {
		response
	} else {
		let html = response.error_for_status()?.text().await?;

		assert!(html.contains("value=\"approve\""));
		assert!(!html.contains("http-equiv=\"refresh\""));

		approve(client, base, &completion, "approve").await?
	};

	assert_eq!(response.status(), StatusCode::OK);
	assert!(!response.headers().contains_key("location"));
	assert_eq!(response.headers()["cache-control"], "no-store");
	assert_eq!(response.headers()["referrer-policy"], "no-referrer");
	assert!(
		response.headers()["content-security-policy"]
			.to_str()
			.expect("CSP header text")
			.contains("form-action 'self'")
	);

	let html = response.text().await?;

	assert_eq!(html.contains("http-equiv=\"refresh\""), automatic);
	assert!(!html.contains("<script"));
	assert!(!html.contains(PASSWORD));
	assert!(!html.contains("metadata.invalid"));

	let destination = html
		.split("href=\"")
		.find_map(|part| {
			let candidate = part.split('"').next()?;

			candidate
				.starts_with(redirect.split('?').next()?)
				.then_some(candidate)
		})
		.expect("callback link");

	if automatic {
		assert!(html.contains(&format!("content=\"0; URL={destination}\"")));
		assert!(!html.contains("stylesheet"));
	} else {
		assert!(html.contains("auth-card auth-complete"));
		assert!(html.contains("Finish signing in"));
	}

	let destination = Url::parse(&destination.replace("&amp;", "&"))?;
	let registered = Url::parse(redirect)?;

	assert_eq!(destination.scheme(), registered.scheme());
	assert_eq!(destination.host_str(), registered.host_str());
	assert_eq!(destination.port(), registered.port());
	assert_eq!(destination.path(), registered.path());

	match mode {
		| "fragment" => assert_eq!(destination.query(), registered.query()),
		| _ if registered.query().is_some() => assert!(
			destination
				.query_pairs()
				.any(|(key, value)| key == "existing" && value == "a&b")
		),
		| _ => {},
	}

	let pairs = match mode {
		| "fragment" => destination.fragment().expect("fragment response"),
		| _ => destination.query().expect("query response"),
	};

	let pairs: Vec<(String, String)> = from_str(pairs)?;
	let code = pairs
		.iter()
		.find(|(key, _)| key == "code")
		.expect("code")
		.1
		.as_str();

	assert!(
		pairs
			.iter()
			.any(|(key, value)| key == "state" && value == STATE)
	);

	assert!(!html.contains(&parameter(&completion, "loginToken")));

	let session = oidc
		.exchange_auth_code(code, client_id, redirect, None, false)
		.await?;

	assert_eq!(session.user_id.as_str(), user.as_str());
	oidc.exchange_auth_code(code, client_id, redirect, None, false)
		.await
		.expect_err("authorization code is single use");

	assert_eq!(
		client
			.get(completion.as_str())
			.send()
			.await?
			.status(),
		StatusCode::NOT_FOUND
	);

	services
		.users
		.find_from_login_token(&parameter(&completion, "loginToken"), LoginTokenPurpose::Complete)
		.await
		.expect_err("completed login token was consumed");

	Ok(())
}

async fn login(
	client: &Client,
	base: &str,
	client_id: &str,
	redirect: &str,
	mode: &str,
) -> Result<Url> {
	let response = client
		.get(format!("{base}/_tuwunel/oidc/authorize"))
		.query(&[
			("client_id", client_id),
			("redirect_uri", redirect),
			("response_type", "code"),
			("scope", "openid urn:matrix:org.matrix.msc2967.client:api:*"),
			("state", STATE),
			("response_mode", mode),
		])
		.send()
		.await?
		.error_for_status()?;

	let native = location(&response)?;
	let req_id = parameter(&native, "oidc_req_id");
	let response = submit_password(client, base, &req_id).await?;

	assert_eq!(response.status(), StatusCode::SEE_OTHER);

	let completion = location(&response)?;

	let completion = Url::parse(&format!(
		"{base}{}?{}",
		completion.path(),
		completion.query().expect("completion query")
	))?;

	Ok(completion)
}

async fn approve(
	client: &Client,
	base: &str,
	completion: &Url,
	action: &str,
) -> Result<Response> {
	let req_id = parameter(completion, "oidc_req_id");
	let token = parameter(completion, "loginToken");
	let fields = [("oidc_req_id", req_id.as_str()), ("loginToken", &token), ("action", action)];

	post_form(client, base, "_complete", &fields).await
}

/// Checks that disabling password login closes every password sign-in and
/// sign-up route.
///
/// The native page then offers only the providers, the metadata stops
/// advertising `create`, and guest registration still works. The original
/// configuration is restored afterwards.
#[tracing::instrument(level = "debug", skip_all)]
async fn check_password_disabled(services: &Services, client: &Client, base: &str) -> Result {
	let original = Config::clone(&services.server.config);

	assert!(offers_create(client, base).await?);

	services
		.config
		.replace(passwordless_with_guests(original.clone()))?;

	assert!(!offers_create(client, base).await?);

	let redirect = "https://trusted.example/passwordless";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let html = native_page(client, base, &req_id).await?;

	assert!(html.contains("First SSO"));
	assert!(!html.contains(r#"name="password""#));
	assert!(!html.contains("view=register"));

	let response = submit_password(client, base, &req_id).await?;

	account_error(response, StatusCode::FORBIDDEN, "Password login is disabled").await?;

	let response = matrix_password(client, base, "127.0.0.4", USERNAME, PASSWORD).await?;

	account_error(response, StatusCode::BAD_REQUEST, "unsupported login type").await?;

	let username = "passwordlessregistration";
	let user = UserId::parse_with_server_name(username, services.globals.server_name())?;
	let response =
		submit_registration(client, base, &req_id, username, REGISTRATION_TOKEN).await?;

	account_error(response, StatusCode::FORBIDDEN, "Registration is disabled").await?;

	let body = json!({ "username": username, "password": PASSWORD });
	let response = matrix_register(client, base, "user", &body).await?;

	account_error(response, StatusCode::FORBIDDEN, "Password registration has been disabled")
		.await?;

	assert!(!services.users.exists(&user).await);

	let response = matrix_register(client, base, "guest", &json!({})).await?;

	assert_eq!(response.status(), StatusCode::OK);

	services.config.replace(original)?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn offers_create(client: &Client, base: &str) -> Result<bool> {
	let metadata: Value = client
		.get(format!("{base}/_matrix/client/v1/auth_metadata"))
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;

	let create = metadata["prompt_values_supported"]
		.as_array()
		.is_some_and(|prompts| prompts.iter().any(|prompt| prompt == "create"));

	Ok(create)
}

fn passwordless_with_guests(mut config: Config) -> Config {
	config.authentication.login.with_password = false;
	config.registration.guests.enable = true;
	config
}

#[tracing::instrument(level = "debug", skip_all)]
async fn matrix_register(
	client: &Client,
	base: &str,
	kind: &str,
	body: &Value,
) -> Result<Response> {
	client
		.post(format!("{base}/_matrix/client/v3/register"))
		.query(&[("kind", kind)])
		.json(body)
		.send()
		.await
		.map_err(Into::into)
}

fn parameter(url: &Url, name: &str) -> String {
	url.query_pairs()
		.find(|(key, _)| key == name)
		.expect("query parameter")
		.1
		.into_owned()
}
