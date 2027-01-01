# Pipeline Phases

The CI pipeline runs in four sequential phases. Each phase must pass in its
entirety before the next begins. This structure is intentional: linting fails
fast before expensive test jobs start; tests must pass before build artifacts
are created; packages are only published when everything before them succeeded.

> [!TIP]
> Commit messages can suppress individual phases to avoid waiting for unrelated
> results when only interested in specific jobs.
>
> | Flag in commit message | Effect |
> |---|---|
> | `[ci no lint]` | Skip the linting phase |
> | `[ci no test]` | Skip the testing phase |
> | `[ci no build]` | Skip build targets within tests/packages |
> | `[ci no package]` | Skip the package phase |
> | `[ci no publish]` | Skip the publish phase |
> | `[ci only it]` | Run only integration tests |


## 1. Linting Phase

Linting runs first and fails fast. None of the heavier test or build jobs start
until every lint check passes. All lint jobs are in
`docker/` targets invoked through `.github/workflows/lint.yml`.

#### Format (`fmt`)

All Rust source must be formatted with **nightly** `rustfmt`. The check runs
`cargo fmt --check` and produces a diff showing every formatting violation if
it fails.

- Dockerfile: `docker/Dockerfile.cargo.fmt`
- Bake target: `fmt`
- Toolchain: nightly (nightly rustfmt has formatting options stable does not)

#### Typos (`typos`)

All text in the repository — source code, comments, and Markdown documentation
— is checked for spelling errors using the
[typos](https://github.com/crate-ci/typos) tool.

- Dockerfile: `docker/Dockerfile.cargo.typos`
- Bake target: `typos`

#### Security Audit (`audit`)

`cargo audit` checks every dependency in `Cargo.lock` against the
[RustSec Advisory Database](https://rustsec.org/). Any unignored advisory causes
a failure. This job runs on branch pushes and all "fat" refs (main, test,
release tags); it is skipped on pull requests to avoid blocking contributors
on advisories they did not introduce.

- Bake target: `audit`
- Workflow condition: `is_branch || is_fat`

#### Dead Link Check (`lychee`)

[lychee](https://github.com/lycheeverse/lychee) scans all Markdown files for
broken hyperlinks. Internal links (relative paths) and external URLs are both
checked.

- Dockerfile: `docker/Dockerfile.cargo.lychee`
- Bake target: `lychee`

#### Cargo Check (`check`)

`cargo check` is used as a fail-faster form of clippy, although the latter is
not gated on the former, the intent is to cancel all other tasks before they
inevitably fail on the same error. Only one instance of this is usually run.

- Bake target: `check`

#### Clippy (`clippy`)

`cargo clippy` treats warnings as errors (`-D warnings`). CI checks the
selected profiles and feature sets on `nightly`, `stable` and `msrv`, subject to
the matrix exclusions. A warning specific to one feature set or compiler fails
that job.

- Bake target: `clippy`


## 2. Testing Phase

The testing phase covers correctness at every level, from individual functions
to full Matrix protocol compliance. The most complex workflow. Receives matrix
selectors and per-test enable flags. Jobs are roughly ordered by cost: cheaper
jobs run first; expensive jobs (Nix, Complement) run last or are gated on
cheaper jobs passing.

#### Cargo Doc Tests (`doc`)

`cargo test --doc` runs all code examples embedded in rustdoc comments. Runs on
`release` profile with `all` features and `nightly` toolchain on `x86_64-v1`.

- Bake target: `doc`

#### Cargo Unit and Integration Tests (`unit`)

The `unit` job runs `cargo test` with the `test` profile and the `all` feature
set on each selected toolchain (`nightly`, `stable` and `msrv` by default).
The `unit` Bake target runs unit tests in libraries and binaries. The `integ`
target runs the integration tests.

- Valgrind variant of `unit`: `unit-valgrind`

#### Cargo Benchmarks (`bench`)

The workspace benchmark targets are compiled and run with the `bench` profile,
`all` features, `nightly`, and the `x86_64-v3` system target. Criterion results
remain in the job log; CI does not retain a timing baseline or gate on changes.

- Bake targets: `unit`, `integ`
- Guide: [Benchmarks and Performance](performance.md)

#### Valgrind Memory Checking (`memcheck`)

The integration test binary runs under [Valgrind](https://valgrind.org/) to
detect memory errors at runtime. Configured with:

```
--error-exitcode=1 --exit-on-first-error=yes --undef-value-errors=no --leak-check=no
```

Runs on `bench` profile with `all` features and `nightly` on `x86_64-v3`.

- Bake target: `integ-valgrind`

#### Smoke Tests (`smoke`)

Smoke tests exercise a running Tuwunel binary without a full client.
These tests run on main and test branches; some are skipped on pull
requests to reduce costs of scaling public contribution.

- Bake group: `smoke`
- Dockerfile: `docker/Dockerfile.smoketest`

#### Nix Smoke Test (`nix`)

On branch pushes, including pushes to `main` and `test`, this job requires the
`release` profile, the `all` feature set, the `stable` toolchain and the
`x86_64-v1-linux-gnu` target in the selected matrix. Pull requests skip it.

The job uses `nix run` to start Tuwunel and run its smoke tests. The build
uses the stable compiler from the locked `fenix` input and requires all
dependency Git commits to be reachable from a branch.

The Nix build runs Cargo unit tests inside the sandbox. Integration tests
cannot run there. See [Nix tests](../nix.md#tests) for the sandbox limitations.

- Bake target: `smoke-nix`
- Dockerfile: `docker/Dockerfile.nix`

#### Matrix Rust SDK Integration Tests (`rust-sdk-integ`)

Runs the [matrix-rust-sdk](https://github.com/matrix-org/matrix-rust-sdk)
client-server integration test suite against a live Tuwunel process. A Tuwunel
binary from a prior build layer is started in the background while `cargo test`
runs the SDK's integration test crate right in the docker builder.

- **Debug mode** (`test` profile): Exercises code paths with assertions enabled
  and catches logic errors that only appear with unoptimized code.
- **Release mode** (`release` profile): Ensures tests pass without concurrency
  hazards or other issues that optimized builds can expose.

For the above two matrix variations `rust-sdk-integ` is run for both and
`rust-sdk-valgrind` is run for `release` profile only.

- Bake targets: `rust-sdk-integ`, `rust-sdk-valgrind`
- Dockerfile: `docker/Dockerfile.matrix-rust-sdk`

#### Compliance (`complement-tester`/`complement-testee`)

See [Complement Testing](complement.md) for full details. Briefly: the
[Complement](https://github.com/matrix-org/complement) suite runs its Go tests
against containerized Tuwunel instances via the Docker daemon, verifying
conformance to the Matrix client-server and server-server specifications.

The `complement` job builds two images (tester and testee) via `bake.yml`.
The `compliance` job then runs `docker/complement.sh`, extracts result files
from the tester container, and runs `git diff` against the stored baseline.
The diff is uploaded as an artifact regardless of pass/fail, so reviewers can
see exactly what changed in compliance.

A file named `tests/complement/tuwunel.log` contains the server logs from the
last run extracted from the testee container and is also uploaded as an
artifact.

#### MAS (`mas`/`authentication`)

The `authentication` job checks that the
[Matrix Authentication Service](https://github.com/element-hq/matrix-authentication-service)
(MAS) can provision users on Tuwunel. The `mas` job builds the testee image,
and `authentication` then runs `docker/mas.sh` through `compliance.yml`, the
workflow the Complement job uses.

The script starts three containers on a private Docker network: Postgres, the
Tuwunel testee, and a MAS 1.19.0 container that runs `mas-cli` commands. The
testee serves plain HTTP on port 8008, because MAS does not accept a
self-signed certificate. In order, the script:

1. runs `mas-cli doctor` against Tuwunel;
2. registers a user with `mas-cli manage register-user`, starts the MAS
   worker, and waits until Tuwunel's `/_synapse/mas/query_user` endpoint
   returns that user;
3. issues a compatibility token for a device, which creates the device on
   Tuwunel;
4. checks that Tuwunel refuses a wrong shared secret, both through
   `mas-cli doctor` and with a direct `query_user` request that must return
   403.

The first failing step fails the job. On success the script writes one row to
`tests/mas/results.jsonl`, with the target, the outcome and the provisioned user
and device. The job summary shows only the verdict, as a one-cell board. The
whole row is in the `mas_results-*` artifact. There is no stored baseline. The
board expects the target to pass and lists a failed one in red below it, but the
script's exit status decides the job. The Tuwunel and MAS container logs are
uploaded as `mas_output-*` and `mas_worker_log-*`.

- Switch: `enable_test_mas` in `main.yml`, on by default
- Bake target: `mas-testee` (`bench` profile, `logging` feature set,
  `nightly`, `x86_64-v3-linux-gnu`)
- Dockerfile: `docker/Dockerfile.mas`
- Scripts: `docker/mas.sh`, `docker/lib/mas-runner.sh`; summary:
  `.github/workflows/summarise/mas.sh`

#### Policy server (`policyserv`/`moderation`)

The `moderation` job tests Tuwunel against a real
[policyserv](https://github.com/matrix-org/policyserv) policy server
(MSC4284). The `policyserv` job builds the testee image, and `moderation` runs
`docker/policyserv.sh` through `compliance.yml`.

The script starts policyserv v1.8.1 with Postgres behind an nginx TLS front,
plus the Tuwunel testee. All of them run on an internal Docker network with no
outside access. A throwaway certificate authority signs a certificate for each
server, and each server verifies the other's. The testee keeps Tuwunel's
default policy server settings. The script runs checks A to H in order:

- A: both servers answer federation requests over verified TLS.
- B: a user creates a public room, and policyserv joins it.
- C: the room's `m.room.policy` state names policyserv.
- D: an ordinary message is sent.
- E: a message policyserv refuses is refused with `M_FORBIDDEN` and
  policyserv's message.
- F: a message after that refusal is sent.
- G: with the TLS front stopped, a message fails with 503 within 60 seconds.
- H: leaving the room during that outage still succeeds.

Each check writes a row to `tests/policyserv/results.jsonl`, and the first
failure stops the run. The file is committed with every check passing, so a
change in any row fails the job, as a Complement regression does. The job
summary shows a grid of the checks and any difference from the committed
results. The results and the Tuwunel and policyserv logs are uploaded as
artifacts (`policyserv_results-*`, `policyserv_output-*` and
`policyserv_worker_log-*`).

- Switch: `enable_test_policyserv` in `main.yml`, on by default
- Bake target: `policyserv-testee` (`bench` profile, `logging` feature set,
  `nightly`, `x86_64-v3-linux-gnu`)
- Dockerfile: `docker/Dockerfile.policyserv`
- Scripts: `docker/policyserv.sh`, `docker/lib/policyserv-runner.sh`;
  summary: `.github/workflows/summarise/policyserv.sh`

#### MatrixRTC (`rtc`/`conferencing`)

The `conferencing` job makes real video calls in a real client, using the
LiveKit tokens Tuwunel issues itself (MSC4195). The `rtc` job builds two
images. The tester image holds Playwright, the specs in `tests/rtc/` and a
build of [Cinny](https://github.com/cinnyapp/cinny) with its embedded Element
Call. The other is the Playwright testee image. The `conferencing` job then runs
`docker/rtc.sh` through `acceptance.yml`, the workflow that also runs the
Element Web Playwright suite, on the same browser runners.

The script starts LiveKit 1.13.11 and the Tuwunel testee on an internal Docker
network, then runs the tester beside them. No lk-jwt-service runs. LiveKit knows
only Tuwunel's key pair, so every participant joins with a token Tuwunel issued,
and LiveKit sends its webhooks to Tuwunel. Tuwunel's server name is `hs1`. It
serves TLS on port 443 with the Complement test certificate, because a client
discovers its homeserver over HTTPS from the user ID. The browser does not
verify that certificate.

Each test logs two users in to Cinny in separate browser contexts, with fake
camera and microphone devices, and has them share a room. The two tests differ
in how the second user joins:

- One user starts a video call and the other answers it. LiveKit lists two
  participants, each publishing a camera and a microphone track.
- One user starts a video call and the other joins it while it is in progress.
  LiveKit lists two participants, each publishing a microphone track. The
  second joins with its camera off, as Cinny's call view does by default, so the
  test does not ask either of them for a camera track.

A test passes when both clients count two call members and Element Call shows
its one-on-one layout in both, and LiveKit's own API lists one room holding
exactly the expected number of participants, each publishing the expected
tracks.

A failing test fails the script, and with it the job. A failed test is retried
as often as the Element Web suite's tests are, and one that passes on a retry
counts as flaky. The script reduces Playwright's report to one row per test in
`tests/rtc/results.jsonl`, which is committed with every test passing. The job
summary shows a grid of the tests and any change from that file. The job uploads
the results, the Tuwunel, LiveKit and Playwright logs, and Playwright's traces
of any failed test as artifacts (`rtc_results-*`, `rtc_output-*` and
`rtc_artifacts-*`).

The Cinny revision is the `cinny_ref` variable in `docker/bake.hcl`. It is
pinned to a commit of the Cinny change that makes calls use a homeserver's own
LiveKit tokens (cinnyapp/cinny#3188), until a Cinny release carries it.

- Switch: `enable_test_rtc` in `main.yml`, on by default
- Bake targets: `rtc-tester`, which builds Cinny with Cinny's own Dockerfile
  through `rtc-cinny`, and `rtc-testee` (`bench` profile, `logging`
  feature set, `nightly`, `x86_64-v3-linux-gnu`)
- Dockerfile: `docker/Dockerfile.rtc`
- Specs: `tests/rtc/`
- Scripts: `docker/rtc.sh`, `docker/lib/rtc-runner.sh`; summary:
  `.github/workflows/summarise/rtc.sh`


## 3. Package Phase

The package phase produces all distributable artifacts. It runs after tests
pass. The set of artifacts produced varies by branch:

| Branch / ref | Artifacts produced |
|---|---|
| Pull requests | Minimal: binary for the pushed architecture only |
| Regular branches | Binaries + containers for x86_64 |
| `main` / `test` | Full set including distro packages and all CPU variants |
| Release tags (`v*`) | Full set, identical to `main` |
| `test` branch only | Post-package install checks (deb and rpm) |


#### rustdoc (`docs`)

Builds the Rust API documentation with `cargo doc`. Runs on `release` profile,
`all` features, `nightly`, `x86_64-v1`.

- Bake target: `docs`
- Output: `/usr/src/tuwunel/target/<triple>/doc/`

#### mdBook (`book`)

CI builds this site with [mdBook](https://rust-lang.github.io/mdBook/) on
`x86_64-v1` using the `release` profile and the `stable` toolchain.

- Bake target: `book`
- Output: `/book/`

#### Static Binaries (`binary`)

Compiles statically linked binaries for all supported targets. Packaged as
release assets on GitHub.

- Bake targets: `install` (dynamic), `static` (static), `oci`, `docker`
- CPU variants: `x86_64-v1`, `x86_64-v2`, `x86_64-v3`, `x86_64-v4`, `aarch64-v8`
  (full set on main/test/release; reduced set on other branches)

#### Container Images (`container`)

Builds OCI and Docker images for `docker` and `oci` container formats.

- Bake targets: `docker`, `oci`
- Output: images pushed in the publish phase to GHCR and Docker Hub

#### Distro Packages (`distro`)

Builds `.deb`, `.rpm`, and Nix packages. Only on `main`, `test`, and release
tags.

- Dockerfiles: `docker/Dockerfile.cargo.deb`, `docker/Dockerfile.cargo.rpm`

#### Post-package Checks (`checks`)

Installs the built `.deb` and `.rpm` into a clean environment and verifies the
package installs and the binary runs. Only on the `test` branch, where the most
thorough validation is desired.

- Bake targets: `deb-install`, `rpm-install`


## 4. Publish Phase

CI pushes container images and manifests to external registries and deploys
documentation to GitHub Pages only in this phase, on `main` and release tags.

On version tags, `publish` and `release` run independently after packaging.
Images and documentation can go live while `release` is still computing
checksums and attesting the assets. The GitHub release stays a draft until
the maintainer signs `SHA256SUMS` and publishes the release by hand.


#### GitHub Pages (`documents`)

The `documents` job deploys the mdBook site and rustdoc to GitHub Pages.
To skip deployment for a release, include `-draft` anywhere in the tag name.
Leaving the GitHub release in draft status does not prevent deployment.

#### Container Registries (`containers`)

The `containers` job pushes images to both registries in parallel, even for
tags containing `-draft`.

- **GitHub Container Registry** (`ghcr.io/matrix-construct/tuwunel`)
- **Docker Hub** (`docker.io`)

Bake compresses images with zstd at level `11` by default. Each image tag
combines the branch or tag name with the build profile, feature set and
system target.

#### Manifest Bundles (`bundles` / `delivery`)

Once all image pushes succeed, `bundles` groups images for different
architectures under a single tag. The `delivery` job pushes the manifest
lists to both registries. It requires `bundles` to succeed and waits for
`documents` to finish. A failed Pages deployment blocks delivery. A skipped
deployment does not.

`bundles` saves the digest of each pushed default image on the runner, keyed
by registry and architecture. `delivery` builds the lists from those saved
digests, so a retry of `delivery` rebuilds them without rerunning `bundles`.
It checks that both registries' lists would contain exactly the expected
images before it pushes either one. A rerun of a `main` push whose commit is
no longer the head of `main` pushes its list under the commit SHA instead and
leaves the rolling `main` tag to the newer run.

| Manifest tag | Applied to |
|---|---|
| `main` | `main` branch pushes |
| Release tag name | Every release tag, including tags containing `-draft` |
| `preview` | Every release tag without `-draft`, including `-rc`, `-pre` and final releases |
| `latest` | Final release tags (no `-draft`, `-pre` or `-rc` in the name) |

#### Image Attestations (`attestations`)

The `attestations` job runs on `main` and release tags once `containers`
succeeds, and waits for `delivery` to finish. It signs one attestation that
covers every pushed image and both manifest lists, using the digests that
`containers` uploaded and `delivery` resolved. A missing digest fails the job.
If `delivery` fails or is skipped, as after a failed Pages deployment, the
attestation covers the images without the lists.

GitHub stores the attestations. When `delivery` succeeds, the job also signs one
for the Docker Hub manifest list alone and pushes it to Docker Hub, for tools
that only look in the registry. It pushes none to `ghcr.io`, where every
attestation would show up as another tag on the package page.

If this job fails, the images are already public and may not be attested. Rerun
the job to sign them. A rerun pushes no images and moves no tags.
