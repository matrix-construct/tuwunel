# Generic deployment documentation

> [!TIP]
>
> Getting help: If you run into any problems while setting up Tuwunel
> [open an issue on GitHub](https://github.com/matrix-construct/tuwunel/issues/new).

## Installing Tuwunel

### Static prebuilt binary

You may simply download the binary that fits your machine architecture (x86_64
or aarch64). Run `uname -m` to see what you need.

Prebuilt fully static binaries can be downloaded from the latest tagged
release [here](https://github.com/matrix-construct/tuwunel/releases/latest) or
`main` CI branch workflow artifact output. These also include `.deb` packages
for Debian or Ubuntu and `.rpm` packages for Red Hat or Fedora.

On Debian and Ubuntu, you can install and update Tuwunel through the `apt`
repository. Follow the [Debian guide](debian.md) to set it up.

The static binaries do not bundle CA certificates. Federation and every other
outbound HTTPS request uses the system trust store, so the host needs a CA
bundle installed (`ca-certificates` on Debian and Ubuntu). When running the
binary in a minimal image or a chroot, mount the bundle in or set
`SSL_CERT_FILE` to its path.

For the **best** performance; if using an `x86_64` CPU made in the last ~10 years,
we recommend using the `-v3-` optimised packages. See below for a command to check
what your system supports. If the server refuses to start or exits with an "Illegal
Instruction" error you will need `-v2-` or `-v1-` packages instead. The database
backend, RocksDB, benefits from `-v2-` or greater as it features performance
critical hardware accelerated CRC32 hashing/checksumming.

Linux users can run this script to display which optimization levels they may
choose:
```
cat /proc/cpuinfo | grep -Po '(avx|sse)[235]' | sort -u | sed 's/avx5/v4/;s/avx2/v3/;s/sse3/v2/;s/sse2/v1/' | sort
```

### Compiling

Alternatively, you may compile the binary yourself. We recommend using
Nix to build tuwunel as this has the most
guaranteed reproducibiltiy and easiest to get a build environment and output
going. This also allows easy cross-compilation.

You can run the `nix build -L .#static-x86_64-linux-musl` or
`nix build -L .#static-aarch64-linux-musl` commands based
on architecture to cross-compile the necessary static binary located at
`result/bin/tuwunel`. This is reproducible with the static binaries produced
in our CI.

If wanting to build using standard Rust toolchains, make sure you install:
- `liburing-dev` on the compiling machine, and `liburing` on the target host
- LLVM and libclang for RocksDB

You can build Tuwunel using `cargo build --release`. See
[Build Features](../development/build-features.md) for the features a plain
build includes and how to change them.

A plain build targets the baseline architecture, which is the `-v1-` equivalent
and gets RocksDB's software CRC32C. Pass `-C target-cpu=` to get the hardware
implementation the `-v2-` and `-v3-` packages use: `native` when the binary
stays on the machine that built it, or a named architecture such as `broadwell`
when it does not.

```bash
RUSTFLAGS="-C target-cpu=native" cargo build --release
```

Add `--locked` to build against the committed `Cargo.lock`. Without it Cargo
re-resolves the whole dependency graph, which is not the combination that gets
tested.

## Adding a Tuwunel user

While Tuwunel can run as any user it is better to use dedicated users for
different services. This also allows you to make sure that the file permissions
are correctly set up.

In Debian, you can use this command to create a Tuwunel user:

```bash
sudo adduser --system tuwunel --group --disabled-login --no-create-home
```

For distros without `adduser` (or where it's a symlink to `useradd`):

```bash
sudo useradd -r --shell /usr/bin/nologin --no-create-home tuwunel
```

## Forwarding ports in the firewall or the router

Matrix's default federation port is port 8448, and clients must be using port 443.
If you would like to use only port 443, or a different port, you will need to setup
delegation. Tuwunel has config options for doing delegation, or you can configure
your reverse proxy to manually serve the necessary JSON files to do delegation
(see the `[global.well_known]` config section and the [delegation example](root-domain-delegation.md)).

If Tuwunel runs behind a router or in a container and has a different public
IP address than the host system these public ports need to be forwarded directly
or indirectly to the port mentioned in the config.

Note for NAT users; if you have trouble connecting to your server from the inside
of your network, you need to research your router and see if it supports "NAT
hairpinning" or "NAT loopback".

If your router does not support this feature, you need to research doing local
DNS overrides and force your Matrix DNS records to use your local IP internally.
This can be done at the host level using `/etc/hosts`. If you need this to be
on the network level, consider something like NextDNS or Pi-Hole.

## Setting up a systemd service

Two example systemd units for Tuwunel can be found
[on the configuration page](../configuration/examples.md#debian-systemd-unit-file).
You may need to change the `ExecStart=` path to where you placed the Tuwunel
binary if it is not `/usr/bin/tuwunel`.

On systems where rsyslog is used alongside journald (i.e. Red Hat-based distros
and OpenSUSE), put `$EscapeControlCharactersOnReceive off` inside
`/etc/rsyslog.conf` to allow color in logs.

When running as a systemd service, Tuwunel submits its logs directly to
journald with each entry's severity preserved as the journal priority, so
`journalctl --priority warning` catches Tuwunel's warnings and errors. Each
entry carries the same formatted message as the console output, span fields
included, and thread ids when `log_thread_ids` is enabled. The target and
source location are attached as journal fields, and every tracing field is
recorded under an `F_` prefix, so a single room or event can be pulled out of
the journal directly:

```bash
journalctl -u tuwunel F_ROOM_ID='!room:example.com'
```

Set `log_journald = false` in the config to write plain console output instead.
A unit that sends its output to a terminal rather than the journal, as the Arch
unit does for the interactive admin console, needs that setting to keep showing
log lines there.

The packages also ship a `tuwunel.socket` unit, disabled by default, for
letting systemd open the listening socket instead. That is what allows the
server to answer on a privileged port such as 443 or 8448 while holding no
capability of its own. See [systemd socket activation](socket-activation.md).

The first boot after an upgrade can run a one-time database migration, and the
listener does not open until it finishes. While one is running the unit stays
in `activating` and its status line names the step, how far into it the server
is, and how long it has been going, so `systemctl status tuwunel` answers
whether anything is happening:

```
     Active: activating (start) since Thu 2026-08-27 14:10:47 UTC; 12min ago
     Status: "retroactively_fix_bad_data_from_roomuserid_joined, 412 of 3100, 6.20 minutes"
```

The same line goes to the journal every fifteen seconds. A step reports a
position without a total when it cannot count its remaining work without a
second pass over the data; a position that keeps climbing is the signal that
the migration is progressing. Do not kill the server to interrupt one. A stop
request is honored between steps and the steps that finished are recorded, so
the migration resumes on the next start.

If you are using a different `database_path` other than the systemd unit
configured default `/var/lib/tuwunel`, you need to add your path to the
systemd unit's `ReadWritePaths=`. This can be done by either directly editing
`tuwunel.service` and reloading systemd, or running `systemctl edit tuwunel.service`
and entering the following:

```
[Service]
ReadWritePaths=/path/to/custom/database/path
```

## Creating the Tuwunel configuration file

Now we need to create the Tuwunel's config file in
`/etc/tuwunel/tuwunel.toml`. The example config can be found at
[tuwunel-example.toml](../configuration/examples.md).

**Please take a moment to read the config. You need to change at least the
server name.**

RocksDB is the only supported database backend.

## Setting the correct file permissions

If you are using a dedicated user for Tuwunel, you will need to allow it to
read the config. To do that you can run this:

```bash
sudo chown -R root:root /etc/tuwunel
sudo chmod -R 755 /etc/tuwunel
```

If you use the default database path you also need to run this:

```bash
sudo mkdir -p /var/lib/tuwunel/
sudo chown -R tuwunel:tuwunel /var/lib/tuwunel/
sudo chmod 700 /var/lib/tuwunel/
```

## Setting up the Reverse Proxy

We recommend Caddy as a reverse proxy, as it is trivial to use, handling TLS certificates, reverse proxy headers, etc. transparently with proper defaults. However, Nginx is also well-supported and widely used.

**Choose your reverse proxy:**

- **[Caddy Setup Guide](reverse-proxy-caddy.md)** - Recommended for ease of use and automatic TLS
- **[Nginx Setup Guide](reverse-proxy-nginx.md)** - Popular choice with extensive documentation
- **[Traefik Setup Guide](reverse-proxy-traefik.md)** - _Please help us document this choice_

### Quick Overview

Regardless of which reverse proxy you choose, you will need to:

1. **Reverse proxy the following routes:**
   - `/_matrix/` - Matrix APIs used by clients and by other Matrix servers (federation).
   - `/_tuwunel/` - Tuwunel routes, including `/local_user_count` and `/server_version`, plus login routes for the built-in OpenID Connect (OIDC) server and the callback that returns users from an identity provider after login.

2. **Optionally reverse proxy (recommended):**
   - `/_synapse/admin/` if you use administration dashboards such as synapse-admin or moderation bots; see the [Synapse Admin API](../development/compliance/synapse-admin.md) page for the served endpoints. Most require an administrator access token. The exception is the `/_synapse/admin/v1/register` pair, which authenticates by HMAC over `registration_shared_secret` instead of a token and is served only while that secret is configured, so anyone holding it can create accounts. Restrict this path to trusted networks
   - `/_synapse/mas/` if the Matrix Authentication Service reaches Tuwunel through the reverse proxy rather than directly; these endpoints reject every request not bearing the configured `mas_secret`
   - `/.well-known/matrix/client` and `/.well-known/matrix/server` if using Tuwunel to perform delegation (see the `[global.well_known]` config section and the [delegation example](root-domain-delegation.md))
   - `/.well-known/matrix/support` if using Tuwunel to send the homeserver admin contact and support page (formerly known as MSC1929)
   - `/` if you would like to see `hewwo from tuwunel woof!` at the root

3. **Handle ports:**
   - Port 443 (HTTPS) for client-server API
   - Port 8448 for federation (if federating with other homeservers)

### Client IP source

Set `ip_source` when you want Tuwunel to use a spoofing-resistant client IP
source for rate limiting, logging, and security tooling. Leave it unset to keep
the legacy fallback behavior, except for the password and email verification
limits described below.

Use `ip_source = "connect_info"` only when Tuwunel accepts direct TCP
connections and should use the TCP peer address. Do not use `connect_info` for
Unix-socket deployments, which have no TCP peer address.

If Tuwunel is behind a trusted reverse proxy, set `ip_source` to match the
header that proxy controls, including when the proxy connects over the Unix
socket. Without it, password attempts and email verification requests use the
TCP peer address. A proxy connecting over loopback or the Unix socket is then
not limited per client address, and all users of a proxy connecting from
another address, such as a container on a bridge network, share one allowance.
Caddy, Nginx, and Traefik usually use
`ip_source = "rightmost_x_forwarded_for"`.
Cloudflare and cloudflared deployments can use `ip_source = "cf_connecting_ip"`
when Cloudflare supplies that header.

Only use header-based values when clients cannot connect to Tuwunel directly.
If clients can reach Tuwunel without going through the trusted proxy, they can
send forged forwarding headers and choose the IP address Tuwunel sees.

See the following spec pages for more details on well-known files:
- [`/.well-known/matrix/server`](https://spec.matrix.org/latest/client-server-api/#getwell-knownmatrixserver)
- [`/.well-known/matrix/client`](https://spec.matrix.org/latest/client-server-api/#getwell-knownmatrixclient)
- [`/.well-known/matrix/support`](https://spec.matrix.org/latest/client-server-api/#getwell-knownmatrixsupport)

Examples of delegation:
- <https://matrix.org/.well-known/matrix/server>
- <https://matrix.org/.well-known/matrix/client>

### Other Reverse Proxies

_Specific contributions for other proxies are welcome!_

**Not Recommended:**
- **Apache**: While possible, Apache requires special configuration (`nocanon` in `ProxyPass`) to prevent corruption of the `X-Matrix` header.
- **Lighttpd**: Its proxy module alters the `X-Matrix` authorization header, breaking federation functionality.

## You are done

Now you can start Tuwunel with:

```bash
sudo systemctl start tuwunel
```

Set it to start automatically when your system boots with:

```bash
sudo systemctl enable tuwunel
```

## How do I know it works?

You can open [a Matrix client](https://matrix.org/ecosystem/clients), enter your
homeserver and try to register.

You can also use these commands as a quick health check (replace
`your.server.name`).

```bash
curl https://your.server.name/_tuwunel/server_version

# If using port 8448
curl https://your.server.name:8448/_tuwunel/server_version

# If federation is enabled
curl https://your.server.name:8448/_matrix/federation/v1/version
```

- To check if your server can talk with other homeservers, you can use the
[Matrix Federation Tester](https://federationtester.matrix.org/). If you can
register but cannot join federated rooms check your config again and also check
if the port 8448 is open and forwarded correctly.

# What's next?

## Audio/Video calls

For Audio/Video call functionality see the [TURN Guide](../calls/turn.md).

## Appservices

If you want to set up an appservice, take a look at the [Appservice
Guide](../appservices.md).
