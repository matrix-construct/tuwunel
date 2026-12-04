#!/bin/bash
set -eo pipefail

track_name="Complement Interoperability"
results="tests/complement/interop/results.jsonl"
#metrics_tar="tests/complement/interop/runtime_metrics.tar.zst"

# Diff against the homogeneous Complement board so known tuwunel failures render
# orange (a shared gap) rather than red (an interop regression), and render the
# grid over that board's full test list so the two line up square-for-square.
# logs_jsonl drives the peer-homeserver detection that blacks out non-federation
# tests.
baseline="tests/complement/results.jsonl"
logs_jsonl="tests/complement/interop/logs.jsonl"
render_over_baseline=1

# Mark progressed cells with a green crossed box to set the interop board apart
# from the homogeneous boards' green check.
adv_cell="❎"

# Known peer-side false positives, scored orange (accounted-for) not red
# (regression). These media tests exercise the legacy unauthenticated
# /_matrix/media/v3 path over federation; the Synapse peer removed it per MSC3916
# and 404s its own endpoint, while tuwunel serves the authenticated v1 path
# correctly. The failure is the peer's deprecation, not a tuwunel regression.
interop_fp_regress="TestMediaFilenames|TestRemotePngThumbnail"

# Committed expectations: the tests whose verdict against this board's peer
# reliably differs from the homogeneous one, as results.jsonl rows, one file per
# direction (the inverse driver names its own). Each listed id's status replaces
# the baseline's, so a known interop failure renders orange and a known interop
# pass plain green, and only a departure from either reaches the diff.
interop_expect="${interop_expect:-tests/complement/interop/expected-forward.jsonl}"

# shellcheck source=./complement.sh
. "$(dirname "$0")/complement.sh"

# The baseline is the homogeneous one with the expectations laid over it. An
# expectation the homogeneous verdict has caught up with says nothing more, so
# it is named as a job-log warning for pruning rather than left to linger.
snapshot_baseline() {
	git show "HEAD:$baseline" 2>/dev/null | classify /dev/stdin > "$prev" || :

	local exp; exp=$(mktemp)
	git show "HEAD:$interop_expect" 2>/dev/null | classify /dev/stdin > "$exp" || :
	if test -s "$exp"; then
		awk -F'\t' 'NR == FNR { e[$2] = $1; next } e[$2] == $1 { print $2 }' \
			"$exp" "$prev" \
			| sed 's/^/::warning::interop expectation now matches the homogeneous baseline: /' >&2
		awk -F'\t' 'NR == FNR { e[$2] = $0; next } !($2 in e) { print }
		             END { for (t in e) print e[t] }' "$exp" "$prev" \
			| sort -t $'\t' -k2,2 > "$exp.prev" && mv "$exp.prev" "$prev"
	fi
	rm -f "$exp"
}

summarise_main "$@"
