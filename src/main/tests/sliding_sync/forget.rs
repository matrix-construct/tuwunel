//! Sliding sync connections as stored before delivered snapshots were recorded.
//!
//! Such a connection holds no snapshot of the state a client was last sent, so
//! the server compares with the state at the client's position instead.

use tuwunel_core::Result;
use tuwunel_service::Services;

/// Clear the snapshot each loaded connection's rooms were last delivered against.
///
/// A zero snapshot is what a connection stored before snapshots were recorded holds.
pub(crate) async fn forget_delivered_snapshots(services: &Services) -> Result {
	for key in services.sync.list_loaded_connections().await {
		let connection = services.sync.get_loaded_connection(&key).await?;
		let mut connection = connection.lock().await;

		for room in connection.rooms.values_mut() {
			room.shortstatehash = 0;
		}
	}

	Ok(())
}
