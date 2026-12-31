use std::{collections::BTreeMap, net::IpAddr, time::Duration};

use futures::FutureExt;
use ruma::{
	DeviceId, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId, ServerName,
	TransactionId, UInt, UserId,
	api::{
		Direction,
		client::{filter::FilterDefinition, uiaa::AuthType},
	},
	events::room::server_acl::RoomServerAclEventContent,
	thirdparty::Medium,
};
use serde_json::{Value as JsonValue, from_str, value::RawValue as RawJsonValue};
use tokio::time::Instant;
use tuwunel_core::{
	Err, Error, Result, err,
	utils::{string::str_from_bytes, time::millis},
	warn,
};
use tuwunel_matrix::{Event, PduCount, Requester, event::Sticky, pdu::SENDER_DEVICE};
use tuwunel_service::{
	Services,
	appservice::RegistrationInfo,
	presence::Ping,
	rooms::{pdu_metadata::Section, timeline::PdusIterItem},
};

use crate::{Ruma, message::is_ignored_pdu, router::uiaa_stages};

/// Why a caller cannot register an account by name.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Closed {
	/// Registration is disabled.
	Registration,

	/// Registration is enabled, but not with a password.
	Password,
}

impl From<Closed> for Error {
	fn from(closed: Closed) -> Self {
		match closed {
			| Closed::Registration => err!(Request(Forbidden("Registration has been disabled."))),
			| Closed::Password =>
				err!(Request(Forbidden("Password registration has been disabled."))),
		}
	}
}

/// Whether `POST /login/get_token` can answer this user with a token.
///
/// Both settings must allow it, and the user must be able to authenticate
/// again. The settings are checked first, so a server without them reads
/// nothing from the database.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn may_get_login_token(
	services: &Services,
	sender_user: &UserId,
	can_reauthenticate: impl Future<Output = bool> + Send,
) -> bool {
	let login = &services.config.authentication.login;

	login.via_existing_session
		&& login.via_token
		&& services.users.is_active_local(sender_user).await
		&& can_reauthenticate.await
}

/// Whether the user has a way to complete a request that asks them to
/// authenticate again.
///
/// Without a device, as an appservice may act, only a JWT serves, since the
/// other stages keep a session for the device.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn can_reauthenticate(
	services: &Services,
	sender_user: &UserId,
	sender_device: Option<&DeviceId>,
) -> bool {
	uiaa_stages(services, Some(sender_user), sender_device)
		.map(|(mut stages, _)| {
			stages.any(|stage| sender_device.is_some() || stage == AuthType::Jwt)
		})
		.await
}

pub(crate) fn normalize_profile_fields(mut filter: FilterDefinition) -> FilterDefinition {
	filter.profile_fields.ids.sort_unstable();
	filter.profile_fields.ids.dedup();
	filter
}

/// Refuses an invite by a non-admin while the server blocks them.
///
/// There is no room ID yet when the invite comes with the room's creation.
pub(crate) async fn invite_check(
	services: &Services,
	sender_user: &UserId,
	room_id: Option<&RoomId>,
) -> Result {
	if services.config.rooms.invites.block_non_admin
		&& !services.admin.user_is_admin(sender_user).await
	{
		warn!(%sender_user, ?room_id, "User is not an admin and attempted to send an invite");
		return Err!(Request(Forbidden("Invites are not allowed on this server.")));
	}

	Ok(())
}

pub(crate) async fn is_self_redaction(
	services: &Services,
	user_id: &UserId,
	event_id: &EventId,
) -> bool {
	services
		.timeline
		.get_pdu(event_id)
		.await
		.is_ok_and(|target| target.sender() == user_id)
}

/// Refuses an event requested by its ID when it is kept from `user_id`.
///
/// MSC4406's error names the sender only when the requester ignores them. An
/// event kept back for another reason (its sender's server, its type) reads as
/// absent.
pub(crate) async fn check_ignored_pdu<Pdu>(
	services: &Services,
	event: &Pdu,
	user_id: &UserId,
) -> Result
where
	Pdu: Event,
{
	if !is_ignored_pdu(services, event, user_id).await {
		return Ok(());
	}

	let sender = event.sender();

	if !services
		.users
		.user_is_ignored(sender, user_id)
		.await
	{
		return Err!(Request(NotFound("Event not found.")));
	}

	Err(Error::sender_ignored(sender))
}

/// Whether events from `sender` are kept from `user_id`, because the sender's
/// server is forbidden or the user ignores the sender.
///
/// The event types a sender's exclusion spares are the caller's to exempt.
#[inline]
pub(crate) async fn is_ignored_sender(
	services: &Services,
	sender: &UserId,
	user_id: &UserId,
) -> bool {
	let ignored_server = services
		.config
		.is_forbidden_remote_server_name(sender.server_name());

	ignored_server
		|| services
			.users
			.user_is_ignored(sender, user_id)
			.await
}

/// The unsigned fields carrying a client's transaction ID on the event it sent.
///
/// The sending device is recorded beside it, `null` for a send made without a
/// device, so every client read serves the ID to that device alone.
pub(crate) fn txnid_unsigned(
	txn_id: &TransactionId,
	device_id: Option<&DeviceId>,
) -> BTreeMap<String, JsonValue> {
	BTreeMap::from([
		("transaction_id".to_owned(), txn_id.as_str().into()),
		(SENDER_DEVICE.to_owned(), device_id.map(DeviceId::as_str).into()),
	])
}

/// Returns the MSC4354 sticky object with the requested duration.
///
/// Zero is refused. The signed event keeps the full duration; the hour an event
/// may stay sticky bounds its expiry alone.
pub(crate) fn requested_sticky(duration: Option<UInt>) -> Result<Option<Sticky>> {
	duration
		.map(|duration| match u64::from(duration) {
			| 0 => Err!(Request(InvalidParam("sticky_duration_ms must be a positive integer."))),
			| duration_ms => Ok(Sticky { duration_ms }),
		})
		.transpose()
}

/// Decodes the event ID a room transaction stored as its response.
///
/// Stored bytes that are not an event ID are corrupt data, reported as a
/// database error.
pub(crate) fn txnid_event_id(response: &[u8]) -> Result<OwnedEventId> {
	str_from_bytes(response)
		.ok()
		.and_then(|event_id| event_id.try_into().ok())
		.ok_or_else(|| err!(Database("Invalid event_id in txn_id data: {response:?}.")))
}

/// Refuses a request on the account data or tags of a user it may not act as.
///
/// An appservice may act as any user in its namespace, whichever user the
/// request is sent as.
pub(crate) fn assert_account_data_owner(
	sender_user: &UserId,
	user_id: &UserId,
	appservice_info: Option<&RegistrationInfo>,
	message: &str,
) -> Result {
	if !is_owner(Some(sender_user), user_id, appservice_info) {
		return Err!(Request(Forbidden("{message}")));
	}

	Ok(())
}

/// Whether a request may act on what belongs to a user.
///
/// Either the sender is that user, or the request carries the token of an
/// appservice whose own user or namespace covers it. A route without required
/// authentication gives an appservice's request no sender, so the second holds
/// without the first.
pub(crate) fn is_owner(
	sender_user: Option<&UserId>,
	user_id: &UserId,
	appservice_info: Option<&RegistrationInfo>,
) -> bool {
	sender_user == Some(user_id)
		|| appservice_info.is_some_and(|registration| registration.is_user_match(user_id))
}

/// Whether a request comes from an appservice that manages its own devices
/// (MSC4190).
///
/// Such an appservice acts on devices and cross-signing keys without
/// user-interactive authentication, and never signs in through `/register`.
pub(crate) fn manages_own_devices(appservice_info: Option<&RegistrationInfo>) -> bool {
	appservice_info.is_some_and(|appservice| appservice.registration.device_management)
}

/// Whether the sender of a request is a guest.
///
/// A request on an appservice's own token is never a guest's, whichever user
/// it acts as.
pub(crate) async fn sender_is_guest<T, const ADMIN: bool, const BOXED: bool>(
	services: &Services,
	body: &Ruma<T, ADMIN, BOXED>,
) -> bool
where
	T: Sync,
{
	body.appservice_info.is_none() && services.users.is_guest(body.sender_user()).await
}

/// Counts a request toward the user's presence.
///
/// The presence service decides whether it counts, so an appservice's request
/// on the user's behalf does not.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn ping_presence<T, const ADMIN: bool, const BOXED: bool>(
	services: &Services,
	body: &Ruma<T, ADMIN, BOXED>,
	user_id: &UserId,
	client: IpAddr,
) -> Result
where
	T: Sync,
{
	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		appservice: body.appservice_info.as_ref(),
		..Default::default()
	};

	services
		.presence
		.maybe_ping_presence(user_id, ping)
		.await
}

/// When the long poll of a sync-like request gives up.
///
/// A request without a timeout takes the configured default, and every
/// timeout is held between the configured minimum and maximum.
pub(crate) fn sync_deadline(services: &Services, timeout: Option<Duration>) -> Instant {
	let config = &services.config;
	let timeout = timeout
		.and_then(millis)
		.unwrap_or(config.client.sync.timeout_default)
		.max(config.client.sync.timeout_min)
		.min(config.client.sync.timeout_max);

	poll_deadline(timeout)
}

/// When a long poll of `timeout` milliseconds starting now gives up.
///
/// The configured maximum keeps every timeout small enough to add to now.
pub(crate) fn poll_deadline(timeout: u64) -> Instant {
	Instant::now()
		.checked_add(Duration::from_millis(timeout))
		.expect("configuration must limit maximum timeout")
}

/// The page on which a user approves the reset of their cross-signing keys.
///
/// Fails if the server does not provide OAuth, since it then has no such page.
pub(crate) fn cross_signing_reset_url(services: &Services) -> Result<String> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');

	Ok(format!("{base}/_tuwunel/oidc/account?action=org.matrix.cross_signing_reset"))
}

/// Refuses a caller to whom registration is closed.
///
/// `POST /register` applies this check to named accounts. The availability,
/// registration email and token validity routes apply it before they examine
/// the name, address or token, so their refusal says nothing about one. A
/// caller holding an appservice token is exempt.
pub(crate) fn check_registration_open(
	services: &Services,
	appservice_info: Option<&RegistrationInfo>,
) -> Result<(), Closed> {
	match appservice_info {
		| None if !services.config.registration.enable => Err(Closed::Registration),
		| None if !services.config.allows_password_registration() => Err(Closed::Password),
		| _ => Ok(()),
	}
}

/// Bind a new account's canonical email address unless another account holds
/// it.
///
/// An address held elsewhere is skipped with a warning rather than failing the
/// registration that brought it. Without a time of validation, the address
/// counts as validated when it is added.
pub(crate) async fn bind_new_account_email(
	services: &Services,
	user_id: &UserId,
	email_canon: &str,
	validated_at: Option<MilliSecondsSinceUnixEpoch>,
) -> Result {
	let now = MilliSecondsSinceUnixEpoch::now();
	let bound = services
		.threepid
		.bind_unclaimed(user_id, email_canon, Medium::Email, validated_at.unwrap_or(now), now)
		.await?;

	if !bound {
		warn!(%user_id, "Skipping registration email binding: address bound to another user");
	}

	Ok(())
}

/// Rejects a canonical email address whose domain is forbidden for new bindings.
///
/// Callers canonicalize the address before applying this add-time policy;
/// password reset and existing bindings do not use it.
pub(crate) fn check_email_domain(services: &Services, email_canon: &str) -> Result {
	services.sendmail.check_address(email_canon)?;

	let (_, domain) = email_canon
		.rsplit_once('@')
		.ok_or_else(|| err!(Request(InvalidParam("Email address must contain a domain"))))?;

	if services
		.config
		.smtp
		.forbidden_email_domains
		.is_match(domain)
	{
		return Err!(Request(ThreepidDenied("Email domain is not allowed")));
	}

	Ok(())
}

/// Returns the `start` and `end` tokens of an event's context.
///
/// MSC4492: `start` names the position before the last event of `before`
/// (served newest first) and `end` the position after the last of `after`. An
/// empty `before` puts `start` just before the base, and an empty `after` puts
/// `end` just after it, so a backward page from that `end` yields the base.
pub(crate) fn context_tokens(
	base: PduCount,
	before: &[PdusIterItem],
	after: &[PdusIterItem],
) -> (String, String) {
	let edge = |events: &[PdusIterItem]| events.last().map_or(base, |(count, _)| *count);
	let start = edge(before).token_past(Direction::Backward);
	let end = edge(after).token_past(Direction::Forward);

	(start.to_string(), end.to_string())
}

/// Folds an event's bundled aggregations for its requester, keeping its count.
///
/// The count is the event's timeline position, which the caller's page tokens
/// are read from.
pub(crate) fn bundled<'a>(
	services: &'a Services,
	requester: Requester<'a>,
	item: PdusIterItem,
) -> impl Future<Output = PdusIterItem> + Send + 'a {
	bundled_in(services, requester, Section::Limited, item)
}

/// [`bundled`] for an event in one section of a sync, keeping its count.
///
/// Edits and references are folded in for a limited section alone, and thread
/// summaries for any.
pub(crate) fn bundled_in<'a>(
	services: &'a Services,
	requester: Requester<'a>,
	section: Section,
	(count, pdu): PdusIterItem,
) -> impl Future<Output = PdusIterItem> + Send + 'a {
	services
		.pdu_metadata
		.bundle_section(requester, pdu, section)
		.map(move |pdu| (count, pdu))
}

/// Refuses a server ACL that would shut this server out of the room.
///
/// The other servers would then refuse our events, the one undoing the ACL
/// included. An ACL that cannot be read is refused too.
pub(crate) fn validate_server_acl(server_name: &ServerName, content: &RawJsonValue) -> Result {
	let acl: RoomServerAclEventContent = from_str(content.get()).map_err(|error| {
		err!(Request(BadJson(debug_warn!(%error, "Room server ACL event is invalid."))))
	})?;

	if acl.allow_is_empty() {
		return Err!(Request(BadJson(debug_warn!(
			"Sending an ACL event with an empty allow key will permanently brick the room as \
			 this equates to no servers being allowed to participate in this room."
		))));
	}

	if acl.deny_contains("*") && acl.allow_contains("*") {
		return Err!(Request(BadJson(debug_warn!(
			"Sending an ACL event with a deny and allow key value of \"*\" will permanently \
			 brick the room as this equates to no servers being allowed to participate in this \
			 room."
		))));
	}

	if !acl.is_allowed(server_name) {
		return Err!(Request(BadJson(debug_warn!(
			%server_name,
			"Sending an ACL event that denies your own server will result in you being unable to \
			 participate in this room."
		))));
	}

	Ok(())
}

#[cfg(test)]
mod tests {
	use http::StatusCode;
	use ruma::{ServerName, UInt, api::error::ErrorKind, serde::Raw, server_name, uint};
	use serde_json::{Value as JsonValue, json};

	use super::{requested_sticky, validate_server_acl};

	#[test]
	fn requested_duration_is_kept() {
		assert_eq!(requested(uint!(60_000)), Some(60_000));
		assert_eq!(requested(uint!(7_200_000)), Some(7_200_000));
	}

	fn requested(duration: UInt) -> Option<u64> {
		requested_sticky(Some(duration))
			.expect("a positive duration is accepted")
			.map(|sticky| sticky.duration_ms)
	}

	#[test]
	fn absent_duration_is_not_sticky() {
		assert!(matches!(requested_sticky(None), Ok(None)));
	}

	#[test]
	fn zero_duration_is_refused() {
		let error = requested_sticky(Some(uint!(0))).expect_err("a zero duration is refused");

		assert_eq!(error.kind(), ErrorKind::InvalidParam);
		assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
	}

	/// An ACL is refused if it cannot be read or shuts this server out.
	///
	/// Each ACL is judged with and without a port in our name, which matching
	/// ignores. An entry that names a port matches no server.
	#[test]
	fn an_acl_that_denies_this_server_is_refused() {
		let refused = [
			json!({ "allow": ["*"], "deny": ["us.example"] }),
			json!({ "allow": ["*"], "deny": ["*.example"] }),
			json!({ "allow": ["*"], "deny": ["US.example"] }),
			json!({ "allow": ["us.example"], "deny": ["*"] }),
			json!({ "allow": ["us.example:8448"] }),
			json!({ "allow": ["them.example"] }),
			json!({ "allow": ["*"], "deny": ["*"] }),
			json!({ "allow": [] }),
			json!({ "allow": 5 }),
			json!({}),
		];

		let allowed = [
			json!({ "allow": ["*"], "deny": ["evil.example"] }),
			json!({ "allow": ["us.example"] }),
			json!({ "allow": ["*.example"] }),
			json!({ "allow": ["US.example"] }),
		];

		for ours in [server_name!("us.example"), server_name!("us.example:8448")] {
			for acl in &refused {
				assert!(!accepted(ours, acl), "{ours} is shut out by {acl}");
			}

			for acl in &allowed {
				assert!(accepted(ours, acl), "{ours} is let in by {acl}");
			}
		}

		let literal = server_name!("192.0.2.1:8448");
		let without_literals = json!({ "allow": ["*"], "allow_ip_literals": false });

		assert!(!accepted(literal, &without_literals), "our name is an IP literal");
		assert!(accepted(literal, &json!({ "allow": ["*"] })), "IP literals are allowed");
	}

	fn accepted(server_name: &ServerName, acl: &JsonValue) -> bool {
		let acl = Raw::<JsonValue>::new(acl).expect("serializable ACL");

		validate_server_acl(server_name, acl.json()).is_ok()
	}
}
