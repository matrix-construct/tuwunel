use std::{
	any::TypeId,
	net::IpAddr,
	sync::{Arc, Mutex},
};

use futures::{TryStreamExt, pin_mut};
use lru_cache::LruCache;
use ruma::{
	CanonicalJsonValue, DeviceId, OwnedDeviceId, OwnedUserId, UserId,
	api::{
		client::uiaa::{
			AuthData, AuthType, EmailIdentity, MatrixUserIdentifier, Password,
			ThirdpartyIdCredentials, UiaaInfo, UserIdentifier,
		},
		error::{ErrorKind, StandardErrorBody},
	},
};
use tuwunel_core::{
	Err, Result, err, extract, implement,
	smallstr::SmallString,
	utils::{BoolExt, MutexMap, OptionExt, json::serialized_len, random_string, string::EMPTY},
};
use tuwunel_database::{Deserialized, Json, Map};

use crate::{threepid::is_third_party, users::is_password_hash};

pub struct Service {
	userdevicesessionid_uiaarequest: Mutex<Requests>,

	/// Held by a session's ID from the reading of its stages to their storing.
	session_mutex: MutexMap<SessionKey, ()>,
	db: Data,
	services: Arc<crate::services::OnceServices>,
}

struct Data {
	userdevicesessionid_uiaainfo: Arc<Map>,
}

/// Holds up to `MAX_REQUESTS` pending bodies until completion, eviction or shutdown.
///
/// A different request type can treat restored fields as user data, so only
/// the opening type may recover the body.
type Requests = LruCache<RequestKey, (TypeId, CanonicalJsonValue)>;
type RequestKey = (OwnedUserId, OwnedDeviceId, String);

type SessionKey = SmallString<[u8; SESSION_ID_LENGTH]>;

/// Why a stage was not performed, as the session's `errcode` and `error`.
type Refusal = (ErrorKind, &'static str);

pub const SESSION_ID_LENGTH: usize = 32;

/// Maximum number of retained UIAA request bodies.
///
/// Inserting another session evicts the least recently used entry.
const MAX_REQUESTS: usize = 1024;

/// Maximum serialized body and owned key bytes per retained request.
///
/// Parsed JSON adds container overhead to this payload budget. Larger entries
/// are not retained, so the client must resend the request fields.
const MAX_REQUEST_BYTES: usize = 4_096;

const OUT_OF_ORDER: Refusal = (ErrorKind::Forbidden, "Complete the stages of a flow in order.");

const INVALID_PASSWORD: Refusal = (ErrorKind::Forbidden, "Invalid username or password.");

const INVALID_TOKEN: Refusal = (ErrorKind::Forbidden, "Invalid registration token.");

const UNAPPROVED_RESET: Refusal =
	(ErrorKind::Forbidden, "OAuth cross-signing reset not approved for this session.");

/// Clients wait for the emailed link on this code and give up on `M_FORBIDDEN`.
const UNVALIDATED_EMAIL: Refusal =
	(ErrorKind::Unauthorized, "Email address has not been validated.");

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
enum EmailIdentityMode {
	Validate,
	Claim,
}

/// How a stage stands for the page that performs it.
///
/// It tells what the page may show; [`Service::complete_registration_stage`]
/// judges the stage again when the form comes back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageStatus {
	/// The stage is a flow's next.
	Open,

	/// The stage is completed, so its page has nothing left to do.
	Completed,

	/// No such session is open, or no flow of it asks for the stage next.
	Unavailable,
}

/// What a request did to its session.
///
/// A refusal leaves the stored session as it was, and the other two are stored.
#[derive(Clone, Copy)]
enum Step {
	/// The stage was performed and recorded.
	Performed,

	/// No stage was named, or one that is completed or performed elsewhere.
	Unchanged,

	/// The stage was refused.
	Refused,
}

struct Request<'a> {
	user_id: &'a UserId,
	device_id: &'a DeviceId,
	auth: &'a AuthData,
	uiaainfo: &'a UiaaInfo,
	email_identity_mode: EmailIdentityMode,
	client_ip: Option<IpAddr>,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			userdevicesessionid_uiaarequest: Requests::new(MAX_REQUESTS).into(),
			session_mutex: MutexMap::new(),
			db: Data {
				userdevicesessionid_uiaainfo: args.db["userdevicesessionid_uiaainfo"].clone(),
			},
			services: args.services.clone(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Creates a new Uiaa session. Make sure the session token is unique.
#[implement(Service)]
pub fn create(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	uiaainfo: &UiaaInfo,
	json_body: &CanonicalJsonValue,
	route: TypeId,
) {
	// TODO: better session error handling (why is uiaainfo.session optional in
	// ruma?)
	let session = uiaainfo
		.session
		.as_ref()
		.expect("session should be set");

	self.set_uiaa_request(user_id, device_id, session, json_body, route);

	self.update_uiaa_session(user_id, device_id, session, Some(uiaainfo));
}

/// Authenticate one stage without taking ownership of an email proof.
///
/// Generic UIAA consumers may validate email identity, but only registration
/// assigns a durable owner to that proof.
#[implement(Service)]
pub async fn try_auth(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	auth: &AuthData,
	uiaainfo: &UiaaInfo,
	client_ip: Option<IpAddr>,
) -> Result<(bool, UiaaInfo)> {
	self.try_auth_inner(Request {
		user_id,
		device_id,
		auth,
		uiaainfo,
		email_identity_mode: EmailIdentityMode::Validate,
		client_ip,
	})
	.await
}

/// Authenticate one registration stage and claim an email proof when present.
///
/// The claim is tied to the exact user, device, and UIAA session tuple before
/// the email stage is recorded as complete.
#[implement(Service)]
pub async fn try_auth_registration(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	auth: &AuthData,
	uiaainfo: &UiaaInfo,
	client_ip: Option<IpAddr>,
) -> Result<(bool, UiaaInfo)> {
	self.try_auth_inner(Request {
		user_id,
		device_id,
		auth,
		uiaainfo,
		email_identity_mode: EmailIdentityMode::Claim,
		client_ip,
	})
	.await
}

/// How a stage of a registration stands for the page that performs it.
///
/// A session that is unknown, spent or not a registration's own is
/// `Unavailable`, as is a stage whose turn has not come.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn registration_stage(&self, session: &str, stage: &AuthType) -> StageStatus {
	let Ok(user_id) = self.registrant() else {
		return StageStatus::Unavailable;
	};

	let Ok(uiaainfo) = self.registration_session(&user_id, session).await else {
		return StageStatus::Unavailable;
	};

	match uiaainfo.completed.contains(stage) {
		| true => StageStatus::Completed,
		| false if is_next(&uiaainfo, stage) => StageStatus::Open,
		| false => StageStatus::Unavailable,
	}
}

/// Performs one stage of a registration for its page.
///
/// Returns why the stage was refused, or nothing once it is completed. The
/// registration itself stays with the client, whose next request, with only the
/// session, finds the stage done.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn complete_registration_stage(
	&self,
	session: &str,
	auth: &AuthData,
) -> Result<Option<String>> {
	let user_id = self.registrant()?;
	let device_id = EMPTY.into();
	let session_key = SessionKey::from(session);
	let _session_lock = self.session_mutex.lock(&session_key).await;
	let uiaainfo = self
		.registration_session(&user_id, session)
		.await?;

	let request = Request {
		user_id: &user_id,
		device_id,
		auth,
		uiaainfo: &UiaaInfo::default(),
		email_identity_mode: EmailIdentityMode::Claim,
		client_ip: None,
	};

	let (step, uiaainfo) = self.perform_stage(&request, uiaainfo).await?;

	if matches!(step, Step::Refused) {
		return Ok(uiaainfo.auth_error.map(|error| error.message));
	}

	self.update_uiaa_session(&user_id, device_id, session, Some(&uiaainfo));

	Ok(None)
}

/// The user under which the sessions of registrations are kept.
///
/// No account exists yet to keep them under, and the empty name can be none.
#[implement(Service)]
fn registrant(&self) -> Result<OwnedUserId> {
	UserId::parse_with_server_name("", self.services.globals.server_name()).map_err(Into::into)
}

#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn registration_session(&self, registrant: &UserId, session: &str) -> Result<UiaaInfo> {
	self.get_uiaa_session(registrant, EMPTY.into(), session)
		.await
}

#[implement(Service)]
async fn try_auth_inner(&self, request: Request<'_>) -> Result<(bool, UiaaInfo)> {
	let Request {
		user_id,
		device_id,
		auth,
		email_identity_mode,
		..
	} = request;

	// Two copies of one request must not both perform its stage.
	let _session_lock = auth
		.session()
		.map(SessionKey::from)
		.map_async(async |session| self.session_mutex.lock(&session).await)
		.await;

	let uiaainfo = self.load_session(&request).await?;
	let (step, uiaainfo) = self.perform_stage(&request, uiaainfo).await?;

	if matches!(step, Step::Refused) {
		return Ok((false, uiaainfo));
	}

	let session = uiaainfo
		.session
		.as_deref()
		.expect("session is always set");

	let claimed = matches!(email_identity_mode, EmailIdentityMode::Claim)
		&& uiaainfo
			.completed
			.contains(&AuthType::EmailIdentity);

	let just_claimed =
		matches!(auth, AuthData::EmailIdentity(_)) && matches!(step, Step::Performed);

	if claimed && !just_claimed {
		let claim = (user_id.to_owned(), device_id.to_owned(), session.into());

		if !self
			.services
			.threepid
			.refresh_claim(&claim)
			.await?
		{
			let uiaainfo = without_stage(uiaainfo, &AuthType::EmailIdentity);

			// Stored without the refusal, which answers this request alone.
			self.update_uiaa_session(user_id, device_id, &claim.2, Some(&uiaainfo));

			return Ok((false, refused(uiaainfo, UNVALIDATED_EMAIL)));
		}
	}

	let completed = uiaainfo.flows.iter().any(|flow| {
		flow.stages
			.iter()
			.all(|stage| uiaainfo.completed.contains(stage))
	});

	// Retain the session until registration spends its email claim.
	let retain = !completed || claimed;
	let retained = retain.then_some(&uiaainfo);

	self.update_uiaa_session(user_id, device_id, session, retained);

	Ok((completed, uiaainfo))
}

/// Loads the session a request names, or starts one from the endpoint's flows.
///
/// A session it starts is stored only once a stage of it is performed.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn load_session(
	&self,
	&Request { user_id, device_id, auth, uiaainfo, .. }: &Request<'_>,
) -> Result<UiaaInfo> {
	let uiaainfo = match auth.session() {
		| None => uiaainfo.clone(),
		| Some(session) =>
			self.get_uiaa_session(user_id, device_id, session)
				.await?,
	};

	// `m.oauth` counts for the key upload alone, and an approved one never gets here.
	let uiaainfo = without_stage(uiaainfo, &AuthType::OAuth);
	let session = uiaainfo
		.session
		.unwrap_or_else(|| random_string(SESSION_ID_LENGTH));

	// Older versions stored the refusal of a lost email proof with the session.
	Ok(UiaaInfo {
		session: Some(session),
		auth_error: None,
		..uiaainfo
	})
}

/// Performs the stage a request names, when a flow asks for it next.
///
/// A stage sent early is refused before anything about it is checked, so it
/// spends no token and tests no password. One already completed is not performed
/// again. A refusal comes with the session's stages as they were.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn perform_stage(
	&self,
	request: &Request<'_>,
	uiaainfo: UiaaInfo,
) -> Result<(Step, UiaaInfo)> {
	let Request { user_id, auth, client_ip, .. } = *request;

	// Naming no stage asks how far the session is; the web handlers record theirs.
	let Some(stage) = auth
		.auth_type()
		.filter(|stage| !uiaainfo.completed.contains(stage))
	else {
		return Ok((Step::Unchanged, uiaainfo));
	};

	if !is_next(&uiaainfo, &stage) {
		return Ok((Step::Refused, refused(uiaainfo, OUT_OF_ORDER)));
	}

	let refusal = match auth {
		// MSC1692: an empty auth dict accepts every presented policy.
		| AuthData::Dummy(_) | AuthData::Terms(_) => None,

		| AuthData::OAuth(_) => Some(UNAPPROVED_RESET),
		| AuthData::RegistrationToken(t) => self
			.services
			.registration_tokens
			.try_consume(t.token.trim())
			.await
			.is_err()
			.then_some(INVALID_TOKEN),

		// A stray id_server is tolerated and id_access_token is never required.
		| AuthData::EmailIdentity(EmailIdentity { thirdparty_id_creds, .. }) => self
			.authenticate_email_identity(request, &uiaainfo, thirdparty_id_creds)
			.await?
			.is_false()
			.then_some(UNVALIDATED_EMAIL),

		| AuthData::Password(password) => {
			let client_ip = client_ip
				.ok_or_else(|| err!("Missing client address for password authentication."))?;

			self.verify_password(user_id, password, client_ip)
				.await?
				.is_false()
				.then_some(INVALID_PASSWORD)
		},

		// Performed elsewhere, as single sign-on is.
		| _ => return Ok((Step::Unchanged, uiaainfo)),
	};

	Ok(match refusal {
		| None => (Step::Performed, with_stage(uiaainfo, stage)),
		| Some(refusal) => (Step::Refused, refused(uiaainfo, refusal)),
	})
}

fn is_next(uiaainfo: &UiaaInfo, stage: &AuthType) -> bool {
	uiaainfo.flows.iter().any(|flow| {
		flow.stages
			.iter()
			.find(|stage| !uiaainfo.completed.contains(stage))
			.is_some_and(|next| next == stage)
	})
}

fn with_stage(mut uiaainfo: UiaaInfo, stage: AuthType) -> UiaaInfo {
	uiaainfo.completed.push(stage);
	uiaainfo
}

fn without_stage(mut uiaainfo: UiaaInfo, stage: &AuthType) -> UiaaInfo {
	uiaainfo.completed.retain(|other| other != stage);
	uiaainfo
}

fn refused(uiaainfo: UiaaInfo, (kind, message): Refusal) -> UiaaInfo {
	let error = StandardErrorBody { kind, message: message.to_owned() };

	UiaaInfo {
		auth_error: Some(error.into()),
		..uiaainfo
	}
}

#[implement(Service)]
async fn authenticate_email_identity(
	&self,
	&Request {
		user_id, device_id, email_identity_mode, ..
	}: &Request<'_>,
	uiaainfo: &UiaaInfo,
	creds: &ThirdpartyIdCredentials,
) -> Result<bool> {
	match email_identity_mode {
		| EmailIdentityMode::Validate => Ok(self
			.services
			.threepid
			.session_validated(creds.sid.as_str(), creds.client_secret.as_str())
			.await),
		| EmailIdentityMode::Claim => {
			let session = uiaainfo
				.session
				.as_ref()
				.expect("session is always set");

			let claim = (user_id.to_owned(), device_id.to_owned(), session.as_str().into());

			self.services
				.threepid
				.claim_validated(creds.sid.as_str(), creds.client_secret.as_str(), claim)
				.await
		},
	}
}

/// Whether the password is that of `user_id`, the user the access token names.
///
/// A name that stands for nobody is refused as another user's is, before an
/// attempt is counted.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn verify_password(
	&self,
	user_id: &UserId,
	password: &Password,
	client_ip: IpAddr,
) -> Result<bool> {
	let Password { identifier, password, user, .. } = password;

	// A phone number finds nobody, so a user name sent beside it still counts.
	let legacy = cfg!(feature = "element_hacks").and(user.as_ref());
	let named = match identifier {
		| Some(id)
			if is_third_party(id)
				&& (legacy.is_none() || matches!(id, UserIdentifier::Email(_))) =>
			self.services
				.threepid
				.user_id_for_identifier(id)
				.await?,

		| _ => {
			let username = extract!(identifier, x in Some(UserIdentifier::Matrix(MatrixUserIdentifier { user: x, .. })))
				.or(legacy)
				.ok_or(err!(Request(Unrecognized("Identifier type not recognized."))))?;

			UserId::parse_with_server_name(username.as_str(), self.services.globals.server_name())
				.map(Some)
				.map_err(|_| err!(Request(InvalidParam("User ID is invalid."))))?
		},
	};

	if named.is_none_or(|named| named.localpart() != user_id.localpart()) {
		return Err!(Request(Forbidden("User ID and access token mismatch.")));
	}

	// A stolen access token must not become an unlimited password oracle.
	let reservation = self
		.services
		.login_ratelimit
		.reserve_uiaa_attempt(user_id, client_ip)?;

	// First try local password hash verification; `None` when the account has
	// no local password to check.
	let verified = self
		.services
		.users
		.password_hash(user_id)
		.await
		.ok()
		.filter(|hash| is_password_hash(hash))
		.map_async(async |hash| {
			self.services
				.users
				.verify_and_upgrade_password(user_id, password, hash)
				.await
				.is_ok()
		})
		.await;

	// Only LDAP-origin accounts fall back to LDAP; others would contact the
	// directory for nothing.
	#[cfg(feature = "ldap")]
	let verified = if verified != Some(true)
		&& self.services.server.config.ldap.enable
		&& self
			.services
			.users
			.origin(user_id)
			.await
			.is_ok_and(|origin| origin == "ldap")
		&& let Ok(Some((user_dn, _is_admin))) = self.services.users.find_ldap_user(user_id).await
	{
		let bound = self
			.services
			.users
			.auth_ldap(&user_dn, password)
			.await
			.is_ok();

		Some(bound)
	} else {
		verified
	};

	// Only the failed-attempt axis, since re-entering a password opens no
	// session; a password checked and refused keeps the reservation.
	if verified != Some(false) {
		self.services
			.login_ratelimit
			.refund_login_attempt(reservation)?;
	}

	Ok(verified == Some(true))
}

#[implement(Service)]
fn set_uiaa_request(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	session: &str,
	request: &CanonicalJsonValue,
	route: TypeId,
) {
	let available = MAX_REQUEST_BYTES
		.saturating_sub(user_id.as_str().len())
		.saturating_sub(device_id.as_str().len())
		.saturating_sub(session.len());

	if !serialized_len(request).is_ok_and(|len| len <= available) {
		return;
	}

	let key = (user_id.to_owned(), device_id.to_owned(), session.to_owned());

	self.userdevicesessionid_uiaarequest
		.lock()
		.expect("locked")
		.insert(key, (route, request.to_owned()));
}

/// Returns the retained body only for the request type that opened the session.
#[implement(Service)]
pub fn get_uiaa_request(
	&self,
	user_id: &UserId,
	device_id: Option<&DeviceId>,
	session: &str,
	route: TypeId,
) -> Option<CanonicalJsonValue> {
	let device_id = device_id.unwrap_or_else(|| EMPTY.into());
	let key = (user_id.to_owned(), device_id.to_owned(), session.to_owned());

	self.userdevicesessionid_uiaarequest
		.lock()
		.expect("locked")
		.get_mut(&key)
		.filter(|(saved, _)| *saved == route)
		.map(|(_, body)| body.clone())
}

#[implement(Service)]
pub fn update_uiaa_session(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	session: &str,
	uiaainfo: Option<&UiaaInfo>,
) {
	let key = (user_id, device_id, session);

	if let Some(uiaainfo) = uiaainfo {
		self.db
			.userdevicesessionid_uiaainfo
			.put(key, Json(uiaainfo));
	} else {
		self.db.userdevicesessionid_uiaainfo.del(key);

		let key = (user_id.to_owned(), device_id.to_owned(), session.to_owned());

		self.userdevicesessionid_uiaarequest
			.lock()
			.expect("locked")
			.remove(&key);
	}
}

#[implement(Service)]
async fn get_uiaa_session(
	&self,
	user_id: &UserId,
	device_id: &DeviceId,
	session: &str,
) -> Result<UiaaInfo> {
	let key = (user_id, device_id, session);

	self.db
		.userdevicesessionid_uiaainfo
		.qry(&key)
		.await
		.deserialized()
		.map_err(|_| err!(Request(Forbidden("UIAA session does not exist."))))
}

#[implement(Service)]
pub async fn get_uiaa_session_by_session_id(
	&self,
	session_id: &str,
) -> Option<(OwnedUserId, OwnedDeviceId, UiaaInfo)> {
	// Iterate over keys only (fastest way without a secondary index)
	let stream = self
		.db
		.userdevicesessionid_uiaainfo
		.keys::<(OwnedUserId, OwnedDeviceId, String)>();

	pin_mut!(stream);
	while let Ok(Some((user_id, device_id, session))) = stream.try_next().await {
		if session == session_id {
			// Found the key, now fetch the actual UiaaInfo
			if let Ok(uiaainfo) = self
				.get_uiaa_session(&user_id, &device_id, session_id)
				.await
			{
				return Some((user_id, device_id, uiaainfo));
			}
		}
	}

	None
}
