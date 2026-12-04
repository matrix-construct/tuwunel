#!/bin/bash
#
# Summary board for the MAS provisioning smoke test.
#
# The runner (docker/lib/mas-runner.sh) writes one JSON row once the whole
# provisioning round trip passes. This turns that row into the same board the
# Complement, Playwright and policyserv jobs show: the tally and the grid of
# boxes, here a single box.
#
# No baseline is committed: the board expects the target to pass, so a failed
# run lists it in red below the board. The verdict itself still comes from the
# runner's exit code, not from here.

set -eo pipefail

# The shared board engine: the tally, the grid, the diff and summarise_main.
# shellcheck source=./grid.sh
. "$(dirname "${BASH_SOURCE[0]}")/grid.sh"

track_name="Matrix-Authentication-Service Provisioning Smoketest"
results="tests/mas/results.jsonl"


# classify FILE
#
# Turns each result row into the engine's "status<TAB>id" form. The id is the
# runner's target, for example:
#
#   accept	Target A
#
classify() {
	local file=$1

	jq -r '
		(
			if   .outcome == "pass" then "accept"
			elif .outcome == "fail" then "error"
			else                         "skip"
			end
		) as $status

		| "\($status)\tTarget \(.target)"
	' "$file" \
	| sort -t $'\t' -k2,2
}


# snapshot_baseline
#
# The expected result: the target passes. A failed run then diffs as a
# regression, the red line the other boards show for one.
snapshot_baseline() {
	printf '{"target":"A","outcome":"pass"}\n' | classify /dev/stdin > "$prev"
}


# snapshot_current
#
# The engine's version, plus removing the stand-in made below for a failed
# run: the engine's own exit trap only knows its own scratch files.
snapshot_current() {
	classify "$results" > "$curr"

	if test -n "${failed_results:-}"; then
		rm -f "$failed_results"
	fi
}


# The runner writes its row only after every step passes, so a failed run
# leaves none, and the engine would stop at "No results produced." Give it the
# target as failed instead, so the board shows the failure banner, a red box and
# the target as a regression.
if test ! -s "$results" && test "${execute_outcome:-success}" != "success"; then
	failed_results=$(mktemp)
	printf '{"target":"A","outcome":"fail"}\n' > "$failed_results"
	results=$failed_results
fi

summarise_main "$@"
