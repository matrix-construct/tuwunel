//! The room listings of the local aliases in `alias_roomid`.
//!
//! `aliasid_alias` lists each room's aliases under the room's ID, and one write
//! adds an alias to both columns. Versions before 1.9.1 emptied a room's listing
//! when one of its aliases was removed, so an alias can still resolve to a room
//! that does not list it.

use std::{fmt, str::from_utf8, sync::Arc};

use futures::{Stream, TryStreamExt, future::ready};
use ruma::{OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomId, ServerName};
use tuwunel_core::{
	Result, format_small_string,
	smallstr::SmallString,
	utils::{BoolExt, TryReadyExt, stream::TryBroadbandExt},
};
use tuwunel_database::{Interfix, KeyBuf, Map};

use super::{Check, Report, ScanExt, tally};
use crate::Services;

type AliasBuf = SmallString<[u8; 48]>;

type Mapping = (OwnedRoomAliasId, OwnedRoomId);

pub(super) static CHECK: Check = Check {
	name: "alias-listing",
	about: "Every local alias is listed under the room it maps to",
	quiescent: true,
	walk: |services, limit| tally(scan(services), limit),
};

/// A local alias its room does not list.
///
/// The alias still resolves, but whatever walks a room's aliases passes it by: a
/// room upgrade leaves it behind, and deleting or banning the room leaves the
/// name taken. Setting the alias again lists it.
pub enum Finding {
	/// The room the alias maps to does not list it.
	Unlisted {
		/// The alias.
		alias: OwnedRoomAliasId,

		/// The room it maps to.
		room_id: OwnedRoomId,
	},

	/// The mapping's key is not an alias localpart, or its value not a room ID.
	Unparsable {
		/// The stored key.
		key: KeyBuf,
	},
}

/// Streams each alias its room does not list, and each mapping that cannot be
/// read.
///
/// Only the mapping is checked. A listing left under a room its alias has moved
/// from is not reported, since every reader of the listing skips it.
#[tracing::instrument(level = "trace", skip_all)]
pub fn scan(services: &Services) -> impl Stream<Item = Result<Finding>> + Send + '_ {
	let listing = &services.db["aliasid_alias"];
	let server_name = services.globals.server_name();

	services.db["alias_roomid"]
		.raw_scan()
		.scanned(&services.server)
		.ready_and_then(move |(key, value)| {
			Ok(mapping(server_name, key, value).ok_or_else(|| KeyBuf::from_slice(key)))
		})
		.broad_and_then(async |mapping| match mapping {
			| Ok(mapping) => verify(listing, mapping).await,
			| Err(key) => Ok(Some(Finding::Unparsable { key })),
		})
		.ready_try_filter_map(Ok)
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Unlisted { .. } => "unlisted-alias",
			| Self::Unparsable { .. } => "unparsable-mapping",
		}
	}
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Unlisted { alias, room_id } => {
				write!(f, "alias {alias} maps to {room_id}, which does not list it")
			},
			| Self::Unparsable { key } => {
				write!(f, "alias mapping cannot be read: {}", key.escape_ascii())
			},
		}
	}
}

fn mapping(server_name: &ServerName, localpart: &[u8], room_id: &[u8]) -> Option<Mapping> {
	let localpart = from_utf8(localpart).ok()?;
	let alias: AliasBuf = format_small_string!("#{localpart}:{server_name}");
	let alias = RoomAliasId::parse(alias.as_str()).ok()?;
	let room_id: &RoomId = from_utf8(room_id).ok()?.try_into().ok()?;

	Some((alias, room_id.to_owned()))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn verify(listing: &Arc<Map>, (alias, room_id): Mapping) -> Result<Option<Finding>> {
	let prefix = (&room_id, Interfix);
	let listed = listing
		.stream_prefix_raw(&prefix)
		.try_any(|(_, stored)| ready(stored == alias.as_bytes()))
		.await?;

	let finding = listed
		.is_false()
		.then_some(Finding::Unlisted { alias, room_id });

	Ok(finding)
}
