# Delayed and Sticky Events

Element Call relies on two kinds of Matrix events that Tuwunel supports
without any setup.

- Delayed events take a caller off the participant list when their client
  disappears.
- Sticky events carry call membership in Element Call's Matrix 2.0 mode.

## Delayed events

When someone joins a call, Element Call schedules a
[delayed event](https://github.com/matrix-org/matrix-spec-proposals/pull/4140)
on the server to remove them from the call. The client postpones the event
while it stays connected. If the client crashes or loses its connection,
the event takes effect and the caller drops off the participant list.
The client can also ask lk-jwt-service, or Tuwunel in
[native mode](native.md), to postpone and send the event on its behalf.

Delayed events work with Tuwunel's default settings.

The settings are in the `[global.rooms.delayed_events]` section of your
`tuwunel.toml` configuration file.

| Setting | What it does | Default |
| --- | --- | --- |
| `max_delay_s` | Limits how far ahead an event may be scheduled, in seconds | `86400` (one day) |
| `max_scheduled` | Limits how many events one user may have pending | `100` |
| `check_own_membership` | Checks a scheduled change to the sender's own room membership against the room's rules when it is scheduled | `true` |

A configuration reload applies changes to all three.

Setting either limit to `0` disables delayed events and stops advertising
them to clients, so callers who drop out stay listed in the call. Tuwunel
tells clients both limits, and a user who already has `max_scheduled`
events pending gets an `M_LIMIT_EXCEEDED` error when scheduling another.

`check_own_membership` concerns scheduled `m.room.member` events, such as
a scheduled join or leave of the room itself. Call membership uses other
events, so calls do not depend on it. With `false`, such a change is
checked only when it is sent, which lets a user schedule a join they could
not make yet.

Tuwunel keeps scheduled events in its database, so they survive a restart.
Any that fell due while Tuwunel was stopped are sent when it starts again.

### Element Call `0.28.1` and `0.28.2`

If any of your users run Element Call `0.28.1` or `0.28.2` in native mode,
keep `max_delay_s` at `3600` or more. This also applies to Element X releases
that include those versions. These clients schedule the leave an hour
ahead. With a lower limit, Tuwunel refuses the leave request and the
caller joins without a scheduled leave.

Element Call `0.29` and later shorten the delay to fit a lower
`max_delay_s`. Tuwunel can take over a scheduled leave only if its
delay is at least 60 seconds.

## Sticky events

Sticky events need no setup. In its Matrix 2.0 mode, Element Call keeps
call membership in
[sticky events](https://github.com/matrix-org/matrix-spec-proposals/pull/4354)
rather than in room state.

For up to an hour after each event is sent, Tuwunel makes it available to
clients catching up after a gap and to members who join the room later,
through both `/sync` and sliding sync. When another server joins the room,
Tuwunel also sends it the unexpired sticky events of your own users. A client
may ask for at most an hour, and Tuwunel shortens a longer request to an hour.

Tuwunel counts the sticky time from the timestamp in the event. Keep your
server's clock accurate, for example with NTP. Clients catching up and members
who join later are not offered an event dated more than five minutes ahead of
Tuwunel's clock.

Clients renew their call membership while a call runs. If a client
disappears, its [delayed event](#delayed-events) ends the membership.
