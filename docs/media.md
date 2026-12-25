# Multimedia and storage provision

Tuwunel handles media uploads, remote media fetching, thumbnail generation,
URL previews, and blurhash generation. This chapter covers configuration for
all of these features, as well as the storage backends that back them.

- [Storage providers](media/storage.md) — Local filesystem and S3-compatible
  object storage backends.

- [Media management](media/management.md) — Commands for inspecting, deleting,
  and bulk-removing media, including spam response.

## Upload limits

| Option | Default | Description |
|---|---|---|
| `max_request_size` | `24 MiB` | Maximum size of a single media upload. Accepts SI/IEC units, e.g. `"50 MiB"`. |
| `max_pending_media_uploads` | `5` | Maximum number of in-progress asynchronous uploads a single user can have at once. |
| `media_create_unused_expiration_time` | `86400` | Seconds before an unused pending MXC URI is expired and removed (default: 24 hours). |
| `media_rc_create_per_second` | `10` | Maximum media-create requests per second from a single user before rate limiting applies. |
| `media_rc_create_burst_count` | `50` | Maximum burst size for media-create rate limiting per user. |
| `media_upload_min_free_space` | `1 GiB` | Writable space below which uploads are refused. Accepts SI/IEC units, e.g. `"10 GiB"`. `0` disables the check. |

### Refusing uploads when storage is short of space

Media is what fills a disk. By default it is stored beside the database, and
the database cannot be written once the disk is full. So Tuwunel refuses
uploads while the filesystem of any [local storage provider](media/storage.md)
they would be written to has less space available than
`media_upload_min_free_space`.

Available space means what an unprivileged process can still write. It leaves
out the blocks a filesystem reserves for privileged processes. On Unix,
per-user quotas are not counted. The size of the upload is not counted either.
An upload is accepted whenever the available space is at least the option's
value, so keep that value well above `max_request_size`.

A refused upload is answered `403` with `M_RESOURCE_LIMIT_EXCEEDED` before
anything is written. The server logs a warning that names the storage path and
the space left on it.

The error's `admin_contact` field holds your server's support address. That is
`support_page` from `[global.well_known]` if you set it. Otherwise it is a
`mailto:` link to the first support contact's email address, or a `matrix.to`
link to their Matrix ID. With no contact configured, the field is empty.

Only uploads are refused. Messages are sent and read as before, and existing
media is served. URL previews and thumbnails made here are still stored.

Media from other servers is still served, but it is not kept until the space is
back. The exception is whole files downloaded through the [legacy download
endpoints](#legacy-media-endpoints), which are stored.

Uploads resume as soon as the space is back. You do not need to restart
anything. A storage provider that is not a directory never causes a refusal.
Neither does a filesystem whose available space cannot be read, though the
server logs a warning about it. Set the option to `0` to turn the check off,
for instance on a network mount that reports no free space.

## Legacy media endpoints

Matrix spec version 1.11 introduced authenticated media endpoints. The older
unauthenticated endpoints are deprecated but some clients and servers still
use them.

| Option | Default | Description |
|---|---|---|
| `allow_legacy_media` | `false` | Serve the unauthenticated `/_matrix/media/*/` endpoints locally. The authenticated equivalents are always enabled. |
| `request_legacy_media` | `false` | Fall back to unauthenticated requests when fetching media from remote servers. Unauthenticated remote media was removed around 2024Q3; enabling this adds federation traffic that is unlikely to succeed. |

## Thumbnails

Tuwunel makes a thumbnail from the original when one is first requested, then
caches it. It does not enlarge pictures. A request for a picture larger than
the original is answered with the original.

A request names a size and a method. `scale` keeps the picture's proportions.
`crop` cuts the picture to the proportions of the requested size. A crop can
come back uncut when the server is busy, when the picture is very long, or when
it is animated.

A file that is not a picture gets no thumbnail, and the request is answered
`400`. A video is answered the same way when no program is set to read it (see
[Video thumbnails](#video-thumbnails)). A picture in a format Tuwunel cannot
read, such as AVIF or SVG, is served as it is.

| Option | Default | Description |
|---|---|---|
| `media_thumbnail_max_pixels` | `50000000` | Largest picture the thumbnailer will decode, in pixels. Applies to uploaded pictures and to frames extracted from video. When a thumbnail needs a larger one decoded, the request is answered `413`, or `502` for another server's media. |
| `media_thumbnail_animated` | `true` | Whether an animated thumbnail is generated for a picture that carries a frame sequence. Disabled, none is generated; a source served whole in a thumbnail's place, one cached while it was on, or a peer's own answer can still animate. |
| `media_thumbnail_max_frames` | `50` | Frames an animated thumbnail carries at most. A longer source is truncated and loops short rather than being refused one. |
| `media_thumbnail_animated_concurrency` | `4` | Source jobs admitted for animated thumbnail generation. A job waits for a slot before reading the complete source. On a live request, it remains occupied through source I/O, animated storage, and subsequent still or video work until generation returns. A running blocking worker retains it after request cancellation. Static images and videos enter the same limit because their bytes determine whether animation work is needed. A restart is required to apply a change. |

A still thumbnail is a PNG, served as `image/png` under the filename
`thumbnail.png`, whatever the type and name of the original. If the request
permits animation and the picture has a frame sequence, the answer is a GIF,
served as `image/gif` under `thumbnail.gif`. Thumbnails cached by an earlier
version keep the type and filename they were stored with. Only newly generated
ones get these names.

## Video thumbnails

Image thumbnails need no setup. Video thumbnails do, because Tuwunel decodes no
video itself. An external program supplies a still frame, and Tuwunel makes the
thumbnail from it. Without one, a video that a client uploads without its own
thumbnail has no preview.

In the `[global]` section of your configuration file, set
`media_video_thumbnail_command` to a program that reads a video and writes one
frame to standard output. The program must be installed where Tuwunel runs.
With ffmpeg:

```toml
media_video_thumbnail_command = [
  "ffmpeg", "-loglevel", "error",
  "-i", "{input}",
  "-vf", "thumbnail",
  "-frames:v", "1",
  "-f", "image2pipe", "-c:v", "mjpeg", "pipe:1",
]
```

The list is an argument vector. The first entry is the program and the rest are
its arguments, passed to it without a shell. Tuwunel replaces these tokens in
every argument before each call.

| Token | Value |
|---|---|
| `{input}` | Path of a temporary file holding the source video. |
| `{width}` | Requested thumbnail width. |
| `{height}` | Requested thumbnail height. |

The frame may be PNG, JPEG, WebP or GIF. Tuwunel scales and crops it like an
uploaded picture and caches the result, so the program runs once per video and
size. The ffmpeg `thumbnail` filter above picks a representative frame, because
the first frame is often black. The frame comes back at the video's full
resolution. If your users post video large enough for that to matter, pass
`{width}` and `{height}` to a `scale` filter.

When the program cannot produce a frame, the video gets no thumbnail and the
request is answered `400`. Only the preview is lost.

A default build does not log why. To find the cause, run your command by hand
with the path of a video file in place of `{input}`. You can also use a
[release-logging build](troubleshooting/debugging.md#debugtrace-log-level),
which logs the program's standard error. If the command works by hand and you
run Tuwunel under systemd, see [systemd](#systemd).

| Option | Default | Description |
|---|---|---|
| `media_video_thumbnail_command` | `[]` | Argument vector of the frame-extraction program. Empty leaves videos without thumbnails. |
| `media_video_thumbnail_timeout` | `30` | Seconds allowed per request. Time spent waiting for a slot counts. On expiry the program and anything it spawned are killed. |
| `media_video_thumbnail_concurrency` | `1` | Programs permitted to run at once. Requests past this wait for a slot. Raise it where cores are spare. A restart is required to apply a change. |
| `media_video_thumbnail_max_size` | `128 MiB` | Largest video staged for the program. A larger one gets no thumbnail. |
| `media_video_thumbnail_path` | `<database_path>/tmp` | Directory a video is staged in, one file per running program. |

### Bounding what a video can cost

Everything the program reads comes from an upload. Three kinds of limit protect
the host from a crafted file.

`media_video_thumbnail_max_size` sets the largest video that is copied to disk
for the program. It also caps the frame read back, and a frame larger than that
is refused. The copy is written with mode `0600` into
`media_video_thumbnail_path`. It is removed as soon as the program exits, and
also when the deadline passes or the request is cancelled. The default path is
a `tmp` subdirectory of the database. The system `/tmp` is often held in memory
(tmpfs), where a large video would use up RAM.

`media_thumbnail_max_pixels` limits the decode. A video's frame arrives at the
video's own resolution, so a file declaring 100000x100000 would otherwise take
the memory to hold it. Tuwunel checks the dimensions before decoding. At four
bytes per pixel, the default of 50 megapixels (about four 8K frames) allows
about 200 MiB per request in progress. The number of thumbnail requests is not
otherwise limited.

The same limit covers uploaded pictures, where a small file can expand into a
huge image (a decompression bomb). A picture past the limit gets no thumbnail,
and most clients then show the original. Raise the value if your users share
pictures that large.

`media_video_thumbnail_timeout` and `media_video_thumbnail_concurrency` bound
time and parallelism. When the deadline passes, the whole process group is
killed, so a wrapper script cannot leave its own decoder running. The same
happens when the request is cancelled or the server shuts down.

A video that the program fails on, or whose frame the thumbnailer then refuses,
is not retried for five minutes. Otherwise one bad upload could take the only
slot on every request for it, at any size, and hold up every other video. A
request that gave up waiting for a slot, or had too little of its deadline left
to run the program fairly, does not count as a failure. If you fix a
misconfigured command, videos that already failed are retried after the five
minutes.

Tuwunel cannot cap the decoder's memory, because the decoder is a separate
process. Under systemd it runs in the service's cgroup, so a `MemoryMax=` on
the unit covers it. That limit covers Tuwunel too, and Tuwunel's own memory use
is mostly the RocksDB block cache. A limit sized for the decoder alone is far
below what the server needs and gets the server killed. Size `MemoryMax=` for
the whole service, or leave it unset and rely on the limits above.

### Shutdown, reload and restart

A running extraction never delays a shutdown past its own deadline, and never
outlives the server that started it.

The program runs inside the request that asked for the thumbnail. On shutdown,
that request gets the `client_shutdown_timeout` grace period and is then
dropped. This kills the program's process group, frees its slot and deletes the
staged video. A client that disconnects has the same effect at once. The stop
time is therefore bounded by the grace period, whatever
`media_video_thumbnail_timeout` is.

A configuration reload does not disturb work in progress. A running extraction
keeps the deadline it started with, and the next request reads the new values.
The two concurrency settings are the exception and need a restart.

An in-place restart or a `SIGKILL` stops the server without any cleanup, so
either can leave a staged video behind. Tuwunel deletes these at startup by
sweeping its staging directory, so keep nothing else in that directory. Under
systemd the decoder is in the unit's cgroup, and stopping the service kills it
too.

### What the program is exposed to

The program reads whatever someone uploaded, on your server or on any server
you federate with (that is, exchange messages with), because videos fetched
from those servers are thumbnailed the same way.

Nothing uploaded is ever executed. The staged file has no execute bit, a random
name and no extension, and the program receives its path as an argument. The
program itself comes only from your configuration. Renaming an executable to
`.png`, or to anything else, changes none of that. There is no shell, so
nothing in a video's name or type can be run as a command.

The remaining risk is the decoder parsing hostile input, the same risk ffmpeg
carries anywhere it reads untrusted media. The `video/` check uses the content
type the *uploader* declared. It selects which media are worth trying and says
nothing about which are safe, so assume anything can reach the program.

Tuwunel keeps the program at arm's length. It is a separate process, so a crash
or a corrupted heap stays out of the server's memory. It has a deadline, its
process group is killed as a unit, one runs at a time by default, and a size
limit applies before anything is staged. Under the packaged units it also
inherits the service sandbox, which does most of the work: no capabilities,
`NoNewPrivileges=yes`, the unit's syscall allow-list, `ProtectSystem=strict`,
`PrivateDevices=yes` and `MemoryDenyWriteExecute=yes`. The last one blocks the
usual step from a memory-safety bug to running code.

Keep your decoder patched, and if you have the choice, use a build with only
the demuxers you need.

### systemd

The packaged units filter syscalls down to `@system-service @resources` and
then subtract several sets, `@ipc` among them. `pipe2` belongs to `@ipc`, and
spawning the program with pipes needs it, so the units add the two pipe calls
back:

```ini
SystemCallFilter=pipe pipe2
```

A unit predating this, including one you have customized yourself, does not
carry that line, and the spawn fails with `EPERM` until it does. Add it as a
drop-in rather than editing the unit:

```ini
# /etc/systemd/system/tuwunel.service.d/video-thumbnails.conf
[Service]
SystemCallFilter=pipe pipe2
```

Nothing else in the shipped hardening obstructs the program: `/usr` stays
readable and executable under `ProtectSystem=strict`, and `PrivateDevices=yes`
still provides the `/dev/null` the program's standard input is bound to. The
staging directory is already writable, through `ReadWritePaths` on the Debian
and RPM units and through `StateDirectory=` on the Arch one. If you point
`media_video_thumbnail_path` somewhere else, you must grant that path yourself.

Prefer a decoder you would already trust with remote media. Nothing about the
mechanism is specific to ffmpeg. Any program that reads a video and writes one
frame will do.

### Containers

The published images carry no decoder, so you supply the program. Installing
ffmpeg from Debian, with `--no-install-recommends`, adds about 470 MB of codec
libraries, too much to bundle for a feature that is off by default. You have
two ways to add it, and the second needs no image of your own.

Build an image. The published image is built `FROM scratch`. It holds the
Tuwunel binary and a CA bundle, and no shell or package manager to install
anything with. The binary is statically linked, so start from Debian and copy
it in:

```dockerfile
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
 && rm -rf /var/lib/apt/lists/*
COPY --from=ghcr.io/matrix-construct/tuwunel:latest /usr/bin/tuwunel /usr/bin/tuwunel
EXPOSE 8008 8448
ENTRYPOINT ["tuwunel"]
HEALTHCHECK --interval=30s --timeout=15s --start-period=1800s CMD ["tuwunel", "--health-check"]
```

The last three lines restate what the published image declares, which a new
base does not inherit, and `ca-certificates` stands in for its CA bundle.
Podman keeps the `HEALTHCHECK` only when it builds with `--format docker`.
Otherwise pass the probe when you run the container, as [Health checking
outside a quadlet](deploying/podman-systemd.md#health-checking-outside-a-quadlet)
shows.

Or mount a decoder in. Because Tuwunel runs a program rather than linking a
library, a statically linked ffmpeg build is just a file the container needs to
see:

```
--volume /opt/ffmpeg:/usr/local/bin/ffmpeg:ro
```

with `media_video_thumbnail_command` pointing at `/usr/local/bin/ffmpeg`. It
must be a static build. One taken from the host will look for libraries the
image does not have. This keeps you on the published image and adds one file
instead of a dependency tree.

Nothing else about the container needs changing. The program is an ordinary
child process, so no added capabilities or privileges, and the default seccomp
profile permits the pipe calls that the packaged systemd units have to allow
back explicitly. Staged videos land in `media_video_thumbnail_path`, which
defaults inside the database directory, so they go to your data volume rather
than the container's writable layer and a read-only root filesystem is no
obstacle.

## Blocking remote media

`prevent_media_downloads_from` is a list of regex patterns matched against
server names. Tuwunel refuses to download media originating from any matching
server.

```toml
prevent_media_downloads_from = [
  "badserver\\.tld$",
  "spammy-phrase",
]
```

This is useful as a reactive measure after a spam incident. See the
[Management](media/management.md) page for bulk-deletion commands to pair
with it.

## URL previews

URL previews are disabled unless at least one allowlist is configured.
The denylist is checked before the allowlists, except that `"*"` in any
allowlist admits every URL without consulting the denylist. The
[URL Previews](media/url-previews.md) page covers user agents, the spider
budget, caching, and troubleshooting an empty preview.

| Option | Default | Description |
|---|---|---|
| `url_preview_domain_explicit_allowlist` | `[]` | Exact domain matches allowed for previewing. `"google.com"` matches `https://google.com` but not `https://subdomain.google.com`. Set to `["*"]` to allow all domains. |
| `url_preview_domain_contains_allowlist` | `[]` | Substring domain matches. `"google.com"` matches any URL whose domain contains that string — including unrelated domains. Set to `["*"]` to allow all domains. |
| `url_preview_url_contains_allowlist` | `[]` | Substring match against the full URL (not just the domain). Set to `["*"]` to allow all URLs. |
| `url_preview_domain_explicit_denylist` | `[]` | Exact domain matches explicitly blocked. The denylist is checked first, unless an allowlist holds `"*"`. Setting to `["*"]` has no effect. |
| `url_preview_check_root_domain` | `false` | When enabled, a host no allowlist admits is checked again with its first label removed, against the explicit denylist and allowlist. This reaches one level of subdomain only: with `wikipedia.org` in `url_preview_domain_explicit_allowlist`, `en.wikipedia.org` is allowed but `en.m.wikipedia.org` is not. |
| `url_preview_max_spider_size` | `786432` | Maximum bytes read from a page when generating a preview (default: 768 KiB). A page whose OpenGraph tags sit past this point yields an empty preview. |
| `url_preview_max_media_size` | `52428800` | Maximum size of a single media item fetched or relayed for a URL preview: the og:image measurement fetch and the lazy-media relay. Media larger than this is not registered, and an over-cap relay is refused (default: 50 MiB). |
| `url_preview_cache_ttl` | `86400` | Seconds a generated preview is cached before the page is fetched again, empty previews included (default: 24 hours). Raise it to spare origins in a room whose history is read often, lower it to pick up changed OpenGraph metadata sooner. |
| `url_preview_bound_interface` | — | Network interface name or IP address to bind when making URL preview requests. Example: `"eth0"` or `"1.2.3.4"`. |
| `url_preview_user_agent` | — | User-Agent header sent when fetching pages to extract their OpenGraph tags. Defaults to the versioned server User-Agent, e.g. `"Tuwunel/1.8.1 preview"`. |
| `url_preview_media_user_agent` | — | User-Agent header sent when fetching and relaying preview media files themselves. Falls back to `url_preview_user_agent`. |

> [!NOTE]
> Setting any allowlist to `["*"]` opens significant attack surface — a
> malicious client could cause the server to make requests to arbitrary URLs
> on the local network. Use explicit allowlists wherever possible.

`og:image`, `og:video`, and `og:audio` (and direct links to image, video,
and audio files) resolve to an `mxc://` URI on this server rather than the
third-party URL, and are not copied into media storage: requests for that
`mxc://` URI are relayed — the server fetches the source URL on the client's
behalf (subject to the same SSRF/CIDR checks as everything else on this
page, and capped at `url_preview_max_media_size`) and passes the content
through, so the third party sees the server's address rather than the
client's. Images are the exception to the lazy fetch: one is downloaded
while generating the preview to measure `og:image:width`/`og:image:height`
and `matrix:image:size`, and those bytes are staged so the first client
download does not fetch the origin a second time.
`og:video:width`/`og:video:height` are populated when the page declares
them. Clients cache the results themselves per the immutable cache headers
on media downloads. A preview's `mxc://` URI is only as durable as its
source URL: if the source expires or changes, later fetches reflect that,
unlike uploaded media. Upstream error responses are never relayed as media.

## Blurhash

Tuwunel can generate [blurhashes](https://blurha.sh/) for uploaded images,
which clients use to show a blurred placeholder before the full image loads.
This requires the `blurhashing` compile-time feature.

Blurhash settings live in a dedicated config section:

```toml
[global.blurhashing]
components_x = 4
components_y = 3
blurhash_max_raw_size = 33554432
```

| Option | Default | Description |
|---|---|---|
| `components_x` | `4` | Horizontal detail components. Higher values produce more detailed hashes at the cost of a larger hash string. |
| `components_y` | `3` | Vertical detail components. |
| `blurhash_max_raw_size` | `33554432` | Maximum raw image size (after decoding to pixel data) that will be blurhashed, in bytes (default: ~32 MiB). Set to `0` to disable blurhashing entirely. Should be at or above `max_request_size` to avoid silently skipping large uploads. |
