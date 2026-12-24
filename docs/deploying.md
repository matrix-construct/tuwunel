# Deploying into service

**Read the [Generic guide](deploying/generic.md) first regardless of which
platform you ultimately use.** It explains the universal requirements —
binary selection, database configuration, the system user, and the systemd
unit — that every other guide builds on.

## Choosing a reverse proxy

Tuwunel listens on plain HTTP and requires a reverse proxy to terminate TLS.
All guides assume HTTPS is already handled externally.

**[Caddy](deploying/reverse-proxy-caddy.md)** is the recommended choice. It
handles TLS automatically via Let's Encrypt, and the full Tuwunel configuration
fits in two lines. It also proxies port 8448 (Matrix federation) in the same
block with no extra work.

**[Nginx](deploying/reverse-proxy-nginx.md)** is a solid choice if you are
already running it. The configuration is more verbose but well-documented. Set
`client_max_body_size` to match or exceed Tuwunel's `max_request_size` (default
24 MiB), and never use `$request_uri` in the proxy pass, since it causes
subtle breakage.

> [!WARNING]
> Apache and Lighttpd are **not supported** for Matrix federation. Both alter
> the `X-Matrix` authorization header that federation depends on. Nginx and
> Caddy handle it correctly.

**[Traefik](deploying/reverse-proxy-traefik.md)** works well in Docker
environments. Note that Traefik cannot serve `.well-known` files by itself — you
need a companion nginx container for federation discovery, or expose port 8448
directly as a Traefik entrypoint. Also check whether you are running a version
between 3.6.4–3.6.6 or 2.11.32–2.11.34, which contain a bug that requires an
extra workaround flag.

## Root-domain delegation

By default, Tuwunel's server name is the domain that appears in Matrix user IDs
(`@alice:example.com`), which must exactly match the host Tuwunel presents when
federating. If you want to host Matrix under a subdomain (`matrix.example.com`)
while users have addresses on the root domain (`example.com`), configure
**[root-domain delegation](deploying/root-domain-delegation.md)**. This serves
`.well-known/matrix/client` and `.well-known/matrix/server` from the root domain
pointing to the subdomain, and requires no changes to DNS beyond what is already
needed for your web server.

## Things to know before getting started

**Pick the right binary.** Prebuilt binaries for `x86_64` come in `-v1-`, `-v2-`,
and `-v3-` variants, each built for a different CPU level. A higher number needs
a newer CPU. Before you download, check which variants your CPU supports with the
command in the [generic guide](deploying/generic.md). We recommend `-v2-` or
better for RocksDB's CRC32 performance.

If the variant is too new for your CPU, Tuwunel stops at startup. You see an
error that names the missing instructions, or an `Illegal Instruction` crash.
Download a lower-numbered variant.

**Debian and Ubuntu have an `apt` repository.** Follow the
[Debian guide](deploying/debian.md) to add it, then install Tuwunel with
`apt install tuwunel`. Use `apt upgrade` to install updates. Installing
the package also adopts an existing conduwuit or Conduit database automatically.

**RocksDB is the only supported database.** SQLite databases are not
supported. A RocksDB database from Conduit or a fork of conduwuit migrates in
place on first boot:

1. Stop the source server.
2. Back up its data directory and media.
3. If you are coming from Conduit, check the
   [media settings](#media-settings-for-a-conduit-database) below.
4. Start Tuwunel against the data directory.

Tuwunel reconciles the schema version, room history, account data, and media
automatically. You do not need any flags.

**Port 8448 matters for federation**, the traffic between your server and other
Matrix homeservers. Clients connect on port 443. Other homeservers connect on
port 8448 by default. Both ports must be reachable, unless
[delegation](deploying/root-domain-delegation.md) sends the other homeservers to
another port, such as 443. Then you can leave port 8448 closed.

If devices on your own network need to reach the same domain, you may need NAT
hairpinning (a router feature) or split-horizon DNS (a local DNS answer for that
domain).

**Container images are minimal.** Docker and Podman images contain only the
binary, a minimal init (tini), and CA certificates. They have no shell. To
inspect a running container, `exec` into it using the binary directly.

**Rootless Podman requires linger.** Without `loginctl enable-linger`, rootless
containers stop when the user logs out. The [Podman guide](deploying/podman-systemd.md)
uses quadlet files and user-level systemd to handle this correctly.

**On NixOS, use `services.matrix-tuwunel`.** The older community
`services.matrix-conduit` module defaults to SQLite, requires a manual workaround
for UNIX socket support, and conflicts with jemalloc when a hardened profile is
enabled. The [NixOS guide](deploying/nixos.md) covers the newer module and how to
move to it from the older one.

### Media settings for a Conduit database

This applies only if you are moving from Conduit. What you do depends on the
Conduit version you ran. In both cases, `<database_path>` is the data directory
that your Tuwunel `database_path` setting names.

**Before Conduit 0.10**, media is always in `<database_path>/media`, and there is
nothing to set. Check that the files are there, then start Tuwunel. It renames
them where they are. The log line `Finished applying sha256_media` means the
rename is done.

If the log says `None of the recorded media files was found`, the files are not
in that directory.

> [!WARNING]
> Stop Tuwunel as soon as you see that message, and put the files in
> `<database_path>/media` before you start it again. Tuwunel tries the rename at
> each start until it finds a file. A file stored in the meantime, such as a new
> upload, counts too. If your old files are still missing at the next start,
> Tuwunel then marks the rename as done, and by default it never renames them.

**From Conduit 0.10 on**, files are named by a digest (a hash) of their content,
and Conduit could keep them elsewhere. Put the settings below in the
`[global.media.import.conduit]` section of your Tuwunel configuration file before
the first boot.

| Where Conduit kept its media | What to set |
|---|---|
| `<database_path>/media` | Nothing for the location |
| Another local directory | `source_path` to that directory |
| An S3 bucket | See [importing media from a Conduit S3 bucket](media/storage.md#importing-media-from-a-conduit-s3-bucket) |

Tuwunel also needs to know how the files are nested. Look at one
file in Conduit's media directory, then set `directory_depth` and
`directory_length` to match:

- A file named by its whole digest, directly in the media directory, needs
  `directory_depth = 0`.
- A file under nested folders, such as `ab/cd/<rest of the digest>`, needs the
  number of folders as `directory_depth` and the length of each folder name as
  `directory_length`. The default is two folders of two characters, which
  matches Conduit's default.

Then start Tuwunel and read its log:

- `Imported Conduit media originals` means the import is done. It does not run
  again. If the line ends in `some files were skipped`, the skipped files are not
  tried again either.
- `None of the Conduit media originals was found` means the settings point at the
  wrong place. Tuwunel starts without the old media and runs the import again at
  each start until it finds a file. Correct the settings and restart.
