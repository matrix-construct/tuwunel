# Blocklists

These deny lists live in the configuration file. They cover whole servers,
media from a server, room aliases and usernames. Every list takes regular
expressions: patterns that can match many names at once, such as
`example\.com$` for every name ending in `example.com`.

## Federation server blocklists

These lists cut off whole servers. There are three:

- `forbidden_remote_server_names` under `[global.federation]`: regex
  patterns matched against room IDs, room aliases, sender server names, sender
  users' server names, inbound X-Matrix origins, and outbound federation
  handlers. This works as a global access control list (ACL). Matching
  servers can neither send to nor receive from this homeserver, and local
  clients cannot join their rooms. This server's own name is always exempt.
- `allowed_remote_server_names_experimental` under `[global.federation]`: an
  allow-list counterpart. When non-empty, anything not matching is denied.
  `forbidden_remote_server_names` is still applied after, so you can combine a
  wide allow (`'^([^.]+\.)+example\.com$'`) with a narrow deny
  (`'^bad\.example\.com$'`). This setting is experimental: its behavior will
  change and the `_experimental` suffix will be removed in an upcoming
  release.
- `forbidden_remote_server_names` under `[global.directory.rooms]` (legacy
  `forbidden_remote_room_directory_server_names`): adds servers that are
  blocked only for browsing their room directory, useful when the goal is to
  keep users from discovering rooms on a server without cutting all federation
  with it. Servers the two federation lists block are refused here already.

In these patterns an unescaped dot matches any character. Escape the dots in
a server name and put the pattern in single quotes, since TOML rejects `\.`
inside double quotes:

```toml
[global.federation]
forbidden_remote_server_names = ['^badserver\.tld$']
```

These checks are inexpensive and apply on every relevant code path. Use a
regex denylist when a server has crossed a hard line; use the directory-only
variant for cases that warrant friction without isolation.

Room moderators can refuse servers in a single room with a server ACL
(`m.room.server_acl`), which Tuwunel enforces on events arriving over
federation. The lists above apply to every room on this server.

## Media policy

- `prevent_downloads_from` under `[global.media]` (legacy
  `prevent_media_downloads_from`): regex denylist for remote media downloads.
  Narrower than `forbidden_remote_server_names`; the server can still
  federate, just no media flows in. See
  [Blocking remote media](../media.md#blocking-remote-media).

## Identifier blocklists

Applied at registration, alias creation, and at startup as warnings against
existing entries.

- `forbidden_alias_names` under `[global.rooms]`: regex patterns matched
  against newly created room aliases and custom room IDs. Existing aliases
  that match are warned about on startup but not removed.
- `forbidden_usernames` under `[global.registration]`: same shape, applied to
  local username availability checks and registration.

To list usernames and aliases already in use that match these lists, run the
`forbidden-usernames` and `forbidden-aliases` checks of `!admin integrity
check` (see [Integrity checks](../maintenance.md#integrity-checks)).

## Auto-deactivation triggers

> [!WARNING]
> With `auto_deactivate_banned_room_attempts = true` under `[global.rooms]`,
> a single attempt can fully deactivate a local account and make the user
> leave every room. Server admins are exempt.

This setting is off by default because rooms are sometimes banned for
reasons unrelated to moderation.

Deactivation applies when a user tries to join a room, invite someone to
it or knock (ask to join) and either of these conditions holds.

- Your server has banned the room.
- The room ID names a forbidden server, whether the request names the room
  directly or through an alias that resolves to it. A server is forbidden
  when `forbidden_remote_server_names` under `[global.federation]` matches
  it, or when an active `allowed_remote_server_names_experimental` there
  omits it.

An alias on such a server cannot be resolved, so a join or knock through it
is refused without deactivating the account.

For invitations, Tuwunel first checks `block_non_admin` under
`[global.rooms.invites]`. When it is `true`, Tuwunel refuses invitations
from non-admins before checking the room. Those invitations cannot
trigger deactivation.

If `notices` under `[global.admin.room]` is enabled, Tuwunel posts a notice
in the admin room before it deactivates the account.

To reactivate an account deactivated this way, send
`!admin users reactivate <user>` in the admin room. The account comes back
without a password, and its devices, rooms and profile do not come back. See
[Users](admin-commands.md#users) for how the user signs in again.
