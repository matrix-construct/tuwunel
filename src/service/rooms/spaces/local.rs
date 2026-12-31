use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{join, join4, join5},
};
use ruma::{
	RoomId,
	api::federation::space::SpaceHierarchyParentSummary as ParentSummary,
	events::space::child::HierarchySpaceChildEvent,
	room::{JoinRuleSummary, RoomSummary},
	serde::Raw,
};
use tuwunel_core::{
	Err, Error, Result, debug, error, implement,
	utils::{future::TryExtExt, timepoint_has_passed},
};
use tuwunel_matrix::Event;

use super::{Accessibility, Cached, Identifier, cache::Provenance};

type Children = Vec<Raw<HierarchySpaceChildEvent>>;
type ChildOrder = (Option<HierarchySpaceChildEvent>, Option<String>);

/// Gets the summary of a space using solely local information.
#[implement(super::Service)]
#[tracing::instrument(name = "local", level = "debug", skip_all)]
pub(super) async fn get_summary_and_children_local(
	&self,
	current_room: &RoomId,
	sender: &Identifier<'_>,
) -> Result<Accessibility> {
	use Accessibility::{Accessible, Inaccessible};

	let local = self.resident(current_room).await?;

	match self.cache_get(current_room).await {
		| Err(e) if !e.is_not_found() => {
			error!(?current_room, "cache error: {e}");
			return Err(e);
		},
		| Ok(Cached {
			expires,
			summary: Some(cached),
			provenance,
		}) if !timepoint_has_passed(expires)
			&& cached.summary.room_id == current_room
			&& matches!(
				(local, provenance),
				(true, Provenance::Local) | (false, Provenance::Remote)
			) =>
		{
			debug!(?current_room, ?expires, "cache hit");
			let accessible = self
				.is_accessible_child(
					current_room,
					&cached.summary.join_rule,
					cached.summary.world_readable,
					sender,
				)
				.await;

			#[cfg(test)]
			let accessible = super::tests::after_cached_access(accessible).await;

			let still_local = self.resident(current_room).await?;

			if local == still_local {
				return Ok(accessible
					.then_some(Accessible(cached))
					.unwrap_or(Inaccessible));
			}

			if !still_local {
				return Err!(Request(NotFound("Space room not found locally.")));
			}
		},
		| Ok(Cached { expires, summary: None, .. }) if !timepoint_has_passed(expires) => {
			// Cache negative: try local computation below.
			debug!(?current_room, ?expires, "negative cache hit");
		},
		| _ => {
			// Cache miss, expired, or negative: try local computation below.
			debug!(?current_room, "no usable cache entry");
		},
	}

	let local = self.resident(current_room).await?;

	if !local {
		debug!(?current_room, "no local membership; defer to federation");
		return Err!(Request(NotFound("Space room not found locally.")));
	}

	let children_state = self
		.get_space_child_events(current_room)
		.map(Event::into_format)
		.collect()
		.map(sort_children)
		.await;

	let summary = self
		.get_room_summary(current_room, children_state, sender)
		.boxed() // size firewall
		.await;

	match summary {
		| Ok(Inaccessible) => self.cache_put(current_room, None, Provenance::Local),
		| Ok(Accessible(ref summary)) =>
			self.cache_put(current_room, Some(summary), Provenance::Local),
		| _ => (),
	}

	summary
}

/// Orders a space's children as the spec orders them.
///
/// Children with a valid `order` come first, by that order; ties, and the
/// children without one, go by `origin_server_ts` and then `state_key`. A child
/// that does not deserialize sorts before all of them, by its raw state key.
pub(super) fn sort_children(mut children: Children) -> Children {
	children.sort_by_cached_key(child_order);
	children
}

/// Keys a child by the child itself, or by its raw state key when it does not
/// deserialize.
fn child_order(child: &Raw<HierarchySpaceChildEvent>) -> ChildOrder {
	match child.deserialize() {
		| Ok(child) => (Some(child), None),
		| Err(_) => (None, child.get_field("state_key").ok().flatten()),
	}
}

#[implement(super::Service)]
pub(super) async fn get_room_summary(
	&self,
	room_id: &RoomId,
	children_state: Children,
	sender: &Identifier<'_>,
) -> Result<Accessibility, Error> {
	let join_rule = self
		.services
		.state_accessor
		.get_join_rules(room_id);

	let world_readable = self
		.services
		.state_accessor
		.is_world_readable(room_id);

	let (join_rule, world_readable) = join(join_rule, world_readable).await;
	let join_rule = join_rule.into();

	let is_accessible_child = self
		.is_accessible_child(room_id, &join_rule, world_readable, sender)
		.await;

	if !is_accessible_child {
		return Ok(Accessibility::Inaccessible);
	}

	let summary = self
		.room_summary(room_id, join_rule, world_readable)
		.await;

	Ok(Accessibility::Accessible(ParentSummary { children_state, summary }))
}

/// Builds the summary of a room this server is in, from the room's current
/// state.
///
/// Access is the caller's to decide, by the join rule and world-readability it
/// passes on. An optional field that cannot be read is left out, and a member
/// count that cannot be read is zero.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, join_rule))]
pub async fn room_summary(
	&self,
	room_id: &RoomId,
	join_rule: JoinRuleSummary,
	world_readable: bool,
) -> RoomSummary {
	let canonical_alias = self
		.services
		.state_accessor
		.get_canonical_alias(room_id)
		.ok();

	let name = self
		.services
		.state_accessor
		.get_name(room_id)
		.ok();

	let topic = self
		.services
		.state_accessor
		.get_room_topic(room_id)
		.ok();

	let avatar_url = self
		.services
		.state_accessor
		.get_avatar(room_id)
		.map_ok(|content| content.url)
		.ok();

	let room_type = self
		.services
		.state_accessor
		.get_room_type(room_id)
		.ok();

	let (canonical_alias, name, topic, avatar_url, room_type) =
		join5(canonical_alias, name, topic, avatar_url, room_type).await;

	// Two rounds overlay in the layout; one nine-way join holds every read at once.
	let guest_can_join = self
		.services
		.state_accessor
		.guest_can_join(room_id);

	let num_joined_members = self
		.services
		.state_cache
		.room_joined_count(room_id)
		.unwrap_or(0);

	let room_version = self.services.state.get_room_version(room_id).ok();

	let encryption = self
		.services
		.state_accessor
		.get_room_encryption(room_id)
		.ok();

	let (guest_can_join, num_joined_members, room_version, encryption) =
		join4(guest_can_join, num_joined_members, room_version, encryption).await;

	RoomSummary {
		avatar_url: avatar_url.flatten(),
		canonical_alias,
		name,
		topic,
		world_readable,
		guest_can_join,
		room_type,
		encryption,
		room_version,
		room_id: room_id.to_owned(),
		num_joined_members: num_joined_members.try_into().unwrap_or_default(),
		join_rule,
	}
}
