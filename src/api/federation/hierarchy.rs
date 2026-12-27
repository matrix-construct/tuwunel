use axum::extract::State;
use ruma::{
	OwnedRoomId,
	api::federation::space::{
		SpaceHierarchyParentSummary as ParentSummary,
		get_hierarchy::v1::{Request, Response},
	},
	room::RoomSummary,
};
use tuwunel_core::{
	Err, Result,
	utils::stream::{IterStream, ReadyExt, WidebandExt},
};
use tuwunel_service::{
	Services,
	rooms::spaces::{
		Accessibility::{self, Accessible, Inaccessible},
		Identifier, get_parent_children_via, is_summary_serializable, suggested_children,
	},
};

use crate::Ruma;

type Children = (Vec<RoomSummary>, Vec<OwnedRoomId>);

/// # `GET /_matrix/federation/v1/hierarchy/{roomId}`
///
/// Gets the space tree in a depth-first manner to locate child rooms of a given
/// space.
pub(crate) async fn get_hierarchy_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	if !services.metadata.exists(&body.room_id).await {
		return Err!(Request(NotFound("Room does not exist.")));
	}

	let sender = Identifier::ServerName(body.origin());
	let room = match services
		.spaces
		.get_summary_and_children(&body.room_id, &sender, &[])
		.await?
	{
		| Accessible(room) if is_summary_serializable(&room) => room,
		| Accessible(_) | Inaccessible =>
			return Err!(Request(NotFound("The requested room is inaccessible"))),
	};

	let room = match body.suggested_only {
		| true => suggested_children(room),
		| false => room,
	};

	let (children, inaccessible_children) = children(&services, &room, &sender).await;

	Ok(Response { room, children, inaccessible_children })
}

/// Splits a space's children into those `sender` may see and those it may not.
///
/// A child this server cannot describe is in neither: one it knows nothing of,
/// or one whose join rule it cannot write back.
#[tracing::instrument(level = "debug", skip_all)]
async fn children(
	services: &Services,
	room: &ParentSummary,
	sender: &Identifier<'_>,
) -> Children {
	get_parent_children_via(room)
		.stream()
		.wide_filter_map(async |(child, _via)| {
			let summary = services
				.spaces
				.get_summary_and_children(&child, sender, &[])
				.await
				.ok()?;

			Some((child, summary))
		})
		.ready_fold(Children::default(), with_child)
		.await
}

fn with_child(
	(mut children, mut inaccessible): Children,
	(room_id, summary): (OwnedRoomId, Accessibility),
) -> Children {
	match summary {
		| Inaccessible => inaccessible.push(room_id),
		| Accessible(room) if is_summary_serializable(&room) => children.push(room.summary),
		| Accessible(_) => (),
	}

	(children, inaccessible)
}
