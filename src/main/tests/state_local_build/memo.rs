use tuwunel_core::{Result, ruma::UserId};
use tuwunel_service::{Services, rooms::short::ShortStateHash};

use super::helpers::{
	ExpectedWalkOutcome, append_message, assert_accepts, assert_fetches, assert_no_memo,
	create_room, held_message_chain, plant_memo, set_forward_extremity, sign_outlier_message,
	suppress_upgrade,
};

// No state is saved under it.
const LOST: ShortStateHash = ShortStateHash::MAX >> 1;

// `damage_version` stores a version under it that does not decode.
const DAMAGED: ShortStateHash = ShortStateHash::MAX;

pub(super) async fn direct_memo_failure_is_miss(
	services: &Services,
	base: &str,
	token: &str,
	user_id: &UserId,
) -> Result {
	let room_id = create_room(services, base, token).await?;
	let boundary = append_message(services, user_id, &room_id, "direct memo boundary").await?;
	let (held, top, top_json) =
		held_message_chain(services, user_id, &room_id, &boundary).await?;

	services.clear_cache().await;
	suppress_upgrade(services, held.event_id.as_ref())?;
	damage_version(services)?;
	plant_memo(services, top.event_id.as_ref(), DAMAGED).await?;

	let report = services
		.event_handler
		.local_state_report(top.event_id.as_ref())
		.await?;

	assert_eq!(report.memo_hits, 0, "direct memo failure entered the walk");
	assert_eq!(report.gate_drops, 0, "direct memo failure became a denial");
	assert_eq!(report.fallback, None, "direct memo failure triggered fallback");
	assert!(report.state_len.is_some(), "direct memo failure produced no state");

	assert_accepts(services, &room_id, &top, top_json, "direct memo failure").await
}

/// A walk that meets a memo it cannot use fetches the state instead.
///
/// The memo of a state without a version is a stale one, and a version that does
/// not decode is a failed read.
pub(super) async fn walk_over_an_unusable_memo_fetches(
	services: &Services,
	base: &str,
	token: &str,
	user_id: &UserId,
) -> Result {
	damage_version(services)?;

	walk_over_memo(services, base, token, user_id, (LOST, "canary", ExpectedWalkOutcome::Canary))
		.await?;

	let unevaluable = (DAMAGED, "unevaluable", ExpectedWalkOutcome::Unevaluable);

	walk_over_memo(services, base, token, user_id, unevaluable).await
}

fn damage_version(services: &Services) -> Result {
	services
		.db
		.get("shortstatehash_statemeta")?
		.insert(&DAMAGED.to_be_bytes(), [0xFF_u8]);

	Ok(())
}

async fn walk_over_memo(
	services: &Services,
	base: &str,
	token: &str,
	user_id: &UserId,
	(memoized, fallback, outcome): (ShortStateHash, &str, ExpectedWalkOutcome),
) -> Result {
	let room_id = create_room(services, base, token).await?;
	let boundary = append_message(services, user_id, &room_id, "walk memo boundary").await?;
	let (held, middle, _) = held_message_chain(services, user_id, &room_id, &boundary).await?;

	set_forward_extremity(services, &room_id, middle.event_id.as_ref()).await;

	let (top, top_json) =
		sign_outlier_message(services, user_id, &room_id, "walk memo top").await?;

	services.clear_cache().await;
	suppress_upgrade(services, held.event_id.as_ref())?;
	suppress_upgrade(services, middle.event_id.as_ref())?;
	plant_memo(services, held.event_id.as_ref(), memoized).await?;

	let report = services
		.event_handler
		.local_state_report(top.event_id.as_ref())
		.await?;

	assert_eq!(report.memo_hits, 1, "the walk passed over the memo of {memoized}");
	assert_eq!(report.gate_drops, 0, "the memo of {memoized} became a denial");
	assert_eq!(
		report.fallback.as_deref(),
		Some(fallback),
		"the memo of {memoized} used the wrong fallback",
	);

	assert_eq!(report.state_len, None, "the memo of {memoized} produced state");
	assert_no_memo(services, middle.event_id.as_ref()).await?;

	assert_fetches(services, &room_id, &top, top_json, outcome, "walk over an unusable memo")
		.await
}
