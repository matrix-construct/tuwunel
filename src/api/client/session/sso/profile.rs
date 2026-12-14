//! The display name and avatar an account takes from its identity provider.
//!
//! Registration imports both from the provider's claims, and each later
//! sign-in refreshes them per the provider's `update_displayname` and
//! `update_avatar` modes. An identity's session records the values its account
//! last agreed with the provider on. Comparing a field with that record tells
//! an edit by the user or an admin from a value that still follows the
//! provider.

use std::{borrow::Cow, time::Duration};

use bytes::Bytes;
use futures::FutureExt;
use reqwest::{
	Error as ReqwestError, Response,
	header::{CONTENT_TYPE, HeaderValue, LOCATION},
};
use ruma::{Mxc, MxcUri, OwnedMxcUri, UserId};
use tokio::time::timeout;
use tuwunel_core::{
	Err, Error, Result, boxed,
	config::ProfileUpdate,
	debug_warn, err, format_small_string,
	result::NotFound,
	smallstr::SmallString,
	utils,
	utils::{
		BoolExt, OptionExt,
		content_disposition::{
			content_type_class_is, content_type_lowercase, make_content_disposition,
		},
		hash::sha256::{Digest, hash},
		result::FlatOk,
		url::same_http_origin,
	},
	warn,
};
use tuwunel_service::{
	Services,
	client::{is_followed_redirect, read_response_capped},
	media::MXC_LENGTH,
	oauth::{Provider, Session, SessionId, SyncedAvatar, SyncedDisplayname, UserInfo, unique_id},
};
use url::Url;

type ContentType = SmallString<[u8; 16]>;
type LocalMxc = SmallString<[u8; 64]>;
type CurrentAvatar = (Option<OwnedMxcUri>, Option<SyncedAvatar>);

pub(super) struct Completion<'a> {
	pub provider: &'a Provider,
	pub unique_id: &'a str,
	pub session: &'a Session,
	pub picture: Option<&'a Picture>,
	pub create: bool,
}

// Bound each picture fetch separately, including a refetch after a provider chain.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// A picture fetched from the provider.
///
/// Its digest is what the refresh compares and records, since stored media
/// carries none.
pub(super) struct Picture {
	bytes: Bytes,
	content_type: ContentType,
	sha256: Digest,
}

/// What a sign-in does with one profile field.
///
/// Only `Reconcile` and a `Write` that succeeds change the recorded agreement.
#[derive(Debug, Eq, PartialEq)]
enum Step {
	/// Leave the field, and its recorded agreement, as they are.
	Leave,

	/// The field already holds the provider's value; record the agreement.
	Reconcile,

	/// Write the provider's value and record the agreement.
	Write,
}

/// Fetch the picture the provider's claims name ahead of the sign-in's commit.
///
/// Fetching outside the identity's lock keeps a slow picture host from holding
/// it. Under "never" nothing is fetched here; a registering sign-in fetches for
/// itself.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn prefetched_picture(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Option<Picture> {
	provider
		.update_avatar
		.ne(&ProfileUpdate::Never)
		.then_async(|| claimed_picture(services, provider, userinfo))
		.await
		.flatten()
}

/// Fetch the picture the provider's claims name, if any.
///
/// A picture that cannot be fetched is logged and treated as no picture, which
/// leaves the avatar as it is.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		idp_id = provider.id(),
	),
)]
async fn claimed_picture(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Option<Picture> {
	let url = userinfo
		.avatar_url
		.as_deref()
		.or(userinfo.picture.as_deref())?;

	fetch(services, provider, url)
		.await
		.inspect_err(|error| debug_warn!(%url, %error, "Skipping the provider's picture."))
		.ok()
}

/// Fetch a picture through the client that suits its origin.
///
/// The provider's own origins are reached without the denylist, as its token
/// and userinfo requests are. Any other origin is screened as remote media is:
/// the media client refuses `ip_range_denylist` addresses and checks redirects,
/// and the URL's host and the answering address are checked too. The response
/// must be a nonempty image no larger than the client upload limit, and all of
/// it, redirects included, must arrive within [`PICTURE_TIMEOUT`], as must
/// each request alone.
#[tracing::instrument(level = "debug", skip_all)]
async fn fetch(services: &Services, provider: &Provider, url: &str) -> Result<Picture> {
	timeout(PICTURE_TIMEOUT, download(services, provider, url))
		.await
		.map_err(|_| err!(BadServerResponse("The picture did not arrive in time.")))?
}

#[tracing::instrument(level = "debug", skip_all)]
async fn download(services: &Services, provider: &Provider, url: &str) -> Result<Picture> {
	let url = Url::parse(url)?;
	let response = match on_provider_origin(provider, &url) {
		| true => from_provider(services, url).await?,
		| false => screened(services, url).await?,
	};

	// A redirect still here had a location the client could not resolve.
	if is_followed_redirect(response.status()) {
		return Err!(BadServerResponse("The picture's redirect has no usable location."));
	}

	let response = response
		.error_for_status()
		.map_err(ReqwestError::without_url)?;

	let content_type = response
		.headers()
		.get(CONTENT_TYPE)
		.map(HeaderValue::to_str)
		.flat_ok()
		.filter(|content_type| content_type_class_is(content_type, "image"))
		// Stored lowercase, since the media service matches `image/` exactly.
		.map(|content_type| content_type_lowercase(content_type).collect())
		.ok_or_else(|| err!(BadServerResponse("The picture is not an image.")))?;

	let limit = services.server.config.http.max_request_size;
	let bytes = read_response_capped(response, limit).await?;

	if bytes.is_empty() {
		return Err!(BadServerResponse("The picture is empty."));
	}

	let sha256 = hash(&bytes);

	Ok(Picture { bytes, content_type, sha256 })
}

/// Whether `url` shares an origin with an endpoint the server reaches at the
/// provider.
///
/// The authorization endpoint is left out: only the user's browser visits it.
fn on_provider_origin(provider: &Provider, url: &Url) -> bool {
	[
		&provider.issuer_url,
		&provider.token_url,
		&provider.userinfo_url,
		&provider.revocation_url,
		&provider.introspection_url,
	]
	.into_iter()
	.flatten()
	.any(|endpoint| same_http_origin(endpoint, url))
}

/// Request a picture on the provider's origin.
///
/// The client follows redirects on the origin the request started at. The
/// first redirect leaving it goes to the screened media client, so the
/// unscreened client never requests anything past the provider.
#[tracing::instrument(level = "debug", skip_all)]
async fn from_provider(services: &Services, url: Url) -> Result<Response> {
	let response = services
		.client
		.oauth_media
		.get(url)
		.timeout(PICTURE_TIMEOUT)
		.send()
		.await
		.map_err(ReqwestError::without_url)?;

	if !is_followed_redirect(response.status()) {
		return Ok(response);
	}

	let location = response
		.headers()
		.get(LOCATION)
		.map(HeaderValue::to_str)
		.flat_ok()
		.map(|location| response.url().join(location))
		.flat_ok_or_else(|| err!(BadServerResponse("The picture's redirect has no location.")))?;

	screened(services, location).await
}

/// Request a picture through the screened media client.
///
/// A request error drops its URL, as the provider-origin path's do.
#[tracing::instrument(level = "debug", skip_all)]
async fn screened(services: &Services, url: Url) -> Result<Response> {
	let request = services
		.client
		.extern_media
		.get(url)
		.timeout(PICTURE_TIMEOUT);

	services
		.client
		.send_screened(request)
		.await
		.map_err(|error| match error {
			| Error::Reqwest(error) => Error::Reqwest(error.without_url()),
			| error => error,
		})
}

/// Import a new account's avatar and record what registration gave it.
///
/// The picture is the one fetched ahead of the commit, or under "never" one
/// fetched now. The display name recorded is the one registration derives from
/// the `name` claim. An account whose picture is missing or fails to import
/// starts without an avatar, and that is recorded too, so a later sign-in
/// fills it.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub(super) async fn registered_profile(
	services: &Services,
	provider: &Provider,
	user_id: &UserId,
	userinfo: &UserInfo,
	picture: Option<&Picture>,
	session: Session,
) -> Session {
	let fetched = provider
		.update_avatar
		.eq(&ProfileUpdate::Never)
		.then_async(|| claimed_picture(services, provider, userinfo))
		.await
		.flatten();

	let avatar = picture
		.or(fetched.as_ref())
		.map_async(async |picture| {
			imported(services, user_id, picture, None)
				.await
				.then_some(SyncedAvatar::Sha256(picture.sha256))
		})
		.await
		.flatten()
		.unwrap_or(SyncedAvatar::Absent);

	let displayname = displayname_record(services, user_id, userinfo.name.as_deref());

	Session {
		synced_displayname: displayname.into(),
		synced_avatar: avatar.into(),
		..session
	}
}

/// Store a picture as the account's avatar while it still holds `expected`.
///
/// Returns whether the picture became the avatar. Otherwise the avatar stays
/// as it was: a failed import is logged, and an avatar changed since `expected`
/// was read is kept.
async fn imported(
	services: &Services,
	user_id: &UserId,
	picture: &Picture,
	expected: Option<&MxcUri>,
) -> bool {
	import(services, user_id, picture, expected)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to import the provider's picture."))
		.unwrap_or(false)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn import(
	services: &Services,
	user_id: &UserId,
	picture: &Picture,
	expected: Option<&MxcUri>,
) -> Result<bool> {
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &utils::random_string(MXC_LENGTH),
	};

	let content_type = Some(picture.content_type.as_str());
	let content_disposition = make_content_disposition(None, content_type, None);

	services
		.media
		.create(&mxc, Some(user_id), Some(&content_disposition), content_type, &picture.bytes)
		.await?;

	let mxc_uri: LocalMxc = format_small_string!("{mxc}");

	services
		.profile
		.set_avatar_url_if(user_id, expected, <&MxcUri>::from(mxc_uri.as_str()), None)
		.await
}

fn displayname_record(
	services: &Services,
	user_id: &UserId,
	name: Option<&str>,
) -> SyncedDisplayname {
	displayname_import(services, user_id, name)
		.as_ref()
		.into()
}

/// The display name registration derives from a `name` claim, suffix included.
///
/// Registration, the refresh, and the fallback for a session stored before the
/// record existed all compare against this one derivation, so a name any of
/// them wrote matches byte for byte.
fn displayname_import<'a>(
	services: &Services,
	user_id: &'a UserId,
	name: Option<&'a str>,
) -> Cow<'a, str> {
	let omit_suffix = false;

	services
		.users
		.registration_displayname(user_id, name, omit_suffix)
}

/// Carry what the identity's account last agreed on into its new session.
///
/// A session a sign-in stored before these values were recorded resolves them
/// once from its last claims: the display name registration would derive from
/// them, and no avatar when they named no picture or the account has none. Any
/// other session for the account carries its values as they are, unknown ones
/// included. So an account linked or adopted since starts with nothing agreed,
/// as an account with no previous session does.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub(super) async fn carried_profile(
	services: &Services,
	user_id: &UserId,
	previous: Option<Session>,
	session: Session,
) -> Session {
	let same_account = |previous: &Session| previous.user_id.as_deref().eq(&Some(user_id));

	let Some(previous) = previous.filter(same_account) else {
		return session;
	};

	if !predating_sign_in(&previous) {
		return Session {
			synced_displayname: previous.synced_displayname,
			synced_avatar: previous.synced_avatar,
			..session
		};
	}

	let Some(claims) = previous.user_info else {
		return session;
	};

	let displayname = displayname_record(services, user_id, claims.name.as_deref());
	let pictureless = claims.avatar_url.is_none() && claims.picture.is_none();
	let avatarless = pictureless
		|| services
			.profile
			.avatar_url(user_id)
			.await
			.is_not_found();

	Session {
		synced_displayname: displayname.into(),
		synced_avatar: avatarless.then_some(SyncedAvatar::Absent),
		..session
	}
}

/// Whether a session stored before the records existed was stored by a sign-in.
///
/// The previous release stored an identity's session at sign-in, with the
/// provider's token response, or at adoption from a migrated database, with
/// the subject alone. Only a sign-in's claims tell what registration gave the
/// account.
fn predating_sign_in(session: &Session) -> bool {
	let signed_in = session.access_token.is_some() || session.id_token.is_some();

	session.predates_records && signed_in
}

/// Apply each provider's changes before the next compares the profile.
///
/// A failed refresh leaves the remaining providers and the sign-in free to proceed.
/// A suspended account keeps its profile and records, since its joined rooms
/// cannot follow a change; a sign-in after the suspension refreshes both.
#[boxed] // query-depth firewall
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn complete_profile(
	services: &Services,
	current: Completion<'_>,
	pending: &[SessionId],
) {
	let Some(user_id) = current.session.user_id.as_deref() else {
		return;
	};

	if services.users.is_suspended(user_id).await {
		return;
	}

	for id in pending {
		if let Err(error) = refresh_deferred(services, user_id, id).await
			&& !error.is_missing()
		{
			warn!(%user_id, %error, "Failed to refresh an earlier provider's profile.");
		}
	}

	if !current.create {
		refresh_profile(
			services,
			current.provider,
			current.unique_id,
			current.session,
			current.picture,
		)
		.await;
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refresh_deferred(services: &Services, user_id: &UserId, id: &str) -> Result {
	let sessions = &services.oauth.sessions;
	let session = sessions.get(id).await?;

	if session.sess_id.as_deref() != Some(id) || session.user_id.as_deref() != Some(user_id) {
		return Ok(());
	}

	let provider = sessions.provider(&session).await?;
	let identity = unique_id((&provider, &session))?;
	let Some(userinfo) = session.user_info.as_ref() else {
		return Ok(());
	};

	let picture = prefetched_picture(services, &provider, userinfo).await;

	refresh_profile(services, &provider, &identity, &session, picture.as_ref()).await;
	Ok(())
}

/// Refresh a returning account's display name and avatar from its provider.
///
/// The refresh runs under the identity's lock against the session as stored,
/// so another sign-in cannot commit between a profile write and its record.
/// Once another sign-in has replaced the session, that one refreshes instead.
/// A field whose refresh fails is logged and left.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		user_id = ?session.user_id,
	),
)]
async fn refresh_profile(
	services: &Services,
	provider: &Provider,
	unique_id: &str,
	session: &Session,
	picture: Option<&Picture>,
) {
	let (Some(sess_id), Some(user_id), Some(userinfo)) = (
		session.sess_id.as_deref(),
		session.user_id.as_deref(),
		session.user_info.as_ref(),
	) else {
		return;
	};

	let refresh = async |current: Session| {
		let displayname = refreshed_displayname(
			services,
			provider.update_displayname,
			user_id,
			userinfo,
			current.synced_displayname.as_deref(),
		)
		.await;

		let avatar = refreshed_avatar(
			services,
			provider.update_avatar,
			user_id,
			picture,
			current.synced_avatar,
		)
		.await;

		let changed = displayname.is_some() || avatar.is_some();

		changed.then(|| Session {
			synced_displayname: displayname.or(current.synced_displayname),
			synced_avatar: avatar.or(current.synced_avatar),
			..current
		})
	};

	services
		.oauth
		.sessions
		.update_identity_session(unique_id, sess_id, refresh)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to record the refreshed profile."))
		.ok();
}

/// Refresh the display name, returning its new agreed value if that changed.
///
/// Nothing is returned, so the recorded agreement stands, when the refresh is
/// off, has no claim to apply, or fails. The same holds under "if_matching"
/// for a name changed since that agreement.
#[tracing::instrument(level = "debug", skip_all)]
async fn refreshed_displayname(
	services: &Services,
	mode: ProfileUpdate,
	user_id: &UserId,
	userinfo: &UserInfo,
	synced: Option<&str>,
) -> Option<SyncedDisplayname> {
	let name = userinfo
		.name
		.as_deref()
		.filter(|name| !name.trim().is_empty())
		.filter(|_| mode != ProfileUpdate::Never)?;

	let current = services
		.profile
		.displayname(user_id)
		.await
		.optional()
		.inspect_err(|error| warn!(%user_id, %error, "Failed to read the display name."))
		.ok()?;

	let current = current.as_deref();
	let import = displayname_import(services, user_id, Some(name));
	let import = import.as_ref();
	let agreed = match decide(mode, Some(import), current, synced) {
		| Step::Leave => false,
		| Step::Reconcile => true,
		| Step::Write => services
			.profile
			.set_displayname_if(user_id, current, import, None)
			.await
			.inspect_err(|error| warn!(%user_id, %error, "Failed to refresh the display name."))
			.unwrap_or(false),
	};

	let changed = agreed && synced != Some(import);

	changed.then(|| import.into())
}

/// The step a sign-in takes for one field.
///
/// `claim` is the provider's value as the field would hold it, `current` the
/// field's value, and `synced` the value the field last agreed with the
/// provider on. A `current` of `None` equals no `claim`, and a `synced` of
/// `None` is unknown, so it never counts as agreement.
fn decide<T: Copy + Eq>(
	mode: ProfileUpdate,
	claim: Option<T>,
	current: Option<T>,
	synced: Option<T>,
) -> Step {
	let unchanged = claim.is_some() && current == claim;
	let undrifted = synced.is_some() && current == synced;

	match mode {
		| ProfileUpdate::Never => Step::Leave,
		| _ if claim.is_none() => Step::Leave,
		| _ if unchanged => Step::Reconcile,
		| ProfileUpdate::Always => Step::Write,
		| ProfileUpdate::IfMatching if undrifted => Step::Write,
		| ProfileUpdate::IfMatching => Step::Leave,
	}
}

/// Refresh the avatar, returning its new agreed value if that changed.
///
/// Nothing is returned, so the recorded agreement stands, when the refresh is
/// off, has no picture, or fails. The same holds under "if_matching" for an
/// avatar changed since that agreement.
#[tracing::instrument(level = "debug", skip_all)]
async fn refreshed_avatar(
	services: &Services,
	mode: ProfileUpdate,
	user_id: &UserId,
	picture: Option<&Picture>,
	synced: Option<SyncedAvatar>,
) -> Option<SyncedAvatar> {
	let picture = picture.filter(|_| mode != ProfileUpdate::Never)?;
	let (avatar_url, current) = current_avatar(services, user_id)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to read the avatar."))
		.ok()?;

	let claim = SyncedAvatar::Sha256(picture.sha256);
	let agreed = match decide(mode, Some(claim), current, synced) {
		| Step::Leave => false,
		| Step::Reconcile => true,
		| Step::Write => imported(services, user_id, picture, avatar_url.as_deref()).boxed().await,
	};

	let changed = agreed && synced != Some(claim);

	changed.then_some(claim)
}

/// The avatar URL, and the avatar as the refresh compares it.
///
/// The compared avatar is `None` where it cannot be read: only an avatar
/// stored on this server is compared, and another server's is never fetched
/// for it.
#[tracing::instrument(level = "debug", skip_all)]
async fn current_avatar(services: &Services, user_id: &UserId) -> Result<CurrentAvatar> {
	let Some(avatar_url) = services
		.profile
		.avatar_url(user_id)
		.await
		.optional()?
	else {
		return Ok((None, Some(SyncedAvatar::Absent)));
	};

	let digest = Mxc::try_from(&*avatar_url)
		.ok()
		.filter(|mxc| services.globals.server_is_ours(mxc.server_name))
		.map_async(async |mxc| services.media.get_stored(&mxc).await.ok())
		.await
		.flatten()
		.map(|media| SyncedAvatar::Sha256(hash(&media.content)));

	Ok((Some(avatar_url), digest))
}

#[cfg(test)]
mod tests {
	use std::fmt::Debug;

	use tuwunel_core::config::ProfileUpdate::{Always, IfMatching, Never};
	use tuwunel_service::oauth::SyncedAvatar::{Absent, Sha256};

	use super::{
		Step,
		Step::{Leave, Reconcile, Write},
		decide,
	};

	// A claim, the current value and the agreed value, with the step taken
	// under "never", "if_matching" and "always".
	type Row<T> = (Option<T>, Option<T>, Option<T>, [Step; 3]);

	const PROVIDER: Option<&str> = Some("provider's");
	const EARLIER: Option<&str> = Some("provider's earlier");
	const USER: Option<&str> = Some("user's");

	#[test]
	fn display_name_steps() {
		assert_steps([
			(None, USER, EARLIER, [Leave, Leave, Leave]),
			(None, EARLIER, EARLIER, [Leave, Leave, Leave]),
			(PROVIDER, PROVIDER, EARLIER, [Leave, Reconcile, Reconcile]),
			(PROVIDER, PROVIDER, None, [Leave, Reconcile, Reconcile]),
			(PROVIDER, EARLIER, EARLIER, [Leave, Write, Write]),
			(PROVIDER, USER, EARLIER, [Leave, Leave, Write]),
			(PROVIDER, USER, None, [Leave, Leave, Write]),
			(PROVIDER, None, EARLIER, [Leave, Leave, Write]),
			(PROVIDER, None, None, [Leave, Leave, Write]),
		]);
	}

	// The avatar rows add an account without an avatar, and one whose avatar
	// cannot be read (a current value of `None`).
	#[test]
	fn avatar_steps() {
		let (new, old) = (Some(Sha256([1; 32])), Some(Sha256([2; 32])));

		assert_steps([
			(None, Some(Absent), Some(Absent), [Leave, Leave, Leave]),
			(new, new, Some(Absent), [Leave, Reconcile, Reconcile]),
			(new, Some(Absent), Some(Absent), [Leave, Write, Write]),
			(new, old, old, [Leave, Write, Write]),
			(new, Some(Absent), old, [Leave, Leave, Write]),
			(new, old, Some(Absent), [Leave, Leave, Write]),
			(new, Some(Absent), None, [Leave, Leave, Write]),
			(new, None, old, [Leave, Leave, Write]),
			(new, None, None, [Leave, Leave, Write]),
		]);
	}

	fn assert_steps<T: Copy + Debug + Eq, const N: usize>(rows: [Row<T>; N]) {
		for (claim, current, synced, steps) in rows {
			for (mode, step) in [Never, IfMatching, Always].into_iter().zip(steps) {
				let label = format!("{mode:?}: {claim:?}, {current:?}, {synced:?}");

				assert_eq!(decide(mode, claim, current, synced), step, "{label}");
			}
		}
	}
}
