# Antispam bot callbacks

A moderation bot such as [Meowlnir](https://docs.mau.fi/meowlnir/) or
[Draupnir](https://the-draupnir-project.github.io/draupnir-documentation/bot/synapse-http-antispam)
can decide, before your server acts, whether an invite, a join or a message
goes ahead. Tuwunel asks the bot over HTTP, the same way the
[`synapse-http-antispam`](https://github.com/maunium/synapse-http-antispam)
module asks it for Synapse, and refuses the action when the bot says no. This
page calls each such bot a *receiver*, and each question a *callback*.

This page covers connecting a receiver to Tuwunel. Running the bot itself,
its rooms, commands and policy lists, is covered by the bot's own
documentation. A bot that runs as an appservice is registered as described in
[Application services](../appservices.md), and the admin endpoints the bots
call are listed under the [Synapse Admin API](../development/compliance/synapse-admin.md).

A receiver can stop:

- invites and joins, and, with the join veto, every join to your server's
  rooms;
- messages and other room events, sent by your users or received from other
  servers;
- room creation and upgrades, new room aliases, and publishing a room in the
  room directory;
- logins.

A receiver cannot admit a user to a room the room's rules would refuse, check
usernames in user directory searches, or see invites by email address
(Tuwunel does not send those yet).

## Before you start

- Use **Meowlnir** `v0.7.0` or later. Earlier versions allow every
  `federated_user_may_invite` request without checking it, so invites from
  other servers pass unchecked. Set `antispam.secret` in Meowlnir's
  configuration and record the ID of the management room whose policy lists
  you want to use. For [the join veto](#the-join-veto), the `/auto` route
  requires `v0.2601.0` or later. The `auto_route_join_gate` setting requires
  `v0.2609.0` or later.
- For **Draupnir**, enable `web.enabled` and `web.synapseHTTPAntispam` in
  its configuration and set the secret there.
- For **any other receiver**, look up its callback address and the callbacks
  it answers in its documentation.

Tuwunel must reach the receiver over HTTP or HTTPS. A receiver on the same
machine or the local network is normal, because the
[`ip_range_denylist`](outbound-requests.md#ip_range_denylist) filter does not
apply to receivers. A configured outbound proxy does apply.

## Configuration

Add each receiver to your Tuwunel configuration file as a table under
`[global.antispam]`, named with an ID you choose, as in
`[global.antispam.<ID>]`. The ID appears in log lines and load errors.
Meowlnir and Draupnir take a *brand table* under the ID, which supplies the
callback path and the callbacks to ask. Any other receiver takes its keys
directly under the ID.

The [example configuration](../configuration/examples.md#example-configuration)
documents every key with its default. Changes apply on a
[configuration reload](../deploying/configuration-reload.md).

### Meowlnir

```toml
[global.antispam.community.meowlnir]
base_url = "http://127.0.0.1:29339"
management_room = "!managementroom:example.com"
authorization_file = "/run/secrets/meowlnir_antispam"
```

`base_url` is Meowlnir's address, and `management_room` is the management
room whose policy lists apply. Tuwunel appends Meowlnir's callback path for
that room. If a reverse proxy serves Meowlnir under a path, include the path
in `base_url`; with `management_room` set, Tuwunel still appends its own path
after it. Each management room you want to apply is its own receiver, under its
own ID.

By default Tuwunel asks Meowlnir `federated_user_may_invite` and
`user_may_join_room`. Meowlnir checks invites from other servers through
`federated_user_may_invite`, which is asked once per invite, so an
`!allow-invite` override in Meowlnir works. If you turn on Meowlnir's
`filter_local_invites` so that invites between your own users are checked,
add `user_may_invite`:

```toml
enabled_callbacks = ["federated_user_may_invite", "user_may_invite", "user_may_join_room"]
```

Then each invite from another server is asked twice, once for each callback,
and the second ask finds an `!allow-invite` override already spent, as it
does on Synapse.

### Draupnir

```toml
[global.antispam.server.draupnir]
base_url = "http://localhost:8080"
authorization = "secret"
```

`base_url` is the address of Draupnir's web server, and Tuwunel appends
`/api/1/spam_check`. By default Tuwunel asks `user_may_invite` and
`user_may_join_room`.

If a reverse proxy serves Draupnir under a path, write the full callback
prefix, for example `https://example.com/draupnir/api/1/spam_check`. Any path in
a Draupnir `base_url` is read as the full prefix, so
`https://example.com/draupnir` alone would send every request to an address
Draupnir does not serve, and invites would be refused.

### Any other receiver

A program that implements the `synapse-http-antispam` contract, with no
brand of its own, takes its keys directly under its ID:

```toml
[global.antispam.other]
base_url = "https://antispam.example.com/callbacks"
authorization_file = "/run/secrets/other_antispam"
enabled_callbacks = ["user_may_invite", "user_may_join_room"]
```

`base_url` is the full callback prefix. Tuwunel sends each callback to
`<base_url>/<callback>`. `enabled_callbacks` is required, and must list only
the callbacks the receiver's documentation says it answers. Tuwunel has no
safe default here. A receiver that does not handle a callback answers with an
error page, which counts as no answer, and for invites that means every
invite is refused.

The IDs `meowlnir` and `draupnir` are reserved for their brands: keys written
directly under `[global.antispam.meowlnir]` are read as a Meowlnir brand table.

### Settings

| Key | Meaning |
| --- | --- |
| `base_url` | In a brand table, the bot's address; with a path, the full callback prefix, used as written (except that a Meowlnir `management_room` keeps it the bot's address). Otherwise the full callback prefix. Required |
| `management_room` | Meowlnir only. The management room whose policy lists apply. Without it, `base_url` must be the full callback prefix, path included |
| `authorization` | The secret, sent as a bearer token. In a brand table, `secret` is read as the same key |
| `authorization_file` | A file holding the secret, read for every request. Set this or `authorization`, not both |
| `enabled_callbacks` | The callbacks to ask. In a brand table, a list here replaces the brand's default. Required for any other receiver |
| `fail_open` | Per callback, whether an action goes ahead when the receiver does not answer, for example `fail_open = { user_may_invite = true }`. See [When the receiver says no, or does not answer](#when-the-receiver-says-no-or-does-not-answer) for the defaults |
| `timeout` | Seconds to wait for each answer (default `10`) |
| `check_all_joins` | `true` turns on the [join veto](#the-join-veto) for this receiver (default `false`) |

The load fails, naming the receiver and the key, when:

- `base_url` is not an `http://` or `https://` URL with a host;
- `base_url` has a query or a fragment, including a bare trailing `?` or `#`;
- the secret is missing, set twice, or in an empty or unreadable file;
- `enabled_callbacks` is empty and `check_all_joins` is off;
- a callback name is not one the `synapse-http-antispam` module defines;
- a Meowlnir table has neither `management_room` nor a path in `base_url`;
- a receiver has two brand tables, keys beside its brand table, or a brand
  table Tuwunel does not know.

A receiver whose list holds only callbacks Tuwunel does not ask loads with a
warning and is never asked.

### Several receivers

Every receiver that enables a callback is asked, in the order of their IDs,
and the first refusal ends the walk. Meowlnir and Draupnir can run side by
side, and Meowlnir can be configured once per management room.

One bot can also be configured as two receivers with the same `base_url`,
each with its own callbacks and `timeout`. This is how to give
`check_event_for_spam` a short `timeout` without shortening the invite and
join asks:

```toml
[global.antispam.community.meowlnir]
base_url = "http://127.0.0.1:29339"
management_room = "!managementroom:example.com"
authorization_file = "/run/secrets/meowlnir_antispam"

[global.antispam.community_events.meowlnir]
base_url = "http://127.0.0.1:29339"
management_room = "!managementroom:example.com"
authorization_file = "/run/secrets/meowlnir_antispam"
enabled_callbacks = ["check_event_for_spam"]
timeout = 2
```

### Environment variables

Each key can also be set from the environment, with `__` between the parts of
its name: `TUWUNEL_ANTISPAM__<ID>__BASE_URL`, or
`TUWUNEL_ANTISPAM__<ID>__MEOWLNIR__MANAGEMENT_ROOM` inside a brand table.
Names read from the environment are lowercased, so an ID set this way is
always lowercase.

## Callbacks

Tuwunel sends each callback as a `POST` to `<prefix>/<callback>` with a JSON
body, using the keys the Synapse module uses. An `event` is sent without its
signatures, hashes and graph fields (`auth_events`, `prev_events`, `depth`).

| Callback | Asked | Body |
| --- | --- | --- |
| `user_may_invite` | before a local user's invite, and before an invite from another server | `inviter`, `invitee`, `room_id` |
| `federated_user_may_invite` | before an invite from another server | `event`: the invite, with the room's stripped state in `unsigned.invite_room_state` |
| `user_may_join_room` | before a local user joins a room | `user`, `room`, `is_invited` |
| `check_event_for_spam` | before a local event is sent, and when a remote event is received | `event`, with `unsigned` empty |
| `user_may_create_room` | before a room is created or upgraded | `user_id` |
| `user_may_create_room_alias` | before an alias is created | `user_id`, `room_alias` |
| `user_may_publish_room` | before a room is published in the room directory | `user_id`, `room_id` |
| `check_login_for_spam` | before a login issues an access token | `user_id`, `device_id`, `initial_display_name`, `request_info`, `auth_provider_id` |
| `accept_make_join` | with `check_all_joins = true`, before any join | `user`, `room` |

### Invites and joins

An invite from another server first asks every receiver that enables
`federated_user_may_invite`, then, if none refused, every receiver that
enables `user_may_invite`, as Synapse does. An invite in a `createRoom`
request that a receiver refuses is left out, and the room is still created.

A join is asked before Tuwunel checks for a ban or an existing membership, and
again on each retry of a failed join, so one join request can make several
asks. A user who changes their own nickname or avatar in one room sends a new
join to it. That change is therefore asked `user_may_join_room` too, even
though the user is already joined. [The join veto](#the-join-veto) skips it.

A client can also schedule an invite or a join for the server to send later,
called a *delayed* invite or join. Tuwunel asks about it when it is scheduled
and does not ask again when it is sent. A delayed join scheduled while the
user is in the room skips the join veto, as a nickname change does. This holds
even if the user has left the room by the time the join is sent.

### Messages and other events

`check_event_for_spam` is asked about:

- each message a local user sends;
- each state event a local user sends, except membership;
- each delayed message or state event, when it is sent;
- each event another server's user sends, received live or through backfill
  (the fetching of older room history).

It is never asked about a redaction or a *power event*: a change to the room's
power levels or join rules, or a kick, ban or unban. A refusal therefore
cannot leave a moderation action unapplied on your server. It is not asked
about a local user's membership events either.

Each message makes one request to each receiver that enables it, so it suits a
receiver on a fast local connection with a short `timeout` of a few seconds.
A state event, a delayed event and a suspended user's message wait for the
answer with their room locked, so a slow receiver delays the room's other
events too.

Enabling `check_event_for_spam` on Meowlnir or Draupnir adds a request per
event. Neither bot blocks events through this callback. Meowlnir allows
every event. Draupnir answers immediately, then uses the events only to
discover rooms. To refuse events, a Draupnir protection would have to
register a blocking handler for this callback. Draupnir registers one only
for invites.

### Room creation, aliases and publication

`user_may_create_room` is asked before a room is created or upgraded,
`user_may_create_room_alias` before an alias is created (including the alias
in a `createRoom` request), and `user_may_publish_room` before a room is
published in the room directory, never before it is removed. A room created
public whose publication is refused is still created, unlisted.

### Logins

`check_login_for_spam` is asked at every kind of `/login`, and at the OIDC
token endpoint, including the first token after an account is created there.
It is not asked at registration, when an access token is refreshed, or for
`/login/get_token`. `request_info` holds one pair, the client's user agent
(`null` if it has none) and its IP address.

Neither Meowlnir nor Draupnir acts on the room, alias, publication or login
callbacks, and neither brand asks them by default. Enable them for a receiver
whose documentation lists them. Meowlnir allows any callback it does not
handle. Draupnir answers one with an error page, which counts as no answer.

### The join veto

With `check_all_joins = true`, Tuwunel also sends `accept_make_join` to that
receiver, only to refuse joins, never to admit one:

- before each local user's join, after `user_may_join_room`, unless the user is
  already joined;
- before answering another server's `make_join`, the first step of a remote
  user's join;
- when a remote user's join arrives, by `send_join` or as a live event from
  another server.

The veto fails closed by default: while the receiver cannot answer, local
joins and other servers' `make_join` requests are refused. A join that arrives
as a live event from another server is the exception. A refusal hides it on
your server, but an unanswered ask admits it, since nothing would offer that
join again.

> [!WARNING]
> Meowlnir answers the veto with a 404 when `management_room` is wrong and,
> under its `auto_route_join_gate`, for any room it does not protect. A 404
> counts as no answer, so by default the veto refuses those joins.
>
> Draupnir has no `accept_make_join` route, so it never answers the veto. By
> default, a Draupnir receiver with `check_all_joins = true` therefore refuses
> every join the veto checks, except joins that arrive as live events from
> other servers. Tuwunel warns about this at startup. With
> `fail_open = { accept_make_join = true }`, the receiver refuses none of
> them and Tuwunel does not warn.

To give Meowlnir a second receiver that only vetoes joins, use the `/auto`
route with Meowlnir `v0.2601.0` or later. The `auto_route_join_gate` setting
requires `v0.2609.0` or later.

> [!WARNING]
> On `v0.7.0`, Meowlnir reads `auto` as a management room ID and returns
> `404`. By default, the veto then refuses the joins it checks, except for
> joins that arrive as live events from other servers.

```toml
[global.antispam.veto.meowlnir]
base_url = "http://127.0.0.1:29339/_meowlnir/antispam/auto"
authorization_file = "/run/secrets/meowlnir_antispam"
check_all_joins = true
enabled_callbacks = []
```

Listing `accept_make_join` in `enabled_callbacks` without
`check_all_joins = true` sends nothing.

### Callbacks Tuwunel recognizes but does not ask

These load with a startup warning naming them: `check_username_for_spam`,
`user_may_send_3pid_invite` (Tuwunel has no invites by email address yet), and
`accept_make_join` without `check_all_joins`. A Draupnir receiver that enables
a callback Draupnir does not handle and that fails closed also warns, since
every ask would be refused.

## When the receiver says no, or does not answer

Tuwunel reads each answer as one of three verdicts:

| Receiver's answer | Verdict |
| --- | --- |
| Any `2xx` status with a JSON body | Allowed |
| `403` with a JSON object body, or `400` with a JSON object body whose `errcode` is `M_FORBIDDEN` | Refused |
| Anything else: another status, another `400`, a body that is not JSON or is over 64 KiB, a redirect, a timeout, a connection or TLS error, or a secret Tuwunel cannot read | No answer |

When a receiver gives no answer, `fail_open` for that callback decides. By
default, invites and `accept_make_join` fail closed, so the action is refused.
Joins, events, room creation, aliases, publication and logins fail open, so
the action goes ahead. Set `fail_open` per callback to change this.

What the user or the other server sees:

| Case | Response |
| --- | --- |
| Refused | `403 M_FORBIDDEN`, with the receiver's `error` text when it gives one |
| No answer, failing closed | `403 M_UNKNOWN`, "The server's antispam service is unavailable." |
| No answer for a local event, failing closed | `503 M_UNKNOWN`, so the client retries |
| No answer for another server's `make_join` under the veto | `400 M_UNABLE_TO_AUTHORISE_JOIN`, so that server can try another server in the room |
| Another server's `send_join` refused by the veto, or unanswered while failing closed | `403 M_FORBIDDEN`, "Could not accept as timeline event.", without the receiver's text |

The receiver's own status and error code are never passed on, only its
`error` text. Some actions show a refusal differently:

- Element shows "Incorrect username and/or password." for any refused login.
  A refused login at the OIDC token endpoint is `400 invalid_grant`.
- A room created public whose publication is refused is created unlisted.
- A received event that is refused is *soft-failed*: kept, but hidden from the
  room timeline (see [Soft-failed events and
  recovery](policy-servers.md#soft-failed-events-and-recovery)). A live event
  is asked again if another server offers it again later. In backfill, a
  refused event is marked soft-failed and not asked again, and an event left
  without an answer while failing closed is skipped until a later backfill.

A receiver that keeps failing to answer `check_event_for_spam` is skipped for
up to a minute at a time, and each skipped ask counts as no answer.

## Who and what is never asked

Your server's admins, meaning the server user and the members of the admin
room, are never asked about: their invites, joins, rooms, aliases,
publications, logins and events are not sent to any receiver. Appservice users
are asked like anyone else. Nothing is exempt for a user on another server.

Never asked:

- server notices, and the server's own rooms and membership changes (the
  server user is an admin);
- the events `createRoom` and room upgrades build, and the aliases an upgrade
  moves;
- registration, and access-token refresh;
- events received only as room state or as part of an authorization chain;
- knocks, by the invite, join and veto callbacks (a knock from another server
  does reach `check_event_for_spam`);
- for the join veto, joins found later in older history. A join the veto
  hides can still enter your server's room state when a later event builds on
  it, a limit of the federation protocol.

Joins your server makes for a user who is not an admin are asked like the
user's own: the automatic joins after registration, automatic invite
acceptance, and joins an admin forces through an admin command or the admin
API. A refusal stops them, and so does an outage when `user_may_join_room`
fails closed or the join veto is on.

## Checking that it works

1. In the admin room, run `!admin debug antispam-metrics`. Save the counts
   for the callback you want to check.
2. Have someone use a non-admin account to trigger that callback. Tuwunel
   skips admins. With the default settings, choose one of these actions.

   | Receiver | Action | Callback |
   | --- | --- | --- |
   | Meowlnir or Draupnir | Have a user on your server join a room | `user_may_join_room` |
   | Meowlnir | Have a user on another server invite one of yours | `federated_user_may_invite` |
   | Draupnir | Have a user on your server invite someone | `user_may_invite` |

3. Run the command again. Look for an increase in `allowed` or `denied` for
   that callback. If `fault_open` or `fault_closed` increased instead, a
   receiver gave no answer. Check the Tuwunel log for the cause.

If no count changed, check that the account is not an admin and
that the receiver enables the callback. For example, a local user's invite
doesn't trigger either default Meowlnir callback.

The counts cover all receivers since startup. One action can count several
times if Tuwunel asks several receivers or retries a join. Use the counts
to track refusals even when they don't appear in the log.

In a release build, the antispam service logs refusals only at debug level.
Tuwunel also logs a warning for a refused invite during room creation and
an error for a refused automatic join after registration.

For each unanswered request, Tuwunel logs a warning with the receiver,
callback and cause. If Tuwunel skips a `check_event_for_spam` request because
the receiver kept failing, it logs the skipped request only at debug level.

## Coming from Synapse

A `synapse-http-antispam` module block can move to Tuwunel in either of two
ways:

- **Into a brand table.** Keep the module's full `base_url` (its path
  replaces the bot's own path), and drop `enabled_callbacks` unless it differs
  from the brand's default.
- **As any other receiver.** Keep the full `base_url` and the callback list.

Either way, a `base_url` with a query or a fragment, including a bare trailing
`?` or `#`, fails the load. Remove it first; a path is fine.

| Module key | Tuwunel key |
| --- | --- |
| `base_url` | `base_url` |
| `authorization` | `authorization` |
| `authorization_path` | `authorization_file`. `authorization_path` itself is not read, so a block that keeps it fails to load for a missing secret |
| `enabled_callbacks` | `enabled_callbacks`, required for any other receiver (the module asks every callback when it is absent) |
| `fail_open` | `fail_open` |
| `do_ping` | ignored without a warning |
| `async` | ignored without a warning: every ask waits for its answer |

Check how each server handles errors before you switch. Tuwunel waits at
most `timeout` seconds for each answer.

| Case | Synapse module | Tuwunel |
| --- | --- | --- |
| No answer, with default settings | Refuses every action except `check_event_for_spam` | Refuses only invites and `accept_make_join` |
| Error response with a JSON body | Refuses the action and passes the body to the client. A missing or unknown `errcode` becomes `M_FORBIDDEN` | Only the [refusal responses](#when-the-receiver-says-no-or-does-not-answer) count as refusals. Tuwunel passes on only the `error` text. All other error responses count as no answer |
| Error response without JSON or a connection failure | Allows the action if `fail_open` is true for the callback. Otherwise refuses it with `M_UNKNOWN` | Counts as no answer. The callback's `fail_open` setting decides whether the action goes ahead |

A module block listing every callback loads; the ones Tuwunel does not ask
are warned about. The module's sample line
`fail_open: {check_event_for_spam: true}` becomes
`fail_open = { check_event_for_spam = true }`, which is already the default.

## Coming from another Conduit fork

A configuration with a `[global.antispam.meowlnir]` or
`[global.antispam.draupnir]` table loads as it is, unless its `base_url` has a
query or a fragment (including a bare trailing `?` or `#`). That fails the
load, so remove it. `secret` is read as `authorization`.

`check_all_joins = true` keeps its meaning: the [join veto](#the-join-veto)
checks every join and refuses it while the bot cannot be reached. The
exception is a join that arrives as a live event from another server, which
goes ahead.

What changes:

- When both tables are set, both bots are asked.
- Joins go ahead while the bot cannot be reached, unless `check_all_joins` is
  set. Set `fail_open` to change this.
- An admin's own joins are not asked.
- A Draupnir `base_url` that carried a reverse-proxy path must now be the full
  callback prefix. A Meowlnir one keeps working.
- A table left in place from before now takes effect. Remove any whose bot is
  gone. By default, a Draupnir table pointing at a bot that no longer answers
  refuses every invite sent by a local user who is not an admin, and every
  invite from another server. A Meowlnir one refuses every invite from another
  server.

## Limits

- Tuwunel never sends `check_username_for_spam` or
  `user_may_send_3pid_invite`, and never uses `accept_make_join` to admit a
  join.
- Admins are never asked, at any point.
- `check_event_for_spam` skips local redactions, power events and membership
  events, the events of room upgrades, and events received only as state.
  A refused received event is soft-failed, never deleted.
- Publishing a room through `createRoom` is asked, unlike on Synapse.
- Draupnir does not yet accept room invites for its bot account on Tuwunel
  ([Draupnir #945](https://github.com/the-draupnir-project/Draupnir/issues/945)).
  The callbacks on this page are not affected.
