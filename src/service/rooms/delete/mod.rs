use std::sync::Arc;

use futures::{FutureExt, StreamExt};
use ruma::{OwnedRoomAliasId, OwnedRoomId, OwnedUserId, RoomId, UserId};
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Result, debug,
	result::LogErr,
	trace,
	utils::{ReadyExt, future::BoolExt},
	warn,
};

use crate::rooms::timeline::RoomMutexGuard;

#[cfg(test)]
mod tests;

pub struct Service {
	services: Arc<crate::services::OnceServices>,
}

/// Records local-user eviction results and aliases targeted for removal.
///
/// Its serialized layout matches Synapse's `ShutdownRoom`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ShutdownRoom {
	pub kicked_users: Vec<OwnedUserId>,
	pub failed_to_kick_users: Vec<OwnedUserId>,
	pub local_aliases: Vec<OwnedRoomAliasId>,
	pub new_room_id: Option<OwnedRoomId>,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self { services: args.services.clone() }))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Leaves a room for a local user, then deletes the room when no local user
	/// is left joined or invited.
	///
	/// The caller has checked that `rooms.delete_after_leave` is set. Deleting
	/// the room destroys a leave event still queued for its servers, so the last
	/// member leaves through another server in the room, which sends the leave
	/// on. When none takes it, the room is deleted without the others hearing
	/// of the leave, as when the room is banned or disabled here and none is
	/// asked. A leave too large to send, or refused by the room's policy
	/// server, is an error, and the room stays.
	#[tracing::instrument(
		level = "debug",
		skip_all,
		fields(
			%user_id,
			%room_id,
		),
	)]
	pub async fn leave_and_delete_if_last(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		state_lock: RoomMutexGuard,
	) -> Result {
		debug_assert!(
			self.services.config.rooms.delete_after_leave,
			"Caller must check whether rooms.delete_after_leave is configured."
		);

		// The state lock keeps out a new local member or invite until the end.
		let state_cache = &self.services.state_cache;
		let others_joined = state_cache
			.local_users_in_room(room_id)
			.ready_any(|other| other != user_id);

		let others_invited = state_cache
			.local_users_invited_to_room(room_id)
			.ready_any(|other| other != user_id);

		let last = !others_joined.or(others_invited).await;
		let is_shared = || {
			state_cache
				.room_servers(room_id)
				.ready_any(|server| !self.services.globals.server_is_ours(server))
		};

		// No other server is asked about a room that is banned or disabled here.
		let metadata = &self.services.metadata;
		let is_barred = || {
			metadata
				.is_banned(room_id)
				.or(metadata.is_disabled(room_id))
		};

		let through_room = last
			&& state_cache.is_joined(user_id, room_id).await
			&& !is_barred().await
			&& is_shared().await;

		let membership = &self.services.membership;

		if through_room {
			membership
				.leave_through_room(user_id, room_id, reason, &state_lock)
				.await?;
		} else {
			let remote_leave_now = false;

			membership
				.leave(user_id, room_id, reason, remote_leave_now, &state_lock)
				.await?;
		}

		if !last {
			trace!(?room_id, "Not deleting with local joined or invited");
			return Ok(());
		}

		debug!(?room_id, "Preparing to delete room...");

		let force = false;

		self.delete_room(room_id, force, state_lock)
			.boxed() // size firewall
			.await?;

		Ok(())
	}

	pub async fn delete_room(
		&self,
		room_id: &RoomId,
		force: bool,
		state_lock: RoomMutexGuard,
	) -> Result<ShutdownRoom> {
		let summary = self.shutdown_room(room_id, &state_lock).await;

		self.purge_room(room_id, force, &state_lock).await;

		debug!(?room_id, "Successfully deleted room from our database");

		Ok(summary)
	}

	/// Evicts every local user, strips the room's local aliases, and
	/// unpublishes it from the directory, returning the shutdown summary. The
	/// admin delete runs this phase alone when `purge` is false.
	pub async fn shutdown_room(
		&self,
		room_id: &RoomId,
		state_lock: &RoomMutexGuard,
	) -> ShutdownRoom {
		debug!(?room_id, "Making all local users leave the room and forgetting it");
		let (kicked_users, failed_to_kick_users) = self
			.services
			.state_cache
			.local_users_in_room(room_id)
			.map(ToOwned::to_owned)
			.fold((Vec::new(), Vec::new()), async |(mut kicked, mut failed), user_id| {
				match self
					.services
					.membership
					.leave(&user_id, room_id, Some("Room Deleted".into()), true, state_lock)
					.await
				{
					| Ok(()) => kicked.push(user_id),
					| Err(e) => {
						warn!(%e, "Failed to leave room");
						failed.push(user_id);
					},
				}

				(kicked, failed)
			})
			.await;

		debug!("Deleting all our room aliases for the room");
		let local_aliases = self
			.services
			.alias
			.local_aliases_for_room(room_id)
			.map(ToOwned::to_owned)
			.collect::<Vec<_>>()
			.await;

		for alias in &local_aliases {
			self.services
				.alias
				.remove_alias(alias)
				.await
				.log_err()
				.ok();
		}

		debug!("Removing/unpublishing room from our room directory");
		self.services.directory.set_not_public(room_id);

		ShutdownRoom {
			kicked_users,
			failed_to_kick_users,
			local_aliases,
			new_room_id: None,
		}
	}

	/// Wipes the room's storage. `force` widens the erasure of local users'
	/// left-state (it is not Synapse's `force_purge`).
	async fn purge_room(&self, room_id: &RoomId, force: bool, state_lock: &RoomMutexGuard) {
		// First, so the sweeps below clear whatever a running obligation wrote.
		debug!("Deleting the room's outstanding obligations");
		self.services
			.obligations
			.delete_room(room_id)
			.await
			.log_err()
			.ok();

		// Backfill stages no obligation. Held to the end, this lock makes one
		// in flight place its event first or find the short id gone.
		let _insert = self
			.services
			.timeline
			.mutex_insert
			.lock(room_id)
			.await;

		debug!("Deleting room's threads from database");
		self.services
			.threads
			.delete_all_rooms_threads(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting all the room's search token IDs from our database");
		self.services
			.search
			.delete_all_search_tokenids_for_room(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting all room's forward extremities from our database");
		self.services
			.state
			.delete_all_rooms_forward_extremities(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting all the room's event (PDU) references");
		self.services
			.pdu_metadata
			.delete_all_referenced_for_room(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting all the room's typed relation index entries");
		self.services
			.pdu_metadata
			.delete_all_relatesto_typed_for_room(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting all the room's soft-fail markers");
		self.services
			.pdu_metadata
			.delete_all_soft_failed_for_room(room_id)
			.await;

		debug!("Deleting all the room's sticky event rows");
		self.services.sticky.delete_room(room_id).await;

		debug!("Deleting all the room's pending redactions");
		self.services
			.timeline
			.delete_pending_redactions(room_id)
			.await;

		debug!("Deleting all the room's member counts");
		self.services
			.state_cache
			.delete_room_join_counts(room_id, force)
			.await
			.log_err()
			.ok();

		debug!("Deleting all the room's private read receipts");
		self.services
			.read_receipt
			.delete_all_read_receipts(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting the room's last notifications read.");
		self.services
			.pusher
			.delete_room_notification_read(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting the room's state from our database");
		self.services
			.state
			.delete_room_shortstatehash(room_id, state_lock)
			.await
			.log_err()
			.ok();

		debug!("Deleting PDUs");
		self.services
			.timeline
			.delete_pdus(room_id)
			.await
			.log_err()
			.ok();

		debug!("Deleting internal room ID from our database");
		self.services
			.short
			.delete_shortroomid(room_id)
			.await
			.log_err()
			.ok();
	}
}
