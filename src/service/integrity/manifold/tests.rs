mod versions;

use std::collections::BTreeMap;

use futures::TryFutureExt;
use ruma::RoomId;
use tuwunel_core::{Result, config::Figment};

use super::{versions::META, walk};
use crate::{
	Services,
	rooms::manifold::{
		meta::{Kind, Meta},
		tests::{oracle::Oracle, rows::store},
	},
};

type Counts = BTreeMap<&'static str, u64>;

// A walk's counts, or its failure as text, so a case asserts the whole result.
type Walked = Result<Counts, String>;

/// Builds a fixture config with no admin room.
///
/// The admin room's legacy state would leave a pointer at a handle the manifold
/// does not hold, which the walk reports.
fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

async fn counts(services: &Services) -> Walked {
	walk(services, 8)
		.map_ok(|summary| summary.counts)
		.map_err(|error| error.to_string())
		.await
}

fn found<const KINDS: usize>(counts: [(&'static str, u64); KINDS]) -> Walked {
	Ok(Counts::from(counts))
}

fn stored(services: &Services, room_id: &RoomId) -> Result<Oracle> {
	let oracle = Oracle::random(room_id, 1000, 1, 200);

	store(&services.manifold, &oracle)?;
	Ok(oracle)
}

fn restore_meta(services: &Services, oracle: &Oracle, handle: u64) {
	put_meta(services, handle, oracle.room_id(), oracle.kind(handle));
}

fn put_meta(services: &Services, handle: u64, room_id: &RoomId, kind: Kind) {
	services.db[META].insert(&handle.to_be_bytes(), Meta { room_id, kind }.encode());
}
