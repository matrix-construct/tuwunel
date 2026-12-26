use axum::extract::State;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use futures::StreamExt;
use ruma::{
	OwnedRoomId, RoomId, UserId,
	api::client::membership::get_mutual_rooms::{msc2666, v1},
};
use tuwunel_core::{Err, Result, err, utils::math::ruma_from_usize_saturating};
use tuwunel_service::Services;

use crate::{ClientIp, Ruma};

/// Maximum number of rooms returned in a single `mutual_rooms` page.
const PAGE_SIZE: usize = 1000;

/// Bytes of a room ID a cursor holds.
///
/// Base64 makes 255 characters of them, the most an opaque identifier may have.
const CURSOR_BYTES: usize = 191;

/// # `GET /_matrix/client/v1/mutual_rooms`
///
/// Gets all the rooms the sender shares with the specified user.
#[tracing::instrument(skip_all, fields(%client), name = "mutual_rooms")]
pub(crate) async fn get_mutual_rooms_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<v1::Request>,
) -> Result<v1::Response> {
	mutual_rooms(&services, body.sender_user(), &body.user_id, body.from.as_deref()).await
}

/// # `GET /_matrix/client/unstable/uk.half-shot.msc2666/user/mutual_rooms`
///
/// Gets shared rooms without the stable endpoint's total count.
#[tracing::instrument(skip_all, fields(%client), name = "mutual_rooms")]
pub(crate) async fn get_mutual_rooms_unstable_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<msc2666::Request>,
) -> Result<msc2666::Response> {
	let v1::Response { joined, next_batch, .. } =
		mutual_rooms(&services, body.sender_user(), &body.user_id, body.from.as_deref()).await?;

	Ok(msc2666::Response { joined, next_batch })
}

async fn mutual_rooms(
	services: &Services,
	sender_user: &UserId,
	user_id: &UserId,
	from: Option<&str>,
) -> Result<v1::Response> {
	if sender_user == user_id {
		return Err!(Request(InvalidParam("You cannot request rooms in common with yourself.")));
	}

	if user_id.validate_historical().is_err() {
		return Err!(Request(InvalidParam("The user_id is not a compliant user identifier.")));
	}

	let all: Vec<OwnedRoomId> = services
		.state_cache
		.get_shared_rooms(sender_user, user_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let count = ruma_from_usize_saturating(all.len());

	let start = match from {
		| None => 0,
		| Some(token) => start_after(&all, token)
			.ok_or_else(|| err!(Request(InvalidParam("Invalid `from` token."))))?,
	};

	let end = start.saturating_add(PAGE_SIZE).min(all.len());
	let next_batch = end
		.lt(&all.len())
		.then(|| encode_cursor(&all[end.saturating_sub(1)]));

	let joined = if start == 0 && end == all.len() {
		all
	} else {
		all[start..end].to_vec()
	};

	Ok(v1::Response { joined, count, next_batch })
}

/// The position after the room a pagination cursor names, absent when the token
/// is no cursor.
///
/// Rooms are ordered by the bytes of their IDs. A cursor of an earlier release
/// holds a whole ID, which compares alike.
fn start_after(rooms: &[OwnedRoomId], token: &str) -> Option<usize> {
	b64.decode(token)
		.ok()
		.filter(|cursor| cursor.starts_with(b"!"))
		.map(|cursor| rooms.partition_point(|room_id| cursor_bytes(room_id) <= cursor.as_slice()))
}

fn encode_cursor(room_id: &RoomId) -> String { b64.encode(cursor_bytes(room_id)) }

/// The part of a room ID a pagination cursor holds.
///
/// The cut keeps the order of room IDs. Only rooms that share all of it with the
/// last one on a page are passed over.
fn cursor_bytes(room_id: &RoomId) -> &[u8] {
	let bytes = room_id.as_bytes();

	bytes.get(..CURSOR_BYTES).unwrap_or(bytes)
}

#[cfg(test)]
mod tests {
	use tuwunel_core::utils::string::is_opaque_id;

	use super::*;

	#[test]
	fn a_cursor_is_an_opaque_id_that_resumes_after_its_room() {
		for len in [2, 31, 190, 191] {
			let rooms = ['a', 'b', 'c'].map(|last| room(len, last));

			rooms.iter().zip(1..).for_each(|(room_id, next)| {
				let token = encode_cursor(room_id);

				assert!(is_opaque_id(&token), "{len}: {token}");
				assert_eq!(start_after(&rooms, &token), Some(next), "{len}");
			});
		}
	}

	#[test]
	fn a_long_room_id_is_cut_to_fit() {
		for len in [192, 255] {
			let rooms = around(len);
			let token = encode_cursor(&rooms[1]);

			assert_eq!(token.len(), 255, "{len}");
			assert!(is_opaque_id(&token), "{len}: {token}");
			assert_eq!(start_after(&rooms, &token), Some(2), "{len}");
		}
	}

	#[test]
	fn a_whole_long_room_id_still_resumes() {
		let rooms = around(255);
		let token = b64.encode(rooms[1].as_bytes());

		assert_eq!(start_after(&rooms, &token), Some(2));
	}

	#[test]
	fn a_token_that_is_no_cursor_is_refused() {
		let rooms = around(20);

		for token in ["", "?", &b64.encode("hello"), &b64.encode("")] {
			assert_eq!(start_after(&rooms, token), None, "{token}");
		}
	}

	/// Three rooms in order, the middle one with an ID of `len` bytes.
	///
	/// The last differs from it within the bytes a cursor holds, so a cursor of
	/// the middle one tells them apart.
	fn around(len: usize) -> [OwnedRoomId; 3] { [room(3, '0'), room(len, 'a'), room(2, 's')] }

	fn room(len: usize, last: char) -> OwnedRoomId {
		let id = format!("!{}{last}", "r".repeat(len.saturating_sub(2)));

		OwnedRoomId::parse(id).expect("valid room ID")
	}
}
