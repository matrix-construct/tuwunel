//! A stand-in LDAP directory for the boot tests.
//!
//! It speaks just enough LDAPv3 for the server's client: a simple bind
//! succeeds when its request ends with [`PASSWORD`], a search finds nobody,
//! and an unbind ends the connection. Only a binary declaring it by path
//! compiles it.

use std::{
	io::{self, ErrorKind, Read, Write},
	iter::repeat_with,
	net::{TcpListener, TcpStream},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	thread::{JoinHandle, sleep, spawn},
	time::Duration,
};

use tuwunel_core::{
	Result, arrayvec::ArrayString, format_array_string, implement, smallvec::SmallVec,
};

/// The `ldap.uri` boot option.
///
/// Its longest form, with a five-digit port, is 33 bytes.
type UriOption = ArrayString<40>;

/// One message's contents.
///
/// The SEQUENCE tag and length that frame it are read and dropped.
type Message = Vec<u8>;

/// One reply message, framing included.
///
/// A reply to a message with a one-byte id is 14 bytes.
type Reply = SmallVec<[u8; 16]>;

/// The password a bind succeeds with.
///
/// A simple bind carries its password last, so the directory accepts a
/// request that ends with it; the tests' wrong passwords never do.
pub(crate) const PASSWORD: &str = "directory-secret";

const POLL: Duration = Duration::from_millis(10);

// Bounds each read, so a message the stub misreads fails the test, never hangs it.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The BER universal tags a message is built from.
///
/// Every element is a tag, a length and its contents; these tag the elements
/// of a reply and its message id.
enum Universal {
	Integer = 0x02,
	OctetString = 0x04,
	Enumerated = 0x0A,
	Sequence = 0x30,
}

/// The LDAP operations the directory reads or writes.
///
/// A message carries one, after its id; an unbind, or anything the directory
/// does not answer, ends the connection.
enum Operation {
	UnbindRequest = 0x42,
	BindRequest = 0x60,
	BindResponse = 0x61,
	SearchRequest = 0x63,
	SearchResultDone = 0x65,
}

/// The result codes the directory answers with.
///
/// A reply carries one, then an empty matched DN and an empty message.
enum Code {
	Success = 0,
	InvalidCredentials = 49,
}

/// A directory listening on a loopback port.
///
/// Dropping it stops the listener and joins its thread.
pub(crate) struct Directory {
	port: u16,
	connections: Arc<AtomicUsize>,
	stop: Arc<AtomicBool>,
	thread: Option<JoinHandle<()>>,
}

/// Starts a directory on an ephemeral loopback port.
///
/// Its thread answers one connection at a time, which suits a server that
/// contacts the directory once per sign-in attempt.
#[implement(Directory)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn start() -> Result<Self> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let connections = Arc::new(AtomicUsize::new(0));
	let stop = Arc::new(AtomicBool::new(false));

	listener.set_nonblocking(true)?;

	let thread = spawn({
		let connections = connections.clone();
		let stop = stop.clone();

		move || serve(&listener, &connections, &stop)
	});

	Ok(Self {
		port,
		connections,
		stop,
		thread: Some(thread),
	})
}

/// The `ldap.uri` option that points the server at the directory.
///
/// Its value is quoted as a TOML string, ready to pass as a boot option.
#[implement(Directory)]
pub(crate) fn uri_option(&self) -> UriOption {
	format_array_string!("ldap.uri=\"ldap://127.0.0.1:{}\"", self.port)
}

/// The connections accepted so far.
///
/// Each is counted before its first read, so a count taken after the server
/// has answered includes every connection made for that answer.
#[implement(Directory)]
#[inline]
pub(crate) fn connections(&self) -> usize { self.connections.load(Ordering::Relaxed) }

impl Drop for Directory {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		if let Some(thread) = self.thread.take() {
			thread.join().ok();
		}
	}
}

/// Accepts and answers one connection at a time until stopped.
///
/// The listener does not block, so the stop flag is read between connections.
#[tracing::instrument(level = "debug", skip_all)]
fn serve(listener: &TcpListener, connections: &AtomicUsize, stop: &AtomicBool) {
	while !stop.load(Ordering::Relaxed) {
		match listener.accept() {
			| Err(e) if e.kind() == ErrorKind::WouldBlock => sleep(POLL),
			| Err(_) => break,
			| Ok((stream, _)) => {
				connections.fetch_add(1, Ordering::Relaxed);
				answer(&stream).ok();
			},
		}
	}
}

/// Replies to each message until the client unbinds or closes.
///
/// The server's client waits for its connection to end after an unbind, so
/// closing here is what lets a sign-in finish.
#[tracing::instrument(level = "debug", skip_all)]
fn answer(stream: &TcpStream) -> io::Result<()> {
	stream.set_nonblocking(false)?;
	stream.set_read_timeout(Some(READ_TIMEOUT))?;

	repeat_with(|| read_message(stream).map(|message| message.as_deref().and_then(reply)))
		.map_while(Result::transpose)
		.try_for_each(|reply| reply.and_then(|reply| write(stream, &reply)))
}

/// Reads one message's contents, or `None` at the end of the stream.
///
/// Every message is a SEQUENCE, so its tag is read and dropped.
fn read_message(stream: &TcpStream) -> io::Result<Option<Message>> {
	match read_byte(stream) {
		| Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(None),
		| tag => tag
			.and_then(|_| read_length(stream))
			.and_then(|len| read(stream, len))
			.map(Some),
	}
}

/// Reads a definite length, short or long form.
///
/// The long form's first byte gives, in its low seven bits, how many length
/// bytes follow.
fn read_length(stream: &TcpStream) -> io::Result<usize> {
	let first = read_byte(stream)?;

	if first < 0x80 {
		return Ok(usize::from(first));
	}

	read(stream, usize::from(first & 0x7F)).map(|bytes| {
		bytes
			.iter()
			.fold(0, |len: usize, &byte| len.wrapping_shl(8) | usize::from(byte))
	})
}

/// The reply to one message, or `None` to close the connection.
///
/// A message is its id then its operation; the reply echoes the id's encoding,
/// so its length need not be assumed.
fn reply(message: &[u8]) -> Option<Reply> {
	let (&tag, rest) = message.split_first()?;

	if tag != u8::from(Universal::Integer) {
		return None;
	}

	let (&id_len, rest) = rest.split_first()?;
	let (id, rest) = rest.split_at_checked(usize::from(id_len))?;
	let (&operation, _) = rest.split_first()?;
	let (response, code) = match Operation::try_from(operation).ok()? {
		| Operation::BindRequest if message.ends_with(PASSWORD.as_bytes()) =>
			(Operation::BindResponse, Code::Success),
		| Operation::BindRequest => (Operation::BindResponse, Code::InvalidCredentials),
		| Operation::SearchRequest => (Operation::SearchResultDone, Code::Success),
		| Operation::UnbindRequest | Operation::BindResponse | Operation::SearchResultDone =>
			return None,
	};

	let id_header = [u8::from(Universal::Integer), id_len];
	let empty = [u8::from(Universal::OctetString), 0];
	let code = [u8::from(Universal::Enumerated), 1, u8::from(code)];

	// The result code, then an empty matched DN and an empty message: seven bytes.
	let operation = [u8::from(response), 7];
	let parts = [&id_header[..], id, &operation, &code, &empty, &empty];
	let len: usize = parts.into_iter().map(<[u8]>::len).sum();
	let header = [u8::from(Universal::Sequence), u8::try_from(len).ok()?];
	let reply: Reply = header
		.into_iter()
		.chain(parts.into_iter().flatten().copied())
		.collect();

	Some(reply)
}

#[tracing::instrument(level = "trace", skip_all)]
fn read_byte(mut stream: &TcpStream) -> io::Result<u8> {
	let mut byte = [0]; // read_exact out-param

	stream.read_exact(&mut byte)?;

	Ok(u8::from_be_bytes(byte))
}

#[tracing::instrument(level = "trace", skip_all)]
fn read(mut stream: &TcpStream, len: usize) -> io::Result<Message> {
	let mut bytes = vec![0; len]; // read_exact out-param

	stream.read_exact(&mut bytes)?;

	Ok(bytes)
}

#[tracing::instrument(level = "trace", skip_all)]
fn write(mut stream: &TcpStream, bytes: &[u8]) -> io::Result<()> { stream.write_all(bytes) }

impl From<Universal> for u8 {
	fn from(tag: Universal) -> Self {
		match tag {
			| Universal::Integer => 0x02,
			| Universal::OctetString => 0x04,
			| Universal::Enumerated => 0x0A,
			| Universal::Sequence => 0x30,
		}
	}
}

impl From<Operation> for u8 {
	fn from(operation: Operation) -> Self {
		match operation {
			| Operation::UnbindRequest => 0x42,
			| Operation::BindRequest => 0x60,
			| Operation::BindResponse => 0x61,
			| Operation::SearchRequest => 0x63,
			| Operation::SearchResultDone => 0x65,
		}
	}
}

impl TryFrom<u8> for Operation {
	type Error = u8;

	fn try_from(byte: u8) -> Result<Self, Self::Error> {
		match byte {
			| 0x42 => Ok(Self::UnbindRequest),
			| 0x60 => Ok(Self::BindRequest),
			| 0x61 => Ok(Self::BindResponse),
			| 0x63 => Ok(Self::SearchRequest),
			| 0x65 => Ok(Self::SearchResultDone),
			| unrecognized => Err(unrecognized),
		}
	}
}

impl From<Code> for u8 {
	fn from(code: Code) -> Self {
		match code {
			| Code::Success => 0,
			| Code::InvalidCredentials => 49,
		}
	}
}
