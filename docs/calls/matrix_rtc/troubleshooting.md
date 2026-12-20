# Troubleshooting

If calls do not work, start with
[Testing your setup](#testing-your-setup). It tells you whether the setup
is working and where to look next. If you already know your symptom, jump
to it:

- [Calls connect for some clients but not others](#calls-connect-for-some-clients-but-not-others):
  calls work from outside your home network but fail on it, or only some
  browsers fail.
- [Calls stop working after some hours](#calls-stop-working-after-some-hours):
  calls work after a restart, then fail later.
- [Clients report that the server has no MatrixRTC transport](#clients-report-that-the-server-has-no-matrixrtc-transport):
  Element X or Element Call says no transport is available.
- [Element X fails every call with `OPEN_ID_ERROR`](#element-x-fails-every-call-with-open_id_error):
  every call fails right away in Element X.
- [Docker bridge addresses advertised as candidates](#docker-bridge-addresses-advertised-as-candidates):
  calls fail to connect and the LiveKit log lists Docker addresses.
- [Tuwunel refuses to start because of `livekit_url`](#tuwunel-refuses-to-start-because-of-livekit_url):
  startup stops with an error about the LiveKit JWT service URL.
- [Calls fail in native mode with a `502` error](#calls-fail-in-native-mode-with-a-502-error):
  no call starts, and Tuwunel logs `LiveKit RoomService call failed`.
- [LiveKit's webhook requests fail](#livekits-webhook-requests-fail):
  Tuwunel answers LiveKit's webhook with `401` or `404`.
- [Calls start, but nobody can hear or see anyone](#calls-start-but-nobody-can-hear-or-see-anyone):
  the call opens, but no audio or video arrives.
- [A call with another server works in only one direction](#a-call-with-another-server-works-in-only-one-direction):
  remote users receive your users' media, but not the other way round.
- [lk-jwt-service cannot create the LiveKit room](#lk-jwt-service-cannot-create-the-livekit-room):
  lk-jwt-service gets a `401` error from LiveKit.
- [Unable to verify room membership](#unable-to-verify-room-membership):
  in application service mode, token requests fail with `502`.
- [Element Call says the homeserver does not support Matrix 2.0 calls](#element-call-says-the-homeserver-does-not-support-matrix-20-calls):
  Element Call's Matrix 2.0 mode refuses to start.
- [Cinny cannot make calls on a server in native mode](#cinny-cannot-make-calls-on-a-server-in-native-mode):
  Cinny `4.12.8` or earlier says your homeserver does not support calling,
  or its calls fail.
- [Nobody can hear Cinny 5 callers in encrypted rooms](#nobody-can-hear-cinny-5-callers-in-encrypted-rooms):
  in an encrypted room, a call connects but nobody hears callers on Cinny.

## Testing your setup

How you test calls depends on what issues the call tokens. Use the first
section below if lk-jwt-service does, and the second if Tuwunel does itself
in [native mode](native.md).

### With lk-jwt-service

Test your configuration with the `testmatrix` utility
[provided by spaetz](https://codeberg.org/spaetz/testmatrix). Install it
with `pip install testmatrix`, which needs Python and pip.

`testmatrix` needs an access token for your account. In Element Web, find
it at the bottom of the "Help & About" section of the settings. In Cinny,
it is in the "Developer Tools" section of the settings.

Run the following, replacing `YOUR_TOKEN` with that access token:

```
testmatrix -u @your-user:yourdomain.com -t YOUR_TOKEN yourdomain.com
```

The output tells you whether calls are properly set up.

If all tests are successful, you get credentials for
the [LiveKit Connection Tester](https://livekit.com/webrtc/connection-test).
Use it to test whether your LiveKit service can route calls.

If any of these tests fail, read the container logs. Run
`docker compose logs --follow` in the directory where your `compose.yaml`
is located.

### In native mode

Use these checks when Tuwunel issues the call tokens itself
([native mode](native.md)).

`testmatrix` `0.2.4` tests only lk-jwt-service. It skips the `m.livekit`
transport and any `livekit` entry without a `livekit_service_url`. On a
server in native mode it reports that no LiveKit service is configured
and prints no credentials, even when calls work. Its other checks, such as
those of `.well-known`, still apply.

If you
[run both token services](native.md#running-both-token-services), its
credentials come from lk-jwt-service. Run the checks below as well.

1. Run the
   [transport check](#clients-report-that-the-server-has-no-matrixrtc-transport)
   and look for an `m.livekit` entry with your LiveKit `url` in
   `transports`.
2. Place a call between two accounts that have both joined the room, and
   check that each can see and hear the other. Tuwunel gives a token only
   to a user who has joined the call's Matrix room. If no call starts and
   token requests get a `502` error, see
   [Calls fail in native mode with a `502` error](#calls-fail-in-native-mode-with-a-502-error).
3. If the call starts but no audio or video arrives, work through the
   media path in
   [Calls start, but nobody can hear or see anyone](#calls-start-but-nobody-can-hear-or-see-anyone).

## Calls connect for some clients but not others

**Symptom.** Calls work for clients outside your local network but fail
for clients on the same LAN (local network) as the LiveKit server. The
failure also depends on the browser: Firefox often breaks while Chromium
works, or the other way round.

**Cause.** This is usually a NAT routing problem, not a problem with
LiveKit's configuration. NAT is what your router does to share one public IP
address among the devices on your network. LiveKit advertises the
server's public IP as an ICE candidate via STUN. An ICE candidate is an
address a client can try in order to reach the server, and STUN is how
LiveKit learns its own public address. Clients on the same LAN that try
to reach that public IP must go out through the router and back into the
LAN. This feature is called "NAT loopback" or "hairpin NAT". Some routers
do not support it, and in that case local clients cannot establish a
media path to any candidate that names the public IP.

Browsers differ in how aggressively they retry alternative candidates and
in how they handle host candidates under mDNS obfuscation. So the same
network can break one browser while another works.

**Fix.** Make local clients resolve the MatrixRTC subdomain to the LAN
address, so they bypass the router for that traffic. Most routers expose
this as a "local DNS override", "DNS rewrite", or "host override"
setting. Alternatively, run a small local DNS resolver (dnsmasq, AdGuard
Home, Pi-hole) on the network and point LAN clients at it. External
clients continue to resolve the subdomain to the public IP via public DNS.

**If calls connect on the LAN but carry no audio or video.** The DNS
override changes where clients connect to LiveKit. It does not change the
candidates LiveKit sends them for media, which still name the public IP.
Have LiveKit also offer its LAN address. This works only when both of
these hold:

- LiveKit runs with host networking (`network_mode: "host"`, as in
  [section 2.1](installation.md#21-create-docker-compose-containers) of
  the installation guide). With port mappings instead, the local address
  LiveKit would offer is the container's own, which other machines on
  the LAN normally cannot reach.
- LiveKit uses `use_external_ip: true` (options A and C under
  [Tell LiveKit your public address](installation.md#tell-livekit-your-public-address)).
  Do not use it with option B (`node_ip`): from LiveKit 1.13.6 on, it
  keeps every address the server finds there, the Docker bridge
  addresses included, which undoes what option B is for.

If both hold and you run LiveKit 1.13.0 or later, add
`advertise_internal_ip: true` to the `rtc` block of `livekit.yaml` (it is
off by default), then restart LiveKit:

```yaml
rtc:
  # ...
  use_external_ip: true
  advertise_internal_ip: true
```

LiveKit then keeps each local address as a candidate beside the public
address it maps to, instead of replacing it. Its startup log line
`using external IPs` shows the setting as `advertiseInternalIP`.

## Calls stop working after some hours

**Symptom.** Calls work after LiveKit starts but begin failing some hours
later. Restarting LiveKit (or rebooting the server) brings them back until
the next time.

**Cause.** Your public IP address is probably changing. Many home
internet connections receive a new address from time to time, some on a
fixed schedule.

With `use_external_ip: true`, LiveKit discovers the public address once,
when it starts, and advertises it to clients for as long as it runs.
After the address changes, clients are still sent the old one and cannot
reach LiveKit. Keeping your DNS records current, for example with a
dynamic DNS client, does not change what LiveKit advertises.

To confirm, compare the address in LiveKit's startup log with your
current public address while calls are failing:

```bash
docker logs matrix-rtc-livekit 2>&1 | grep "using external IPs"
curl -4 https://ifconfig.me
```

**Fix.** If the two addresses differ, LiveKit needs a restart whenever the
address changes. The script below checks the public address and restarts
the container when it has changed.

1. Save the script as `/usr/local/bin/livekit-ip-watch.sh`. Set
   `CONTAINER` to your LiveKit container's name if it differs
   (`docker ps` lists them).

   ```sh
   #!/bin/sh
   # Restart LiveKit whenever the public IP address changes.

   CONTAINER=matrix-rtc-livekit
   STATE=/var/lib/livekit-ip
   PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

   NEW=$(curl -4 -fsS -m 10 https://ifconfig.me) || exit 0
   echo "$NEW" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' || exit 0
   OLD=$(cat "$STATE" 2>/dev/null)

   if [ "$NEW" != "$OLD" ]; then
       logger -t livekit-ip-watch "Public IP changed from ${OLD:-unknown} to $NEW, restarting $CONTAINER"
       docker restart "$CONTAINER" >/dev/null && echo "$NEW" > "$STATE"
   fi
   ```

2. Make it executable with
   `sudo chmod +x /usr/local/bin/livekit-ip-watch.sh`.
3. Run it once by hand with `sudo /usr/local/bin/livekit-ip-watch.sh`. The
   first run restarts LiveKit, since no address has been saved yet, and
   records the current one in `/var/lib/livekit-ip`.
4. Run it every five minutes by adding this line to root's crontab
   (`sudo crontab -e`):

   ```
   */5 * * * * /usr/local/bin/livekit-ip-watch.sh
   ```

Each restart is logged, and `journalctl -t livekit-ip-watch` lists them.
A call in progress when the address changes still drops; new calls work
again once the script has restarted LiveKit.

## Clients report that the server has no MatrixRTC transport

**Symptom.** Element X or Element Call says that no transport is
available, even when `.well-known/matrix/client` carries a correct
`org.matrix.msc4143.rtc_foci` key.

**Cause.** These clients read the server's transports from the
`rtc/transports` endpoint
([section 3](installation.md#3-configure-well-known) of the installation
guide). Tuwunel builds the list from
`[[global.well_known.rtc_transports]]`, `[global.livekit]` and
`livekit_url` in `tuwunel.toml`, in that order. With none of them set,
the endpoint answers with an empty list. This is the usual cause when
something other than Tuwunel serves your `.well-known`.

**Check.** Request the endpoint directly with a valid access token from an
account on your server. Guest accounts work too. Replace `$TOKEN` below
with your access token. A request without a token returns
`M_MISSING_TOKEN`.

```bash
curl -s -H "Authorization: Bearer $TOKEN" https://matrix.yourdomain.com/_matrix/client/v1/rtc/transports
```

**Fix.** If `transports` is empty, set `livekit_url` as in
[step 3.1](installation.md#31-well-known-served-by-tuwunel) for
lk-jwt-service, or configure `[global.livekit]` for
[native mode](native.md). Restart Tuwunel and run the command again.

- For lk-jwt-service, look for your `livekit_service_url` in `transports`.
- For native mode, look for `m.livekit` with your LiveKit `url`. Element
  Call `0.28.1` and `0.28.2`, including the one built into Element X
  `26.11`, also need the `livekit` entry from
  [native mode step 2](native.md#set-up-native-mode).

## Element X fails every call with `OPEN_ID_ERROR`

**Symptom.** Element X, and other clients built on a current
matrix-rust-sdk, fail every call with `OPEN_ID_ERROR`, while clients that
still read `.well-known` first may keep working. The reverse proxy logs
requests for `/sfu/get` on the wrong host, typically
`"OPTIONS /sfu/get" 405` on its default or homeserver site. The same
error also covers token failures, so this is one possible cause among
several.

**Cause.** The usual cause is a `livekit_url` in `tuwunel.toml` that names
the wrong address (often the homeserver itself) while a separately served
`.well-known/matrix/client` is correct. Current clients ask the
`rtc/transports` endpoint first and read `.well-known` only when the
server does not implement it, so Tuwunel's answer wins. When Tuwunel
serves `.well-known` itself, both come from the same settings and cannot
disagree, so this applies to
[step 3.2](installation.md#32-well-known-served-independently) setups.

**Check.** Compare the two answers. Replace `$TOKEN` with a valid access
token from an account on your server, as in the check above.

```bash
curl -s -H "Authorization: Bearer $TOKEN" https://matrix.yourdomain.com/_matrix/client/v1/rtc/transports
curl -s https://yourdomain.com/.well-known/matrix/client
```

**Fix.** Each `livekit_service_url` must be the same URL in both, the
`matrix-rtc` address from
[section 3](installation.md#3-configure-well-known), never the homeserver
itself. Entries under `[[global.well_known.rtc_transports]]` are
advertised alongside `livekit_url`, so remove stale ones. Correct
`livekit_url` and restart Tuwunel.

Element X keeps the previous answer in memory for up to a day and can go
on calling the old address after the fix. Closing the app fully clears it
(on Android, App info, then Force stop; swiping it away may leave it
running). If it still uses the old address, wait: the cached answer
expires within a day, and the first call after that may still use it once
while the client refreshes.

**Element Web in native mode.** An Element Web too old for
[native mode](native.md) can fail every call with the same error, while
the same account can call from app.element.io. The browser may request
`/sfu/get` from the Element Web host itself. Element Web has its own
built-in Element Call, so the Element Web version decides; the
[client table](native.md) lists which releases can use native mode.
Find the version in the "Help & About" section of Element Web's settings.
A distribution package can be months behind the latest release.

Update Element Web to `1.12.37` or later. Element Web `1.12.34` to
`1.12.36` also work, with the `livekit` entry from
[native mode step 2](native.md#set-up-native-mode). If you cannot update
it, run lk-jwt-service beside native mode, as in
[Running both token services](native.md#running-both-token-services).
Element Web `1.12.27` and earlier use the first entry in `.well-known`,
whatever it is, so put the lk-jwt-service entry first, as the
[Cinny fix](#cinny-cannot-make-calls-on-a-server-in-native-mode)
describes. Do not set a `livekit_service_url` that points to LiveKit:
that field is only for lk-jwt-service.

## Docker bridge addresses advertised as candidates

**Symptom.** Calls fail to connect, and the LiveKit container log shows
Docker bridge addresses in its `using external IPs` line.

**Cause.** With host networking, LiveKit gathers candidate addresses (the
addresses it offers to clients, as described above) from every interface
on the host. This includes Docker bridge gateways (`docker0` and
per-network `br-*` addresses, typically `172.17.x.x` and up). Clients are
therefore offered unreachable candidates.

**Fix.** See [step 2.2](installation.md#22-create-livekit-configuration)
for the `node_ip` and `external_ip_only` settings that suppress them.

## Tuwunel refuses to start because of `livekit_url`

**Symptom.** Tuwunel stops at startup with the error "LiveKit JWT service
URL must be an absolute https:// URL with a host." A configuration reload
with the same value is refused, and the running configuration stays.

**Cause.** `livekit_url` in `tuwunel.toml` is not a complete `https://`
address. A bare host such as `matrix-rtc.yourdomain.com`, an `http://`
address and an empty value (`livekit_url = ""`) are all refused. Clients
receive the value exactly as written, and a web client would treat a bare
host as an address on its own site and send the caller's token there.

**Fix.** Set the full address of your lk-jwt-service, as in
[step 3.1](installation.md#31-well-known-served-by-tuwunel), for example
`livekit_url = "https://matrix-rtc.yourdomain.com"`. If you do not run
lk-jwt-service, remove the line or comment it out.

## Calls fail in native mode with a `502` error

**Symptom.** In [native mode](native.md), no call starts. Token requests
get a `502` error, "The call server could not be reached.", and Tuwunel
logs `LiveKit RoomService call failed` with the reason.

**Cause.** Tuwunel creates the call's room on LiveKit before it hands out
a token, and that request failed. Either Tuwunel could not reach LiveKit's
API within 5 seconds, or LiveKit refused the request. Tuwunel calls the
API at the `https://` form of the `url` in `[global.livekit]`. LiveKit
refuses the request when `api_key` and `api_secret` do not match a key
pair in the `keys` section of `livekit.yaml`.

**Check.** Read the reason in Tuwunel's log line. From the host Tuwunel
runs on, check that LiveKit answers at that address:

```bash
curl -v https://matrix-rtc.yourdomain.com
```

Any HTTP answer shows that the address is reachable. A timeout, a refused
connection or a certificate error shows that it is not.

**Fix.** Make LiveKit reachable from Tuwunel at that address, or correct
`api_key` and `api_secret` so they match `livekit.yaml`. Changing
`api_key` or `api_secret` takes a restart of Tuwunel.

## LiveKit's webhook requests fail

**Symptom.** Your reverse proxy log shows LiveKit's requests to
`/_tuwunel/livekit/webhook` answered with `401` or `404`.

**Cause.** A `401` means Tuwunel could not verify the request's
signature. LiveKit signs each webhook with the key named in
`webhook.api_key` in `livekit.yaml` and that key's secret, and Tuwunel
checks it against `api_key` and `api_secret` in `[global.livekit]`.
LiveKit does not send a refused webhook again. Tuwunel logs the reason
only at debug level, so its log usually shows nothing.

A `404` means Tuwunel did not have native mode set up when it started.
Tuwunel answers at that address only while `url`, `api_key` and
`api_secret` are all set in `[global.livekit]`. A reverse proxy that does
not forward `/_tuwunel/` to Tuwunel can also cause it.

**Fix.** For a `401`, set `webhook.api_key` to the same key as `api_key`
in `[global.livekit]`, and check that its secret in `keys` matches
`api_secret`, then restart LiveKit. For a `404`, finish
[native mode step 2](native.md#set-up-native-mode) and restart Tuwunel,
or forward `/_tuwunel/` to Tuwunel in your reverse proxy.

## Calls start, but nobody can hear or see anyone

**Symptom.** A call opens and callers join it, but no audio or video
arrives.

**Cause.** Audio and video travel between the callers' devices and
LiveKit directly, never through Tuwunel. A call that starts shows that
Tuwunel and the token service let the callers in, so the media path between
the callers and LiveKit is usually blocked.

**Check.** If only callers on Cinny are silent, and only in encrypted
rooms, see
[Nobody can hear Cinny 5 callers in encrypted rooms](#nobody-can-hear-cinny-5-callers-in-encrypted-rooms).
In native mode, when every caller is from another server, first
check that `remote_publish_servers` lists their servers. Without that,
Tuwunel's tokens let those callers receive but not send
([Users from other servers](native.md#users-from-other-servers)). Otherwise,
with lk-jwt-service, run the tests in
[Testing your setup](#with-lk-jwt-service), including the LiveKit
Connection Tester. In native mode, `testmatrix` gives you no credentials
for the Connection Tester, so go on to the fix below.

**Fix.** Work through the media path:

- Open ports `7881/tcp` and `50100:50200/udp` in your firewall, and
  forward them if you are behind NAT
  ([step 4](installation.md#4-configure-firewall)).
- Check which public address LiveKit gives clients
  ([step 2.2](installation.md#22-create-livekit-configuration)), and the
  entries above on Docker bridge addresses, local networks and changing
  addresses.
- For callers on networks that block these ports, set up
  [TURN Relays](turn.md).

## A call with another server works in only one direction

**Symptom.** Calls among your own users work. When a user from another
server joins one, they receive your users' audio and video, but your users
receive nothing from them. Your users cannot join a call that runs on the
other server's LiveKit at all.

**Cause.** To let one of your users in, the other server's token service
checks that user with your server, by calling
`/_matrix/federation/v1/openid/userinfo` at your federation address. A
browser challenge in front of that address answers with a `403` page that
no server can pass, so the other server refuses your user a token. Common
sources are Cloudflare's Bot Fight Mode, its Under Attack mode, and
firewall rules with a challenge action. The other direction still works,
because your token service checks the remote users with their own server.

In native mode, a different cause produces only the first half of this. If
your users can still join calls on the other server's LiveKit, but their
users cannot send audio or video to yours, check `remote_publish_servers`.
Tuwunel lets users from another server send only when that setting lists
their server ([Users from other servers](native.md#users-from-other-servers)).

**Check.** Find your federation address in
`https://yourdomain.com/.well-known/matrix/server`. Then, from a server in
a data center rather than your home connection, run:

```bash
curl -sI https://matrix.yourdomain.com/_matrix/key/v2/server | grep -i cf-mitigated
```

`cf-mitigated: challenge` on a `403` answer confirms a Cloudflare
challenge.

**Fix.** Remove the challenge for your federation address. Turn off Bot
Fight Mode or Under Attack mode for it, exempt it from the rule that
challenges it, or set its DNS record to DNS only.

## lk-jwt-service cannot create the LiveKit room

**Symptom.** `testmatrix` fails when it creates the call's room on
LiveKit, and lk-jwt-service's log shows `CreateLiveKitRoom` failing with
a `401` error.

**Cause.** LiveKit refused lk-jwt-service's key. `LIVEKIT_KEY` and
`LIVEKIT_SECRET` do not match the `keys` section of `livekit.yaml`, often
because one of the files still holds an example value.

**Fix.** Put the same key and secret in `livekit.yaml` and in
lk-jwt-service's settings, as in
[step 2](installation.md#2-initial-setup), then recreate both containers.

## Unable to verify room membership

**Symptom.** In [application service mode](appservice.md), calls never
connect. Token requests get a `502` error, "Unable to verify room
membership", and lk-jwt-service logs `error checking room membership`
with an HTTP status code.

**Cause.** lk-jwt-service asks Tuwunel whether each caller is joined to
the call's room, and that check failed.

- A `404` means your Tuwunel is older than 2.1.0, the first release that
  answers the check.
- A `403` means the registration lacks the `io.element.msc4502.scopes`
  entry.

**Check.** On a server that supports the check,
`https://matrix.yourdomain.com/_matrix/client/versions` lists
`io.element.msc4502` under `unstable_features`.

**Fix.** For a `404`, upgrade Tuwunel to 2.1.0 or later. Until then, run
lk-jwt-service `0.10.1` in standalone mode:

1. Remove the settings and the volume that
   [step 4](appservice.md#set-up-application-service-mode) of the setup
   added.
2. Set its image to `ghcr.io/element-hq/lk-jwt-service:0.10.1`.
3. Set `LIVEKIT_FULL_ACCESS_HOMESERVERS` as in
   [section 2.1](installation.md#21-create-docker-compose-containers) of
   the installation guide.
4. Recreate its container.

Version `0.11.0` and later have no standalone mode and exit at startup
without the application service settings.

For a `403`, add the scope as in
[step 2](appservice.md#set-up-application-service-mode) of the setup. If
you registered with `!admin appservices register` on an earlier release,
register again.

## Element Call says the homeserver does not support Matrix 2.0 calls

**Symptom.** In its Matrix 2.0 mode, Element Call shows "Homeserver does
not support Matrix 2.0 calls" and says the homeserver does not advertise
support for sticky events (MSC4354).

**Cause.** Tuwunel 2.1.0 and later always advertise sticky events, as
`org.matrix.msc4354` in `/_matrix/client/versions`. Element Call shows
this error for two different reasons:

- Element Call on its own, in a browser, reads `/versions` and shows the
  error when the list lacks `org.matrix.msc4354`.
- Element Call built into another app, such as Element X, does not read
  `/versions`. It shows the error when the app has not allowed it to send
  sticky events. That depends on the app's release, and Tuwunel cannot
  change it.

**Check.** Open `https://matrix.yourdomain.com/_matrix/client/versions` and
look for `"org.matrix.msc4354": true`.

**Fix.** If it is missing, upgrade Tuwunel to 2.1.0 or later. If it is
there and the error survives a page reload, check that your reverse proxy
does not rewrite or cache `/versions`, and that the client uses your
homeserver. Element Call's default mode, compatibility mode, does not need
sticky events.

## Cinny cannot make calls on a server in native mode

**Symptom.** On a server in [native mode](native.md), Cinny `4.12.8` or
earlier shows "Your homeserver does not support calling." and offers no
call button. If lk-jwt-service also runs, Cinny may start a call that then
fails when it asks for a token.

**Cause.** Cinny `4.12.8` and earlier have two limits.

- Cinny decides whether your server supports calls from the
  `org.matrix.msc4143.rtc_foci` list in `.well-known/matrix/client` alone.
  It counts only an entry with a `livekit_service_url`, which means an
  lk-jwt-service. Native mode's entries have none, so Cinny turns calling
  off.
- Cinny `4.12.0` to `4.12.8` embed Element Call `0.19.1` or `0.20.1`,
  which cannot use native mode. These versions read only `.well-known` and
  use its first entry, whatever it is. Tuwunel lists your `rtc_transports`
  entries and native mode's transport before the lk-jwt-service entry from
  `livekit_url`, so the token request goes to an entry with no
  lk-jwt-service behind it.

**Check.** Read the `org.matrix.msc4143.rtc_foci` list your server
publishes:

```bash
curl -s https://yourdomain.com/.well-known/matrix/client
```

Cinny needs an entry with a `livekit_service_url`, and Cinny `4.12.0` to
`4.12.8` need it to be the first entry.

**Fix.** Update Cinny to `5.0.0` or later, which uses native mode. If
your rooms are encrypted, read
[Nobody can hear Cinny 5 callers in encrypted rooms](#nobody-can-hear-cinny-5-callers-in-encrypted-rooms)
first. For callers who stay on an older Cinny, run lk-jwt-service beside
native mode, as in
[Running both token services](native.md#running-both-token-services).
Then put its entry first in `.well-known`:

- If you serve `.well-known` yourself
  ([step 3.2](installation.md#32-well-known-served-independently)), list
  only the lk-jwt-service entry in `rtc_foci`. Clients that read Tuwunel's
  `rtc/transports` endpoint instead, such as Element X `26.11` and later,
  still use native mode.
- If Tuwunel serves `.well-known`, add an entry for lk-jwt-service as the
  first `[[global.well_known.rtc_transports]]` entry, ahead of the
  `livekit` entry from [native mode step 2](native.md#set-up-native-mode):

  ```toml
  [[global.well_known.rtc_transports]]
  type = "livekit"
  livekit_service_url = "https://matrix-rtc.yourdomain.com"
  ```

  Element Call `0.28.1` and `0.28.2`, including the one built into
  Element X `26.11`, use the first `livekit` entry, so they then get their
  tokens from lk-jwt-service as well.

Cinny fixed this in `5.0.0`
([cinnyapp/cinny#3187](https://github.com/cinnyapp/cinny/issues/3187)).

## Nobody can hear Cinny 5 callers in encrypted rooms

**Symptom.** In a call in an encrypted room, nobody hears a caller who
uses Cinny `5.0.0` to `5.0.2`, so two Cinny callers hear nothing from each
other. The same callers hear each other in an unencrypted room, and
callers on other clients, such as Element, still hear each other.

**Cause.** A bug in Cinny, on every homeserver and with either token
service. In an encrypted room, each caller's audio and video are
encrypted, and each caller sends the others the key to decrypt them.
Cinny `5.0.0` to `5.0.2` send that key in a form other clients discard, so
nobody can decrypt a Cinny caller's audio or video.

**Check.** Look in the room's settings to see whether it is encrypted.
Then try a call between the same callers in an unencrypted room. If they
hear each other there, this is the cause.

**Fix.** Update Cinny to `5.0.3` or later. Nothing on the server fixes
this.

Callers who cannot update yet can join calls in encrypted rooms from
another client, such as Element. A call that does not need encryption can
take place in a separate unencrypted room. You cannot turn encryption off
in a room that has it on.

Cinny fixed this in `5.0.3`
([cinnyapp/cinny#3217](https://github.com/cinnyapp/cinny/issues/3217)).
