# MatrixRTC/Element Call Setup

Element Call and other MatrixRTC clients need a separate server to forward
audio and video between callers. This server is called a selective
forwarding unit (SFU). This setup uses [Livekit](https://github.com/livekit/livekit)
as the SFU and [lk-jwt-service](https://github.com/element-hq/lk-jwt-service)
to issue the access tokens callers need to join a Livekit room. If you
want Tuwunel to issue the tokens, check which clients support
[native mode](#native-mode) before you start.

Use Docker or Docker Compose to run Livekit. Livekit also offers an
installation script, but we do not support or recommend that method.

Replace `yourdomain.com` throughout with the `server_name` in your
`tuwunel.toml`. The examples use `matrix-rtc.yourdomain.com` for Livekit.
If you choose another subdomain, substitute it wherever that address appears.

You also need a reverse proxy to forward requests to your calling services.
Section 5 has examples for Caddy, Nginx, and Traefik. If you use another
proxy, adapt the routing rules for it.

## 1. Set Up DNS

Create a DNS record for `matrix-rtc.yourdomain.com` pointing to your server.

## 2. Initial Setup

1. Create a directory for your MatrixRTC setup,
   e.g. `mkdir /opt/matrix-rtc`.
2. Change into that directory, e.g. `cd /opt/matrix-rtc`.
3. The following steps will require a key and a secret, referred to as
   `MRTCKEY` and `MRTCSECRET` hereafter. It is suggested that `MRTCKEY` is
   20 characters and `MRTCSECRET` is 64 characters. If you have `pwgen`
   installed, you can generate these with `pwgen -s -1 20` for `MRTCKEY`
   and `pwgen -s -1 64` for `MRTCSECRET`. Make a note of these values for
   use in later steps.

### 2.1 Create Docker Compose Containers

Note: If you are using plain Docker rather than Docker Compose, skip to
step 2.2.

1. Create and open a `compose.yaml` file in your MatrixRTC directory,
   e.g. `nano compose.yaml`.
2. Add the following. `MRTCKEY` and `MRTCSECRET` should be replaced with
   the values generated above.

```yaml
services:
  matrix-rtc-jwt:
    image: ghcr.io/element-hq/lk-jwt-service:latest
    container_name: matrix-rtc-jwt
    environment:
      - LIVEKIT_JWT_BIND=:8081
      - LIVEKIT_URL=wss://matrix-rtc.yourdomain.com
      - LIVEKIT_KEY=MRTCKEY # Random 20 character string
      - LIVEKIT_SECRET=MRTCSECRET # Random 64 character string
      - LIVEKIT_FULL_ACCESS_HOMESERVERS=yourdomain.com # Your server_name from tuwunel.toml
    restart: unless-stopped
    ports:
      - "8081:8081"

  matrix-rtc-livekit:
    image: livekit/livekit-server:latest
    container_name: matrix-rtc-livekit
    command: --config /etc/livekit.yaml
    restart: unless-stopped
    volumes:
      - ./livekit.yaml:/etc/livekit.yaml:ro
    network_mode: "host"
    # Uncomment the lines below and comment `network_mode: "host"` above to specify port mappings.
#    ports:
#      - "7880:7880/tcp"
#      - "7881:7881/tcp"
#      - "50100-50200:50100-50200/udp"
```

### 2.2 Create Livekit Configuration

1. Create and open a `livekit.yaml` file in your MatrixRTC directory,
   e.g. `nano livekit.yaml`.
2. Add the following. `MRTCKEY` and `MRTCSECRET` should be replaced with
   the values generated above.

```yaml
port: 7880
bind_addresses:
  - ""
rtc:
  tcp_port: 7881
  port_range_start: 50100
  port_range_end: 50200
  use_external_ip: true
  enable_loopback_candidate: false
keys:
  MRTCKEY: MRTCSECRET
```

> [!NOTE]
> The `enable_loopback_candidate` option above causes Livekit to include
> `127.0.0.1` and `::1` as ICE host candidates. It is intended for deployments
> where the public IP is mapped to the loopback interface on the host. Set it
> to `true` if you have that specific topology. If calls fail only for clients
> on the same LAN as the server, see the Troubleshooting section.

The `use_external_ip` option above makes Livekit discover the server's
public IP via STUN and advertise it to clients. This suits a host whose
public IP is not bound to a local network interface, such as a cloud VM
behind 1:1 NAT (AWS, GCP) or a server behind a router.

If the public IP is bound directly to a network interface, which is
typical for a VPS (Hetzner, OVH, netcup, and similar), prefer setting
the address explicitly. Replace `use_external_ip: true` with the
following, where `EXTERNAL_IP` is the server's public IP:

```yaml
rtc:
  # ...
  use_external_ip: false
  node_ip: "EXTERNAL_IP"
```

This matters because Livekit, running with host networking, gathers
candidate addresses from every interface on the host, including the
Docker bridge gateways (`docker0` and per-network `br-*` addresses,
typically `172.17.x.x` and up). These cannot be reached from outside,
but with `use_external_ip: true` they are still advertised to clients
as ICE host candidates, which can delay or prevent calls from
connecting. Setting `node_ip` advertises only the given address; note
that it only takes effect while `use_external_ip` is `false`. The
built-in TURN server (described further below) also allocates its relay
addresses at the node IP.

If your server is behind NAT with a dynamic public address, keep
`use_external_ip: true` and add `external_ip_only: true` to the `rtc`
block to suppress the bridge addresses instead. Livekit looks up the
public address only when it starts, so it also needs a restart whenever
that address changes; see
[Calls stop working after some hours](#calls-stop-working-after-some-hours).

## 3. Configure .well-known

Set `livekit_url` in your `tuwunel.toml` even when another server
publishes your `.well-known` file. Tuwunel builds its list of calling
services, called transports, from its own configuration. It never reads
that list from a `.well-known` file another server hosts.

Clients discover MatrixRTC through two places that Tuwunel serves:

- The `org.matrix.msc4143.rtc_foci` key in `.well-known/matrix/client`.
- The client API endpoint `GET /_matrix/client/v1/rtc/transports`, also
  served at `GET /_matrix/client/unstable/org.matrix.msc4143/rtc/transports`.

`/versions` advertises the stable path as `org.matrix.msc4143.stable`;
clients that do not look for that flag use the unstable path. Both
paths return the same list, under `transports` on the stable path and
`rtc_transports` on the unstable path.

A client such as Element X that gets an empty transport list from the
endpoint does not go on to read `.well-known`, which is why the
transport belongs in `tuwunel.toml`.

### 3.1. .well-known served by Tuwunel

*Follow this step if your `.well-known` configuration is served by Tuwunel.
Otherwise follow Step 3.2.*

1. Open your `tuwunel.toml` file, e.g. `nano /etc/tuwunel/tuwunel.toml`.
2. Find the commented-out `#livekit_url` line, remove the `#`, and set it
   to the full `https://` URL of your lk-jwt-service:

```toml
livekit_url = "https://matrix-rtc.yourdomain.com"
```

3. Check that the `[global.well_known]` heading above this line is
   uncommented and that `client` is set in that table to your homeserver
   URL. `.well-known` will not be served correctly otherwise.

### 3.2. .well-known served independently

*Follow this step if you serve your `.well-known/matrix` files directly.
Otherwise follow Step 3.1.*

1. Open your `.well-known/matrix/client` file,
   e.g. `nano /var/www/.well-known/matrix/client`.
2. Add the following to the end of this file:

```json
  "org.matrix.msc4143.rtc_foci": [
    {
      "type": "livekit",
      "livekit_service_url": "https://matrix-rtc.yourdomain.com"
    }
  ]
```

The final file should look something like this:

```json
{
  "m.homeserver": {
    "base_url":"https://matrix.yourdomain.com"
  },
  "org.matrix.msc4143.rtc_foci": [
    {
      "type": "livekit",
      "livekit_service_url": "https://matrix-rtc.yourdomain.com"
    }
  ]
}
```

> [!NOTE]
> Serving `.well-known` yourself covers only one of the two discovery
> surfaces. Set `livekit_url` in your `tuwunel.toml` as well, exactly as
> in Step 3.1, so the `rtc/transports` endpoint advertises the same
> focus. Without it that endpoint answers with an empty list and clients
> report that the server has no MatrixRTC transport, even though your
> `.well-known` is correct. If it names a different URL, current clients
> use that one instead of your `.well-known` (see Troubleshooting).

## 4. Configure Firewall

You will need to allow ports `7881/tcp` and `50100:50200/udp` through your
firewall. If you use UFW: `ufw allow 7881/tcp` and
`ufw allow 50100:50200/udp`.

If you are behind NAT, you will also need to forward `7880/tcp`, `7881/tcp`,
and `50100:50200/udp` to livekit.

## 5. Configure Reverse Proxy

As reverse proxies can be installed in different ways, step-by-step
instructions are not given for this section. If you use Caddy, follow
step 5.1; Nginx, follow step 5.2; Traefik, follow step 5.3.

### 5.1. Caddy

1. Add the following to your Caddyfile. If you are running Caddy in Docker,
   replace `localhost` with `matrix-rtc-jwt` in the first instance, and
   `matrix-rtc-livekit` in the second.

```
matrix-rtc.yourdomain.com {
    # This is matrix-rtc-jwt
    @jwt_service {
        path /sfu/get* /healthz* /get_token*
    }
    handle @jwt_service {
        reverse_proxy localhost:8081
    }
    # This is livekit
    handle {
        reverse_proxy localhost:7880 {
            header_up Connection "upgrade"
            header_up Upgrade {http.request.header.Upgrade}
        }
    }
}
```

2. Restart Caddy.

### 5.2. Nginx

1. Add the following to your Nginx configuration. If you are running Nginx
   in Docker, replace `localhost` with `matrix-rtc-jwt` in the first
   instance, and `matrix-rtc-livekit` in the second.

```
server {
    listen 443 ssl;
    listen [::]:443 ssl;
    http2 on;
    server_name matrix-rtc.yourdomain.com;

    # Logging
    access_log /var/log/nginx/matrix-rtc.yourdomain.com.log;
    error_log /var/log/nginx/matrix-rtc.yourdomain.com.error;

    # TLS example for certificate obtained from Let's Encrypt.
    ssl_certificate /etc/letsencrypt/live/matrix-rtc.yourdomain.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/matrix-rtc.yourdomain.com/privkey.pem;

    # lk-jwt-service
    location ~ ^/(sfu/get|healthz|get_token) {
        proxy_pass http://localhost:8081;

        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Server $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
    # livekit
    location / {
       proxy_pass http://localhost:7880;
       proxy_http_version 1.1;

       proxy_set_header Connection "upgrade";
       proxy_set_header Upgrade $http_upgrade;

       proxy_set_header Host $host;
       proxy_set_header X-Forwarded-Server $host;
       proxy_set_header X-Real-IP $remote_addr;
       proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
       proxy_set_header X-Forwarded-Proto $scheme;

        # Optional timeouts per LiveKit
        proxy_read_timeout 300s;
        proxy_send_timeout 300s;
    }
}
```

2. Restart Nginx.

### 5.3. Traefik

1. Add `matrix-rtc-jwt` and `matrix-rtc-livekit` to your Traefik network:

```yaml
services:
  matrix-rtc-jwt:
    # ...
    networks:
        - proxy # your traefik network name

  matrix-rtc-livekit:
    # ...
    networks:
        - proxy # your traefik network name

networks:
    proxy: # your traefik network name
        external: true
```

2. Configure routing with either of the methods below.

**2.1 Labels**

```yaml
services:
  matrix-rtc-jwt:
    # ...
    labels:
        - "traefik.enable=true"
        - "traefik.http.routers.matrixrtcjwt.entrypoints=websecure"
        - "traefik.http.routers.matrixrtcjwt.rule=Host(`matrix-rtc.yourdomain.com`) && (PathPrefix(`/sfu/get`) || PathPrefix(`/healthz`) || PathPrefix(`/get_token`))"
        - "traefik.http.routers.matrixrtcjwt.tls=true"
        - "traefik.http.routers.matrixrtcjwt.service=matrixrtcjwt"
        - "traefik.http.services.matrixrtcjwt.loadbalancer.server.port=8081"
        - "traefik.http.routers.matrixrtcjwt.tls.certresolver=yourcertresolver" # change to your cert resolver's name
        - "traefik.docker.network=proxy" # your traefik network name

  matrix-rtc-livekit:
    # ...
    labels:
        - "traefik.enable=true"
        - "traefik.http.routers.livekit.entrypoints=websecure"
        - "traefik.http.routers.livekit.rule=Host(`matrix-rtc.yourdomain.com`)"
        - "traefik.http.routers.livekit.tls=true"
        - "traefik.http.routers.livekit.service=livekit"
        - "traefik.http.services.livekit.loadbalancer.server.port=7880"
        - "traefik.http.routers.livekit.tls.certresolver=yourcertresolver" # change to your cert resolver's name
        - "traefik.docker.network=proxy" # your traefik network name
```

**2.2 Config file**

```yaml
http:
    routers:
        matrixrtcjwt:
            entryPoints:
                - "websecure"
            rule: "Host(`matrix-rtc.yourdomain.com`) && (PathPrefix(`/sfu/get`) || PathPrefix(`/healthz`) || PathPrefix(`/get_token`))"
            tls:
                certResolver: "yourcertresolver" # change to your cert resolver's name
            service: matrixrtcjwt
        livekit:
            entryPoints:
                - "websecure"
            rule: "Host(`matrix-rtc.yourdomain.com`)"
            tls:
                certResolver: "yourcertresolver" # change to your cert resolver's name
            service: livekit
    services:
        matrixrtcjwt:
            loadBalancer:
                servers:
                    - url: "http://matrix-rtc-jwt:8081"
                passHostHeader: true
        livekit:
            loadBalancer:
                servers:
                    - url: "http://matrix-rtc-livekit:7880"
                passHostHeader: true
```

## 6. Start Docker Containers

Note: If you are using Docker Compose, follow 6.1. If you are using plain
Docker, follow 6.2.

### 6.1 Using Docker Compose

1. Ensure you are in your matrix-rtc directory, e.g. `cd /opt/matrix-rtc`.
2. Start containers: `docker compose up -d`.

### 6.2 Using Docker Run

1. Start `matrix-rtc-jwt`. `MRTCKEY` and `MRTCSECRET` should be replaced
   with the values generated in Step 2. `matrix-rtc.yourdomain.com` should
   be replaced with your MatrixRTC subdomain. `yourdomain.com` should be
   replaced with what you have set as `server_name` in `tuwunel.toml`.

```
docker run -d \
  --restart unless-stopped \
  --name matrix-rtc-jwt \
  -p 8081:8081 \
  -e LIVEKIT_JWT_BIND=":8081" \
  -e LIVEKIT_URL="wss://matrix-rtc.yourdomain.com" \
  -e LIVEKIT_KEY="MRTCKEY" \
  -e LIVEKIT_SECRET="MRTCSECRET" \
  -e LIVEKIT_FULL_ACCESS_HOMESERVERS="yourdomain.com" \
  ghcr.io/element-hq/lk-jwt-service:latest
```

2. Start `matrix-rtc-livekit`:

```
docker run -d \
  --restart unless-stopped \
  --name matrix-rtc-livekit \
  --network host \
  -v /opt/matrix-rtc/livekit.yaml:/etc/livekit.yaml:ro \
  livekit/livekit-server:latest \
  --config /etc/livekit.yaml
```

Element Call should now be working.

## Additional Configuration

### Delayed events

When someone joins a call, Element Call schedules a
[delayed event](https://github.com/matrix-org/matrix-spec-proposals/pull/4140)
on the server to remove them from the call. The client postpones the event
while it stays connected. If the client crashes or loses its connection,
the event takes effect and the caller drops off the participant list.
The client can also ask lk-jwt-service, or Tuwunel in
[native mode](#native-mode), to postpone and send the event on its behalf.

Delayed events work with Tuwunel's default settings.

The limits are in the `[global.rooms.delayed_events]` section of your
`tuwunel.toml` configuration file.

| Setting | Limit | Default |
| --- | --- | --- |
| `max_delay_s` | How far ahead an event may be scheduled, in seconds | `86400` (one day) |
| `max_scheduled` | How many events one user may have pending | `100` |

Setting either to `0` disables delayed events and stops advertising them to
clients, so callers who drop out stay listed in the call.

If anyone uses Element Call `0.28.1` or `0.28.2` in native mode, keep
`max_delay_s` at `3600` or more. This also applies to Element X releases
that include those versions. These clients schedule the leave an hour
ahead. With a lower limit, Tuwunel refuses the leave request and the
caller joins without a scheduled leave.

Element Call `0.29` and later shorten the delay to fit a lower
`max_delay_s`. Tuwunel can take over a scheduled leave only if its
delay is at least 60 seconds.

### Sticky events

Tuwunel supports sticky events with no setup.

In its Matrix 2.0 mode, Element Call keeps call membership in
[sticky events](https://github.com/matrix-org/matrix-spec-proposals/pull/4354)
rather than in room state.

For up to an hour after each event is sent, Tuwunel makes it available to
clients catching up after a gap and to members who join the room later.
It also sends unexpired sticky events from local users to servers as they
join the room.

Clients renew their membership while a call runs, and the delayed leave
described above ends it when a client disappears.

### Native mode

Use native mode if you want Tuwunel to issue Livekit tokens. Check which
clients your callers use before you remove lk-jwt-service. Only clients
that can ask their Matrix homeserver for a token can use native mode.

| Client | In native mode |
| --- | --- |
| Element Call `0.29` and later (from `0.29.0-rc.1`) | Uses the `m.livekit` transport Tuwunel advertises. |
| Element Call `0.28.1` and `0.28.2`, and Element X `26.11.0` and later in its built-in Element Call | Needs the `livekit` entry from step 2 below. Element X `26.11` releases embed Element Call `0.28.2`. |
| Element Call `0.28.0` and earlier, Element X before `26.11.0`, and the experimental native calls of Element X for iOS | Cannot use native mode. Element Call and older Element X releases need lk-jwt-service. |

Tuwunel creates each call's Livekit room and gives a token only to a user
joined to the call's Matrix room. It answers token requests from other
Matrix servers for their users, and asks other servers for tokens for yours.

Users from other servers who get their token from Tuwunel can join calls
on your Livekit server and receive audio and video, but they cannot send
any unless `remote_publish_servers` lists their server. Your own users can
always send. A caller whose own server runs no Livekit server can be seen
and heard only through a server that lists theirs. Servers
are regular expressions matched against server names. `'.*'` lists every
server, which lets any user in a room your server is in send media
through your Livekit server at your expense.

Put `remote_publish_servers` in the same `[global.livekit]` section as
the settings in step 2 below. Tuwunel refuses to start if the section
sets it without `url`, `api_key` and `api_secret`. A configuration reload
applies a change to tokens requested afterward. Tokens already issued
keep what they allowed.

```toml
[global.livekit]
remote_publish_servers = ['^example\.com$', '^friends\.example\.org$']
```

Tuwunel records which call participant each token admits. When someone
leaves a Matrix room or is banned from it, Tuwunel uses those records
to remove them from calls they joined in that room with its tokens.
When Livekit tells Tuwunel that a participant has joined a call (step 3),
Tuwunel uses its records to check whether that caller still belongs to
the Matrix room. Tuwunel discards the records after about seven days, or
sooner if a flood of token requests fills the space for them. If the
record for either check is gone, the participant can stay in the call.
Tuwunel asks Livekit to remove a participant only once. If Livekit cannot
be reached at that moment, Tuwunel logs the failure and the participant
can stay in the call.

If you also need lk-jwt-service for older clients, read
[Running both token services](#running-both-token-services) before you start.

Default builds include the `livekit` feature. If your build omits it,
Tuwunel refuses to start with any `[global.livekit]` setting set. Leave
that section unset to use lk-jwt-service alone.

To run native mode alone, follow sections 1 through 6 with these changes.

1. Skip the `matrix-rtc-jwt` container in step 2.1 (Docker Compose) or
   step 6.2 (plain Docker). In section 5, forward every request for
   `matrix-rtc.yourdomain.com` to Livekit.
2. Skip section 3. In `tuwunel.toml`, add the settings below. Use your
   Livekit subdomain in both URLs. Replace `MRTCKEY` and `MRTCSECRET`
   with the key and secret from `livekit.yaml`. Leave any user name or
   password out of the `[global.livekit]` `url`. Tuwunel refuses to
   start if that address contains either.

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
   to connect to Livekit. Tuwunel also needs to reach the same address
   over HTTPS, here `https://matrix-rtc.yourdomain.com`.

   Tuwunel advertises the address as an `m.livekit` transport (calling
   service) on its `rtc/transports` endpoint and in the `.well-known` file
   it serves. The extra `livekit` entry is for clients that recognize only
   that type. Its `url` must exactly match the one in `[global.livekit]`.
   If you serve `.well-known` yourself, omit the `org.matrix.msc4143.rtc_foci`
   key from step 3.2. Current clients read Tuwunel's endpoint.

   Check your existing `rtc_transports` entries. Remove any `m.livekit` or
   `livekit` entry that points to another `url` and has no
   `livekit_service_url`. Clients that choose it get a `400` error when
   they ask Tuwunel for a token, and the call fails. Tuwunel warns about
   these entries at startup and on reload. You can also remove an
   `m.livekit` entry that repeats Tuwunel's own address.

3. Configure the webhook so Livekit tells Tuwunel when a caller joins or
   leaves. Add the following to `livekit.yaml` in your MatrixRTC directory.
   Replace `MRTCKEY` with the same key as in step 2. Use a URL where
   Livekit can reach Tuwunel.

   ```yaml
   webhook:
     api_key: MRTCKEY
     urls:
       - https://matrix.yourdomain.com/_tuwunel/livekit/webhook
   ```

   If Livekit uses host networking and both services run on the same host,
   you can use `http://127.0.0.1:8008/_tuwunel/livekit/webhook`. If the
   URL goes through a reverse proxy, it must forward `/_tuwunel/` to
   Tuwunel.

   > [!WARNING]
   > Without the webhook, someone who leaves a Matrix room or is banned
   > can use an earlier token to rejoin its call for up to an hour.
   > Tuwunel also waits until its next check with Livekit before sending
   > a leave on a caller's behalf.

4. Restart Livekit and Tuwunel. Tuwunel refuses a configuration reload
   that changes `url`, `api_key` or `api_secret`. Run the
   [transport check](#clients-report-that-the-server-has-no-matrixrtc-transport)
   and look for an `m.livekit` entry with your `url` in `transports`.

If an [application service](#application-service-mode) claims `rtc/livekit`,
turning on native mode directs its token and delegated leave requests to
Tuwunel. The startup warning names the affected registration.

Tuwunel follows only the Livekit server its `url` names. If you move
native mode to another Livekit server, let the calls on the old one end
before you shut it down. Tuwunel no longer removes departed users from
those calls, and a caller's delegated leave there is sent only when its
own delay runs out.

#### Running both token services

Older clients need lk-jwt-service to join. If you run it alongside
native mode on the same Livekit server, use lk-jwt-service `v0.10.0`
or later. Earlier versions use a different name for the same call and
put callers in separate Livekit rooms. Even with a compatible version,
older clients receive no audio or video from callers in native mode,
whose clients announce a transport the older clients do not read.

Follow sections 1 through 6 in full, including the lk-jwt-service
container and its proxy routes. Keep the `livekit_url` setting and
discovery configuration from section 3. Add the TOML settings shown in
native mode step 2, then follow steps 3 and 4 to configure the webhook,
restart both servers, and check the result.

Tuwunel lists custom `rtc_transports` entries first,
then its own `m.livekit` transport, then `livekit_url`. Newer clients
can still use native mode.

`remote_publish_servers` applies only to tokens Tuwunel issues.
lk-jwt-service decides for its own tokens, by its
`LIVEKIT_REMOTE_CAN_PUBLISH_HOMESERVERS` setting.

### Application service mode

Use [application services](../appservices.md) if you want lk-jwt-service
to check room membership before issuing call tokens.

The setup above runs lk-jwt-service in its standalone mode, which
lk-jwt-service has deprecated. Standalone mode never checks room membership.
Any user of a full-access homeserver gets a token for any room. In
application service mode, with Tuwunel as its only full-access homeserver,
lk-jwt-service asks Tuwunel whether each caller is joined to the call's room
before it issues a token, using
[MSC4502](https://github.com/matrix-org/matrix-spec-proposals/pull/4502).
This works for callers from other servers too, as long as Tuwunel is in the
room.

The registration below also lets clients and other Matrix servers reach
lk-jwt-service through Tuwunel, using
[MSC4512](https://github.com/matrix-org/matrix-spec-proposals/pull/4512).
Tuwunel authenticates requests to
`/_matrix/client/v1/rtc/livekit/...` and
`/_matrix/federation/v1/rtc/livekit/...` and forwards them to
lk-jwt-service.

Communication between Matrix servers is called federation. Other
homeservers can reach your lk-jwt-service over federation without a
public lk-jwt-service URL. In turn,
lk-jwt-service can have Tuwunel sign and send federation requests under
that prefix, to get your users a token from another server's
lk-jwt-service.

> [!WARNING]
> Keep the tokens secret. The `.*` users namespace in this registration
> lets whoever holds `ASTOKEN` act as any local user. The scope lets them
> ask about any user or server in any room Tuwunel is in. The proxy prefix
> lets them send federation requests as your server under
> `/_matrix/federation/<version>/rtc/livekit`.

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

Only one registration may claim `rtc/livekit`. Tuwunel logs an invalid or
already claimed prefix at startup and loads the registration without it.

> [!WARNING]
> An invalid registration file, for example one reusing another
> registration's `as_token`, stops appservice loading at startup. Tuwunel
> logs the error. That registration and any loaded after it stay unavailable
> until you fix the file and restart Tuwunel.

3. Point `appservice_dir` at that directory in the `[global]` section of
   `tuwunel.toml` and restart Tuwunel:

```toml
appservice_dir = "/etc/tuwunel/appservices"
```

Tuwunel loads every `.yaml` and `.yml` file in the directory at each
start, so keep other files out of it. Because it reads the file again at
every start, a registration key a later release learns takes effect without
registering again; a registration made with `!admin appservices register`
instead is stored as the running release understood it, and must be
registered again to pick up such a key. An unknown scope grants no
permission and is logged as a warning at startup. After restarting, send
`!admin appservices list` in the admin room. Check that the list includes
`lk-jwt-service`. If it does not, check Tuwunel's startup logs for a
registration error.

4. Give lk-jwt-service the same file and name your homeserver. Open
   `compose.yaml` in your MatrixRTC directory. In the `matrix-rtc-jwt`
   service, add these settings to `environment`:

```yaml
      - LIVEKIT_AS_REGISTRATION_FILE=/etc/lk-jwt-service/registration.yaml
      - LIVEKIT_HS_SERVER_NAME=yourdomain.com # Your server_name from tuwunel.toml
```

   Mount the same registration file in `matrix-rtc-jwt`:

```yaml
    volumes:
      - /etc/tuwunel/appservices/lk-jwt-service.yaml:/etc/lk-jwt-service/registration.yaml:ro
```

   With plain Docker, add the same settings as
   `-e LIVEKIT_AS_REGISTRATION_FILE="/etc/lk-jwt-service/registration.yaml"`,
   `-e LIVEKIT_HS_SERVER_NAME="yourdomain.com"` and
   `-v /etc/tuwunel/appservices/lk-jwt-service.yaml:/etc/lk-jwt-service/registration.yaml:ro`.

> [!WARNING]
> Keep `LIVEKIT_FULL_ACCESS_HOMESERVERS` set to `yourdomain.com` alone.
> lk-jwt-service's own endpoints (`/sfu/get`, `/get_token` and
> `/delegate_delayed_leave`) check room membership only while that list
> names exactly the server in `LIVEKIT_HS_SERVER_NAME`. lk-jwt-service logs
> a warning at startup when the list does not match.
>
> For [call tokens requested through Tuwunel](#call-tokens-through-tuwunel),
> room membership is checked regardless of this list.

5. lk-jwt-service finds Tuwunel through
   `https://yourdomain.com/.well-known/matrix/client`, set up in section 3
   above. If the container cannot reach that address, give it Tuwunel's
   client API address directly, e.g.
   `LIVEKIT_CS_API_URL_OVERRIDES=yourdomain.com=http://tuwunel:8008`.
6. Recreate the lk-jwt-service container. With Docker Compose, run
   `docker compose up -d` from your MatrixRTC directory.

#### Call tokens through Tuwunel

To have Element Call request its call token through Tuwunel, add both
entries below to the `[global.well_known]` section of `tuwunel.toml`.
Replace `matrix-rtc.yourdomain.com` with your MatrixRTC domain. Use only `url`
for the address in each entry. Adding `livekit_service_url` to the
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

Keep `livekit_url` from section 3 for older clients. Tuwunel lists the
`livekit` transport it generates from that setting after the two entries
above. The client's Element Call version determines which entry it uses.

| Element Call version | Transport it uses |
|---|---|
| `0.29` and later | The first `m.livekit` entry. |
| `0.28.1` and `0.28.2` | The first `livekit` entry. If the list has none, the client falls back to the `livekit_service_url` in its own `config.json` when one is set, and otherwise reports that the homeserver advertises no MatrixRTC transport. |
| `0.28.0` and earlier | A `livekit` entry with a `livekit_service_url`. The entry from `livekit_url` sends these clients directly to lk-jwt-service. |

For call checks and container logs, see [Troubleshooting](#troubleshooting).

### External TURN Integration

If you follow this guide and also set up Coturn as per the
[TURN](turn.md) documentation, there will be a port clash between the two
services. To avoid this, the following must be added to your `coturn.conf`:

```
min-port=50201
max-port=65535
```

If you have Coturn configured, you can use it as a TURN server for Livekit
to improve call reliability. As Coturn allows multiple instances of
`static-auth-secret`, it is suggested that the secret used for Livekit is
different to that used for Tuwunel.

1. Create a secret for Coturn; a random 64-character alphanumeric string is
   suggested.
2. Add the following line to the end of your `coturn.conf`, where
   `AUTH_SECRET` is the secret created in Step 1:

```
static-auth-secret=AUTH_SECRET
```

3. Add the following to the end of the `rtc` block in your `livekit.yaml`.
   `AUTH_SECRET` is the same as above. `turn.yourdomain.com` should be
   replaced with your actual TURN domain.

```
  turn_servers:
    - host: turn.yourdomain.com
      port: 5349
      protocol: tls
      secret: "AUTH_SECRET"
```

### Using the Livekit Built-In TURN Server

Livekit includes a built-in TURN server which can be used in place of an
external option. This TURN server will only work with Livekit and is not
compatible with traditional Matrix calling. For that, see the
[TURN documentation](turn.md).

The TURN server allocates relay addresses at the node IP, so the
`use_external_ip` and `node_ip` guidance in step 2.2 applies here as
well; if Livekit runs in Docker and TURN fails, revisit that step.

#### Basic Setup

The simplest way to enable this is to add the following to your `livekit.yaml`:

```
turn:
  enabled: true
  udp_port: 3478
  relay_range_start: 50300
  relay_range_end: 65535
  domain: matrix-rtc.yourdomain.com
```

It is strongly recommended that you use `network_mode: "host"`; however if
port mappings are necessary, add the following ports to `matrix-rtc-livekit`
in your `compose.yaml`:

```
ports:
      - 3478:3478/udp
      - 50300-65535:50300-65535/udp
```

You will need to allow ports `3478` and `50300:65535/udp` through your
firewall. If you use UFW: `ufw allow 3478` and `ufw allow 50300:65535/udp`.

#### Setup With TLS

To enable TLS for the TURN server, the process is slightly more complicated.
Some WebRTC software will not accept certificates provided by Let's Encrypt;
it is therefore suggested that you use [ZeroSSL](https://zerossl.com/) as an
alternative.

1. Create a DNS record for e.g. `matrix-turn.yourdomain.com` pointing to
   your server.
2. Get a certificate for this subdomain.
3. Add the certificates as volumes for `matrix-rtc-livekit` in your
   `compose.yaml`. For example:

```
volumes:
      - ./certs/privkey.pem:/certs/privkey.pem:ro
      - ./certs/fullchain.pem:/certs/fullchain.pem:ro
```

4. Add the following to the bottom of your `livekit.yaml`. The values for
   `cert_file` and `key_file` should match where these files are mounted in
   the container.

```
turn:
  enabled: true
  udp_port: 3478
  tls_port: 5349
  relay_range_start: 50300
  relay_range_end: 65535
  external_tls: false
  domain: matrix-turn.yourdomain.com
  cert_file: /certs/fullchain.pem
  key_file: /certs/privkey.pem
```

5. It is strongly recommended that you use `network_mode: "host"`; however
   if port mappings are necessary, add the following ports to
   `matrix-rtc-livekit` in your `compose.yaml`:

```
ports:
      - 3478:3478/udp
      - 5349:5349/tcp
      - 50300-65535:50300-65535/udp
```

6. You will need to allow ports `3478`, `5349`, and `50300:65535/udp`
   through your firewall. If you use UFW: `ufw allow 3478`,
   `ufw allow 5349`, and `ufw allow 50300:65535/udp`.
7. Restart the containers.

## Troubleshooting

The easiest way to test your configuration is using the `testmatrix` utility
[provided by spaetz](https://codeberg.org/spaetz/testmatrix). This can be
installed using `pip install testmatrix` if you have Python and pip installed.

To use this utility to test your call setup, you will need an access token
for your account. This can be most easily found at the bottom of the
"Help & About" section of the Element Web settings, or in the "Developer
Tools" section of the Cinny settings.

Once you have `testmatrix` installed, run the following (`YOUR_TOKEN` must
be replaced with the access token from your client described above):

```
testmatrix -u @your-user:yourdomain.com -t YOUR_TOKEN yourdomain.com
```

The output of this command will give you information on whether calls are
properly set up.

If all tests are successful, you will get credentials that can be used with
the [Livekit Connection Tester](https://livekit.com/webrtc/connection-test).
This can be used to test the ability of your Livekit service to route calls.

If any of these tests fail, further information can be found in the container
logs. Run `docker compose logs --follow` in the directory where your
`compose.yaml` is located.

### Calls connect for some clients but not others

A common failure mode is that calls work for clients outside your local
network but fail for clients on the same LAN as the Livekit server, and
the failure is browser-dependent (Firefox often breaks while Chromium
succeeds, or vice versa).

This is usually a NAT routing issue rather than a Livekit configuration
issue. Livekit advertises the server's public IP as an ICE candidate via
STUN. Clients on the same LAN that try to reach that public IP must
traverse the router back into the LAN, a feature called "NAT loopback"
or "hairpin NAT". Some routers do not support it, and in that case
local clients cannot establish a media path to any candidate that names
the public IP. Browsers differ in how aggressively they retry
alternative candidates and in how they handle host candidates under
mDNS obfuscation, so the same network can break one browser while
another works.

The reliable fix is to make local clients resolve the MatrixRTC
subdomain to the LAN address, so they bypass the router for that
traffic. Most routers expose this as a "local DNS override", "DNS
rewrite", or "host override" setting. Alternatively, run a small local
DNS resolver (dnsmasq, AdGuard Home, Pi-hole) on the network and point
LAN clients at it. External clients continue to resolve the subdomain
to the public IP via public DNS.

### Calls stop working after some hours

If calls work after Livekit starts but begin failing some hours later,
and restarting Livekit (or rebooting the server) brings them back until
the next time, your public IP address is probably changing. Many home
internet connections receive a new address from time to time, some on a
fixed schedule.

With `use_external_ip: true`, Livekit discovers the public address once,
when it starts, and advertises it to clients for as long as it runs.
After the address changes, clients are still sent the old one and cannot
reach Livekit. Keeping your DNS records current, for example with a
dynamic DNS client, does not change what Livekit advertises.

To confirm, compare the address in Livekit's startup log with your
current public address while calls are failing:

```bash
docker logs matrix-rtc-livekit 2>&1 | grep "using external IPs"
curl -4 https://ifconfig.me
```

If they differ, Livekit needs a restart whenever the address changes.
The script below checks the public address and restarts the container
when it has changed. Save it as `/usr/local/bin/livekit-ip-watch.sh`,
set `CONTAINER` to your Livekit container's name if it differs
(`docker ps` lists them), and make it executable with
`sudo chmod +x /usr/local/bin/livekit-ip-watch.sh`.

```sh
#!/bin/sh
# Restart Livekit whenever the public IP address changes.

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

Run it once by hand with `sudo /usr/local/bin/livekit-ip-watch.sh`. The
first run restarts Livekit, since no address has been saved yet, and
records the current one in `/var/lib/livekit-ip`. Then run it every five
minutes by adding this line to root's crontab (`sudo crontab -e`):

```
*/5 * * * * /usr/local/bin/livekit-ip-watch.sh
```

Each restart is logged, and `journalctl -t livekit-ip-watch` lists them.
A call in progress when the address changes still drops; new calls work
again once the script has restarted Livekit.

### Clients report that the server has no MatrixRTC transport

Element X and Element Call read the server's transports from the
`rtc/transports` endpoint (step 3). Tuwunel builds the list from
`[[global.well_known.rtc_transports]]`, `[global.livekit]` and
`livekit_url` in `tuwunel.toml`, in that order.

With none of them set, the endpoint answers with an empty list and those
clients report that no transport is available, even when
`.well-known/matrix/client` carries a correct
`org.matrix.msc4143.rtc_foci` key. This is the usual cause when
something other than Tuwunel serves your `.well-known`.

Check the endpoint directly with a valid access token from an account
on your server. Guest accounts work too. Replace `$TOKEN` below with
your access token. A request without a token returns `M_MISSING_TOKEN`.

```bash
curl -s -H "Authorization: Bearer $TOKEN" https://matrix.yourdomain.com/_matrix/client/v1/rtc/transports
```

If `transports` is empty, set `livekit_url` as in step 3.1 for
lk-jwt-service, or configure `[global.livekit]` for
[native mode](#native-mode). Restart Tuwunel and run the command again.
For lk-jwt-service, look for your `livekit_service_url` in `transports`.
For native mode, look for `m.livekit` with your Livekit `url`.

### Element X fails every call with `OPEN_ID_ERROR`

Element X, and other clients built on a current matrix-rust-sdk, fail
every call with `OPEN_ID_ERROR`, while clients that still read
`.well-known` first may keep working. The reverse proxy logs requests
for `/sfu/get` on the wrong host, typically `"OPTIONS /sfu/get" 405` on
its default or homeserver site. The same error also covers token
failures, so this is one cause to check, not the only one.

The usual cause is a `livekit_url` in `tuwunel.toml` that names the
wrong address (often the homeserver itself) while a separately served
`.well-known/matrix/client` is correct. Current clients ask the
`rtc/transports` endpoint first and read `.well-known` only when the
server does not implement it, so Tuwunel's answer wins. When Tuwunel
serves `.well-known` itself, both come from the same settings and
cannot disagree, so this applies to step 3.2 setups. Compare the two.
Replace `$TOKEN` with a valid access token from an account on your
server, as in the check above.

```bash
curl -s -H "Authorization: Bearer $TOKEN" https://matrix.yourdomain.com/_matrix/client/v1/rtc/transports
curl -s https://yourdomain.com/.well-known/matrix/client
```

Each `livekit_service_url` must be the same URL in both, the
`matrix-rtc` address from step 3, never the homeserver itself. Entries
under `[[global.well_known.rtc_transports]]` are advertised alongside
`livekit_url`, so remove stale ones. Correct `livekit_url` and restart
Tuwunel.

Element X keeps the previous answer in memory for up to a day and can
go on calling the old address after the fix. Closing the app fully
clears it (on Android, App info, then Force stop; swiping it away may
leave it running). If it still uses the old address, wait: the cached
answer expires within a day, and the first call after that may still
use it once while the client refreshes.

### Docker bridge addresses advertised as candidates

With host networking, Livekit gathers candidate addresses from every
interface on the host, including Docker bridge gateways (`docker0` and
per-network `br-*` addresses, typically `172.17.x.x` and up). If calls
fail to connect and the Livekit container log shows bridge addresses in
its `using external IPs` line, clients are being offered unreachable
candidates. See step 2.2 for the `node_ip` and `external_ip_only`
settings that suppress them.
