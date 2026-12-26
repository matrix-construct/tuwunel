use std::time::Duration;

use futures::FutureExt;
use http::StatusCode;
use ruma::{RoomAliasId, api::error::ErrorKind};
use tokio::{net::TcpListener, time::pause};
use tuwunel_core::{Error, Result, config::Figment};

use super::{
	AT_ONCE,
	stand_in::{Reply, server_lookup},
};
use crate::test_utils::{Fixture, fixture, loaded_fixture};

/// Another server finds the room a bridge makes for its alias.
///
/// A room is found as well when the bridge gives no answer, or not in time.
#[tokio::test]
async fn another_server_finds_a_bridged_alias() -> Result {
	let Some(fixture) = paused().await? else {
		return Ok(());
	};

	let slow = Reply::Map(Duration::from_secs(6));

	for (name, reply, seconds) in [
		("answered", AT_ONCE, 0..1),
		("slow", slow, 6..8),
		("unanswered", Reply::MapSilently, 8..10),
	] {
		server_lookup(&fixture.services, name, &[&[reply]])
			.await?
			.resolved(&[1], seconds);
	}

	Ok(())
}

#[tracing::instrument(level = "debug")]
async fn paused() -> Result<Option<Fixture>> {
	let fixture = loaded_fixture(Figment::new()).await?;

	pause();

	Ok(fixture)
}

/// To another server, an alias whose bridge does not answer is unknown.
///
/// Our own client reads a gateway error for it, which another server would count
/// against us. That server gives up after ten seconds, so ours answers sooner.
#[tokio::test]
async fn a_silent_bridge_is_an_unknown_alias_to_a_server() -> Result {
	let Some(fixture) = paused().await? else {
		return Ok(());
	};

	let cases: [(_, &[Reply], _, _); 5] = [
		("silent", &[Reply::Silence], 1, 8..10),
		("closing", &[Reply::Close], 3, 3..5),
		("stopped", &[], 0, 3..5),
		("unknown", &[Reply::Status(404)], 1, 0..1),
		("failed", &[Reply::Status(500)], 1, 0..1),
	];

	for (name, script, queries, seconds) in cases {
		server_lookup(&fixture.services, name, &[script])
			.await?
			.absent(&[queries], seconds);
	}

	Ok(())
}

/// A server may ask only for this server's aliases.
///
/// One on a third server is unknown here, and nobody is asked for it.
#[tokio::test]
async fn an_alias_elsewhere_is_not_looked_up_for_a_server() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind("127.0.0.1:0").await?;
	let alias = RoomAliasId::parse(format!("#room:{}", listener.local_addr()?))?;
	let error = fixture
		.services
		.alias
		.resolve_for_server(&alias)
		.await
		.expect_err("the alias is another server's");

	assert!(matches!(error, Error::Request(ErrorKind::NotFound, ..)), "{error:?}");
	assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
	assert!(listener.accept().now_or_never().is_none(), "the other server was asked");

	Ok(())
}
