//! When a stored picture gets the row it is found by.
//!
//! A read that finds the row goes straight to the file, and one that finds no
//! file there is answered that the media does not exist.

use std::{
	fs::{read_dir, remove_dir, write},
	sync::Arc,
};

use ruma::Mxc;
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Interfix, serialize_key};

use super::{super::Animate, Dim};
use crate::{
	Services,
	test_utils::{fixture, one_write},
};

const PICTURE: &[u8] = include_bytes!(concat!(
	env!("CARGO_MANIFEST_DIR"),
	"/../main/tests/media/fixtures/still_1000x800.png"
));

const PNG: Option<&str> = Some("image/png");

#[tokio::test]
async fn a_row_is_written_after_its_file() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let media = &services.media;
	let mxc = mxc(services);
	let (sent, made) = (Dim::new(320, 240, None), Dim::new(640, 480, None));

	let original = async {
		media
			.create(&mxc, None, None, PNG, PICTURE)
			.await
			.map(drop)
	};

	let uploaded = media.upload_thumbnail(&mxc, None, PNG, &sent, PICTURE);
	let generated = async {
		media
			.get_stored_thumbnail(&mxc, &made, Animate::Never)
			.await
			.map(drop)
	};

	let seen = [
		has_files_at_write(services, &mxc, 1, original).await?,
		has_files_at_write(services, &mxc, 2, uploaded).await?,
		has_files_at_write(services, &mxc, 3, generated).await?,
	];

	assert_eq!(seen, [true; 3], "a row before its file");

	Ok(())
}

/// A row without a file would outlast the failure and hide the picture for good.
#[tokio::test]
async fn a_failed_write_leaves_no_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let media = &services.media;
	let mxc = mxc(services);
	let dir = media.get_media_dir();

	// no file can be written below a file
	remove_dir(&dir)?;
	write(&dir, b"")?;

	media
		.create(&mxc, None, None, PNG, PICTURE)
		.await
		.expect_err("the original is not written");

	media
		.upload_thumbnail(&mxc, None, PNG, &Dim::new(320, 240, None), PICTURE)
		.await
		.expect_err("the thumbnail is not written");

	let rows = media.db.get_all_media_keys().await;

	assert_eq!(rows.len(), 0);

	Ok(())
}

/// Runs `store`, and returns whether the media directory held this many files
/// when the row was written.
#[tracing::instrument(level = "debug", skip_all)]
async fn has_files_at_write<Store>(
	services: &Arc<Services>,
	mxc: &Mxc<'_>,
	files: usize,
	store: Store,
) -> Result<bool>
where
	Store: Future<Output = Result>,
{
	let row = ("mediaid_file", serialize_key((mxc, Interfix))?);
	let has_files = move |services: &Services| {
		read_dir(services.media.get_media_dir()).is_ok_and(|dir| dir.count() == files)
	};

	one_write(services, &[row], store, has_files)
		.await
		.map(|seen| seen == [Some(true)])
}

fn mxc(services: &Services) -> Mxc<'_> {
	Mxc {
		server_name: services.globals.server_name(),
		media_id: "picture",
	}
}
