//! Resolution of a state handle to the version it names.
//!
//! A handle names a version by its meta row, so resolving it is one point get
//! on the meta map. The service keeps no cache of resolved handles; a repeated
//! get is the database block cache's to serve.

#[cfg(test)]
mod tests;

use ruma::OwnedRoomId;
use tuwunel_core::{Result, debug, implement, result::NotFound};

use crate::rooms::{
	manifold::{
		Service,
		meta::{Kind, Meta},
	},
	short::ShortStateHash,
};

/// A state version a handle resolved to, owning what its reads need.
///
/// A caller resolves a handle once and passes the version to each read of it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Version {
	/// The room whose state the version is.
	pub room_id: OwnedRoomId,

	/// Where the version's rows sit.
	pub at: At,
}

/// Where a version's rows sit: at a chain position, or at a position in a side
/// group over a chain position.
///
/// A side version's cells its group never changed are its anchor's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum At {
	/// A chain version, at its position.
	Chain(u64),

	/// A side version, in its group over a chain position.
	Side {
		/// The group's id, its first version's position.
		group: u64,

		/// The version's own position in the group, its handle.
		position: u64,

		/// The chain position the group overlays.
		anchor: u64,
	},
}

/// Resolves a state handle through its meta row.
///
/// One point get on the meta map; reuse the returned version for every read of
/// the handle in a request. A handle with no meta row is `None`.
///
/// # Errors
///
/// A failed read, or a meta row that does not decode.
#[implement(Service)]
pub async fn resolve(&self, shortstatehash: ShortStateHash) -> Result<Option<Version>> {
	let meta = self
		.db
		.shortstatehash_statemeta
		.aqry::<8, _>(&shortstatehash)
		.await;

	#[cfg(test)]
	let meta = self.meta_read.read(meta);

	let version = meta
		.present()?
		.as_deref()
		.map(Meta::decode)
		.transpose()?
		.map(|meta| resolved(shortstatehash, meta));

	debug!(shortstatehash, found = version.is_some(), "Resolved a state handle.");

	Ok(version)
}

/// Returns the chain position a version reads its unchanged cells at.
///
/// A chain version's own position, or a side version's anchor.
#[implement(At)]
#[must_use]
pub fn anchor(self) -> u64 {
	match self {
		| Self::Chain(position) | Self::Side { anchor: position, .. } => position,
	}
}

fn resolved(shortstatehash: ShortStateHash, Meta { room_id, kind }: Meta<'_>) -> Version {
	let at = match kind {
		| Kind::Chain => At::Chain(shortstatehash),
		| Kind::Side { group, anchor } => At::Side { group, position: shortstatehash, anchor },
	};

	Version { room_id: room_id.to_owned(), at }
}
