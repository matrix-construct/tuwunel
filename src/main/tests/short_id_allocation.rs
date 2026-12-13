#![cfg(test)]

use futures::TryStreamExt;
use tuwunel_core::{
	Err, Result,
	ruma::{OwnedEventId, event_id},
};
use tuwunel_service::Services;

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

const OCCURRENCES: usize = 8;

#[test]
fn batch_duplicates_share_one_shorteventid() -> Result {
	maintain("short-id-allocation", [], exercise)
}

async fn exercise(services: &Services) -> Result {
	let event_id = event_id!("$short-id-allocation-batch:localhost");
	// a repeated event misses the batched lookup on every occurrence
	let batch = [event_id; OCCURRENCES];

	let shorts: Vec<_> = services
		.short
		.multi_get_or_create_shorteventid(batch.iter().copied())
		.try_collect()
		.await?;

	let Some(first) = shorts.first() else {
		return Err!("batch yielded no short ids");
	};

	if shorts.iter().any(|short| short != first) {
		return Err!("one event id took more than one short id within a batch");
	}

	let resolved: OwnedEventId = services
		.short
		.get_eventid_from_short(*first)
		.await?;

	if resolved != event_id {
		return Err!("short id did not resolve back to its event id");
	}

	Ok(())
}
