mod browser_session;
mod create;
mod dehydrated_device;
pub mod device;
mod invite_filter;
mod keys;
mod ldap;
mod password;
mod reactivate;
mod register;
mod server_user;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, future::ready, sync::Arc};

use futures::{Stream, StreamExt, TryFutureExt};
use ruma::{
	MilliSecondsSinceUnixEpoch, OwnedDeviceId, OwnedUserId, UserId,
	api::client::filter::FilterDefinition,
	events::{
		GlobalAccountDataEventType,
		ignored_user_list::{IgnoredUserListEvent, IgnoredUserListEventContent},
	},
};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, value::RawValue as RawJsonValue};
use tokio::sync::Semaphore;
use tuwunel_core::{
	Err, Error, Result, at, debug_warn, err, implement,
	smallstr::SmallString,
	trace,
	utils::{
		self, BoolExt, MutexMap, ReadyExt, available_parallelism,
		hash::password as hash_password,
		result::NotFound,
		stream::{TryIgnore, TryReadyExt},
	},
	warn,
};
use tuwunel_database::{Deserialized, Json, Map, deserialize_from_slice};
use tuwunel_matrix::pdu::PduCount;

pub type LoginProviderId = SmallString<[u8; 32]>;
type LoginTokenId = SmallString<[u8; 48]>;

/// An ignore list event read for its keys, whatever the values beside them.
#[derive(Default, Deserialize)]
struct IgnoredKeysEvent<'a> {
	#[serde(borrow)]
	content: IgnoredKeys<'a>,
}

#[derive(Default, Deserialize)]
struct IgnoredKeys<'a> {
	#[serde(borrow)]
	ignored_users: BTreeMap<String, &'a RawJsonValue>,
}

/// A stored login token: its expiry, owner, provider and purpose.
type LoginTokenRow<'a> = (u64, OwnedUserId, Option<LoginProviderId>, Option<&'a str>);

pub use self::{
	browser_session::BrowserSession,
	dehydrated_device::DehydratedDevice,
	device::NewDevice,
	invite_filter::InviteFilter,
	keys::{
		DeviceListChange, DeviceListRecord, add_signatures, is_same_upload, parse_master_key,
		visible_signatures,
	},
	password::lowercase_localpart,
	register::Register,
	server_user::SERVER_USER_KEY,
};

pub const PASSWORD_SENTINEL: &str = "*";
pub const PASSWORD_DISABLED: &str = "";

/// Forensic record for a moderation action (MSC3823 suspend, MSC3939 lock).
/// Presence of the row is the load-bearing fact; this body is written but
/// never read on the hot path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Moderation {
	pub when: MilliSecondsSinceUnixEpoch,
	pub by: OwnedUserId,
}

/// An authenticated login-token owner and the provider that authenticated it.
///
/// Native and password authentication carry no provider. SSO tokens preserve
/// the provider verified by the server-side SSO session.
pub struct LoginToken {
	/// The local user authenticated by the token.
	pub user_id: OwnedUserId,
	/// The SSO provider that authenticated the user, if any.
	pub idp_id: Option<LoginProviderId>,
}

/// The page a login token is issued for, and the only one that accepts it.
///
/// A token handed to a client signs in at `/login` and nowhere else, and each
/// of the server's own pages accepts only the tokens issued for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginTokenPurpose {
	/// Signing in with `m.login.token`.
	Login,

	/// Completing an authorization request.
	Complete,

	/// Carrying out an action of the account page.
	Account,

	/// Approving a device grant.
	Device,

	/// Continuing from the single sign-on confirmation page.
	///
	/// Such a token is a ticket: it signs in nowhere, and is exchanged there for
	/// one that does.
	Confirm,
}

/// The least time in milliseconds a person has to read the confirmation page.
const CONFIRM_TTL_MIN: u64 = 10 * 60 * 1000;

pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Data,
	device_list_mutex: MutexMap<OwnedUserId, ()>,
	login_token_mutex: MutexMap<LoginTokenId, ()>,
	replacing_keys: MutexMap<OwnedUserId, ()>,
	changing_password: MutexMap<OwnedUserId, ()>,

	/// Bounds the checks of imported password hashes running at once.
	checking_imported_password: Arc<Semaphore>,

	/// Serializes the uploads and claims of one device's one-time and
	/// fallback keys.
	///
	/// Entries live only while held or awaited: by an upload or a claim.
	updating_one_time_keys: MutexMap<(OwnedUserId, OwnedDeviceId), ()>,

	/// Serializes the writers of one device and of each of a user's key rows.
	///
	/// Entries live only while held or awaited: by a device's creation, token
	/// issuance, metadata update (each presence ping's last-seen) or removal,
	/// a device key upload, a signature merge, or a cross-signing key write (one
	/// per key row).
	updating_device: MutexMap<(OwnedUserId, OwnedDeviceId), ()>,
}

struct Data {
	keychangeid_devicechange: Arc<Map>,
	keychangeid_userid: Arc<Map>,
	keyid_key: Arc<Map>,
	onetimekeyid4225_otk: Option<Arc<Map>>,
	openidtoken_expiresatuserid: Arc<Map>,
	logintoken_expiresatuserid: Arc<Map>,
	todeviceid_events: Arc<Map>,
	spentrefresh_userdeviceid: Arc<Map>,
	token_userdeviceid: Arc<Map>,
	userdeviceid_metadata: Arc<Map>,
	userdeviceid_token: Arc<Map>,
	userdeviceidtoken_index: Arc<Map>,
	userdeviceid_refresh: Arc<Map>,
	userdeviceid_spentrefresh: Arc<Map>,
	userdeviceidalgorithm_fallback: Arc<Map>,
	oidcdevice_userdeviceid: Arc<Map>,
	oidccskeybypass_userid: Arc<Map>,
	userfilterid_filter: Arc<Map>,
	userid_dehydrateddevice: Arc<Map>,
	userid_devicelistversion: Arc<Map>,
	userid_erased: Arc<Map>,
	userid_lastonetimekeyupdate: Arc<Map>,
	userid_locked: Arc<Map>,
	userid_masterkeyid: Arc<Map>,
	userid_password: Arc<Map>,
	userid_origin: Arc<Map>,
	userid_selfsigningkeyid: Arc<Map>,
	userid_suspended: Arc<Map>,
	userid_usersigningkeyid: Arc<Map>,
	useridbrowsersession_createdat: Arc<Map>,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			device_list_mutex: MutexMap::new(),
			login_token_mutex: MutexMap::new(),
			replacing_keys: MutexMap::new(),
			changing_password: MutexMap::new(),
			checking_imported_password: Semaphore::new(available_parallelism()).into(),
			updating_one_time_keys: MutexMap::new(),
			updating_device: MutexMap::new(),
			db: Data {
				keychangeid_devicechange: args.db["keychangeid_devicechange"].clone(),
				keychangeid_userid: args.db["keychangeid_userid"].clone(),
				keyid_key: args.db["keyid_key"].clone(),
				onetimekeyid4225_otk: args.db.get("onetimekeyid4225_otk").ok().cloned(),
				openidtoken_expiresatuserid: args.db["openidtoken_expiresatuserid"].clone(),
				logintoken_expiresatuserid: args.db["logintoken_expiresatuserid"].clone(),
				oidcdevice_userdeviceid: args.db["oidcdevice_userdeviceid"].clone(),
				oidccskeybypass_userid: args.db["oidccskeybypass_userid"].clone(),
				todeviceid_events: args.db["todeviceid_events"].clone(),
				spentrefresh_userdeviceid: args.db["spentrefresh_userdeviceid"].clone(),
				token_userdeviceid: args.db["token_userdeviceid"].clone(),
				userdeviceid_metadata: args.db["userdeviceid_metadata"].clone(),
				userdeviceid_token: args.db["userdeviceid_token"].clone(),
				userdeviceidtoken_index: args.db["userdeviceidtoken_index"].clone(),
				userdeviceid_refresh: args.db["userdeviceid_refresh"].clone(),
				userdeviceid_spentrefresh: args.db["userdeviceid_spentrefresh"].clone(),
				userdeviceidalgorithm_fallback: args.db["userdeviceidalgorithm_fallback"].clone(),
				userfilterid_filter: args.db["userfilterid_filter"].clone(),
				userid_dehydrateddevice: args.db["userid_dehydrateddevice"].clone(),
				userid_devicelistversion: args.db["userid_devicelistversion"].clone(),
				userid_erased: args.db["userid_erased"].clone(),
				userid_lastonetimekeyupdate: args.db["userid_lastonetimekeyupdate"].clone(),
				userid_locked: args.db["userid_locked"].clone(),
				userid_masterkeyid: args.db["userid_masterkeyid"].clone(),
				userid_password: args.db["userid_password"].clone(),
				userid_origin: args.db["userid_origin"].clone(),
				userid_selfsigningkeyid: args.db["userid_selfsigningkeyid"].clone(),
				userid_suspended: args.db["userid_suspended"].clone(),
				userid_usersigningkeyid: args.db["userid_usersigningkeyid"].clone(),
				useridbrowsersession_createdat: args.db["useridbrowsersession_createdat"].clone(),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Returns true/false based on whether the recipient/receiving user has
	/// blocked the sender
	pub async fn user_is_ignored(&self, sender_user: &UserId, recipient_user: &UserId) -> bool {
		let ignored = self.ignored_users(recipient_user).await;

		is_ignored(ignored.as_ref(), sender_user)
	}

	/// The users a user ignores account-wide.
	///
	/// Callers testing one list against many users take this rather than
	/// [`Self::user_is_ignored`], which re-reads the list per test. A list that
	/// storage fails to read ignores nobody, since the alternative is to treat
	/// everyone as ignored; [`Self::try_ignored_users`] reports the failure.
	pub async fn ignored_users(&self, user_id: &UserId) -> Option<IgnoredUserListEventContent> {
		self.try_ignored_users(user_id)
			.inspect_err(
				|error| warn!(%user_id, %error, "Ignore list unreadable, ignoring nobody"),
			)
			.await
			.ok()
			.flatten()
	}

	/// The users a user ignores account-wide, or the error that kept the list
	/// from being read.
	///
	/// A list never set is `None`. Whatever a client stored is no error: the
	/// entries that name a user stay in force and the rest drop out.
	pub async fn try_ignored_users(
		&self,
		user_id: &UserId,
	) -> Result<Option<IgnoredUserListEventContent>> {
		let kind = GlobalAccountDataEventType::IgnoredUserList;
		let event = self
			.services
			.account_data
			.get_raw(None, user_id, &kind.to_cow_str())
			.await
			.present()?;

		let ignored = event.as_deref().map(decode_ignored_users);

		Ok(ignored)
	}

	/// Refuses a local user ID that once joined the admin room but has no account.
	///
	/// Refusals return `M_USER_IN_USE` and log the user ID without changing account
	/// or membership state. Existing accounts and the server user remain eligible.
	pub async fn check_creation(&self, user_id: &UserId) -> Result {
		if self.services.globals.user_is_local(user_id)
			&& user_id != self.services.globals.server_user
			&& let Some(admin_room) = self
				.services
				.alias
				.resolve_local_alias(&self.services.admin.admin_alias)
				.await
				.optional()?
			&& self
				.services
				.state_cache
				.once_joined(user_id, &admin_room)
				.await
			&& !self.exists(user_id).await
		{
			warn!(%user_id, "Refusing a name previously joined to the admin room");
			return Err!(Request(UserInUse("User ID is not available.")));
		}

		Ok(())
	}

	/// Deactivate account
	pub async fn deactivate_account(&self, user_id: &UserId) -> Result {
		// Held until the password is cleared; see `lock_admin_room`.
		let admin_lock = self.services.admin.lock_admin_room().await;

		// Nobody would be left to reactivate this account or any other. Every
		// deactivation path reaches here first, while the admins room refuses the
		// last admin's departure only after the account is already deactivated.
		if self
			.services
			.admin
			.user_is_last_admin(user_id)
			.await
		{
			return Err!(Request(Forbidden(
				"Cannot deactivate the last admin of this server. Make another user an admin \
				 first."
			)));
		}

		// The one step here that can fail, so before anything irreversible.
		self.end_browser_sessions(user_id).await?;
		self.remove_devices(user_id, None).await;

		// Set the password to "" to indicate a deactivated account. Hashes will never
		// result in an empty string, so the user will not be able to log in again.
		// Systems like changing the password without logging in should check if the
		// account is deactivated.
		self.set_password(user_id, None).await?;
		drop(admin_lock);

		self.services
			.delayed_events
			.remove_user(user_id)
			.await;

		// Revoke any SSO authorizations, outside the lock since each is a request
		// to the identity provider.
		self.services
			.oauth
			.revoke_user_tokens(user_id)
			.await;

		// TODO: Unhook 3PID
		Ok(())
	}

	/// Check if a user has an account on this homeserver.
	#[inline]
	pub async fn exists(&self, user_id: &UserId) -> bool {
		self.db.userid_password.get(user_id).await.is_ok()
	}

	/// Check if account is deactivated
	pub async fn is_deactivated(&self, user_id: &UserId) -> Result<bool> {
		self.db
			.userid_password
			.get(user_id)
			.map_ok(|val| val.is_empty())
			.map_err(|_| err!(Request(NotFound("User does not exist."))))
			.await
	}

	/// Check if account is active, infallible
	pub async fn is_active(&self, user_id: &UserId) -> bool {
		!self.is_deactivated(user_id).await.unwrap_or(true)
	}

	/// Check if account is active, infallible
	pub async fn is_active_local(&self, user_id: &UserId) -> bool {
		self.services.globals.user_is_local(user_id) && self.is_active(user_id).await
	}

	/// Whether the account is a guest; a missing or unreadable one is not.
	///
	/// Guests share the empty password marker with the passwordless users an
	/// appservice registers. A user in an appservice's exclusive namespace, or
	/// the appservice's own sender, belongs to that appservice and is never a
	/// guest, whatever token it acts with.
	pub async fn is_guest(&self, user_id: &UserId) -> bool {
		self.is_deactivated(user_id)
			.await
			.unwrap_or(false)
			&& self
				.services
				.appservice
				.is_exclusive_user_id(user_id)
				.await
				.is_false()
	}

	/// Gate an LDAP-authenticated login into an existing local account.
	///
	/// Only a deactivated account is rejected. A password-origin account
	/// passes, since a successful bind establishes the caller's identity
	/// however their account was created, and a localpart with no local
	/// account passes on its way to registration.
	pub async fn check_ldap_login(&self, user_id: &UserId) -> Result {
		self.deactivated_check(user_id).await
	}

	/// Reject a deactivated account with 403 `M_USER_DEACTIVATED`.
	///
	/// An account that does not exist is not deactivated, as in Synapse. One
	/// created without a password, as an appservice's users often are, reads
	/// as deactivated, since both store an empty password.
	pub async fn deactivated_check(&self, user_id: &UserId) -> Result {
		self.db
			.userid_password
			.get(user_id)
			.map_ok(|password| password.is_empty())
			.await
			.optional()?
			.unwrap_or_default()
			.is_false()
			.into_option()
			.ok_or_else(|| err!(Request(UserDeactivated("This user has been deactivated."))))
	}

	/// MSC3823: account is suspended (read-mostly mode, sessions retained).
	pub async fn is_suspended(&self, user_id: &UserId) -> bool {
		self.db
			.userid_suspended
			.get(user_id)
			.await
			.is_ok()
	}

	/// MSC3939: reject a request from a locked account.
	///
	/// The rejection maps to 401 `M_USER_LOCKED` with `soft_logout: true`, so
	/// the client retains its session and polls for the unlock. The login and
	/// refresh routes and the request middleware share this gate.
	pub async fn locked_check(&self, user_id: &UserId) -> Result {
		self.is_locked(user_id)
			.await
			.is_false()
			.ok_or_else(|| err!(Request(UserLocked("This account has been locked."))))
	}

	/// MSC3939: account is locked (401 + soft_logout, sessions retained).
	///
	/// The row's presence is the entire state, and locking never invalidates
	/// access tokens, so clearing the row restores every session intact.
	/// Both `locked_check` and the admin lock surfaces read it.
	pub async fn is_locked(&self, user_id: &UserId) -> bool {
		self.db.userid_locked.get(user_id).await.is_ok()
	}

	/// MSC4025: the user's events serve as pruned copies to recipients not
	/// joined at the event. Presence-only for the serving gate.
	pub async fn is_erased(&self, user_id: &UserId) -> bool {
		self.db.userid_erased.get(user_id).await.is_ok()
	}

	/// MSC4025: the global count recorded at erasure, for admin surfacing;
	/// the serving gate never reads it.
	pub async fn erasure_count(&self, user_id: &UserId) -> Option<PduCount> {
		self.db
			.userid_erased
			.get(user_id)
			.await
			.deserialized()
			.map(PduCount::from_unsigned)
			.ok()
	}

	/// MSC3823: forensic record for the active suspension, if any.
	pub async fn get_suspension(&self, user_id: &UserId) -> Option<Moderation> {
		self.db
			.userid_suspended
			.get(user_id)
			.await
			.deserialized::<Json<_>>()
			.map(|Json(m)| m)
			.ok()
	}

	/// MSC3939: forensic record for the active lock, if any.
	pub async fn get_lock(&self, user_id: &UserId) -> Option<Moderation> {
		self.db
			.userid_locked
			.get(user_id)
			.await
			.deserialized::<Json<_>>()
			.map(|Json(m)| m)
			.ok()
	}

	pub fn set_suspended(&self, user_id: &UserId, by: &UserId) {
		let entry = Moderation {
			when: MilliSecondsSinceUnixEpoch::now(),
			by: by.to_owned(),
		};

		self.db
			.userid_suspended
			.raw_put(user_id, Json(entry));
	}

	pub fn clear_suspended(&self, user_id: &UserId) { self.db.userid_suspended.remove(user_id); }

	/// MSC4025: mark the user erased, recording the current global count.
	pub fn set_erased(&self, user_id: &UserId) {
		let count = self.services.globals.current_count();

		self.db.userid_erased.raw_put(user_id, count);
	}

	/// MSC4025: erasure is reversible; clearing the marker restores the
	/// unredacted view.
	pub fn clear_erased(&self, user_id: &UserId) { self.db.userid_erased.remove(user_id); }

	pub fn set_locked(&self, user_id: &UserId, by: &UserId) {
		let entry = Moderation {
			when: MilliSecondsSinceUnixEpoch::now(),
			by: by.to_owned(),
		};

		self.db
			.userid_locked
			.raw_put(user_id, Json(entry));
	}

	pub fn clear_locked(&self, user_id: &UserId) { self.db.userid_locked.remove(user_id); }

	/// Returns the number of users registered on this server.
	#[inline]
	pub async fn count(&self) -> usize { self.db.userid_password.count().await }

	/// Returns whether the user table contains no accounts.
	///
	/// The lookup stops after the first account and propagates storage errors.
	#[tracing::instrument(level = "trace", skip_all)]
	pub async fn is_empty(&self) -> Result<bool> {
		self.db
			.userid_password
			.keys()
			.take(1)
			.ready_fold(Ok(true), |_, user: Result<&UserId>| user.map(|_| false))
			.await
	}

	/// Returns an iterator over all users on this homeserver.
	pub fn stream(&self) -> impl Stream<Item = &UserId> + Send {
		self.db.userid_password.keys().ignore_err()
	}

	/// Returns every local account, those without a password included.
	///
	/// Unlike `list_local_users`, which keeps only accounts with a stored
	/// password, this includes appservice users, guests, the server user and
	/// deactivated accounts. A row that fails to read is yielded as an error.
	pub fn stream_local(&self) -> impl Stream<Item = Result<&UserId>> + Send {
		self.db
			.userid_password
			.keys()
			.ready_try_filter(|user_id: &&UserId| self.services.globals.user_is_local(user_id))
	}

	/// Returns a list of local users as list of usernames.
	///
	/// A user account is considered `local` if the length of it's password is
	/// greater then zero.
	pub fn list_local_users(&self) -> impl Stream<Item = &UserId> + Send + '_ {
		self.db
			.userid_password
			.stream()
			.ignore_err()
			.ready_filter_map(|(u, p): (&UserId, &[u8])| (!p.is_empty()).then_some(u))
	}

	/// Returns the origin of the user (password/LDAP/...).
	pub async fn origin(&self, user_id: &UserId) -> Result<String> {
		self.db
			.userid_origin
			.get(user_id)
			.await
			.deserialized()
	}

	/// Returns whether the user has a password. Disabled accounts and
	/// registrations setting a sentinel password will return false here.
	pub async fn has_password(&self, user_id: &UserId) -> Result<bool> {
		self.password_hash(user_id)
			.map_ok(|value| is_password_hash(&value))
			.await
	}

	/// Returns the password hash for the given user.
	pub async fn password_hash(&self, user_id: &UserId) -> Result<String> {
		self.db
			.userid_password
			.get(user_id)
			.await
			.deserialized()
	}

	/// Hashes and stores the user's password.
	///
	/// The password is hashed at the configured Argon2id cost and marks the
	/// account as password-origin; `None` stores the disabled marker instead.
	/// The sentinel is refused, since [`Self::reactivate_account`] is what stores
	/// it. Changing the password of an account whose origin is neither password
	/// nor SSO is rejected. Setting a password first ends the user's browser
	/// sessions, and failing to end them fails the call; disabling leaves them to
	/// be refused at use.
	pub async fn set_password(&self, user_id: &UserId, password: Option<&str>) -> Result {
		refuse_sentinel(password)?;

		let _password_guard = self.changing_password.lock(user_id).await;

		self.set_password_locked(user_id, password).await
	}

	/// Changes the password only while the account is active.
	///
	/// The active-state check and password write are serialized with account
	/// deactivation for this user.
	pub async fn set_password_if_active(
		&self,
		user_id: &UserId,
		password: Option<&str>,
	) -> Result {
		self.set_password_if_active_after(user_id, password, ready(()))
			.await
	}

	/// Whether `POST /account/password` changes the password of this account.
	///
	/// It answers as [`Self::set_password_if_active`] would, and the endpoint
	/// refuses everyone while password login is off. Whether the user can
	/// authenticate again, which the endpoint also asks, is for the caller.
	#[tracing::instrument(level = "debug", skip_all)]
	pub async fn may_change_password(&self, user_id: &UserId) -> bool {
		self.services
			.config
			.authentication
			.login
			.with_password
			&& self.is_active(user_id).await
			&& self
				.origin(user_id)
				.await
				.as_deref()
				.map_or(true, takes_password)
	}

	/// Creates a sync filter and returns its ID.
	///
	/// The ID is a count the server issues once, so a new filter never replaces
	/// another. Padded to five digits, it never equals the four-character ID of a
	/// filter stored before.
	#[must_use]
	pub fn create_filter(&self, user_id: &UserId, filter: &FilterDefinition) -> String {
		let count = self.services.globals.next_count();
		let filter_id = format!("{:05}", *count);
		let key = (user_id, &filter_id);

		self.db.userfilterid_filter.put(key, Json(filter));
		drop(count);

		filter_id
	}

	pub async fn get_filter(
		&self,
		user_id: &UserId,
		filter_id: &str,
	) -> Result<FilterDefinition> {
		let key = (user_id, filter_id);
		self.db
			.userfilterid_filter
			.qry(&key)
			.await
			.deserialized()
	}

	/// Creates an OpenID token, which can be used to prove that a user has
	/// access to an account (primarily for integrations)
	pub fn create_openid_token(&self, user_id: &UserId, token: &str) -> Result<u64> {
		use std::num::Saturating as Sat;

		let expires_in = self
			.services
			.server
			.config
			.authentication
			.openid_token_ttl;

		let expires_at = Sat(utils::millis_since_unix_epoch()) + Sat(expires_in) * Sat(1000);

		let mut value = expires_at.0.to_be_bytes().to_vec();
		value.extend_from_slice(user_id.as_bytes());

		self.db
			.openidtoken_expiresatuserid
			.insert(token.as_bytes(), value.as_slice());

		Ok(expires_in)
	}

	/// Find out which user an OpenID access token belongs to.
	///
	/// An unknown token and an expired one, which is removed, are both refused with
	/// `M_UNKNOWN_TOKEN`.
	pub async fn find_from_openid_token(&self, token: &str) -> Result<OwnedUserId> {
		let Ok(value) = self
			.db
			.openidtoken_expiresatuserid
			.get(token)
			.await
		else {
			return Err(Error::unknown_token(false, "OpenID token is unrecognised"));
		};

		let (expires_at_bytes, user_bytes) = value.split_at(0_u64.to_be_bytes().len());
		let expires_at =
			u64::from_be_bytes(expires_at_bytes.try_into().map_err(|e| {
				err!(Database("expires_at in openid_userid is invalid u64. {e}"))
			})?);

		if expires_at <= utils::millis_since_unix_epoch() {
			debug_warn!("OpenID token is expired, removing");
			self.db
				.openidtoken_expiresatuserid
				.remove(token.as_bytes());

			return Err(Error::unknown_token(false, "OpenID token is expired"));
		}

		let user_string = utils::string_from_bytes(user_bytes)
			.map_err(|e| err!(Database("User ID in openid_userid is invalid unicode. {e}")))?;

		OwnedUserId::try_from(user_string)
			.map_err(|e| err!(Database("User ID in openid_userid is invalid. {e}")))
	}

	/// Creates a short-lived login token accepted only by the page `purpose`
	/// names.
	///
	/// Returns the token's lifetime in milliseconds.
	#[must_use]
	pub fn create_login_token(
		&self,
		user_id: &UserId,
		token: &str,
		purpose: LoginTokenPurpose,
	) -> u64 {
		self.create_login_token_with_provider(user_id, token, None, purpose)
	}

	/// Creates a short-lived login token carrying authenticated SSO provenance.
	///
	/// Native authentication passes no provider. SSO callers preserve the
	/// provider selected in the server-side SSO session. Only the page
	/// `purpose` names accepts the token.
	///
	/// A ticket for the confirmation page lives ten minutes at least, since a
	/// person reads that page. Every other token lives for the configured time.
	#[must_use]
	pub fn create_login_token_with_provider(
		&self,
		user_id: &UserId,
		token: &str,
		idp_id: Option<&str>,
		purpose: LoginTokenPurpose,
	) -> u64 {
		use std::num::Saturating as Sat;

		let token_ttl = self.login_token_ttl();

		let expires_in = match purpose {
			| LoginTokenPurpose::Confirm => token_ttl.max(CONFIRM_TTL_MIN),
			| _ => token_ttl,
		};

		let expires_at = Sat(utils::millis_since_unix_epoch()) + Sat(expires_in);

		self.put_login_token(token, expires_at.0, user_id, idp_id, purpose);

		expires_in
	}

	/// Verifies a login token issued for `purpose` and returns its owner.
	///
	/// Unlike `find_from_login_token`, a valid token remains in the database
	/// and can still be consumed later. Refusals are those of
	/// [`Self::peek_login_token_with_provider`].
	pub async fn peek_login_token(
		&self,
		token: &str,
		purpose: LoginTokenPurpose,
	) -> Result<OwnedUserId> {
		self.peek_login_token_with_provider(token, purpose)
			.map_ok(|login| login.user_id)
			.await
	}

	/// Verify a login token and its provider without consuming it.
	///
	/// A valid token remains available for the later consent submission. A
	/// token issued for another page than `purpose`, or stored before tokens
	/// named their page, is refused as an unknown token is and left untouched.
	/// An expired token issued for `purpose` is refused and removed.
	pub async fn peek_login_token_with_provider(
		&self,
		token: &str,
		purpose: LoginTokenPurpose,
	) -> Result<LoginToken> {
		self.read_login_token(token, purpose)
			.map_ok(at!(1))
			.await
	}

	/// Consumes a login token issued for `purpose` and returns its owner.
	///
	/// On success it removes the token before returning its owner, under a
	/// per-token lock, so a token is consumed once. Refusals are those of
	/// [`Self::peek_login_token_with_provider`].
	pub async fn find_from_login_token(
		&self,
		token: &str,
		purpose: LoginTokenPurpose,
	) -> Result<OwnedUserId> {
		self.find_login_token_with_provider(token, purpose)
			.map_ok(|login| login.user_id)
			.await
	}

	/// Consume a login token and return its owner and authenticated provider.
	///
	/// The token is removed before its authenticated identity is returned.
	/// Refusals are those of [`Self::peek_login_token_with_provider`].
	pub async fn find_login_token_with_provider(
		&self,
		token: &str,
		purpose: LoginTokenPurpose,
	) -> Result<LoginToken> {
		let token_id: LoginTokenId = token.into();
		let _lock = self.login_token_mutex.lock(&token_id).await;

		self.peek_login_token_with_provider(token, purpose)
			.inspect_ok(|_| self.db.logintoken_expiresatuserid.remove(token))
			.await
	}

	/// Refuses to find a user in the directory, in a build without LDAP.
	///
	/// Every call answers that the feature is disabled.
	#[cfg(not(feature = "ldap"))]
	#[expect(clippy::unused_async)]
	pub async fn find_ldap_user(&self, _user_id: &UserId) -> Result<Option<(String, bool)>> {
		Err!(FeatureDisabled("ldap"))
	}

	/// Refuses to search the directory, in a build without LDAP.
	///
	/// Every call answers that the feature is disabled.
	#[cfg(not(feature = "ldap"))]
	#[expect(clippy::unused_async)]
	pub async fn search_ldap(&self, _user_id: &UserId) -> Result<Vec<(String, bool)>> {
		Err!(FeatureDisabled("ldap"))
	}

	/// Refuses to bind to the directory, in a build without LDAP.
	///
	/// Every call answers that the feature is disabled.
	#[cfg(not(feature = "ldap"))]
	#[expect(clippy::unused_async)]
	pub async fn auth_ldap(&self, _user_dn: &str, _password: &str) -> Result {
		Err!(FeatureDisabled("ldap"))
	}
}

/// A user authenticated without a provider.
///
/// Password, JWT and appservice logins name none, so a login carries a
/// `LoginToken` whatever authenticated it.
impl From<OwnedUserId> for LoginToken {
	fn from(user_id: OwnedUserId) -> Self { Self { user_id, idp_id: None } }
}

impl LoginTokenPurpose {
	/// The name stored with a token, never empty: an empty one reads back as
	/// none.
	const fn as_str(self) -> &'static str {
		match self {
			| Self::Login => "login",
			| Self::Complete => "complete",
			| Self::Account => "account",
			| Self::Device => "device",
			| Self::Confirm => "confirm",
		}
	}
}

#[implement(Service)]
#[inline]
fn login_token_ttl(&self) -> u64 {
	self.services
		.server
		.config
		.authentication
		.login
		.token_ttl
}

#[implement(Service)]
fn put_login_token(
	&self,
	token: &str,
	expires_at: u64,
	user_id: &UserId,
	idp_id: Option<&str>,
	purpose: LoginTokenPurpose,
) {
	// Additive under the KV codec evolution rule: older rows read no purpose.
	let value = (expires_at, user_id, idp_id, purpose.as_str());

	self.db
		.logintoken_expiresatuserid
		.raw_put(token, value);
}

/// Accepts a confirmation page's ticket and returns whom it signs in.
///
/// The ticket stays valid for one login token lifetime after this, up to its
/// original expiry, so a second press works too. Refusals are those of
/// [`Service::peek_login_token_with_provider`].
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn release_login_ticket(&self, ticket: &str) -> Result<LoginToken> {
	let ticket_id: LoginTokenId = ticket.into();
	let _lock = self.login_token_mutex.lock(&ticket_id).await;

	let purpose = LoginTokenPurpose::Confirm;
	let (expires_at, login) = self.read_login_token(ticket, purpose).await?;
	let token_ttl = self.login_token_ttl();

	let expires_at = utils::millis_since_unix_epoch()
		.saturating_add(token_ttl)
		.min(expires_at);

	self.put_login_token(ticket, expires_at, &login.user_id, login.idp_id.as_deref(), purpose);

	Ok(login)
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn read_login_token(
	&self,
	token: &str,
	purpose: LoginTokenPurpose,
) -> Result<(u64, LoginToken)> {
	let Ok(value) = self
		.db
		.logintoken_expiresatuserid
		.get(token)
		.await
	else {
		return Err!(Request(Forbidden("Login token is unrecognised")));
	};

	let (expires_at, user_id, idp_id, issued_for): LoginTokenRow<'_> =
		deserialize_from_slice(&value)?;

	if issued_for != Some(purpose.as_str()) {
		return Err!(Request(Forbidden("Login token is unrecognised")));
	}

	if expires_at < utils::millis_since_unix_epoch() {
		trace!(?user_id, "Removing expired login token");
		self.db.logintoken_expiresatuserid.remove(token);
		return Err!(Request(Forbidden("Login token is expired")));
	}

	Ok((expires_at, LoginToken { user_id, idp_id }))
}

/// Refuses the sentinel as a password somebody chose.
///
/// It is stored verbatim, so it would leave the account without a password.
fn refuse_sentinel(password: Option<&str>) -> Result {
	if password == Some(PASSWORD_SENTINEL) {
		return Err!(Request(WeakPassword("This password is reserved. Choose another.")));
	}

	Ok(())
}

#[implement(Service)]
async fn set_password_if_active_after(
	&self,
	user_id: &UserId,
	password: Option<&str>,
	after_check: impl Future<Output = ()>,
) -> Result {
	refuse_sentinel(password)?;

	let _password_guard = self.changing_password.lock(user_id).await;

	self.deactivated_check(user_id).await?;
	after_check.await;
	self.set_password_locked(user_id, password).await
}

#[implement(Service)]
async fn set_password_locked(&self, user_id: &UserId, password: Option<&str>) -> Result {
	// Non-password origins may only be disabled or assigned the active sentinel.
	if password.is_some() && password != Some(PASSWORD_SENTINEL) {
		let origin = self.origin(user_id).await;
		let origin = origin.as_deref().unwrap_or("password");

		if !takes_password(origin) {
			return Err!(Request(InvalidParam("Cannot change password of an {origin:?} user.")));
		}
	}

	// Before the write, so a failure leaves the old password for a retry. Disabling
	// needs none: a deactivated account's sessions are refused at use.
	if password.is_some() {
		self.end_browser_sessions(user_id).await?;
	}

	match password {
		| None => {
			self.db
				.userid_password
				.insert(user_id, PASSWORD_DISABLED);
		},
		| Some(PASSWORD_SENTINEL) => {
			self.db
				.userid_password
				.insert(user_id, PASSWORD_SENTINEL);
		},
		| Some(password) => {
			let cost = self.services.config.password_hash_cost();
			let hash = hash_password(password, cost).map_err(|e| {
				err!(Request(InvalidParam("Password does not meet the requirements: {e}")))
			})?;

			self.db.userid_password.insert(user_id, hash);
			self.db.userid_origin.insert(user_id, "password");
		},
	}

	Ok(())
}

fn takes_password(origin: &str) -> bool { matches!(origin, "password" | "sso") }

/// Whether a stored password value is a real hash rather than a marker.
///
/// The disabled marker and the sentinel hold no password to check against.
#[must_use]
pub fn is_password_hash(value: &str) -> bool {
	value != PASSWORD_DISABLED && value != PASSWORD_SENTINEL
}

/// The ignore list in a stored account data event.
///
/// One bad entry fails the typed decode of the whole list, so a list that fails
/// it is read back entry by entry.
fn decode_ignored_users(event: &[u8]) -> IgnoredUserListEventContent {
	from_slice(event)
		.map(|event: IgnoredUserListEvent| event.content)
		.unwrap_or_else(|_| salvage_ignored_users(event))
}

/// The entries of a malformed ignore list that name a user.
///
/// Only the key has to be valid; the value beside it is ignored, as on Synapse.
fn salvage_ignored_users(event: &[u8]) -> IgnoredUserListEventContent {
	let event: IgnoredKeysEvent<'_> = from_slice(event).unwrap_or_default();
	let users = event
		.content
		.ignored_users
		.into_keys()
		.filter_map(|user_id| UserId::parse(user_id).ok());

	IgnoredUserListEventContent::users(users)
}

/// Whether an ignored-user list names `user_id`.
///
/// An absent list ignores nobody.
#[must_use]
pub fn is_ignored(ignored: Option<&IgnoredUserListEventContent>, user_id: &UserId) -> bool {
	ignored.is_some_and(|content| content.ignored_users.contains_key(user_id))
}
