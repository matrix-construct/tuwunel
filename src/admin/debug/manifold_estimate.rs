use std::{fmt::Write, iter::once};

use tuwunel_core::{
	Result,
	utils::{bytes::pretty, math::try_into, string::collect_stream},
};
use tuwunel_service::migrations::manifold::{
	estimate::{Estimate, estimate},
	sink::{Count, Total},
};

use crate::admin_command;

#[cfg(test)]
mod tests;

type Map = (&'static str, Total);

const MAPS_HEAD: &str = "| Map | Rows | Bytes |\n| :--- | ---: | ---: |";

#[admin_command]
/// Print what migrating this database's room state would write.
///
/// A database whose room state has already migrated is refused.
pub(super) async fn manifold_estimate(&self) -> Result {
	let estimate = estimate(self.services).await?;

	self.write_str(&render(&estimate)?).await
}

/// Renders the estimate as a markdown table of the maps and summary lines.
///
/// Rows and bytes are exact; the sizes beside them are rounded.
fn render(estimate: &Estimate) -> Result<String> {
	let maps = maps(estimate.rows);
	let total = maps
		.iter()
		.fold(Total::default(), |total, &(_, map)| total.saturating_add(map));

	collect_stream(|out| write_estimate(out, estimate, &maps, total))
}

// The meta map holds both version rows and tail rows.
fn maps(Count { main, side, index, meta, tail, current }: Count) -> [Map; 5] {
	[
		("main", main),
		("side", side),
		("index", index),
		("meta", meta.saturating_add(tail)),
		("current state", current),
	]
}

fn write_estimate(
	out: &mut dyn Write,
	estimate: &Estimate,
	maps: &[Map],
	total: Total,
) -> Result {
	let Estimate {
		rooms,
		snapshots,
		largest_room,
		largest_state,
		layers,
		largest_read,
		dictionary,
		skipped,
		unreadable,
		dropped,
		unplaced,
		damaged,
		..
	} = estimate;

	writeln!(out, "{MAPS_HEAD}")?;
	maps.iter()
		.chain(once(&("total", total)))
		.try_for_each(|&(name, map)| write_map(out, name, map))?;

	writeln!(
		out,
		"\nRooms: {rooms}. Snapshots the rooms claim: {snapshots}, at most {largest_room} in \
		 one room."
	)?;

	writeln!(
		out,
		"\nWorking set: the census of {snapshots} snapshots over {layers} layers and a \
		 dictionary of {dictionary} bytes ({}), then one room at a time. The largest state read \
		 holds {largest_read} cells; the largest current state, {largest_state}.",
		pretty(*dictionary),
	)?;

	writeln!(
		out,
		"\nLeft as they are: rooms whose state pointer does not read, {skipped}; snapshots that \
		 do not read, {unreadable}; entries left out of those that do, {dropped}; snapshots no \
		 room claims, {unplaced}; reference rows that do not decode, {damaged}. Entries written \
		 while the estimate runs can count as left out; an estimate of a copy nothing writes to \
		 has none."
	)?;

	writeln!(out, "\nTime and free disk are not estimated yet.")?;

	Ok(())
}

fn write_map(out: &mut dyn Write, name: &str, Total { rows, bytes }: Total) -> Result {
	writeln!(out, "| {name} | {rows} | {bytes} ({}) |", pretty(try_into(bytes)?))?;

	Ok(())
}
