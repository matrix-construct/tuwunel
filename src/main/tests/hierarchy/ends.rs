//! Tests where a listing ends, and which page tokens continue one.
//!
//! A full page waits for no other server, so the page after it can be empty.

use std::sync::atomic::Ordering::SeqCst;

use reqwest::StatusCode;
use serde_json::Value;
use tuwunel_core::{Result, ruma::RoomId};

use super::{
	super::{client::field, refused::refused},
	World, boot_world, listing, names, page, private, public,
};

/// Only a page that more rooms may follow carries a token.
///
/// A room the reader may not see is no reason for one. A room that only another
/// server can describe is, and that server is not asked before the page is
/// sent; when it has no answer, one empty page ends the listing.
#[test]
fn the_last_page_has_no_token() -> Result {
	boot_world("hierarchy-ends", async |world| {
		let space_id = world.space_of_one().await?;

		world
			.child(&space_id, &public("two"), "b")
			.await?;

		world
			.child(&space_id, &private("unseen"), "c")
			.await?;

		let whole = page(&world.reader, &space_id, "limit=3").await?;

		assert_eq!(names(&whole), ["root", "one", "two"]);
		assert_eq!(whole.get("next_batch"), None, "only a hidden room follows");

		let first = page(&world.reader, &space_id, "limit=2").await?;
		let last = after(world, &space_id, &first, "limit=2").await?;

		assert_eq!(names(&first), ["root", "one"]);
		assert_eq!(names(&last), ["two"]);
		assert_eq!(last.get("next_batch"), None, "nothing follows");

		world
			.link_remote(&space_id, "silent", "d")
			.await?;

		let asked = || world.standin.asked.load(SeqCst);
		let full = page(&world.reader, &space_id, "limit=3").await?;

		assert_eq!(names(&full), ["root", "one", "two"]);
		assert_eq!(asked(), 0, "a full page waited for another server");

		let empty = after(world, &space_id, &full, "limit=3").await?;

		assert_eq!(asked(), 1, "the next page asks the other server");
		assert_eq!(names(&empty), [""; 0]);
		assert_eq!(empty.get("next_batch"), None, "nothing is left to ask for");

		Ok(())
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn after(
	world: &World<'_>,
	space_id: &RoomId,
	before: &Value,
	query: &str,
) -> Result<Value> {
	let token = field(before, "next_batch")?;

	page(&world.reader, space_id, &format!("{query}&from={token}")).await
}

/// A token the server cannot read, or one of another request, is refused.
///
/// Another depth, or `suggested_only`, makes another request.
#[test]
fn an_unknown_token_is_refused() -> Result {
	boot_world("hierarchy-tokens", async |world| {
		let space_id = world.space_of_one().await?;

		let first = page(&world.reader, &space_id, "limit=1").await?;
		let token = field(&first, "next_batch")?;
		let partly = format!("x,{token}");

		let deeper = format!("{token}&max_depth=2");
		let narrower = format!("{token}&suggested_only=true");

		for from in ["nonsense", &partly, &deeper, &narrower] {
			let response = listing(&world.reader, &space_id, &format!("from={from}")).await?;

			refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
		}

		Ok(())
	})
}
