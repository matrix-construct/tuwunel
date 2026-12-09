use std::sync::Arc;

use futures::TryStreamExt;
use ruma::OwnedUserId;
use tuwunel_core::{Result, err, info, warn};
use tuwunel_database::Map;

use crate::{
	Services,
	integrity::account_status::{
		Columns, Named, Subject, columns, deactivations, hash_kept, subjects,
		unmarked_passwordless,
	},
	users::{PASSWORD_DISABLED, PASSWORD_SENTINEL},
};

/// Accounts adopted, rows skipped because they do not decode, and lookups that
/// failed.
///
/// A skipped row still lets the adoption record its marker, while a failed
/// lookup withholds it.
type Counts = (usize, usize, usize);

/// Reconciles account states a foreign database keeps outside the password
/// column.
///
/// Some databases mark deactivation in a column of its own while leaving the
/// hash in place, and spell an account authenticated elsewhere as an empty
/// hash. This server reads both states from the password alone, so until they
/// are adopted a deactivated account reads as active and an externally
/// authenticated one reads as deactivated. Adoption happens once, because
/// local administration writes the same column afterward and a second pass
/// would undo it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn migrate_account_status(services: &Services) -> Result {
	let Columns { deactivated, subjects } = columns(services)?;

	if let Some(deactivated) = deactivated.as_ref() {
		adopt_deactivations(services, deactivated).await?;
	}

	if let Some(subjects) = subjects.as_ref() {
		adopt_passwordless(services, subjects, deactivated.as_ref()).await?;
	}

	Ok(())
}

/// Empties the password of every account a foreign column marks deactivated.
///
/// The marker is invisible here while the surviving hash reads as an active
/// account, restoring a login the origin had already withdrawn. An empty
/// password is the same state spelled locally, and costs the foreign hash,
/// which decides nothing for an account deactivated on both sides.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn adopt_deactivations(services: &Services, deactivated: &Arc<Map>) -> Result {
	let userid_password = &services.db["userid_password"];
	let cork = services.db.cork_and_sync();

	// One account at a time, each decided against its row as it is written.
	let (adopted, skipped, failed_lookups) = deactivations(services, deactivated)
		.try_fold(Counts::default(), async |counts, account| {
			let Named { user_id, .. } = match account {
				| Ok(named) => named,
				| Err(key) => return Ok(skip("deactivated account", &key, counts)),
			};

			let adoptable = hash_kept(services, &user_id)
				.await
				.map(|kept| kept.then_some(user_id));

			Ok(write_password(userid_password, PASSWORD_DISABLED, counts, adoptable))
		})
		.await?;

	drop(cork);

	match skipped {
		| 0 if adopted > 0 =>
			info!(%adopted, "Adopted deactivated accounts from a foreign database"),
		| 0 => (),
		| _ => warn!(
			%adopted,
			%skipped,
			"Adopted deactivated accounts from a foreign database; some rows did not decode"
		),
	}

	failed_lookups
		.eq(&0)
		.then_some(())
		.ok_or_else(|| err!(Database("{failed_lookups} accounts could not be read")))
}

/// Restores the sentinel password on accounts an identity provider
/// authenticates.
///
/// A foreign database spells "no local password" as an empty hash, which reads
/// here as deactivated and refuses the account every login flow. Only accounts
/// carrying a provider subject are restored, because an empty hash on its own
/// cannot be told apart from a deactivation this server wrote.
///
/// The sentinel carries that meaning locally, leaving the account active with
/// no password to verify against, while an account the foreign column marks
/// deactivated keeps its deactivation.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn adopt_passwordless(
	services: &Services,
	subjects_column: &Arc<Map>,
	deactivated: Option<&Arc<Map>>,
) -> Result {
	let userid_password = &services.db["userid_password"];
	let cork = services.db.cork_and_sync();

	// One account at a time, each decided against its row as it is written.
	let (adopted, skipped, failed_lookups) = subjects(services, subjects_column)
		.try_fold(Counts::default(), async |counts, subject| {
			let Named { user_id, .. } = match subject {
				| Subject::Account(named) => named,
				| Subject::UnusableLocalpart { .. } => return Ok(counts),
				| Subject::Unparsable { key } =>
					return Ok(skip("provider subject", &key, counts)),
			};

			let adoptable = unmarked_passwordless(services, deactivated, &user_id)
				.await
				.map(|due| due.then_some(user_id));

			Ok(write_password(userid_password, PASSWORD_SENTINEL, counts, adoptable))
		})
		.await?;

	drop(cork);

	match skipped {
		| 0 if adopted > 0 =>
			info!(%adopted, "Restored accounts authenticated elsewhere from a foreign database"),
		| 0 => (),
		| _ => warn!(
			%adopted,
			%skipped,
			"Restored accounts authenticated elsewhere from a foreign database; some rows did not \
			 decode"
		),
	}

	failed_lookups
		.eq(&0)
		.then_some(())
		.ok_or_else(|| err!(Database("{failed_lookups} accounts could not be read")))
}

fn skip(row: &str, key: &[u8], (adopted, skipped, failed_lookups): Counts) -> Counts {
	warn!(%row, key = %key.escape_ascii(), "skipping a foreign row that does not decode");

	(adopted, skipped.saturating_add(1), failed_lookups)
}

/// Writes one adoptable account, tallying it against the lookups that failed.
///
/// An account the adoption leaves alone is not counted, while a failed lookup is
/// logged and withholds the marker.
fn write_password(
	userid_password: &Arc<Map>,
	password: &str,
	(adopted, skipped, failed_lookups): Counts,
	account: Result<Option<OwnedUserId>>,
) -> Counts {
	match account {
		| Ok(None) => (adopted, skipped, failed_lookups),
		| Ok(Some(user_id)) => {
			userid_password.insert(&user_id, password);

			(adopted.saturating_add(1), skipped, failed_lookups)
		},
		| Err(e) => {
			warn!(error = %e, "an account could not be read");

			(adopted, skipped, failed_lookups.saturating_add(1))
		},
	}
}
