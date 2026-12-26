use std::{fmt::Debug, pin::pin, time::Duration};

use futures::{
	FutureExt,
	future::{Either, select},
};
use ruma::{
	RoomAliasId,
	api::{
		OutgoingRequest,
		appservice::{Registration, query::query_room_alias::v1::Request as AliasRequest},
		auth_scheme::AuthScheme,
		path_builder::PathBuilder,
	},
};
use tokio::time::{sleep, timeout};
use tuwunel_core::{Error, implement};

use super::RegistrationInfo;

/// A question about one entity to one appservice.
///
/// The registration may be reloaded while it is asked, so each attempt looks it
/// up again and goes only to one that still claims the entity.
struct Query<'a, Claims, Request, Exists> {
	/// The appservice's registration ID.
	id: &'a str,

	/// Whether a registration's namespace holds the entity.
	claims: Claims,

	/// Builds the request of one attempt.
	request: Request,

	/// Whether the entity exists by now.
	exists: Exists,

	/// How long the attempts may take in all.
	limit: Duration,
}

/// The pause before each attempt at a query.
///
/// An appservice that answers none of them counts as silent.
const PAUSES: [Duration; 3] = [Duration::ZERO, Duration::from_secs(1), Duration::from_secs(2)];

/// The share of a query's time limit after which an unanswered attempt is
/// joined by the next.
///
/// The pauses come out of the last attempt's share.
const SHARE: f64 = 1.0 / 3.0;

/// Asks an appservice about a room alias in its namespace, and returns whether
/// it answered within `appservice_client.timeout`.
///
/// An alias mapped while the appservice is asked counts as an answer. Some
/// appservices answer `200` without creating a room, so the caller reads the
/// alias table.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%alias,
		id = %registration.id,
	),
)]
pub async fn query_alias(&self, registration: &Registration, alias: &RoomAliasId) -> bool {
	let exists = || {
		self.services
			.alias
			.resolve_local_alias(alias)
			.map(|room| room.is_ok())
	};

	self.query(&Query {
		id: &registration.id,
		claims: |info: &RegistrationInfo| info.aliases.is_match(alias.as_str()),
		request: || AliasRequest { room_alias: alias.to_owned() },
		exists,
		limit: Duration::from_secs(self.services.config.appservice_client.timeout),
	})
	.await
}

/// Asks an appservice about an entity it may create, until it answers or the
/// entity exists.
///
/// Returns false when neither happened within the limit.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn query<T, Claims, Request, Exists, Found>(
	&self,
	query @ Query { limit, .. }: &Query<'_, Claims, Request, Exists>,
) -> bool
where
	T: OutgoingRequest + Debug + Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = &'a str>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
	Claims: Fn(&RegistrationInfo) -> bool + Send + Sync,
	Request: Fn() -> T + Send + Sync,
	Exists: Fn() -> Found + Send + Sync,
	Found: Future<Output = bool> + Send,
{
	timeout(*limit, self.ask(query, &PAUSES))
		.map(|answered| answered.unwrap_or(false))
		.await
}

/// Makes the attempts at a query that are left.
///
/// Returns true once the appservice has answered, the entity exists or the
/// registration no longer claims it.
///
/// An attempt left unanswered goes on beside the later ones: the appservice may
/// be slow, and stop its work when we hang up. It may also refuse the later ones
/// because it is at work on the first, so their answers wait for it.
#[implement(super::Service)]
async fn ask<T, Claims, Request, Exists, Found>(
	&self,
	query: &Query<'_, Claims, Request, Exists>,
	pauses: &[Duration],
) -> bool
where
	T: OutgoingRequest + Debug + Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = &'a str>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
	Claims: Fn(&RegistrationInfo) -> bool + Send + Sync,
	Request: Fn() -> T + Send + Sync,
	Exists: Fn() -> Found + Send + Sync,
	Found: Future<Output = bool> + Send,
{
	let Some((&pause, later)) = pauses.split_first() else {
		return false;
	};

	sleep(pause).await;

	if (query.exists)().await {
		return true;
	}

	let claimant = self
		.get_registration_info(query.id)
		.map(|info| info.filter(&query.claims))
		.await;

	let Some(RegistrationInfo { registration, .. }) = claimant else {
		return true;
	};

	let share = query.limit.mul_f64(SHARE);
	let attempt = pin!(self.attempt(registration, (query.request)()));
	let later = || Box::pin(self.ask(query, later)); // recursion cycle

	let attempt = match select(attempt, pin!(sleep(share))).await {
		| Either::Left((true, _)) => return true,
		| Either::Left((false, _)) => return later().await,
		| Either::Right(((), attempt)) => attempt,
	};

	match select(attempt, later()).await {
		| Either::Left((true, _)) => true,
		| Either::Left((false, later)) => later.await,
		| Either::Right((answered, attempt)) =>
			(query.exists)().await || attempt.await || answered,
	}
}

/// Sends a query once, and returns whether the appservice answered.
///
/// An error is an answer. A connection that fails or ends without one is not.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn attempt<T>(&self, registration: Registration, request: T) -> bool
where
	T: OutgoingRequest + Debug + Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = &'a str>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
{
	let answer = self.send_request(registration, request).await;

	!matches!(answer, Err(Error::Reqwest(_)))
}
