use std::{
	collections::{BTreeMap, BTreeSet},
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
	events::room::member::MembershipState,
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

type Page = (Vec<SpaceHierarchyRoomsChunk>, bool);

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

	/// Page token of the previous listing, which this one continues.
	pub from: Option<&'a str>,

	/// Traverse from the server's perspective without federating and skip the
	/// per-user visibility gate, for admin callers.
	pub bypass_visibility: bool,
}

struct Walk<'a> {
	services: &'a Services,
	sender_user: &'a UserId,

	/// Whom access is checked for: the user, or this server for an admin.
	sender: Identifier<'a>,

	/// Rooms sent on earlier pages, which are followed but not sent again.
	sent: BTreeSet<ShortRoomId>,

	limit: usize,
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

	/// Number of rooms found for the page.
	found: usize,
}

struct Child {
	room_id: OwnedRoomId,
	via: Via,
	depth: usize,
}

/// What one step of a walk adds to the page.
///
/// `More` is the last step of its walk: it stands for every room that a full
/// page leaves to the next one.
#[expect(
	clippy::large_enum_variant,
	reason = "a step moves straight into the page"
)]
enum Step {
	/// Nothing: the room is out of reach, or was sent before.
	Passed,

	/// The next room of the page.
	Listed(SpaceHierarchyRoomsChunk),

	/// The page is full, and more rooms may follow.
	More,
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

	get_client_hierarchy(&services, HierarchyArgs {
		sender_user: body.sender_user(),
		room_id: &body.room_id,
		limit: limit.try_into().unwrap_or(10),
		max_depth: max_depth.try_into().unwrap_or(usize::MAX),
		suggested_only: body.suggested_only,
		from: body.from.as_deref(),
		bypass_visibility: false,
	})
	.await
}

/// Traverses a room hierarchy with the supplied visibility policy.
///
/// A space's rooms come right after it, before its next sibling. The page token
/// lists the rooms already sent, so it holds across changes to the space. It is
/// left out once nothing can follow. A full page waits for no other server, so
/// one empty page may end a listing.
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
		from,
		bypass_visibility,
	} = args;

	// An unlimited depth does not fit the token, which holds 0 for it.
	let token_depth: UInt = max_depth.try_into().unwrap_or_default();
	let token = from.map(PaginationToken::from_str).transpose()?;

	// Under other bounds the rooms already sent would come from another walk.
	if let Some(ref token) = token
		&& (token.suggested_only != suggested_only || token.max_depth != token_depth)
	{
		return Err!(Request(InvalidParam(
			"suggested_only and max_depth cannot change on paginated requests"
		)));
	}

	let skip_room_ids = token
		.map(|token| token.short_room_ids)
		.unwrap_or_default();

	// Admin callers traverse from the server's perspective and never federate,
	// so remote children surface as holes and the visibility gate is skipped.
	let sender = match bypass_visibility {
		| true => Identifier::ServerName(services.globals.server_name()),
		| false => Identifier::UserId(sender_user),
	};

	let walk = Walk {
		services,
		sender_user,
		sender,
		sent: skip_room_ids.iter().copied().collect(),
		limit,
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

	let (rooms, more) = once(ready(first))
		.chain(unfold(position, async |position| walk.step(position).await))
		.ready_fold(Page::default(), collect_step)
		.await;

	// The token holds every room sent so far, on this page and the earlier ones.
	// The next request walks from the root again and passes over them.
	let next_batch = more
		.then_async(async || -> Result<Option<PaginationToken>> {
			let next_skip = emitted_short_room_ids(services, &skip_room_ids, &rooms).await?;

			// A token that names no new room would return the same page for ever, as
			// after a limit of 0.
			let grew = next_skip.len() > skip_room_ids.len();
			let token = grew.then_some(PaginationToken {
				suggested_only,
				short_room_ids: next_skip,
				limit: limit.try_into().unwrap_or_default(),
				max_depth: token_depth,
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
///
/// A user is refused in the same words whether the room is missing, closed to
/// them, or they are banned from it. An admin still learns that it is missing.
#[implement(Walk, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self))]
async fn root(&self, room_id: &RoomId) -> Result<ParentSummary> {
	if self.is_banned(room_id).await {
		return refused();
	}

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
		| Err(e) if self.bypass_visibility || !e.is_not_found() => {
			debug_error!(?room_id, error = %e, "space hierarchy root");
			Err(e)
		},
		| Ok(Accessibility::Inaccessible) | Err(_) => refused(),
	}
}

fn refused() -> Result<ParentSummary> {
	Err!(Request(Forbidden(debug_error!(
		"The room does not exist, or you may not view it."
	))))
}

/// Tests whether the user is banned from the room.
///
/// Only a room this server is in counts: it would not hear of an unban in any
/// other.
#[implement(Walk, params = "<'_>")]
async fn is_banned(&self, room_id: &RoomId) -> bool {
	!self.bypass_visibility
		&& self
			.services
			.state_accessor
			.get_member(room_id, self.sender_user)
			.map(|member| member.is_ok_and(|member| member.membership == MembershipState::Ban))
			.await
		&& self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await
}

/// Looks at the next room, or ends the walk when none is left.
///
/// Behind a full page only what this server holds is looked at. The first room
/// that takes another server to describe ends the walk there, with more to come.
#[implement(Walk, params = "<'_>")]
#[tracing::instrument(level = "trace", skip_all)]
async fn step(&self, position: Position) -> Option<(Step, Position)> {
	let (Child { room_id, via, depth }, position) = position.next()?;

	if !is_nearer(&position.entered, &room_id, depth) {
		return Some((Step::Passed, position));
	}

	let full = position.found >= self.limit;
	let ask = full
		.is_false()
		.then_some(via.as_slice())
		.unwrap_or_default();

	match self
		.services
		.spaces
		.get_summary_and_children(&room_id, &self.sender, ask)
		.await
	{
		| Ok(Accessibility::Accessible(summary)) =>
			self.enter(room_id, depth, summary, position)
				.map(Some)
				.await,

		| Err(e) if !e.is_not_found() => {
			error!(?room_id, ?depth, error = %e, "space child error");

			Some((Step::Passed, position))
		},
		| Err(_) if full && !via.is_empty() => Some((Step::More, Position::default())),
		| Err(_) | Ok(Accessibility::Inaccessible) => {
			trace!(?room_id, ?depth, "child inaccessible or not found");

			Some((Step::Passed, position))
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
) -> (Step, Position) {
	let listed = !position.entered.contains_key(&room_id)
		&& is_summary_serializable(&summary)
		&& !self.is_sent(&room_id).await;

	if listed && position.found >= self.limit {
		return (Step::More, Position::default());
	}

	let summary = match self.suggested_only {
		| true => suggested_children(summary),
		| false => summary,
	};

	let children = self.children(&summary, depth);
	let position = position.entered(room_id, depth, children, listed);
	let step = listed
		.then(|| summary_to_chunk(summary))
		.map_or(Step::Passed, Step::Listed);

	(step, position)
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
fn entered<Children>(
	mut self,
	room_id: OwnedRoomId,
	depth: usize,
	children: Children,
	listed: bool,
) -> Self
where
	Children: DoubleEndedIterator<Item = Child>,
{
	self.entered.insert(room_id, depth);
	self.found = self.found.saturating_add(listed.into());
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

fn collect_step((mut rooms, more): Page, step: Step) -> Page {
	match step {
		| Step::Passed => (rooms, more),
		| Step::More => (rooms, true),
		| Step::Listed(room) => {
			rooms.push(room);

			(rooms, more)
		},
	}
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
