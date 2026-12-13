//! The avatar a new account takes from its identity provider.
//!
//! Registration fetches the picture the provider's claims name and imports it
//! as the account's avatar. A picture that cannot be fetched or imported
//! leaves the account without one.

use std::time::Duration;

use bytes::Bytes;
use reqwest::{
	Client,
	header::{CONTENT_TYPE, HeaderValue},
};
use ruma::{Mxc, MxcUri, UserId};
use tuwunel_core::{
	Err, Result, debug_warn, err, format_small_string,
	smallstr::SmallString,
	utils,
	utils::{
		content_disposition::{
			content_type_class_is, content_type_lowercase, make_content_disposition,
		},
		result::FlatOk,
	},
	warn,
};
use tuwunel_service::{
	Services,
	client::read_response_capped,
	media::MXC_LENGTH,
	oauth::{Provider, UserInfo},
};
use url::Url;

type ContentType = SmallString<[u8; 16]>;
type LocalMxc = SmallString<[u8; 64]>;

// A stalled picture host delays a sign-in by at most this, and the avatar stays.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// A picture fetched from the provider.
struct Picture {
	bytes: Bytes,
	content_type: ContentType,
}

/// Import a new account's avatar from the picture the provider's claims name.
///
/// A picture that is missing or cannot be fetched leaves the account without
/// an avatar, and a failed import is logged and does the same.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub(super) async fn registered_avatar(
	services: &Services,
	provider: &Provider,
	user_id: &UserId,
	userinfo: &UserInfo,
) {
	let Some(picture) = claimed_picture(services, provider, userinfo).await else {
		return;
	};

	import(services, user_id, &picture)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "Failed to import the provider's picture."))
		.ok();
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
/// The provider's own origins are reached through the client that already
/// serves its token and userinfo requests. Any other origin is screened as
/// remote media is: the media client refuses `ip_range_denylist` addresses
/// and checks redirects, and the URL's host and the answering address are
/// checked too. The response must be a nonempty image no larger than the client
/// upload limit, arriving within [`PICTURE_TIMEOUT`].
#[tracing::instrument(level = "debug", skip_all)]
async fn fetch(services: &Services, provider: &Provider, url: &str) -> Result<Picture> {
	let url = Url::parse(url)?;
	let get = |client: &Client, url: Url| client.get(url).timeout(PICTURE_TIMEOUT);

	let response = match on_provider_origin(provider, &url) {
		| true => get(&services.client.oauth, url).send().await?,
		| false =>
			services
				.client
				.send_screened(get(&services.client.extern_media, url))
				.await?,
	};

	let response = response.error_for_status()?;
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

	Ok(Picture { bytes, content_type })
}

/// Whether `url` shares an origin with an endpoint the server reaches at the
/// provider.
///
/// The authorization endpoint is left out: only the user's browser visits it.
fn on_provider_origin(provider: &Provider, url: &Url) -> bool {
	let origin = url.origin();

	[
		&provider.issuer_url,
		&provider.token_url,
		&provider.userinfo_url,
		&provider.revocation_url,
		&provider.introspection_url,
	]
	.into_iter()
	.flatten()
	.any(|endpoint| endpoint.origin() == origin)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn import(services: &Services, user_id: &UserId, picture: &Picture) -> Result {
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
		.set_avatar_url(user_id, Some(<&MxcUri>::from(mxc_uri.as_str())), None)
		.await
}
