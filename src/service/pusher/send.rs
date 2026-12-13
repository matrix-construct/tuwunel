use futures::{
	FutureExt,
	future::{join3, join4},
};
use ruma::{
	UInt, UserId,
	api::{
		client::push::{Pusher, PusherKind, WebPushPusherData},
		push_gateway::send_event_notification::v1::{
			Device, Notification, NotificationCounts, NotificationPriority, PusherData, Request,
		},
	},
	events::TimelineEventType,
	push::{Action, HighlightTweakValue, HttpPusherData, PushFormat, Ruleset, Tweak},
	serde::JsonObject,
};
use serde_json::{Value as JsonValue, value::to_raw_value};
use tuwunel_core::{
	Result, debug, err, error, implement, result::NotFound, trace, utils::BoolExt, warn,
};
use tuwunel_matrix::Event;
use url::Url;

use super::{Evaluate, webpush::Notice};

/// Where a pusher's notices go.
///
/// Only the kinds pushed through the sending queue have one, and a Web Push
/// pusher only once its client activated it.
#[derive(Clone, Copy)]
enum Route<'a> {
	Http(&'a HttpPusherData),
	WebPush(&'a WebPushPusherData),
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn send_push_notice<E>(
	&self,
	user_id: &UserId,
	pusher: &Pusher,
	ruleset: &Ruleset,
	event: &E,
) -> Result
where
	E: Event,
{
	let room_id = event.room_id();
	let power_levels = self
		.services
		.state_accessor
		.get_power_levels(room_id)
		.map(Result::ok);

	let (power_levels, related_events, room_joined_count) =
		join3(power_levels, self.related_events(event), self.joined_count(room_id)).await;

	let serialized = event.to_push_format();
	let actions = self
		.get_actions(Evaluate {
			user: user_id,
			ruleset,
			power_levels: power_levels.as_ref(),
			pdu: &serialized,
			room_id,
			related_events: related_events.as_ref(),
			room_joined_count,
		})
		.await;

	let notify = actions.iter().any(Action::should_notify);
	let tweak_count = actions
		.iter()
		.filter(|action| matches!(action, Action::SetTweak(_)))
		.count();

	trace!(
		%user_id,
		event_id = %event.event_id(),
		actions = %actions.len(),
		notify,
		tweaks = tweak_count,
		"Push notice decision",
	);

	if notify || self.services.config.push.everything {
		let tweaks: Vec<Tweak> = actions
			.iter()
			.filter_map(|action| match action {
				| Action::SetTweak(tweak) => Some(tweak.clone()),
				| _ => None,
			})
			.collect();

		self.send_notice(user_id, pusher, tweaks, event)
			.await?;
	}

	Ok(())
}

/// Send an account-wide counts-only notification to a pusher.
///
/// Enabled HTTP pushers and activated Web Push pushers emit the notice,
/// including an explicit zero, unless the pusher opts out of badge counts. The
/// delivery is skipped only when the total last delivered to the pusher equals
/// the current one; with none recorded, it is sent.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn send_badge_notice(&self, user_id: &UserId, pusher: &Pusher) -> Result {
	let Some(route) = route(pusher).filter(Route::counted) else {
		return Ok(());
	};

	let unread = UInt::new_saturating(self.global_notification_count(user_id).await);

	if self.sent_badge(user_id, &pusher.ids.pushkey) == Some(unread) {
		return Ok(());
	}

	let counts = counts(Some(unread));
	let device = self.device(pusher, route)?;
	let notify = Notification {
		counts,
		..Notification::new(vec![device])
	};

	match route {
		| Route::Http(http) =>
			self.send_http_notice(user_id, pusher, http, notify, Some(unread))
				.await,
		| Route::WebPush(binding) => {
			let notice = Notice {
				notification: &notify,
				event_id_only: false,
				urgent: false,
				unread: Some(unread),
			};

			self.deliver(user_id, pusher, binding, notice)
				.await
		},
	}
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_notice<Pdu: Event>(
	&self,
	user_id: &UserId,
	pusher: &Pusher,
	tweaks: Vec<Tweak>,
	event: &Pdu,
) -> Result {
	let Some(route) = route(pusher) else {
		return Ok(());
	};

	let prio = priority(event, &tweaks);
	let urgent = prio == NotificationPriority::High;
	let notify = self
		.event_notification(user_id, event, prio, route)
		.await;

	let unread = route.counted().then_some(notify.counts.unread);
	let tweaks = route
		.event_id_only()
		.is_false()
		.then_some(tweaks)
		.unwrap_or_default();

	let device = self.device(pusher, route)?;
	let devices = vec![Device { tweaks, ..device }];
	let notify = Notification { devices, ..notify };

	match route {
		| Route::Http(http) =>
			self.send_http_notice(user_id, pusher, http, notify, unread)
				.await,
		| Route::WebPush(binding) => {
			let notice = Notice {
				notification: &notify,
				event_id_only: route.event_id_only(),
				urgent,
				unread,
			};

			self.deliver(user_id, pusher, binding, notice)
				.await
		},
	}
}

/// The delivery a pusher takes, if any.
///
/// A Web Push pusher takes none until its client acknowledges the activation
/// push, as MSC4174 asks. Email pushers are mailed elsewhere, and a kind this
/// server does not know is never pushed to.
fn route(pusher: &Pusher) -> Option<Route<'_>> {
	match &pusher.kind {
		| PusherKind::Http(http) => Some(Route::Http(http)),
		| PusherKind::WebPush(binding) | PusherKind::UnstableWebPush(binding)
			if pusher.activated == Some(true) =>
			Some(Route::WebPush(binding)),
		| PusherKind::WebPush(_) | PusherKind::UnstableWebPush(_) => {
			debug!(app_id = %pusher.ids.app_id, "Web Push pusher not activated; nothing sent");
			None
		},
		| _ => None,
	}
}

/// Whether the pusher's notices carry the counts, which its client may opt out
/// of (MSC4076).
///
/// Either the unstable key or its stable name, set to `true`, opts out.
#[implement(Route, params = "<'_>")]
fn counted(&self) -> bool {
	["org.matrix.msc4076.disable_badge_count", "disable_badge_count"]
		.iter()
		.all(|key| {
			self.data()
				.get(*key)
				.and_then(JsonValue::as_bool)
				.ne(&Some(true))
		})
}

#[implement(Route, params = "<'_>")]
fn data(&self) -> &JsonObject {
	match self {
		| Self::Http(http) => &http.data,
		| Self::WebPush(binding) => &binding.data,
	}
}

#[implement(Route, params = "<'_>")]
fn event_id_only(&self) -> bool {
	let format = match self {
		| Self::Http(http) => http.format.as_ref(),
		| Self::WebPush(binding) => binding.format.as_ref(),
	};

	format == Some(&PushFormat::EventIdOnly)
}

/// Builds the notification an event sends to a pusher, without its devices.
///
/// An `event_id_only` pusher gets the event's IDs and the counts alone, and a
/// pusher opting out of badge counts gets no counts. A field whose read fails
/// is left out, so the notice still goes.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn event_notification<Pdu: Event>(
	&self,
	user_id: &UserId,
	event: &Pdu,
	prio: NotificationPriority,
	route: Route<'_>,
) -> Notification {
	let room_id = event.room_id();
	let unread = route
		.counted()
		.then_async(async || UInt::new_saturating(self.global_notification_count(user_id).await));

	let ids = Notification {
		event_id: event.event_id().to_owned().into(),
		room_id: room_id.to_owned().into(),
		..Notification::new(Vec::new())
	};

	if route.event_id_only() {
		let counts = counts(unread.await);

		return Notification { counts, ..ids };
	}

	let sender = event.sender();
	let kind = event.kind();
	let display_name = self.services.profile.displayname(sender);
	let room_name = self.services.state_accessor.get_name(room_id);
	let room_alias = self
		.services
		.state_accessor
		.get_canonical_alias(room_id);

	let (display_name, room_name, room_alias, unread) =
		join4(display_name, room_name, room_alias, unread).await;

	let room = room_id.as_str();
	let user_is_target =
		*kind == TimelineEventType::RoomMember && event.state_key() == Some(user_id.as_str());

	Notification {
		prio,
		sender: sender.to_owned().into(),
		event_type: kind.to_owned().into(),
		content: to_raw_value(event.content()).ok(),
		user_is_target,
		sender_display_name: readable(display_name, "sender display name", sender.as_str()),
		room_name: readable(room_name, "room name", room),
		room_alias: readable(room_alias, "room alias", room),
		counts: counts(unread),
		..ids
	}
}

/// The device a notice to the pusher names.
///
/// An HTTP device carries the pusher's data for the gateway once its URL
/// passes; a Web Push device carries the app ID and pushkey alone (MSC4174).
#[implement(super::Service)]
fn device(&self, pusher: &Pusher, route: Route<'_>) -> Result<Device> {
	match route {
		| Route::Http(http) => self.prepare_http_pusher(pusher, http),
		| Route::WebPush(_) => Ok(addressee(pusher)),
	}
}

#[implement(super::Service)]
fn prepare_http_pusher(&self, pusher: &Pusher, http: &HttpPusherData) -> Result<Device> {
	let address = &http.url;
	let url = Url::parse(address).map_err(|e| {
		err!(Request(InvalidParam(
			warn!(url = %address, error = %e, "HTTP pusher URL is not a valid URL")
		)))
	})?;

	self.check_http_pusher_url(&url)?;

	let data = PusherData {
		format: http.format.clone(),
		data: http.data.clone(),
	};

	Ok(Device { data, ..addressee(pusher) })
}

fn addressee(pusher: &Pusher) -> Device {
	Device::new(pusher.ids.app_id.clone(), pusher.ids.pushkey.clone())
}

/// Deliver one notification to the pusher's gateway and honor its verdict.
///
/// A pushkey the gateway names in `rejected` has its pusher removed. `unread`
/// names the counts value on the wire; it is recorded as delivered only after
/// the gateway accepts, so a failed or rejected send leaves the next refresh
/// unconditional.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn send_http_notice(
	&self,
	user_id: &UserId,
	pusher: &Pusher,
	http: &HttpPusherData,
	notify: Notification,
	unread: Option<UInt>,
) -> Result {
	let response = self
		.send_request(&http.url, Request::new(notify))
		.await?;

	let pushkey = &pusher.ids.pushkey;

	if response.rejected.contains(pushkey) {
		error!(
			url = %http.url,
			%pushkey,
			"Push gateway rejected the pushkey; removing the pusher. Push notifications \
			 for this device stop until the client registers a new pusher.",
		);

		self.delete_pusher(user_id, pushkey).await;

		return Ok(());
	}

	if let Some(unread) = unread {
		self.record_sent_badge(user_id, pushkey, unread);
	}

	Ok(())
}

/// The priority of an event's notification: high when the event is encrypted
/// or its rules ask for a highlight or a sound.
///
/// A Web Push notice is sent with `Urgency: high` for the same events.
pub(super) fn priority<Pdu: Event>(event: &Pdu, tweaks: &[Tweak]) -> NotificationPriority {
	let urgent = *event.kind() == TimelineEventType::RoomEncrypted
		|| tweaks.iter().any(|tweak| {
			matches!(tweak, Tweak::Highlight(HighlightTweakValue::Yes) | Tweak::Sound(_))
		});

	if urgent {
		NotificationPriority::High
	} else {
		NotificationPriority::Low
	}
}

fn counts(unread: Option<UInt>) -> NotificationCounts {
	unread
		.map(|unread| NotificationCounts::new_explicit(Some(unread), None))
		.unwrap_or_default()
}

/// A notification field's value, or nothing when it is unset or unreadable.
///
/// A missing record omits the field silently. Any other failure is logged with
/// the field and its user or room ID before the field is omitted.
fn readable<T>(read: Result<T>, field: &str, subject: &str) -> Option<T> {
	read.present()
		.inspect_err(|error| {
			warn!(%error, field, subject, "Notification field unreadable; left out");
		})
		.ok()
		.flatten()
}
