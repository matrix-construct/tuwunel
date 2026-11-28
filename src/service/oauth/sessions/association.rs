#[cfg(test)]
mod tests;

use std::{
	collections::BTreeMap,
	time::{Duration, Instant},
};

use ruma::{OwnedUserId, UserId};
use serde_json::{Map as JsonObject, Value};
use tuwunel_core::{
	Error, Result, at, debug,
	either::{Left, Right},
	err, implement,
	itertools::Itertools,
	trace, warn,
};

use super::{Sessions, UserInfo};

/// Approvals awaiting the sign-in each links, by provider.
///
/// Each provider holds at most one approval per user.
#[derive(Default)]
pub(super) struct Pending(BTreeMap<String, Claimants>);

type Claimants = BTreeMap<OwnedUserId, Approval>;
pub type Claims = BTreeMap<String, String>;
type Claiming = JsonObject<String, Value>;

/// The claims a sign-in must present to link a user, and when they were set.
///
/// `recorded` starts the window after which the approval lapses.
struct Approval {
	claims: Claims,
	recorded: Instant,
}

/// Hours an approval waits for a sign-in before it lapses.
///
/// An approval this old no longer matches any sign-in.
pub const PENDING_TTL_HOURS: u64 = 24;

const PENDING_TTL: Duration = Duration::from_hours(PENDING_TTL_HOURS);

/// Approve linking `user_id` to the next sign-in at `idp_id` that presents
/// every one of `claims`.
///
/// An unused approval lapses after [`PENDING_TTL_HOURS`] hours. Returns the
/// claims of the approval it replaces, if that one was still live.
#[implement(Sessions)]
pub fn set_user_association_pending(
	&self,
	idp_id: &str,
	user_id: &UserId,
	claims: Claims,
) -> Option<Claims> {
	self.association_pending
		.lock()
		.expect("locked")
		.insert(idp_id, user_id, claims, Instant::now())
}

/// Take the approval at `idp_id` whose claims `userinfo` presents.
///
/// A match is removed, so each approval links one sign-in. A sign-in matching
/// approvals for more than one user is refused and leaves them in place.
#[implement(Sessions)]
pub fn take_user_association_pending(
	&self,
	idp_id: &str,
	userinfo: &UserInfo,
) -> Result<Option<OwnedUserId>> {
	let claiming = serde_json::to_value(userinfo)
		.expect("Failed to transform user_info into serde_json::Value");

	let claiming = claiming
		.as_object()
		.expect("Failed to interpret user_info as object");

	assert!(
		!claiming.is_empty(),
		"Expecting at least one claim from user_info such as `sub`"
	);

	debug!(?idp_id, ?claiming, "taking pending association");
	self.association_pending
		.lock()
		.expect("locked")
		.take(idp_id, claiming, Instant::now())
}

#[implement(Sessions)]
pub fn remove_provider_associations_pending(&self, idp_id: &str) {
	self.association_pending
		.lock()
		.expect("locked")
		.0
		.remove(idp_id);
}

/// Withdraw `user_id`'s approval at `idp_id`, or at every provider for `None`.
///
/// Returns the number of live approvals withdrawn.
#[implement(Sessions)]
pub fn remove_user_association_pending(&self, user_id: &UserId, idp_id: Option<&str>) -> usize {
	self.association_pending
		.lock()
		.expect("locked")
		.remove(user_id, idp_id, Instant::now())
}

/// Whether `user_id` has a live approval at any provider.
///
/// Checking leaves the approval in place for a later sign-in.
#[implement(Sessions)]
pub fn is_user_association_pending(&self, user_id: &UserId) -> bool {
	self.association_pending
		.lock()
		.expect("locked")
		.contains(user_id, Instant::now())
}

#[implement(Pending)]
fn insert(
	&mut self,
	idp_id: &str,
	user_id: &UserId,
	claims: Claims,
	now: Instant,
) -> Option<Claims> {
	self.0
		.entry(idp_id.into())
		.or_default()
		.insert(user_id.into(), Approval { claims, recorded: now })
		.filter(|replaced| replaced.is_live(now))
		.map(|replaced| replaced.claims)
}

#[implement(Pending)]
fn take(
	&mut self,
	idp_id: &str,
	claiming: &Claiming,
	now: Instant,
) -> Result<Option<OwnedUserId>> {
	let Some(claimants) = self.0.get_mut(idp_id) else {
		return Ok(None);
	};

	claimants.retain(|_, approval| approval.is_live(now));

	let matched = claimants
		.iter()
		.filter(|(user_id, approval)| {
			trace!(?user_id, claims = ?approval.claims, "checking against pending association");
			approval.matches(claiming)
		})
		.map(at!(0))
		.at_most_one()
		.map_err(|candidates| overlapping(idp_id, candidates))?
		.cloned();

	Ok(matched.inspect(|user_id| {
		claimants.remove(user_id);
	}))
}

#[implement(Pending)]
fn remove(&mut self, user_id: &UserId, idp_id: Option<&str>, now: Instant) -> usize {
	let providers = match idp_id {
		| Some(idp_id) => Left(self.0.get_mut(idp_id).into_iter()),
		| None => Right(self.0.values_mut()),
	};

	providers
		.filter_map(|claimants| claimants.remove(user_id))
		.filter(|approval| approval.is_live(now))
		.count()
}

#[implement(Pending)]
fn contains(&self, user_id: &UserId, now: Instant) -> bool {
	self.0
		.values()
		.filter_map(|claimants| claimants.get(user_id))
		.any(|approval| approval.is_live(now))
}

#[implement(Approval)]
fn is_live(&self, now: Instant) -> bool {
	now.saturating_duration_since(self.recorded)
		.lt(&PENDING_TTL)
}

#[implement(Approval)]
fn matches(&self, claiming: &Claiming) -> bool {
	assert!(
		!self.claims.is_empty(),
		"Must not match empty set of claims; should not exist in association_pending."
	);

	self.claims.iter().all(|(claim, value)| {
		claiming
			.get(claim)
			.and_then(Value::as_str)
			.eq(&Some(value.as_str()))
	})
}

fn overlapping<'a, Candidates>(idp_id: &str, candidates: Candidates) -> Error
where
	Candidates: IntoIterator<Item = &'a OwnedUserId>,
{
	warn!(
		%idp_id,
		candidates = %candidates.into_iter().join(", "),
		"Refused a sign-in matching pending associations for several users."
	);

	err!(Request(Forbidden(
		"This sign-in matches more than one pending association; ask an administrator to \
		 resolve it."
	)))
}
