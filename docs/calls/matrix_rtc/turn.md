# TURN Relays

Some callers sit behind firewalls or networks that block the direct UDP
traffic LiveKit prefers. A TURN server relays their audio and video so they
can still join a call. Every device in a call sends its media to LiveKit, not
to the other devices. A device that cannot reach LiveKit directly talks to the
TURN server instead, and the TURN server passes its media to and from LiveKit.

LiveKit can use an external TURN server such as Coturn, or run its own
built-in one. Pick one:

- [External TURN Integration](#external-turn-integration): use this if
  you already run Coturn.
- [Using the LiveKit Built-In TURN Server](#using-the-livekit-built-in-turn-server):
  use this if you do not.

## External TURN Integration

If you already run Coturn, you can use it as the TURN server for LiveKit
to improve call reliability. Coturn accepts several `static-auth-secret`
lines, so give LiveKit a different secret from the one Tuwunel uses.

If you follow the [installation guide](installation.md) and also set up
Coturn as described in the [TURN](../turn.md) documentation, the two
services clash over ports. To avoid this, you must add the following to
your `coturn.conf`:

```
min-port=50201
max-port=65535
```

Then connect LiveKit to Coturn:

1. Create a secret for Coturn. A random 64-character alphanumeric string is
   suggested.
2. Add the following line to the end of your `coturn.conf`. Replace
   `AUTH_SECRET` with the secret from step 1:

   ```
   static-auth-secret=AUTH_SECRET
   ```

3. Add the following to the end of the `rtc` block in your `livekit.yaml`.
   Use the same `AUTH_SECRET` as above, and replace `turn.yourdomain.com`
   with your actual TURN domain.

   ```
     turn_servers:
       - host: turn.yourdomain.com
         port: 5349
         protocol: tls
         secret: "AUTH_SECRET"
   ```

## Using the LiveKit Built-In TURN Server

LiveKit includes a built-in TURN server that you can use in place of an
external one. It works only with LiveKit and is not compatible with
traditional Matrix calling. For that, see the
[TURN documentation](../turn.md).

The TURN server allocates relay addresses at the node IP, so the
`use_external_ip` and `node_ip` guidance in
[step 2.2](installation.md#22-create-livekit-configuration) of the
installation guide applies here as well. If LiveKit runs in Docker and TURN
fails, revisit that step.

You can set it up in two ways: the basic setup below, or the setup with
TLS (encrypted connections) further down.

> [!NOTE]
> Coturn listens on ports `3478` and `5349` by default, the same ports
> these examples give LiveKit's TURN server. If Coturn already runs on the
> same host for legacy calls, use it for LiveKit as described in
> [External TURN Integration](#external-turn-integration) instead.

### Basic Setup

Add the following to your `livekit.yaml`:

```
turn:
  enabled: true
  udp_port: 3478
  relay_range_start: 50300
  relay_range_end: 65535
  domain: matrix-rtc.yourdomain.com
```

It is strongly recommended that you use `network_mode: "host"`. If port
mappings are necessary instead, add the following ports to
`matrix-rtc-livekit` in your `compose.yaml`:

```
ports:
      - 3478:3478/udp
      - 50300-65535:50300-65535/udp
```

You will need to allow ports `3478` and `50300:65535/udp` through your
firewall. If you use UFW: `ufw allow 3478` and `ufw allow 50300:65535/udp`.

### Setup With TLS

Some WebRTC software will not accept certificates from Let's Encrypt, so we
suggest you use [ZeroSSL](https://zerossl.com/) instead.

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

5. It is strongly recommended that you use `network_mode: "host"`. If port
   mappings are necessary instead, add the following ports to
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
