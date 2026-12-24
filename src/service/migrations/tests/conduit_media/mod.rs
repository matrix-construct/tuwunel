//! Tests how the import of a Conduit database handles missing media files.
//!
//! No service test can create the foreign column, so a spare one stands in for
//! it. The fixture keeps its media directory under its own database path, which
//! is also where the import looks by default.

use std::fs::{create_dir_all, write};

use futures::StreamExt;
use ruma::{Mxc, server_name};
use tuwunel_core::Result;

use super::config;
use crate::{
	migrations::{conduit::migrate_conduit_media, fresh},
	test_utils::fixture,
};

const DIGEST: [u8; 32] = [0xAB; 32];

const CONTENT: &[u8] = b"media";

/// The import waits while it finds none of the files its rows name.
///
/// A row that does not parse names no file, so it alone holds nothing back. The
/// file appears under Conduit's default layout, two folders deep.
#[tokio::test]
async fn conduit_import_waits_for_its_files() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let metadata = &services.db["userid_blurhash"];
	let mxc = Mxc {
		server_name: server_name!("localhost"),
		media_id: "original",
	};

	fresh(services).await?;
	metadata.insert(b"malformed", b"");

	let finished = migrate_conduit_media(services, metadata).await?;

	assert!(finished, "a store without a usable row has nothing to wait for");

	metadata.insert(b"localhost\xFForiginal", [&DIGEST[..], b"file.txt\xFFtext/plain"].concat());

	let finished = migrate_conduit_media(services, metadata).await?;
	let stored = services.db["mediaid_file"]
		.raw_keys()
		.count()
		.await;

	assert!(!finished, "the only named file is missing");
	assert_eq!(stored, 0, "media was recorded without its file");

	let shard = services.media.get_media_dir().join("ab/ab");

	create_dir_all(&shard)?;
	write(shard.join("ab".repeat(30)), CONTENT)?;

	let finished = migrate_conduit_media(services, metadata).await?;
	let stored = services.media.get(&mxc, None).await?;

	assert!(finished, "the named file was found");
	assert_eq!(stored.content, CONTENT);

	Ok(())
}
