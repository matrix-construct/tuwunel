mod cache;
mod federation;
mod local;
mod pagination_token;
#[cfg(test)]
mod tests;

use std::{fmt::Debug, sync::Arc};

use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt};
use ruma::{
	OwnedEventId, OwnedRoomId, OwnedServerName, RoomId, ServerName, UserId,
	api::{
		client::space::SpaceHierarchyRoomsChunk,
		federation::space::SpaceHierarchyParentSummary as ParentSummary,
	},
	events::{
		StateEventType,
		space::child::{HierarchySpaceChildEvent as ChildEvent, SpaceChildEventContent},
	},
	room::{JoinRuleSummary, RestrictedSummary, RoomType},
	serde::Raw,
};
use tuwunel_core::{
	Err, Result, implement,
	utils::{
		future::{BoolExt, TryExtExt},
		stream::{BroadbandExt, IterStream, ReadyExt},
	},
};
use tuwunel_database::Map;
use tuwunel_matrix::Event;

pub use self::pagination_token::PaginationToken;
use self::{Accessibility::Accessible, cache::Cached};

pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Db,
}

struct Db {
	roomid_spacehierarchy: Arc<Map>,
}

#[expect(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Accessibility {
	Accessible(ParentSummary),
	Inaccessible,
}

/// Identifier used to check if rooms are accessible. None is used if you want
/// to return the room, no matter if accessible or not
#[derive(Debug)]
pub enum Identifier<'a> {
	UserId(&'a UserId),
	ServerName(&'a ServerName),
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			db: Db {
				roomid_spacehierarchy: args.db["roomid_spacehierarchy"].clone(),
			},
		}))
	}

	async fn clear_cache(&self) { self.db.roomid_spacehierarchy.clear_logged().await; }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Gets the summary of a space from local or remote (federation) sources.
///
/// Only a space comes with children. Any other room's child events are left
/// out here, whether the summary was built, stored or sent by another server.
#[implement(Service)]
#[tracing::instrument(
	name = "summary",
	level = "debug",
	ret(level = "trace")
	skip_all,
	fields(
		?room_id,
		?sender,
		via = via.len(),
	)
)]
pub async fn get_summary_and_children(
	&self,
	room_id: &RoomId,
	sender: &Identifier<'_>,
	via: &[OwnedServerName],
) -> Result<Accessibility> {
	debug_assert!(
		matches!(sender, Identifier::UserId(_)) || via.is_empty(),
		"The federation handler must not produce federation requests.",
	);

	self.get_summary_and_children_local(room_id, sender)
		.or_else(async |e| match e {
			| _ if !e.is_not_found() => Err(e),

			| _ if via.is_empty() =>
				Err!(Request(NotFound("Space room not found locally; not querying federation"))),

			| _ =>
				self.get_summary_and_children_federation(room_id, sender, via)
					.await,
		})
		.map_ok(without_stray_children)
		.await
}

fn without_stray_children(accessibility: Accessibility) -> Accessibility {
	match accessibility {
		| Accessible(ParentSummary { summary, .. })
			if summary.room_type != Some(RoomType::Space) =>
			Accessible(ParentSummary { summary, children_state: Vec::new() }),

		| accessibility => accessibility,
	}
}

/// Tests whether a room is a child of a space.
///
/// The parent has to be a space, and its child event has to name a server to
/// reach the room by. A failed read counts as no child.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn is_space_child(&self, space_id: &RoomId, room_id: &RoomId) -> bool {
	let state = &self.services.state_accessor;
	let is_linked = state
		.room_state_get_content(space_id, &StateEventType::SpaceChild, room_id.as_str())
		.map_ok_or(false, |content: SpaceChildEventContent| !content.via.is_empty());

	is_linked.await
		&& state
			.get_room_type(space_id)
			.map_ok_or(false, |room_type| room_type == RoomType::Space)
			.await
}

/// Whether this server is in the room, with a failed read returned as its
/// error.
///
/// An answer holds only until the next await, so each step that relies on one
/// asks again.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn resident(&self, room_id: &RoomId) -> Result<bool> {
	self.services
		.state_cache
		.server_in_room_result(self.services.globals.server_name(), room_id)
		.await
}

/// Simply returns the stripped m.space.child events of a room
#[implement(Service)]
fn get_space_child_events<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = impl Event> + Send + 'a {
	self.services
		.state_accessor
		.room_state_keys_with_ids(room_id, &StateEventType::SpaceChild)
		.ready_filter_map(Result::ok)
		.broad_filter_map(async |(state_key, event_id): (_, OwnedEventId)| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.map_ok(move |pdu| (state_key, pdu))
				.ok()
				.await
		})
		.ready_filter_map(|(state_key, pdu)| {
			let Ok(content) = pdu.get_content::<SpaceChildEventContent>() else {
				return None;
			};

			if content.via.is_empty() {
				return None;
			}

			if RoomId::parse(&state_key).is_err() {
				return None;
			}

			Some(pdu)
		})
}

/// Checks whether the sender can access the child room.
///
/// Anyone may see a room they can join or knock on, or whose history is world
/// readable. Any other room shows to its joined and invited users and to their
/// servers. A restricted room also shows to members of a room its rule names; a
/// rule that names none admits nobody uninvited, so it hides the room as an
/// invite-only one is hidden. A server the room's ACL denies sees nothing.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	ret,
	skip_all,
	fields(
		%current_room,
		?join_rule,
		world_readable,
		?sender,
	),
)]
async fn is_accessible_child(
	&self,
	current_room: &RoomId,
	join_rule: &JoinRuleSummary,
	world_readable: bool,
	sender: &Identifier<'_>,
) -> bool {
	if let Identifier::ServerName(server_name) = sender {
		// Checks if ACLs allow for the server to participate
		if self
			.services
			.event_handler
			.acl_check(server_name, current_room)
			.await
			.is_err()
		{
			return false;
		}
	}

	let open = matches!(
		join_rule,
		JoinRuleSummary::Public | JoinRuleSummary::Knock | JoinRuleSummary::KnockRestricted(_)
	);

	if open || world_readable {
		return true;
	}

	let joined_or_invited = match sender {
		| Identifier::ServerName(server_name) =>
			self.services
				.state_cache
				.server_joined_or_invited(server_name, current_room)
				.await,

		| Identifier::UserId(user_id) => {
			let is_joined = self
				.services
				.state_cache
				.is_joined(user_id, current_room);

			let is_invited = self
				.services
				.state_cache
				.is_invited(user_id, current_room);

			is_joined.or(is_invited).await
		},
	};

	if joined_or_invited {
		return true;
	}

	match join_rule {
		| JoinRuleSummary::Restricted(RestrictedSummary { allowed_room_ids }) =>
			allowed_room_ids
				.iter()
				.stream()
				.any(async |room| match sender {
					| Identifier::UserId(user) =>
						self.services
							.state_cache
							.is_joined(user, room)
							.await,

					| Identifier::ServerName(server) =>
						self.services
							.state_cache
							.server_in_room(server, room)
							.await,
				})
				.await,

		| _ => false, // Invite only, Private, or Custom join rule
	}
}

/// Returns the children a summary names, each with its `via` servers.
///
/// Every child counts, in the order of `children_state`. A caller that wants the
/// suggested ones alone narrows the summary first, by [`suggested_children`].
pub fn get_parent_children_via(
	parent: &ParentSummary,
) -> impl DoubleEndedIterator<Item = (OwnedRoomId, impl Iterator<Item = OwnedServerName>)> + '_ {
	parent
		.children_state
		.iter()
		.map(Raw::deserialize)
		.filter_map(Result::ok)
		.map(|ChildEvent { state_key, content, .. }: _| (state_key, content.via.into_iter()))
}

/// Leaves a summary only the children its space suggests.
///
/// It is for a summary about to be sent. A stored one keeps every child, since
/// it answers both kinds of request.
#[must_use]
pub fn suggested_children(mut parent: ParentSummary) -> ParentSummary {
	parent.children_state.retain(is_suggested);
	parent
}

/// Tests whether a child event links a room to its space.
///
/// One that gives no valid ID, or no server to reach the room by, links none.
fn links_a_room(child: &Raw<ChildEvent>) -> bool {
	child
		.deserialize()
		.is_ok_and(|child| !child.content.via.is_empty())
}

fn is_suggested(child: &Raw<ChildEvent>) -> bool {
	child
		.deserialize()
		.is_ok_and(|child| child.content.suggested)
}

/// Here because cannot implement `From` across ruma-federation-api and
/// ruma-client-api types
#[inline]
#[must_use]
pub fn summary_to_chunk(
	ParentSummary { children_state, summary }: ParentSummary,
) -> SpaceHierarchyRoomsChunk {
	SpaceHierarchyRoomsChunk { children_state, summary }
}

#[inline]
#[must_use]
pub fn is_summary_serializable(summary: &ParentSummary) -> bool {
	// Ignore case to workaround a Ruma issue which refuses to serialize unknown
	// join rule types.
	!matches!(summary.summary.join_rule, JoinRuleSummary::_Custom(_))
}
