use futures::future::try_join;
use ruma::{Mxc, api::federation::authenticated_media::Content, server_name};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
};
use tuwunel_core::{Result, config::Figment};

use super::Fetch;
use crate::{
	media::{Dim, Fetched},
	test_utils::fixture,
};

const CONTENT: &[u8] = b"media";

/// The most a configuration can ask for, which no filesystem has.
const NEVER_ENOUGH: i64 = i64::MAX;

enum Space {
	Ample,
	Short,
}

#[tokio::test]
async fn a_peers_file_is_kept_while_there_is_space() -> Result { fetch_with(Space::Ample).await }

/// Hands a server a peer's file and a peer's thumbnail, and checks whether it
/// stores them.
///
/// Both are served either way. Only what was stored says whether it animates.
#[tracing::instrument(level = "debug", skip_all)]
async fn fetch_with(space: Space) -> Result {
	let (config, kept) = match space {
		| Space::Ample => (Figment::new(), true),
		| Space::Short =>
			(Figment::new().merge(("media.upload_min_free_space", NEVER_ENOUGH)), false),
	};

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let media = &fixture.services.media;
	let original = Dim::default();
	let size = Dim::new(320, 240, None);
	let (file, thumbnail) = (mxc("file"), mxc("thumbnail"));
	let fetched_file = media
		.handle_content_file(&file, content())
		.await?;

	let fetched_thumbnail = media
		.handle_thumbnail_file(&thumbnail, &size, content())
		.await?;

	for (mxc, dim, fetched) in
		[(&file, &original, fetched_file), (&thumbnail, &size, fetched_thumbnail)]
	{
		let is_stored = media.db.file_metadata_exists(mxc, dim).await;

		assert_eq!(fetched.media.content, CONTENT, "{mxc}");
		assert_eq!(fetched.animates.is_some(), kept, "{mxc}");
		assert_eq!(is_stored, kept, "{mxc}");
	}

	Ok(())
}

#[tokio::test]
async fn a_peers_file_is_served_but_not_kept_while_storage_is_short() -> Result {
	fetch_with(Space::Short).await
}

#[tokio::test]
async fn a_peers_empty_type_is_no_type() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let content = Content {
		content_type: Some("".into()),
		..content()
	};

	let Fetched { media, .. } = fixture
		.services
		.media
		.handle_content_file(&mxc("empty"), content)
		.await?;

	assert_eq!(media.content_type, None);

	Ok(())
}

#[tokio::test]
async fn an_empty_type_elsewhere_is_no_type() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let location = format!("http://{}/file", listener.local_addr()?);
	let answer = async {
		let (mut stream, _) = listener.accept().await?;
		let mut request = [0; 4096];

		assert_ne!(stream.read(&mut request).await?, 0, "the request is empty");

		stream
			.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: \r\ncontent-length: 5\r\n\r\nmedia")
			.await
			.map_err(Into::into)
	};

	let fetch = fixture
		.services
		.media
		.location_request(Fetch::Extern, &location, CONTENT.len());

	let (media, ()) = try_join(fetch, answer).await?;

	assert_eq!(media.content, CONTENT);
	assert_eq!(media.content_type, None);

	Ok(())
}

fn content() -> Content {
	Content {
		file: CONTENT.to_vec(),
		content_type: Some("text/plain".into()),
		content_disposition: None,
	}
}

fn mxc(media_id: &str) -> Mxc<'_> {
	Mxc {
		server_name: server_name!("remote.test"),
		media_id,
	}
}
