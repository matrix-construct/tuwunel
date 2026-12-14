#!/bin/bash
#
# Resolve the digests the image attestations sign (publish.yml).
#
#   digest.sh image    the variant image one Containers leg pushed
#   digest.sh push     validate both lists and push them for Delivery
#   digest.sh lists    the manifest lists Delivery pushed for this ref
#
# image and lists write outputs for actions/attest: the image name without a tag,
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

	digest="$(docker buildx imagetools inspect "$ref" --format '{{println .Manifest.Digest}}')" || return 1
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

push() {
	local LC_ALL=C    # Target name order puts x86_64-v1 before x86_64-v3.
	local name registry target digest variants

	cd "$HOME/.docker/bundles/$GITHUB_REPOSITORY/$GITHUB_RUN_ID"
	DOCKER_CONFIG="$(mktemp -d "$RUNNER_TEMP/manifests.XXXXXXXX")"
	export DOCKER_CONFIG
	ln -s "$HOME/.docker/config.json" "$DOCKER_CONFIG/"

	for name in "$ghcr_name" "$docker_name"; do
		registry="${name%%/*}"
		variants=()
		for target in "$registry"/*; do
			[[ -f "ghcr.io/${target#*/}" && -f "docker.io/${target#*/}" ]]
			digest="$(<"$target")"
			[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
			variants+=("$digest")
		done

		# Bundles has one leg per registry for each included target.
		(( ${#variants[@]} * 2 == ${job_total:?} ))
		printf '%s\n' "${variants[@]}" > "$DOCKER_CONFIG/$registry"
		docker buildx imagetools create --dry-run "${variants[@]/#/${name}@}" \
		| jq -e --args '[.manifests[].digest] == $ARGS.positional' "${variants[@]}" > /dev/null
	done

	# On main the branch tag itself is the rolling alias.
	if [[ $GITHUB_REF == refs/heads/main && $GITHUB_RUN_ATTEMPT -gt 1 ]]; then
		local head
		head="$(curl -fsS -H "Authorization: Bearer ${GH_TOKEN:?}" \
			"$GITHUB_API_URL/repos/$GITHUB_REPOSITORY/git/ref/heads/main" \
			| jq -er '.object.sha')"

		if [[ $head != "$GITHUB_SHA" ]]; then
			echo "main advanced to $head. Leaving rolling aliases to the newer run."
			ref_name="$GITHUB_SHA"
			echo "list_ref=$ref_name" >> "$GITHUB_ENV"
		fi
	fi

	for name in "$ghcr_name" "$docker_name"; do
		registry="${name%%/*}"
		mapfile -t variants < "$DOCKER_CONFIG/$registry"
		docker buildx imagetools create -t "${name}:${ref_name}" "${variants[@]/#/${name}@}"
		digest="$(digest_of "${name}:${ref_name}")"
		docker buildx imagetools inspect --raw "${name}@${digest}" \
		| jq -e --args '[.manifests[].digest] == $ARGS.positional' "${variants[@]}" > /dev/null
		echo "$digest" > "$RUNNER_TEMP/$registry"
	done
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

	# Delivery promotes one list to its aliases, so all of a ref's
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
push)   push ;;
lists)  lists ;;
*)
	echo "usage: $0 image|push|lists" >&2
	exit 2
	;;
esac
