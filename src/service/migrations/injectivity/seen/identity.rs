use std::collections::BTreeSet;

use futures::{TryStreamExt, future::try_join};
use tuwunel_core::{
	Result,
	utils::{IterStream, TryReadyExt, stream::TryWidebandExt},
};
use tuwunel_database::{Database, Txn, serialize_key, serialize_val};

use crate::{
	Services,
	integrity::short_ids::{
		column,
		identity::{Candidate, Family, Identities, Kind, admitted, census, census_events},
		references::References,
	},
	migrations::clear::clear_column,
};

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn repair(services: &Services, migrated: bool) -> Result<Identities> {
	clear_column(services, "authchainkey_authchain").await?;
	// A version read through a damaged mapping would outlast its repair.
	clear_column(services, "roomid_version").await?;
	let identities = routed_census(services, migrated).await?;
	let identities = match heal(services, &identities).await? {
		| false => identities,
		| true => routed_census(services, migrated).await?,
	};

	let references = references(services, &identities, migrated).await?;

	let events =
		cleanup(services, &identities.events, &references.events, references.event_complete)
			.await?;

	let statekeys = cleanup(
		services,
		&identities.statekeys,
		&references.statekeys,
		references.statekey_complete,
	)
	.await?;

	match events || statekeys {
		| false => Ok(identities),
		| true => routed_census(services, migrated).await,
	}
}

async fn routed_census(services: &Services, migrated: bool) -> Result<Identities> {
	match migrated {
		| true => census_events(services).await,
		| false => census(services).await,
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn heal(services: &Services, identities: &Identities) -> Result<bool> {
	let db = &services.db;
	let Identities { events, statekeys } = identities;
	let (event_heals, statekey_heals) =
		try_join(admissible(db, events, healable), admissible(db, statekeys, healable)).await?;

	if event_heals.len() == 0 && statekey_heals.len() == 0 {
		return Ok(false);
	}

	// A persisted summary omits entries a heal makes resolvable, so it clears before any write.
	clear_column(services, "roomid_spacehierarchy").await?;

	event_heals
		.map(|candidate| (events, candidate))
		.chain(statekey_heals.map(|candidate| (statekeys, candidate)))
		.try_for_each(|(family, candidate)| {
			services.server.check_running()?;
			write(db, family, candidate)
		})
		.map(|()| true)
}

fn healable(candidate: &Candidate) -> bool {
	matches!(candidate.kind, Kind::Reverse | Kind::Forward)
}

fn write(db: &Database, family: &Family, candidate: &Candidate) -> Result {
	let short = serialize_key(candidate.short)?;
	let identity = serialize_val(candidate.identity.as_slice())?;
	let txn = match candidate.kind {
		| Kind::Reverse => {
			let reverse = column(db, family.reverse)?;

			Txn::insert(&reverse, [(short, identity)])
		},
		| _ => {
			let forward = column(db, family.forward)?;

			Txn::insert(&forward, [(identity, short)])
		},
	};

	txn.try_execute().map_err(Into::into)
}

/// Takes the reference census that fits the database, before its state migrated
/// or after.
///
/// Its snapshots name the aliases before, its cells the event aliases after;
/// the event rows, the relations and the cached auth chains count for both.
pub(super) async fn references(
	services: &Services,
	identities: &Identities,
	migrated: bool,
) -> Result<References> {
	match migrated {
		| true => References::cell_census(services, identities).await,
		| false => References::census(services, identities).await,
	}
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn cleanup(
	services: &Services,
	family: &Family,
	references: &BTreeSet<u64>,
	complete: bool,
) -> Result<bool> {
	if !complete {
		return Ok(false);
	}

	let db = &services.db;
	let reverse = column(db, family.reverse)?;
	let eligible = |candidate: &Candidate| {
		matches!(candidate.kind, Kind::Alias(_)) && !references.contains(&candidate.short)
	};

	let keys = admissible(db, family, eligible)
		.await?
		.map(|candidate| candidate.short.to_be_bytes());

	let changed = keys.len() != 0;

	services.server.check_running()?;
	Txn::remove(&reverse, keys)
		.try_execute()
		.map(|()| changed)
		.map_err(Into::into)
}

async fn admissible<'a, F>(
	db: &Database,
	family: &'a Family,
	eligible: F,
) -> Result<impl ExactSizeIterator<Item = &'a Candidate>>
where
	F: Fn(&Candidate) -> bool + Send + Sync,
{
	// Collected whole, so every buffered admission error precedes the caller's writes.
	let candidates: Vec<_> = family
		.candidates
		.iter()
		.filter(|candidate| eligible(candidate))
		.try_stream()
		.wide_and_then(async |candidate| {
			let admit = admitted(db, family, candidate).await?;

			Ok(admit.then_some(candidate))
		})
		.ready_try_filter_map(Ok)
		.try_collect()
		.await?;

	Ok(candidates.into_iter())
}
