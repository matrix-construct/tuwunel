# Admin commands for moderation

Send these commands as messages in the admin room. Tuwunel creates the room at
first startup (`create` under `[global.admin.room]`,
legacy `create_admin_room`), and the first user to register is joined to it
as a server admin (`grant_admin_to_first_user` under `[global.registration]`).
Run any command with `--help` for argument detail.

Commands with `-list` in their name, and the bulk `deactivate-all`, read their
arguments from a code block in the same message, one per line:

````
!admin rooms moderation ban-list-of-rooms
```
!roomid1:server.name
#badroomalias1:server.name
!roomid2:server.name
!roomid3:server.name
#badroomalias2:server.name
```
````

## User reports

When a user reports a user, a room or an event, Tuwunel posts the report to
the admin room. This includes reports of rooms that no local user has joined
and of users on other servers. The report says so when no local user has
joined a reported room, or when a reported user ID on your server has no
account. A reason longer than 2000 bytes is cut and ends in `[cut]`.

To receive reports in a different room, set `report_room` under
`[global.admin]` to its room ID or alias. The server's own user
(`@conduit:server.name` unless you changed `server_user_localpart`) must be
joined to that room and have permission to post there. If the server user is
not a member, or Tuwunel cannot resolve the alias, reports go to the admin
room.

## Rooms

- `!admin rooms moderation ban-room <room>`: bans a room, evicts every local
  user including admins, removes local aliases, unpublishes from the
  directory, and disables federation with the room.
- `!admin rooms moderation ban-list-of-rooms`: bulk variant; takes a code
  block of room IDs or aliases.
- `!admin rooms moderation unban-room <room>`: reverses a ban and re-enables
  inbound federation handling; the `m.federate` caveat under
  [Federation](#federation) below applies here too.
- `!admin rooms moderation list-banned-rooms`: lists every banned room.
- `!admin rooms list --exclude-banned`: lists rooms, leaving banned ones out.
- `!admin rooms delete <room>`: evicts local users and removes the room's
  data from the database. It does not stop users from joining the room again:
  ban the room as well to keep them out. The admin room cannot be deleted.
- `!admin rooms purge-user <user>`: deletes every room the user is joined to,
  for cleaning up after spam invitations. With `--regex` the argument is a
  pattern matched against the members of every room, `--sole-member` limits
  it to rooms where the matched user is the only member, and `--dry-run`
  lists the rooms without deleting them.
- `!admin rooms directory unpublish <room>`: removes a room from the public
  room directory.
- `!admin rooms alias remove <localpart>`: removes a local room alias, named
  by its localpart (`alias`, not `#alias:server.name`).

## Federation

- `!admin federation disable-room <room>`: blocks new incoming events (PDUs)
  for one room without banning it. Useful for stalling a runaway room while
  you investigate.
- `!admin federation enable-room <room>`: re-enables inbound handling.
  Neither command touches the `m.federate` property of the room's
  `m.room.create` event, which is fixed when the room is created; see
  [Troubleshooting](../troubleshooting/matrix.md#a-room-created-with-federation-disabled-cannot-federate-later).
- `!admin federation incoming-federation`: lists the incoming events whose
  missing earlier events the server is fetching or processing (room, event,
  origin server, phase, elapsed time), then the rooms where another federation
  step, such as a transaction, a join or a backfill, holds the room's
  federation lock. A room with a listed event is left out of the second list.
- `!admin federation fetch-support-well-known <server>`: fetches a remote
  server's `.well-known/matrix/support` record (administrator and security
  contacts), so you can report abuse to the server's administrators before you
  block it.
- `!admin federation remote-user-in-rooms <user>`: lists the rooms this
  server shares with a remote user.

## Users

- `!admin users deactivate <user>`: deactivates a local account. By default
  the account also leaves all rooms. The last active admin cannot be
  deactivated, by this command or any other route. Make another user an admin
  first.
- `!admin users deactivate-all`: bulk variant accepting a code block of
  usernames. Admin accounts are skipped unless `--force` is given.
- `!admin users reactivate <user>`: reactivates a deactivated account. The
  account comes back without a password. Devices, rooms, the profile and admin
  rights that deactivation removed do not come back. To sign in, the user needs
  a linked identity provider, LDAP, JWT, or a password that you set with
  `!admin users reset-password <user>`. That command refuses accounts created
  through LDAP or JWT.

  An account that was also erased (MSC4025) has lost its email addresses and
  account data, and stays marked as erased. Its messages, new ones included,
  stay hidden from anyone who was not in the room at the time. To clear the
  mark, run `!admin users unerase <user>` (see
  [Erasure](redactions.md#erasure)).

  `reactivate` refuses an active account. It also refuses the server's own user,
  and an appservice's own user and the users in its exclusive namespace (an
  appservice is an add-on such as a bridge). Any other account that was created
  without a password and has no devices looks the same as a deactivated one, so
  the command accepts it too.
- `!admin users reject-invites <user>`: rejects all pending invites, with
  an optional reason. Useful when an account has been targeted by an invite
  flood.
- `!admin users force-leave-room <user> <room>`: makes a local user leave a
  room.
- `!admin users redact-event <event_id>`: forcibly redacts an event from a
  local sender even when the user is offline or unwilling.
- `!admin users redact-recent <user> <room> <count>`: redacts a local user's
  most recent messages in a room, newest first, as the original sender.
  State events are not counted.
- `!admin users force-demote <user> <room>`: drops a user's power level to
  the room default when permissions allow.
- `!admin users make-user-admin <user>` / `revoke-admin <user>`: grants or
  revokes server-admin rights.
- `!admin users set-profile-key <user> <key> <value>`: sets a single profile
  key (e.g. `displayname`, `avatar_url`, `m.tz`, or a custom key) on a local
  user, for example to remove an abusive display name. With `--clear` in
  place of a value it removes the key instead, and then also accepts a remote
  user (without `--propagate-to`), dropping this server's cached copy of their
  field. The value returns on their next profile lookup if their server still
  serves it.
- `!admin users refresh-profile <user>`: re-fetches a remote user's profile
  from their server and drops cached fields it no longer serves, such as a
  status the user has since removed. Clients see the removal on their next
  sync.
- `!admin users delete-room-tag` / `put-room-tag`: room-tag housekeeping,
  mainly for the `m.server_notice` tag pinned to the admin room.

## Media

For the full command reference, see
[Multimedia and Storage > Management](../media/management.md).

- `!admin media delete --mxc <mxc_uri>` removes one file by its Matrix
  media address (MXC URI).
- `!admin media delete-by-event --event-id <event_id>` deletes files
  referenced by MXC URIs in `content.url`, `content.info.thumbnail_url` and
  `content.file.url`. For other files, such as an encrypted thumbnail in
  `content.info.thumbnail_file.url`, use `!admin media delete --mxc <mxc_uri>`.
- `!admin media delete-list` removes files listed by MXC URI in a code block.
- `!admin media delete-range <duration> --older-than|--newer-than` removes
  remote media by age. To include local files, add
  `--yes-i-want-to-delete-local-media`.
- `!admin media delete-all-from-user <username>` removes every upload by a
  local user.
- `!admin media delete-all-from-server <server>` drops every cached copy of
  remote media from the named server.
