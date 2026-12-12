//! Query encoding for client test paths.
//!
//! Kept apart from the client harness so only binaries declaring it compile it.

use serde_urlencoded::to_string;
use tuwunel_core::{Result, err, ruma::exports::serde::Serialize};

/// Append a query string to a client path.
///
/// Encoding matches `RequestBuilder::query`: JSON filters pass through as
/// supplied and `None` values omit their pairs. An empty query leaves the
/// path without a trailing question mark.
pub(crate) fn query_path(path: &str, query: &(impl Serialize + ?Sized)) -> Result<String> {
	let query =
		to_string(query).map_err(|error| err!("could not encode query for {path}: {error}"))?;

	if query.is_empty() {
		return Ok(path.to_owned());
	}

	Ok(format!("{path}?{query}"))
}
