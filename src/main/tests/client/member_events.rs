//! Member-event counting for the tests that declare this module by path.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it. A binary declaring it also declares the client harness and its
//! `get` and `query` modules, on which it builds.

use tuwunel_core::{Result, err, implement, ruma::RoomId};

use super::{client::Client, query::query_path};

const MEMBER_FILTER: &str = r#"{"types":["m.room.member"]}"#;

/// How many member events the latest page of up to a hundred holds.
///
/// A window rather than a room total, which is plenty for a room that only
/// ever saw one member.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn member_events(&self, room_id: &RoomId) -> Result<usize> {
	let query = [("dir", "b"), ("limit", "100"), ("filter", MEMBER_FILTER)];

	let path = format!("rooms/{room_id}/messages");
	let page = self.get(&query_path(&path, &query)?).await?;

	page["chunk"]
		.as_array()
		.map(Vec::len)
		.ok_or_else(|| err!("messages response omitted the chunk"))
}
