# Tuwunel and Matrix

## Lost access to admin room

If you left the admin room or lost your admin rights, you can get back in with
any one of these methods. Replace `<username>` with your own account name.

- Start the Tuwunel binary once with the argument
  `--execute "users make_user_admin <username>"`. The server invites you to the
  admin room on startup.
- Open the Tuwunel console (the command line you get by running the server in a
  terminal) and run `users make_user_admin <username>`.
- Set the `emergency_password` config option, then log in from a web client as
  the server account (`@conduit`) and invite yourself. Afterward, remove the
  option and restart the server. The restart logs out every session of the
  server account. A configuration reload does not.

## A room created with federation disabled cannot federate later

You cannot turn federation on for a room that was created with it off. Users
on other servers cannot join that room, and you must move the conversation to a
newly created room.

The `m.federate` setting lives in the room's `m.room.create` event, so it is
fixed for the life of the room. Element sets it from the "Block anyone not part
of `<server>` from ever joining this room" checkbox, whose help text says the
choice cannot be changed later. Inviting a user from another server into such a
room is rejected with:

```
Auth check failed: MSC4361: room is not federated and target user domain does not match `m.room.create` event's sender domain
```

Synapse rejects the same event ("This room has been marked as unfederatable"),
so the restriction is not specific to Tuwunel.

These do not lift the restriction:

- `!admin federation enable-room` only clears an inbound-PDU block set earlier
  by `!admin federation disable-room`, a separate mechanism described under
  [Admin Commands](../moderation/admin-commands.md#federation). Run on a
  non-federating room, it says so in its reply.
- The `rooms.federate_by_default` config option applies when a room is created,
  so changing it leaves every existing room alone.
- Upgrading the room does not help. The replacement room inherits `m.federate`
  from its predecessor, as it does on Synapse.

Create a new room with federation enabled and move the conversation there.
