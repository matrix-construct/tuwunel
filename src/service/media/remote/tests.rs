use futures::future::try_join;
use ruma::{Mxc, api::federation::authenticated_media::Content, server_name};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
};
use tuwunel_core::{Result, config::Figment};

use super::Fetch;
use crate::{media::Fetched, test_utils::fixture};

const CONTENT: &[u8] = b"media";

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
