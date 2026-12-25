//! Durable email-verification proofs and UIAA ownership claims.
//!
//! Pending rows bind a client secret, token, address, expiry, and use state to
//! a deterministic session identifier. Keyed in-memory locks serialize local
//! updates while database transactions keep claim indexes aligned with proof
//! state.

use std::time::{Duration, SystemTime};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64encode};
use ruma::{MilliSecondsSinceUnixEpoch, thirdparty::Medium};
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayString,
	implement,
	result::NotFound,
	smallstr::SmallString,
	utils::{
		MutexMapGuard,
		hash::sha256::{self, Digest},
		rand::string_array,
		time::{deadline_has_passed, timepoint_from_now},
	},
};
use tuwunel_database::{Cbor, Deserialized};

use super::{Association, UiaaKey};

type ClaimSid = SmallString<[u8; 43]>;

/// Single-use token of a verification message.
///
/// Every minted token fills it, so its capacity is also its length.
type Token = ArrayString<TOKEN_LENGTH>;

/// Characters minted for the single-use, server-private validation token.
const TOKEN_LENGTH: usize = 48;

/// Failed-validation ceiling: the session self-destructs once this many wrong
/// submissions have been counted, so the Nth burns and N-1 are tolerated. Caps
/// token brute-force (mirrors the device-grant ceiling).
const MAX_VERIFY_ATTEMPTS: u32 = 5;

/// Persistence lifetime shared by UIAA sessions and their threepid claims.
const UIAA_SESSION_TTL: Duration = Duration::from_hours(24);

/// Single-use state of a validated pending session.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
enum PendingUse {
	#[default]
	Available,
	Claimed(Box<UiaaKey>),
	Spent,
}

/// Stored state for a pending third-party identifier validation.
///
/// The `expires_at` timestamp is enforced lazily when operations read the row.
/// Expiry-aware mutating operations delete an expired row, but unaccessed rows
/// and non-consuming [`super::Service::session_validated`] checks do not
/// self-reap it.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pending {
	client_secret: String,
	medium: Medium,
	address: String,
	token: Token,
	send_attempt: u64,
	attempts: u32,
	validated_at: Option<SystemTime>,
	expires_at: Option<SystemTime>,
	#[serde(default)]
	use_state: PendingUse,

	/// Set until the mail relay takes the message carrying the token.
	#[serde(default)]
	unsent: bool,
}

/// Outcome of creating or reusing a pending verification session.
///
/// The session identifier is always returned to the client. A token is present
/// only when the caller must send a verification message, which
/// `Service::mark_sent` then records as sent.
#[derive(Clone, Debug)]
pub struct PendingOutcome {
	/// Deterministic identifier of the pending verification session.
	pub sid: String,

	/// Token to deliver, or `None` when its message was already sent.
	pub token_to_send: Option<Token>,
}

/// Lets one request at a time send for a session.
///
/// A repeated attempt waits for the outcome of the one before it, so it neither
/// sends the message twice nor reports a send that then fails. The caller takes
/// this before it opens the session and holds it until the message is sent.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn lock_send(
	&self,
	client_secret: &str,
	medium: &Medium,
	address: &str,
) -> MutexMapGuard<Digest, ()> {
	self.send_mutex
		.lock(&digest(medium, address, client_secret))
		.await
}

/// Opens or reuses a pending verification for one request identity.
///
/// The session identifier is derived from the medium, address, and client
/// secret. An attempt no greater than the live session's last one answers that
/// session whatever became of it, handing its token back only while no message
/// carried it. A greater attempt replaces an unused proof and restarts its
/// expiry.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, client_secret))]
pub async fn create_or_reuse_pending(
	&self,
	client_secret: &str,
	medium: Medium,
	address: &str,
	send_attempt: u64,
	ttl: Duration,
) -> Result<PendingOutcome> {
	let sid = derive_sid(&medium, address, client_secret);
	let _pending_lock = self.pending_mutex.lock(&sid).await;

	match self.get_pending(&sid).await {
		| Err(error) if error.is_not_found() => (),
		| Err(error) => return Err(error),
		| Ok(existing) if expired(&existing) => {
			self.delete_pending_state(&sid, &existing).await?;
		},
		| Ok(existing) if send_attempt <= existing.send_attempt => {
			let token_to_send = existing.unsent.then_some(existing.token);

			return Ok(PendingOutcome { sid, token_to_send });
		},
		| Ok(existing) if !matches!(existing.use_state, PendingUse::Available) => {
			return Err!(Request(ThreepidAuthFailed(
				"The verification session has already been used"
			)));
		},
		| Ok(_) => (),
	}

	let token = string_array::<TOKEN_LENGTH>();
	let expires_at = Some(timepoint_from_now(ttl)?);
	let pending = Pending {
		client_secret: client_secret.to_owned(),
		medium,
		address: address.to_owned(),
		token,
		send_attempt,
		attempts: 0,
		validated_at: None,
		expires_at,
		use_state: PendingUse::Available,
		unsent: true,
	};

	self.persist_pending(&sid, &pending);

	Ok(PendingOutcome { sid, token_to_send: Some(token) })
}

/// Records that the relay took the message carrying a session's token.
///
/// Until then the same attempt hands the token out again, also when the send
/// was cut off before it could report. A session that is gone or has moved on
/// to another token is left alone.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, token))]
pub async fn mark_sent(&self, sid: &str, token: &str) -> Result {
	let _pending_lock = self.pending_mutex.lock(sid).await;
	let Some(pending) = self.get_pending(sid).await.optional()? else {
		return Ok(());
	};

	if pending.unsent && ct_eq(&pending.token, token) {
		self.persist_pending(sid, &Pending { unsent: false, ..pending });
	}

	Ok(())
}

/// Validates a submitted secret and token against a pending session.
///
/// Each mismatch increments the durable attempt count, and the fifth mismatch
/// deletes the session. Failure responses avoid distinguishing the secret from
/// the token, while expired and already-used sessions remain separate errors.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, client_secret, token))]
pub async fn validate_pending_token(
	&self,
	sid: &str,
	client_secret: &str,
	token: &str,
) -> Result<()> {
	let _pending_lock = self.pending_mutex.lock(sid).await;
	let pending = self.get_pending(sid).await?;

	if expired(&pending) {
		self.delete_pending_state(sid, &pending).await?;

		return Err!(Request(NotFound("The verification session has expired")));
	}

	if !matches!(pending.use_state, PendingUse::Available) {
		return Err!(Request(ThreepidAuthFailed(
			"The verification session has already been used"
		)));
	}

	if pending.validated_at.is_some() {
		return Err!(Request(ThreepidAuthFailed(
			"The verification session has already been validated"
		)));
	}

	let secret_ok = ct_eq(&pending.client_secret, client_secret);
	let token_ok = ct_eq(&pending.token, token);

	if !secret_ok || !token_ok {
		let attempts = pending.attempts.saturating_add(1);
		match attempts >= MAX_VERIFY_ATTEMPTS {
			| true => self.delete_pending_state(sid, &pending).await?,
			| false => self.persist_pending(sid, &Pending { attempts, ..pending }),
		}

		return Err!(Request(ThreepidAuthFailed("Invalid verification token")));
	}

	// The token came back, so its message arrived whatever the relay answered.
	let validated_at = Some(SystemTime::now());

	self.persist_pending(sid, &Pending { validated_at, unsent: false, ..pending });

	Ok(())
}

/// Exclusively claim a validated pending session for one UIAA transaction.
///
/// Invalid or unavailable proofs return `false`; storage and decoding failures
/// remain errors so registration cannot silently continue through them.
/// Repeating the same claim is accepted, while a different owner or existing
/// session for that claim is rejected.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, client_secret, claim))]
pub async fn claim_validated(
	&self,
	sid: &str,
	client_secret: &str,
	claim: UiaaKey,
) -> Result<bool> {
	let _pending_lock = self.pending_mutex.lock(sid).await;
	let pending = match self.get_pending(sid).await {
		| Ok(pending) => pending,
		| Err(error) if error.is_not_found() => return Ok(false),
		| Err(error) => return Err(error),
	};

	if expired(&pending) {
		self.delete_pending_state(sid, &pending).await?;

		return Ok(false);
	}

	if !ct_eq(&pending.client_secret, client_secret) {
		return Ok(false);
	}

	if pending.validated_at.is_none() {
		return Ok(false);
	}

	match &pending.use_state {
		| PendingUse::Available => (),
		| PendingUse::Claimed(owner) if owner.as_ref() == &claim => (),
		| PendingUse::Claimed(_) | PendingUse::Spent => return Ok(false),
	}

	let _claim_lock = self.claim_mutex.lock(&claim).await;

	if self
		.claim_sid(&claim)
		.await?
		.is_some_and(|claimed_sid| claimed_sid != sid)
	{
		return Ok(false);
	}

	let expires_at = Some(timepoint_from_now(UIAA_SESSION_TTL)?).max(pending.expires_at);
	let mut txn = self.db.database.txn();

	txn.put_raw(&self.db.userdevicesessionid_threepid, &claim, sid);

	let pending = Pending {
		expires_at,
		use_state: PendingUse::Claimed(Box::new(claim)),
		..pending
	};

	txn.raw_put(&self.db.threepidsid_pending, sid, Cbor(&pending));
	txn.execute();

	Ok(true)
}

/// Refresh a claim that is still owned by one UIAA transaction.
///
/// Rewriting both rows keeps their persistence lifetime aligned with later
/// successful stages that refresh the owning UIAA session.
/// Missing, expired, or inconsistent rows return `false` after stale indexes
/// are removed where possible.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, claim))]
pub async fn refresh_claim(&self, claim: &UiaaKey) -> Result<bool> {
	let Some(sid) = self.claim_sid(claim).await? else {
		return Ok(false);
	};

	let _pending_lock = self.pending_mutex.lock(sid.as_str()).await;
	let _claim_lock = self.claim_mutex.lock(claim).await;

	if self.claim_sid(claim).await?.as_deref() != Some(sid.as_str()) {
		return Ok(false);
	}

	let pending = match self.get_pending(&sid).await {
		| Ok(pending) => pending,
		| Err(error) if error.is_missing() => {
			self.delete_claim_index(claim);

			return Ok(false);
		},
		| Err(error) => return Err(error),
	};

	if expired(&pending) {
		self.delete_pending_rows(&sid, Some(claim));

		return Ok(false);
	}

	if !matches!(&pending.use_state, PendingUse::Claimed(owner) if owner.as_ref() == claim) {
		self.delete_claim_index(claim);

		return Ok(false);
	}

	let expires_at = Some(timepoint_from_now(UIAA_SESSION_TTL)?).max(pending.expires_at);
	let pending = Pending { expires_at, ..pending };
	let mut txn = self.db.database.txn();

	txn.raw_put(&self.db.threepidsid_pending, &sid, Cbor(&pending));
	txn.put_raw(&self.db.userdevicesessionid_threepid, claim, &sid);
	txn.execute();

	Ok(true)
}

/// Spends the validated threepid owned by one UIAA transaction.
///
/// Redemption atomically records the pending proof as spent and removes the
/// claim index, so retries cannot yield the association again.
/// Expired, missing, changed, or differently owned claims return an error.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, claim))]
pub async fn redeem_claim(&self, claim: &UiaaKey) -> Result<Association> {
	let sid = self
		.db
		.userdevicesessionid_threepid
		.qry(claim)
		.await
		.deserialized::<ClaimSid>()?;

	let _pending_lock = self.pending_mutex.lock(sid.as_str()).await;
	let _claim_lock = self.claim_mutex.lock(claim).await;
	let current_sid = self
		.db
		.userdevicesessionid_threepid
		.qry(claim)
		.await
		.deserialized::<ClaimSid>()?;

	if current_sid != sid {
		return Err!(Request(ThreepidAuthFailed("The verification session claim has changed")));
	}

	let pending = match self.get_pending(&sid).await {
		| Ok(pending) => pending,
		| Err(error) if error.is_missing() => {
			self.delete_claim_index(claim);

			return Err(error);
		},
		| Err(error) => return Err(error),
	};

	if expired(&pending) {
		self.delete_pending_rows(&sid, Some(claim));

		return Err!(Request(NotFound("The verification session has expired")));
	}

	if !matches!(&pending.use_state, PendingUse::Claimed(owner) if owner.as_ref() == claim) {
		self.delete_claim_index(claim);

		return Err!(Request(ThreepidAuthFailed(
			"The verification session is not owned by this transaction"
		)));
	}

	let pending = Pending { use_state: PendingUse::Spent, ..pending };
	let mut txn = self.db.database.txn();

	txn.raw_put(&self.db.threepidsid_pending, &sid, Cbor(&pending));
	txn.del(&self.db.userdevicesessionid_threepid, claim);
	txn.execute();

	Ok(association(pending))
}

/// The association a validated session proved.
///
/// Redemption takes only validated sessions, so the time is always there.
fn association(Pending { medium, address, validated_at, .. }: Pending) -> Association {
	let validated_at = validated_at
		.and_then(MilliSecondsSinceUnixEpoch::from_system_time)
		.unwrap_or_else(MilliSecondsSinceUnixEpoch::now);

	Association { medium, address, validated_at }
}

/// Spends an unclaimed validated session directly, returning its association.
///
/// The pending row remains as a spent tombstone so replayed requests fail closed
/// instead of reusing a previously accepted proof. An expiry-aware later
/// operation removes the tombstone after observing expiry; passage of time alone
/// does not delete it.
/// Claimed sessions must instead be consumed through `Service::redeem_claim`.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, client_secret))]
pub async fn redeem_validated(&self, sid: &str, client_secret: &str) -> Result<Association> {
	let _pending_lock = self.pending_mutex.lock(sid).await;
	let pending = self.get_pending(sid).await?;

	if expired(&pending) {
		self.delete_pending_state(sid, &pending).await?;

		return Err!(Request(NotFound("The verification session has expired")));
	}

	if !ct_eq(&pending.client_secret, client_secret) {
		return Err!(Request(ThreepidAuthFailed("Client secret does not match")));
	}

	if pending.validated_at.is_none() {
		return Err!(Request(ThreepidAuthFailed("The address has not been validated")));
	}

	if !matches!(pending.use_state, PendingUse::Available) {
		return Err!(Request(ThreepidAuthFailed(
			"The verification session has already been used"
		)));
	}

	let pending = Pending { use_state: PendingUse::Spent, ..pending };

	self.persist_pending(sid, &pending);

	Ok(association(pending))
}

/// Reports whether an unclaimed pending session is ready for UIAA.
///
/// This non-consuming gate maps wrong secrets, expired or unknown sessions,
/// spent proofs, and storage failures to `false`, revealing no extra liveness.
/// It does not refresh, claim, redeem, or delete the pending row.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, client_secret))]
pub async fn session_validated(&self, sid: &str, client_secret: &str) -> bool {
	let Ok(pending) = self.get_pending(sid).await else {
		return false;
	};

	!expired(&pending)
		&& ct_eq(&pending.client_secret, client_secret)
		&& pending.validated_at.is_some()
		&& matches!(pending.use_state, PendingUse::Available)
}

#[implement(super::Service)]
fn persist_pending(&self, sid: &str, pending: &Pending) {
	self.db
		.threepidsid_pending
		.raw_put(sid, Cbor(pending));
}

#[implement(super::Service)]
async fn delete_pending_state(&self, sid: &str, pending: &Pending) -> Result<()> {
	let PendingUse::Claimed(claim) = &pending.use_state else {
		self.delete_pending_rows(sid, None);

		return Ok(());
	};

	let claim = claim.as_ref();
	let _claim_lock = self.claim_mutex.lock(claim).await;
	let claim = self
		.claim_sid(claim)
		.await?
		.as_deref()
		.is_some_and(|claimed_sid| claimed_sid == sid)
		.then_some(claim);

	self.delete_pending_rows(sid, claim);

	Ok(())
}

#[implement(super::Service)]
fn delete_pending_rows(&self, sid: &str, claim: Option<&UiaaKey>) {
	let mut txn = self.db.database.txn();
	txn.del_raw(&self.db.threepidsid_pending, sid);

	if let Some(claim) = claim {
		txn.del(&self.db.userdevicesessionid_threepid, claim);
	}

	txn.execute();
}

#[implement(super::Service)]
fn delete_claim_index(&self, claim: &UiaaKey) { self.db.userdevicesessionid_threepid.del(claim); }

#[implement(super::Service)]
async fn claim_sid(&self, claim: &UiaaKey) -> Result<Option<ClaimSid>> {
	self.db
		.userdevicesessionid_threepid
		.qry(claim)
		.await
		.deserialized::<ClaimSid>()
		.optional()
}

#[implement(super::Service)]
async fn get_pending(&self, sid: &str) -> Result<Pending> {
	self.db
		.threepidsid_pending
		.get(sid)
		.await
		.deserialized::<Cbor<_>>()
		.map(|Cbor(pending)| pending)
}

/// Deterministic session id binding the request identity to one storage key.
fn derive_sid(medium: &Medium, address: &str, client_secret: &str) -> String {
	b64encode.encode(digest(medium, address, client_secret))
}

fn digest(medium: &Medium, address: &str, client_secret: &str) -> Digest {
	let parts = [medium.as_str().as_bytes(), address.as_bytes(), client_secret.as_bytes()];

	sha256::delimited(parts.into_iter())
}

fn expired(pending: &Pending) -> bool { deadline_has_passed(pending.expires_at) }

fn ct_eq(a: &str, b: &str) -> bool { verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok() }

#[cfg(test)]
mod tests {
	use std::time::{Duration, SystemTime};

	use ruma::{api::error::ErrorKind, device_id, thirdparty::Medium, user_id};
	use serde::Serialize;
	use tuwunel_core::{Result, config::Figment};
	use tuwunel_database::{Cbor, deserialize_from_slice, serialize_to_vec};

	use super::{Pending, PendingOutcome, PendingUse, Token};
	use crate::{test_utils::fixture, threepid::Service};

	const SECRET: &str = "pending-secret";

	#[derive(Serialize)]
	struct LegacyPending {
		client_secret: String,
		medium: Medium,
		address: String,
		token: String,
		send_attempt: u64,
		attempts: u32,
		validated_at: Option<SystemTime>,
		expires_at: Option<SystemTime>,
	}

	fn pending(use_state: PendingUse) -> Pending {
		Pending {
			client_secret: "secret".into(),
			medium: Medium::Email,
			address: "user@example.com".into(),
			token: Token::from("token").expect("a short token"),
			send_attempt: 1,
			attempts: 0,
			validated_at: None,
			expires_at: None,
			use_state,
			unsent: true,
		}
	}

	fn round_trip(pending: Pending) -> Pending {
		let encoded = serialize_to_vec(Cbor(pending)).expect("pending row should serialize");
		let Cbor(pending): Cbor<Pending> =
			deserialize_from_slice(&encoded).expect("pending row should deserialize");

		pending
	}

	/// A send that reported nothing, failed or cut off, leaves the token to be
	/// sent again.
	///
	/// Only a report for the session's current token stops that, so a late report
	/// for an earlier attempt's token does not.
	#[tokio::test]
	async fn an_unsent_token_is_handed_out_again() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else {
			return Ok(());
		};

		let threepid = &fixture.services.threepid;
		let (sid, first) = issued(threepid, 1).await?;

		let (same_sid, repeated) = issued(threepid, 1).await?;

		assert_eq!(same_sid, sid);
		assert_eq!(repeated, first);

		let (_, second) = issued(threepid, 2).await?;

		assert_ne!(second, first);
		threepid.mark_sent(&sid, &first).await?;

		let (_, repeated) = issued(threepid, 2).await?;

		assert_eq!(repeated, second);

		threepid.mark_sent(&sid, &second).await?;
		assert_eq!(request(threepid, 2).await?.token_to_send, None);
		assert_eq!(request(threepid, 1).await?.token_to_send, None);

		threepid
			.mark_sent("no-such-session", &second)
			.await
	}

	async fn issued(threepid: &Service, send_attempt: u64) -> Result<(String, Token)> {
		request(threepid, send_attempt)
			.await
			.map(|PendingOutcome { sid, token_to_send }| {
				(sid, token_to_send.expect("the attempt hands out a token"))
			})
	}

	async fn request(threepid: &Service, send_attempt: u64) -> Result<PendingOutcome> {
		threepid
			.create_or_reuse_pending(
				SECRET,
				Medium::Email,
				"user@example.com",
				send_attempt,
				Duration::from_mins(5),
			)
			.await
	}

	/// The same attempt answers its session whatever became of it, and changes
	/// nothing.
	///
	/// A greater attempt replaces a session whose proof is unused, and is refused
	/// once the proof was redeemed.
	#[tokio::test]
	async fn a_repeated_attempt_leaves_its_session_alone() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else {
			return Ok(());
		};

		let threepid = &fixture.services.threepid;
		let (sid, token) = issued(threepid, 1).await?;

		// The relay never reported, yet the link was opened.
		threepid
			.validate_pending_token(&sid, SECRET, &token)
			.await?;

		assert_eq!(request(threepid, 1).await?.token_to_send, None);
		assert!(threepid.session_validated(&sid, SECRET).await);

		let (_, token) = issued(threepid, 2).await?;

		assert!(!threepid.session_validated(&sid, SECRET).await);
		threepid
			.validate_pending_token(&sid, SECRET, &token)
			.await?;

		threepid.redeem_validated(&sid, SECRET).await?;

		let spent = request(threepid, 2).await?;

		assert_eq!(spent.sid, sid);
		assert_eq!(spent.token_to_send, None);

		let replayed = threepid.redeem_validated(&sid, SECRET).await;
		let refused = request(threepid, 3).await;

		assert_eq!(replayed.unwrap_err().kind(), ErrorKind::ThreepidAuthFailed);
		assert_eq!(refused.unwrap_err().kind(), ErrorKind::ThreepidAuthFailed);

		Ok(())
	}

	#[test]
	fn legacy_pending_defaults_to_available_and_sent() {
		let legacy = LegacyPending {
			client_secret: "secret".into(),
			medium: Medium::Email,
			address: "user@example.com".into(),
			token: "token".into(),
			send_attempt: 1,
			attempts: 0,
			validated_at: None,
			expires_at: None,
		};

		let encoded =
			serialize_to_vec(Cbor(legacy)).expect("legacy pending row should serialize");

		let Cbor(pending): Cbor<Pending> =
			deserialize_from_slice(&encoded).expect("legacy pending row should deserialize");

		assert_eq!(pending.use_state, PendingUse::Available);
		assert!(!pending.unsent);
	}

	#[test]
	fn claimed_pending_round_trip_preserves_exact_key() {
		let claim = (
			user_id!("@owner:example.org").to_owned(),
			device_id!("DEVICE").to_owned(),
			"0123456789abcdefghijklmnopqrstuv".into(),
		);
		let pending = round_trip(pending(PendingUse::Claimed(Box::new(claim.clone()))));

		assert_eq!(pending.use_state, PendingUse::Claimed(Box::new(claim)));
	}

	#[test]
	fn spent_pending_round_trip_preserves_tombstone() {
		let pending = round_trip(pending(PendingUse::Spent));

		assert_eq!(pending.use_state, PendingUse::Spent);
	}
}
