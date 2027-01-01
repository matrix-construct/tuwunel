#![allow(clippy::expect_used)]
#![allow(clippy::tests_outside_test_module)]

use futures::future::BoxFuture;
use tuwunel_core::{Err, Error, Result, boxed, err, ruma::UserId};
use tuwunel_service::Services;

use self::{
	auth_chain::{
		AncestorFailure, ancestor_failure, corrupt_chain_cache_rebuilds,
		current_state_auth_failure, unpolled_chain_stays_clear,
	},
	baseline::enabled_baseline,
	client::register,
	disabled::ignores_planted_memo,
	fixture::boot,
	helpers::{create_room, walks_in_flight},
	memo::{direct_memo_failure_is_miss, walk_over_an_unusable_memo_fetches},
	meta_rows::every_handle_of_a_fresh_room_has_a_meta_row,
	missing_rows::{
		missing_event_reverse, missing_frontier_pdu, missing_named_pdu, missing_state_diff,
	},
	resolution_gate::in_order_state,
	state_miss::{degree_one_state_miss, sibling_state_miss},
};

#[path = "state_local_build/auth_chain.rs"]
mod auth_chain;
#[path = "state_local_build/backfill.rs"]
mod backfill;
#[path = "state_local_build/baseline.rs"]
mod baseline;
mod client;
#[path = "state_local_build/derived.rs"]
mod derived;
#[path = "state_local_build/disabled.rs"]
mod disabled;
#[expect(dead_code)] // Membership routes are not driven here.
mod federation;
mod fixture;
#[path = "state_local_build/foreign_room.rs"]
mod foreign_room;
#[path = "client/get.rs"]
mod get;
#[path = "state_local_build/helpers.rs"]
mod helpers;
#[path = "state_local_build/memo.rs"]
mod memo;
#[path = "state_local_build/meta_rows.rs"]
mod meta_rows;
#[path = "state_local_build/missing_rows.rs"]
mod missing_rows;
#[path = "state_local_build/positional.rs"]
mod positional;
#[path = "state_local_build/prev_walk.rs"]
mod prev_walk;
#[path = "state_local_build/redelivery.rs"]
mod redelivery;
#[path = "sliding_sync/required_state.rs"]
mod required_state;
#[path = "state_local_build/resolution_gate.rs"]
mod resolution_gate;
#[path = "sliding_sync/resume.rs"]
mod resume;
#[path = "state_local_build/search.rs"]
mod search;
#[path = "fixture/sign.rs"]
mod sign;
mod sliding_sync;
#[path = "state_local_build/soft_fail.rs"]
mod soft_fail;
#[path = "state_local_build/state_miss.rs"]
mod state_miss;
#[path = "state_local_build/states.rs"]
mod states;
#[path = "client/sync.rs"]
mod sync;
#[path = "fixture/wait.rs"]
mod wait;

#[derive(Clone, Copy)]
enum Case {
	Disabled,
	MaxDisabled,
	LegacyDisabled,
	Baseline,
	MissingStateDiff,
	MissingEventReverse,
	MissingNamedPdu,
	MissingFrontierPdu,
	MissingAuthAncestor,
	CorruptChainCache,
	DirectMemoFailure,
	WalkMemoFailure,
	DegreeOneStateMiss,
	SiblingStateMiss,
	UnpolledChain,
	InteriorForkSentinel,
	V12ResolverFailure,
	CurrentStateAuthFailure,
	InOrderState,
	MetaRows,
}

const CASES: [Case; 20] = [
	Case::Disabled,
	Case::MaxDisabled,
	Case::LegacyDisabled,
	Case::Baseline,
	Case::MissingStateDiff,
	Case::MissingEventReverse,
	Case::MissingNamedPdu,
	Case::MissingFrontierPdu,
	Case::MissingAuthAncestor,
	Case::CorruptChainCache,
	Case::DirectMemoFailure,
	Case::WalkMemoFailure,
	Case::DegreeOneStateMiss,
	Case::SiblingStateMiss,
	Case::UnpolledChain,
	Case::InteriorForkSentinel,
	Case::V12ResolverFailure,
	Case::CurrentStateAuthFailure,
	Case::InOrderState,
	Case::MetaRows,
];

#[test]
fn state_local_build_paths() -> Result { CASES.into_iter().try_for_each(run_case) }

fn run_case(case: Case) -> Result {
	let name = case_name(case);
	let case_error = |error: Error| err!("state local build case {name} failed: {error}");
	let resolve_locally =
		format!("federation.resolve_state_locally={}", !matches!(case, Case::Disabled));

	let case_option = match case {
		| Case::MaxDisabled => Some("federation.resolve_state_locally_max=0"),
		| Case::LegacyDisabled => Some("resolve_state_locally_shadow=true"),
		| _ => None,
	};

	let options = ["logging.enable=false", resolve_locally.as_str()]
		.into_iter()
		.chain(case_option);

	boot(&format!("state-local-build-{name}"), options, async |services, base| {
		exercise(services, base, case).await
	})
	.map_err(case_error)
}

fn case_name(case: Case) -> &'static str {
	match case {
		| Case::Disabled => "disabled",
		| Case::MaxDisabled => "max-disabled",
		| Case::LegacyDisabled => "legacy-disabled",
		| Case::Baseline => "baseline",
		| Case::MissingStateDiff => "missing-state-diff",
		| Case::MissingEventReverse => "missing-event-reverse",
		| Case::MissingNamedPdu => "missing-named-pdu",
		| Case::MissingFrontierPdu => "missing-frontier-pdu",
		| Case::MissingAuthAncestor => "missing-auth-ancestor",
		| Case::CorruptChainCache => "corrupt-chain-cache",
		| Case::DirectMemoFailure => "direct-memo-failure",
		| Case::WalkMemoFailure => "walk-memo-failure",
		| Case::DegreeOneStateMiss => "degree-one-state-miss",
		| Case::SiblingStateMiss => "sibling-state-miss",
		| Case::UnpolledChain => "unpolled-chain",
		| Case::InteriorForkSentinel => "interior-fork-sentinel",
		| Case::V12ResolverFailure => "v12-resolver-failure",
		| Case::CurrentStateAuthFailure => "current-state-auth-failure",
		| Case::InOrderState => "in-order-state",
		| Case::MetaRows => "meta-rows",
	}
}

// size firewall
#[boxed]
async fn exercise<'a>(services: &'a Services, base: &'a str, case: Case) -> Result {
	let token = "state-local-build-access-token-0001";
	let user_id = register(services, "localbuild", token).await?;

	exercise_case(services, base, token, &user_id, case).await?;

	let in_flight = walks_in_flight(services);

	match in_flight {
		| 0 => Ok(()),
		| _ => Err!("a prev walk outlived its case, {in_flight} still in flight"),
	}
}

fn exercise_case<'a>(
	services: &'a Services,
	base: &'a str,
	token: &'a str,
	user_id: &'a UserId,
	case: Case,
) -> BoxFuture<'a, Result> {
	// size firewall
	match case {
		| Case::Baseline => Box::pin(enabled_baseline(services, base, token, user_id)),
		| Case::MissingStateDiff => Box::pin(missing_state_diff(services, base, token, user_id)),
		| Case::MissingEventReverse =>
			Box::pin(missing_event_reverse(services, base, token, user_id)),
		| Case::MissingNamedPdu => Box::pin(missing_named_pdu(services, base, token, user_id)),
		| Case::MissingFrontierPdu =>
			Box::pin(missing_frontier_pdu(services, base, token, user_id)),
		| Case::MissingAuthAncestor =>
			Box::pin(ancestor_failure(services, base, token, user_id, AncestorFailure::Missing)),
		| Case::CorruptChainCache =>
			Box::pin(corrupt_chain_cache_rebuilds(services, base, token, user_id)),
		| Case::DirectMemoFailure =>
			Box::pin(direct_memo_failure_is_miss(services, base, token, user_id)),
		| Case::WalkMemoFailure =>
			Box::pin(walk_over_an_unusable_memo_fetches(services, base, token, user_id)),
		| Case::DegreeOneStateMiss =>
			Box::pin(degree_one_state_miss(services, base, token, user_id)),
		| Case::SiblingStateMiss => Box::pin(sibling_state_miss(services, base, token, user_id)),
		| Case::UnpolledChain =>
			Box::pin(unpolled_chain_stays_clear(services, base, token, user_id)),
		| Case::InteriorForkSentinel => Box::pin(ancestor_failure(
			services,
			base,
			token,
			user_id,
			AncestorFailure::InteriorFork,
		)),
		| Case::V12ResolverFailure => Box::pin(ancestor_failure(
			services,
			base,
			token,
			user_id,
			AncestorFailure::V12InteriorFork,
		)),
		| Case::CurrentStateAuthFailure =>
			Box::pin(current_state_auth_failure(services, base, token, user_id)),
		| Case::InOrderState => Box::pin(in_order_state(services, base, token, user_id)),
		| Case::MetaRows =>
			Box::pin(every_handle_of_a_fresh_room_has_a_meta_row(services, base, token, user_id)),
		| Case::Disabled | Case::MaxDisabled | Case::LegacyDisabled => Box::pin(async move {
			let room_id = create_room(services, base, token).await?;

			ignores_planted_memo(services, user_id, &room_id).await
		}),
	}
}
