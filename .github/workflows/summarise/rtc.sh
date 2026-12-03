#!/bin/bash
#
# Summary board for the MatrixRTC test.
#
# The runner (docker/lib/rtc-runner.sh) reduces Playwright's report to one
# JSON row per test. This turns those rows into the same board the Complement,
# Playwright and policyserv jobs show: the tally, the grid of boxes, and a diff
# of what changed against the committed baseline.
#
# The verdict itself still comes from the runner's exit code, not from here.

set -eo pipefail

# The shared board engine: the tally, the grid, the diff and summarise_main.
# shellcheck source=./grid.sh
. "$(dirname "${BASH_SOURCE[0]}")/grid.sh"

track_name="MatrixRTC (Cinny, Element Call, LiveKit)"
results="tests/rtc/results.jsonl"
baseline=$results


# classify FILE
#
# Turns each result row into the engine's "status<TAB>id" form. The id is the
# spec and the test's title, for example:
#
#   accept	cinny: a member answers a video call another member starts
#
classify() {
	local file=$1

	jq -r '
		(
			if   .outcome == "pass"  then "accept"
			elif .outcome == "fail"  then "error"
			elif .outcome == "flaky" then "flaky"
			else                          "skip"
			end
		) as $status

		| "\($status)\t\(.check): \(.name)"
	' "$file" \
	| sort -t $'\t' -k2,2
}


# snapshot_current
#
# The engine's version, plus removing the stand-in made below for a run with
# no rows: the engine's own exit trap only knows its own scratch files.
snapshot_current() {
	classify "$results" > "$curr"

	if test -n "${unrun_results:-}"; then
		rm -f "$unrun_results"
	fi
}


# A run that fails before the tester reports, for example when tuwunel never
# comes up, writes no rows at all, and the engine would stop at "No results
# produced." Give it the committed tests marked as not run instead, so the
# board still shows the failure banner and every test as skipped.
if test ! -s "$results" && test "${execute_outcome:-success}" != "success"; then
	unrun_results=$(mktemp)
	git show "HEAD:$baseline" 2>/dev/null \
	| jq -c '.outcome = "unrun"' > "$unrun_results" || :
	results=$unrun_results
fi

summarise_main "$@"
