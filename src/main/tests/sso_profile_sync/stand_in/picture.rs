use axum::{
	extract::{Path, State},
	http::{StatusCode, header::CONTENT_TYPE},
	response::{IntoResponse, Response},
};

use super::Shared;

pub(super) async fn picture(State(stand_in): Shared, Path(key): Path<String>) -> Response {
	stand_in
		.fetches
		.lock()
		.expect("fetch counts")
		.entry(key.clone())
		.and_modify(|count| *count = count.saturating_add(1))
		.or_insert(1);

	let bytes = stand_in
		.pictures
		.lock()
		.expect("pictures")
		.get(&key)
		.cloned();

	match bytes {
		| Some(bytes) => ([(CONTENT_TYPE, "image/png")], bytes).into_response(),
		| None => StatusCode::NOT_FOUND.into_response(),
	}
}
