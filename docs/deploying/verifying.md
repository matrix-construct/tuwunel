# Verifying Releases

Use this page to check that a Tuwunel download is the one the project
published and that nobody changed it on the way to you. Each part of a release
can be checked:

| What | Signed with | Since |
|------|-------------|-------|
| Release tags | Jason Volk's OpenPGP key | 2.1.0 |
| `SHA256SUMS` over every release file | Tuwunel release key | 2.1.0 |
| Release files and container images | GitHub artifact attestations | releases after 2.1.0 |
| The apt repository | Tuwunel release key | every version it serves |

## Keys

The Tuwunel release key signs `SHA256SUMS` and the
[apt repository](debian.md). Fetch it from
<https://apt.tuwunel.chat/tuwunel-release-key.asc> and check the fingerprint:

```
676A 7C65 B046 1DC2 4DB7  92A3 56FF 52E2 711A 8833
```

The release key is certified by Jason Volk's key, which signs the release tags
and commits. Fetch it from <https://github.com/jevolk.gpg>; its fingerprint is:

```
38FD F2FE D462 B125 9149  EAEF 7A1D 14FC 2B28 C551
```

`gpg --show-keys <file>` prints the fingerprint of a downloaded key before you
import it.

## Release files

Download the files you want into an empty directory. In that directory,
set `tag` to the release tag and check the signature and the files:

```bash
tag=vX.Y.Z
base="https://github.com/matrix-construct/tuwunel/releases/download/$tag"
(
    set -eo pipefail
    curl -fsSLO "$base/SHA256SUMS"
    curl -fsSLO "$base/SHA256SUMS.asc"
    curl -fsSL https://apt.tuwunel.chat/tuwunel-release-key.asc | gpg --import
    gpg --verify SHA256SUMS.asc SHA256SUMS
    for file in *; do
        case "$file" in SHA256SUMS|SHA256SUMS.asc) continue ;; esac
        sha256sum -- "$file" | grep -Fxf SHA256SUMS || { echo "$file: FAILED"; exit 1; }
    done
)
```

`gpg --verify` should report a good signature from "Tuwunel Release Signing
Key" made by the key above. If it reports a bad signature, do not use the
files. The check stops if a name or checksum does not match `SHA256SUMS`.

## Attestations

An attestation is a signed record, made through Sigstore with the build
workflow's GitHub identity, of which repository, workflow, tag and commit
produced a file. Releases after 2.1.0 carry one for every release file and
every container image. Three things have none: `SHA256SUMS`, `SHA256SUMS.asc`
and the source archives GitHub generates for the tag. For source, clone the
repository and check the [signed tag](#tags) instead.

If a release's attestation step fails, the release can still be published with
some or all attestations missing. `SHA256SUMS` and its signature cover its files
either way, so the [release files](#release-files) check always applies.

Check an attestation with the [GitHub CLI](https://cli.github.com/). The same
file or image can also carry attestations from builds of other branches and
tags, so require the release's workflow, tag and commit. Set `tag` to the tag
of a release after 2.1.0. For a release file, also set `file` to the path of the
downloaded file. Then look up the commit the tag points to:

```sh
commit=$(git ls-remote https://github.com/matrix-construct/tuwunel "refs/tags/$tag^{}" | cut -f1)
```

If you cloned the repository and verified the tag as in [Tags](#tags),
`git -C tuwunel rev-parse "$tag^{commit}"` gives the same commit from the
signed tag. Then run the command for what you downloaded: the first for a
release file, the second for the image on GitHub Container Registry, the third
for the image on Docker Hub. A command that ends with an error has not verified
the file or image, so do not use it:

```sh
gh attestation verify "$file" --repo matrix-construct/tuwunel \
    --signer-workflow matrix-construct/tuwunel/.github/workflows/main.yml \
    --source-ref "refs/tags/$tag" --source-digest "${commit:?}"
gh attestation verify "oci://ghcr.io/matrix-construct/tuwunel:$tag" --repo matrix-construct/tuwunel \
    --signer-workflow matrix-construct/tuwunel/.github/workflows/publish.yml \
    --source-ref "refs/tags/$tag" --source-digest "${commit:?}"
gh attestation verify "oci://docker.io/jevolk/tuwunel:$tag" --repo matrix-construct/tuwunel \
    --signer-workflow matrix-construct/tuwunel/.github/workflows/publish.yml \
    --source-ref "refs/tags/$tag" --source-digest "${commit:?}"
```

`${commit:?}` stops the command when `commit` is empty, as it is for a tag that
does not exist. Without it, `gh` reads an empty `--source-digest` as no
requirement and checks less than you asked for.

The three commands read the attestations from GitHub, which stores them. Some
tools look in the container registry (the service you download the image from)
instead. `gh attestation verify` does this when you add `--bundle-from-oci`.
For releases after 2.1.1, such a tool finds an attestation only on Docker Hub,
and only for the multi-platform image that a tag like `vX.Y.Z` names. For any
other image, leave out `--bundle-from-oci` so that `gh` reads from GitHub.

Tuwunel is built on self-hosted runners, so `--deny-self-hosted-runners`
rejects these attestations. An attestation records where a file was built. It
does not show that the build machine was uncompromised.

## Tags

Release tags from 2.1.0 on are signed, and GitHub shows them as Verified. To
check one on your own machine, import Jason Volk's key, clone the repository
and verify the tag. `git tag -v` should report a good signature from that
key:

```sh
curl -fsSL https://github.com/jevolk.gpg | gpg --import
git clone https://github.com/matrix-construct/tuwunel
git -C tuwunel tag -v "$tag"
```
