use std::{pin::pin, str::from_utf8, sync::Arc};

use futures::{TryFutureExt, TryStreamExt};
use ruma::{
	OwnedUserId, UserId,
	profile::{ProfileFieldValue, UserProfile},
};
use serde_json::{Value as JsonValue, from_slice};
use tuwunel_core::{
	Result, info,
	result::NotFound,
	utils::{TryReadyExt, stream::TryBroadbandExt},
	warn,
};
use tuwunel_database::{Interfix, Json, KeyVal, Map, Txn};

use super::{
	markers::{COMPATIBLE, Marker, stamp as stamp_marker},
	pending,
};
use crate::{Services, integrity::ScanExt};

/// A source row's user and the profile stored for it.
///
/// `None` stands for a row that does not decode, which the decoder has already
/// logged.
type Row = Option<(OwnedUserId, UserProfile)>;

/// The columns each row's import consults.
///
/// All three decide whether the user's profile here is kept, and `values` also
/// receives the imported fields.
#[derive(Clone, Copy)]
struct Columns<'a> {
	values: &'a Arc<Map>,
	changes: &'a Arc<Map>,
	erased: &'a Arc<Map>,
}

/// Counts of what one import did.
///
/// Each row returns its own counts, merged into the pass total, so the rows can
/// be imported concurrently.
#[derive(Clone, Copy, Default)]
struct Counts {
	users: usize,
	fields: usize,
	kept: usize,
	skipped: usize,
}

/// Stamped once a Conduit database's profiles have been imported.
///
/// Never stamped on a database without the source column, and withheld when an
/// engine error ends the pass, so the next start retries it.
pub(super) const MARKER: &Marker = &Marker::new("imported_conduit_profiles", COMPATIBLE);

/// The column Conduit's schema 19 moved every profile into.
///
/// Only Conduit writes it, so its presence identifies a database Conduit kept at
/// that schema or later.
const SOURCE: &str = "userid_profile";

/// Imports the profiles a Conduit database keeps in a column of its own, once.
///
/// Conduit's schema 19 moved every profile there and cleared the columns the
/// profile relocation reads, so a database imported without this step lost its
/// profiles. Gated on the column's presence and its own marker, the step runs
/// only for such a database, and recovers one imported before it existed.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn migrate(services: &Services) -> Result {
	services.server.check_running()?;

	let Some(source) = services.db.open_cf(SOURCE)? else {
		return Ok(());
	};

	if pending(services, MARKER).await? {
		import_profiles(services, &source).await?;
		stamp_marker(&services.db, MARKER).await?;
	}

	Ok(())
}

/// Writes each profile the source column holds into this server's profile
/// store.
///
/// A row or field this server cannot read is logged and skipped rather than
/// failing the import, which would otherwise refuse every later start. Only an
/// engine error or a stop request fails it, leaving the marker unstamped so the
/// next start retries.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn import_profiles(services: &Services, source: &Arc<Map>) -> Result {
	let columns = Columns {
		values: &services.db["useridprofilekey_value"],
		changes: &services.db["profilechangeid_userid"],
		erased: &services.db["userid_erased"],
	};

	let cork = services.db.cork_and_sync();

	// Each row names its own user, so the imports cannot interfere.
	let Counts { users, fields, kept, skipped } = source
		.raw_stream()
		.inspect_err(|error| warn!(%error, "the Conduit profile column could not be read"))
		.map_ok(decode)
		.scanned(&services.server)
		.broad_and_then(async |row| import_row(services, columns, row).await)
		.ready_try_fold(Counts::default(), |counts, row| Ok(counts.merge(row)))
		.await?;

	drop(cork);

	if skipped == 0 {
		info!(%users, %fields, %kept, "Imported Conduit profiles");
	} else {
		warn!(
			%users,
			%fields,
			%kept,
			%skipped,
			"Imported Conduit profiles; some rows or fields were skipped"
		);
	}

	Ok(())
}

impl Counts {
	const FIELD: Self = Self { users: 0, fields: 1, kept: 0, skipped: 0 };
	const KEPT: Self = Self { users: 0, fields: 0, kept: 1, skipped: 0 };
	const SKIPPED: Self = Self { users: 0, fields: 0, kept: 0, skipped: 1 };

	fn merge(self, other: Self) -> Self {
		Self {
			users: self.users.saturating_add(other.users),
			fields: self.fields.saturating_add(other.fields),
			kept: self.kept.saturating_add(other.kept),
			skipped: self.skipped.saturating_add(other.skipped),
		}
	}
}

/// Reads a source row as a user id and the profile Conduit stored for it.
///
/// Logs whether the user id or the profile failed to decode and skips the row.
/// Failing the import on that row would refuse every later start.
fn decode((key, value): KeyVal<'_>) -> Row {
	let Some(user_id) = from_utf8(key)
		.ok()
		.and_then(|user_id| UserId::parse(user_id).ok())
	else {
		warn!(key = %key.escape_ascii(), "skipping a Conduit profile under an unreadable user id");
		return None;
	};

	from_slice(value)
		.inspect_err(|error| warn!(%user_id, %error, "skipping an unreadable Conduit profile"))
		.ok()
		.map(|profile| (user_id, profile))
}

/// Imports one row's profile unless the user's profile here must be kept.
///
/// A kept profile stays whole, since merging the older one in could bring back
/// a field the user cleared. A user's fields are written in one batch, so a
/// start cut short leaves each profile whole or absent, and the next start
/// imports the users not yet written.
#[tracing::instrument(level = "trace", skip_all)]
async fn import_row(
	services: &Services,
	columns @ Columns { values, .. }: Columns<'_>,
	row: Row,
) -> Result<Counts> {
	let Some((user_id, profile)) = row else {
		return Ok(Counts::SKIPPED);
	};

	if kept_here(columns, &user_id).await? {
		return Ok(Counts::KEPT);
	}

	// A batch is built only once a field is readable.
	let record = |(txn, counts): (Option<Txn>, Counts), (field, value): (String, JsonValue)| {
		let Some(value) = readable(&user_id, &field, value) else {
			return (txn, counts.merge(Counts::SKIPPED));
		};

		let txn = txn.unwrap_or_else(|| services.db.txn());
		let txn = put_field(txn, values, &user_id, &field, &value);

		(Some(txn), counts.merge(Counts::FIELD))
	};

	let (txn, counts) = profile
		.into_iter()
		.fold((None, Counts::default()), record);

	txn.map(Txn::try_execute)
		.transpose()
		.inspect_err(|error| warn!(%user_id, %error, "a Conduit profile could not be written"))?;

	let users = usize::from(counts.fields > 0);

	Ok(Counts { users, ..counts })
}

/// Checks whether the user's profile here must be kept as it is.
///
/// A held field keeps it. Only the change log records a field the user cleared
/// here, and erasing an account with no field leaves no change record, so the
/// erasure column is checked too.
#[tracing::instrument(level = "trace", skip_all)]
async fn kept_here(
	Columns { values, changes, erased }: Columns<'_>,
	user_id: &UserId,
) -> Result<bool> {
	let erasure = erased
		.exists(user_id)
		.await
		.present()
		.inspect_err(|error| warn!(%user_id, %error, "an erasure here could not be read"))?;

	let keep = erasure.is_some()
		|| holds_rows(values, user_id).await?
		|| holds_rows(changes, user_id).await?;

	Ok(keep)
}

/// Checks whether a profile column holds a row under the user's id.
///
/// The keys are read raw, so a row this server cannot decode still counts.
#[tracing::instrument(level = "trace", skip_all)]
async fn holds_rows(column: &Arc<Map>, user_id: &UserId) -> Result<bool> {
	let prefix = (user_id, Interfix);
	let keys = column.keys_prefix_raw(&prefix);

	pin!(keys)
		.try_next()
		.map_ok(|key| key.is_some())
		.inspect_err(|error| {
			warn!(%user_id, %error, column = column.name(), "a profile row here could not be read");
		})
		.await
}

/// Reads one profile field as Conduit stored it, or logs and skips it.
///
/// A known field whose value has the wrong type is skipped, because this
/// server's readers would refuse the user's whole profile over it. Any other
/// value is kept as stored, since the limits a client write meets do not apply
/// to what Conduit already accepted.
fn readable(user_id: &UserId, field: &str, value: JsonValue) -> Option<ProfileFieldValue> {
	ProfileFieldValue::new(field, value)
		.inspect_err(|error| warn!(%user_id, %field, %error, "skipping a mistyped Conduit field"))
		.ok()
}

fn put_field(
	mut txn: Txn,
	values: &Map,
	user_id: &UserId,
	field: &str,
	value: &ProfileFieldValue,
) -> Txn {
	txn.put(values, (user_id, field), Json(value.value()));
	txn
}
