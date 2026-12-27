//! Persistent email-to-user bindings.
//!
//! Forward rows retain binding metadata for each user, while reverse rows
//! resolve one canonical email to its owner. Streamed listing and point lookup
//! expose the two index directions to account and invitation flows.

use std::collections::BTreeSet;

use futures::{Stream, TryStreamExt};
use ruma::{
	MilliSecondsSinceUnixEpoch, OwnedUserId, UserId,
	api::client::uiaa::UserIdentifier,
	thirdparty::{Medium, ThirdPartyIdentifier, ThirdPartyIdentifierInit},
};
use tuwunel_core::{
	Result, implement,
	result::NotFound,
	utils::{
		IterStream, MutexMapGuard,
		stream::{TryBroadbandExt, TryIgnore, TryReadyExt},
	},
	warn,
};
use tuwunel_database::{Cbor, Deserialized, Ignore, Interfix};

use super::{Binding, EmailKey, canonicalize_email};

#[cfg(test)]
mod tests;

/// Persists a canonical email binding unless another account holds it.
///
/// Returns whether `user_id` now holds the address; an address bound to a
/// different account is left with it. A caller without a proof of its own passes
/// the time of adding for both times. Writers of a binding are serialized per
/// address, so of two concurrent calls for different accounts only the first
/// binds it. Storage and decoding failures from the ownership lookup are
/// propagated.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub async fn bind_unclaimed(
	&self,
	user_id: &UserId,
	email_canon: &str,
	medium: Medium,
	validated_at: MilliSecondsSinceUnixEpoch,
	added_at: MilliSecondsSinceUnixEpoch,
) -> Result<bool> {
	let _binding = self.lock_binding(email_canon).await;

	if self.bound_elsewhere(user_id, email_canon).await? {
		return Ok(false);
	}

	let binding = Binding { medium, validated_at, added_at };

	self.write_binding(user_id, email_canon, binding, None);

	Ok(true)
}

/// Takes the lock for one address's binding.
///
/// A writer holds it from its ownership lookup to its write, so that no other
/// writer changes the owner in between.
#[implement(super::Service)]
async fn lock_binding(&self, email_canon: &str) -> MutexMapGuard<EmailKey, ()> {
	self.binding_mutex
		.lock(&EmailKey::from(email_canon))
		.await
}

/// Makes the account's email addresses exactly those in `desired`.
///
/// An address the account does not list yet is moved off any account that holds
/// it; one it lists already is left alone. Nothing is written when the listing
/// fails. A later storage or decoding failure ends the call with some addresses
/// replaced and others not, and a repeated call finishes the rest.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self, desired),
	fields(
		%user_id,
	),
)]
pub async fn replace_emails(&self, user_id: &UserId, desired: &BTreeSet<String>) -> Result {
	// A listed address that resolves to another account is left there: an
	// administrator's client sends the whole list back with every edit.
	let listed: BTreeSet<String> = self
		.get_bindings_checked(user_id)
		.ready_try_filter_map(|tpid| {
			Ok(tpid
				.medium
				.eq(&Medium::Email)
				.then_some(tpid.address))
		})
		.try_collect()
		.await?;

	listed
		.difference(desired)
		.try_stream()
		.broad_and_then(|address| self.del_binding(user_id, address))
		.try_collect::<()>()
		.await?;

	let now = MilliSecondsSinceUnixEpoch::now();

	desired
		.difference(&listed)
		.try_stream()
		.broad_and_then(|address| self.put_binding(user_id, address, Medium::Email, now, now))
		.try_collect::<()>()
		.await
}

/// Streams the third-party identifiers bound to `user_id` with the failures.
///
/// A caller that writes by what the account lists must tell a row it could not
/// read from one that is not there.
#[implement(super::Service)]
fn get_bindings_checked<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = Result<ThirdPartyIdentifier>> + Send + 'a {
	type KeyVal = ((Ignore, String), Cbor<Binding>);

	self.db
		.userid_email
		.stream_prefix(&(user_id, Interfix))
		.map_ok(|((_, address), Cbor(binding)): KeyVal| {
			ThirdPartyIdentifierInit {
				address,
				medium: binding.medium,
				validated_at: binding.validated_at,
				added_at: binding.added_at,
			}
			.into()
		})
}

/// Binds a canonical email address to an account, moving it off any other.
///
/// The account that held it no longer lists it, and a warning names both. Both
/// index directions change in one write, under the address's lock. Storage and
/// decoding failures from the ownership lookup are propagated, with nothing
/// written.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub async fn put_binding(
	&self,
	user_id: &UserId,
	email_canon: &str,
	medium: Medium,
	validated_at: MilliSecondsSinceUnixEpoch,
	added_at: MilliSecondsSinceUnixEpoch,
) -> Result {
	let _binding = self.lock_binding(email_canon).await;

	let prior = self
		.user_id_for_email(email_canon)
		.await?
		.filter(|prior| prior != user_id);

	if let Some(prior) = &prior {
		warn!(%user_id, %prior, "Moved an email address from the account that held it.");
	}

	let binding = Binding { medium, validated_at, added_at };

	self.write_binding(user_id, email_canon, binding, prior.as_deref());

	Ok(())
}

/// Writes both rows of a binding and drops the previous owner's in one batch.
///
/// The caller holds the address's lock and has looked up who else holds it.
#[implement(super::Service)]
fn write_binding(
	&self,
	user_id: &UserId,
	email_canon: &str,
	binding: Binding,
	prior: Option<&UserId>,
) {
	let mut txn = self.db.database.txn();

	if let Some(prior) = prior {
		txn.del(&self.db.userid_email, (prior, email_canon));
	}

	txn.put(&self.db.userid_email, (user_id, email_canon), Cbor(binding));
	txn.insert_raw(&self.db.email_userid, email_canon, user_id);
	txn.execute();
}

/// Streams all third-party identifiers bound to `user_id`.
///
/// Entries are decoded lazily from the user's forward-index prefix. Storage or
/// decoding failures are skipped, and each yielded identifier owns its data.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub fn get_bindings<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = ThirdPartyIdentifier> + Send + 'a {
	self.get_bindings_checked(user_id).ignore_err()
}

/// Removes a canonical email binding from both index directions.
///
/// The forward row is deleted even when absent, and the reverse row only when
/// it names this user, both in one write under the address's lock. Storage and
/// decoding failures from the ownership lookup are propagated, with nothing
/// written.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub async fn del_binding(&self, user_id: &UserId, email_canon: &str) -> Result {
	let _binding = self.lock_binding(email_canon).await;

	let is_owner = self.is_owner(user_id, email_canon).await?;

	self.erase_binding(user_id, email_canon, is_owner);

	Ok(())
}

/// Removes the address of an account that is being erased.
///
/// The account stops listing the address even when its owner cannot be read.
/// The reverse row then stays, with a warning, since it may be another
/// account's.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub async fn forget_binding(&self, user_id: &UserId, email_canon: &str) {
	let _binding = self.lock_binding(email_canon).await;

	let is_owner = self
		.is_owner(user_id, email_canon)
		.await
		.inspect_err(|error| warn!(%user_id, %error, "An email address was not fully erased."))
		.unwrap_or(false);

	self.erase_binding(user_id, email_canon, is_owner);
}

#[implement(super::Service)]
async fn is_owner(&self, user_id: &UserId, email_canon: &str) -> Result<bool> {
	self.user_id_for_email(email_canon)
		.await
		.map(|bound| bound.is_some_and(|bound| bound == user_id))
}

/// Deletes the rows of a binding in one batch.
///
/// The caller holds the address's lock and has looked up whether the user owns
/// the address; the reverse row of any other owner stays.
#[implement(super::Service)]
fn erase_binding(&self, user_id: &UserId, email_canon: &str, is_owner: bool) {
	let mut txn = self.db.database.txn();

	txn.del(&self.db.userid_email, (user_id, email_canon));

	if is_owner {
		txn.del_raw(&self.db.email_userid, email_canon);
	}

	txn.execute();
}

/// Whether a canonical email address is bound to an account other than this
/// one.
///
/// No binding or a binding to `user_id` returns `false`. Storage and decoding
/// failures from the reverse lookup are propagated.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self),
	fields(
		%user_id,
	),
)]
pub async fn bound_elsewhere(&self, user_id: &UserId, email_canon: &str) -> Result<bool> {
	self.user_id_for_email(email_canon)
		.await
		.map(|bound| bound.is_some_and(|bound| bound != user_id))
}

/// Whether an email address, as given, is bound to `user_id`.
///
/// An address that does not canonicalize was never bound, so it answers
/// `false`. Storage and decoding failures from the reverse lookup are
/// propagated.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self, address),
	fields(
		%user_id,
	),
)]
pub async fn address_bound_to(&self, user_id: &UserId, address: &str) -> Result<bool> {
	let Ok(email_canon) = canonicalize_email(address) else {
		return Ok(false);
	};

	self.is_owner(user_id, &email_canon).await
}

/// Returns the user a third-party identifier stands for.
///
/// Only email addresses are bound here. One that does not canonicalize, a phone
/// number and an identifier of any other kind name nobody. Storage and decoding
/// failures from the lookup are propagated.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn user_id_for_identifier(
	&self,
	identifier: &UserIdentifier,
) -> Result<Option<OwnedUserId>> {
	let Some(email_canon) = identifier
		.as_third_party_id()
		.filter(|(medium, _)| **medium == Medium::Email)
		.and_then(|(_, address)| canonicalize_email(address).ok())
	else {
		return Ok(None);
	};

	self.user_id_for_email(&email_canon).await
}

/// Whether an identifier names a user by an address and not by a user ID.
///
/// A phone number does too, though no account is found by one.
#[must_use]
pub fn is_third_party(identifier: &UserIdentifier) -> bool {
	matches!(identifier.identifier_type(), "m.id.thirdparty" | "m.id.phone")
}

/// Returns the user bound to a canonical email address.
///
/// An absent reverse row returns `None`. Storage and user-ID decoding failures
/// are propagated.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn user_id_for_email(&self, email_canon: &str) -> Result<Option<OwnedUserId>> {
	self.db
		.email_userid
		.get(email_canon)
		.await
		.optional()?
		.map(|handle| handle.deserialized())
		.transpose()
}

/// Tests whether a canonical email address has a readable reverse row.
///
/// Any successful raw lookup returns `true` without decoding the stored user.
/// Absence and all storage failures are both collapsed to `false`.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn address_in_use(&self, email_canon: &str) -> bool {
	self.db
		.email_userid
		.get(email_canon)
		.await
		.is_ok()
}
