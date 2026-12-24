//! Bulk deletion of items stored as an original and its thumbnails.
//!
//! The items are remote, so the local-media flag stays off.

use std::{
	fs::File,
	time::{Duration, SystemTime},
};

use futures::StreamExt;
use ruma::Mxc;
use tracing::Level;
use tuwunel_core::{Result, config::Figment, err, itertools::Itertools};

use super::scale;
use crate::{
	Services,
	test_utils::{Logs, fixture},
};

const ITEM: &str = "mxc://remote.test/item";

// Another item, whose media ID extends the first's.
const LONGER: &str = "mxc://remote.test/item-longer";

const CONTENT: &[u8] = b"media";

const HOUR: Duration = Duration::from_hours(1);

const DAY: Duration = Duration::from_hours(24);

#[tokio::test]
async fn bulk_walk_yields_an_item_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	store_item(services, ITEM).await?;
	store_original(services, LONGER).await?;

	let mxcs = services.media.get_all_mxcs().await?;
	let mxcs: Vec<&str> = mxcs
		.iter()
		.map(AsRef::as_ref)
		.sorted_unstable()
		.collect();

	assert_eq!(mxcs, [ITEM, LONGER]);

	Ok(())
}

#[tokio::test]
async fn delete_range_visits_an_item_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	store_item(services, ITEM).await?;

	let logs = Logs::capture(&[Level::ERROR, Level::WARN]);

	assert_eq!(delete_older(services, ahead()).await?, 1);
	assert_eq!(logs.logged(Level::ERROR, &[]), 0);
	assert_eq!(logs.logged(Level::WARN, &[]), 0);
	assert_eq!(rows(services).await, 0);

	Ok(())
}

/// An item is as old as its original.
///
/// A thumbnail made later does not make it new. An item stored without its
/// original goes by its thumbnail instead.
#[tokio::test]
async fn delete_range_judges_an_item_by_its_original() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let media = &services.media;
	let window = past(HOUR);

	store_original(services, ITEM).await?;

	let original = media
		.get_metadata(&mxc(ITEM)?)
		.await
		.ok_or_else(|| err!("the original has no row"))?;

	File::options()
		.write(true)
		.open(media.get_media_path_sha256(&original.key))?
		.set_modified(past(DAY))?;

	store_thumbnails(services, ITEM).await?;

	let newer = media
		.delete_range(window, false, true, false)
		.await?;

	assert_eq!(newer, 0, "a new thumbnail made an old item new");
	assert_eq!(rows(services).await, 3);
	assert_eq!(delete_older(services, window).await?, 1);

	store_thumbnails(services, LONGER).await?;

	assert_eq!(delete_older(services, ahead()).await?, 1);
	assert_eq!(rows(services).await, 0);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store_item(services: &Services, item: &str) -> Result {
	store_original(services, item).await?;
	store_thumbnails(services, item).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store_original(services: &Services, item: &str) -> Result {
	services
		.media
		.create(&mxc(item)?, None, None, None, CONTENT)
		.await
		.map(drop)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store_thumbnails(services: &Services, item: &str) -> Result {
	for size in [32, 96] {
		services
			.media
			.upload_thumbnail(&mxc(item)?, None, None, &scale(size, size), CONTENT)
			.await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn delete_older(services: &Services, time: SystemTime) -> Result<usize> {
	services
		.media
		.delete_range(time, true, false, false)
		.await
}

fn ahead() -> SystemTime {
	SystemTime::now()
		.checked_add(HOUR)
		.expect("the clock is far from its end")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn rows(services: &Services) -> usize {
	services.db["mediaid_file"]
		.raw_keys()
		.count()
		.await
}

fn past(age: Duration) -> SystemTime {
	SystemTime::now()
		.checked_sub(age)
		.expect("the clock is past the epoch")
}

fn mxc(item: &str) -> Result<Mxc<'_>> { Ok(item.try_into()?) }
