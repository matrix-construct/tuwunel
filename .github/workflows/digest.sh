#!/bin/bash
#
# Carry image digests from Containers to the jobs that list and sign them
# (publish.yml).
#
#   digest.sh push        validate both lists and push them for Delivery
#   digest.sh lists       the manifest lists Delivery pushed for this ref
#   digest.sh subjects    every image and list this run pushed, for signing
#
# A digest that is missing or does not resolve fails the step; attesting a
# guess is worse than attesting nothing.
#
set -euo pipefail

# From the step's env: block.
: "${ghcr_repo:?}"
: "${docker_repo:?}"

ghcr_name="ghcr.io/${ghcr_repo}"
docker_name="docker.io/${docker_repo}"

checked() {
	local what="$1"
	local digest="$2"

	if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
		echo "::error::No digest for ${what}: ${digest}" >&2
		return 1
	fi

	echo "$digest"
}

digest_of() {
	local ref="$1"
	local digest

	digest="$(docker buildx imagetools inspect "$ref" --format '{{println .Manifest.Digest}}')" || return 1
	checked "$ref" "$digest"
}

push() {
	local LC_ALL=C    # Target name order puts x86_64-v1 before x86_64-v3.
	local name registry target digest variants

	: "${ref_name:?}"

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
	local tags=("${ref_name:?}")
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

		echo "${registry}_digest=${want}" >> "$GITHUB_OUTPUT"
	done
}

subjects() {
	local leg registry digest
	local rows=()
	local -A names=(
		[ghcr_io]="$ghcr_name"
		[docker_io]="$docker_name"
	)

	# Each Containers leg left digest-<registry>-<variant>/digest.
	for leg in "${digest_dir:?}"/digest-*; do
		registry="${leg##*/digest-}"
		registry="${registry%%-*}"

		digest="$(checked "$leg" "$(<"$leg/digest")")"

		echo "${leg##*/digest-} ${digest}"
		rows+=("${digest#sha256:}  ${names[$registry]}")
	done

	# One signature covers them all, so an image left out of it would go
	# unnoticed.
	if (( ${#rows[@]} != ${job_total:?} )); then
		echo "::error::${#rows[@]} image digests from ${job_total} Containers legs"
		exit 1
	fi

	# Without Delivery the images are public but there are no lists.
	if [[ "${delivery:?}" == success ]]; then
		digest="$(checked "the ghcr_io list" "${ghcr_digest:-}")"
		rows+=("${digest#sha256:}  ${ghcr_name}")

		digest="$(checked "the docker_io list" "${docker_digest:-}")"
		rows+=("${digest#sha256:}  ${docker_name}")
	fi

	printf '%s\n' "${rows[@]}" > "$RUNNER_TEMP/SUBJECTS"
}

case "${1:-}" in
push)      push ;;
lists)     lists ;;
subjects)  subjects ;;
*)
	echo "usage: $0 push|lists|subjects" >&2
	exit 2
	;;
esac
