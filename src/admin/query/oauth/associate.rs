use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::{OwnedUserId, UserId};
use tuwunel_core::{
	Err, Result, apply, err, implement,
	itertools::Itertools,
	utils::{BoolExt, OptionExt, stream::WidebandExt},
};
use tuwunel_service::oauth::{
	Provider, Session, UserInfo,
	sessions::association::{Claims, Linked, PENDING_TTL_HOURS},
};

use crate::admin_command;

#[admin_command]
pub(super) async fn oauth_associate(
	&self,
	provider: String,
	user_id: OwnedUserId,
	claim: Vec<String>,
	force: bool,
) -> Result {
	if !self.services.globals.user_is_local(&user_id) {
		return Err!(Request(NotFound("User {user_id:?} does not belong to this server.")));
	}

	if !self.services.users.exists(&user_id).await {
		return Err!(Request(NotFound("User {user_id:?} is not registered")));
	}

	if self
		.services
		.users
		.is_active_local(&user_id)
		.await
		.is_false()
	{
		return Err!(
			"User {user_id} is deactivated or was created without a password, so a provider \
			 sign-in to it would be refused. If it was deactivated, run `users reactivate \
			 {user_id}` first."
		);
	}

	let provider = self
		.services
		.oauth
		.providers
		.get(&provider)
		.await?;

	let claim = claim
		.iter()
		.map(|kv| {
			let (key, val) = kv
				.split_once('=')
				.ok_or_else(|| err!("Missing '=' in --claim {kv}=???"))?;

			match (key, val) {
				| ("", _) | (_, "") => Err!("Missing key or value in --claim=key=value argument"),
				| _ if !UserInfo::STRING_CLAIMS.contains(&key) => Err!(
					"An approval matches only string claims, so {key:?} could never match; the \
					 accepted claims are {}.",
					UserInfo::STRING_CLAIMS.join(", ")
				),
				| _ => Ok((key, val)),
			}
		})
		.map_ok(apply!(2, ToOwned::to_owned))
		.collect::<Result<Claims>>()?;

	let id = provider.id();
	let sub = claim.get("sub");
	let named = sub.is_some();
	let linked = sub
		.try_map_async(|sub| {
			self.services
				.oauth
				.sessions
				.linked_identity(&provider, sub)
		})
		.map_ok(Option::flatten)
		.await?;

	if let Some(linked) = &linked
		&& linked.user_id == user_id
	{
		return writeln!(
			self,
			"The identity these claims name on provider {id} is already linked to {user_id}, so \
			 its sign-in lands there; no approval was added."
		)
		.await;
	}

	if let Some(Linked { user_id: from, session, .. }) = &linked
		&& !force
	{
		let state = self.account_state(from).await;
		let sess_id = sess_id(session);

		return Err!(
			"The identity these claims name on provider {id} is linked to {from} ({state}, \
			 session {sess_id}), so its sign-in lands there and never reaches an approval. \
			 Re-run with --force to unlink it, or run `query oauth delete {sess_id} --force` \
			 first."
		);
	}

	if !named {
		self.linked_claimants(&provider, &claim, &user_id)
			.await?;
	}

	let vouching = match (claim.contains_key("email"), provider.trusted) {
		| (false, _) => "",
		| (true, true) =>
			" The approval can be used unless the provider reports the email address unverified.",
		| (true, false) =>
			" The approval can be used only when the provider reports the email address verified.",
	};

	let identity = match named {
		| true => "",
		| false =>
			" Without a sub claim, any unlinked identity at that provider presenting these \
			 claims can use the approval. Linked identities are found by the claims they last \
			 signed in with, so one whose claims changed since, or one adopted from another \
			 server, is not reported.",
	};

	let replaced = self
		.services
		.oauth
		.sessions
		.set_user_association_pending(id, &user_id, claim)
		.map_or("added", |_| "replaced");

	match &linked {
		| Some(linked) =>
			self.unlink_identity(&user_id, id, replaced, linked)
				.await?,
		| None =>
			write!(self, "Pending association {replaced} for {user_id} on provider {id}").await?,
	}

	writeln!(
		self,
		". An unused approval expires after {PENDING_TTL_HOURS} hours.{vouching}{identity}"
	)
	.await?;

	if force && !named {
		writeln!(
			self,
			"Without a sub claim, --force has no identity to unlink; nothing was unlinked."
		)
		.await?;
	}

	Ok(())
}

/// Report each linked identity whose last sign-in presented `claims`, and the
/// account its link names.
///
/// Claims without a sub name no identity, so these links are only reported:
/// each sign-in keeps its account, and an identity moves only once a sub claim
/// names it.
#[implement(crate::Context, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self, provider, claims))]
async fn linked_claimants(
	&self,
	provider: &Provider,
	claims: &Claims,
	user_id: &UserId,
) -> Result {
	self.services
		.oauth
		.sessions
		.linked_claimants(provider, claims)
		.wide_then(async |linked| (self.account_state(&linked.user_id).await, linked))
		.map(Ok)
		.try_for_each(async |(state, Linked { user_id: from, session, .. })| {
			let sess_id = sess_id(&session);
			let sub = session
				.user_info
				.as_ref()
				.map(|userinfo| userinfo.sub.as_str())
				.unwrap_or_default();

			if from == user_id {
				return writeln!(
					self,
					"An identity that last signed in with these claims (sub {sub}) is already \
					 linked to {user_id} ({state}, session {sess_id}), so its sign-in lands \
					 there."
				)
				.await;
			}

			writeln!(
				self,
				"An identity that last signed in with these claims is linked to {from} \
				 ({state}, session {sess_id}), and its sign-in keeps that account. To move it, \
				 re-run with --claim sub={sub} --force."
			)
			.await
		})
		.await
}

/// Unlink the identity a sub claim names from its account, once `user_id`'s
/// approval is recorded.
///
/// An unlink that fails leaves the approval in place, inert while the link
/// stands, so running the command again completes it.
#[implement(crate::Context, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self, linked))]
async fn unlink_identity(
	&self,
	user_id: &UserId,
	id: &str,
	replaced: &str,
	linked: &Linked,
) -> Result {
	let Linked { unique_id, user_id: from, .. } = linked;
	let unlinked = self
		.services
		.oauth
		.sessions
		.unlink(unique_id, from)
		.await;

	match unlinked {
		| Ok(true) =>
			write!(
				self,
				"Unlinked the identity from {from}; pending association {replaced} for \
				 {user_id} on provider {id}"
			)
			.await,
		| Ok(false) => Err!(
			"Pending association {replaced} for {user_id} on provider {id}, but the identity's \
			 link to {from} changed meanwhile, so nothing was unlinked. Run the command again."
		),
		| Err(e) => Err!(
			"Pending association {replaced} for {user_id} on provider {id}, but unlinking the \
			 identity from {from} failed, so nothing was unlinked: {e} Run the command again."
		),
	}
}

#[implement(crate::Context, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self))]
async fn account_state(&self, user_id: &UserId) -> &'static str {
	match self.services.users.is_active_local(user_id).await {
		| true => "active",
		| false => "deactivated",
	}
}

fn sess_id(session: &Session) -> &str { session.sess_id.as_deref().unwrap_or_default() }
