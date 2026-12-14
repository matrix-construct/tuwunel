#!/bin/bash
#
# Resolve the digests the image attestations sign (publish.yml).
#
#   digest.sh image    the variant image one Containers leg pushed
#   digest.sh lists    the manifest lists Delivery pushed for this ref
#
# Each writes step outputs for actions/attest: the image name without a tag,
# and the sha256 digest it resolved to. A tag that does not resolve fails the
# step; attesting a guess is worse than attesting nothing.
#
set -euo pipefail

# From the step's env: block.
: "${ghcr_repo:?}"
: "${docker_repo:?}"
: "${ref_name:?}"

ghcr_name="ghcr.io/${ghcr_repo}"
docker_name="docker.io/${docker_repo}"

digest_of() {
	local ref="$1"
	local digest

	digest="$(docker buildx imagetools inspect "$ref" --format '{{.Manifest.Digest}}')"
	if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
		echo "::error::No digest for ${ref}: ${digest}" >&2
		return 1
	fi

	echo "$digest"
}

image() {
	local name tag digest

	# The Containers leg this one mirrors, from the matrix.
	: "${registry:?}"
	: "${cargo_profile:?}"
	: "${feat_set:?}"
	: "${sys_target:?}"

	case "$registry" in
	ghcr_io)    name="$ghcr_name" ;;
	docker_io)  name="$docker_name" ;;
	*)
		echo "::error::Unknown registry ${registry}"
		exit 1
		;;
	esac

	# The tag docker/bake.hcl gives each variant it pushes.
	tag="${ref_name}-${cargo_profile}-${feat_set}-${sys_target}"
	digest="$(<"${digest_file:?}")"
	[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]

	echo "${name}:${tag} ${digest}"
	{
		echo "name=${name}"
		echo "digest=${digest}"
	} >> "$GITHUB_OUTPUT"
}

lists() {
	local tags=("$ref_name")
	local -A names=(
		[ghcr]="$ghcr_name"
		[docker]="$docker_name"
	)
	local registry name tag digest want

	# The same tags Delivery pushed: :preview for every release tag but a
	# draft, :latest only for a final release.
	case "$GITHUB_REF" in
	refs/tags/v*-draft*)                   ;;
	refs/tags/v*-pre* | refs/tags/v*-rc*)  tags+=(preview) ;;
	refs/tags/v*)                          tags+=(preview latest) ;;
	esac

	# Bundles builds every list from the same variants, so all of a ref's
	# tags name one digest. One attestation per registry covers them, but
	# only if that holds; say so loudly if it ever stops holding.
	for registry in ghcr docker; do
		name="${names[$registry]}"
		want=""

		for tag in "${tags[@]}"; do
			digest="$(digest_of "${name}:${tag}")"
			echo "${name}:${tag} ${digest}"

			if [[ -n "$want" && "$digest" != "$want" ]]; then
				echo "::error::${name}:${tag} is ${digest}, but :${ref_name} is ${want}"
				exit 1
			fi

			want="$digest"
		done

		{
			echo "${registry}_name=${name}"
			echo "${registry}_digest=${want}"
		} >> "$GITHUB_OUTPUT"
	done
}

case "${1:-}" in
image)  image ;;
lists)  lists ;;
*)
	echo "usage: $0 image|lists" >&2
	exit 2
	;;
esac
