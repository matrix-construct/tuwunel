//! A preview keeps its text whatever becomes of its picture.
//!
//! A site served here names a picture on each page that fails in its own way.

use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
	net::{TcpListener, TcpStream},
	task::JoinSet,
};
use tuwunel_core::{Result, config::Figment, err};
use url::Url;

use crate::test_utils::fixture;

const LIMIT: usize = 1024;

/// What each page names as its picture.
///
/// Nothing listens on the first one's port, the second is not there, the third
/// is past the limit and the last is no address at all.
const PICTURES: [(&str, &str); 4] = [
	("/refused", "http://127.0.0.1:1/picture.png"),
	("/missing", "/absent.png"),
	("/large", "/large.png"),
	("/malformed", "http://["),
];

#[tokio::test]
async fn a_failed_picture_costs_no_text() -> Result {
	let config = Figment::new()
		.merge(("network.http.ip_range_denylist", Vec::<String>::new()))
		.merge(("media.url_preview.max_media_size", LIMIT));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let site = Url::parse(&format!("http://{}", listener.local_addr()?))?;
	let mut server = JoinSet::new();

	server.spawn(serve(listener));

	for (page, _) in PICTURES {
		let preview = fixture
			.services
			.media
			.request_url_preview(&site.join(page)?)
			.await
			.map_err(|error| err!("{page} has no preview: {error}"))?;

		assert_eq!(preview.title.as_deref(), Some("Title"), "{page}");
		assert_eq!(preview.description.as_deref(), Some("Text"), "{page}");

		let preview = serde_json::to_value(preview)?;

		assert!(preview.get("og:image").is_none(), "{page}: {preview}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn serve(listener: TcpListener) -> Result {
	loop {
		let (stream, _) = listener.accept().await?;

		answer(BufReader::new(stream)).await?;
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn answer(mut stream: BufReader<TcpStream>) -> Result {
	let mut request = String::new();

	while stream.read_line(&mut request).await? > 2 {}

	let path = request
		.split(' ')
		.nth(1)
		.expect("a request line names its path");

	let picture = PICTURES
		.into_iter()
		.find_map(|(page, picture)| page.eq(path).then_some(picture));

	let (status, body) = match picture {
		| Some(picture) => ("200 OK", page(picture)),
		| None if path == "/large.png" => ("200 OK", "x".repeat(LIMIT.saturating_add(1))),
		| None => ("404 Not Found", String::new()),
	};

	let length = body.len();
	let answer = format!(
		"HTTP/1.1 {status}\r\ncontent-type: text/html\r\ncontent-length: \
		 {length}\r\nconnection: close\r\n\r\n{body}"
	);

	stream
		.write_all(answer.as_bytes())
		.await
		.map_err(Into::into)
}

fn page(picture: &str) -> String {
	format!(
		"<html><head><title>Title</title><meta property=\"og:description\" \
		 content=\"Text\"><meta property=\"og:image\" content=\"{picture}\"></head></html>"
	)
}
