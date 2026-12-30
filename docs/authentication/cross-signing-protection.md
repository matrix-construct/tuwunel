# Protecting Cross-Signing Keys

Cross-signing keys are a user's identity in encrypted chats. Other people
verify these keys, and the user's own devices are trusted because the keys have
signed them. Most clients (the apps people chat with) offer to reset this
identity, often when someone cannot find their recovery key. A reset replaces
the keys. The user's other devices then have to be verified again, and so does
the user, by everyone who had verified them.

You can protect selected accounts on your server against such a reset. This
helps users who might press the button by mistake, such as children or people
you look after. No account is protected by default.

> [!WARNING]
> Protection does not cover key backups or secret storage. A key backup is the
> server's encrypted copy of the keys that unlock old messages. Secret storage
> is where the account keeps the secrets that the recovery key unlocks. Some
> clients delete both before they ask the server to replace the cross-signing
> keys. The server then refuses the new keys, but the backup is already gone,
> and the recovery key no longer works.

Whether this happens depends on the software library the client is built on.
Clients using matrix-js-sdk 45.3.0 or matrix-rust-sdk 0.21.0, or anything
newer, replace the keys first, so a refused reset deletes nothing. Clients using
older versions delete first. Keep the clients of protected users up to date, and
ask those users to store their recovery key somewhere safe.

## Protect an account

> [!WARNING]
> List an account only after its owner has set up cross-signing. Until then,
> anyone signed in to the account can create its first keys. The protection
> would then keep those keys, and the owner could not replace them.

1. Open your configuration file (`tuwunel.toml` in our examples).
2. List the full user ID of each account, such as `@alice:example.com`. If the
   file already has a `[global.encryption]` section, add only the second line to
   that section.

   ```toml
   [global.encryption]
   cross_signing_protected_users = ["@alice:example.com"]
   ```

3. [Reload the configuration](../deploying/configuration-reload.md) or restart
   the server.
4. Check that the server accepted the list. After a restart, a server that is
   running has accepted it. After a reload, send `!admin server reload-config`
   in the admin room. It reloads once more and replies
   `Successfully reconfigured.` or an error.

Check the spelling of every user ID. The server cannot tell when a name is
misspelt, and a misspelt entry protects nobody.

A list that names a user of another server is an error, reported as
`is not a user of this server.` A reload then keeps the old configuration, and a
server that is starting up does not start.

## What is refused

While an account is protected, the server refuses any upload that would change
its stored cross-signing keys, and any approval of a reset. It makes no
difference who asks:

- The user, even with the right password or after signing in again.
- A server admin, through the Synapse admin API.
- [Matrix Authentication Service](providers/mas.md), for the user or for one of
  its own admins.
- An [application service](../appservices.md), such as a bridge, that manages
  the account's devices.

The client gets a `403` error with the code `M_FORBIDDEN`, before it is asked
for a password. The account management page shows the same refusal, but Matrix
Authentication Service shows its user no message. Each time, the server logs
`Refused a cross-signing change to a protected account.` with the user ID.

These still work:

- Setting up cross-signing for the first time.
- Adding a key the account does not have yet. The device has to confirm this
  with the account's password, or by signing in again through the account's
  single sign-on provider (an outside service that handles the login). Some
  devices can only confirm it on the
  [account management page](oidc-server.md#cross-signing-protection). They
  cannot add the key, because that page refuses protected accounts.
- Signing in on new devices and verifying them.
- Verifying other users, and being verified by them.

## Let a user reset their keys

Someone who has lost every verified device and their recovery key needs a
reset. To allow it, lift the protection for as long as the reset takes.

> [!WARNING]
> First make sure that the request comes from the owner. Ask in person or by
> phone, never through the account itself: someone who has taken over the account
> can write to you from it.

The steps below are for a list in the configuration file. A list set through an
environment variable only changes when the server starts with the new value, so
a container has to be created again. A list set with `-O` on the command line
needs a restart with the new value too.

1. Remove the user ID from `cross_signing_protected_users`.
2. [Reload the configuration](../deploying/configuration-reload.md).
3. Ask the user to reset their identity in their client. They confirm it as
   usual, with their password or by signing in again.
4. Once the reset has worked, put the user ID back.
5. Reload the configuration again.

## Who can get around the protection

The protection does not stop:

- Anyone who can change the configuration file.
- A server admin who loads another configuration file from the admin room, with
  `!admin server reload-config <path>`. Settings in that file replace those in
  your configuration file, this list included. They do not replace a list set
  through an environment variable or with `-O`.
- A server admin who edits the database directly with `!admin query raw`
  commands.

## Deactivated accounts

You can still deactivate or erase a protected account. Its cross-signing keys
stay stored and stay protected.

If you reactivate the account later, its old devices are gone, so the user
cannot verify a new one without their recovery key. Erasing an account also
deletes its secret storage, so after an erasure the recovery key no longer
works. To let the user set up new keys, follow the steps in
[Let a user reset their keys](#let-a-user-reset-their-keys).
