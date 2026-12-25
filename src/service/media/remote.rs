#[cfg(test)]
mod tests;

use std::{fmt::Debug, time::Duration};

use futures::TryFutureExt;
use http::{
	StatusCode,
	header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderValue},
};
use ruma::{
	Mxc, MxcUri, ServerName,
	api::{
		OutgoingRequest,
		client::media,
		error::ErrorKind::{NotFound, NotYetUploaded, TooLarge, Unknown, Unrecognized},
		federation,
		federation::authenticated_media::{Content, FileOrLocation},
	},
	http_headers::ContentDisposition,
};
use tuwunel_core::{
	Err, Error, Result, debug_warn, err, implement,
	utils::{BoolExt, content_disposition::make_content_disposition},
};
use url::Url;

use super::{
	Animate, Dim, Fetched, MAX_UPLOAD_WAIT, Media,
	preview::Agent,
	thumbnail::{sequence, unsupported},
};
use crate::{
	client::read_response_capped,
	federation::scheme::{FedAuth, FedPath},
};

/// Which client fetches a media location, and as whom.
///
/// The client and the agent are not independent, so they travel together:
/// only preview media carries a configured agent, and only the extern client
/// serves federation and remote-media downloads.
pub(super) enum Fetch {
	Extern,
	Preview(Agent),
}

/// Fetches a thumbnail at this dimension from the origin server.
///
/// The authenticated endpoint is asked first, falling back to the legacy one
/// only where the peer answers no such media and this server is configured to
/// ask. What the walk filing the answer settled travels back with it, so a
/// caller deciding whether the picture may be served reads no bytes again.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn fetch_remote_thumbnail(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
	dim: &Dim,
	animate: Animate,
) -> Result<Fetched> {
	self.check_fetch_authorized(mxc)?;

	let timeout_ms = timeout_ms.min(MAX_UPLOAD_WAIT);
	let result = self
		.fetch_thumbnail_authenticated(mxc, server, timeout_ms, dim, animate)
		.await;

	if let Err(Error::Request(NotFound, ..)) = &result
		&& self.services.server.config.media.request_legacy
	{
		return self
			.fetch_thumbnail_unauthenticated(mxc, server, timeout_ms, dim, animate)
			.await;
	}

	result
}

/// Fetches the original file from the origin server.
///
/// The authenticated endpoint is asked first, falling back to the legacy one
/// only where the peer answers no such media and this server is configured to
/// ask. What the walk filing the answer settled travels back with it, so a
/// caller deciding whether the picture may be served reads no bytes again.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn fetch_remote_content(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
) -> Result<Fetched> {
	self.check_fetch_authorized(mxc)?;

	let timeout_ms = timeout_ms.min(MAX_UPLOAD_WAIT);
	let result = self
		.fetch_content_authenticated(mxc, server, timeout_ms)
		.await;

	if let Err(Error::Request(NotFound, ..)) = &result
		&& self.services.server.config.media.request_legacy
	{
		return self
			.fetch_content_unauthenticated(mxc, server, timeout_ms)
			.await;
	}

	result
}

#[implement(super::Service)]
async fn fetch_thumbnail_authenticated(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
	dim: &Dim,
	animate: Animate,
) -> Result<Fetched> {
	use federation::authenticated_media::get_content_thumbnail::v1::{Request, Response};

	let request = Request {
		media_id: mxc.media_id.into(),
		method: dim.method.clone().into(),
		width: dim.width.into(),
		height: dim.height.into(),
		animated: animate.into(),
		timeout_ms,
	};

	let Response { content, .. } = self
		.federation_request(mxc, server, request)
		.await
		.map_err(|error| handle_thumbnail_error(mxc, server, error))?;

	match content {
		| FileOrLocation::File(content) =>
			self.handle_thumbnail_file(mxc, dim, content)
				.await,
		| FileOrLocation::Location(location) => self.handle_location(mxc, &location).await,
	}
}

#[implement(super::Service)]
async fn fetch_content_authenticated(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
) -> Result<Fetched> {
	use federation::authenticated_media::get_content::v1::{Request, Response};

	let request = Request {
		media_id: mxc.media_id.into(),
		timeout_ms,
	};

	let Response { content, .. } = self
		.federation_request(mxc, server, request)
		.await
		.map_err(|error| handle_federation_error(mxc, server, error))?;

	match content {
		| FileOrLocation::File(content) => self.handle_content_file(mxc, content).await,
		| FileOrLocation::Location(location) => self.handle_location(mxc, &location).await,
	}
}

#[expect(deprecated)]
#[implement(super::Service)]
async fn fetch_thumbnail_unauthenticated(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
	dim: &Dim,
	animate: Animate,
) -> Result<Fetched> {
	use media::get_content_thumbnail::v3::{Request, Response};

	let request = Request {
		allow_remote: true,
		allow_redirect: false,
		animated: animate.into(),
		method: dim.method.clone().into(),
		width: dim.width.into(),
		height: dim.height.into(),
		server_name: mxc.server_name.into(),
		media_id: mxc.media_id.into(),
		timeout_ms,
	};

	let Response {
		file, content_type, content_disposition, ..
	} = self
		.federation_request(mxc, server, request)
		.await
		.map_err(|error| handle_thumbnail_error(mxc, server, error))?;

	let content = Content { file, content_type, content_disposition };

	self.handle_thumbnail_file(mxc, dim, content)
		.await
}

#[expect(deprecated)]
#[implement(super::Service)]
async fn fetch_content_unauthenticated(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	timeout_ms: Duration,
) -> Result<Fetched> {
	use media::get_content::v3::{Request, Response};

	let request = Request {
		allow_remote: true,
		allow_redirect: false,
		server_name: mxc.server_name.into(),
		media_id: mxc.media_id.into(),
		timeout_ms,
	};

	let Response {
		file, content_type, content_disposition, ..
	} = self
		.federation_request(mxc, server, request)
		.await
		.map_err(|error| handle_federation_error(mxc, server, error))?;

	let content = Content { file, content_type, content_disposition };

	self.handle_content_file(mxc, content).await
}

#[implement(super::Service)]
async fn handle_thumbnail_file(
	&self,
	mxc: &Mxc<'_>,
	dim: &Dim,
	content: Content,
) -> Result<Fetched> {
	let content_disposition = make_content_disposition(
		content.content_disposition.as_ref(),
		content.content_type.as_deref(),
		None,
	);

	let animates = self
		.keeps_remote()
		.await
		.then_async(async || {
			let file = &content.file;
			let walk = sequence(file);
			let content_type = walk.stored_type(content.content_type.as_deref());

			self.upload_thumbnail(mxc, Some(&content_disposition), content_type, dim, file)
				.map_ok(|()| walk.animates())
				.await
		})
		.await
		.transpose()?;

	let media = fetched_media(content, content_disposition);

	Ok(Fetched { media, animates })
}

/// Whether media from other servers is stored once fetched.
///
/// It is served either way. Only a check that finds storage short of space
/// keeps it from being stored.
#[implement(super::Service)]
async fn keeps_remote(&self) -> bool {
	self.storage_is_short()
		.unwrap_or_else(|_| false)
		.await
		.is_false()
}

#[implement(super::Service)]
async fn handle_content_file(&self, mxc: &Mxc<'_>, content: Content) -> Result<Fetched> {
	let content_disposition = make_content_disposition(
		content.content_disposition.as_ref(),
		content.content_type.as_deref(),
		None,
	);

	let animates = self
		.keeps_remote()
		.await
		.then_async(|| {
			self.create(
				mxc,
				None,
				Some(&content_disposition),
				content.content_type.as_deref(),
				&content.file,
			)
		})
		.await
		.transpose()?;

	let media = fetched_media(content, content_disposition);

	Ok(Fetched { media, animates })
}

#[implement(super::Service)]
async fn handle_location(&self, mxc: &Mxc<'_>, location: &str) -> Result<Fetched> {
	let limit = self
		.services
		.server
		.config
		.network
		.http
		.max_response_size;

	let media = self
		.location_request(Fetch::Extern, location, limit)
		.await
		.inspect_err(|error| {
			debug_warn!(%mxc, ?location, ?error, "Fetching media from location failed");
		})
		.map_err(|error| handle_federation_error(mxc, None, error))?;

	// nothing files a redirected object, so no walk of it has happened and the
	// one caller that asks pays for its own
	Ok(Fetched { media, animates: None })
}

/// Assembles what a peer answered into media under the disposition it was
/// filed with.
///
/// The type reported is the one the peer declared, where a thumbnail's row
/// carries whatever its own container named instead. An empty type declares
/// nothing.
fn fetched_media(content: Content, content_disposition: ContentDisposition) -> Media {
	let content_type = content
		.content_type
		.map(Into::into)
		.filter(|content_type: &String| !content_type.is_empty());

	Media {
		content: content.file,
		content_type,
		content_disposition: Some(content_disposition),
	}
}

#[implement(super::Service)]
pub(super) async fn location_request(
	&self,
	fetch: Fetch,
	location: &str,
	limit: usize,
) -> Result<Media> {
	let url = Url::parse(location)
		.map_err(|e| err!(Request(Unknown("Invalid media location URL: {e}"))))?;

	let request = match fetch {
		| Fetch::Extern => self
			.services
			.client
			.extern_media
			.get(url.as_str()),
		| Fetch::Preview(agent) => self.preview_get(&url, agent),
	};

	let response = self
		.services
		.client
		.send_screened(request)
		.await?;

	// an upstream error document must not be relayed as media
	if !response.status().is_success() {
		return Err!(Request(NotFound(debug_warn!(
			status = ?response.status(),
			%url,
			"Fetching media from location failed"
		))));
	}

	let content_type = response
		.headers()
		.get(CONTENT_TYPE)
		.map(HeaderValue::to_str)
		.and_then(Result::ok)
		.filter(|content_type| !content_type.is_empty())
		.map(str::to_owned);

	let content_disposition = response
		.headers()
		.get(CONTENT_DISPOSITION)
		.map(HeaderValue::as_bytes)
		.map(TryFrom::try_from)
		.and_then(Result::ok);

	let content = read_response_capped(response, limit).await?;

	Ok(Media {
		content: content.to_vec(),
		content_type: content_type.clone(),
		content_disposition: Some(make_content_disposition(
			content_disposition.as_ref(),
			content_type.as_deref(),
			None,
		)),
	})
}

#[implement(super::Service)]
async fn federation_request<Request>(
	&self,
	mxc: &Mxc<'_>,
	server: Option<&ServerName>,
	request: Request,
) -> Result<Request::IncomingResponse>
where
	Request: OutgoingRequest + Send + Debug,
	Request::Authentication: FedAuth,
	Request::PathBuilder: FedPath,
{
	// query-depth firewall
	let fetch = Box::pin(
		self.services
			.federation
			.execute(server.unwrap_or(mxc.server_name), request),
	);

	fetch.await
}

// A peer that refuses a thumbnail answers for its media on every endpoint.
fn handle_thumbnail_error(mxc: &Mxc<'_>, server: Option<&ServerName>, error: Error) -> Error {
	let is_refusal = matches!(
		&error,
		Error::Federation(_, response)
			if response.status_code == StatusCode::BAD_REQUEST
				&& response.error_kind() == Some(&Unknown)
	);

	match is_refusal {
		| true => unsupported(),
		| false => handle_federation_error(mxc, server, error),
	}
}

// Handles and adjusts the error for the caller to determine if they should
// request the fallback endpoint or give up.
fn handle_federation_error(mxc: &Mxc<'_>, server: Option<&ServerName>, error: Error) -> Error {
	let fallback =
		|| err!(Request(NotFound(debug_error!(%mxc, ?server, ?error, "Remote media not found"))));

	let kind = error.kind();
	let status = error.status_code();

	match kind {
		// The peer has the media, or will, so its other endpoint is not asked.
		| NotYetUploaded => err!(Request(NotYetUploaded("Media has not been uploaded yet."))),

		| _ if kind == TooLarge || matches!(error, Error::ResponseTooLarge(_)) =>
			err!(RequestStatus(BAD_GATEWAY, TooLarge("The remote media is too large."))),

		| NotFound | Unrecognized => fallback(),

		// If we get these from any middleware we'll try the other endpoint rather than
		// giving up too early.
		| _ if status.is_redirection() || status.is_client_error() || status.is_server_error() =>
			fallback(),

		| _ => error,
	}
}

/// Fetches a thumbnail from the origin server over the legacy media API.
///
/// The dimension the origin is asked for is the dimension its answer is filed
/// under, and every later lookup normalizes before it seeks, so the two have
/// to agree or nothing cached on one request is found on the next. A request
/// too large for any thumbnail size normalizes to the original file, which is
/// fetched rather than asked for at a dimension that is not a size.
#[implement(super::Service)]
pub async fn fetch_remote_thumbnail_legacy(
	&self,
	mxc: &Mxc<'_>,
	timeout_ms: Duration,
	dim: &Dim,
	animate: Animate,
) -> Result<Media> {
	self.check_legacy_freeze()?;
	self.check_fetch_authorized(mxc)?;

	let dim = dim.normalized();

	// both helpers cache what they fetch, so a picture the request forbids is
	// kept beside the still derived from it rather than shadowed by it later
	let fetched = match dim.is_original() {
		| true =>
			self.fetch_content_unauthenticated(mxc, None, timeout_ms)
				.await?,
		| false =>
			self.fetch_thumbnail_unauthenticated(mxc, None, timeout_ms, &dim, animate)
				.await?,
	};

	if animate.accepts_fetched(&fetched) {
		return Ok(fetched.media);
	}

	self.store_still(mxc, &dim, fetched.media).await
}

#[implement(super::Service)]
#[expect(deprecated)]
pub async fn fetch_remote_content_legacy(
	&self,
	mxc: &Mxc<'_>,
	timeout_ms: Duration,
) -> Result<media::get_content::v3::Response, Error> {
	self.check_legacy_freeze()?;
	self.check_fetch_authorized(mxc)?;
	let response = self
		.services
		.federation
		.execute(mxc.server_name, media::get_content::v3::Request {
			allow_remote: true,
			server_name: mxc.server_name.into(),
			media_id: mxc.media_id.into(),
			timeout_ms,
			allow_redirect: false,
		})
		.await?;

	let content_disposition = make_content_disposition(
		response.content_disposition.as_ref(),
		response.content_type.as_deref(),
		None,
	);

	self.create(
		mxc,
		None,
		Some(&content_disposition),
		response.content_type.as_deref(),
		&response.file,
	)
	.await?;

	Ok(response)
}

#[implement(super::Service)]
fn check_fetch_authorized(&self, mxc: &Mxc<'_>) -> Result {
	if self
		.services
		.server
		.config
		.media
		.prevent_downloads_from
		.is_match(mxc.server_name.host())
		|| self
			.services
			.server
			.config
			.is_forbidden_remote_server_name(mxc.server_name)
	{
		// we'll lie to the client and say the blocked server's media was not found and
		// log. the client has no way of telling anyways so this is a security bonus.
		debug_warn!(%mxc, "Received request for media on blocklisted server");
		return Err!(Request(NotFound("Media not found.")));
	}

	// only a fetch needs a valid ID; a stored file is served whatever its own is
	if !<&MxcUri>::from(mxc.to_string().as_str()).is_valid() {
		return Err!(Request(NotFound("Media not found.")));
	}

	Ok(())
}

#[implement(super::Service)]
fn check_legacy_freeze(&self) -> Result {
	self.services
		.server
		.config
		.media
		.freeze_legacy
		.then_some(())
		.ok_or(err!(Request(NotFound("Remote media is frozen."))))
}
