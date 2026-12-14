# Responding to a spam incident

This page walks through a response to spam that reaches your users from
another server. Run the `!admin` commands by sending them as a message in your
server's admin room. Do the steps in order, and stop when the spam stops.

1. **Identify the source server.**
   Check the MXC URIs in the reported messages. The server name is the
   authority component: `mxc://<server_name>/<media_id>`. The sender server on
   the offending event is the canonical source even when the media is hosted
   elsewhere.

2. **Delete cached copies of the spam media.**

   ```
   !admin media delete-all-from-server badserver.tld
   ```

3. **Block future media downloads from that server.**
   Add the server to `prevent_downloads_from` under `[global.media]` (see
   [Media policy](blocklists.md#media-policy)) and reload or restart Tuwunel:

   ```toml
   [global.media]
   prevent_downloads_from = ['badserver\.tld$']
   ```

4. **If the spam arrived within a known time window,** use `delete-range` to
   catch anything missed:

   ```
   !admin media delete-range 2h --newer-than
   ```

5. **If you have a list of specific MXC URIs** (for example from a moderation
   tool or a shared blocklist), use `delete-list` to remove them in bulk (see
   [Admin commands for moderation](admin-commands.md#media)).

6. **If the server keeps sending spam, block it at the federation level.**
   Add it to `forbidden_remote_server_names` under `[global.federation]` (see
   [Federation server blocklists](blocklists.md#federation-server-blocklists)).
   This blocks all federation traffic with that server, not just media, so use
   it only once the source has shown it will not stop.

7. **If the spam came as invite floods,** set `block_non_admin = true` under
   `[global.rooms.invites]` (see [Invite gating](invites.md)). This halts all
   non-admin invite traffic during the incident. Then run
   `!admin users reject-invites <user>` for affected accounts. Turn invites
   back on once the source server is blocked.

8. **If a single room is the vector** (for example, a public room used to
   flood a user's timeline), run `!admin rooms moderation ban-room <room>`.
   It evicts your local users and severs federation with that room. Other
   rooms on the same server are not affected (see
   [Rooms](admin-commands.md#rooms)).

9. **If you run Meowlnir or Draupnir,** add the source server or users to
   its policy list. With the bot connected as an
   [antispam receiver](antispam.md), it can then refuse their invites as they
   arrive, without a change to your configuration.

10. **For ongoing moderation against a class of senders,** consider a per-room
   MSC4284 policy server. It delegates per-event signing to a moderation
   service, with the trade-offs described in
   [Policy servers](policy-servers.md). This is a heavier setup than a
   one-time response. It is worth it only when the room expects sustained
   policy enforcement.
