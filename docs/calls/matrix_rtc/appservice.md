# Application Service Mode

Read this page if you want lk-jwt-service to check room membership before
it issues call tokens. It works by registering lk-jwt-service with Tuwunel
as an [application service](../../appservices.md): a helper program that
Tuwunel trusts with extra abilities.

## Why use it

The [installation guide](installation.md) runs lk-jwt-service in its
standalone mode. Standalone mode never checks room membership: any user
of a full-access homeserver gets a token for any room. lk-jwt-service
removed standalone mode in `0.11.0`, and from that version on the settings
on this page are required.

In application service mode, with Tuwunel as its only full-access
homeserver, lk-jwt-service asks Tuwunel whether each caller is joined to
the call's room before it issues a token. It uses
[MSC4502](https://github.com/matrix-org/matrix-spec-proposals/pull/4502)
for this. This works for callers from other servers too, as long as
Tuwunel is in the room.

The registration below also lets clients and other Matrix servers reach
lk-jwt-service through Tuwunel, using
[MSC4512](https://github.com/matrix-org/matrix-spec-proposals/pull/4512).
Tuwunel authenticates requests to
`/_matrix/client/v1/rtc/livekit/...` and
`/_matrix/federation/v1/rtc/livekit/...` and forwards them to
lk-jwt-service.

Matrix servers talk to each other through federation. Over federation,
other homeservers can reach your lk-jwt-service without a public
lk-jwt-service URL. Your lk-jwt-service can also have Tuwunel sign and
send federation requests under that prefix, to get a token for your users
from another server's lk-jwt-service.

> [!WARNING]
> Keep `ASTOKEN` and `HSTOKEN` secret. The `.*` users namespace in this
> registration lets whoever holds `ASTOKEN` act as any local user. The
> scope lets them ask about any user or server in any room Tuwunel is in.
> The proxy prefix lets them send federation requests as your server under
> `/_matrix/federation/<version>/rtc/livekit`.

## Set up application service mode

1. Generate two more random strings, `ASTOKEN` and `HSTOKEN`, e.g. with
   `pwgen -s -1 64` for each.
2. Create a directory for registration files, e.g.
   `mkdir -p /etc/tuwunel/appservices`, and write the following to
   `/etc/tuwunel/appservices/lk-jwt-service.yaml`, replacing `ASTOKEN` and
   `HSTOKEN`:

   ```yaml
   id: lk-jwt-service
   url: null # lk-jwt-service needs no events
   as_token: ASTOKEN
   hs_token: HSTOKEN
   sender_localpart: _lk_jwt_service
   namespaces:
     users:
       - exclusive: false
         regex: ".*"
   io.element.msc4502.scopes:
     - "urn:matrix:client:io.element.msc4502:rooms:is_joined"
   io.element.msc4512.proxy_prefix: "rtc/livekit"
   io.element.msc4512.proxy_url: "http://127.0.0.1:8081" # lk-jwt-service, as Tuwunel reaches it
   ```

   The namespace is not exclusive, so it reserves no user names. Tuwunel
   queues no events for a registration whose `url` is `null`.

   Set `proxy_url` to an address Tuwunel can use to reach lk-jwt-service.
   Use the port `compose.yaml` publishes when Tuwunel runs on the same
   host. When both containers share a Docker network, use
   `http://matrix-rtc-jwt:8081`.

   Only one registration may claim `rtc/livekit`. Tuwunel logs an invalid
   or already claimed prefix at startup and loads the registration
   without it.

   > [!WARNING]
   > An invalid registration file, for example one reusing another
   > registration's `as_token`, stops appservice loading at startup.
   > Tuwunel logs the error. That registration and any loaded after it
   > stay unavailable until you fix the file and restart Tuwunel.

3. Point `appservice_dir` at that directory in the `[global]` section of
   `tuwunel.toml` and restart Tuwunel:

   ```toml
   appservice_dir = "/etc/tuwunel/appservices"
   ```

   Tuwunel loads every `.yaml` and `.yml` file in the directory at each
   start, so keep other files out of it.

   After restarting, send `!admin appservices list` in the admin room.
   Check that the list includes `lk-jwt-service`. If it does not, check
   Tuwunel's startup logs for a registration error.

   Tuwunel reads the file again at every start, so a registration key that
   a later release learns takes effect without registering again. A
   registration made with `!admin appservices register` is stored as the
   running release understood it, so register it again to pick up such a
   key. An unknown scope grants no permission and is logged as a warning
   at startup. `!admin appservices register` is stricter: it refuses a
   registration with an unknown scope, an invalid proxy prefix, or a
   prefix another registration already claims.

4. Give lk-jwt-service the same file, name your homeserver, and update it
   to `0.11.0`. Open `compose.yaml` in your MatrixRTC directory and edit
   the `matrix-rtc-jwt` service. Change `image` to
   `ghcr.io/element-hq/lk-jwt-service:0.11.0`. Remove the
   `LIVEKIT_FULL_ACCESS_HOMESERVERS` line. Then add these settings to
   `environment`:

   ```yaml
         - LIVEKIT_AS_REGISTRATION_FILE=/etc/lk-jwt-service/registration.yaml
         - LIVEKIT_HS_SERVER_NAME=yourdomain.com # Your server_name from tuwunel.toml
   ```

   Mount the same registration file in `matrix-rtc-jwt`:

   ```yaml
       volumes:
         - /etc/tuwunel/appservices/lk-jwt-service.yaml:/etc/lk-jwt-service/registration.yaml:ro
   ```

   With plain Docker, run the image
   `ghcr.io/element-hq/lk-jwt-service:0.11.0`, drop
   `-e LIVEKIT_FULL_ACCESS_HOMESERVERS`, and add the same settings as
   `-e LIVEKIT_AS_REGISTRATION_FILE="/etc/lk-jwt-service/registration.yaml"`,
   `-e LIVEKIT_HS_SERVER_NAME="yourdomain.com"` and
   `-v /etc/tuwunel/appservices/lk-jwt-service.yaml:/etc/lk-jwt-service/registration.yaml:ro`.

   > [!WARNING]
   > If you stay on lk-jwt-service `0.10.x`, keep
   > `LIVEKIT_FULL_ACCESS_HOMESERVERS` set to `yourdomain.com` alone.
   > `0.10.x` checks room membership on its own endpoints (`/sfu/get`,
   > `/get_token` and `/delegate_delayed_leave`) only while that list names
   > exactly the server in `LIVEKIT_HS_SERVER_NAME`. It logs a warning at
   > startup when the list does not match.
   >
   > `0.11.0` and later always check room membership and ignore the list.
   > They log a warning while it is set.
   >
   > For [call tokens requested through Tuwunel](#call-tokens-through-tuwunel),
   > room membership is checked regardless of this list.

5. lk-jwt-service finds Tuwunel through
   `https://yourdomain.com/.well-known/matrix/client`, set up in
   [section 3](installation.md#3-configure-well-known) of the installation
   guide. If the container cannot reach that address, give it Tuwunel's
   client API address directly, e.g.
   `LIVEKIT_CS_API_URL_OVERRIDES=yourdomain.com=http://tuwunel:8008`.
6. Recreate the lk-jwt-service container. With Docker Compose, run
   `docker compose up -d` from your MatrixRTC directory.

## Call tokens through Tuwunel

To have Element Call request its call token through Tuwunel, add both
entries below to the `[global.well_known]` section of `tuwunel.toml`.
Replace `matrix-rtc.yourdomain.com` with your MatrixRTC domain. Use only
`url` for the address in each entry. Adding `livekit_service_url` to the
`livekit` entry would send Element Call `0.28.1` and `0.28.2` directly
to lk-jwt-service.

```toml
[[global.well_known.rtc_transports]]
type = "m.livekit"
url = "wss://matrix-rtc.yourdomain.com"

[[global.well_known.rtc_transports]]
type = "livekit"
url = "wss://matrix-rtc.yourdomain.com"
```

Keep `livekit_url` from [section 3](installation.md#3-configure-well-known)
for older clients. Tuwunel lists the `livekit` transport it generates from
that setting after the two entries above.

The client's Element Call version determines which entry it uses.

| Element Call version | Transport it uses |
|---|---|
| `0.29` and later | The first `m.livekit` entry. |
| `0.28.1` and `0.28.2` | The first `livekit` entry. If the list has none, the client falls back to the `livekit_service_url` in its own `config.json` when one is set, and otherwise reports that the homeserver advertises no MatrixRTC transport. |
| `0.28.0` and earlier | A `livekit` entry with a `livekit_service_url`. The entry from `livekit_url` sends these clients directly to lk-jwt-service. |

For call checks and container logs, see [Troubleshooting](troubleshooting.md).
