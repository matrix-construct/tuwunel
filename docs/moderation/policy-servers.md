# Policy servers

A *policy server* is a server that a room's moderators appoint to approve
what is sent to the room, as described in MSC4284. It approves an *event* (a
message or any other change in the room) by signing it. Its ed25519
signature must be present on every non-policy event in the room.

Tuwunel follows a room's policy server by default, so you do not need to
configure anything. When your users send an event, Tuwunel asks the policy
server to sign it through `/sign`. Tuwunel adds the signature to
`event.signatures`, and the signature travels with the event to other servers
through federation, which is how Matrix servers exchange events. For incoming
events, Tuwunel verifies the signature and requests a new one if it is
missing or invalid.

Tuwunel reads the room's policy from the `m.room.policy` state event, a
room setting stored as an event. If the room has no such event, Tuwunel
checks the older `org.matrix.msc4284.policy` state event instead. An
`m.room.policy` event that is empty, redacted or invalid turns the policy
off, even when the older event is still there. A room with neither event has
no policy.

The `via` field of the event in use names the policy server. The policy
applies only while at least one user from that server has joined the room.

## Policy server settings

Set these options in your Tuwunel configuration file under
`[global.rooms.policy_server]`.

- `enable`: takes part in the room's policy (default `true`; legacy key
  `enable_policy_servers`).
- `advisory_room_versions`: applies policy servers in room versions where
  the signature is advisory rather than an authorization rule (default
  `true`). This includes version `12` and every earlier version, covering
  every room version Tuwunel currently supports, so `false` turns policy
  servers off in every room.
- `fail_open`: lets events through when the policy server gives no verdict
  (default `false`, the behavior the specification requires).
- `request_timeout`: time limit in seconds (default `30`; legacy key
  `policy_server_request_timeout`) for both outbound `/sign` requests and
  inbound signature-fetch requests.

Tuwunel does not yet implement MSC4416, the room-version-13 successor that
makes a missing or invalid policy signature an auth-rule rejection rather than
a soft fail. It depends on upstream typing work.

> [!WARNING]
> Turning off `enable` is not recommended. Other servers in the room keep
> enforcing the policy, so local users see events the rest of the room hides.
> Events sent from your server are withheld elsewhere when the policy server
> would have refused them.

Local sends wait for the policy server before being sent to other servers.
Messages sent to the same room wait behind that request. A state change,
membership change or redaction also holds back everything else in the room,
incoming events included, until its own request is answered.
`request_timeout` limits this wait. A small `request_timeout` together with
`fail_open = true` sends after a short wait when the policy server is slow
or down.

## Refusals and unavailable policy servers

By default, an outgoing event the policy server does not sign is not sent.
An incoming event left without a valid signature soft-fails, which keeps it
out of the room timeline; [Soft-failed events and
recovery](#soft-failed-events-and-recovery) covers when its state can still
reach clients.

An explicit refusal stops outgoing sends and soft-fails incoming events,
even with `fail_open = true`. A refusal is `400 M_FORBIDDEN` or, on the
unstable variant, `200 OK` with no signature for the configured `via`.
Outgoing sends fail with the policy server's own error.

When the policy server gives no verdict, `fail_open = true` lets the event
through. Even with the default `fail_open = false`, a local user's leave,
a kick or a ban is sent when there is no verdict, so an outage cannot trap
users in a room. This includes rejecting an invite or withdrawing a knock.
An explicit refusal still stops these events.

For a local send blocked because there is no verdict, the client receives
one of these errors:

| Cause | Client response |
| --- | --- |
| The policy server times out, cannot be reached, is backed off, or returns a signature that fails verification | `503 M_UNKNOWN` |
| The policy server returns an error | Its error is passed through, except that `401` becomes `403` and an error about the user's own session, account or homeserver (`M_UNKNOWN_TOKEN`, `M_MISSING_TOKEN`, `M_USER_DEACTIVATED`, `M_USER_LOCKED`, `M_USER_SUSPENDED`, `M_CONSENT_NOT_GIVEN` or `M_RESOURCE_LIMIT_EXCEEDED`) becomes `403 M_FORBIDDEN` keeping only the policy server's message |
| Your server's configuration forbids the request because federation is disabled or the policy server's name is forbidden | `403 M_FORBIDDEN`. Tuwunel also logs a warning |

Tuwunel verifies returned signatures against the key in the room's
`m.room.policy` state. A signature that fails verification is never added
to the event and counts as no verdict. If an incoming event's policy
signature fails verification and no valid replacement is obtained, Tuwunel
stores the event without that signature.

Tuwunel pauses requests to a policy server that times out, has a transport
failure, returns a server error or rate-limits requests. This *backoff*
lasts as long as any retry time the policy server specifies, up to 24
hours. During backoff, Tuwunel decides whether events pass without asking the
policy server. Ordinary federation traffic to that server shares the same
backoff.

If `via` names your own server, Tuwunel contacts it over federation like
any other server. Tuwunel serves no `/sign` itself. This setup works only
when a reverse proxy routes `/_matrix/policy/v1/sign` for that name to a
policy server. Otherwise, events in that room get no verdict.

## Soft-failed events and recovery

A soft-failed event stays stored but never appears in the room timeline or
reaches clients as a timeline event. Other servers can still fetch it
directly over federation. An event can soft-fail because its sender lacks
permission to redact, a policy server refused it or gave no verdict, or it
failed authorization against the current room state (server-server receipt
check 6).

A refused membership or power-level change cannot take effect when it first
arrives. Its stored state can still affect the room later through *state
resolution*, which reconciles room state from different event branches.
When a later accepted event names a soft-failed event among its predecessors,
Tuwunel resolves the room's current state against that branch, as the
specification requires. If state resolution keeps the soft-failed event, it
becomes current state. Clients receive it through the `state` of their sync
responses, though it still never enters the timeline.

The soft-fail verdict is not permanent. When the event arrives again over
federation, Tuwunel re-checks it if the retry interval has elapsed. That
interval widens from five minutes to a day. If the event passes, Tuwunel
clears the verdict. An explicit policy-server refusal stays cached for 24
hours. Re-checks within that window use the cached refusal. Tuwunel asks the
policy server again only after it expires.

Backfill, which fetches older room history, never re-checks a stored
soft-failed event, regardless of how much time has passed. The event stays
out of the timeline until its soft-fail verdict is cleared.

If the policy server refuses a backfilled event, Tuwunel marks that event
soft-failed too. If the policy server gives no verdict, Tuwunel leaves the
event unmarked and asks again the next time it receives the event through
backfill.

To clear the stored verdicts for a room, run
`!admin rooms clear-soft-failed-events <room>` in the admin room. This also
clears cached policy decisions and the retry delays kept for each event.
Events are checked again when federation supplies them.

The command does not clear a retry time the policy server itself asked for.
After a rate-limit answer, Tuwunel holds back every request to that server
until the time it named, for up to 24 hours, and re-checks do not ask it
until then. To clear that hold early, reset the server's connection through the
admin API: `POST /_synapse/admin/v1/federation/destinations/<server>/reset_connection`.

## Privacy in encrypted rooms

Tuwunel forwards the room event (PDU) to the policy server for signing. The
policy server cannot read encrypted content, but it can read metadata: sender,
timestamp, room and event type. The room decides whether to use a policy
server in an encrypted room. Tuwunel does not block it.
