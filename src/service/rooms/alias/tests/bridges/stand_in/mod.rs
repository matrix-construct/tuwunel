use std::{
	ops::Range,
	pin::pin,
	sync::atomic::{AtomicUsize, Ordering},
	time::Duration,
};

use futures::{
	StreamExt, TryStreamExt,
	future::{Either, pending, select, try_join_all},
	stream::repeat,
};
use http::StatusCode;
use ruma::{
	OwnedRoomId, RoomAliasId, RoomId,
	api::{
		appservice::{Namespace, Namespaces, Registration},
		error::ErrorKind,
	},
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	time::{Instant, sleep},
};
use tuwunel_core::{Error, Result, implement};

use crate::{
	Services,
	test_utils::{appservice_registration, namespace},
};

/// How a stand-in bridge meets one alias query.
///
/// Each query takes the next reply of a script. The last is repeated once the
/// script runs out.
#[derive(Clone, Copy)]
pub(super) enum Reply {
	/// Closes the connection without an answer.
	Close,

	/// Never answers.
	Silence,

	/// Answers with this status.
	Status(u16),

	/// Maps the alias once this long has passed, then answers.
	///
	/// The bridge abandons this if the server disconnects during the delay.
	Map(Duration),

	/// Maps the alias, then never answers.
	MapSilently,

	/// Withdraws its registration, then closes the connection.
	Withdraw,

	/// Trades its claim for one on another alias, then closes the connection.
	Reclaim,
}

/// A stand-in bridge that claims one alias.
///
/// It meets each query by the next reply of its script and any further one by
/// the last. Without a script it is stopped, and refuses the connection.
struct Bridge<'a> {
	services: &'a Services,
	alias: &'a RoomAliasId,
	id: String,
	listener: Option<TcpListener>,
	script: &'a [Reply],
	queries: AtomicUsize,
}

/// How a lookup through bridges ended.
///
/// The queries are counted per bridge, in the order of the scripts.
pub(super) struct Lookup {
	outcome: Result<OwnedRoomId>,
	queries: Vec<usize>,
	elapsed: Duration,
}

#[derive(Clone, Copy)]
enum Asker {
	Client,
	Server,
}

const BRIDGED: &str = "!bridged:localhost";

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn lookup(
	services: &Services,
	name: &str,
	scripts: &[&[Reply]],
) -> Result<Lookup> {
	look_up(services, name, scripts, Asker::Client).await
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn server_lookup(
	services: &Services,
	name: &str,
	scripts: &[&[Reply]],
) -> Result<Lookup> {
	look_up(services, name, scripts, Asker::Server).await
}

/// Looks up a new alias that one stand-in bridge per script claims.
///
/// The bridges are asked in the scripts' order, and one whose script is empty
/// is stopped. When the lookup ends, the bridges drop all unfinished work. The
/// time runs from the lookup's start, after every bridge is registered. A client
/// and another server each have a lookup of their own.
#[tracing::instrument(level = "debug", skip_all)]
async fn look_up(
	services: &Services,
	name: &str,
	scripts: &[&[Reply]],
	asker: Asker,
) -> Result<Lookup> {
	let alias = &RoomAliasId::parse(format!("#{name}:localhost"))?;
	let bridges = scripts
		.iter()
		.enumerate()
		.map(|(place, script)| Bridge::start(services, alias, place, script));

	let bridges = try_join_all(bridges).await?;
	let started = Instant::now();
	let resolving = async {
		match asker {
			| Asker::Server => services.alias.resolve_for_server(alias).await,
			| Asker::Client => services
				.alias
				.resolve_alias(alias)
				.await
				.map(|(room, _)| room),
		}
	};

	let serving = try_join_all(bridges.iter().map(Bridge::serve));

	let outcome = match select(pin!(resolving), pin!(serving)).await {
		| Either::Left((outcome, _)) => outcome,
		| Either::Right((served, _)) => return Err(served.expect_err("bridges never end")),
	};

	let queries = bridges
		.iter()
		.map(|bridge| bridge.queries.load(Ordering::Relaxed))
		.collect();

	Ok(Lookup {
		outcome,
		queries,
		elapsed: started.elapsed(),
	})
}

#[implement(Bridge, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn start(
	services: &'a Services,
	alias: &'a RoomAliasId,
	place: usize,
	script: &'a [Reply],
) -> Result<Self> {
	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let url = format!("http://{}", listener.local_addr()?);
	let namespaces = Namespaces {
		aliases: namespace(alias.as_str()),
		..Namespaces::new()
	};

	// The registry asks in the order of the IDs.
	let id = format!("{}_{place}", alias.alias());
	let registration = appservice_registration(&id, namespaces);

	services
		.appservice
		.register_appservice(Registration { url: Some(url), ..registration })
		.await?;

	Ok(Self {
		services,
		alias,
		id,
		listener: script.first().map(|_| listener),
		script,
		queries: AtomicUsize::new(0),
	})
}

#[implement(Bridge, params = "<'_>")]
#[tracing::instrument(level = "trace", skip_all)]
async fn serve(&self) -> Result {
	let Some(listener) = &self.listener else {
		return pending().await;
	};

	repeat(listener)
		.then(async |listener| Ok(listener.accept().await?.0))
		.try_for_each_concurrent(None, async |stream| self.meet(stream).await)
		.await
}

#[implement(Bridge, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn meet(&self, mut stream: TcpStream) -> Result {
	let mut query = [0_u8; 4096]; // read out-param

	// A failed read is this connection's alone.
	if stream.read(&mut query).await.unwrap_or(0).eq(&0) {
		return Ok(());
	}

	let nth = self.queries.fetch_add(1, Ordering::Relaxed);
	let reply = self
		.script
		.get(nth)
		.or_else(|| self.script.last())
		.copied()
		.expect("a bridge without a script is stopped");

	match reply {
		| Reply::Status(_) => {},
		| Reply::Close => return Ok(()),
		| Reply::Withdraw => return self.withdraw().await,
		| Reply::Reclaim => return self.reclaim().await,
		| Reply::Silence => return pending().await,
		| Reply::Map(delay) => {
			let hung_up = async { while stream.read(&mut query).await.unwrap_or(0).gt(&0) {} };

			if let Either::Left(_) = select(pin!(hung_up), pin!(sleep(delay))).await {
				return Ok(());
			}

			self.map().await?;
		},
		| Reply::MapSilently => {
			self.map().await?;

			return pending().await;
		},
	}

	let status = match reply {
		| Reply::Status(status) => status,
		| _ => 200,
	};

	let answer = format!(
		"HTTP/1.1 {status} Answered\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
	);

	// The lookup may have given this query up.
	stream.write_all(answer.as_bytes()).await.ok();

	Ok(())
}

#[implement(Bridge, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn reclaim(&self) -> Result {
	let registration = self
		.services
		.appservice
		.get_registration(&self.id)
		.await
		.expect("the bridge is registered");

	self.withdraw().await?;

	let namespaces = Namespaces {
		aliases: namespace("#elsewhere:localhost"),
		..Namespaces::new()
	};

	self.services
		.appservice
		.register_appservice(Registration { namespaces, ..registration })
		.await
}

#[implement(Bridge, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn withdraw(&self) -> Result {
	self.services
		.appservice
		.unregister_appservice(&self.id)
		.await
}

#[implement(Bridge, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn map(&self) -> Result {
	let room = RoomId::parse(BRIDGED)?;

	self.services
		.alias
		.set_alias(self.alias, &room)
		.await
}

#[implement(Lookup)]
pub(super) fn resolved(&self, queries: &[usize], seconds: Range<u64>) {
	assert!(matches!(&self.outcome, Ok(room) if room == BRIDGED), "{:?}", self.outcome);

	self.asked(queries, seconds);
}

#[implement(Lookup)]
pub(super) fn unreachable(&self, queries: &[usize], seconds: Range<u64>) {
	let error = self.error();

	assert!(matches!(error, Error::Request(ErrorKind::ConnectionFailed, ..)), "{error:?}");
	assert_eq!(error.status_code(), StatusCode::BAD_GATEWAY, "{error:?}");

	self.asked(queries, seconds);
}

#[implement(Lookup)]
pub(super) fn absent(&self, queries: &[usize], seconds: Range<u64>) {
	let error = self.error();

	assert!(matches!(error, Error::Request(ErrorKind::NotFound, ..)), "{error:?}");

	self.asked(queries, seconds);
}

#[implement(Lookup)]
fn error(&self) -> &Error {
	self.outcome
		.as_ref()
		.expect_err("no bridge maps the alias")
}

#[implement(Lookup)]
fn asked(&self, queries: &[usize], seconds: Range<u64>) {
	assert_eq!(self.queries, queries);
	assert!(seconds.contains(&self.elapsed.as_secs()), "it took {:?}", self.elapsed);
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn claim(services: &Services, id: &str, exclusive: bool, regex: &str) -> Result {
	let namespaces = Namespaces {
		aliases: vec![Namespace::new(exclusive, regex.to_owned())],
		..Namespaces::new()
	};

	services
		.appservice
		.register_appservice(appservice_registration(id, namespaces))
		.await
}
