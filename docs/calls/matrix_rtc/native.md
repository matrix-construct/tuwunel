# Native Mode

In native mode, Tuwunel issues the LiveKit call tokens itself, so you do
not need lk-jwt-service. A token is the pass a caller shows LiveKit to join
a call.

Check which clients your callers use before you remove lk-jwt-service.
Only clients that can ask their Matrix homeserver for a token can use
native mode.

| Client | In native mode |
| --- | --- |
| Element Call `0.29` and later (from `0.29.0-rc.1`) | Uses the `m.livekit` transport Tuwunel advertises. |
| Element Call `0.28.1` and `0.28.2`, and Element X `26.11.0` and later in its built-in Element Call | Needs the `livekit` entry from step 2 below. Element X `26.11` releases embed Element Call `0.28.2`. |
| Element Call `0.28.0` and earlier, Element X before `26.11.0`, and the experimental native calls of Element X for iOS | Cannot use native mode. Element Call and older Element X releases need lk-jwt-service. |
| Element Web `1.12.37` and later | Uses the `m.livekit` transport Tuwunel advertises. |
| Element Web `1.12.34` to `1.12.36` | Needs the `livekit` entry from step 2 below. These releases embed Element Call `0.28.2`. |
| Element Web `1.12.33` and earlier | Cannot use native mode. Needs lk-jwt-service. Element Web `1.12.27` and earlier also need its entry listed first in `.well-known`. See the Element Web part of [Element X fails every call with `OPEN_ID_ERROR`](troubleshooting.md#element-x-fails-every-call-with-open_id_error). |
| Cinny `5.0.0` and later | Uses the `m.livekit` transport Tuwunel advertises. In encrypted rooms, nobody hears callers on Cinny `5.0.0` to `5.0.2`. See [Nobody can hear Cinny 5 callers in encrypted rooms](troubleshooting.md#nobody-can-hear-cinny-5-callers-in-encrypted-rooms). |
| Cinny `4.12.8` and earlier | Cannot use native mode. Needs lk-jwt-service, listed first in `.well-known`. See [Cinny cannot make calls](troubleshooting.md#cinny-cannot-make-calls-on-a-server-in-native-mode). |

Tuwunel creates each call's LiveKit room. It gives a token only to a user
who has joined the call's Matrix room. It answers token requests from
other Matrix servers for their users, and asks other servers for tokens
for yours.

Default builds include the `livekit` feature. If your build omits it,
Tuwunel refuses to start with any nonempty value in the
`[global.livekit]` section. Leave that section unset to use
lk-jwt-service alone.

If you also need lk-jwt-service for older clients, read
[Running both token services](#running-both-token-services) before you
start.

## Set up native mode

To run native mode alone, follow sections 1 through 6 of
[Installation](installation.md) with these changes.

1. Skip the `matrix-rtc-jwt` container in
   [step 2.1](installation.md#21-create-docker-compose-containers) (Docker
   Compose) or [step 6.2](installation.md#62-using-docker-run) (plain
   Docker). In [section 5](installation.md#5-configure-reverse-proxy),
   forward every request for `matrix-rtc.yourdomain.com` to LiveKit.
2. Skip [section 3](installation.md#3-configure-well-known). In
   `tuwunel.toml`, add the settings below. Use your LiveKit subdomain in
   both URLs. Replace `MRTCKEY` and `MRTCSECRET` with the key and secret
   from `livekit.yaml`. Tuwunel refuses to start unless all three of
   `url`, `api_key` and `api_secret` are set, and unless `url` starts with
   `wss://` (or `ws://`) and contains no user name or password.

   ```toml
   [global.livekit]
   url = "wss://matrix-rtc.yourdomain.com"
   api_key = "MRTCKEY"
   api_secret = "MRTCSECRET"

   [[global.well_known.rtc_transports]]
   type = "livekit"
   url = "wss://matrix-rtc.yourdomain.com"
   ```

   Tuwunel sends clients the WebSocket `url` as written. Clients use it
   to connect to LiveKit. Tuwunel calls LiveKit's API at the same address,
   with `wss://` changed to `https://` (or `ws://` to `http://`) and any
   path kept, here `https://matrix-rtc.yourdomain.com`.

   Tuwunel advertises the address as an `m.livekit` transport (calling
   service) on its `rtc/transports` endpoint and in the `.well-known` file
   it serves. The extra `livekit` entry is for clients that recognize only
   that type. Its `url` must exactly match the one in `[global.livekit]`.

   If you serve `.well-known` yourself, omit the
   `org.matrix.msc4143.rtc_foci` key from
   [step 3.2](installation.md#32-well-known-served-independently). Current
   clients read Tuwunel's endpoint.

   Check your existing `rtc_transports` entries. Remove any `m.livekit` or
   `livekit` entry that points to another `url` and has no
   `livekit_service_url`. Clients that choose it get a `400` error when
   they ask Tuwunel for a token, and the call fails. Tuwunel warns about
   these entries at startup and on reload. You can also remove an
   `m.livekit` entry that repeats Tuwunel's own address.

3. Set up the webhook, so that LiveKit tells Tuwunel when a caller joins
   or leaves. Add the following to `livekit.yaml` in your MatrixRTC
   directory. Replace `MRTCKEY` with the same key as in step 2. Use a URL
   where LiveKit can reach Tuwunel.

   ```yaml
   webhook:
     api_key: MRTCKEY
     urls:
       - https://matrix.yourdomain.com/_tuwunel/livekit/webhook
   ```

   If LiveKit uses host networking and both services run on the same host,
   you can use `http://127.0.0.1:8008/_tuwunel/livekit/webhook`. If the
   URL goes through a reverse proxy, it must forward `/_tuwunel/` to
   Tuwunel.

   LiveKit signs each webhook with the key and its secret. Tuwunel answers
   a webhook it cannot verify with a `401` error, and LiveKit does not
   send it again.

   > [!WARNING]
   > Without the webhook, someone who leaves a Matrix room or is banned
   > can use an earlier token to rejoin its call for up to an hour.
   > Tuwunel also waits until its next check with LiveKit before sending
   > a leave on a caller's behalf.

4. Restart LiveKit and Tuwunel. Tuwunel refuses a configuration reload
   that changes `url`, `api_key` or `api_secret`. Run the
   [transport check](troubleshooting.md#clients-report-that-the-server-has-no-matrixrtc-transport)
   and look for an `m.livekit` entry with your `url` in `transports`.
   While native mode is on, `/_matrix/client/versions` also lists
   `org.matrix.msc4195.stable` under `unstable_features`.

Two situations need extra care after setup.

- If an [application service](appservice.md) claims `rtc/livekit`,
  turning on native mode directs its token and delegated leave requests to
  Tuwunel. The startup warning names the affected registration.
- Tuwunel follows only the LiveKit server its `url` names. If you move
  native mode to another LiveKit server, let the calls on the old one end
  before you shut it down. Tuwunel no longer removes departed users from
  those calls, and a caller's delegated leave there is sent only when its
  own delay runs out.

## Users from other servers

Users from other servers who get their token from Tuwunel can join calls
on your LiveKit server and receive audio and video. They cannot send any
unless `remote_publish_servers` lists their server. Your own users can
always send.

If a caller's own server runs no LiveKit server, they can see and hear
calls on yours, but nobody can see or hear them unless you list their
server.

`remote_publish_servers` is a list of regular expressions (text
patterns), matched against server names. `'.*'` lists every server, which
lets any user in a room your server is in send media through your LiveKit
server at your expense.

A pattern matches anywhere in a server name unless you anchor it with `^`
and `$`, as in the example below, and a `.` matches any character unless
written as `\.`. Tuwunel warns at startup about a pattern written as a
plain name, such as `example.com`.

Put `remote_publish_servers` in the same `[global.livekit]` section as
the settings in step 2 above. Tuwunel refuses to start if the list holds
any pattern and the section lacks `url`, `api_key` or `api_secret`. An
empty list needs none of them. A configuration reload applies a change
to tokens requested afterward. Tokens already issued keep what they
allowed.

```toml
[global.livekit]
remote_publish_servers = ['^example\.com$', '^friends\.example\.org$']
```

## Tokens and LiveKit rooms

Before it answers a token request, Tuwunel asks LiveKit to create the
call's room, or to keep the one that already exists. If LiveKit cannot be
reached, does not answer within 5 seconds, or refuses the request, the
client gets a `502` error, "The call server could not be reached.", and
the call does not start. Tuwunel logs `LiveKit RoomService call failed`
with the reason.

Tuwunel sends LiveKit only the room's name, so the room settings in your
`livekit.yaml` apply to every call.

Each token admits its caller for one hour. LiveKit renews the token of a
caller who stays connected, so calls can last longer. The hour limits how
long a token can still admit someone who is not connected.

LiveKit never learns Matrix room IDs or user IDs. The room names and
participant identities in LiveKit's logs are hashes.

## How Tuwunel removes callers

Tuwunel records which call participant each token admits. It uses these
records in two ways.

- When someone leaves a Matrix room, is kicked or is banned from it,
  Tuwunel removes them from the calls they joined in that room with its
  tokens.
- When LiveKit tells Tuwunel that a participant has joined a call (the
  webhook from step 3), Tuwunel checks whether that caller still belongs
  to the Matrix room.

Tuwunel discards the records after about seven days, or sooner if a flood
of token requests fills the space for them. If the record for either check
is gone, the participant can stay in the call.

Each check asks LiveKit to remove the participant once and never retries.
If that request fails, for example because LiveKit cannot be reached,
Tuwunel logs the failure and the participant can stay in the call.

## Running both token services

Older clients need lk-jwt-service to join. If you run it alongside
native mode on the same LiveKit server, use lk-jwt-service `v0.10.0`
or later. Earlier versions use a different name for the same call and
put callers in separate LiveKit rooms. Even with a compatible version,
older clients receive no audio or video from callers in native mode,
whose clients announce a transport the older clients do not read.

To set it up:

1. Follow sections 1 through 6 of [Installation](installation.md) in full,
   including the lk-jwt-service container and its proxy routes.
2. Keep the `livekit_url` setting and discovery configuration from
   [section 3](installation.md#3-configure-well-known).
3. Add the TOML settings shown in step 2 above.
4. Follow steps 3 and 4 above to set up the webhook, restart both
   servers, and check the result.

Tuwunel lists custom `rtc_transports` entries first, then its own
`m.livekit` transport, then `livekit_url`. Newer clients can still use
native mode.

`remote_publish_servers` applies only to tokens Tuwunel issues.
lk-jwt-service decides for its own tokens. On its own endpoints, these
users send and every other caller only receives:

- `0.10.x`: users of the servers in `LIVEKIT_FULL_ACCESS_HOMESERVERS`.
- `0.11.0` and later: users of `LIVEKIT_HS_SERVER_NAME`.

For token requests that other servers send over federation in
[application service mode](appservice.md), the
`LIVEKIT_REMOTE_CAN_PUBLISH_HOMESERVERS` setting decides. Versions
`0.10.0` and `0.10.1` let every server's users send by default; `0.11.0`
and later let none.
