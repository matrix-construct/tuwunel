//! Configures room creation, access, and lifecycle.
//!
//! Defaults govern newly created rooms and supported versions. Dedicated
//! settings cover joins, invites, relations, redaction, policy servers, and
//! extremities.

use regex::RegexSet;
use ruma::RoomVersionId;
use serde::Deserialize;
use serde_json::Value;
use tuwunel_macros::config_example_generator;

use super::true_fn;

/// Room creation, versions and lifecycle
///
/// Defaults for rooms created here (version, federation, power levels), who
/// may create rooms and aliases, which room versions this server accepts,
/// and what happens when users leave. Creation defaults apply only to rooms
/// created after a change. The room directory is configured separately in
/// `[global.directory.rooms]`.
///
/// Sub-sections:
///
/// - `[global.rooms.delayed_events]`: events scheduled to be sent later
///   (MSC4140).
/// - `[global.rooms.extremities]`: forward-extremity pruning.
/// - `[global.rooms.invites]`: invite restrictions and automatic acceptance.
/// - `[global.rooms.joins]`: server selection when joining remote rooms.
/// - `[global.rooms.policy_server]`: room policy servers (MSC4284).
/// - `[global.rooms.redaction]`: redaction, retained originals, erasure.
/// - `[global.rooms.relations]`: optional edit and reference bundles.
///
/// Tips:
/// - Startup fails when `default_version` names a version that is not
///   enabled. Stable versions (6 and later) always are; 3 to 5 only while
///   `allow_unstable_versions` is on (the default).
/// - `default_power_level_content_override` must be a table, such as
///   `{ users_default = 50 }`; any other value fails startup.
/// - `forbidden_alias_names` entries are regular expressions. An entry that
///   reads as a dotted name draws a startup warning; escape the dot
///   (`"a\\.b"`) to match it literally.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms",
	group = "true",
	ignore = "delayed_events extremities invites joins policy_server redaction relations"
)]
pub struct Rooms {
	/// Sets the default `m.federate` property for newly created rooms when the
	/// client does not request one.
	///
	/// When both this setting and `federation.enable` are false, we always
	/// override the client-requested `m.federate` value to false. Rooms
	/// permanently retain the setting chosen at creation, so changing this
	/// value affects only new rooms.
	///
	/// reloadable: yes
	/// legacy: federate_created_rooms
	#[serde(default = "true_fn")]
	pub federate_by_default: bool,

	/// Calls `/forget` on the user's behalf whenever they leave a room.
	///
	/// This implements
	/// [MSC4267](https://github.com/matrix-org/matrix-spec-proposals/pull/4267),
	/// automatically forgetting rooms on leave.
	///
	/// reloadable: yes
	/// legacy: forget_forced_upon_leave
	#[serde(default)]
	pub forget_forced_upon_leave: bool,

	/// Requires local departures to be forgotten before pruning a room.
	///
	/// Disabling this lets `prune-empty` delete rooms local users left without
	/// forgetting. Its force option bypasses this protection; local joins,
	/// invites, and pending knocks always prevent pruning.
	///
	/// reloadable: yes
	/// default: true
	#[serde(default = "true_fn")]
	pub prune_require_forgotten: bool,

	/// Allows standard users to create rooms.
	///
	/// Appservices and admins can always create rooms.
	///
	/// reloadable: yes
	/// legacy: allow_room_creation
	#[serde(default = "true_fn")]
	pub allow_creation: bool,

	/// Allows standard users to create room aliases.
	///
	/// Appservices and admins can always create room aliases.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: allow_room_alias_creation
	#[serde(default = "true_fn")]
	pub allow_alias_creation: bool,

	/// Allows joining or creating room versions we do not officially support.
	///
	/// Unstable versions may have flawed specifications or a non-conforming
	/// implementation, so correct operation is not guaranteed even when
	/// incorrect behavior is tolerable or unnoticed. We officially support
	/// versions 6 and later, with slightly experimental support for versions 3
	/// through 5 that works in practice. Set to false to disable these
	/// unsupported versions.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: allow_unstable_room_versions
	#[serde(default = "true_fn")]
	pub allow_unstable_versions: bool,

	/// Enables experimental room versions for developer use.
	///
	/// Unlike unstable versions, these may be under development, prototype
	/// specification changes, or present serious risks to server operation or
	/// database integrity. Set to true only for developer use.
	///
	/// reloadable: yes
	/// legacy: allow_experimental_room_versions
	#[serde(default)]
	pub allow_experimental_versions: bool,

	/// Selects the room version used by default when creating rooms.
	///
	/// The default follows the specification but may follow developer
	/// recommendations.
	/// Override it only with an understanding that doing so precludes updates
	/// to newer versions.
	///
	/// reloadable: yes
	/// legacy: default_room_version
	#[serde(default = "default_default_version")]
	pub default_version: RoomVersionId,

	/// Sets default power-level overrides for newly created rooms.
	///
	/// This uses the client `/createRoom` parameter's
	/// `power_level_content_override` shape and is merged before per-request
	/// overrides, so clients can still override it per room. Only new rooms
	/// are affected. Top-level keys replace wholesale rather than deep-merge,
	/// matching the client parameter: `users` or `events` replaces that entire
	/// computed default submap.
	///
	/// reloadable: yes
	/// default: unset
	/// config-example: { users_default = 50 }
	/// legacy: default_power_level_content_override
	#[serde(default)]
	pub default_power_level_content_override: Option<Value>,

	/// Deactivates users who try to join banned rooms or rooms on forbidden
	/// servers.
	///
	/// A local user who is not an admin is deactivated when a join, invite or
	/// knock request names a banned room or a room whose ID names a forbidden
	/// server, directly or through an alias that resolves to it. The request is
	/// refused as well. Deactivation makes the user leave all rooms. An alias
	/// on a forbidden server cannot be resolved, so a join or knock through one
	/// is refused without deactivating the user.
	///
	/// A server is forbidden when `federation.forbidden_remote_server_names`
	/// lists it or an active `federation.allowed_remote_server_names_experimental`
	/// omits it. Federation activity such as remote invites does not trigger
	/// deactivation, nor does an alias that only matches `forbidden_alias_names`,
	/// an invite already refused by `rooms.invites.block_non_admin`, or a
	/// membership event sent as room state.
	///
	/// It can remove the need for admin intervention when banned lists contain
	/// only toxic rooms or servers that no good-faith user would try to join.
	/// The default is false because rooms may be banned for non-moderation
	/// reasons and this performs full account deactivation.
	///
	/// reloadable: yes
	/// legacy: auto_deactivate_banned_room_attempts
	#[serde(default)]
	pub auto_deactivate_banned_room_attempts: bool,

	/// Forbids room aliases and room IDs matching listed regular expressions.
	///
	/// Patterns can use regular expressions or simple words for containment
	/// matches, as in the example. Checks run on room alias creation and
	/// custom room ID creation, with startup warnings for existing database
	/// aliases with forbidden aliases or IDs.
	///
	/// reloadable: yes
	/// example: ["19dollarfortnitecards", "b[4a]droom", "badphrase"]
	///
	/// default: []
	/// legacy: forbidden_alias_names
	#[serde(default, with = "serde_regex")]
	pub forbidden_alias_names: RegexSet,

	/// Deletes rooms after the last local user leaves.
	///
	/// This experimental feature is disabled by default to avoid surprises,
	/// but deployments conserving space may enable it; it may default to true
	/// in a future release. Some paths that remove the last local user do not
	/// yet invoke deletion, so a room can remain afterward.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: delete_rooms_after_leave
	#[serde(default)]
	pub delete_after_leave: bool,

	/// Settings for rooms delayed events.
	///
	/// display: section
	#[serde(default)]
	pub delayed_events: DelayedEvents,

	/// Settings for rooms extremities.
	///
	/// display: section
	#[serde(default)]
	pub extremities: Extremities,

	/// Settings for rooms invites.
	///
	/// display: section
	#[serde(default)]
	pub invites: Invites,

	/// Settings for rooms joins.
	///
	/// display: section
	#[serde(default)]
	pub joins: Joins,

	/// Settings for rooms policy server.
	///
	/// display: section
	#[serde(default)]
	pub policy_server: PolicyServer,

	/// Settings for rooms redaction.
	///
	/// display: section
	#[serde(default)]
	pub redaction: Redaction,

	/// Settings for rooms relations.
	///
	/// display: section
	#[serde(default)]
	pub relations: Relations,
}

/// Delayed events (MSC4140)
///
/// Lets clients schedule an event to be sent later, then restart its delay,
/// cancel it or send it early. Element Call schedules a leave this way, so a
/// caller whose client crashes still leaves the call. Scheduled events
/// survive a restart, and any that fell due meanwhile are sent on startup.
///
/// Tips:
/// - Setting either limit to 0 disables delayed events and stops
///   advertising them to clients.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.delayed_events",
	group = "true"
)]
pub struct DelayedEvents {
	/// Limits how far ahead an event may be scheduled, in seconds.
	///
	/// reloadable: yes
	/// default: 86400
	#[serde(default = "default_max_delay_s")]
	pub max_delay_s: u64,

	/// Limits how many events one user may have scheduled at once.
	///
	/// reloadable: yes
	/// default: 100
	#[serde(default = "default_max_scheduled")]
	pub max_scheduled: usize,

	/// Checks a change to the sender's own membership against the room's
	/// rules when it is scheduled, as every other delayed event is.
	///
	/// When false, such a change is checked only when it is sent, which lets
	/// a user schedule a join they could not make yet.
	///
	/// reloadable: yes
	/// default: true
	#[serde(default = "true_fn")]
	pub check_own_membership: bool,
}

/// Forward-extremity pruning
///
/// Forward extremities are a room's newest events that no later event
/// references yet; events this server creates cite them as `prev_events`.
/// Busy federated rooms can pile them up, so these keys trim the set while
/// incoming federation events are processed. The defaults suit most servers.
///
/// Tips:
/// - `!admin rooms list-extremities` and `!admin rooms prune-extremities`
///   inspect and trim one room on demand.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.extremities",
	group = "true"
)]
pub struct Extremities {
	/// Sets the soft cap on forward extremities tracked per room.
	///
	/// When applying an incoming federation event would exceed this cap, we
	/// prune the least useful leaves from the tracked frontier until it meets
	/// the cap. Pruned events remain stored and referenceable by other
	/// servers; we only stop citing them as frontier tips. Events created by
	/// this server are never pruned, and 0 disables automatic pruning.
	///
	/// reloadable: yes
	/// default: 60
	/// legacy: forward_extremities_max
	#[serde(default = "default_max")]
	pub max: usize,

	/// Sets the emergency bound on a room's forward extremities.
	///
	/// A larger frontier is cut down to this bound in one step, ignoring the
	/// per-event pruning batch limit. Values at or below
	/// `rooms.extremities.max` remove pacing entirely and prune straight to
	/// the cap.
	///
	/// reloadable: yes
	/// default: 256
	/// legacy: forward_extremities_emergency_max
	#[serde(default = "default_emergency_max")]
	pub emergency_max: usize,

	/// Limits forward extremities pruned by one incoming event between the
	/// soft cap and emergency bound.
	///
	/// This spreads convergence across events to bound each event's work. A
	/// value of 0 stops paced pruning and leaves only the emergency bound.
	///
	/// reloadable: yes
	/// default: 32
	/// legacy: forward_extremities_prune_batch
	#[serde(default = "default_prune_batch")]
	pub prune_batch: usize,
}

/// Room invites
///
/// Restricts who may send and receive invites, and can accept invites on
/// users' behalf. At the defaults neither applies: invites follow the normal
/// room rules and wait for the user to answer.
///
/// Tips:
/// - `auto_accept_direct_only` and `auto_accept_local_only` only narrow
///   `auto_accept`; with `auto_accept = false` they do nothing.
/// - `auto_accept` on its own also accepts invites from users on other
///   servers, joining local users to remote rooms; add
///   `auto_accept_local_only` to prevent that.
/// - These keys do not filter by server. To refuse everything from a
///   server, invites included, use `federation.forbidden_remote_server_names`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.invites",
	group = "true"
)]
pub struct Invites {
	/// Blocks non-admin local users from sending local or remote invites and
	/// non-admin users from receiving remote invites.
	///
	/// Admins can always send and receive all room invites.
	///
	/// reloadable: yes
	/// legacy: block_non_admin_invites
	#[serde(default)]
	pub block_non_admin: bool,

	/// Automatically joins local users to any room they are invited to.
	///
	/// The join runs in the background once the invite is recorded, and is
	/// retried for a short while when a federated invite has not yet settled
	/// on the inviting server. Users who are deactivated, suspended, or locked
	/// are never joined.
	///
	/// reloadable: yes
	/// legacy: auto_accept_invites
	#[serde(default)]
	pub auto_accept: bool,

	/// Restricts automatic invite acceptance to direct-message invites.
	///
	/// This restricts `rooms.invites.auto_accept`. The invite must carry
	/// `is_direct` in its membership content, which clients set when starting
	/// a direct chat. Invites to any other room are left for the user to
	/// answer.
	///
	/// reloadable: yes
	/// legacy: auto_accept_invites_direct_only
	#[serde(default)]
	pub auto_accept_direct_only: bool,

	/// Restricts automatic invite acceptance to invites sent by local users.
	///
	/// This restricts `rooms.invites.auto_accept`. Invites arriving from
	/// another server are left for the user to answer.
	///
	/// reloadable: yes
	/// legacy: auto_accept_invites_local_only
	#[serde(default)]
	pub auto_accept_local_only: bool,
}

/// Joining remote rooms
///
/// Controls which resident servers this server asks, and how many, when
/// joining a room through other servers. At the defaults, servers matching
/// `matrix\.org` are tried last and a join request gives up after three
/// failed attempts.
///
/// Tips:
/// - `deprioritize_servers` entries are regular expressions matched against
///   server names. An entry that reads as a dotted name draws a startup
///   warning; write `"example\\.org"`, not `"example.org"`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.joins",
	group = "true"
)]
pub struct Joins {
	/// Lists server names to try last when joining rooms.
	///
	/// Client-requested joins through these servers try them last, which can
	/// prevent failed joins caused by a particular server's timeouts.
	///
	/// reloadable: yes
	/// default: ["matrix\.org"]
	/// config-example: ["matrix\\.org"]
	/// legacy: deprioritize_joins_through_servers
	#[serde(
		default = "default_deprioritize_servers",
		with = "serde_regex"
	)]
	pub deprioritize_servers: RegexSet,

	/// Limits `make_join` requests within each join attempt.
	///
	/// Each request tries a different server, with each server tried only once
	/// per attempt. Servers can be retried when the entire join request is
	/// retried.
	///
	/// reloadable: yes
	/// default: 48
	/// legacy: max_make_join_attempts_per_join_attempt
	#[serde(default = "default_max_make_join_per_attempt")]
	pub max_make_join_per_attempt: usize,

	/// Limits join attempts per client join request.
	///
	/// Each attempt contains one or more `make_join` requests bounded by
	/// `rooms.joins.max_make_join_per_attempt` and one `send_join` request, which
	/// a join through an invite sends on to the invite's other servers when it
	/// fails.
	/// Additional attempts let more servers act as the join server before
	/// returning the last error to the client. None is made once another server
	/// has refused the user, or 30 seconds after the first attempt began.
	/// The default exceeds one while limiting the risk of exceeding the
	/// client's request timeout, although exceeding it may sometimes be
	/// unavoidable.
	///
	/// reloadable: yes
	/// default: 3
	/// legacy: max_join_attempts_per_join_request
	#[serde(default = "default_max_attempts_per_request")]
	pub max_attempts_per_request: usize,
}

/// Room policy servers (MSC4284)
///
/// A room can name a policy server in its `m.room.policy` state event; that
/// server is asked to sign each event before it federates. On by default,
/// since the specification requires every server in such a room to take
/// part: an outgoing event the policy server does not sign is not sent and
/// the client request fails, and an incoming one is soft-failed.
///
/// Tips:
/// - A refusal is always honoured. `fail_open = true` lets events through
///   when the policy server gives no verdict; together with a small
///   `request_timeout` it sends after a short wait when the policy server is
///   slow or down.
/// - A local user's leave, a kick or a ban is sent even when the policy
///   server gives no verdict, so an outage never traps users in a room.
/// - Each request can take up to `request_timeout`. Messages sent to one
///   room wait behind each other's requests, and a state change, membership
///   change or redaction holds back everything else in the room until its own
///   request is answered.
/// - `advisory_room_versions`, `fail_open` and `request_timeout` have no
///   effect while `enable = false`.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.policy_server",
	group = "true"
)]
pub struct PolicyServer {
	/// Takes part in room policy servers under
	/// [MSC4284](https://github.com/matrix-org/matrix-spec-proposals/pull/4284).
	///
	/// For a room with a valid `m.room.policy` state event, each outgoing
	/// event is sent to the policy server's federation `/sign` endpoint before
	/// it federates, and incoming events are checked for its signature.
	/// Turning this off is not recommended: other servers in the room keep
	/// enforcing, so local users see events the rest of the room hides, and
	/// events sent from here are soft-failed elsewhere when the policy server
	/// would have refused them.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: enable_policy_servers
	#[serde(default = "true_fn")]
	pub enable: bool,

	/// Applies policy servers in rooms whose version treats the signature as
	/// advisory.
	///
	/// In these versions an event without a valid policy-server signature is
	/// soft-failed rather than failing authorization: version 12 and every
	/// earlier version. False ignores policy servers in those rooms only.
	///
	/// reloadable: yes
	/// default: true
	#[serde(default = "true_fn")]
	pub advisory_room_versions: bool,

	/// Lets events through when the policy server gives no verdict.
	///
	/// By default an outgoing event is not sent, and an incoming one is
	/// soft-failed, unless the policy server signs it. When true, an event
	/// passes when the policy server cannot be reached, times out, is backed
	/// off, answers with an error other than a refusal, or returns a signature
	/// that fails verification, and when this server's configuration forbids
	/// contacting it. A refusal is honoured either way.
	///
	/// reloadable: yes
	/// default: false
	#[serde(default)]
	pub fail_open: bool,

	/// Sets the policy-server request timeout in seconds under
	/// [MSC4284](https://github.com/matrix-org/matrix-spec-proposals/pull/4284).
	///
	/// This applies to outbound `/sign` calls and inbound signature fetches. A
	/// local send waits up to this long for its signature, and later messages
	/// sent to the same room wait behind it.
	///
	/// reloadable: yes
	/// default: 30
	/// legacy: policy_server_request_timeout
	#[serde(default = "default_request_timeout")]
	pub request_timeout: u64,
}

/// Redaction, retained originals and erasure
///
/// Governs redactions and what survives them. By default the server keeps
/// each redacted event's original content for 60 days, readable by server
/// admins and by users whose power level reaches `redact`, and serves erased
/// users' events as pruned copies to servers that had no user in the room.
///
/// Tips:
/// - `retention_seconds = 0` keeps originals forever; otherwise expired
///   originals are removed in an hourly pass.
/// - Turning off `save_unredacted_events` stops new copies only; copies
///   already kept stay until `retention_seconds` expires them.
/// - `thread_latest_reply_search_limit = 0` fails startup.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.redaction",
	group = "true"
)]
pub struct Redaction {
	/// Limits relation rows read to replace a redacted latest thread reply.
	///
	/// Missing, malformed, unrelated, and redacted events consume the budget
	/// before event filtering. When it runs out, the thread summary is omitted.
	///
	/// reloadable: yes
	/// default: 1024
	/// legacy: thread_latest_reply_search_limit
	#[serde(default = "default_thread_latest_reply_search_limit")]
	pub thread_latest_reply_search_limit: usize,

	/// Saves original events before applying redactions.
	///
	/// Retrieve them with `admin debug get-retained-pdu` or
	/// [MSC2815](https://github.com/matrix-org/matrix-spec-proposals/pull/2815).
	///
	/// reloadable: yes
	/// default: true
	/// legacy: save_unredacted_events
	#[serde(default = "true_fn")]
	pub save_unredacted_events: bool,

	/// Sets the redaction retention period in seconds.
	///
	/// By default the unredacted events are stored for 60 days.
	///
	/// reloadable: yes
	/// default: 5184000
	/// legacy: redaction_retention_seconds
	#[serde(default = "default_retention_seconds")]
	pub retention_seconds: u64,

	/// Allows users with `redact` power level to request unredacted events
	/// under
	/// [MSC2815](https://github.com/matrix-org/matrix-spec-proposals/pull/2815).
	///
	/// Server admins can request unredacted events regardless of this setting.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: allow_room_admins_to_request_unredacted_events
	#[serde(default = "true_fn")]
	pub allow_room_admins_to_request_unredacted_events: bool,

	/// Prevents local users from sending redactions.
	///
	/// This check does not apply to server admins.
	///
	/// reloadable: yes
	/// legacy: disable_local_redactions
	#[serde(default)]
	pub disable_local: bool,

	/// Serves erased senders' events as pruned copies over federation under
	/// [MSC4025](https://github.com/matrix-org/matrix-spec-proposals/pull/4025).
	///
	/// A requesting server retains the unredacted view only when one of its
	/// users was joined in the room state at the event. Join handshakes are
	/// not gated.
	///
	/// reloadable: yes
	/// default: true
	/// legacy: enforce_erasure_over_federation
	#[serde(default = "true_fn")]
	pub enforce_erasure_over_federation: bool,
}

/// Relation bundles
///
/// Adds optional edit and reference summaries to events served to clients.
/// Both are off by default; most clients build these themselves, so enable
/// one only for a client that relies on it. Thread summaries are always
/// bundled; only their own search limit applies to them.
#[expect(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Copy, Debug, Deserialize)]
#[config_example_generator(
	filename = "tuwunel-example.toml",
	section = "global.rooms.relations",
	group = "true"
)]
pub struct Relations {
	/// Bundles the latest message edit under
	/// [MSC3925](https://github.com/matrix-org/matrix-spec-proposals/pull/3925).
	///
	/// Client read endpoints fold an event's newest valid edit into
	/// `unsigned.m.relations` as the full replacement event. An edit the
	/// requester may not see is passed over for the one before it.
	///
	/// This is opt-in and disabled by default because most clients
	/// reconstruct the summary locally. Each served event costs one typed
	/// index seek. An event with edits also costs a read of the edit, of the
	/// requester's ignore list, and of the state the edit is visible in.
	///
	/// A sync timeline that is not `limited` folds none in and costs no seek,
	/// since later edits arrive as events of their own.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: bundle_edit_relations
	#[serde(default)]
	pub bundle_edits: bool,

	/// Limits index rows read to find the edit bundled on an event.
	///
	/// Rows are read from the newest on, each naming one edit, until one is
	/// valid and visible to the requester; edits that are neither spend the
	/// limit too, and beyond it no edit is bundled. Zero bundles none.
	///
	/// reloadable: yes
	/// default: 1024
	#[serde(default = "default_edit_search_limit")]
	pub edit_search_limit: usize,

	/// Bundles reference relations under
	/// [MSC2675](https://github.com/matrix-org/matrix-spec-proposals/pull/2675)
	/// and
	/// [MSC3267](https://github.com/matrix-org/matrix-spec-proposals/pull/3267).
	///
	/// Client read endpoints fold every `m.reference` relation the requester
	/// may see into `unsigned.m.relations` as
	/// `{ chunk: [{ event_id }, ...] }`. An event with more of them than
	/// `reference_search_limit` gets no list at all.
	///
	/// This is disabled by default because no common client reads the list;
	/// they resolve the references of polls, beacons and verification
	/// themselves. Each served event costs one typed index seek. An event with
	/// references also costs a read of the requester's ignore list and, for
	/// each reference, a read of the event and of the state it is visible in.
	///
	/// A sync timeline that is not `limited` gets no list and costs no seek,
	/// since later references arrive as events of their own.
	///
	/// reloadable: yes
	/// default: false
	/// legacy: bundle_reference_relations
	#[serde(default)]
	pub bundle_references: bool,

	/// Limits the references bundled on an event.
	///
	/// An event with more index rows than this gets no list rather than a cut
	/// one; clients page through `/relations` instead. References the requester
	/// may not see count too, since the rows are counted before any is loaded.
	/// To bundle every list, set it higher than any event has references. Zero
	/// bundles none.
	///
	/// reloadable: yes
	/// default: 1024
	#[serde(default = "default_reference_search_limit")]
	pub reference_search_limit: usize,

	/// Limits relation rows read to rebuild one thread summary for a
	/// requester.
	///
	/// A requester who ignores a thread participant, or who may not see the
	/// thread's latest reply, gets the summary rebuilt from at most this many
	/// of the root's newest relation rows; missing, unrelated, and redacted
	/// events consume the budget. Hidden replies beyond it stay in the reply
	/// count, and when no reply the requester may see is within it, the
	/// summary is omitted.
	///
	/// reloadable: yes
	/// default: 1024
	#[serde(default = "default_thread_summary_search_limit")]
	pub thread_summary_search_limit: usize,
}

impl Default for Rooms {
	fn default() -> Self {
		Self {
			federate_by_default: true_fn(),
			forget_forced_upon_leave: Default::default(),
			prune_require_forgotten: true_fn(),
			allow_creation: true_fn(),
			allow_alias_creation: true_fn(),
			allow_unstable_versions: true_fn(),
			allow_experimental_versions: Default::default(),
			default_version: default_default_version(),
			default_power_level_content_override: Default::default(),
			auto_deactivate_banned_room_attempts: Default::default(),
			forbidden_alias_names: Default::default(),
			delete_after_leave: Default::default(),
			delayed_events: DelayedEvents::default(),
			extremities: Extremities::default(),
			invites: Invites::default(),
			joins: Joins::default(),
			policy_server: PolicyServer::default(),
			redaction: Redaction::default(),
			relations: Relations::default(),
		}
	}
}

impl Default for DelayedEvents {
	fn default() -> Self {
		Self {
			max_delay_s: default_max_delay_s(),
			max_scheduled: default_max_scheduled(),
			check_own_membership: true_fn(),
		}
	}
}

impl Default for Extremities {
	fn default() -> Self {
		Self {
			max: default_max(),
			emergency_max: default_emergency_max(),
			prune_batch: default_prune_batch(),
		}
	}
}

impl Default for Joins {
	fn default() -> Self {
		Self {
			deprioritize_servers: default_deprioritize_servers(),
			max_make_join_per_attempt: default_max_make_join_per_attempt(),
			max_attempts_per_request: default_max_attempts_per_request(),
		}
	}
}

impl Default for PolicyServer {
	fn default() -> Self {
		Self {
			enable: true_fn(),
			advisory_room_versions: true_fn(),
			fail_open: Default::default(),
			request_timeout: default_request_timeout(),
		}
	}
}

impl Default for Relations {
	fn default() -> Self {
		Self {
			bundle_edits: false,
			edit_search_limit: default_edit_search_limit(),
			bundle_references: false,
			reference_search_limit: default_reference_search_limit(),
			thread_summary_search_limit: default_thread_summary_search_limit(),
		}
	}
}

impl Default for Redaction {
	fn default() -> Self {
		Self {
			thread_latest_reply_search_limit: default_thread_latest_reply_search_limit(),
			save_unredacted_events: true_fn(),
			retention_seconds: default_retention_seconds(),
			allow_room_admins_to_request_unredacted_events: true_fn(),
			disable_local: Default::default(),
			enforce_erasure_over_federation: true_fn(),
		}
	}
}

/// Returns the default Matrix room version.
///
/// Room version 12 is selected when `rooms.default_version` is omitted. The
/// value is returned without consulting runtime configuration.
#[must_use]
#[inline]
pub fn default_default_version() -> RoomVersionId { RoomVersionId::V12 }

fn default_max_delay_s() -> u64 { 86_400 }

fn default_max_scheduled() -> usize { 100 }

fn default_max() -> usize { 60 }

fn default_emergency_max() -> usize { 256 }

fn default_prune_batch() -> usize { 32 }

fn default_deprioritize_servers() -> RegexSet {
	RegexSet::new([r"matrix\.org"]).expect("valid set of regular expressions")
}

fn default_max_make_join_per_attempt() -> usize { 48 }

fn default_max_attempts_per_request() -> usize { 3 }

fn default_request_timeout() -> u64 { 30 }

fn default_thread_latest_reply_search_limit() -> usize { 1024 }

fn default_edit_search_limit() -> usize { 1024 }

fn default_reference_search_limit() -> usize { 1024 }

fn default_thread_summary_search_limit() -> usize { 1024 }

fn default_retention_seconds() -> u64 { 5_184_000 }
