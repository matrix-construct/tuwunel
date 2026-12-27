# Redaction retention and forensics

When a user redacts a message, the content is removed from the event.
Moderators often need to see what it said first. By default Tuwunel keeps a
copy of the original for 60 days. These settings go under
`[global.rooms.redaction]` in your Tuwunel configuration file.

- `save_unredacted_events` (default `true`): keeps the pre-redaction event in
  storage so admins can recover content for incident review. Turning it off
  stops new copies only; copies already kept stay until they expire.
- `retention_seconds` (legacy `redaction_retention_seconds`; default 60
  days): how long unredacted copies live before being dropped. Lower it to
  keep less data; raise it when investigations run longer. `0` keeps them
  forever. Otherwise Tuwunel removes expired copies in an hourly pass.
- `allow_room_admins_to_request_unredacted_events` (default `true`): lets a
  user with the `redact` power level retrieve unredacted copies through
  MSC2815. Server admins can request them regardless.
- `disable_local` (legacy `disable_local_redactions`): blocks local users
  from sending redactions. Server admins are exempt. Leave it off unless the
  server is an archive or read-only.

## Reading a retained event

Run `!admin debug get-retained-pdu <event_id>` in the admin room to show a
retained event.

You can also read the original from a client that supports MSC2815, the
Matrix proposal for viewing redacted content. The
`allow_room_admins_to_request_unredacted_events` setting above controls who
besides server admins may do this. When the server has no copy, it tells the
client that the content was deleted. A message that reached this server
already redacted can get the same answer, so the answer does not show that
this server ever had the text.

## Erasure

Erasure (MSC4025) is separate from redaction. With
`enforce_erasure_over_federation` (default `true`), an erased user's events
are served as pruned copies to servers that had no user in the room.

- `!admin users erasure <user>` shows whether a local user is marked erased.
- `!admin users unerase <user>` clears the marker.
