use std::borrow::Cow;

use futures::StreamExt;
use ruma::{
	OwnedUserId, RoomId, UserId,
	api::client::filter::{FilterDefinition, UrlFilter},
	events::{AnyGlobalAccountDataEvent, AnyRawAccountDataEvent, AnyRoomAccountDataEvent},
	serde::{JsonObject, Raw},
};
use serde::Deserialize;
use tuwunel_core::{
	extract_variant, is_equal_to,
	utils::{BoolExt, ReadyExt, future::OptionFutureExt},
};
use tuwunel_matrix::event::Matches;
use tuwunel_service::Services;

use super::Params;
use crate::is_empty_account_data_event;

type GlobalEvents = Vec<Raw<AnyGlobalAccountDataEvent>>;

type RoomEvents = Vec<Raw<AnyRoomAccountDataEvent>>;

#[derive(Deserialize)]
struct Named<'a> {
	#[serde(borrow, rename = "type")]
	kind: Cow<'a, str>,
}

/// Collects the user's global account data that the client is due.
///
/// That is what changed after `since` and no later than the response's own
/// position, as far as the filter admits it.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn collect_global(
	Params {
		services,
		requester,
		since,
		next_batch,
		filter,
		..
	}: Params<'_>,
) -> GlobalEvents {
	let filter = &filter.account_data;
	let (types, not_types) = (filter.types.as_deref(), &filter.not_types);

	if !can_admit(types, not_types, filter.senders.as_deref()) {
		return Vec::new();
	}

	let typed = names_types(types, not_types);

	services
		.account_data
		.changes_since(None, requester.user_id, since, Some(next_batch))
		.ready_filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Global))
		.ready_filter(|event| is_due(event, since))
		.ready_filter(|event| !typed || has_type(event, |kind| filter.matches(kind)))
		.collect()
		.await
}

/// Collects the user's account data on a room that the client is due.
///
/// That is what changed after `since`. A room joined since then also gives what
/// the user had stored on it before, such as a tag set at the invite.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn collect_in_room(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	filter: &FilterDefinition,
	joined_since_last_sync: bool,
	since: u64,
) -> RoomEvents {
	let filter = &filter.room.account_data;
	let (types, not_types) = (filter.types.as_deref(), &filter.not_types);

	if !can_admit(types, not_types, filter.senders.as_deref()) || !filter.matches(room_id) {
		return Vec::new();
	}

	let typed = names_types(types, not_types);
	let admits = |event: &Raw<_>| {
		(!typed || has_type(event, |kind| filter.matches(kind)))
			&& filter
				.url_filter
				.as_ref()
				.is_none_or(|wanted| has_url(event) == matches!(wanted, UrlFilter::EventsWithUrl))
	};

	let account_data = &services.account_data;

	// An initial sync reads from the start in any case.
	let fresh_join = joined_since_last_sync && since != 0;

	fresh_join
		.then_async(|| {
			account_data
				.current_in_room(room_id, sender_user, since)
				.ready_filter(admits)
				.collect()
		})
		.unwrap_or_else_async(|| {
			account_data
				.changes_since(Some(room_id), sender_user, since, None)
				.ready_filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
				.ready_filter(|event| is_due(event, since))
				.ready_filter(admits)
				.collect()
		})
		.await
}

/// Returns whether a filter can admit any account data, so that a section the
/// client switched off is never read.
///
/// These events carry no sender, so an allow list of senders admits none. Lists
/// that cancel out in a rarer way pass here, and then hide each event.
fn can_admit(
	types: Option<&[String]>,
	not_types: &[String],
	senders: Option<&[OwnedUserId]>,
) -> bool {
	senders.is_none()
		&& types.is_none_or(|types| !types.is_empty())
		&& !not_types.iter().any(is_equal_to!("*"))
}

fn names_types(types: Option<&[String]>, not_types: &[String]) -> bool {
	types.is_some() || !not_types.is_empty()
}

/// Returns whether the client is owed a changed event.
///
/// A deletion, which leaves empty content, means nothing to a client that syncs
/// from the start.
fn is_due<T>(event: &Raw<T>, since: u64) -> bool {
	since != 0 || !is_empty_account_data_event(event)
}

fn has_type<T>(event: &Raw<T>, admits: impl FnOnce(&str) -> bool) -> bool {
	event
		.deserialize_as_unchecked()
		.is_ok_and(|Named { kind }| admits(&kind))
}

fn has_url<T>(event: &Raw<T>) -> bool {
	event
		.get_field("content")
		.is_ok_and(|content: Option<JsonObject>| {
			content.is_some_and(|content| content.contains_key("url"))
		})
}
