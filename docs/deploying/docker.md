# Tuwunel for Docker

## Docker

To run tuwunel with Docker you can either build the image yourself or pull it
from a registry.

### Use a registry

OCI images for tuwunel are available in the registries listed below.

| Registry        | Image                                            | Size                            | Notes                                                                  |
| --------------- | ------------------------------------------------ | ------------------------------- | ---------------------------------------------------------------------- |
| GitHub Registry | [ghcr.io/matrix-construct/tuwunel:latest][gh]    | ![Image Size][shield-latest]    | Most recent tagged release. Recommended for automated updates (~monthly). |
| Docker Hub      | [docker.io/jevolk/tuwunel:latest][dh]            | ![Image Size][shield-latest]    | Most recent tagged release. Recommended for automated updates (~monthly). |
| GitHub Registry | [ghcr.io/matrix-construct/tuwunel:preview][gh]   | ![Image Size][shield-preview]   | Selected higher-confidence updates between releases (~weekly).         |
| Docker Hub      | [docker.io/jevolk/tuwunel:preview][dh]           | ![Image Size][shield-preview]   | Selected higher-confidence updates between releases (~weekly).         |
| GitHub Registry | [ghcr.io/matrix-construct/tuwunel:main][gh]      | ![Image Size][shield-main]      | Every reviewed merge to the main branch (~daily).                      |
| Docker Hub      | [docker.io/jevolk/tuwunel:main][dh]              | ![Image Size][shield-main]      | Every reviewed merge to the main branch (~daily).                      |

[dh]: https://hub.docker.com/r/jevolk/tuwunel
[gh]: https://github.com/matrix-construct/tuwunel/pkgs/container/tuwunel
[shield-latest]: https://img.shields.io/docker/image-size/jevolk/tuwunel/latest
[shield-preview]: https://img.shields.io/docker/image-size/jevolk/tuwunel/preview
[shield-main]: https://img.shields.io/docker/image-size/jevolk/tuwunel/main

### Older CPUs and virtual machines

This applies to x86_64 machines. Use the `x86_64-v1` image if the server stops
at startup with an error that begins `This build uses processor instructions
that this CPU does not support`, or if it restarts in a loop with exit code 132.
[Server restarts endlessly without an error (exit code 132)](../troubleshooting/rocksdb.md#server-restarts-endlessly-without-an-error-exit-code-132)
covers both.

The tags in the table above do not name a CPU level, and each one covers more
than one. Every build also has its own tag, which names the release and the
level. For example:

```
docker.io/jevolk/tuwunel:v2.1.0-release-default-x86_64-v1-linux-gnu
```

Change `v2.1.0` to your version. Use that tag as the image name in your
`docker run` command or your Compose file, then create the container again. A
tag like this stays on one release, so change the version in it each time you
upgrade.

A higher level is faster but needs a newer CPU.

| Level | CPU age | Needs, for example |
|---|---|---|
| `x86_64-v1` | Any x86_64 CPU | No extra instructions |
| `x86_64-v2` | CPUs from about 2009 | SSE4.2 |
| `x86_64-v3` | CPUs from about 2013 | AVX2 |

The years are a rough guide. Many low-power CPUs lack these instructions even
when they are newer, and a virtual machine can hide instructions that its host
CPU has. To see which levels you can use, run the command under
[Static prebuilt binary](generic.md#static-prebuilt-binary) on the machine that
runs the container. In a virtual machine, run it in the guest. The command
checks only one instruction for each level. If the server does not start with the
highest level it shows, use the next level down.

### Run

Before you run the command below, replace two values in it:

- `$LINK` is the image to run, such as
  `ghcr.io/matrix-construct/tuwunel:latest`.
- `your.server.name` is your server name, the part after the colon in user IDs
  such as `@alice:example.com`. You cannot change it later without starting over
  with an empty database.

```bash
docker run -d -p 127.0.0.1:8008:8008 \
    -v db:/var/lib/tuwunel/ \
    -e TUWUNEL_SERVER_NAME="your.server.name" \
    -e TUWUNEL_HTTP__LISTEN__ADDRESS=0.0.0.0 \
    -e TUWUNEL_REGISTRATION__ENABLE=false \
    --stop-timeout 1800 \
    --name tuwunel $LINK
```

| Option | What it does |
|---|---|
| `-d` | Runs the container in the background. |
| `-p 127.0.0.1:8008:8008` | Connects port 8008 on your machine to the server. Only programs on the same machine can reach it. |
| `-v db:/var/lib/tuwunel/` | Keeps the database and media in a Docker volume named `db`. |
| `TUWUNEL_HTTP__LISTEN__ADDRESS=0.0.0.0` | Lets the published port reach the server. By default it listens only inside the container. |
| `TUWUNEL_REGISTRATION__ENABLE=false` | Stops people from signing up. |
| `--stop-timeout 1800` | Gives an upgrade time to finish its database migration before Docker kills the server. See [Stopping during a migration](#stopping-during-a-migration). |

To check that the server started, run `docker ps`. The status shows
`health: starting` at first and then `healthy`. If the container stops or
restarts, run `docker logs tuwunel` to read why.

The published port serves plain HTTP. Clients and other servers need HTTPS, so
put a [reverse proxy](../deploying.md#choosing-a-reverse-proxy) in front of the
server. Set up the proxy to listen on ports 443 and 8448 and to forward to
`127.0.0.1:8008`.

That address works for a proxy installed directly on the same machine. In these
two cases, change the setup. If you already started the container, run
`docker stop tuwunel` and then `docker rm tuwunel` before you run the changed
command. Your data stays in the `db` volume.

- If the proxy runs in another container, put both containers on one Docker
  network. First create it with `docker network create matrix`. In the command
  above, replace the `-p` option with `--network matrix`. Start the proxy
  container with `--network matrix` too, and keep its own `-p` options. Set it
  to forward to `http://tuwunel:8008`.
- If the proxy runs on another machine, replace `127.0.0.1` in the `-p` option
  with the private network address of the machine that runs Tuwunel. Set the
  proxy to forward to port 8008 on that address.

You can set any config value with an environment variable, and you can configure
Tuwunel entirely that way. The variable name is `TUWUNEL_` followed by the
setting in capital letters, with two underscores between each section and the
next part. For example, `TUWUNEL_HTTP__LISTEN__PORT` sets `port` in the
`[global.http.listen]` section. The [`docker-compose.yml`](docker-compose.yml)
file shows more of them, and the
[example config](../configuration/examples.md) lists the settings.

To use a `tuwunel.toml` config file as well, add these options before `$LINK`,
with the path to your file. Environment variables override the file.

```bash
-v /path/to/tuwunel.toml:/etc/tuwunel.toml -e TUWUNEL_CONFIG=/etc/tuwunel.toml
```

To test Tuwunel for a short time, add the `--rm` flag. Docker then removes the
container when you stop it. The `db` volume stays.

To use Docker Compose instead, see [Docker-compose](#docker-compose).

### Health check

The image ships a `HEALTHCHECK` which runs `tuwunel --health-check`: it reads
the same configuration as the server, connects to each configured listener,
and requests `/_tuwunel/server_version`. Container platforms report the result
as the container's health status. The probe reads the configuration from the
environment and any config file named by `TUWUNEL_CONFIG`; arguments passed on
the container command line are not visible to it, so when configuring via
command-line arguments override the health check accordingly. The probe
targets the configured listeners, so sockets passed in by a process manager
(systemd socket activation) are not covered. The same flag also works outside
containers, e.g. as a Kubernetes exec probe.

### Stopping during a migration

The first boot after an upgrade can run a one-time database migration, and the
listener does not open until it finishes. On a large database that can take many
minutes.

**A container runtime will not wait that long by default.** `docker stop` and
`podman stop` send `SIGTERM`, then `SIGKILL` ten seconds later; Kubernetes
allows thirty. A kill part way through a migration leaves the database half
migrated, and no admin command repairs that. Raise the grace period so the
server is allowed to reach a safe point:

| Runtime | Setting | Default |
|---|---|---|
| `docker run` | `--stop-timeout 1800` | 10s |
| Compose | `stop_grace_period: 30m` | 10s |
| Podman quadlet | `PodmanArgs=--stop-timeout=1800`, plus `TimeoutStopSec=1830` | 10s |
| Kubernetes | `terminationGracePeriodSeconds: 1800` | 30s |

There is no way to carry this in the image, so it has to be set where the
container is run. The compose files shipped in this directory already set it,
and so does the quadlet unit.

Under a quadlet both deadlines have to be set. The generator writes no
`TimeoutStopSec=` of its own, so systemd's ninety second default ends the
container before podman's timeout is reached, and `StopTimeout=` only became a
`[Container]` key in podman 5.0, where an unknown key makes the generator emit
no unit at all, so the value reaches podman as a passthrough argument instead.

Tuwunel leaves the migration at the next safe point when it is asked to stop,
and the steps that already finished are recorded, so the remainder run on the
next start. That only helps if the runtime waits long enough for the current
step to end, which is what the settings above buy.

While a migration runs the server logs a line every fifteen seconds naming the
step, how far into it the server is, and how long it has been going, so
`docker logs -f` shows work in progress rather than silence:

```
Database migration in progress progress=repair_short_injectivity_seen / short ids, 1204833 done, 12.55 minutes
```

A step reports a position without a total when it cannot count its remaining
work without a second pass over the data. A position that keeps climbing is the
signal that the migration is progressing.

### Health during a migration

The health probe answers whether the server is serving, and a migrating one is
not, so it fails until the listener opens. That is why the image sets a health
start period of thirty minutes: a container inside its start period reports
`starting` rather than `unhealthy`, and failures there do not count against the
retry budget.

```
Up 12 minutes (health: starting)
```

An `unhealthy` container is what invites the `docker restart` that kills a
migration mid-write, so the wide window exists to keep that reading off the
screen while the server is doing exactly what it should. A container that
reports healthy once leaves the start period behind, and a migration that
fails ends the process rather than lingering unhealthy.

Nothing waiting on health is misled by this. A Compose service gated on
`depends_on: condition: service_healthy` waits through `starting` and runs only
once the listener answers, which is the behaviour you want and the reason the
probe is not simply made to report healthy while migrating.

### Docker-compose

If the `docker run` command is not for you or your setup, you can also use one
of the provided `docker-compose` files.

Depending on your proxy setup, you can use one of the following files:

- If you already have a `traefik` instance set up, use
[`docker-compose.for-traefik.yml`](docker-compose.for-traefik.yml)
- If you don't have a `traefik` instance set up and would like to use it, use
[`docker-compose.with-traefik.yml`](docker-compose.with-traefik.yml)
- If you want a setup that works out of the box with `caddy-docker-proxy`, use
[`docker-compose.with-caddy.yml`](docker-compose.with-caddy.yml) and replace all
`example.com` placeholders with your own domain
- For any other reverse proxy, use [`docker-compose.yml`](docker-compose.yml)

When picking the traefik-related compose file, rename it so it matches
`docker-compose.yml`, and rename the override file to
`docker-compose.override.yml`. Edit the latter with the values you want for your
server.

When picking the `caddy-docker-proxy` compose file, it's important to first
create the `caddy` network before spinning up the containers:

```bash
docker network create caddy
```

After that, you can rename it so it matches `docker-compose.yml` and spin up the
containers!

Additional info about deploying tuwunel can be found [here](generic.md).

### Run

If you already have built the image or want to use one from the registries, you
can just start the container and everything else in the compose file in detached
mode with:

```bash
docker compose up -d
```

> **Note:** Don't forget to modify and adjust the compose file to your needs.

### Nix build

Tuwunel's Nix images are built using [`buildLayeredImage`][nix-buildlayeredimage].
This ensures all OCI images are repeatable and reproducible by anyone, keeps the
images lightweight, and can be built offline.

This also ensures portability of our images because `buildLayeredImage` builds
OCI images, not Docker images, and works with other container software.

The OCI images are OS-less with only a very minimal environment of the `tini`
init system, CA certificates, and the tuwunel binary. This does mean there is
not a shell, but in theory you can get a shell by adding the necessary layers
to the layered image. However it's very unlikely you will need a shell for any
real troubleshooting.

The flake file for the OCI image definition is at [`nix/pkgs/oci-image/default.nix`][oci-image-def].

To build an OCI image using Nix, the following outputs can be built:
- `nix build -L .#oci-image` (default features, x86_64 glibc)
- `nix build -L .#oci-image-x86_64-linux-musl` (default features, x86_64 musl)
- `nix build -L .#oci-image-aarch64-linux-musl` (default features, aarch64 musl)
- `nix build -L .#oci-image-x86_64-linux-musl-all-features` (all features, x86_64 musl)
- `nix build -L .#oci-image-aarch64-linux-musl-all-features` (all features, aarch64 musl)

### Use Traefik as Proxy

As a container user, you probably know about Traefik. It is a easy to use
reverse proxy for making containerized app and services available through the
web. With the two provided files,
[`docker-compose.for-traefik.yml`](docker-compose.for-traefik.yml) (or
[`docker-compose.with-traefik.yml`](docker-compose.with-traefik.yml)) and
[`docker-compose.override.yml`](docker-compose.override.yml), it is equally easy
to deploy and use tuwunel, with a little caveat. If you already took a look at
the files, then you should have seen the `well-known` service, and that is the
little caveat. Traefik is simply a proxy and loadbalancer and is not able to
serve any kind of content, but for tuwunel to federate, we need to either
expose ports `443` and `8448` or serve two endpoints `.well-known/matrix/client`
and `.well-known/matrix/server`.

With the service `well-known` we use a single `nginx` container that will serve
those two files.

## Voice communication

See the [TURN](../calls/turn.md) page.

[nix-buildlayeredimage]: https://ryantm.github.io/nixpkgs/builders/images/dockertools/#ssec-pkgs-dockerTools-buildLayeredImage
[oci-image-def]: https://github.com/jevolk/tuwunel/blob/main/nix/pkgs/oci-image/default.nix
