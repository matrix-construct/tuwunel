#![cfg(test)]

use clap::Parser;
use ruma::room_id;

use crate::{
	admin::AdminCommand, debug::DebugCommand, federation::FederationCommand,
	integrity::IntegrityCommand, media::MediaCommand, query::QueryCommand, server::ServerCommand,
};

#[test]
fn get_help_short() { get_help_inner("-h"); }

#[test]
fn get_help_long() { get_help_inner("--help"); }

#[test]
fn get_help_subcommand() { get_help_inner("help"); }

#[test]
fn delete_backups_requires_keep() {
	assert!(
		parse_err(&["argv[0] doesn't matter", "server", "delete-backups"]).contains("KEEP"),
		"deleting every backup must not be the default"
	);
}

#[test]
fn delete_range_requires_direction() {
	assert!(
		parse_err(&["argv[0] doesn't matter", "media", "delete-range", "7d"])
			.contains("--older-than|--newer-than"),
		"a direction flag must be required"
	);
}

#[test]
fn delete_range_rejects_both_directions() {
	assert!(
		parse_err(&[
			"argv[0] doesn't matter",
			"media",
			"delete-range",
			"7d",
			"--older-than",
			"--newer-than",
		])
		.contains("cannot be used with"),
		"the direction flags must be exclusive"
	);
}

#[test]
fn delete_range_accepts_one_direction() {
	for direction in ["--older-than", "-o"] {
		let AdminCommand::Media(MediaCommand::DeleteRange { older_than, newer_than, .. }) =
			parse_ok(&["argv[0] doesn't matter", "media", "delete-range", "7d", direction])
		else {
			panic!("{direction} must parse as a media delete-range command");
		};

		assert!(older_than, "{direction} must select the older-than direction");
		assert!(!newer_than, "{direction} must leave the newer-than direction unset");
	}
}

#[test]
fn federation_incoming_parse() {
	let command = parse_ok(&["argv[0] doesn't matter", "federation", "incoming-federation"]);

	assert!(
		matches!(command, AdminCommand::Federation(FederationCommand::IncomingFederation)),
		"incoming-federation must parse as a federation command"
	);
}

#[test]
fn debug_prev_walk_rooms_parse() {
	let cases: [(&[&str], _, _); 3] = [
		(&[], None, 20),
		(&["--limit", "5"], None, 5),
		(&["!room:example.org", "-l", "3"], Some(room_id!("!room:example.org")), 3),
	];

	let command = ["argv[0] doesn't matter", "debug", "prev-walk-rooms"];

	for (args, expected_room, expected_limit) in cases {
		let argv: Vec<_> = command.iter().chain(args).copied().collect();
		let AdminCommand::Debug(DebugCommand::PrevWalkRooms { room_id, limit }) = parse_ok(&argv)
		else {
			panic!("{argv:?} must parse as a debug prev-walk-rooms command");
		};

		assert_eq!(room_id.as_deref(), expected_room, "{argv:?} parsed the wrong room");
		assert_eq!(limit, expected_limit, "{argv:?} parsed the wrong limit");
	}

	let argv: Vec<_> = command.iter().chain(&["5"]).copied().collect();
	let error = parse_err(&argv);

	assert!(error.contains("ROOM_ID"), "a bare number must not pass for a limit");
}

#[test]
fn debug_manifold_estimate_parse() {
	let command = parse_ok(&["argv[0] doesn't matter", "debug", "manifold-estimate"]);

	assert!(
		matches!(command, AdminCommand::Debug(DebugCommand::ManifoldEstimate)),
		"manifold-estimate must parse as a debug command"
	);
}

#[test]
fn query_feds_parse() {
	for survey in ["version", "state", "head"] {
		let command =
			parse_ok(&["argv[0] doesn't matter", "query", "feds", survey, "!room:example.org"]);

		assert!(
			matches!(command, AdminCommand::Query(QueryCommand::Feds(_))),
			"{survey} must parse as a query feds command"
		);
	}
}

#[test]
fn query_feds_event_parse() {
	let command =
		parse_ok(&["argv[0] doesn't matter", "query", "feds", "event", "$event:example.org"]);

	assert!(matches!(command, AdminCommand::Query(QueryCommand::Feds(_))));
}

#[test]
fn query_feds_require_a_room() {
	for survey in ["version", "state", "head"] {
		assert!(
			parse_err(&["argv[0] doesn't matter", "query", "feds", survey]).contains("ROOM"),
			"{survey} must require a room"
		);
	}
}

#[test]
fn query_feds_reject_zero_width() {
	let error = parse_err(&[
		"argv[0] doesn't matter",
		"query",
		"feds",
		"version",
		"!room:example.org",
		"--width",
		"0",
	]);

	assert!(error.contains("invalid value '0'"), "a survey width must be nonzero");
}

#[test]
fn integrity_repair_parse() {
	let command = ["argv[0] doesn't matter", "integrity", "repair", "relation-index"];

	for (flag, confirmed) in [(None, false), (Some("--yes-i-know-what-im-doing"), true)] {
		let argv: Vec<_> = command.iter().copied().chain(flag).collect();
		let AdminCommand::Integrity(IntegrityCommand::Repair { name, yes_i_know_what_im_doing }) =
			parse_ok(&argv)
		else {
			panic!("{argv:?} must parse as an integrity repair command");
		};

		assert_eq!(name, "relation-index", "{argv:?} parsed the wrong check");
		assert_eq!(yes_i_know_what_im_doing, confirmed, "{argv:?} parsed the wrong confirmation");
	}

	let argv: Vec<_> = command
		.iter()
		.copied()
		.chain(["--yes-i-want-to-do-this"])
		.collect();

	assert!(
		parse_err(&argv).contains("unexpected argument"),
		"only the exact confirmation flag may confirm"
	);
}

#[test]
fn advance_count_parse() {
	for (floor, expected) in [(None, None), (Some("1797000000000"), Some(1_797_000_000_000))] {
		let argv: Vec<_> = ["argv[0] doesn't matter", "server", "advance-count"]
			.into_iter()
			.chain(floor)
			.collect();

		let AdminCommand::Server(ServerCommand::AdvanceCount { floor }) = parse_ok(&argv) else {
			panic!("{argv:?} must parse as a server advance-count command");
		};

		assert_eq!(floor, expected, "{argv:?} parsed the wrong floor");
	}

	assert!(
		parse_err(&["argv[0] doesn't matter", "server", "advance-count", "-1"])
			.contains("unexpected argument"),
		"a negative floor is refused"
	);
}

fn get_help_inner(input: &str) {
	let error = parse_err(&["argv[0] doesn't matter", input]);

	// Search for a handful of keywords that suggest the help printed properly
	assert!(error.contains("Usage:"));
	assert!(error.contains("Commands:"));
	assert!(error.contains("Options:"));
}

fn parse_err(argv: &[&str]) -> String {
	let Err(error) = AdminCommand::try_parse_from(argv) else {
		panic!("parsing {argv:?} must fail");
	};

	error.to_string()
}

fn parse_ok(argv: &[&str]) -> AdminCommand {
	AdminCommand::try_parse_from(argv)
		.unwrap_or_else(|error| panic!("parsing {argv:?} must succeed: {error}"))
}
