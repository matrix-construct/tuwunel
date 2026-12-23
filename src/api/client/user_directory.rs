use axum::extract::State;
use futures::{FutureExt, StreamExt, pin_mut};
use ruma::{
	OwnedUserId, UserId,
	api::client::user_directory::search_users::v3::{Request, Response, User},
	events::room::join_rules::JoinRule,
};
use tuwunel_core::{
	Result,
	utils::{
		BoolExt, FutureBoolExt,
		math::usize_from_ruma_bounded,
		stream::{BroadbandExt, IterStream, ReadyExt, WidebandExt},
	},
};
use tuwunel_service::Services;

use crate::Ruma;

// Tuwunel can handle a lot more results than synapse
const LIMIT_MAX: usize = 500;
const LIMIT_DEFAULT: usize = 10;

/// Searches known users at `POST /_matrix/client/r0/user_directory/search`.
///
/// Hides local users who neither belong to rooms with public join rules nor
/// share a room with the sender unless `directory.users.show_all_local` is
/// enabled. Hides appservice senders and users in exclusive appservice user
/// namespaces unless `directory.users.show_appservice` is enabled.
///
/// The user whose full ID or local name is the search term comes first, and the
/// rest follow in user ID order.
pub(crate) async fn search_users_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let sender_user = body.sender_user();
	let limit = usize_from_ruma_bounded(body.limit, LIMIT_DEFAULT, LIMIT_MAX);

	let search_term = body.search_term.to_lowercase();
	let exact = exact_match(&services, &search_term).await;
	let exact = exact.as_deref();
	let others = services
		.users
		.stream()
		.ready_filter(|&user_id| Some(user_id) != exact);

	let users = exact
		.into_iter()
		.stream()
		.chain(others)
		.ready_filter(|&user_id| user_id != sender_user)
		.map(ToOwned::to_owned)
		.wide_filter_map(async |user_id| {
			let display_name = services.profile.displayname(&user_id).await.ok();

			matches_term(&user_id, display_name.as_deref(), &search_term)
				.then_some((user_id, display_name))
		})
		.wide_filter_map(async |(user_id, display_name)| {
			should_show_user(&services, sender_user, &user_id)
				.await
				.then_async(async move || {
					let avatar_url = services.profile.avatar_url(&user_id).await.ok();

					User { user_id, display_name, avatar_url }
				})
				.await
		});

	pin_mut!(users);
	let results = users.by_ref().take(limit).collect().await;
	let limited = users.next().await.is_some();

	Ok(Response { results, limited })
}

/// Finds the account a search term names, by full user ID or by local name on
/// this server.
///
/// If the account is missing or its lookup fails, the scan alone serves the
/// search.
#[tracing::instrument(level = "trace", skip_all)]
async fn exact_match(services: &Services, search_term: &str) -> Option<OwnedUserId> {
	let server_name = services.globals.server_name();
	let user_id = UserId::parse_with_server_name(search_term, server_name).ok()?;

	services
		.users
		.exists(&user_id)
		.await
		.then_some(user_id)
}

fn matches_term(user_id: &UserId, display_name: Option<&str>, search_term: &str) -> bool {
	user_id
		.as_str()
		.to_lowercase()
		.contains(search_term)
		|| display_name.is_some_and(|name| name.to_lowercase().contains(search_term))
}

async fn should_show_user(
	services: &Services,
	sender_user: &UserId,
	target_user: &UserId,
) -> bool {
	let config = &services.server.config;

	if !config.directory.users.show_appservice
		&& services
			.appservice
			.is_exclusive_user_id(target_user)
			.await
	{
		return false;
	}

	if config.directory.users.show_all_local {
		return true;
	}

	let user_in_public_room = services
		.state_cache
		.rooms_joined(target_user)
		.map(ToOwned::to_owned)
		.broad_any(async |room_id| {
			services
				.state_accessor
				.get_join_rules(&room_id)
				.map(|rule| matches!(rule, JoinRule::Public))
				.await
		});

	let user_sees_user = services
		.state_cache
		.user_sees_user(sender_user, target_user);

	user_in_public_room.or(user_sees_user).await
}
