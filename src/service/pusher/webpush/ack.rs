//! Acknowledging a Web Push pusher's activation token.
//!
//! The client posts back the token pushed to its subscription, which proves it
//! receives pushes there and activates the pusher awaiting the token.

use std::pin::pin;

use ruma::{UserId, api::client::push::Pusher};
use tuwunel_core::{
	Err, Result, implement,
	smallstr::SmallString,
	utils::stream::{ReadyExt, TryIgnore},
};
use tuwunel_database::{Ignore, Interfix, deserialize_from_slice};

use super::{super::Service, register::Activation};

/// Names the pusher found holding the token.
///
/// A Web Push pushkey, an uncompressed P-256 point in unpadded base64url, takes
/// 87 bytes.
type PushKey = SmallString<[u8; 88]>;

/// Reports the outcome of checking the pusher row again under its lock.
///
/// The token was found without the row's lock, so only the row read again
/// under it decides; the route answers each outcome with its own error.
pub(in super::super) enum Acked {
	/// The pusher awaited the token, and is activated now.
	Activated,

	/// The pusher awaited the token, which has lapsed.
	Expired,

	/// The row no longer awaits the token: it was replaced, acknowledged or
	/// deleted since the token was found, or names another app.
	Stale,
}

/// Activates the sender's Web Push pusher that awaits the token posted.
///
/// Only the sender's own pushers are searched, so a token posted from another
/// account activates nothing.
///
/// # Errors
///
/// `M_NOT_FOUND` when the sender has no pusher of any kind for the app; the
/// unstable expired activation token error when the token lapsed, and the
/// unstable unknown one when no pusher for the app awaits it.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%sender,
		%app_id,
	),
)]
pub async fn ack_pusher(&self, sender: &UserId, app_id: &str, token: &str) -> Result {
	let acked = match self.awaiting_pushkey(sender, token).await {
		| None => Acked::Stale,
		| Some(pushkey) =>
			self.acknowledge_pusher(sender, &pushkey, app_id, token)
				.await?,
	};

	match acked {
		| Acked::Activated => Ok(()),
		| Acked::Expired =>
			Err!(Request(UnstableExpiredActivationToken("The activation token has expired."))),
		| Acked::Stale if self.has_app_pusher(sender, app_id).await => Err!(Request(
			UnstableUnknownActivationToken("No pusher awaits this activation token.")
		)),
		| Acked::Stale => Err!(Request(NotFound("No pusher has this app_id."))),
	}
}

/// Finds the pushkey of the sender's pusher whose row holds the token.
///
/// The row is only a candidate: the acknowledgement checks it again under its
/// lock.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn awaiting_pushkey(&self, sender: &UserId, token: &str) -> Option<PushKey> {
	let rows = self
		.db
		.senderkey_pusher
		.stream_prefix(&(sender, Interfix))
		.ignore_err();

	pin!(rows)
		.ready_find_map(|((_, pushkey), row): ((Ignore, &str), &[u8])| {
			holds_token(row, token).then(|| PushKey::from_str(pushkey))
		})
		.await
}

fn holds_token(row: &[u8], token: &str) -> bool {
	deserialize_from_slice(row)
		.is_ok_and(|activation: Activation| activation.token.as_deref().eq(&Some(token)))
}

/// Checks whether the sender has a pusher of any kind for the app.
///
/// It tells an unknown app from an unknown token, so it is read only when no
/// pusher awaited the token; MSC4174 answers an unknown token for any app that
/// has a pusher.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn has_app_pusher(&self, sender: &UserId, app_id: &str) -> bool {
	self.db
		.senderkey_pusher
		.stream_prefix(&(sender, Interfix))
		.ignore_err()
		.ready_any(|(_, row): (Ignore, &[u8])| pusher_for(row, app_id))
		.await
}

fn pusher_for(row: &[u8], app_id: &str) -> bool {
	deserialize_from_slice(row).is_ok_and(|pusher: Pusher| pusher.ids.app_id.eq(app_id))
}
