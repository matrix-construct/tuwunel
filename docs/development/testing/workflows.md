# GitHub Workflows

All workflow files live in `.github/workflows/`. Their role is described in the
workflows README: they are a "thin client" that drives the Docker builder in
`docker/`. Control flow and GitHub integration live here; the actual build and
test logic lives in `bake.hcl`.

## Workflow overview

| File | Type | Purpose |
|---|---|---|
| `main.yml` | Push/PR trigger | Orchestrator; initializes and calls all others |
| `lint.yml` | `workflow_call` | Lint phase: fmt, typos, audit, lychee, check, clippy |
| `test.yml` | `workflow_call` | Test phase: all test jobs |
| `bake.yml` | `workflow_call` | Bake executor: runs `docker/bake.sh` and extracts artifacts |
| `package.yml` | `workflow_call` | Package phase: docs, book, binaries, containers, distro |
| `publish.yml` | `workflow_call` | Publish phase: GitHub Pages, GHCR, Docker Hub |
| `nix.yml` | Tag + dispatch | Publishes flake outputs to the [Nix binary cache](../nix.md) |
| `autocopr.yml` | Cron + dispatch | Daily RPM spec auto-update |

---

## `main.yml` — Orchestrator

**Triggers**: push (all branches and `v*` tags), pull_request, workflow_dispatch.

**Concurrency**: One run per `workflow + ref` combination. In-progress runs are
not cancelled — they run to completion.

### `init` job

The `init` job prepares the build and creates a draft for version tags.

1. It creates a BuildKit builder for the current GitHub actor if one does
   not already exist. Storage limits depend on the runner pool.

   | Runner | Reserved space | Maximum used space |
   |---|---|---|
   | `het` | `60GB` | `250GB` |
   | `aws` | `12GB` | `32GB` |
   | `ec2` | `120GB` | `1000GB` |
   | `gcp` | `20GB` | `100GB` |

2. It passes settings to downstream jobs through outputs such as these.

   | Purpose | Outputs |
   |---|---|
   | Build matrix | `cargo_profiles`, `feat_sets`, `rust_toolchains`, `rust_targets`, `sys_targets` |
   | Phase switches | `enable_lint`, `enable_test`, `enable_package`, `enable_publish` |
   | Job switches | `enable_test_nix`, `enable_test_complement`, `enable_test_complement_debug`, `enable_package_distro`, `enable_package_checks` |
   | Ref classification | `is_release`, `is_main`, `is_test`, `is_pull`, `is_fat`, `is_dev` |
   | Pages and release upload URLs | `pages_url`, `release_url` |

   `is_fat` is true for `main`, `test` and release tags. These refs get the
   full build matrix, distro packages and multi-architecture runners.

3. For version tags, `init` creates a draft GitHub release on the `het`
   runner. Every release starts as a draft. If the tag contains `-rc` or
   `-pre`, `init` also marks the release as a pre-release.

### Input precedence

For each matrix dimension, `init` resolves inputs in priority order:

1. `workflow_dispatch` manual input
2. Repository variable (e.g. `vars.CARGO_PROFILES`)
3. Default value defined in `main.yml`

This lets repository administrators adjust the default CI matrix via GitHub
repository variables without editing workflow files.

### Downstream job calls

The `lint`, `test`, `package` and `publish` jobs call reusable workflows.
They pass along matrix settings and, where applicable, flags from `init`.
The diagram shows the main dependencies across refs.

On branches and pull requests, `scan` and `lint` can run in parallel after
`init`. The `test` job waits for `lint`. Packaging waits for all three jobs.
Version tags skip all three and go straight from `init` to `package`.

```
init → lint → test → package ─┬→ release
                              └→ publish
```

After packaging, `release` and `publish` run independently. Images and
documentation can go live while the GitHub release is still a draft.

- `release` runs only for version tags when `package` succeeds and `init`
  supplies a `release_url`. It computes checksums for the assets that
  `package` uploaded to the draft, attests the assets and uploads
  `SHA256SUMS` to the draft. `package` uploads its assets only to a draft
  release; both jobs stop if the release is not a draft.
- `publish` calls `publish.yml` to deploy documentation and push container
  images and manifests for `main` and version tags, and attests each image
  and manifest list.

The maintainer signs `SHA256SUMS` and publishes the GitHub release by hand.
