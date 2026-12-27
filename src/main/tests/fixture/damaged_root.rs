//! A thread root whose event cannot be read.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use tuwunel_core::{Result, ruma::RoomId};
use tuwunel_matrix::pdu::{PduCount, PduId, RawPduId};
use tuwunel_service::Services;

/// The root [`damage_root`] maps.
///
/// Its ID resolves to a position, so unlike an unknown root it is a fault to
/// find no event there.
pub(crate) const DAMAGED_ROOT: &str = "$damaged:localhost";

/// A reply to [`DAMAGED_ROOT`] fails with this message once it is stored.
///
/// A local send answers it, and a pushed reply's per-PDU result carries it.
pub(crate) const THREAD_ERROR: &str =
	"M_INVALID_PARAM: Thread root not found: M_NOT_FOUND: Not found in database";

/// Maps [`DAMAGED_ROOT`] to a position in `room` that holds no event.
///
/// A send replying to it in a thread is stored, then answered with
/// [`THREAD_ERROR`].
#[tracing::instrument(level = "debug", skip(services))]
pub(crate) async fn damage_root(services: &Services, room: &RoomId) -> Result {
	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Normal(u64::MAX >> 1);
	let root_id: RawPduId = PduId { shortroomid, count }.into();

	services.db["eventid_pduid"].insert(DAMAGED_ROOT.as_bytes(), root_id.as_bytes());

	Ok(())
}
