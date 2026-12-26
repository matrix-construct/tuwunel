//! Email third-party identifier bindings and verification sessions.
//!
//! The service stores bidirectional email bindings, durable pending proofs,
//! and UIAA ownership claims. Process-local token buckets separately limit
//! verification requests by client address and canonical email.

mod binding;
mod canonical;
mod pending;
pub(crate) mod ratelimit;

use std::{
	collections::HashMap,
	net::IpAddr,
	sync::{Arc, Mutex},
	time::Instant,
};

use ruma::{MilliSecondsSinceUnixEpoch, OwnedDeviceId, OwnedUserId, thirdparty::Medium};
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Result,
	config::IpSource,
	smallstr::SmallString,
	utils::{MutexMap, hash::sha256::Digest},
};
use tuwunel_database::{Database, Map};

/// Public helpers and result types exposed by the threepid service.
///
/// Email canonicalization produces storage keys, while pending outcomes tell
/// callers whether a verification message must be sent. [`is_third_party`]
/// tells an address or a phone number from a user ID.
pub use self::{binding::is_third_party, canonical::canonicalize_email, pending::PendingOutcome};

/// Token-bucket table keyed on a throttle axis: last-refill instant and
/// remaining tokens per key.
pub(crate) type Ratelimiter<K> = Mutex<HashMap<K, (Instant, f64)>>;

/// Stack-string key for the per-address throttle bucket; the modal email
/// canonical address fits inline.
type EmailKey = SmallString<[u8; 48]>;

/// Manages email threepid bindings, verification sessions, and request limits.
///
/// Persistent maps provide lookups from user to email and email to user.
/// In-memory token buckets limit `requestToken` calls by client address and
/// canonical email address.
pub struct Service {
	db: Data,

	/// Held over a session's send, which `pending_mutex` is not, so the session
	/// can still be read and validated meanwhile.
	send_mutex: MutexMap<Digest, ()>,

	pending_mutex: MutexMap<String, ()>,
	claim_mutex: MutexMap<UiaaKey, ()>,

	/// One entry per address in a `bind_unclaimed` call; MAS provisioning, the
	/// admin API and `del_binding` write bindings without it.
	binding_mutex: MutexMap<EmailKey, ()>,

	ip_ratelimiter: Ratelimiter<IpAddr>,
	address_ratelimiter: Ratelimiter<EmailKey>,

	/// Source of the addresses the client-address axis receives; fixed at
	/// startup, since a reload cannot change it.
	ip_source: IpSource,
}

struct Data {
	database: Arc<Database>,
	userid_email: Arc<Map>,
	email_userid: Arc<Map>,
	threepidsid_pending: Arc<Map>,
	userdevicesessionid_threepid: Arc<Map>,
}

/// Stores a UIAA session identifier inline in the common case.
///
/// The 32-byte budget matches identifiers minted by the UIAA service.
/// Longer identifiers spill to the backing allocation without changing their
/// value semantics.
pub type UiaaSessionId = SmallString<[u8; 32]>;

/// Identifies the exact UIAA session that owns a validated threepid.
///
/// Owned components let the durable claim key outlive an individual request.
/// The tuple scopes a claim by user, device, and UIAA session identifier.
pub type UiaaKey = (OwnedUserId, OwnedDeviceId, UiaaSessionId);

/// CBOR value of a `userid_email` row: the per-binding metadata, with the
/// address carried in the composite key.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Binding {
	medium: Medium,
	validated_at: MilliSecondsSinceUnixEpoch,
	added_at: MilliSecondsSinceUnixEpoch,
}

/// Validated third-party identifier consumed from a pending proof.
///
/// Redemption returns the original medium and address stored with the
/// verification session. Owning both values lets the result outlive the
/// pending-row read.
#[derive(Clone, Debug)]
pub struct Association {
	/// Third-party identifier medium that was verified.
	pub medium: Medium,

	/// Address exactly as stored by the verification session.
	pub address: String,

	/// When the address was validated.
	pub validated_at: MilliSecondsSinceUnixEpoch,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let http = &args.server.config.http;

		Ok(Arc::new(Self {
			db: Data {
				database: args.db.clone(),
				userid_email: args.db["userid_email"].clone(),
				email_userid: args.db["email_userid"].clone(),
				threepidsid_pending: args.db["threepidsid_pending"].clone(),
				userdevicesessionid_threepid: args.db["userdevicesessionid_threepid"].clone(),
			},
			send_mutex: MutexMap::new(),
			pending_mutex: MutexMap::new(),
			claim_mutex: MutexMap::new(),
			binding_mutex: MutexMap::new(),
			ip_ratelimiter: Mutex::new(HashMap::new()),
			address_ratelimiter: Mutex::new(HashMap::new()),
			ip_source: http.ip_source.unwrap_or_default(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}
