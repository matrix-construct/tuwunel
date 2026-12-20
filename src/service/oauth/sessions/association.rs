#[cfg(test)]
mod tests;

use std::{
	collections::BTreeMap,
	time::{Duration, Instant},
};

use futures::Stream;
use ruma::{OwnedUserId, UserId};
use serde_json::{Map as JsonObject, Value};
use tuwunel_core::{
	Error, Result, at, debug,
	either::{Left, Right},
	err, implement,
	itertools::Itertools,
	result::NotFound,
	trace,
	utils::stream::{ReadyExt, WidebandExt},
	warn,
};

use super::{Provider, Session, SessionId, Sessions, UserInfo, session_unique_id};
use crate::oauth::unique_id_sub;

/// Approvals awaiting the sign-in each links, by provider.
///
/// Each provider holds at most one approval per user.
#[derive(Default)]
pub(super) struct Pending(BTreeMap<String, Claimants>);

type Claimants = BTreeMap<OwnedUserId, Approval>;
pub type Claims = BTreeMap<String, String>;
type Claiming = JsonObject<String, Value>;

/// An identity linked to an account.
///
/// The link index names `session` under `unique_id`, and `user_id` is the
/// account that session holds, where each of the identity's sign-ins lands.
pub struct Linked {
	/// The identity's key in the link index.
	pub unique_id: String,

	/// The account the link names.
	pub user_id: OwnedUserId,

	/// The identity's session, as its last sign-in stored it.
	pub session: Session,
}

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

/// Take the approval at `provider` whose claims `userinfo` presents.
///
/// The approval a sign-in uses is removed, so each one links a single sign-in.
/// A sign-in matching approvals for more than one user is refused, as is one
/// whose sole match names an `email` the provider does not vouch for, and a
/// refusal leaves every live approval in place.
#[implement(Sessions)]
pub fn take_user_association_pending(
	&self,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Result<Option<OwnedUserId>> {
	let idp_id = provider.id();
	let vouched = userinfo
		.verified_email(provider.trusted)
		.is_some();

	let claiming = claiming_of(userinfo);

	assert!(
		!claiming.is_empty(),
		"Expecting at least one claim from user_info such as `sub`"
	);

	debug!(?idp_id, ?claiming, vouched, "taking pending association");
	self.association_pending
		.lock()
		.expect("locked")
		.take(idp_id, &claiming, vouched, Instant::now())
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

/// The identity `sub` names at `provider`, while it is linked to an account.
///
/// The identity is found by its key in the link index, the same read that
/// decides each of its sign-ins, so a link that cannot be read is an error.
#[implement(Sessions)]
#[tracing::instrument(level = "debug", skip(self, provider))]
pub async fn linked_identity(&self, provider: &Provider, sub: &str) -> Result<Option<Linked>> {
	let unique_id = unique_id_sub((provider, sub))?;
	let session = self
		.get_by_unique_id(&unique_id)
		.await
		.optional()?;

	let identity = session.and_then(|session| linked(unique_id, session));

	Ok(identity)
}

/// Stream the linked identities whose last sign-in, as stored, presented every
/// one of `claims`.
///
/// A claim changed at the provider since that sign-in goes unseen, so the
/// matches can only inform. An identity whose link cannot be read is skipped
/// with a warning rather than ending the stream.
#[implement(Sessions)]
pub fn linked_claimants<'a>(
	&'a self,
	provider: &'a Provider,
	claims: &'a Claims,
) -> impl Stream<Item = Linked> + Send + 'a {
	let claimed = move |session: &Session| {
		let presented = |userinfo: &UserInfo| presents(&claiming_of(userinfo), claims);

		session.user_id.is_some() && session.user_info.as_ref().is_some_and(presented)
	};

	self.stream()
		.ready_filter(claimed)
		.wide_filter_map(|session| self.linked_session(provider, session))
}

/// The session's identity, while that identity's link still names the session.
///
/// A sign-in that replaced the session left it behind, and the link names the
/// replacement, which the scan meets on its own. A link that cannot be read is
/// skipped with a warning naming the session.
#[implement(Sessions)]
#[tracing::instrument(level = "trace", skip_all)]
async fn linked_session(&self, provider: &Provider, session: Session) -> Option<Linked> {
	let (unique_id, current) = self
		.session_link(provider, &session)
		.await
		.inspect_err(|error| {
			warn!(
				sess_id = ?session.sess_id,
				%error,
				"Skipping an identity whose link cannot be read."
			);
		})
		.ok()?;

	let named = session.sess_id.is_some() && current == session.sess_id;

	named
		.then(|| linked(unique_id, session))
		.flatten()
}

/// The session's identity key, and the session its link names.
#[implement(Sessions)]
async fn session_link(
	&self,
	provider: &Provider,
	session: &Session,
) -> Result<(String, Option<SessionId>)> {
	let unique_id = session_unique_id((provider, session))?;
	let current = self
		.get_sess_id_by_unique_id(&unique_id)
		.await
		.optional()?;

	Ok((unique_id, current))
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

/// Take the one live approval at `idp_id` that `claiming` presents.
///
/// `vouched` says whether the provider vouches for the sign-in's `email`. A
/// refusal leaves every live approval in place.
#[implement(Pending)]
fn take(
	&mut self,
	idp_id: &str,
	claiming: &Claiming,
	vouched: bool,
	now: Instant,
) -> Result<Option<OwnedUserId>> {
	let Some(claimants) = self.0.get_mut(idp_id) else {
		return Ok(None);
	};

	claimants.retain(|_, approval| approval.is_live(now));

	let Some((user_id, approval)) = claimants
		.iter()
		.filter(|(user_id, approval)| {
			trace!(?user_id, claims = ?approval.claims, "checking against pending association");
			approval.matches(claiming)
		})
		.at_most_one()
		.map_err(|candidates| overlapping(idp_id, candidates.map(at!(0))))?
	else {
		return Ok(None);
	};

	if !approval.usable(vouched) {
		return Err(unvouched(idp_id, user_id));
	}

	let user_id = user_id.clone();

	claimants.remove(&user_id);

	Ok(Some(user_id))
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

	presents(claiming, &self.claims)
}

/// Whether a sign-in presenting this approval may use it.
///
/// An approval naming `email` needs the provider to vouch for the address.
#[implement(Approval)]
fn usable(&self, vouched: bool) -> bool { vouched || !self.claims.contains_key("email") }

fn linked(unique_id: String, session: Session) -> Option<Linked> {
	let user_id = session.user_id.clone()?;

	Some(Linked { unique_id, user_id, session })
}

fn claiming_of(userinfo: &UserInfo) -> Claiming {
	let Value::Object(claiming) = serde_json::to_value(userinfo)
		.expect("Failed to transform user_info into serde_json::Value")
	else {
		panic!("Failed to interpret user_info as object");
	};

	claiming
}

/// Whether `claiming` presents each of `claims` as a string equal to its value.
///
/// A claim presented as anything but a string never matches, which is why an
/// approval may name string claims only.
fn presents(claiming: &Claiming, claims: &Claims) -> bool {
	claims.iter().all(|(claim, value)| {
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

fn unvouched(idp_id: &str, user_id: &UserId) -> Error {
	warn!(
		%idp_id,
		%user_id,
		"Refused a sign-in matching a pending association by an email address its provider \
		 does not vouch for."
	);

	err!(Request(Forbidden(
		"This sign-in matches a pending association by an email address the provider has not \
		 verified; verify it with the provider and try again."
	)))
}
