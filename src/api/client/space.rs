use std::{
	collections::{BTreeMap, BTreeSet},
	convert::identity,
	str::FromStr,
};

use axum::extract::State;
use futures::{
	FutureExt, StreamExt, TryStreamExt,
	future::ready,
	stream::{once, unfold},
};
use ruma::{
	OwnedRoomId, OwnedServerName, RoomId, UInt, UserId,
	api::{
		client::space::{
			SpaceHierarchyRoomsChunk,
			get_hierarchy::v1::{Request, Response},
		},
		federation::space::SpaceHierarchyParentSummary as ParentSummary,
	},
};
use tuwunel_core::{
	Err, Result, debug_error, error, implement,
	smallvec::SmallVec,
	trace,
	utils::{
		BoolExt,
		stream::{IterStream, ReadyExt},
	},
};
use tuwunel_service::{
	Services,
	rooms::{
		short::ShortRoomId,
		spaces::{
			Accessibility, Identifier, PaginationToken, get_parent_children_via,
			is_summary_serializable, suggested_children, summary_to_chunk,
		},
	},
};

use crate::RumaInline;

type Via = SmallVec<[OwnedServerName; 1]>;

/// Inputs for [`get_client_hierarchy`], shared by the client-server
/// `/hierarchy` route and the admin room-hierarchy endpoint.
pub struct HierarchyArgs<'a> {
	/// User requesting the room hierarchy.
	pub sender_user: &'a UserId,

	/// Root room of the hierarchy traversal.
	pub room_id: &'a RoomId,

	/// Maximum number of rooms returned on the page.
	pub limit: usize,

	/// Maximum depth to traverse below the root room.
	pub max_depth: usize,

	/// Whether only suggested children are listed and followed.
	pub suggested_only: bool,

	/// Short room IDs omitted from the returned page.
	pub skip_room_ids: &'a [ShortRoomId],

	/// Traverse from the server's perspective without federating and skip the
	/// per-user visibility gate, for admin callers.
	pub bypass_visibility: bool,
}

struct Walk<'a> {
	services: &'a Services,
	/// Whom access is checked for: the user, or this server for an admin.
	sender: Identifier<'a>,

	/// Rooms sent on earlier pages, which are followed but not sent again.
	sent: BTreeSet<ShortRoomId>,

	max_depth: usize,
	suggested_only: bool,
	bypass_visibility: bool,
}

#[derive(Default)]
struct Position {
	/// Rooms still to look at, the next one last.
	ahead: Vec<Child>,

	/// The smallest depth each room was entered at.
	entered: BTreeMap<OwnedRoomId, usize>,
}

struct Child {
	room_id: OwnedRoomId,
	via: Via,
	depth: usize,
}

/// # `GET /_matrix/client/v1/rooms/{room_id}/hierarchy`
///
/// Paginates over the space tree in a depth-first manner to locate child rooms
/// of a given space.
pub(crate) async fn get_hierarchy_route(
	State(services): State<crate::State>,
	body: RumaInline<Request>,
) -> Result<Response> {
	let limit = body
		.limit
		.unwrap_or_else(|| UInt::from(10_u32))
		.min(UInt::from(100_u32));

	let max_depth = body
		.max_depth
		.unwrap_or_else(|| UInt::from(3_u32))
		.min(UInt::from(10_u32));

	let key = body
		.from
		.as_ref()
		.and_then(|s| PaginationToken::from_str(s).ok());

	// Under other bounds the rooms already sent would come from another walk.
	if let Some(ref token) = key
		&& (token.suggested_only != body.suggested_only || token.max_depth != max_depth)
	{
		return Err!(Request(InvalidParam(
			"suggested_only and max_depth cannot change on paginated requests"
		)));
	}

	get_client_hierarchy(&services, HierarchyArgs {
		sender_user: body.sender_user(),
		room_id: &body.room_id,
		limit: limit.try_into().unwrap_or(10),
		max_depth: max_depth.try_into().unwrap_or(usize::MAX),
		suggested_only: body.suggested_only,
		skip_room_ids: key
			.as_ref()
			.map(|t| t.short_room_ids.as_slice())
			.unwrap_or_default(),
		bypass_visibility: false,
	})
	.await
}

/// Traverses a room hierarchy with the supplied visibility policy.
///
/// A space's rooms come right after it, before its next sibling. The page token
/// lists the rooms already sent, so it holds across changes to the space.
///
/// Administrator visibility bypass uses the server's perspective without federating.
pub async fn get_client_hierarchy(
	services: &Services,
	args: HierarchyArgs<'_>,
) -> Result<Response> {
	let HierarchyArgs {
		sender_user,
		room_id,
		limit,
		max_depth,
		suggested_only,
		skip_room_ids,
		bypass_visibility,
	} = args;

	// Admin callers traverse from the server's perspective and never federate,
	// so remote children surface as holes and the visibility gate is skipped.
	let sender = match bypass_visibility {
		| true => Identifier::ServerName(services.globals.server_name()),
		| false => Identifier::UserId(sender_user),
	};

	let walk = Walk {
		services,
		sender,
		sent: skip_room_ids.iter().copied().collect(),
		max_depth,
		suggested_only,
		bypass_visibility,
	};

	// Fetch the root room up front so we can return precise errors for
	// inaccessibility rather than silently dropping it.
	let root = walk.root(room_id).await?;
	let (first, position) = walk
		.enter(room_id.to_owned(), 0, root, Position::default())
		.await;

	let rooms = once(ready(first))
		.chain(unfold(position, async |position| walk.step(position).await))
		.ready_filter_map(identity)
		.take(limit)
		.collect::<Vec<_>>()
		.await;

	// The token holds every room sent so far, on this page and the earlier ones.
	// The next request walks from the root again and passes over them.
	let next_batch = (limit > 0 && rooms.len() >= limit)
		.then_async(async || -> Result<Option<PaginationToken>> {
			let next_skip = emitted_short_room_ids(services, skip_room_ids, &rooms).await?;

			// A token that names no new room would return the same page for ever, as
			// after a limit of 0.
			let grew = next_skip.len() > skip_room_ids.len();
			let token = grew.then_some(PaginationToken {
				suggested_only,
				short_room_ids: next_skip,
				limit: limit.try_into().unwrap_or_default(),
				max_depth: max_depth.try_into().unwrap_or_default(),
			});

			Ok(token)
		})
		.await
		.transpose()?
		.flatten()
		.as_ref()
		.map(ToString::to_string);

	Ok(Response { rooms, next_batch })
}

/// Fetches the summary of the room the walk starts at.
#[implement(Walk, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self))]
async fn root(&self, room_id: &RoomId) -> Result<ParentSummary> {
	// A v12 room id carries no server name, so fall back to any via recorded from
	// an invite rather than declining to federate at all.
	let via: Via = match room_id.server_name() {
		| _ if self.bypass_visibility => Via::new(),
		| Some(server) => [server.to_owned()].into(),
		| None =>
			self.services
				.state_cache
				.servers_invite_via(room_id)
				.collect()
				.await,
	};

	match self
		.services
		.spaces
		.get_summary_and_children(room_id, &self.sender, &via)
		.await
	{
		| Ok(Accessibility::Accessible(summary)) => Ok(summary),
		| Err(e) => {
			debug_error!(?room_id, error = %e, "space hierarchy root");
			Err(e)
		},
		| Ok(Accessibility::Inaccessible) =>
			Err!(Request(Forbidden(debug_error!("The requested room is inaccessible.")))),
	}
}

/// Looks at the next room, or ends the walk when none is left.
#[implement(Walk, params = "<'_>")]
#[tracing::instrument(level = "trace", skip_all)]
async fn step(&self, position: Position) -> Option<(Option<SpaceHierarchyRoomsChunk>, Position)> {
	let (Child { room_id, via, depth }, position) = position.next()?;

	if !is_nearer(&position.entered, &room_id, depth) {
		return Some((None, position));
	}

	match self
		.services
		.spaces
		.get_summary_and_children(&room_id, &self.sender, &via)
		.await
	{
		| Ok(Accessibility::Accessible(summary)) =>
			self.enter(room_id, depth, summary, position)
				.map(Some)
				.await,

		| Err(e) if !e.is_not_found() => {
			error!(?room_id, ?depth, error = %e, "space child error");

			Some((None, position))
		},
		| Err(_) | Ok(Accessibility::Inaccessible) => {
			trace!(?room_id, ?depth, "child inaccessible or not found");

			Some((None, position))
		},
	}
}

/// Puts a room on the page if it belongs there, and its children ahead.
///
/// A room met again nearer to the root is not listed twice, but its children
/// are looked at again: the longer path may have cut them off.
#[implement(Walk, params = "<'_>")]
async fn enter(
	&self,
	room_id: OwnedRoomId,
	depth: usize,
	summary: ParentSummary,
	position: Position,
) -> (Option<SpaceHierarchyRoomsChunk>, Position) {
	let listed = !position.entered.contains_key(&room_id)
		&& is_summary_serializable(&summary)
		&& !self.is_sent(&room_id).await;

	let summary = match self.suggested_only {
		| true => suggested_children(summary),
		| false => summary,
	};

	let children = self.children(&summary, depth);
	let position = position.entered(room_id, depth, children);
	let room = listed.then(|| summary_to_chunk(summary));

	(room, position)
}

#[implement(Walk, params = "<'_>")]
#[tracing::instrument(level = "trace", skip(self))]
async fn is_sent(&self, room_id: &RoomId) -> bool {
	!self.sent.is_empty()
		&& self
			.services
			.short
			.get_shortroomid(room_id)
			.map(|short_id| short_id.is_ok_and(|short_id| self.sent.contains(&short_id)))
			.await
}

#[implement(Walk, params = "<'_>")]
fn children(
	&self,
	summary: &ParentSummary,
	depth: usize,
) -> impl DoubleEndedIterator<Item = Child> {
	let federates = !self.bypass_visibility;

	depth
		.lt(&self.max_depth)
		.then(|| get_parent_children_via(summary))
		.into_iter()
		.flatten()
		.map(move |(room_id, via)| Child {
			room_id,
			via: via.filter(|_| federates).collect(),
			depth: depth.saturating_add(1),
		})
}

#[implement(Position)]
fn next(mut self) -> Option<(Child, Self)> {
	let child = self.ahead.pop()?;

	Some((child, self))
}

/// Records a room as entered, and puts its children ahead of those waiting.
///
/// They go on in reverse, since the last one is taken first.
#[implement(Position)]
fn entered<Children>(mut self, room_id: OwnedRoomId, depth: usize, children: Children) -> Self
where
	Children: DoubleEndedIterator<Item = Child>,
{
	self.entered.insert(room_id, depth);
	self.ahead.extend(
		children
			.filter(|child| is_nearer(&self.entered, &child.room_id, child.depth))
			.rev(),
	);

	self
}

fn is_nearer(entered: &BTreeMap<OwnedRoomId, usize>, room_id: &RoomId, depth: usize) -> bool {
	entered
		.get(room_id)
		.is_none_or(|entered| depth < *entered)
}

/// Returns the short IDs of every room emitted so far, the earlier pages' skip
/// set followed by this page's rooms.
///
/// Each room's short ID is created when missing: a room in a remote hierarchy
/// this server never touched has none yet, and dropping it from the skip set
/// would make the next page emit the same rooms under the same token forever.
async fn emitted_short_room_ids(
	services: &Services,
	skip_room_ids: &[ShortRoomId],
	rooms: &[SpaceHierarchyRoomsChunk],
) -> Result<Vec<ShortRoomId>> {
	skip_room_ids
		.iter()
		.copied()
		.map(Ok)
		.stream()
		.chain(rooms.iter().stream().then(async |chunk| {
			services
				.short
				.get_or_create_shortroomid(&chunk.summary.room_id)
				.await
		}))
		.try_collect()
		.await
}
