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
use futures::{FutureExt, future::join};
use reqwest::{
	Error as ReqwestError, Response,
	header::{CONTENT_TYPE, HeaderValue, LOCATION},
};
use ruma::{Mxc, MxcUri, OwnedMxcUri, UserId, profile::ProfileFieldName};
use tokio::time::timeout;
use tuwunel_core::{
	Err, Error, Result, boxed,
	config::ProfileUpdate,
	debug_warn, err, format_small_string, implement,
	result::NotFound,
	smallstr::SmallString,
	utils::{
		BoolExt, OptionExt,
		content_disposition::{
			content_type_class_is, content_type_lowercase, make_content_disposition,
		},
		hash::sha256::{Digest, hash},
		random_string,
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
	profile::{Swap, WrittenFields},
};
use url::Url;

type ContentType = SmallString<[u8; 16]>;
type LocalMxc = SmallString<[u8; 64]>;
type CurrentAvatar = (Option<OwnedMxcUri>, Option<SyncedAvatar>);
type DecidedName<'a> = Decided<Cow<'a, str>, String>;
type DecidedAvatar = Decided<SyncedAvatar, OwnedMxcUri>;
type Applied = (WrittenFields, Option<OwnedMxcUri>);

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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
	/// Leave the field, and its recorded agreement, as they are.
	Leave,

	/// The field already holds the provider's value; record the agreement.
	Reconcile,

	/// Write the provider's value and record the agreement.
	Write,
}

/// What one returning sign-in refreshes the profile from.
///
/// Everything is borrowed from the sign-in, the picture included: it was
/// fetched before the session's commit, so the refresh under the identity's
/// lock never waits on the provider.
#[derive(Clone, Copy)]
struct Refresh<'a> {
	services: &'a Services,
	provider: &'a Provider,
	user_id: &'a UserId,
	userinfo: &'a UserInfo,

	/// The picture fetched ahead of the sign-in's commit, if any.
	picture: Option<&'a Picture>,
}

/// One field's step as a sign-in decided it, before anything is written.
///
/// The value the field held when read rides along, because the write goes
/// through only while the field still holds it: a writer that changed it
/// since keeps its change.
struct Decided<Claim, Held> {
	step: Step,

	/// The provider's value as the field's record holds it.
	claim: Claim,

	/// The field's value when read, which a write must still find.
	held: Option<Held>,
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

	let picture = picture.or(fetched.as_ref());
	let avatar_url = picture
		.map_async(|picture| imported(services, user_id, picture))
		.await
		.flatten();

	let avatar = picture
		.filter(|_| avatar_url.is_some())
		.map_or(SyncedAvatar::Absent, |picture| SyncedAvatar::Sha256(picture.sha256));

	let displayname = displayname_record(services, user_id, userinfo.name.as_deref());

	Session {
		synced_displayname: displayname.into(),
		synced_avatar: avatar.into(),
		synced_avatar_url: avatar_url,
		..session
	}
}

/// Store a picture as a new account's avatar, returning the avatar URL once it
/// is set.
///
/// Registration leaves the account without one, so the avatar is set only
/// while it is still absent.
#[tracing::instrument(level = "debug", skip_all)]
async fn imported(
	services: &Services,
	user_id: &UserId,
	picture: &Picture,
) -> Option<OwnedMxcUri> {
	let avatar_url = stored(services, user_id, picture).await?;
	let swap = (ProfileFieldName::AvatarUrl, None, avatar_url.as_str());
	let written = written(services, user_id, [swap]).await;

	written
		.contains(&ProfileFieldName::AvatarUrl)
		.then_some(avatar_url)
}

/// Store a picture as local media, returning its MXC URI.
///
/// A picture that fails to store is logged, and nothing is returned.
async fn stored(services: &Services, user_id: &UserId, picture: &Picture) -> Option<OwnedMxcUri> {
	store(services, user_id, picture)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to store the provider's picture."))
		.ok()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store(services: &Services, user_id: &UserId, picture: &Picture) -> Result<OwnedMxcUri> {
	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &random_string(MXC_LENGTH),
	};

	let content_type = Some(picture.content_type.as_str());
	let content_disposition = make_content_disposition(None, content_type, None);

	services
		.media
		.create(&mxc, Some(user_id), Some(&content_disposition), content_type, &picture.bytes)
		.await?;

	let mxc_uri: LocalMxc = format_small_string!("{mxc}");
	let mxc_uri = mxc_uri.as_str().into();

	Ok(mxc_uri)
}

/// Write profile fields, each while it still holds its expected value.
///
/// Returns the fields written; a failed write is logged and writes none.
#[tracing::instrument(level = "debug", skip_all)]
async fn written(
	services: &Services,
	user_id: &UserId,
	swaps: impl IntoIterator<Item = Swap<'_>, IntoIter: Send> + Send,
) -> WrittenFields {
	services
		.profile
		.set_profile_keys_if(user_id, swaps, None)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to write the provider's profile."))
		.unwrap_or_default()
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
			synced_avatar_url: previous.synced_avatar_url,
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

	let refresh = Refresh {
		services,
		provider,
		user_id,
		userinfo,
		picture,
	};

	services
		.oauth
		.sessions
		.update_identity_session(unique_id, sess_id, |current| refresh.refreshed(current))
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to record the refreshed profile."))
		.ok();
}

/// Apply the refresh to the identity's session, returning the session when a
/// record changed.
///
/// Both fields are decided before either is written, then written together,
/// so each joined room takes one member event. Each field's record advances
/// from that field's own outcome.
#[implement(Refresh, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn refreshed(&self, current: Session) -> Option<Session> {
	let synced_displayname = current.synced_displayname.as_deref();
	let displayname = self.decided_displayname(synced_displayname);
	let avatar = self.decided_avatar(current.synced_avatar);
	let (displayname, avatar) = join(displayname, avatar).await;
	let last_avatar_url = current.synced_avatar_url.as_deref();
	let (written, avatar_url) = self
		.applied(displayname.as_ref(), avatar.as_ref(), last_avatar_url)
		.await;

	let displayname = displayname
		.filter(|decided| agreed(decided.step, written.contains(&ProfileFieldName::DisplayName)))
		.map(|decided| decided.claim)
		.filter(|claim| synced_displayname != Some(claim.as_ref()))
		.map(|claim| SyncedDisplayname::from(claim.as_ref()));

	let avatar = avatar
		.filter(|decided| agreed(decided.step, avatar_url.is_some()))
		.map(|decided| (decided.claim, avatar_url.or(decided.held)))
		.filter(|(claim, avatar_url)| {
			current.synced_avatar != Some(*claim) || current.synced_avatar_url != *avatar_url
		});

	let changed = displayname.is_some() || avatar.is_some();
	let (avatar, avatar_url) = avatar.unzip();

	changed.then(|| Session {
		synced_displayname: displayname.or(current.synced_displayname),
		synced_avatar: avatar.or(current.synced_avatar),
		synced_avatar_url: avatar_url.unwrap_or(current.synced_avatar_url),
		..current
	})
}

/// Decide the display name's step from the `name` claim.
///
/// Nothing is decided when the refresh is off, the claim is missing or blank,
/// or the name cannot be read; the field and its record then stay.
#[implement(Refresh, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn decided_displayname(&self, synced: Option<&str>) -> Option<DecidedName<'a>> {
	let Self {
		services, provider, user_id, userinfo, ..
	} = *self;

	let mode = provider.update_displayname;
	let name = userinfo
		.name
		.as_deref()
		.filter(|name| !name.trim().is_empty())
		.filter(|_| mode != ProfileUpdate::Never)?;

	let held = services
		.profile
		.displayname(user_id)
		.await
		.optional()
		.inspect_err(|error| warn!(%user_id, %error, "Failed to read the display name."))
		.ok()?;

	let claim = displayname_import(services, user_id, Some(name));
	let step = decide(mode, Some(claim.as_ref()), held.as_deref(), synced);

	Some(Decided { step, claim, held })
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

/// Decide the avatar's step from the picture fetched for the sign-in.
///
/// Nothing is decided when the refresh is off, there is no picture, or the
/// avatar URL cannot be read; the field and its record then stay.
#[implement(Refresh, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn decided_avatar(&self, synced: Option<SyncedAvatar>) -> Option<DecidedAvatar> {
	let Self { services, provider, user_id, picture, .. } = *self;
	let mode = provider.update_avatar;
	let picture = picture.filter(|_| mode != ProfileUpdate::Never)?;
	let (held, current) = current_avatar(services, user_id)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to read the avatar."))
		.ok()?;

	let claim = SyncedAvatar::Sha256(picture.sha256);
	let step = decide(mode, Some(claim), current, synced);

	Some(Decided { step, claim, held })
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

	let digest = local_digest(services, &avatar_url)
		.await
		.map(SyncedAvatar::Sha256);

	Ok((Some(avatar_url), digest))
}

/// The SHA-256 of media stored on this server.
///
/// Another server's media, or media that cannot be read, has none.
#[tracing::instrument(level = "debug", skip_all)]
async fn local_digest(services: &Services, avatar_url: &MxcUri) -> Option<Digest> {
	Mxc::try_from(avatar_url)
		.ok()
		.filter(|mxc| services.globals.server_is_ours(mxc.server_name))
		.map_async(async |mxc| services.media.get_stored(&mxc).await.ok())
		.await
		.flatten()
		.map(|media| hash(&media.content))
}

/// Write the fields the sign-in decided to write, as one change.
///
/// The avatar's media is found first. A picture that fails to store drops
/// only the avatar from the change. Returns the fields written, and the avatar
/// URL when the avatar is among them.
#[implement(Refresh, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn applied(
	&self,
	displayname: Option<&DecidedName<'_>>,
	avatar: Option<&DecidedAvatar>,
	last_avatar_url: Option<&MxcUri>,
) -> Applied {
	let avatar = avatar.filter(|avatar| avatar.step == Step::Write);

	// The held avatar already compared unequal to the picture.
	let reusable = last_avatar_url
		.filter(|last| avatar.is_some_and(|avatar| avatar.held.as_deref() != Some(*last)));

	let avatar_url = avatar
		.and(self.picture)
		.map_async(|picture| self.avatar_media(picture, reusable))
		.await
		.flatten();

	let displayname = displayname
		.filter(|displayname| displayname.step == Step::Write)
		.map(|displayname| {
			let held = displayname.held.as_deref();

			(ProfileFieldName::DisplayName, held, displayname.claim.as_ref())
		});

	let avatar = avatar
		.zip(avatar_url.as_deref())
		.map(|(avatar, avatar_url)| {
			let held = avatar.held.as_deref().map(MxcUri::as_str);

			(ProfileFieldName::AvatarUrl, held, avatar_url.as_str())
		});

	let swaps = displayname.into_iter().chain(avatar);
	let written = written(self.services, self.user_id, swaps).await;
	let avatar_url = avatar_url.filter(|_| written.contains(&ProfileFieldName::AvatarUrl));

	(written, avatar_url)
}

/// The local media to set as the avatar for a picture.
///
/// The media last agreed on is reused while its bytes still hash to the
/// picture's, so writing the same picture again stores nothing. Otherwise the
/// picture is stored anew.
#[implement(Refresh, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn avatar_media(
	&self,
	picture: &Picture,
	last_avatar_url: Option<&MxcUri>,
) -> Option<OwnedMxcUri> {
	if let Some(last_avatar_url) = last_avatar_url
		&& local_digest(self.services, last_avatar_url)
			.await
			.eq(&Some(picture.sha256))
	{
		return Some(last_avatar_url.to_owned());
	}

	stored(self.services, self.user_id, picture)
		.boxed() // query-depth firewall
		.await
}

/// Whether a field agrees with the provider after this sign-in.
///
/// It agrees when it already held the provider's value, or when that value
/// was just written.
fn agreed(step: Step, written: bool) -> bool {
	match step {
		| Step::Leave => false,
		| Step::Reconcile => true,
		| Step::Write => written,
	}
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
