use futures::TryStreamExt;
use tuwunel_core::{
	Result,
	utils::{stream::IterStream, string::EMPTY},
};

use crate::admin_command;

const STATS: &str = "rocksdb.stats";
const CF_STATS: &str = "rocksdb.cfstats";
const DB_STATS: &str = "rocksdb.dbstats";
const DB_WRITE_STALL_STATS: &str = "rocksdb.db-write-stall-stats";

#[admin_command]
pub(super) async fn database_stats(
	&self,
	property: Option<String>,
	map: Option<String>,
) -> Result {
	let map_name = map.as_ref().map_or(EMPTY, String::as_str);
	let (database, column) = scopes(property.as_deref().unwrap_or(STATS));

	if let Some(property) = database {
		let stats = self.services.db.engine.db_property(property)?;

		writeln!(self, "##### database:\n```\n{}\n```", stats.trim()).await?;
	}

	let Some(property) = column else {
		return Ok(());
	};

	self.services
		.db
		.iter()
		.filter(|&(&name, _)| map_name.is_empty() || map_name == name)
		.try_stream()
		.try_for_each(|(&name, map)| {
			let res = map
				.property(property)
				.unwrap_or_else(|e| format!("invalid property: {e}"));

			writeln!(self, "##### {name}:\n```\n{}\n```", res.trim())
		})
		.await
}

/// Splits a property into its database-wide part and its per-map part.
///
/// RocksDB keeps the database's own statistics with the default column family,
/// which no map uses, so they are read once without a map's handle.
fn scopes(property: &str) -> (Option<&str>, Option<&str>) {
	match property {
		| STATS => (Some(DB_STATS), Some(CF_STATS)),
		| DB_STATS | DB_WRITE_STALL_STATS => (Some(property), None),
		| _ => (None, Some(property)),
	}
}
