//! Private room creation for the tests that declare this module by path.
//!
//! It stands apart from the client harness so only binaries using the helper
//! compile it. A binary declaring it also declares the client harness, whose
//! `Client` it extends.

use serde_json::json;
use tuwunel_core::{Result, implement, ruma::OwnedRoomId};

use super::client::Client;

/// Create a room with the private chat preset.
///
/// The preset makes the room invite-only.
#[implement(Client, params = "<'_>")]
pub(crate) async fn create_private_room(&self) -> Result<OwnedRoomId> {
	self.create_room(&json!({ "preset": "private_chat" }))
		.await
}
