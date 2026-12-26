//! One HTTP request to a stand-in server, answered with an empty object.
//!
//! Each exchange reads its connection once, and assumes that the whole request
//! arrives in that read.

use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
};
use tuwunel_core::Result;

const REQUEST_MAX: usize = 4096;
const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

/// Listens on a free loopback port.
///
/// The listener comes with the URL that reaches it.
#[tracing::instrument(level = "debug")]
pub(crate) async fn listen() -> Result<(TcpListener, String)> {
	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);

	Ok((listener, url))
}

/// Accepts one request, answers it and returns its text.
///
/// A request that is not UTF-8 fails the exchange, once it is answered.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn exchange(listener: &TcpListener) -> Result<String> {
	let (stream, _) = listener.accept().await?;
	let (stream, request) = read(stream, Vec::with_capacity(REQUEST_MAX)).await?;

	answer(stream).await?;

	Ok(String::from_utf8(request)?)
}

#[tracing::instrument(level = "trace", skip_all)]
async fn read(mut stream: TcpStream, mut request: Vec<u8>) -> Result<(TcpStream, Vec<u8>)> {
	stream.read_buf(&mut request).await?;

	Ok((stream, request))
}

#[tracing::instrument(level = "trace", skip_all)]
async fn answer(mut stream: TcpStream) -> Result { Ok(stream.write_all(ANSWER).await?) }
