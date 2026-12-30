//! Validates configuration before startup and reload.
//!
//! Checks reject invalid combinations while emitting warnings for deprecated or
//! risky values. Reload validation also prevents runtime changes to fixed
//! identity and network fields.

use std::{
	env::consts::OS,
	fmt,
	fs::read_to_string,
	net::{IpAddr, SocketAddr},
	path::Path,
	time::Duration,
};

use argon2::Error as Argon2Error;
use either::Either;
use http::HeaderValue;
use itertools::Itertools;
use regex::RegexSet;
use ruma::{
	api::client::{discovery::discover_support::ContactRole, rtc::RtcTransport},
	serde::JsonObject,
};
use serde_json::Value as JsonValue;
use url::Url;

use super::{
	DEPRECATED_KEYS, IdentityProvider, KNOWN_KEYS, SmtpConfig,
	turn::{Provider, Turn},
	well_known::is_publishable_key,
};
use crate::{
	Config, Err, Result, debug, debug_info, err, error, info,
	utils::{
		BoolExt, is_secret_set,
		string::{
			equals_any, is_namespaced_id, is_opaque_id, is_registration_token, to_opaque_id,
		},
		sys::storage::{Filesystem, filesystem_from_path},
		time::timepoint_from_now,
		url::is_https_url,
	},
	warn,
};

/// Slots either thumbnail concurrency knob may ask for.
///
/// The ceiling is an operator sanity bound rather than a limit of the semaphore
/// beneath it, which accepts far more: a figure this large is a typo more often
/// than an intention, and no host has the cores to spend it.
const MAX_THUMBNAIL_CONCURRENCY: usize = 1024;

/// Performs check() with additional checks specific to reloading old config
/// with new config.
pub fn reload(old: &Config, new: &Config) -> Result {
	check(new)?;

	if new.server_name != old.server_name {
		return Err!(Config(
			"server_name",
			"You can't change the server's name from {:?}.",
			old.server_name
		));
	}

	if new.http.ip_source != old.http.ip_source {
		return Err!(Config(
			"http.ip_source",
			"http.ip_source cannot be changed at runtime; restart the server to apply this \
			 change."
		));
	}

	if new.storage_provider != old.storage_provider {
		return Err!(Config(
			"storage_provider",
			"Storage providers cannot be changed at runtime; restart the server to apply this \
			 change."
		));
	}

	if new.livekit.settings() != old.livekit.settings() {
		return Err!(Config(
			"livekit",
			"LiveKit settings cannot be changed at runtime; restart the server to apply this \
			 change."
		));
	}

	if new.smtp.connection_uri != old.smtp.connection_uri || new.smtp.sender != old.smtp.sender {
		return Err!(Config(
			"smtp",
			"The SMTP relay and sender cannot be changed at runtime; restart the server to \
			 apply this change."
		));
	}

	let old = &old.telemetry.sentry;
	let new = &new.telemetry.sentry;

	if new.enable != old.enable
		|| new.endpoint != old.endpoint
		|| new.send_server_name != old.send_server_name
		|| new.traces_sample_rate.to_bits() != old.traces_sample_rate.to_bits()
		|| new.attach_stacktrace != old.attach_stacktrace
		|| new.send_panic != old.send_panic
		|| new.send_error != old.send_error
		|| new.filter != old.filter
	{
		return Err!(Config(
			"telemetry.sentry",
			"Sentry settings cannot be changed at runtime; restart the server to apply this \
			 change."
		));
	}

	Ok(())
}

/// Validates a complete server configuration.
///
/// The checks reject incompatible settings and emit warnings for risky or
/// deprecated choices. Successful validation leaves the configuration
/// unchanged.
pub fn check(config: &Config) -> Result {
	#[cfg(debug_assertions)]
	warn!("Note: tuwunel was built without optimisations (i.e. debug build)");

	warn_deprecated(config);
	warn_legacy_state_local(config);
	warn_literal_patterns(config);
	warn_unknown_key(config)?;

	check_observability(config)?;
	check_network(config)?;
	check_storage(config)?;
	check_registration(config)?;
	check_registration_terms(config)?;
	check_profile_requests(config)?;
	check_relation_limits(config)?;
	check_space_hierarchy_cache(config)?;
	check_typing_timeouts(config)?;
	check_protected_users(config)?;
	check_password_hashing(config)?;
	check_jwt(config)?;
	check_livekit(config)?;
	check_turn_and_media_misc(config)?;
	check_url_previews(config)?;
	check_room_version(config)?;
	check_identity_providers(config)?;
	warn_unencrypted_identity_providers(config);
	check_antispam(config)?;
	warn_oidc_registration_token(config);
	warn_oidc_client_approval(config);
	warn_native_auth_without_sign_in(config);
	warn_short_refresh_token_ttl(config);
	check_media_providers(config)?;
	check_well_known_support_contact_validity(config)?;
	check_well_known_rtc_transports(config)?;
	check_email(config)?;

	Ok(())
}

fn warn_legacy_state_local(config: &Config) {
	if config.federation.resolve_state_locally_shadow {
		warn!(
			"resolve_state_locally_shadow is deprecated; use \
			 federation.resolve_state_locally=false to disable local state derivation."
		);
	}
}

fn check_observability(config: &Config) -> Result {
	if config.telemetry.sentry.enable && config.telemetry.sentry.endpoint.is_none() {
		return Err!(Config(
			"telemetry.sentry.endpoint",
			"Sentry cannot be enabled without an endpoint set"
		));
	}

	if config.telemetry.sentry.enable
		&& !(0.0..=1.0).contains(&config.telemetry.sentry.traces_sample_rate)
	{
		return Err!(Config(
			"telemetry.sentry.traces_sample_rate",
			"Sentry traces sample rate must be between 0.0 and 1.0 inclusive"
		));
	}

	Ok(())
}

fn check_profile_requests(config: &Config) -> Result {
	if config.profile.max_remote_fields == 0 {
		return Err!(Config("profile.max_remote_fields", "Must be greater than zero"));
	}

	if config.profile.max_fields_per_request == 0 {
		return Err!(Config("profile.max_fields_per_request", "Must be greater than zero"));
	}

	if config
		.profile
		.limit_requests_to_users_who_share_rooms
		&& !config.profile.require_auth
	{
		return Err!(Config(
			"profile.limit_requests_to_users_who_share_rooms",
			"profile.limit_requests_to_users_who_share_rooms requires profile.require_auth to \
			 be enabled"
		));
	}

	Ok(())
}

fn check_relation_limits(config: &Config) -> Result {
	if config
		.rooms
		.redaction
		.thread_latest_reply_search_limit
		.eq(&0)
	{
		return Err!(Config(
			"rooms.redaction.thread_latest_reply_search_limit",
			"Must be greater than zero"
		));
	}

	if config
		.rooms
		.relations
		.thread_summary_search_limit
		.eq(&0)
	{
		return Err!(Config(
			"rooms.relations.thread_summary_search_limit",
			"Must be greater than zero"
		));
	}

	Ok(())
}

fn check_space_hierarchy_cache(config: &Config) -> Result {
	let cache = &config.cache.space_hierarchy;

	if cache.ttl_min >= cache.ttl_max {
		return Err!(Config(
			"cache.space_hierarchy.ttl_min",
			"Must be less than cache.space_hierarchy.ttl_max"
		));
	}

	Ok(())
}

fn check_typing_timeouts(config: &Config) -> Result {
	let typing = &config.typing;

	if typing.client_timeout_min_s > typing.client_timeout_max_s {
		return Err!(Config(
			"typing.client_timeout_min_s",
			"Must not exceed typing.client_timeout_max_s"
		));
	}

	Ok(())
}

fn check_protected_users(config: &Config) -> Result {
	let remote = config
		.encryption
		.cross_signing_protected_users
		.iter()
		.find(|user_id| user_id.server_name() != config.server_name);

	if let Some(user_id) = remote {
		return Err!(Config(
			"encryption.cross_signing_protected_users",
			"{user_id} is not a user of this server."
		));
	}

	Ok(())
}

fn check_network(config: &Config) -> Result {
	#[cfg(not(unix))]
	if config.http.listen.unix_socket_path.is_some() {
		return Err!(Config(
			"http.listen.unix_socket_path",
			"UNIX socket support is only available on *nix platforms. Please remove \
			 'http.listen.unix_socket_path' from your config."
		));
	}

	let certs_set = config.tls.certs.is_some();
	let key_set = config.tls.key.is_some();
	if certs_set ^ key_set {
		return Err!(Config("tls", "tls.certs and tls.key must either both be set or unset"));
	}

	// A non-zero depth shards the 64-char SHA-256 hex digest into `depth`
	// segments of `length` plus a remainder, so the product must stay below 64.
	let depth = config.media.import.conduit.directory_depth;
	let length = config.media.import.conduit.directory_length;

	if depth > 0 && length == 0 {
		return Err!(Config(
			"media.import.conduit.directory_length",
			"must be non-zero when media.import.conduit.directory_depth is non-zero"
		));
	}

	if depth > 0 && usize::from(depth).saturating_mul(usize::from(length)) >= 64 {
		return Err!(Config(
			"media.import.conduit.directory_depth",
			"media.import.conduit.directory_depth times media.import.conduit.directory_length \
			 must be less than 64, the length of a SHA-256 hex digest"
		));
	}

	let bind_addrs = config.get_bind_addrs();

	if let Some(source) = config.http.ip_source
		&& source.is_header()
	{
		warn!(
			?source,
			"http.ip_source selects a header-based source. Ensure a trusted reverse proxy \
			 populates this header for every request; otherwise clients can spoof their IP \
			 address."
		);
	} else {
		warn_unforwarded_local_listeners(config, &bind_addrs);
	}

	if !config.listening {
		warn!("Configuration item `listening` is set to `false`. Cannot hear anyone.");
	}

	if config.federation.history.prev_events_concurrency == 0 {
		return Err!(Config(
			"federation.history.prev_events_concurrency",
			"Previous-event recovery concurrency must be at least one; zero stalls every \
			 incoming event with a backward extremity."
		));
	}

	if config.http.listen.unix_socket_path.is_none() {
		bind_addrs
			.iter()
			.for_each(warn_loopback_in_container);
	}

	for server in &config.network.dns.servers {
		if server.parse::<SocketAddr>().is_err() && server.parse::<IpAddr>().is_err() {
			return Err!(Config(
				"network.dns.servers",
				"{server:?} is not an IP address or socket address."
			));
		}
	}

	// check if user specified valid IP CIDR ranges on startup
	for cidr in &config.network.http.ip_range_denylist {
		if let Err(e) = ipaddress::IPAddress::parse(cidr) {
			return Err!(Config(
				"network.http.ip_range_denylist",
				"Parsing specified IP CIDR range from string failed: {e}."
			));
		}
	}

	Ok(())
}

fn warn_unforwarded_local_listeners<'a, Addrs>(config: &Config, bind_addrs: Addrs)
where
	Addrs: IntoIterator<Item = &'a SocketAddr>,
{
	let local = config.http.listen.unix_socket_path.is_some()
		|| bind_addrs
			.into_iter()
			.any(|addr| addr.ip().is_loopback());

	if local {
		warn!(
			"Password attempts and email verification requests through a Unix socket or \
			 loopback listener are not limited per client address, since http.ip_source names \
			 no forwarding header to identify their clients. Behind a reverse proxy, set \
			 http.ip_source to the header the proxy sets."
		);
	}
}

fn warn_loopback_in_container(addr: &SocketAddr) {
	if !addr.ip().is_loopback() {
		return;
	}

	debug_info!(
		"Found loopback listening address {addr}, running checks if we're in a container."
	);

	if Path::new("/proc/vz").exists() /* Guest */ && !Path::new("/proc/bz").exists()
	/* Host */
	{
		error!(
			"You are detected using OpenVZ with a loopback/localhost listening address of \
			 {addr}. If you are using OpenVZ for containers and you use NAT-based networking to \
			 communicate with the host and guest, this will NOT work. Please change this to \
			 \"0.0.0.0\". If this is expected, you can ignore.",
		);
	} else if Path::new("/.dockerenv").exists() {
		error!(
			"You are detected using Docker with a loopback/localhost listening address of \
			 {addr}. If you are using a reverse proxy on the host and require communication to \
			 tuwunel in the Docker container via NAT-based networking, this will NOT work. \
			 Please change this to \"0.0.0.0\". If this is expected, you can ignore.",
		);
	} else if Path::new("/run/.containerenv").exists() {
		error!(
			"You are detected using Podman with a loopback/localhost listening address of \
			 {addr}. If you are using a reverse proxy on the host and require communication to \
			 tuwunel in the Podman container via NAT-based networking, this will NOT work. \
			 Please change this to \"0.0.0.0\". If this is expected, you can ignore.",
		);
	}
}

fn check_storage(config: &Config) -> Result {
	// rocksdb does not allow max_log_files to be 0
	if config.rocksdb.max_log_files == 0 {
		return Err!(Config(
			"max_log_files",
			"rocksdb_max_log_files cannot be 0. Please set a value at least 1."
		));
	}

	if config.rocksdb.allow_fallocate
		&& let Some(filesystem) = database_filesystem(config)
	{
		warn!(
			%filesystem,
			"database_path is on a Copy-on-Write filesystem, where preallocating write-ahead \
			 logs cannot reserve write space and can pin far more disk than the logs contain. \
			 Set rocksdb_allow_fallocate = false."
		);
	}

	// yeah, unless the user built a debug build hopefully for local testing only
	#[cfg(not(debug_assertions))]
	if config.server_name == "your.server.name" {
		return Err!(Config(
			"server_name",
			"You must specify a valid server name for production usage of tuwunel."
		));
	}

	Ok(())
}

/// Identify the filesystem that will host the database.
///
/// A first boot has no `database_path` yet, since rocksdb creates it well
/// after this check. The nearest existing ancestor stands in for it there.
fn database_filesystem(config: &Config) -> Option<Filesystem> {
	config
		.database_path
		.ancestors()
		.map(filesystem_from_path)
		.find_map(Result::ok)
		.flatten()
}

fn check_registration(config: &Config) -> Result {
	if config
		.authentication
		.emergency_password
		.as_ref()
		.is_some_and(|emergency_password| emergency_password == "F670$2CP@Hw8mG7RY1$%!#Ic7YA")
	{
		return Err!(Config(
			"authentication.emergency_password",
			"The public example emergency password is being used, this is insecure. Please \
			 change this."
		));
	}

	if config
		.authentication
		.emergency_password
		.as_deref()
		.is_some_and(|emergency_password| matches!(emergency_password, "" | "*"))
	{
		return Err!(Config(
			"authentication.emergency_password",
			"Emergency password was set to an empty string or \"*\", which is not valid. Unset \
			 authentication.emergency_password to disable it or set it to a real password."
		));
	}

	if config
		.registration
		.token
		.as_ref()
		.is_some_and(String::is_empty)
	{
		return Err!(Config(
			"registration.token",
			"Registration token was specified but is empty (\"\")"
		));
	}

	if config
		.registration
		.token_file
		.as_deref()
		.is_some_and(refuses_token_file)
	{
		return Err!(Config(
			"registration.token_file",
			"Registration token file was specified but is empty or failed to be read"
		));
	}

	if config
		.registration
		.token
		.as_deref()
		.is_some_and(|token| !is_registration_token(token))
	{
		warn!(
			"`registration.token` works, but some clients may not accept it. The specification \
			 allows a token 1 to 64 characters from `A-Z`, `a-z`, `0-9`, `.`, `_`, `~` and `-`."
		);
	}

	let no_token = !config.registration.has_token_source();

	let email_required =
		config.smtp.connection_uri.is_some() && config.smtp.require_email_for_registration;

	if config.registration.enable
		&& no_token
		&& !email_required
		&& !config
			.registration
			.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse
	{
		return Err!(Config(
			"registration.token",
			"!! You have `registration.enable` enabled without a registration token or a \
			 required email stage (`smtp.require_email_for_registration` with \
			 `smtp.connection_uri`). This allows ANYONE to register without any 2nd-step. \
			 Please set a registration token or require an email stage. For security and safety \
			 reasons, tuwunel will shut down. If you are extra sure this is the desired \
			 behaviour you want, please set the following config option to true:
`registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`"
		));
	}

	if config.registration.enable
		&& no_token
		&& !email_required
		&& config
			.registration
			.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse
	{
		warn!(
			"Open registration is enabled via setting \
			 `registration.\
			 yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse` and \
			 `registration.enable` to true without a registration token or a required email \
			 stage (`smtp.require_email_for_registration` with `smtp.connection_uri`). You are \
			 expected to be aware of the risks now. If this is not the desired behaviour, \
			 please set a registration token or require an email stage."
		);
	}

	Ok(())
}

/// Whether the registration token file cannot be read or is empty.
///
/// One of whitespace alone passes with a warning, since registration goes on
/// asking for a token and the file is read again at each use.
fn refuses_token_file(path: &Path) -> bool {
	let Ok(text) = read_to_string(path).inspect_err(|e| {
		error!("Failed to read the registration token file: {e}");
	}) else {
		return true;
	};

	if !text.is_empty() && text.trim_ascii().is_empty() {
		warn!(
			"`registration.token_file` holds only whitespace, so it yields no token. \
			 Registration still asks for one, which consent to open registration does not lift. \
			 Put a token in the file or remove `registration.token_file`."
		);
	}

	let irregular = text
		.split_ascii_whitespace()
		.filter(|token| !is_registration_token(token))
		.count();

	if irregular > 0 {
		warn!(
			irregular,
			"`registration.token_file` holds tokens that work, but that some clients may not \
			 accept. The specification allows a token 1 to 64 characters from `A-Z`, `a-z`, \
			 `0-9`, `.`, `_`, `~` and `-`."
		);
	}

	text.is_empty()
}

fn check_registration_terms(config: &Config) -> Result {
	for (id, policy) in &config.registration_terms {
		if !is_opaque_id(id) {
			return Err!(Config(
				"registration_terms",
				"Policy id {id:?} must be a non-empty opaque identifier of at most 255 \
				 characters from [0-9a-zA-Z._~-]."
			));
		}

		let published = to_opaque_id(&policy.version);

		if published != policy.version {
			warn!(
				%id,
				%published,
				"The `version` of these registration_terms must be 1 to 255 characters from \
				 [0-9a-zA-Z._~-]. It is published in the form shown here."
			);
		}

		for (lang, translation) in &policy.translations {
			if !matches!(translation.url.scheme(), "http" | "https") {
				return Err!(Config(
					"registration_terms",
					"Policy {id:?} translation {lang:?} url must use the http or https scheme."
				));
			}
		}
	}

	Ok(())
}

fn check_password_hashing(config: &Config) -> Result {
	let cost = config.password_hash_cost();

	cost.check().map_err(|e| match e {
		| Argon2Error::TimeTooSmall => err!(Config("authentication.argon2.t_cost", "{e}")),
		| Argon2Error::ThreadsTooFew | Argon2Error::ThreadsTooMany => {
			err!(Config("authentication.argon2.p_cost", "{e}"))
		},
		| Argon2Error::MemoryTooLittle => err!(Config(
			"authentication.argon2.m_cost",
			"{e}; it needs at least eight blocks per lane of authentication.argon2.p_cost"
		)),
		| _ => err!(Config("authentication.argon2.m_cost", "{e}")),
	})?;

	if !cost.is_recommended() {
		warn!(
			?cost,
			"The Argon2id cost is below the weakest OWASP recommendation, so new password \
			 hashes are cheaper to crack than the default. See authentication.argon2.m_cost for \
			 the recommended pairs."
		);
	}

	Ok(())
}

fn check_jwt(config: &Config) -> Result {
	let jwt = &config.jwt;

	#[cfg(not(feature = "jwt_login"))]
	if jwt.enable {
		return Err!(Config(
			"jwt.enable",
			"tuwunel was not built with JWT login support (\"jwt_login\")"
		));
	}

	// A server without JWT login has an empty key, and without [global.jwt] an empty format.
	#[cfg(feature = "jwt_login")]
	if jwt.enable {
		jwt.key_format()?;
		jwt.nonempty_key()?;
	}

	if jwt.enable && jwt.expire_access_token && config.authentication.access_token_ttl == 0 {
		return Err!(Config(
			"jwt.expire_access_token",
			"Needs an authentication.access_token_ttl greater than zero."
		));
	}

	Ok(())
}

fn check_livekit(config: &Config) -> Result {
	let livekit = &config.livekit;
	let settings = livekit.settings();

	// A nonempty publish list configures the section too, inert without the rest.
	if settings.iter().all(Option::is_none) && livekit.remote_publish_servers.is_empty() {
		return Ok(());
	}

	if cfg!(not(feature = "livekit")) {
		return Err!(Config(
			"livekit",
			"tuwunel was not built with LiveKit support (\"livekit\")"
		));
	}

	let Some((url, ..)) = livekit.enabled() else {
		let unset = ["url", "api_key", "api_secret"]
			.into_iter()
			.zip(settings)
			.filter(|(_, value)| value.is_none())
			.map(|(name, _)| name)
			.join(", ");

		return Err!(Config(
			"livekit",
			"LiveKit needs url, api_key and api_secret together; unset: {unset}."
		));
	};

	// Neither refusal quotes the url, which may hold a password.
	let url = Url::parse(url)
		.ok()
		.filter(|url| matches!(url.scheme(), "ws" | "wss"))
		.ok_or_else(|| {
			err!(Config("livekit.url", "LiveKit url is not a ws:// or wss:// URL."))
		})?;

	// Clients are sent the url as written.
	let anonymous = url.username().is_empty() && url.password().is_none();

	BoolExt::ok_or_else(anonymous, || {
		err!(Config("livekit.url", "LiveKit url must not carry a user name or password."))
	})
}

fn check_turn_and_media_misc(config: &Config) -> Result {
	check_turn(&config.turn)?;

	if config.http.max_request_size < 10_000_000 {
		return Err!(Config(
			"http.max_request_size",
			"Max request size is less than 10MB. Please increase it as this is too low for \
			 operable federation."
		));
	}

	if config.presence.allow_outgoing && !config.presence.allow_local {
		return Err!(Config(
			"presence.allow_local",
			"Outgoing presence requires allowing local presence. Please enable \
			 'presence.allow_local' or disable outgoing presence."
		));
	}

	if config.push.suppress_when_active {
		warn!(
			"Push suppression when active is enabled (EXPERIMENTAL): behavior may change or be \
			 unstable. Disable by removing or setting push.suppress_when_active to false."
		);
	}

	check_thumbnails(config)?;
	check_video_thumbnails(config)
}

fn check_turn(turn: &Turn) -> Result {
	if turn.providers().count() > 1 {
		return Err!(Config(
			"turn.cloudflare.key_id",
			"turn.endpoint.url is set as well; configure one TURN credential provider."
		));
	}

	let provider = turn.provider();

	if provider.is_some() && turn.ttl == 0 {
		return Err!(Config(
			"turn.ttl",
			"Needs to be greater than zero while turn.endpoint or turn.cloudflare is set."
		));
	}

	// A blank secret resolves to none at all, so it is checked the same way here.
	let local = is_secret_set(turn.secret_file.as_deref(), turn.secret.as_deref())
		|| !turn.username.is_empty()
		|| !turn.password.is_empty();

	if let Some(Provider::Cloudflare(cloudflare, _)) = provider
		&& !is_secret_set(cloudflare.token_file.as_deref(), cloudflare.token.as_deref())
	{
		warn!(
			"turn.cloudflare.key_id is set without turn.cloudflare.token or \
			 turn.cloudflare.token_file; every request for TURN credentials will fail."
		);
	}

	match provider {
		| Some(_) if local || !turn.uris.is_empty() => warn!(
			"turn.uris, the shared TURN secret and the static TURN credentials are ignored \
			 while turn.endpoint or turn.cloudflare provides TURN credentials."
		),
		| None if !local && !turn.uris.is_empty() => warn!(
			"turn.uris is configured but no credential source is set; the endpoint \
			 /_matrix/client/v3/voip/turnServer will return empty username and password. Set \
			 turn.secret, turn.secret_file, or both turn.username and turn.password."
		),
		| _ => {},
	}

	Ok(())
}

fn check_thumbnails(config: &Config) -> Result {
	if config.media.thumbnail.max_pixels == 0 {
		return Err!(Config(
			"media.thumbnail.max_pixels",
			"A pixel budget of zero refuses every picture; remove the setting to take the \
			 default."
		));
	}

	if unusable_concurrency(config.media.thumbnail.animated_concurrency) {
		return Err!(Config(
			"media.thumbnail.animated_concurrency",
			"Animated thumbnail source jobs permitted at once must be between 1 and \
			 {MAX_THUMBNAIL_CONCURRENCY}: zero leaves every source read waiting for a slot that \
			 never frees, and the ceiling is far past any useful degree of parallelism."
		));
	}

	Ok(())
}

fn check_video_thumbnails(config: &Config) -> Result {
	if unusable_concurrency(config.media.video_thumbnail.concurrency) {
		return Err!(Config(
			"media.video_thumbnail.concurrency",
			"Video thumbnail programs permitted at once must be between 1 and \
			 {MAX_THUMBNAIL_CONCURRENCY}: zero leaves every extraction waiting for a slot that \
			 never frees, and the ceiling is far past any useful degree of parallelism."
		));
	}

	if config.media.video_thumbnail.timeout == 0 {
		return Err!(Config(
			"media.video_thumbnail.timeout",
			"A video thumbnail deadline of zero expires before the program can start."
		));
	}

	Ok(())
}

/// Whether a concurrency knob names a number of slots that cannot serve.
///
/// Zero is the load-bearing half: it leaves every request waiting on a slot
/// that never frees, which reads as a hang rather than as a refusal.
fn unusable_concurrency(slots: usize) -> bool {
	!(1..=MAX_THUMBNAIL_CONCURRENCY).contains(&slots)
}

fn check_url_previews(config: &Config) -> Result {
	let url_preview_wildcards = [
		(
			"media.url_preview.domain_contains_allowlist",
			&config.media.url_preview.domain_contains_allowlist,
		),
		(
			"media.url_preview.domain_explicit_allowlist",
			&config.media.url_preview.domain_explicit_allowlist,
		),
		(
			"media.url_preview.url_contains_allowlist",
			&config.media.url_preview.url_contains_allowlist,
		),
	];

	url_preview_wildcards
		.into_iter()
		.filter(|&(_, list)| equals_any("*", list))
		.for_each(|(name, _)| {
			warn!(
				setting = name,
				"All URLs are allowed for URL previews by \"*\" in this setting. This opens up \
				 significant attack surface to your server. You are expected to be aware of the \
				 risks by doing this."
			);
		});

	warn_domain_contains_entries(config);

	if let Some(Either::Right(_)) = config.media.url_preview.bound_interface.as_ref()
		&& !matches!(OS, "android" | "fuchsia" | "linux")
	{
		return Err!(Config(
			"media.url_preview.bound_interface",
			"Not a valid IP address. Interface names not supported on {OS}."
		));
	}

	if let Some(user_agent) = config.media.url_preview.user_agent.as_deref()
		&& HeaderValue::from_str(user_agent).is_err()
	{
		return Err!(Config("media.url_preview.user_agent", "Not a valid HTTP header value."));
	}

	if let Some(user_agent) = config
		.media
		.url_preview
		.media_user_agent
		.as_deref()
		&& HeaderValue::from_str(user_agent).is_err()
	{
		return Err!(Config(
			"media.url_preview.media_user_agent",
			"Not a valid HTTP header value."
		));
	}

	if let Some(accept_language) = config
		.media
		.url_preview
		.accept_language
		.as_deref()
		&& HeaderValue::from_str(accept_language).is_err()
	{
		return Err!(Config(
			"media.url_preview.accept_language",
			"Not a valid HTTP header value."
		));
	}

	timepoint_from_now(Duration::from_secs(config.media.url_preview.cache_ttl)).map_err(
		|_| {
			err!(Config(
				"media.url_preview.cache_ttl",
				"Value is too large to add to the current time."
			))
		},
	)?;

	Ok(())
}

/// Warns about `domain_contains_allowlist` entries that can never match.
///
/// An empty entry matches nothing, and an entry holding a `/` is never found
/// in a host, which carries no scheme or path.
fn warn_domain_contains_entries(config: &Config) {
	let entries = &config.media.url_preview.domain_contains_allowlist;

	if entries.iter().any(String::is_empty) {
		warn!(
			setting = "media.url_preview.domain_contains_allowlist",
			"An empty entry matches nothing."
		);
	}

	entries
		.iter()
		.filter(|entry| entry.contains('/'))
		.for_each(|entry| {
			warn!(
				setting = "media.url_preview.domain_contains_allowlist",
				?entry,
				"Matched against the host alone, so this entry never matches."
			);
		});
}

fn check_room_version(config: &Config) -> Result {
	if !config.supported_room_version(&config.rooms.default_version) {
		return Err!(Config(
			"rooms.default_version",
			"Room version {:?} is not available",
			config.rooms.default_version
		));
	}

	if config
		.rooms
		.default_power_level_content_override
		.as_ref()
		.is_some_and(|value| !value.is_object())
	{
		return Err!(Config(
			"rooms.default_power_level_content_override",
			"must be a table (a JSON object)"
		));
	}

	Ok(())
}

fn check_identity_providers(config: &Config) -> Result {
	for a in config.identity_provider.values() {
		let count = config
			.identity_provider
			.values()
			.filter(|b| a.id().eq(b.id()))
			.count();

		debug_assert_ne!(count, 0, "expected at least one identity_provider");
		if count > 1 {
			return Err!(Config(
				"client_id",
				"Duplicate identity_provider with client_id {}",
				a.client_id
			));
		}
	}

	for (i, provider) in &config.identity_provider {
		check_identity_provider_secret(i, provider)?;
	}

	if !config
		.authentication
		.login
		.sso_custom_providers_page
		&& config.identity_provider.len() > 1
		&& config
			.identity_provider
			.values()
			.filter(|idp| idp.default)
			.count()
			.eq(&0)
	{
		let default = config
			.identity_provider
			.values()
			.next()
			.map(IdentityProvider::id)
			.expect("Check at least one provider is configured to reach here");

		let picks = config.offers_provider_choice();

		warn!(
			default,
			picks,
			"More than one identity_provider has been configured without any default selected. \
			 A sign-in link that names no provider shows a page to pick one, or starts at the \
			 `default` shown here where `picks` is false. An OAuth sign-in without the built-in \
			 login page goes to that `default`. To prevent this warning set `default = true` \
			 for one provider."
		);
	}

	config
		.identity_provider
		.values()
		.filter(|provider| !is_namespaced_id(&provider.brand))
		.for_each(|provider| {
			warn!(
				provider = provider.id(),
				brand = provider.brand,
				"This identity provider's `brand` is not sent to clients, which show its name \
				 and icon instead. A brand they can recognize starts with a letter and holds \
				 only letters, digits, `.`, `_` and `-`."
			);
		});

	for provider in config.identity_provider.values() {
		let id = provider.id();
		let published = provider.published_id();

		if published != id {
			info!(
				provider = id,
				%published,
				"This identity provider is listed to clients under the `published` ID, because \
				 its `client_id` does not fit the form the Matrix specification allows for a \
				 provider ID. Nothing has to be changed: sign-ins, links and the callback URL \
				 keep the `client_id`."
			);
		}

		if provider.icon.is_some() && provider.published_icon().is_none() {
			warn!(
				provider = id,
				"This identity provider's `icon` is not sent to clients, because it is not an \
				 `mxc://` address. Upload the image to a Matrix server and use the address it \
				 answers with."
			);
		}
	}

	let mas_active = config
		.authentication
		.mas_secret
		.as_deref()
		.is_some_and(|secret| !secret.is_empty());

	if mas_active
		&& !config
			.identity_provider
			.values()
			.any(|provider| provider.brand == "mas")
	{
		warn!(
			"authentication.mas_secret is set but no identity_provider is configured with \
			 `brand = MAS`. Tuwunel is its own OpenID Connect issuer and does not delegate \
			 authentication to MAS; the secret only authorizes MAS provisioning calls on \
			 `/_synapse/mas/`. Logging in through MAS additionally requires an \
			 identity_provider entry with `brand = MAS`."
		);
	}

	if mas_active {
		config
			.identity_provider
			.values()
			.filter(|provider| provider.brand == "mas" && !provider.trusted)
			.for_each(|provider| {
				warn!(
					provider = provider.id(),
					"`authentication.mas_secret` is set and this MAS identity provider is \
					 configured without `trusted = true`. Existing accounts provisioned by MAS \
					 will not be matched automatically during SSO login, so users may receive \
					 separate accounts. Set `trusted = true` only when this identity provider \
					 is the same self-hosted MAS instance that provisions this server and you \
					 fully control it; otherwise associate users explicitly."
				);
			});
	}

	config
		.identity_provider
		.values()
		.filter_map(|provider| Some((provider.id(), provider.moved_callback_url()?)))
		.for_each(|(provider, callback_url)| {
			warn!(
				provider,
				%callback_url,
				"This identity provider's `callback_url` uses the legacy path under \
				 `/_matrix/client/unstable/`, which is served only until 3.0. Register the \
				 `callback_url` shown here as a redirect URI at the provider, then set it in the \
				 configuration and restart."
			);
		});

	config
		.identity_provider
		.values()
		.filter(|provider| config.uses_registered_callback(provider))
		.for_each(|provider| {
			warn!(
				provider = provider.id(),
				"This identity provider has no `callback_url` and `well_known.client` is unset, \
				 so the provider returns users to the redirect URI it has registered, which can \
				 only be the legacy path under `/_matrix/client/unstable/`. That path is served \
				 only until 3.0. Register `<server>/_tuwunel/sso/callback/<client_id>` at the \
				 provider, then set `callback_url` to it and restart."
			);
		});

	Ok(())
}

fn check_identity_provider_secret(i: &str, provider: &IdentityProvider) -> Result {
	if provider.client_secret.is_some() {
		return Ok(());
	}

	let Some(secret_path) = &provider.client_secret_file else {
		return Err!(Config(
			"client_secret",
			"Either client secret or a client secret file must be set on identity provider №{i}."
		));
	};

	let secret = read_to_string(secret_path).map_err(|e| {
		err!(Config(
			"client_secret_file",
			"Failed to read client secret file {secret_path:?} on identity provider №{i}: {e}"
		))
	})?;

	if secret.trim().is_empty() {
		return Err!(Config(
			"client_secret_file",
			"Client secret file {secret_path:?} is empty on identity provider №{i}"
		));
	}

	Ok(())
}

/// Warns about each identity provider URL that uses plain HTTP.
///
/// The connection alone vouches for what a provider answers, since the ID token
/// check verifies no signature. The URL stays out of the log because it can
/// carry a password.
fn warn_unencrypted_identity_providers(config: &Config) {
	config
		.identity_provider
		.values()
		.flat_map(provider_urls)
		.filter(|(.., url)| url.scheme() == "http")
		.for_each(|(provider, setting, _)| {
			warn!(
				provider,
				setting,
				"This identity provider is reached over plain HTTP, so anyone able to alter \
				 that connection can forge a sign-in through it. Use an https URL unless the \
				 connection stays on this host or on a private network you trust."
			);
		});
}

fn provider_urls(
	provider: &IdentityProvider,
) -> impl Iterator<Item = (&str, &'static str, &Url)> {
	[
		("issuer_url", &provider.issuer_url),
		("discovery_url", &provider.discovery_url),
		("authorization_url", &provider.authorization_url),
		("token_url", &provider.token_url),
		("revocation_url", &provider.revocation_url),
		("introspection_url", &provider.introspection_url),
		("userinfo_url", &provider.userinfo_url),
	]
	.into_iter()
	.filter_map(|(setting, url)| Some((provider.id(), setting, url.as_ref()?)))
}

fn check_antispam(config: &Config) -> Result {
	config
		.antispam
		.iter()
		.try_for_each(|(id, receiver)| {
			receiver.warnings().for_each(|warning| {
				warn!(receiver = id.as_str(), %warning, "Antispam receiver setting will not work as written");
			});

			receiver
				.check()
				.map_err(|error| err!(Config("antispam", "Receiver {id:?}: {error}")))
		})
}

fn warn_oidc_client_approval(config: &Config) {
	if !config.authentication.oidc.require_client_approval {
		warn!(
			"authentication.oidc.require_client_approval is disabled, so an authorization code \
			 is issued without asking the user, whichever client requested it. Anyone who can \
			 reach dynamic client registration can then register a client with a redirect \
			 target they control and phish a sign-in link. Prefer listing the clients you serve \
			 in authentication.oidc.approved_redirect_hosts, which waives the prompt for them \
			 alone."
		);
	}
}

fn warn_oidc_registration_token(config: &Config) {
	if !config
		.authentication
		.oidc
		.registration_access_token
		.is_empty()
	{
		warn!(
			"authentication.oidc.registration_access_token is set, so dynamic client \
			 registration requires an RFC 7591 initial access token. No Matrix client sends \
			 one, so next-gen auth login will fail with `M_FORBIDDEN` for every ordinary \
			 client. Leave it empty unless every OAuth client on this server is registered out \
			 of band."
		);
	}
}

fn warn_native_auth_without_sign_in(config: &Config) {
	if config.authentication.oidc.native_auth
		&& !config.authentication.login.with_password
		&& config.identity_provider.is_empty()
	{
		warn!(
			"authentication.oidc.native_auth is enabled, but authentication.login.with_password \
			 is false and no identity_provider is configured, so the native login page offers \
			 no way to sign in. Enable password login or configure an identity provider."
		);
	}
}

/// Warns when the configured refresh-token lifetime is raised.
///
/// The operator typed a shorter limit than sessions get, so the warning gives
/// both the lifetime in force and the way to keep the short one.
fn warn_short_refresh_token_ttl(config: &Config) {
	let authentication = &config.authentication;
	let access_token_ttl = authentication.access_token_ttl;
	let ttl = authentication.refresh_token.ttl;
	let in_force = authentication.refresh_token_ttl();

	if in_force != ttl {
		warn!(
			ttl,
			access_token_ttl,
			in_force,
			"authentication.refresh_token.ttl is too short beside \
			 authentication.access_token_ttl: a client may refresh only once its access token \
			 has expired, so a lifetime this short signs out sessions that are still in use. \
			 Refresh tokens get the lifetime in force shown here instead, in seconds. Raise \
			 authentication.refresh_token.ttl to at least that, or lower \
			 authentication.access_token_ttl to half of the idle limit you want."
		);
	}
}

fn check_media_providers(config: &Config) -> Result {
	if config
		.media
		.store_on_providers
		.iter()
		.any(|provider| !config.media.storage_providers.contains(provider))
	{
		return Err!(Config(
			"media.store_on_providers",
			"Providers must be listed in 'media.storage_providers'"
		));
	}

	if config
		.media
		.storage_providers
		.iter()
		.filter(|&provider| {
			if config.storage_provider.contains_key(provider) || provider == "media" {
				return false;
			}

			error!(?provider, "`media.storage_providers` references non-existent provider");
			true
		})
		.count()
		.gt(&0)
	{
		return Err!(Config(
			"media.storage_providers",
			"Contains missing or unconfigured storage providers."
		));
	}

	if !has_upload_provider(config) {
		config
			.storage_provider_sections()
			.filter(|(name, _)| config.media.writes_to(name))
			.for_each(|(provider, _)| {
				error!(?provider, "Storage provider for uploads is disabled");
			});

		return if config.media.store_on_providers.is_empty() {
			Err!(Config(
				"media.storage_providers",
				"No enabled storage provider is left to receive uploads."
			))
		} else {
			Err!(Config(
				"media.store_on_providers",
				"No enabled storage provider is left to receive uploads."
			))
		};
	}

	if config.media.storage_providers.len() > 1 && config.media.store_on_providers.is_empty() {
		warn!(
			providers = ?config.media.storage_providers,
			"Media will be duplicated to multiple providers until \
			 `media.store_on_providers` is configured. This warning can be suppressed by \
			 explicitly configuring `media.store_on_providers`"
		);
	}

	Ok(())
}

/// Reports whether any provider the storage service builds receives uploads.
///
/// The service skips a disabled section, and the media lists narrow the rest
/// to the upload targets.
fn has_upload_provider(config: &Config) -> bool {
	config
		.storage_provider_sections()
		.filter(|(_, provider)| provider.is_enabled())
		.any(|(name, _)| config.media.writes_to(name))
}

fn check_well_known_support_contact_validity(config: &Config) -> Result {
	let well_known = &config.well_known;

	if well_known.support_role.is_some()
		&& well_known.support_email.is_none()
		&& well_known.support_mxid.is_none()
	{
		return Err!(
			"well_known.support_role is set but neither support_email nor support_mxid is \
			 configured to accompany it"
		);
	}

	if let Some(pgp_key) = well_known.support_pgp_key.as_deref() {
		validate_pgp_key(pgp_key).map_err(|e| err!("well_known.support_pgp_key: {e}"))?;
	}

	if let Some(role) = &well_known.support_role {
		warn_support_contact(
			format_args!("well_known.support_role"),
			role,
			well_known.support_pgp_key.as_deref(),
			well_known.support_email.as_deref(),
		);
	}

	for (id, contact) in &well_known.support_contact {
		if contact.email_address.is_none() && contact.matrix_id.is_none() {
			return Err!(
				"well_known.support_contact.{id} has neither email_address nor matrix_id; at \
				 least one is required"
			);
		}

		if let Some(pgp_key) = contact.pgp_key.as_deref() {
			validate_pgp_key(pgp_key)
				.map_err(|e| err!("well_known.support_contact.{id}.pgp_key: {e}"))?;
		}

		warn_support_contact(
			format_args!("well_known.support_contact.{id}"),
			&contact.role,
			contact.pgp_key.as_deref(),
			contact.email_address.as_deref(),
		);
	}

	Ok(())
}

/// Warns about what `WellKnownConfig::get_contacts` corrects in a contact, and
/// about a key without the address it is meant for.
///
/// None of it is refused, so a server that starts today still starts.
fn warn_support_contact(
	contact: fmt::Arguments<'_>,
	role: &ContactRole,
	pgp_key: Option<&str>,
	email_address: Option<&str>,
) {
	if !is_namespaced_id(role.as_str()) {
		warn!(
			%contact,
			"This contact's `role` is not a valid name, so it is published as `m.role.admin`. \
			 Use `m.role.admin`, `m.role.security`, or a name from [a-z0-9._-] that starts with \
			 a letter."
		);
	}

	let withheld = pgp_key
		.and_then(|key| Url::parse(key).ok())
		.is_some_and(|key| !is_publishable_key(&key));

	if withheld {
		warn!(
			%contact,
			"This contact's `pgp_key` is an `http:` or `data:` address, so it is left out of \
			 `/.well-known/matrix/support`. Publish the key over `https://`."
		);
	}

	if pgp_key.is_some() && email_address.is_none() {
		warn!(
			%contact,
			"This contact has a `pgp_key` but no `email_address`. MSC4439 asks for both."
		);
	}
}

fn check_well_known_rtc_transports(config: &Config) -> Result {
	// Clients get the url as written, and a browser resolves a bare host or a
	// slashless `https:host` against the client's page, sending the token there.
	if config
		.well_known
		.livekit_url
		.as_deref()
		.is_some_and(|url| !is_https_url(url))
	{
		return Err!(Config(
			"well_known.livekit_url",
			"LiveKit JWT service URL must be an absolute https:// URL with a host."
		));
	}

	let transports = config.rtc_transports()?;

	// MSC4143 requires each type to follow the Common Namespaced Identifier Grammar.
	let invalid = transports
		.iter()
		.map(RtcTransport::transport_type)
		.find(|transport_type| !is_namespaced_id(transport_type));

	if let Some(transport_type) = invalid {
		return Err!(Config(
			"well_known.rtc_transports",
			"Transport type {transport_type:?} must be 1 to 255 characters from [a-z0-9._-], \
			 starting with a lowercase letter."
		));
	}

	warn_misdirecting_transports(config, &transports);
	warn_unusable_livekit_entries(config, &transports);

	Ok(())
}

fn warn_misdirecting_transports(config: &Config, transports: &[RtcTransport]) {
	transports
		.iter()
		.filter(|transport| config.livekit.misdirects(transport))
		.for_each(|transport| {
			warn!(
				?transport,
				"well_known.rtc_transports lists a LiveKit transport for another SFU with no \
				 livekit_service_url. Clients that pick it ask this server for a token, and \
				 native LiveKit issues tokens for livekit.url alone, so their calls fail. Point \
				 the entry at livekit.url, give it the livekit_service_url of the service that \
				 issues its tokens, or remove it."
			);
		});
}

/// Warns about each `rtc_transports` entry holding what LiveKit clients cannot
/// use: a key they are never sent, or a token service URL that misleads them.
///
/// The configured entries lead `transports`, in their order, so each is paired
/// with the transport built from it.
fn warn_unusable_livekit_entries<'a, Transports>(config: &Config, transports: Transports)
where
	Transports: IntoIterator<Item = &'a RtcTransport>,
{
	config
		.well_known
		.rtc_transports
		.iter()
		.filter_map(JsonValue::as_object)
		.zip(transports)
		.for_each(|(entry, transport)| {
			warn_unserved_keys(entry, transport);
			warn_livekit_service_url(transport);
		});
}

/// Warns about the keys of an entry that its transport leaves out.
///
/// Only the names are logged: a misplaced value may be a secret.
fn warn_unserved_keys(entry: &JsonObject, transport: &RtcTransport) {
	let served = transport.data();
	let keys = entry
		.keys()
		.filter(|&key| key != "type" && !served.contains_key(key))
		.join(", ");

	if !keys.is_empty() {
		warn!(
			transport_type = transport.transport_type(),
			%keys,
			"well_known.rtc_transports has a LiveKit entry with keys that clients are never \
			 sent. A livekit or m.livekit entry carries only url and livekit_service_url. \
			 Correct the spelling of each key named here, or remove it."
		);
	}
}

fn warn_livekit_service_url(transport: &RtcTransport) {
	if let Some(livekit_service_url) =
		livekit_service_url(transport).filter(|url| !is_https_url(url))
	{
		warn!(
			transport_type = transport.transport_type(),
			livekit_service_url,
			"well_known.rtc_transports has a LiveKit entry whose livekit_service_url is not an \
			 absolute https:// URL with a host. Clients use the value as written, and a web \
			 client resolves one without a scheme against its own page, which then receives the \
			 user's OpenID token. Set the full https:// URL of the service that issues tokens."
		);
	}
}

#[expect(deprecated)]
fn livekit_service_url(transport: &RtcTransport) -> Option<&str> {
	match transport {
		| RtcTransport::LiveKit(livekit) => livekit.service_url.as_deref(),
		| RtcTransport::LegacyLiveKit(livekit) => livekit.service_url.as_deref(),
		| _ => None,
	}
}

fn check_email(config: &Config) -> Result {
	let smtp = &config.smtp;

	if smtp.connection_uri.is_some() && config.well_known.client.is_none() {
		return Err!(Config(
			"well_known.client",
			"global.smtp is configured but well_known.client is unset. Email verification links \
			 are built from the public client base URL, so set well_known.client to a valid \
			 HTTPS URL alongside global.smtp."
		));
	}

	if smtp.connection_uri.is_none()
		&& (smtp.require_email_for_registration || smtp.require_email_for_token_registration)
	{
		return Err!(Config(
			"smtp.connection_uri",
			"global.smtp requires a verified email at registration but smtp.connection_uri is \
			 unset. Set smtp.connection_uri so verification mail can be sent, or unset \
			 require_email_for_registration and require_email_for_token_registration."
		));
	}

	warn_unencrypted_smtp_login(smtp);

	Ok(())
}

/// Warns when the SMTP login would go over an unencrypted connection.
///
/// A bare `smtp://` URL never negotiates TLS, so a relay that requires it
/// refuses the login and any other relay may receive the password in the
/// clear. A `tls` parameter or `smtps://` keeps it quiet.
fn warn_unencrypted_smtp_login(smtp: &SmtpConfig) {
	let unencrypted = smtp
		.connection_uri
		.as_deref()
		.map(Url::parse)
		.and_then(Result::ok)
		.is_some_and(|uri| {
			uri.scheme() == "smtp"
				&& uri.password().is_some()
				&& !uri.query_pairs().any(|(key, _)| key == "tls")
		});

	if unencrypted {
		warn!(
			"smtp.connection_uri carries a password but plain smtp:// never encrypts the \
			 connection, so relays that require TLS refuse the login and any other relay may \
			 receive the password in the clear. Add the query parameter tls=required for \
			 STARTTLS (usually port 587), or use smtps:// for implicit TLS (usually port 465), \
			 then restart the server."
		);
	}
}

/// Validates an MSC4439 `pgp_key`: a URI, never inline key material.
fn validate_pgp_key(value: &str) -> Result {
	if value.contains("BEGIN PGP") {
		return Err!(
			"must be a URI, not inlined key material; publish the key and reference it by URI \
			 (for example https://example.com/key.asc or openpgp4fpr:<fingerprint>)"
		);
	}

	let uri = Url::parse(value).map_err(|_| {
		err!("must be a URI; a bare fingerprint must be prefixed with `openpgp4fpr:`")
	})?;

	if uri.scheme() == "openpgp4fpr" && !valid_openpgp4fpr(uri.path()) {
		return Err!("`openpgp4fpr:` must be followed by a 40- or 64-character hex fingerprint");
	}

	Ok(())
}

fn valid_openpgp4fpr(fpr: &str) -> bool {
	matches!(fpr.len(), 40 | 64) && fpr.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Iterates over all the keys in the config file and warns if there is a
/// deprecated key specified
fn warn_deprecated(config: &Config) {
	debug!("Checking for deprecated config keys");
	let found_deprecated_keys = config
		.catchall
		.keys()
		.filter(|key| DEPRECATED_KEYS.iter().any(|s| s == key))
		.inspect(|key| warn!("Config parameter \"{key}\" is deprecated, ignoring."))
		.next()
		.is_some();

	if found_deprecated_keys {
		warn!(
			"Deprecated config keys were found. Read tuwunel config documentation at https://tuwunel.chat/configuration.html and \
			 check your configuration if any new configuration parameters should be adjusted"
		);
	}
}

/// Warns where a pattern option holds text that reads as a plain name.
///
/// These options are regular expressions, so an unescaped dot matches any
/// character and an entry typed as a plain name therefore matches more than it
/// names. Only escaping is suggested: whether the pattern should also be
/// anchored depends on what the operator meant it to match, and a substring
/// match is sometimes the intent.
fn warn_literal_patterns(config: &Config) {
	let allowed = &config
		.federation
		.allowed_remote_server_names_experimental;

	let directory_servers = &config
		.directory
		.rooms
		.forbidden_remote_server_names;

	let options = [
		("network.dns.passthru_domains", &config.network.dns.passthru_domains),
		("federation.allowed_remote_server_names_experimental", allowed),
		("media.prevent_downloads_from", &config.media.prevent_downloads_from),
		(
			"federation.forbidden_remote_server_names",
			&config.federation.forbidden_remote_server_names,
		),
		("directory.rooms.forbidden_remote_server_names", directory_servers),
		("rooms.forbidden_alias_names", &config.rooms.forbidden_alias_names),
		("registration.forbidden_usernames", &config.registration.forbidden_usernames),
		("rooms.joins.deprioritize_servers", &config.rooms.joins.deprioritize_servers),
		("livekit.remote_publish_servers", &config.livekit.remote_publish_servers),
	];

	options
		.into_iter()
		.flat_map(|(name, regexes)| {
			regexes
				.patterns()
				.iter()
				.map(move |pattern| (name, pattern.as_str()))
		})
		.filter(|(_, pattern)| is_literal_dotted(pattern))
		.for_each(warn_literal_pattern);
}

/// Whether a pattern is a plain dotted name rather than an expression.
///
/// True only for a pattern holding a dot, holding something more than dots, and
/// built from characters a server name or a localpart may contain, none of which
/// carry regex meaning. Anything using regex syntax of its own is left alone,
/// `+` included, as is a pattern of bare dots, which is the any-character idiom
/// rather than a name.
fn is_literal_dotted(pattern: &str) -> bool {
	let nameable =
		|c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '=' | '/');

	pattern.contains('.')
		&& pattern.chars().any(|c| c.is_ascii_alphanumeric())
		&& pattern.chars().all(nameable)
}

fn warn_literal_pattern((name, pattern): (&str, &str)) {
	let escaped = pattern.replace('.', "\\.");

	// Interpolated rather than carried as fields: the admin-room capture surface
	// renders only the message, and this one is unactionable without all three.
	warn!(
		"Config option {name:?} holds the pattern {pattern:?}, which is a regular expression: \
		 its unescaped dots match any character, so it matches more than the name it reads as. \
		 To match the dots literally, write it as {escaped:?}, quoted exactly as shown."
	);
}

/// iterates over all the catchall keys (unknown config options) and warns or
/// errors if there are any.
fn warn_unknown_key(config: &Config) -> Result {
	debug!("Checking for unknown config keys");
	let known_keys =
		RegexSet::new(KNOWN_KEYS).expect("Invalid regular expression set construction");

	let unknown_keys = config
		.catchall
		.keys()
		.filter(|key| !known_keys.is_match(key))
		.inspect(|key| {
			if config.configuration.error_on_unknown_opts {
				error!("Config parameter \"{key}\" is unknown to tuwunel");
			} else {
				warn!("Config parameter \"{key}\" is unknown to tuwunel, ignoring.");
			}
		})
		.collect_vec();

	if !unknown_keys.is_empty() && config.configuration.error_on_unknown_opts {
		Err!("Unknown config options were found: {unknown_keys:?}")
	} else {
		Ok(())
	}
}
