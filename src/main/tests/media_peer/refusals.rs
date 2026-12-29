//! What a peer's refusal to send its media is answered with here.
//!
//! The client hears the peer's error when the media is too large or still being
//! uploaded. Any other failure reaches it as missing media.

use std::time::Duration;

use axum::{
	http::StatusCode,
	response::{IntoResponse, Response},
};
use tuwunel_core::{
	Err, Error, Result, err,
	ruma::{Mxc, ServerName, api::error::ErrorKind, media::Method},
};
use tuwunel_service::{
	Services,
	media::{Animate, Dim},
};

use super::{BOUNDARY, answered, asked, enveloped, fixture_user, multipart, not_asked_to_wait};

/// One answer of the peer, and the error it becomes.
struct Refusal {
	media_id: &'static str,
	status: StatusCode,
	errcode: &'static str,
	becomes: (StatusCode, ErrorKind),
}

const REFUSALS: [Refusal; 5] = [
	Refusal {
		media_id: "peerrefusal0pending504",
		status: StatusCode::GATEWAY_TIMEOUT,
		errcode: "M_NOT_YET_UPLOADED",
		becomes: (StatusCode::GATEWAY_TIMEOUT, ErrorKind::NotYetUploaded),
	},
	Refusal {
		media_id: "peerrefusal0pending404",
		status: StatusCode::NOT_FOUND,
		errcode: "M_NOT_YET_UPLOADED",
		becomes: (StatusCode::GATEWAY_TIMEOUT, ErrorKind::NotYetUploaded),
	},
	Refusal {
		media_id: "peerrefusal0large502",
		status: StatusCode::BAD_GATEWAY,
		errcode: "M_TOO_LARGE",
		becomes: (StatusCode::BAD_GATEWAY, ErrorKind::TooLarge),
	},
	Refusal {
		media_id: "peerrefusal0large413",
		status: StatusCode::PAYLOAD_TOO_LARGE,
		errcode: "M_TOO_LARGE",
		becomes: (StatusCode::BAD_GATEWAY, ErrorKind::TooLarge),
	},
	Refusal {
		media_id: "peerrefusal0oversized",
		status: StatusCode::OK,
		errcode: "",
		becomes: (StatusCode::BAD_GATEWAY, ErrorKind::TooLarge),
	},
];

/// The largest response the server under test reads, in bytes.
///
/// One of the peer's answers is larger, and is refused here rather than there.
pub(super) const RESPONSE_LIMIT: usize = 65_536;

const MOVED: &str = "peerrefusal0moved";

/// Media the peer answers with an empty first part.
///
/// Every part has a line break before its headers, and the parser once relied
/// on finding it.
const MALFORMED: &str = "peerrefusal0malformed";

const HOUR: Duration = Duration::from_hours(1);

/// The peer's answer for media it refuses to send, or none for any other.
///
/// Where it does not refuse, it sends more than this server reads.
pub(super) fn answer(path: &str) -> Option<Response> {
	if path.ends_with(MALFORMED) {
		let body = format!("\r\n--{BOUNDARY}\r\n--{BOUNDARY}\r\n\r\nfile\r\n--{BOUNDARY}--");

		return Some(enveloped(body.into_bytes()));
	}

	let refusal = REFUSALS
		.iter()
		.map(|refusal| (refusal.media_id, refusal.status, refusal.errcode))
		.chain([(MOVED, StatusCode::NOT_FOUND, "M_NOT_FOUND")])
		.find(|(media_id, ..)| path.ends_with(media_id));

	refusal.map(|(_, status, errcode)| {
		if status.is_success() {
			let file = vec![0; RESPONSE_LIMIT.saturating_add(1)];

			return multipart("application/octet-stream", &file);
		}

		let body = format!(r#"{{"errcode":"{errcode}","error":"Not sent."}}"#);

		(status, body).into_response()
	})
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn exercise(services: &Services, peer: &ServerName) -> Result {
	for refusal in &REFUSALS {
		is_relayed(services, peer, refusal).await?;
	}

	for media_id in [MOVED, MALFORMED] {
		is_sought_on_the_old_endpoint(services, peer, media_id).await?;
	}

	a_malformed_id_is_not_asked_for(services, peer).await
}

/// The peer's reason reaches the caller, for a file and a thumbnail alike.
///
/// The peer is asked once each, and not on its old endpoint, since it answered
/// for media it knows. Its answer does not count as the peer being down, and a
/// square crop stored before must not be served in its place.
#[tracing::instrument(level = "debug", skip_all)]
async fn is_relayed(services: &Services, peer: &ServerName, refusal: &Refusal) -> Result {
	let mxc = Mxc {
		server_name: peer,
		media_id: refusal.media_id,
	};

	let before = answered();

	let file = file(services, &mxc).await?;

	not_asked_to_wait()?;

	let before_scaling = Dim::new(96, 96, Some(Method::Crop));

	services
		.media
		.upload_thumbnail(&mxc, None, Some("image/png"), &before_scaling, b"old")
		.await?;

	let thumbnail = thumbnail(services, &mxc).await?;

	not_asked_to_wait()?;

	for error in [file, thumbnail] {
		let became = (error.status_code(), error.kind());

		if became != refusal.becomes {
			return Err!("{} became {became:?}: {error}", refusal.media_id);
		}
	}

	let times = asked(before);

	if times != 2 {
		return Err!("{} was asked for {times} times", refusal.media_id);
	}

	if services.federation.peer_has_failures(peer).await {
		return Err!("{} counts as the peer being down", refusal.media_id);
	}

	Ok(())
}

/// A file the peer does not have, or answers unreadably, is asked for on its
/// old endpoint.
///
/// A media repository can fail on the new endpoint alone, so neither answer is
/// final.
#[tracing::instrument(level = "debug", skip_all)]
async fn is_sought_on_the_old_endpoint(
	services: &Services,
	peer: &ServerName,
	media_id: &str,
) -> Result {
	let mxc = Mxc { server_name: peer, media_id };
	let before = answered();

	services.media.get_or_fetch(&mxc, HOUR).await?;

	match asked(before) {
		| 2 => Ok(()),
		| times => Err!("the peer was asked {times} times for {media_id}"),
	}
}

/// An ID outside the grammar is not found, unless a file is stored under it.
///
/// Nothing can store such a file any more, but one stored before is still owed
/// to whoever holds its address.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_malformed_id_is_not_asked_for(services: &Services, peer: &ServerName) -> Result {
	let before = answered();

	for media_id in ["a.b", "a=b", ""] {
		let mxc = Mxc { server_name: peer, media_id };
		let unexpected = [file(services, &mxc).await?, thumbnail(services, &mxc).await?]
			.into_iter()
			.find(|error| error.kind() != ErrorKind::NotFound);

		if let Some(error) = unexpected {
			return Err!("{media_id:?} is refused with {error}");
		}
	}

	let stored = Mxc { server_name: peer, media_id: "a.b" };

	services
		.media
		.create(&stored, None, None, None, b"stored")
		.await?;

	let served = services.media.get_or_fetch(&stored, HOUR).await?;

	if served.content != b"stored" {
		return Err!("a stored file is not served under its malformed ID");
	}

	match asked(before) {
		| 0 => Ok(()),
		| times => Err!("the peer was asked {times} times for malformed IDs"),
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn file(services: &Services, mxc: &Mxc<'_>) -> Result<Error> {
	services
		.media
		.get_or_fetch(mxc, HOUR)
		.await
		.err()
		.ok_or_else(|| err!("{mxc} was served"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn thumbnail(services: &Services, mxc: &Mxc<'_>) -> Result<Error> {
	let dim = Dim::new(96, 96, None);
	let user = fixture_user(services)?;

	services
		.media
		.get_or_fetch_thumbnail(mxc, &dim, Animate::Allowed, HOUR, &user)
		.await
		.err()
		.ok_or_else(|| err!("a thumbnail of {mxc} was served"))
}
