#!/bin/bash
#
# Release job (main.yml). Init creates every tag's release as a draft and the
# package jobs upload into it; this checksums what they uploaded. The
# maintainer then signs SHA256SUMS and publishes the draft.
#
#   release.sh sums      write SHA256SUMS from the release API's digests
#   release.sh upload    put asset_path on the draft for Package
#   release.sh upload    put SHA256SUMS on the draft if it changed
#
set -euo pipefail

# From the step's env: block.
: "${GH_TOKEN:?}"
: "${repo:?}"
: "${release_url:?}"    # Init's upload_url
: "${ref_name:?}"

api="https://api.github.com/repos/${repo}"
uploads="https://uploads.github.com/repos/${repo}"

assets="${RUNNER_TEMP}/assets.json"
sums="${RUNNER_TEMP}/SHA256SUMS"

# All we need from Init's upload_url is the release id:
#   https://uploads.github.com/repos/<repo>/releases/<id>/assets{?name,label}
release_id="${release_url#*/releases/}"
release_id="${release_id%%/*}"

case "$release_id" in
''|*[!0-9]*)
	echo "::error::No release id in ${release_url}"
	exit 1
	;;
esac

gh_api() {
	curl -fsSL \
		-H "Authorization: Bearer ${GH_TOKEN}" \
		-H "Accept: application/vnd.github+json" \
		"$@"
}

require_draft() {
	if ! gh_api --retry 3 "${api}/releases/${release_id}" \
	| jq -e '.draft == true' > /dev/null; then
		echo "::error::Cannot confirm release ${release_id} is a draft"
		exit 1
	fi
}

sums() {
	require_draft
	gh_api --retry 3 \
		"${api}/releases/${release_id}/assets?per_page=100" \
		> "$assets"

	# Refuse to checksum a release that is not what the package jobs left:
	# every asset finished uploading, non-empty, carries GitHub's sha256, and
	# is named for this tag. Our own files may be present from a rerun.
	jq -e --arg prefix "${ref_name}-" '
		def ours: . == "SHA256SUMS" or . == "SHA256SUMS.asc";

		length > 0 and length < 100
		and all(.[];
			.state == "uploaded"
			and .size > 0
			and ((.digest // "") | test("^sha256:[0-9a-f]{64}$"))
			and (.name | startswith($prefix) or ours)
		)
	' "$assets" > /dev/null

	# sha256sum's format, sorted by name, so `sha256sum -c` reads it as is
	# and the maintainer's copy, computed from the downloads, matches it byte
	# for byte.
	jq -r '
		.[]
		| select(.name != "SHA256SUMS" and .name != "SHA256SUMS.asc")
		| "\(.digest | ltrimstr("sha256:"))  \(.name)"
	' "$assets" \
	| LC_ALL=C sort -k 2 \
	> "$sums"

	cat "$sums"
}

upload() {
	local digest previous

	require_draft

	if [[ -n "${asset_path:-}" ]]; then
		gh_api -X POST \
			-H "Content-Type: ${asset_content_type:?}" \
			--data-binary "@${asset_path}" \
			"${uploads}/releases/${release_id}/assets?name=$(jq -Rr @uri <<< "${asset_name:?}")" \
			> /dev/null
		return
	fi

	# Preserve the maintainer's signature on an unchanged rerun.
	digest="$(sha256sum < "$sums")"
	previous="$(jq -r '.[] | select(.name == "SHA256SUMS") | .digest' "$assets")"
	if [[ "$previous" == "sha256:${digest%% *}" ]]; then
		return 0
	fi

	jq -r '
		.[]
		| select(.name == "SHA256SUMS" or .name == "SHA256SUMS.asc")
		| .id
	' "$assets" \
	| while read -r id; do
		gh_api -X DELETE "${api}/releases/assets/${id}"
	done

	gh_api -X POST \
		-H "Content-Type: text/plain" \
		--data-binary "@${sums}" \
		"${uploads}/releases/${release_id}/assets?name=SHA256SUMS" \
		> /dev/null
}

case "${1:-}" in
sums)    sums ;;
upload)  upload ;;
*)
	echo "usage: $0 sums|upload" >&2
	exit 2
	;;
esac
