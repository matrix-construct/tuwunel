//! Users' pushers and the notifications they deliver.
//!
//! The service stores pushers, evaluates push rules for each appended event,
//! keeps notification counts, and delivers to push gateways and by email.

mod append;
mod badge;
mod counters;
mod email;
mod notification;
mod redact;
mod request;
mod send;
mod suppressed;
#[cfg(test)]
mod tests;
mod webpush;

use std::{
	borrow::Cow,
	collections::BTreeMap,
	sync::{Arc, LazyLock},
};

use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	DeviceId, EventId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt,
	UserId,
	api::client::push::{
		Pusher, PusherIds, PusherKind, WebPushPusherData,
		set_pusher::v3::{PusherAction, PusherPostData},
	},
	events::{
		AnySyncTimelineEvent, GlobalAccountDataEventType, push_rules::PushRulesEvent,
		room::power_levels::RoomPowerLevels,
	},
	push::{Action, FlattenedJson, PushConditionPowerLevelsCtx, PushConditionRoomCtx, Ruleset},
	serde::Raw,
	uint,
};
use serde::Deserialize;
use serde_json::{Value as JsonValue, to_value};
use tracing::Level;
use tuwunel_core::{
	Err, Result, err, implement,
	smallvec::SmallVec,
	utils::{
		BoolExt, MutexMap, MutexMapGuard,
		future::{OptionFutureExt, TryExtExt},
		result::{ErrLog, NotFound},
		stream::{
			BroadbandExt, IterStream, ReadyExt, TryIgnore, TryReadyExt, WidebandExt,
			automatic_width,
		},
	},
	warn,
};
use tuwunel_database::{Database, Deserialized, Ignore, Interfix, Map, deserialize_from_slice};
use tuwunel_matrix::Event;
use url::Url;

pub(crate) use self::redact::Refund;
pub use self::{
	append::{Notified, Placed, Push, Pushed},
	counters::Counters,
	email::Outcome as EmailOutcome,
	notification::Reset,
	suppressed::{SuppressedPushes, SuppressedRooms},
	webpush::Answer,
};
use self::{
	badge::SentBadges,
	email::{PusherKey, pusher_key},
	webpush::{Vapid, decode_pusher, same_binding},
};

/// The events an event relates to, keyed by relation type, for MSC3664.
type RelatedEvents = BTreeMap<String, FlattenedJson>;

/// Guards one user's counter in one room across a read-modify-write.
///
/// It holds one entry per (room, user) with an increment (append), decrement
/// (redaction) or reset (receipt, local send) in flight. A reset holds the
/// notification class's entry, through [`Counters`].
type CountMutex = MutexMap<(OwnedRoomId, OwnedUserId), ()>;

type Candidates = SmallVec<[OwnedUserId; 1]>;

type EvictionGuards = SmallVec<[MutexMapGuard<PusherKey, ()>; 2]>;

/// The inputs for evaluating one user's push rules against one event.
pub struct Evaluate<'a, 'b> {
	/// The user whose rules are evaluated, and who is notified.
	pub user: &'b UserId,

	/// The user's ruleset, which outlives the borrowed actions returned.
	pub ruleset: &'a Ruleset,

	/// The room's power levels, without which some conditions never match.
	pub power_levels: Option<&'b RoomPowerLevels>,

	/// The event being evaluated, in the format the conditions flatten.
	pub pdu: &'b Raw<AnySyncTimelineEvent>,

	/// The room the event was sent to.
	pub room_id: &'b RoomId,

	/// The joined member count the room member count conditions compare.
	pub room_joined_count: UInt,

	/// The events it relates to, or `None` where they are not resolved at all.
	pub related_events: Option<&'b Arc<RelatedEvents>>,
}

/// MSC3664 matches a reply as if it carried a relation of this type.
const IN_REPLY_TO: &str = "m.in_reply_to";

/// Shared by every event that resolves no relations, which is every event
/// while MSC3664 evaluation is disabled.
static NO_RELATED_EVENTS: LazyLock<Arc<RelatedEvents>> = LazyLock::new(Arc::default);

#[derive(Deserialize)]
struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	relates_to: RelatesTo,
}

#[derive(Deserialize)]
struct RelatesTo {
	rel_type: Option<String>,

	event_id: Option<OwnedEventId>,

	#[serde(rename = "m.in_reply_to")]
	in_reply_to: Option<InReplyTo>,
}

#[derive(Deserialize)]
struct InReplyTo {
	event_id: OwnedEventId,
}

/// The device a pusher row records, read without the rest of the row.
///
/// Every other field is ignored, so a row of any pusher kind decodes, and a
/// row stored before rows carried their device decodes with none.
#[derive(Deserialize)]
struct Registrant {
	device_id: Option<OwnedDeviceId>,
}

/// Stores pushers and delivers the notifications they ask for.
///
/// The sending queue delivers to HTTP and Web Push pushers, and this service's
/// worker mails email pushers.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	notification_increment_mutex: CountMutex,
	highlight_increment_mutex: CountMutex,
	db: Data,
	suppressed: suppressed::SuppressedQueue,
	sent_badges: SentBadges,
	email_wakes: email::Wakes,
	email_locks: email::Locks,
	/// Serializes eviction through registration across users, with one entry
	/// per distinct pushkey with live contenders.
	registration_locks: MutexMap<String, ()>,
	vapid: Option<Vapid>,
}

struct Data {
	db: Arc<Database>,
	origin_vapidtoken: Arc<Map>,
	senderkey_emailcursor: Arc<Map>,
	senderkey_pusher: Arc<Map>,
	senderkeyroom_emailthrottle: Arc<Map>,
	pushkey_deviceid: Arc<Map>,
	pushkeysender_pusher: Arc<Map>,
	useridcount_notification: Arc<Map>,
	userroomid_highlightcount: Arc<Map>,
	userroomid_notificationcount: Arc<Map>,
	roomuserid_lastnotificationread: Arc<Map>,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			notification_increment_mutex: MutexMap::new(),
			highlight_increment_mutex: MutexMap::new(),
			db: Data {
				db: args.db.clone(),
				origin_vapidtoken: args.db["origin_vapidtoken"].clone(),
				senderkey_emailcursor: args.db["senderkey_emailcursor"].clone(),
				senderkey_pusher: args.db["senderkey_pusher"].clone(),
				senderkeyroom_emailthrottle: args.db["senderkeyroom_emailthrottle"].clone(),
				pushkey_deviceid: args.db["pushkey_deviceid"].clone(),
				pushkeysender_pusher: args.db["pushkeysender_pusher"].clone(),
				useridcount_notification: args.db["useridcount_notification"].clone(),
				userroomid_highlightcount: args.db["userroomid_highlightcount"].clone(),
				userroomid_notificationcount: args.db["userroomid_notificationcount"].clone(),
				roomuserid_lastnotificationread: args.db["roomuserid_lastnotificationread"]
					.clone(),
			},
			suppressed: suppressed::SuppressedQueue::default(),
			sent_badges: SentBadges::default(),
			email_wakes: email::Wakes::default(),
			email_locks: MutexMap::new(),
			registration_locks: MutexMap::new(),
			vapid: Vapid::load(args.db)?,
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		if self.db.db.is_read_only() {
			return Ok(()); // Mailed notifications could not be recorded and would be mailed again.
		}

		self.email_worker().await;

		Ok(())
	}

	async fn interrupt(&self) { self.close_email_wakes(); }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Stores or deletes one of the user's pushers, as `/pushers/set` asks, and
/// returns whether the pusher stored awaits activation.
///
/// Storing refuses an HTTP pusher whose URL is invalid or forbidden. It
/// refuses an email pusher when the server has no SMTP, or when the address is
/// malformed or not verified on the user's account, and a Web Push pusher the
/// server cannot deliver to. Without `append`, it deletes other users'
/// pushers of the same pushkey, app and kind before storing the new pusher,
/// except for Web Push. Web Push waits until registration succeeds, including
/// the attempt to push an activation token for an unacknowledged subscription.
///
/// # Errors
///
/// The registration is refused, a row cannot be read or written, or the
/// activation push fails. A failed eviction can come after a Web Push pusher is
/// stored, and posting the registration again completes it.
#[implement(Service)]
pub async fn set_pusher(
	&self,
	sender: &UserId,
	sender_device: &DeviceId,
	pusher: &PusherAction,
) -> Result<bool> {
	match pusher {
		| PusherAction::Post(data) =>
			self.set_pusher_post(sender, sender_device, pusher, data)
				.await,
		| PusherAction::Delete(ids) => {
			self.set_pusher_delete(sender, ids).await?;

			Ok(false)
		},
	}
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn set_pusher_delete(&self, sender: &UserId, ids: &PusherIds) -> Result {
	let pushkey = ids.pushkey.as_str();
	let _lock = self.email_lock(sender, pushkey).await;
	let row = self
		.db
		.senderkey_pusher
		.qry(&(sender, pushkey))
		.await
		.present()?;

	if let Some(row) = row
		&& deserialize_from_slice(&row)
			.is_ok_and(|pusher: Pusher| pusher.ids.app_id != ids.app_id)
	{
		return Ok(());
	}

	self.remove_pusher(sender, pushkey).await;

	Ok(())
}

#[implement(Service)]
async fn set_pusher_post(
	&self,
	sender: &UserId,
	sender_device: &DeviceId,
	action: &PusherAction,
	data: &PusherPostData,
) -> Result<bool> {
	let pusher = &data.pusher;
	let pushkey = pusher.ids.pushkey.as_str();

	if pushkey.len() > 512 {
		return Err!(Request(InvalidParam("Push key length cannot be greater than 512 bytes.")));
	}

	if pusher.ids.app_id.as_str().len() > 64 {
		return Err!(Request(InvalidParam("App ID length cannot be greater than 64 bytes.")));
	}

	if let PusherKind::Http(http) = &pusher.kind {
		let url = &http.url;
		let url = Url::parse(&http.url).map_err(|e| {
			err!(Request(InvalidParam(warn!(%url, "HTTP pusher URL is not a valid URL: {e}"))))
		})?;

		self.check_http_pusher_url(&url)?;
	}

	if matches!(pusher.kind, PusherKind::Email(_)) {
		self.check_email_pusher(sender, pushkey).await?;
	}

	self.check_webpush_pusher(pushkey, &pusher.kind)?;

	let action = stored_action(action, data);
	let binding = pusher.kind.web_push();

	let registration = data
		.append
		.is_false()
		.and_is(binding.is_none())
		.then_async(async || {
			let guard = self.registration_locks.lock(pushkey).await;

			self.evict_pushkey(sender, pusher, None)
				.map_ok(|()| guard)
				.await
		})
		.await
		.transpose()?;

	let token = self
		.put_pusher(sender, sender_device, pushkey, &action)
		.await?;

	drop(registration);
	self.forget_sent_badge(sender, pushkey);

	let Some(binding) = binding else {
		return Ok(false);
	};

	let token = token.as_deref();

	if let Some(token) = token {
		self.send_activation(sender, &pusher.ids, binding, token)
			.await?;
	}

	if !data.append {
		self.evict_pushkey(sender, pusher, token).await?;
	}

	Ok(token.is_some())
}

/// The registration as its row stores it, without a client-sent `activated`.
///
/// Only the server marks a pusher activated, so a flag the client posted is
/// never stored or listed back.
fn stored_action<'a>(action: &'a PusherAction, data: &PusherPostData) -> Cow<'a, PusherAction> {
	data.pusher
		.activated
		.map(|_| {
			let pusher = Pusher { activated: None, ..data.pusher.clone() };

			Cow::Owned(PusherAction::Post(PusherPostData { pusher, append: data.append }))
		})
		.unwrap_or(Cow::Borrowed(action))
}

/// Deletes other users' pushers of this pushkey, app and kind, as a
/// registration without `append` asks.
///
/// Migration indexes pushers registered before the index existed. Each
/// candidate's own row is read again under its lock and deleted only if it
/// still matches, so a stale index row or a pusher since replaced by another
/// app or kind is kept. Matching the kind keeps a
/// registration of one kind from deleting an email pusher, whose address is
/// checked against the account only for its own kind.
///
/// # Errors
///
/// The index, a candidate's row, or the sender's own Web Push row cannot be
/// read. The index is read whole first, so a fault there deletes nothing. A
/// later one is returned once every candidate is judged and every removal is
/// finished: a removed pusher has left the index, so a retry would not find
/// what an interrupted removal left.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(%sender),
)]
async fn evict_pushkey(&self, sender: &UserId, pusher: &Pusher, token: Option<&str>) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();
	let prefix = (pushkey, Interfix);
	let web_push = pusher.kind.web_push().is_some();

	let candidates: Candidates = self
		.db
		.pushkeysender_pusher
		.keys_prefix(&prefix)
		.ready_try_filter_map(|(_, user): (Ignore, &UserId)| {
			Ok(user.ne(sender).then(|| user.to_owned()))
		})
		.try_collect()
		.await?;

	candidates
		.iter()
		.stream()
		.broad_then(async |user| {
			web_push
				.then_async(|| self.evict_webpush_candidate(sender, user, pusher, token))
				.unwrap_or_else_async(|| self.evict_candidate(user, pusher))
				.await
		})
		.ready_fold(Ok(()), Result::and)
		.await
}

/// Evicts a matching pusher only while the sender's registration is current.
///
/// Reciprocal registrations take both locks in key order. The second then
/// sees its own deletion and cannot in turn delete its replacement.
#[implement(Service)]
async fn evict_webpush_candidate(
	&self,
	sender: &UserId,
	user: &UserId,
	pusher: &Pusher,
	token: Option<&str>,
) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();
	let keys = [sender, user].map(|owner| pusher_key(owner, pushkey));
	let _guards: EvictionGuards = self.email_locks.lock_all(keys).await;

	if self
		.current_registration(sender, pusher, token)
		.await?
	{
		self.evict_locked(user, pusher).await?;
	}

	Ok(())
}

/// Deletes another user's pusher of the pushkey if it is of the registration's
/// app and kind.
///
/// The row is read under the pusher's email lock, as `delete_pusher` deletes,
/// so a registration stored meanwhile is judged as it now stands.
#[implement(Service)]
async fn evict_candidate(&self, user: &UserId, pusher: &Pusher) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();
	let _lock = self.email_lock(user, pushkey).await;

	self.evict_locked(user, pusher).await
}

/// Deletes a candidate's pusher if it matches, under the locks its callers
/// hold.
///
/// A row that does not decode is kept: nothing is delivered through it, and
/// failing here would block the registrant for another user's damaged row.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn evict_locked(&self, user: &UserId, pusher: &Pusher) -> Result {
	let pushkey = pusher.ids.pushkey.as_str();

	self.db
		.senderkey_pusher
		.qry(&(user, pushkey))
		.await
		.present()?
		.and_then(|row| {
			decode_pusher(&row)
				.inspect_err(|e| warn!(%user, %pushkey, %e, "Keeping an unreadable pusher"))
				.ok()
		})
		.is_some_and(|other| same_app_and_kind(&other, pusher))
		.then_async(|| self.remove_pusher(user, pushkey))
		.await;

	Ok(())
}

fn same_app_and_kind(other: &Pusher, pusher: &Pusher) -> bool {
	other.ids.app_id == pusher.ids.app_id && same_kind(&other.kind, &pusher.kind)
}

/// Whether two pushers are of one kind.
///
/// The spec's kinds compare by variant, and Web Push's stable and unstable
/// names are one kind (MSC4174). Custom kinds share a variant and compare by
/// their serialized names.
fn same_kind(other: &PusherKind, kind: &PusherKind) -> bool {
	match (other, kind) {
		| (PusherKind::Http(_), PusherKind::Http(_))
		| (PusherKind::Email(_), PusherKind::Email(_))
		| (
			PusherKind::WebPush(_) | PusherKind::UnstableWebPush(_),
			PusherKind::WebPush(_) | PusherKind::UnstableWebPush(_),
		) => true,
		| (PusherKind::Http(_) | PusherKind::Email(_), _)
		| (_, PusherKind::Http(_) | PusherKind::Email(_)) => false,
		| _ => kind_name(other) == kind_name(kind),
	}
}

fn kind_name(kind: &PusherKind) -> Option<JsonValue> {
	to_value(kind)
		.ok()?
		.get_mut("kind")
		.map(JsonValue::take)
}

#[implement(Service)]
fn check_http_pusher_url(&self, url: &Url) -> Result {
	if ["http", "https"]
		.iter()
		.all(|&scheme| !scheme.eq_ignore_ascii_case(url.scheme()))
	{
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is not a valid HTTP/HTTPS URL")
		)));
	}

	if self.services.client.proxy.resolver_alias(url) {
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is a forbidden proxy endpoint")
		)));
	}

	if !self.services.client.valid_cidr_range_url(url) {
		return Err!(Request(InvalidParam(
			warn!(%url, "HTTP pusher URL is a forbidden remote address")
		)));
	}

	Ok(())
}

/// Refuses an email pusher this server cannot or may not deliver.
///
/// Mail needs SMTP configured and the address verified on the sender's own
/// account. Without the binding check any user could direct notification mail
/// at any address.
#[implement(Service)]
async fn check_email_pusher(&self, sender: &UserId, address: &str) -> Result {
	if !self.services.sendmail.is_enabled() {
		return Err!(Request(InvalidParam(
			"Email notifications are not available on this server."
		)));
	}

	self.services.sendmail.check_address(address)?;
	self.services
		.threepid
		.address_bound_to(sender, address)
		.await?
		.into_option()
		.ok_or_else(|| {
			err!(Request(ThreepidNotFound("Email address is not bound to your account.")))
		})
}

/// Deletes one of the user's pushers, with its email cursor and throttles.
///
/// The email lock keeps the worker from writing them back.
#[implement(Service)]
pub async fn delete_pusher(&self, sender: &UserId, pushkey: &str) {
	let _lock = self.email_lock(sender, pushkey).await;

	self.remove_pusher(sender, pushkey).await;
}

/// Deletes one of the user's Web Push pushers while it still sends to the
/// given subscription.
///
/// A push service's answer concerns the subscription the push went to, so a
/// pusher registered again since with another URL or secret is kept.
///
/// # Errors
///
/// The pusher cannot be read; nothing is deleted then.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn delete_pusher_if_bound(
	&self,
	sender: &UserId,
	pushkey: &str,
	binding: &WebPushPusherData,
) -> Result {
	let _lock = self.email_lock(sender, pushkey).await;

	let bound = self
		.get_pusher(sender, pushkey)
		.await
		.present()?
		.is_some_and(|pusher| {
			pusher
				.kind
				.web_push()
				.is_some_and(|stored| same_binding(stored, binding))
		});

	bound
		.then_async(|| self.remove_pusher(sender, pushkey))
		.await;

	Ok(())
}

/// Deletes every pusher of the user, each as `delete_pusher` does.
///
/// It catches the pushers no device removal finds, such as one whose device
/// mapping another user's registration overwrote.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn delete_pushers(&self, sender: &UserId) {
	self.get_pushkeys(sender)
		.map(ToOwned::to_owned)
		.for_each_concurrent(automatic_width(), async |pushkey| {
			self.delete_pusher(sender, &pushkey).await;
		})
		.await;
}

/// Deletes a pusher and everything kept for it.
///
/// Callers hold the pusher's email lock. The pushkey's legacy device mapping
/// stays, since other users' pushers may still fall back to it.
#[implement(Service)]
async fn remove_pusher(&self, sender: &UserId, pushkey: &str) {
	self.erase_pusher(sender, pushkey);
	self.clear_suppressed_pushkey(sender, pushkey);
	self.forget_sent_badge(sender, pushkey);

	// Last: a cancelled removal leaves only email rows, cleared at boot or by a new email pusher.
	self.forget_email_state(sender, pushkey).await;

	self.services
		.sending
		.cleanup_events(None, Some(sender), Some(pushkey))
		.await
		.ok();
}

/// Deletes a pusher's row with its pushkey's index row.
///
/// One batch carries both, so no index row outlives its pusher.
#[implement(Service)]
fn erase_pusher(&self, sender: &UserId, pushkey: &str) {
	let mut txn = self.db.db.txn();

	txn.del(&self.db.senderkey_pusher, (sender, pushkey));
	txn.del(&self.db.pushkeysender_pusher, (pushkey, sender));
	txn.execute();
}

/// The pushkeys of the user's pushers that the device registered.
///
/// A row recording another device is skipped without reading the legacy
/// mapping; a row recording none falls back to its pushkey's legacy mapping. A
/// row or mapping that cannot be read counts as another device's.
#[implement(Service)]
pub fn get_device_pushkeys<'a>(
	&'a self,
	sender: &'a UserId,
	device_id: &'a DeviceId,
) -> impl Stream<Item = String> + Send + 'a {
	let prefix = (sender, Interfix);

	self.db
		.senderkey_pusher
		.stream_prefix(&prefix)
		.ignore_err()
		.ready_filter_map(move |((_, pushkey), row): ((Ignore, &str), Registrant)| {
			row.device_id
				.as_deref()
				.is_none_or(|recorded| recorded == device_id)
				.then(|| (pushkey.to_owned(), row.device_id))
		})
		.broad_filter_map(async |(pushkey, recorded)| {
			self.registered_device(&pushkey, recorded)
				.await
				.is_ok_and(|registrant| *registrant == *device_id)
				.then_some(pushkey)
		})
}

/// The device that registered one of the user's pushers.
///
/// A pusher row stored before rows carried their device, or no row at all,
/// falls back to the pushkey's legacy mapping. A row that cannot be read is an
/// error, since the mapping may name another user's device.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn get_pusher_device(&self, sender: &UserId, pushkey: &str) -> Result<OwnedDeviceId> {
	let key = (sender, pushkey);
	let recorded = self
		.db
		.senderkey_pusher
		.qry(&key)
		.await
		.deserialized()
		.optional()?
		.and_then(|row: Registrant| row.device_id);

	self.registered_device(pushkey, recorded).await
}

/// The device a pusher row records, else the pushkey's legacy mapping.
///
/// Rows stored before pushers carried their device, or imported, record none.
/// Their mapping in `pushkey_deviceid` is kept as a fallback that nothing
/// writes or deletes any more, since a pushkey shared by several users has one
/// mapping for them all.
#[implement(Service)]
async fn registered_device(
	&self,
	pushkey: &str,
	recorded: Option<OwnedDeviceId>,
) -> Result<OwnedDeviceId> {
	match recorded {
		| Some(device_id) => Ok(device_id),
		| None => self
			.db
			.pushkey_deviceid
			.get(pushkey)
			.await
			.deserialized(),
	}
}

/// Reads one of the user's pushers, with a Web Push pusher's activation.
///
/// Its `activated` is the acknowledgement the server recorded, never an
/// `activated` the row stores.
#[implement(Service)]
pub async fn get_pusher(&self, sender: &UserId, pushkey: &str) -> Result<Pusher> {
	let senderkey = (sender, pushkey);
	self.db
		.senderkey_pusher
		.qry(&senderkey)
		.await
		.and_then(|row| decode_pusher(&row))
}

/// Lists the user's pushers, with each Web Push pusher's activation.
///
/// A row that does not decode is left out of the listing.
#[implement(Service)]
pub async fn get_pushers(&self, sender: &UserId) -> Vec<Pusher> {
	let prefix = (sender, Interfix);
	self.db
		.senderkey_pusher
		.stream_prefix(&prefix)
		.ignore_err()
		.ready_filter_map(|(_, row): (Ignore, &[u8])| decode_pusher(row).ok())
		.collect()
		.await
}

#[implement(Service)]
pub fn get_pushkeys<'a>(&'a self, sender: &'a UserId) -> impl Stream<Item = &str> + Send + 'a {
	let prefix = (sender, Interfix);
	self.db
		.senderkey_pusher
		.keys_prefix(&prefix)
		.ignore_err()
		.map(|(_, pushkey): (Ignore, &str)| pushkey)
}

/// The push ruleset a user's notifications are evaluated against.
///
/// A user without stored rules gets the server default ruleset.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn ruleset(&self, user_id: &UserId) -> Ruleset {
	self.services
		.account_data
		.get_global(user_id, GlobalAccountDataEventType::PushRules)
		.await
		.log_err(Level::TRACE)
		.map_or_else(|_| Ruleset::server_default(user_id), |ev: PushRulesEvent| ev.content.global)
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub fn get_notifications<'a>(
	&'a self,
	sender: &'a UserId,
	from: Option<u64>,
) -> impl Stream<Item = (u64, Notified)> + Send + 'a {
	let from = from
		.map(|from| from.saturating_sub(1))
		.unwrap_or(u64::MAX);

	self.db
		.useridcount_notification
		.rev_stream_from(&(sender, from))
		.ignore_err()
		.map(|item: ((&UserId, u64), _)| (item.0, item.1))
		.ready_take_while(move |((user_id, _count), _)| sender == *user_id)
		.map(|((_, count), notified)| (count, notified))
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn get_actions<'a>(
	&self,
	Evaluate {
		user,
		ruleset,
		power_levels,
		pdu,
		room_id,
		related_events,
		room_joined_count,
	}: Evaluate<'a, '_>,
) -> &'a [Action] {
	let user_display_name = self
		.services
		.profile
		.displayname(user)
		.unwrap_or_else(|_| user.localpart().to_owned())
		.await;

	let power_levels = power_levels.map(|power_levels| PushConditionPowerLevelsCtx {
		users: power_levels.users.clone(),
		users_default: power_levels.users_default,
		notifications: power_levels.notifications.clone(),
		rules: power_levels.rules.clone(),
	});

	let ctx = PushConditionRoomCtx::new(
		room_id.to_owned(),
		room_joined_count,
		user.to_owned(),
		user_display_name,
	);

	let ctx = match related_events {
		| Some(related_events) => ctx.with_related_events(related_events.clone()),
		| None => ctx,
	};

	let ctx = match power_levels {
		| Some(pl) => ctx.with_power_levels(pl),
		| None => ctx,
	};

	ruleset.get_actions(pdu, &ctx).await
}

/// Reads a room's joined member count, as push rule conditions compare it.
///
/// An unreadable count reads as zero, and one too large for the conditions as
/// one.
#[implement(Service)]
pub(crate) async fn joined_count(&self, room_id: &RoomId) -> UInt {
	self.services
		.state_cache
		.room_joined_count(room_id)
		.map_ok(TryInto::try_into)
		.map_ok(|res| res.unwrap_or_else(|_| uint!(1)))
		.unwrap_or_default()
		.await
}

/// Resolve the events an event relates to, for the MSC3664 push condition.
///
/// `None` while `push.msc3664_related_event_match` is disabled, which leaves every
/// MSC3664 condition unable to match. The relations do not vary by recipient,
/// so the append path resolves them once for the whole room; the push-notice
/// path resolves them per notice, since it holds one event at a time.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn related_events<E: Event>(&self, event: &E) -> Option<Arc<RelatedEvents>> {
	let config = &self.services.server.config;

	config
		.push
		.msc3664_related_event_match
		.then_async(async || {
			let Ok(ExtractRelatesTo { relates_to }) = event.get_content() else {
				return Some(NO_RELATED_EVENTS.clone());
			};

			let reply = relates_to
				.in_reply_to
				.map(|reply| (IN_REPLY_TO.to_owned(), reply.event_id));

			let related = relates_to
				.rel_type
				.zip(relates_to.event_id)
				.into_iter()
				.chain(reply)
				.stream()
				.wide_filter_map(async |(rel_type, event_id)| {
					let related = self.related_event(event, &event_id).await?;

					Some((rel_type, related))
				})
				.collect()
				.await;

			Some(Arc::new(related))
		})
		.await
		.flatten()
}

/// The event `event` relates to, flattened as push conditions see it.
///
/// `None` when it cannot be loaded or sits in another room: a relation crossing
/// rooms is not one the sender could have made, and following it would expose
/// an event the recipient may not be in a room for.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn related_event<E: Event>(&self, event: &E, event_id: &EventId) -> Option<FlattenedJson> {
	self.services
		.timeline
		.get_pdu(event_id)
		.map_ok_or(None, |related| {
			related
				.room_id()
				.eq(event.room_id())
				.then(|| FlattenedJson::from_raw(&related.to_push_format()))
		})
		.await
}
