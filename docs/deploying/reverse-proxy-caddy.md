# Reverse Proxy Setup - Caddy

[<= Back to Generic Deployment Guide](generic.md#setting-up-the-reverse-proxy)

We recommend Caddy as a reverse proxy, as it is trivial to use, handling TLS
certificates, reverse proxy headers, etc. transparently with proper defaults.

## Installation

Install Caddy via your preferred method. Refer to the
[official Caddy installation guide](https://caddyserver.com/docs/install) for your distribution.

## Configuration

After installing Caddy, create `/etc/caddy/conf.d/tuwunel_caddyfile` and enter this (substitute
`your.server.name` with your actual server name):

```caddyfile
your.server.name, your.server.name:8448 {
    # TCP reverse_proxy
    reverse_proxy localhost:8008
    # UNIX socket (alternative - comment out the line above and uncomment this)
    #reverse_proxy unix//run/tuwunel/tuwunel.sock
}
```

### What this does

- Handles both port 443 (HTTPS) and port 8448 (Matrix federation) automatically
- Automatically provisions and renews TLS certificates via Let's Encrypt
- Sets all necessary reverse proxy headers correctly
- Routes all traffic to Tuwunel listening on `localhost:8008`

### Client IP source

Tuwunel limits how often one client IP address (the network address someone
connects from) can try a password or request a verification email. By
default, Tuwunel behind Caddy sees Caddy's address for these limits, not the
client's. What that does depends on how Caddy connects:

- With the `localhost:8008` target above or the Unix socket, those requests are
  not limited per client address.
- From another address, such as a separate container, all your users share one
  limit.

If Caddy is the only way clients can reach Tuwunel, tell Tuwunel to read the
client's address from the `X-Forwarded-For` header. Caddy's `reverse_proxy`
directive already sets that header.

> [!WARNING]
> Do not set this if clients can also reach Tuwunel without going through
> Caddy. With the setting on, a password attempt or verification email request
> without the header is refused, and a client that connects directly can fake
> the header.

1. Add the setting in one of these two places. The same value works for the
   Unix-socket `reverse_proxy` target.
   - In [`tuwunel.toml`](generic.md#creating-the-tuwunel-configuration-file),
     set `ip_source = "rightmost_x_forwarded_for"` in the `[global.http]`
     section.
   - In Docker, set the environment variable
     `TUWUNEL_HTTP__IP_SOURCE=rightmost_x_forwarded_for`.
2. Restart Tuwunel, because the setting only takes effect at startup. With the
   packaged system service, run `sudo systemctl restart tuwunel`. With Docker
   Compose, run `docker compose up -d` to recreate the container with the new
   variable.

Once [Caddy is running](#start-caddy), sign in with a password to check that
sign-in works. If it fails with `Can't extract authentication rate-limit IP`,
the request reached Tuwunel without a valid address in that header. Check that
your client connects through Caddy and not straight to Tuwunel.

The setting can also change the client address Tuwunel uses elsewhere, such as
in registration logs. Those uses read common forwarding headers even without
it. With the setting on:

- When Caddy connects over `localhost` or the Unix socket, they keep reading
  those headers.
- When Caddy connects from another address, they follow the setting, unless
  `ip_source_trusted_subnets` in `[global.http]` covers Caddy's address. Leave
  Caddy's address out of that list so the setting applies to them.

### Start Caddy

Start the Caddy service and set it to start at boot:

```bash
sudo systemctl enable --now caddy
```

## Verification

After starting Caddy, verify it's working by checking:

```bash
curl https://your.server.name/_tuwunel/server_version
curl https://your.server.name:8448/_tuwunel/server_version
```
## Caddy and .well-known

Caddy can serve `.well-known/matrix/client` and `.well-known/matrix/server`
instead of `tuwunel`. This is useful when delegating a root domain such as
`example.com` to a subdomain like `matrix.example.com`, where Caddy on the root
domain has no Tuwunel upstream of its own.

In this configuration Caddy bypasses Tuwunel's CORS layer, so the
[CORS headers recommended by the Matrix specification](https://spec.matrix.org/v1.17/client-server-api/#well-known-uris)
must be added explicitly.

> [!NOTE]
> Caddyfile uses backticks as an alternative string quote so the inline JSON
> body (which contains double quotes) does not need escaping. Field names and
> values inside a `header` block are space-separated; do not place a colon
> after the field name.

```caddyfile
example.com {
	@matrix path /.well-known/matrix/*
	header @matrix {
		Access-Control-Allow-Origin "*"
		Access-Control-Allow-Methods "GET, POST, PUT, DELETE, OPTIONS"
		Access-Control-Allow-Headers "X-Requested-With, Content-Type, Authorization"
		Content-Type "application/json"
	}
	respond /.well-known/matrix/client `{"m.homeserver":{"base_url":"https://matrix.example.com"}}`
	respond /.well-known/matrix/server `{"m.server":"matrix.example.com:443"}`
}
```

To advertise a MatrixRTC focus (MSC4143) for Element Call, extend the client
response with an `org.matrix.msc4143.rtc_foci` array pointing at your LiveKit
JWT service:

```caddyfile
respond /.well-known/matrix/client `{"m.homeserver":{"base_url":"https://matrix.example.com"},"org.matrix.msc4143.rtc_foci":[{"type":"livekit","livekit_service_url":"https://rtc.example.com"}]}`
```


---

[=> Continue with "You're Done"](generic.md#you-are-done)
