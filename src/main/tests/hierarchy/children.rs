//! Tests which children a listing names.
//!
//! A room has to be a space to have any, whoever described it, and a request may
//! ask for the suggested ones alone. A peer asking about the space gets the same.

use reqwest::{Response, StatusCode};
use serde_json::json;
use tuwunel_core::{
	Result, err,
	http::{HeaderValue, Request, header::AUTHORIZATION},
	implement,
	ruma::{
		RoomId,
		api::federation::authentication::{XMatrix, XMatrixSigningInput},
	},
};

use super::{
	super::{client::accepted, refused::refused},
	World, boot_world, children_of, names, page, public, space, state_keys,
};

/// A room that is no space has no children, whoever described it.
///
/// Its child events are neither sent nor followed: when this server builds the
/// summary, when it reads the stored one, and when another server sent it. The
/// same event in a space names a child, if it gives a server to reach it by.
#[test]
fn only_a_space_has_children() -> Result {
	boot_world("hierarchy-children", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let plain = world
			.child(&space_id, &public("plain"), "a")
			.await?;

		world
			.child(&plain, &public("unlisted"), "a")
			.await?;

		world
			.link_remote(&space_id, "plain-remote", "b")
			.await?;

		world
			.link_remote(&space_id, "space-remote", "c")
			.await?;

		let ahead = world.standin.room("ahead")?;
		let behind = world.standin.room("behind")?;
		let remote = [ahead.as_str(), behind.as_str()];

		for request in ["built", "stored"] {
			let page = page(&world.reader, &space_id, "").await?;

			assert_eq!(children_of(&page, "plain")?, [""; 0], "{request}: a room of ours");
			assert_eq!(children_of(&page, "plain-remote")?, [""; 0], "{request}: a remote room");
			assert_eq!(children_of(&page, "space-remote")?, remote, "{request}, in their order");
			assert_eq!(
				names(&page),
				["root", "plain", "plain-remote", "space-remote", "ahead", "behind"],
				"{request}"
			);
		}

		Ok(())
	})
}

/// With `suggested_only`, a listing names only the suggested children.
///
/// It holds on the client route and the federation route. A request without it
/// gets every child again, so what is stored is not narrowed.
#[test]
fn suggested_only_names_only_suggested_children() -> Result {
	boot_world("hierarchy-suggested", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let suggested = world
			.child(&space_id, &public("suggested"), "a")
			.await?;

		let other = world
			.child(&space_id, &public("other"), "b")
			.await?;

		let every = [suggested.as_str(), other.as_str()];
		let ours = world.services.globals.server_name();
		let content = json!({ "via": [ours], "order": "a", "suggested": true });

		world
			.owner
			.put_state(&space_id, "m.space.child", every[0], &content)
			.await?;

		for (query, listed, children) in [
			("suggested_only=true", ["root", "suggested"].as_slice(), &every[..1]),
			("suggested_only=false", &["root", "suggested", "other"], &every),
		] {
			let page = page(&world.reader, &space_id, query).await?;
			let answer = accepted(world.ask(&space_id, query).await?).await?;
			let summaries = answer["children"].as_array().map(Vec::len);

			assert_eq!(names(&page), listed, "{query}");
			assert_eq!(children_of(&page, "root")?, children, "{query}");
			assert_eq!(state_keys(&answer["room"]), children, "{query}, over federation");
			assert_eq!(summaries, Some(children.len()), "{query}, over federation");
		}

		Ok(())
	})
}

/// A peer gets its answer for a space with a child that cannot be described.
///
/// The join rule of that room is one the server cannot write back. It is left
/// out of the answer, and asked for by itself it reads as missing.
#[test]
fn a_child_with_an_unknown_join_rule_is_left_out() -> Result {
	boot_world("hierarchy-join-rule", async |world| {
		let space_id = world.owner.create_room(&space("root")).await?;
		let odd = world
			.child(&space_id, &public("odd"), "a")
			.await?;

		world
			.child(&space_id, &public("plain"), "b")
			.await?;

		world
			.owner
			.put_state(&odd, "m.room.join_rules", "", &json!({ "join_rule": "org.example.odd" }))
			.await?;

		let answer = accepted(world.ask(&space_id, "").await?).await?;
		let children = answer["children"]
			.as_array()
			.into_iter()
			.flatten()
			.map(|child| &child["name"])
			.collect::<Vec<_>>();

		assert_eq!(children, ["plain"]);
		assert_eq!(answer["inaccessible_children"], json!([]));

		refused(world.ask(&odd, "").await?, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;

		Ok(())
	})
}

/// Asks for one room over federation, under this server's own name.
///
/// The server verifies its own signature without a key lookup.
#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn ask(&self, room_id: &RoomId, query: &str) -> Result<Response> {
	let ours = self.services.globals.server_name();
	let base = self.owner.base;
	let uri = format!("{base}/_matrix/federation/v1/hierarchy/{room_id}?{query}");
	let request = Request::builder().uri(&uri).body("")?;
	let input = XMatrixSigningInput::new(
		ours.to_owned(),
		ours.to_owned(),
		self.services.server_keys.keypair(),
	);

	let signature = XMatrix::sign_http_request(&request, input)
		.map_err(|e| err!("signing the request failed: {e}"))?;

	let response = self
		.services
		.client
		.clients
		.default
		.get(&uri)
		.header(AUTHORIZATION, HeaderValue::from(&signature))
		.send()
		.await?;

	Ok(response)
}
