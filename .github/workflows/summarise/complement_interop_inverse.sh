#!/bin/bash
# The inverse interop board (Synapse hs1 against tuwunel hs2): the forward
# board's driver over this direction's committed expectations.
interop_expect="tests/complement/interop/expected-inverse.jsonl" \
	exec "$(dirname "$0")/complement_interop.sh" "$@"
