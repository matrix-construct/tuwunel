# Installation

This guide sets up a [LiveKit](https://github.com/livekit/livekit) server
and [lk-jwt-service](https://github.com/element-hq/lk-jwt-service), the
token service, on the same host as Tuwunel. It runs lk-jwt-service in its
standalone mode.

- To have lk-jwt-service check room membership, follow this guide and then
  [Application Service Mode](appservice.md).
- To have Tuwunel issue the tokens instead, read [Native Mode](native.md)
  before you start, since it changes some of the steps below.

> [!IMPORTANT]
> This guide pins lk-jwt-service to `0.10.1`. Version `0.11.0` removed
> standalone mode and does not start without the settings in
> [Application Service Mode](appservice.md). If you followed an earlier
> version of this guide, your setup uses the `latest` tag: change it to
> `0.10.1`, or set up application service mode before you update the image.

## Before you start

You will need:

- A server that already runs Tuwunel, with a `tuwunel.toml`.
- Docker or Docker Compose to run LiveKit. LiveKit also offers an
  installation script, but we do not support or recommend that method.
- A reverse proxy to forward requests to your calling services.
  [Reverse Proxy](reverse-proxy.md) has examples for Caddy, Nginx, and
  Traefik. If you use another proxy, adapt the routing rules for it.

Throughout this guide, replace `yourdomain.com` with the `server_name` in
your `tuwunel.toml`. The examples use `matrix-rtc.yourdomain.com` for
LiveKit. If you choose another subdomain, substitute it wherever that
address appears.

## 1. Set Up DNS

Create a DNS record for `matrix-rtc.yourdomain.com` pointing to your
server. This is the address clients will use to reach your calling
services.

## 2. Initial Setup

1. Create a directory for your MatrixRTC setup,
   e.g. `mkdir /opt/matrix-rtc`.
2. Change into that directory, e.g. `cd /opt/matrix-rtc`.
3. Make up a key and a secret, called `MRTCKEY` and `MRTCSECRET` from here
   on. They work like a username and password that let lk-jwt-service
   talk to LiveKit. The suggested length is 20 characters for `MRTCKEY`
   and 64 characters for `MRTCSECRET`. If you have `pwgen` installed,
   generate them with `pwgen -s -1 20` for `MRTCKEY` and
   `pwgen -s -1 64` for `MRTCSECRET`. Make a note of both values for
   use in later steps.

### 2.1 Create Docker Compose Containers

> [!NOTE]
> If you are using plain Docker rather than Docker Compose, skip to
> step 2.2.

1. Create and open a `compose.yaml` file in your MatrixRTC directory,
   e.g. `nano compose.yaml`.
2. Add the following. Replace `MRTCKEY` and `MRTCSECRET` with the values
   you generated above.

   ```yaml
   services:
     matrix-rtc-jwt:
       image: ghcr.io/element-hq/lk-jwt-service:0.10.1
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

### 2.2 Create LiveKit Configuration

1. Create and open a `livekit.yaml` file in your MatrixRTC directory,
   e.g. `nano livekit.yaml`.
2. Add the following. Replace `MRTCKEY` and `MRTCSECRET` with the values
   you generated above.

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
> The `enable_loopback_candidate` option above causes LiveKit to include
> `127.0.0.1` and `::1` as ICE host candidates (addresses a client can try
> when connecting). It is intended for deployments where the public IP is
> mapped to the loopback interface on the host. Set it to `true` if you
> have that specific topology. If calls fail only for clients on the same
> LAN as the server, see
> [Calls connect for some clients but not others](troubleshooting.md#calls-connect-for-some-clients-but-not-others).

#### Tell LiveKit your public address

LiveKit has to tell clients which address to connect to. Pick the one of
the three options below that matches your server.

**Option A: the public IP is not on the server itself (`use_external_ip`)**

The `use_external_ip` option above makes LiveKit discover the server's
public IP via STUN and advertise it to clients. This suits a host whose
public IP is not bound to a local network interface. Examples are a cloud
VM behind 1:1 NAT (AWS, GCP) and a server behind a router. If this is
your case, leave the file as it is.

**Option B: the public IP is on a network interface (`node_ip`)**

If the public IP is bound directly to a network interface, as on most
VPS providers (Hetzner, OVH, netcup, and similar), set the address
explicitly. Replace `use_external_ip: true` with the
following, where `EXTERNAL_IP` is the server's public IP:

```yaml
rtc:
  # ...
  use_external_ip: false
  node_ip: "EXTERNAL_IP"
```

Why this matters: LiveKit, running with host networking, gathers
candidate addresses from every interface on the host. That includes the
Docker bridge gateways (`docker0` and per-network `br-*` addresses,
typically `172.17.x.x` and up). These cannot be reached from outside,
but with `use_external_ip: true` they are still advertised to clients
as ICE host candidates, which can delay or prevent calls from
connecting.

Setting `node_ip` advertises only the given address. It takes effect
only while `use_external_ip` is `false`. The
[built-in TURN server](turn.md#using-the-livekit-built-in-turn-server)
also allocates its relay addresses at the node IP.

**Option C: behind NAT with a changing public address (`external_ip_only`)**

If your server is behind NAT with a dynamic public address, keep
`use_external_ip: true` and add `external_ip_only: true` to the `rtc`
block to suppress the bridge addresses instead. LiveKit looks up the
public address only when it starts, so it also needs a restart whenever
that address changes; see
[Calls stop working after some hours](troubleshooting.md#calls-stop-working-after-some-hours).

## 3. Configure .well-known

Clients need to learn where your calling services are. Set
`livekit_url` in your `tuwunel.toml` even when another server publishes
your `.well-known` file. Tuwunel builds its list of calling services,
called transports, from its own configuration. It never reads that list
from a `.well-known` file another server hosts.

Clients discover MatrixRTC through two places that Tuwunel serves:

- The `org.matrix.msc4143.rtc_foci` key in `.well-known/matrix/client`.
- The client API endpoint `GET /_matrix/client/v1/rtc/transports`, also
  served at `GET /_matrix/client/unstable/org.matrix.msc4143/rtc/transports`.

`/versions` advertises the stable path as `org.matrix.msc4143.stable`;
clients that do not look for that flag use the unstable path. Both
paths return the same list, under `transports` on the stable path and
`rtc_transports` on the unstable path.

A client such as Element X that gets an empty transport list from the
endpoint does not go on to read `.well-known`. This is why the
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

   Write the whole address, starting with `https://`. Tuwunel refuses to
   start if `livekit_url` is anything else, such as a bare
   `matrix-rtc.yourdomain.com` or an empty value. If you do not run
   lk-jwt-service, leave the line commented out.

3. Check that the `[global.well_known]` heading above this line is
   uncommented and that `client` is set in that table to your homeserver
   URL. Without `client`, Tuwunel answers requests for
   `.well-known/matrix/client` with a `404` error, and clients that read
   that file find no calling service there.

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
> focus. Without it, that endpoint answers with an empty list. Clients
> then report that the server has no MatrixRTC transport, even though your
> `.well-known` is correct. If `livekit_url` names a different URL,
> current clients use that one instead of your `.well-known` (see
> [Element X fails every call with `OPEN_ID_ERROR`](troubleshooting.md#element-x-fails-every-call-with-open_id_error)).

## 4. Configure Firewall

Allow these ports through your firewall:

- `7881/tcp`
- `50100:50200/udp`

If you use UFW: `ufw allow 7881/tcp` and `ufw allow 50100:50200/udp`.

If you are behind NAT, also forward `7880/tcp`, `7881/tcp`, and
`50100:50200/udp` to LiveKit.

## 5. Configure Reverse Proxy

Route `matrix-rtc.yourdomain.com` to lk-jwt-service and LiveKit. Follow the
example for your proxy in [Reverse Proxy](reverse-proxy.md), then come back
here to start the containers.

## 6. Start Docker Containers

> [!NOTE]
> If you are using Docker Compose, follow 6.1. If you are using plain
> Docker, follow 6.2.

### 6.1 Using Docker Compose

1. Change into your MatrixRTC directory, e.g. `cd /opt/matrix-rtc`.
2. Start containers: `docker compose up -d`.

### 6.2 Using Docker Run

1. Start `matrix-rtc-jwt`. Replace `MRTCKEY` and `MRTCSECRET` with the
   values generated in Step 2. Replace `matrix-rtc.yourdomain.com` with
   your MatrixRTC subdomain. Replace `yourdomain.com` with what you have
   set as `server_name` in `tuwunel.toml`.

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
     ghcr.io/element-hq/lk-jwt-service:0.10.1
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

## 7. Check that it works

Run the checks in
[Testing your setup](troubleshooting.md#testing-your-setup), then place a
call between two accounts. If something fails, the rest of
[Troubleshooting](troubleshooting.md) lists symptoms and fixes. To help
callers on networks that block direct connections, set up
[TURN Relays](turn.md).
