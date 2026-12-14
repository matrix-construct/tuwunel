use axum::{
	extract::{Path, State},
	http::{
		StatusCode,
		header::{CONTENT_TYPE, LOCATION},
	},
	response::{IntoResponse, Response},
};

use super::Shared;

pub(super) async fn redirect(State(stand_in): Shared, Path(key): Path<String>) -> Response {
	let target = stand_in
		.redirects
		.lock()
		.expect("redirects")
		.get(&key)
		.cloned();

	let Some(target) = target else {
		return StatusCode::NOT_FOUND.into_response();
	};

	let picture = stand_in
		.pictures
		.lock()
		.expect("pictures")
		.get(&key)
		.cloned()
		.unwrap_or_default();

	let headers = [(LOCATION, target), (CONTENT_TYPE, "image/png".to_owned())];

	(StatusCode::TEMPORARY_REDIRECT, headers, picture).into_response()
}
