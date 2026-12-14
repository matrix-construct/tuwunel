# Policy and Moderation

This chapter covers the controls you have over which servers, rooms and users
your Tuwunel server accepts. The controls come in four kinds: settings in the
configuration file (applied at startup or reload), commands you run in the
admin room (live actions), per-room policy delegation (MSC4284), and
moderation bots your server asks before it acts.

If spam is arriving now, go straight to
[Spam Incidents](moderation/spam-incidents.md).

Configuration values shown in these pages are documented in the [example
configuration](./configuration/examples.md#example-configuration) with their
defaults and a full explanation of each setting. These pages say what each
setting does for moderation and do not repeat the example file. Each key is
named with its section, and an older flat name that still loads is given in
parentheses.

- [Admin Commands](moderation/admin-commands.md): live actions from the admin
  room against rooms, servers, users and media, and where user reports go.
- [Blocklists](moderation/blocklists.md): deny lists for servers, remote
  media, room aliases and usernames, and automatic deactivation of users who
  try to reach a blocked room.
- [Invites](moderation/invites.md): limiting who can send and receive
  invites.
- [Policy Servers](moderation/policy-servers.md): rooms that delegate event
  signing to a policy server under MSC4284.
- [Antispam Bot Callbacks](moderation/antispam.md): asking a moderation bot
  such as Meowlnir or Draupnir before an invite, join, message, new room or
  login goes ahead.
- [Redactions](moderation/redactions.md): keeping redacted content for
  incident review, and erasure.
- [Outbound Requests](moderation/outbound-requests.md): the address ranges
  Tuwunel refuses to contact.
- [Spam Incidents](moderation/spam-incidents.md): a step-by-step response to
  a spam wave.

Moderation bots such as Draupnir and Meowlnir, and administration dashboards,
also work through the [Synapse Admin API](./development/compliance/synapse-admin.md),
which offers account suspension.
