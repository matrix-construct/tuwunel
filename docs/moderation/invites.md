# Invite gating

To stop an invite-spam wave on a small or invite-only server, set
`block_non_admin` to `true` under `[global.rooms.invites]` in your Tuwunel
configuration file. The default is `false`. The legacy name is
`block_non_admin_invites`.

With it on, only server admins can send room invites, to local or remote
users, and only admins can receive invites from other servers. Everyone else
keeps their existing rooms but can no longer be invited by users on other
servers.

This setting does not filter by server. To refuse everything from one server,
invites included, use the
[federation server blocklists](blocklists.md#federation-server-blocklists).
To have a moderation bot such as Meowlnir or Draupnir decide on each invite
from its policy lists, see [Antispam Bot Callbacks](antispam.md).

## Invite settings your users control

Users can also block invites themselves. Clients that support invite
permission settings (MSC4380 to block all invites, MSC4155 for lists of users
and servers) store the user's choice, and Tuwunel enforces it.

During an incident, step 7 of [Responding to a spam incident](spam-incidents.md)
combines `block_non_admin` with `!admin users reject-invites`.
