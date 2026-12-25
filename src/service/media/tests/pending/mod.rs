//! Reads of media whose upload has not arrived, and the count of such media.
//!
//! A read waits for the upload for as long as it asked, up to a maximum. An ID
//! whose reservation has expired can no longer be filled, so it is neither
//! waited for nor counted.

use std::time::Duration;

use futures::future::try_join;
use ruma::{Mxc, UserId, api::error::ErrorKind, user_id};
use tokio::time::{Instant, pause, sleep, timeout};
use tuwunel_core::{Error, Result, config::Figment, http::StatusCode, utils::time::now_millis};

use super::scale;
use crate::{Services, media::Animate, test_utils::fixture};

const CONTENT: &[u8] = b"media";

const HOUR: u64 = 60 * 60 * 1000;

const SHORT: Duration = Duration::from_millis(10);

const LONG: Duration = Duration::from_secs(20);

#[tokio::test]
async fn an_early_read_is_not_yet_uploaded() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let mxc = reserve(services, "early", from_now(HOUR));

	for error in read_both(services, &mxc, SHORT).await {
		assert_eq!(error.kind(), ErrorKind::NotYetUploaded, "{error}");
		assert_eq!(error.status_code(), StatusCode::GATEWAY_TIMEOUT, "{error}");
	}

	Ok(())
}

#[tokio::test]
async fn an_expired_id_is_not_found_at_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let mxc = reserve(services, "expired", now_millis().saturating_sub(1));
	let errors = timeout(Duration::from_secs(5), read_both(services, &mxc, LONG))
		.await
		.expect("no read waits");

	for error in errors {
		assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
	}

	Ok(())
}

#[tokio::test]
async fn an_upload_ends_the_wait() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let mxc = reserve(services, "arriving", from_now(HOUR));
	let waiting = services.media.get_or_fetch(&mxc, LONG);
	let upload = async {
		sleep(Duration::from_millis(100)).await;

		services
			.media
			.upload_pending(&mxc, uploader(), None, None, CONTENT)
			.await
	};

	let (media, ()) = timeout(Duration::from_secs(10), try_join(waiting, upload))
		.await
		.expect("the upload wakes the read")?;

	assert_eq!(media.content, CONTENT);

	Ok(())
}

#[tokio::test]
async fn no_request_waits_past_the_maximum() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let mxc = reserve(services, "patient", from_now(HOUR));

	pause();

	let start = Instant::now();
	let error = read(services, &mxc, Duration::from_hours(1)).await;

	assert_eq!(error.kind(), ErrorKind::NotYetUploaded, "{error}");
	assert_eq!(start.elapsed().as_secs(), 20);

	Ok(())
}

#[tokio::test]
async fn only_unexpired_ids_count_as_pending() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let media = &services.media;
	let max = services.config.media.max_pending_uploads;
	let expired = now_millis().saturating_sub(1);
	let live = from_now(HOUR);

	for index in 0..max {
		reserve_named(services, &format!("expired-{index}"), expired);
	}

	reserve(services, "live", live);

	let pending = media
		.db
		.count_pending_mxc_for_user(uploader())
		.await;

	assert_eq!(pending, (1, live));

	media
		.create_pending(&mxc(services, "next"), uploader(), live)
		.await
}

fn reserve<'a>(services: &'a Services, media_id: &'a str, expires_at: u64) -> Mxc<'a> {
	reserve_named(services, media_id, expires_at);
	mxc(services, media_id)
}

fn reserve_named(services: &Services, media_id: &str, expires_at: u64) {
	services
		.media
		.db
		.insert_pending_mxc(&mxc(services, media_id), uploader(), expires_at);
}

fn mxc<'a>(services: &'a Services, media_id: &'a str) -> Mxc<'a> {
	Mxc {
		server_name: services.globals.server_name(),
		media_id,
	}
}

fn uploader() -> &'static UserId { user_id!("@uploader:localhost") }

fn from_now(millis: u64) -> u64 { now_millis().saturating_add(millis) }

#[tracing::instrument(level = "debug", skip_all)]
async fn read_both(services: &Services, mxc: &Mxc<'_>, timeout: Duration) -> [Error; 2] {
	let dim = scale(96, 96);
	let file = read(services, mxc, timeout).await;
	let thumbnail = services
		.media
		.get_or_fetch_thumbnail(mxc, &dim, Animate::Never, timeout, uploader())
		.await
		.expect_err("nothing is uploaded");

	[file, thumbnail]
}

#[tracing::instrument(level = "debug", skip_all)]
async fn read(services: &Services, mxc: &Mxc<'_>, timeout: Duration) -> Error {
	services
		.media
		.get_or_fetch(mxc, timeout)
		.await
		.expect_err("nothing is uploaded")
}
