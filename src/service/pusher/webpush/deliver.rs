use std::time::Duration;

use ruma::{
	UInt, UserId,
	api::{
		client::push::{Pusher, WebPushPusherData},
		push_gateway::send_event_notification::v1::Notification,
	},
};
use tuwunel_core::{Err, Error, Result, debug_info, implement};

use super::{
	super::Service,
	body::encode,
	push::{Message, Verdict},
};

/// How long a push service holds a notice for an offline device.
///
/// MSC4174 asks for two days, the time a notice stays worth showing.
const NOTICE_TTL: Duration = Duration::from_hours(48);

/// One notice for a Web Push pusher, before it is shaped and sealed.
///
/// An event's notice and a counts-only badge notice both take this form.
pub(in super::super) struct Notice<'a> {
	/// The notification, as a push gateway would receive it.
	pub(in super::super) notification: &'a Notification,

	/// Whether the pusher asked for the event's IDs and the counts alone.
	pub(in super::super) event_id_only: bool,

	/// Whether the push service may wake the device for it.
	pub(in super::super) urgent: bool,

	/// The count the notice carries, recorded as delivered once the push
	/// service accepts it.
	pub(in super::super) unread: Option<UInt>,
}

/// Pushes a notice to an activated Web Push pusher and acts on the push
/// service's answer.
///
/// The push service keeps the notice for [`NOTICE_TTL`], and the send itself,
/// answer included, gets as long as a request to a push gateway. When the push
/// service reports the subscription gone, the pusher is deleted only if it
/// still sends to that subscription. A message the push service refuses is
/// dropped. Neither is retried.
///
/// # Errors
///
/// A throttled message is `M_LIMIT_EXCEEDED` carrying the push service's
/// `Retry-After`, and any other status a later attempt may get past is
/// `BadServerResponse`; both leave the notice queued for a retry. A failure to
/// shape, seal or send the message, or to read the pusher before deleting it,
/// is returned as is.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn deliver(
	&self,
	user_id: &UserId,
	pusher: &Pusher,
	binding: &WebPushPusherData,
	notice: Notice<'_>,
) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();
	let body = encode(notice.notification, &binding.data, notice.event_id_only)?;
	let message = Message {
		body: &body,
		ttl: NOTICE_TTL,
		urgent: notice.urgent,
		deadline: Duration::from_secs(self.services.config.network.http.total_timeout),
	};

	match self.push(pushkey, binding, message).await? {
		| Verdict::Refused => Ok(()),
		| Verdict::Throttled(retry_after) => Err(Error::limit_exceeded(
			retry_after.unwrap_or_default(),
			"The push service asked to slow down.",
		)),
		| Verdict::Failed(status) =>
			Err!(BadServerResponse("The push service answered {status}.")),
		| Verdict::Delivered => {
			if let Some(unread) = notice.unread {
				self.record_sent_badge(user_id, pushkey, unread);
			}

			Ok(())
		},
		| Verdict::Gone => {
			debug_info!(
				%user_id,
				app_id = %pusher.ids.app_id,
				"Push service reports the subscription gone; removing the pusher."
			);

			self.delete_pusher_if_bound(user_id, pushkey, binding)
				.await
		},
	}
}
