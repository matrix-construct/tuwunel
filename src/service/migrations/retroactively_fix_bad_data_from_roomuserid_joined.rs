use futures::TryStreamExt;
use ruma::{OwnedUserId, RoomId, UserId, events::room::member::MembershipState};
use tuwunel_core::{
	Error, Result, debug_info, error, info,
	utils::stream::{TryBroadbandExt, TryIgnore, TryReadyExt},
	warn,
};
use tuwunel_matrix::PduCount;

use crate::{Services, integrity::unretryable_as};

type Member = (OwnedUserId, MembershipState);

/// Marks each room's listed members again as the room's state has them.
///
/// A room or member row that does not decode is left out. A scan that fails, or a
/// passing fault in the read of a member's event, stops the repair before its
/// caller stamps the marker, and the next run repeats it for the members already
/// marked.
pub(super) async fn retroactively_fix_bad_data_from_roomuserid_joined(
	services: &Services,
) -> Result {
	warn!("Retroactively fixing bad data from broken roomuserid_joined");

	let _cork = services.db.cork_and_sync();
	let rooms = || {
		services
			.metadata
			.try_iter_ids()
			.ignore_undecodable()
	};

	// The room count is cheap beside the per-member work, so the total is exact.
	let total = rooms()
		.ready_try_fold(0_u64, |total, _| Ok(total.saturating_add(1)))
		.await?;

	services.server.progress.expect_total(total);

	rooms()
		.try_for_each(async |room_id| repair_room(services, room_id).await)
		.await?;

	info!("Finished fixing");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn repair_room(services: &Services, room_id: &RoomId) -> Result {
	debug_info!(%room_id, "Fixing room");

	services
		.state_cache
		.room_members_checked(room_id)
		.ignore_undecodable()
		.map_ok(ToOwned::to_owned)
		.broad_and_then(async |user_id| resolved(services, room_id, user_id).await)
		.ready_try_filter_map(Ok)
		.ready_try_for_each(|(user_id, membership)| {
			mark(services, room_id, &user_id, &membership);

			Ok(())
		})
		.await?;

	services
		.state_cache
		.update_joined_count(room_id)
		.await?;

	services.server.progress.advance();

	Ok(())
}

/// Reads the membership a room's state gives a member.
///
/// A member with no resolved member event gives `None` and is left untouched.
/// So is one whose event no retry can read, which is logged; a passing fault is
/// returned, except from the reads of a short event ID or a state delta, which
/// report it as damage.
async fn resolved(
	services: &Services,
	room_id: &RoomId,
	user_id: OwnedUserId,
) -> Result<Option<Member>> {
	services
		.state_accessor
		.get_member(room_id, &user_id)
		.await
		.inspect_err(|error| log_passed_over(room_id, &user_id, error))
		.map(|member| Some((user_id, member.membership)))
		.or_else(|error| unretryable_as(error, None))
}

fn log_passed_over(room_id: &RoomId, user_id: &UserId, error: &Error) {
	if !error.is_missing() && !error.is_transient_io() {
		error!(%room_id, %user_id, %error, "Unreadable member event passed over.");
	}
}

fn mark(services: &Services, room_id: &RoomId, user_id: &UserId, membership: &MembershipState) {
	let state_cache = &services.state_cache;
	let permit = services.globals.next_count();
	let count = PduCount::Normal(*permit);

	match membership {
		| MembershipState::Join => state_cache.mark_as_joined(user_id, room_id, count),
		| _ => state_cache.mark_as_left(user_id, room_id, count),
	}
}
