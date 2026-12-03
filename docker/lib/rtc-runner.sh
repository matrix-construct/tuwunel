#!/bin/bash
set -eo pipefail

# MatrixRTC calls through tuwunel's own LiveKit tokens (MSC4195), in a real
# client.
#
# Stands up LiveKit and tuwunel on a private network, then runs the rtc
# tester (docker/Dockerfile.rtc): two browser contexts log in to Cinny, whose
# build embeds Element Call, and make video calls to each other.
# The specs check what each client shows and what LiveKit itself reports. No
# lk-jwt-service runs: LiveKit holds only tuwunel's key pair, so every session
# in a call joined with a token tuwunel issued.
#
# tuwunel serves TLS under its server name, because a client discovers the
# homeserver from the user ID over https. The certificate is the complement
# test certificate, which names hs1; the browser does not verify it. The
# network is internal: no request leaves it.

# Pinned image (explicit version, never a floating tag).
LIVEKIT_IMAGE="${LIVEKIT_IMAGE:-livekit/livekit-server:v1.13.11}"

# Static test values. LiveKit wants a secret of at least 32 characters.
SERVER_NAME="hs1"
LIVEKIT_API_KEY="tuwunel-rtc-key"
LIVEKIT_API_SECRET="tuwunel-rtc-secret-5d0c9e2a7f41b8e3"
REGISTRATION_SHARED_SECRET="tuwunel-rtc-shared-secret"

# Matrix cell -> image names. The defaults mirror docker/rtc.sh, so the names
# match what `docker buildx bake` produced for rtc-testee and
# rtc-tester.
cargo_profile="${cargo_profile:-test}"
feat_set="${feat_set:-all}"
rust_toolchain="${rust_toolchain:-nightly}"
rust_target="${rust_target:-x86_64-unknown-linux-gnu}"
sys_name="${sys_name:-debian}"
sys_target="${sys_target:-x86_64-v1-linux-gnu}"
sys_version="${sys_version:-testing-slim}"

cell="${cargo_profile}--${rust_toolchain}--${rust_target}--${feat_set}--${sys_name}--${sys_version}--${sys_target}"
testee_image="${RTC_TESTEE_IMAGE:-rtc-testee--${cell}}"
tester_image="${RTC_TESTER_IMAGE:-rtc-tester--${sys_name}--${sys_version}--${sys_target}}"

results_dir="${results_dir:-tests/rtc}"
results="$results_dir/results.jsonl"
logs_dir="$results_dir/logs"

# The certificate tuwunel serves, from the checkout.
tls_dir="$(cd "$(dirname "$0")/../.." && pwd)/nix/pkgs/complement"

# Run-id: unique per runner registration, stable across a re-run on the same
# registration, so the prior attempt's resources self-reclaim.
run_seed="${RUNNER_NAME:-local-$$}"
run_id=$(printf '%s' "${run_seed}-rtc" | sha1sum | cut -c1-12)
prefix="${RTC_NAME_PREFIX:-rtc}"

net="${prefix}-net-${run_id}"          # the private network
lk="${prefix}-livekit-${run_id}"       # the LiveKit SFU
hs="${prefix}-tuwunel-${run_id}"       # tuwunel, the system under test
tester="${prefix}-tester-${run_id}"    # Playwright and the client build

# Addresses as seen from inside the network. LiveKit's URL is the one clients
# are given and the one tuwunel calls LiveKit's API at, so both must resolve it.
livekit_url="ws://livekit:7880"
webhook_url="http://${SERVER_NAME}:8008/_tuwunel/livekit/webhook"

###############################################################################
# Helpers
###############################################################################

log()  { printf '\033[1;36m[rtc]\033[0m %s\n' "$*"; }
fail() { printf '\033[1;41;37mERROR\033[0m %s\n' "$*" >&2; exit 1; }

capture_logs() {
	mkdir -p "$logs_dir"
	docker logs "$hs" >"$logs_dir/tuwunel.log" 2>&1 || true
	docker logs "$lk" >"$logs_dir/livekit.log" 2>&1 || true
	docker logs "$tester" >"$logs_dir/playwright.log" 2>&1 || true
	docker cp "$tester:/rtc/out/test-results" "$logs_dir/" >/dev/null 2>&1 || true
}

teardown() {
	docker rm -f "$tester" "$hs" "$lk" >/dev/null 2>&1 || true
	docker network rm "$net" >/dev/null 2>&1 || true
}

on_exit() {
	capture_logs
	teardown
	exit "$1"
}

# wait_for_log WHAT CONTAINER PATTERN
#
# Waits up to a minute for a line matching PATTERN in a container's log, and
# fails early if the container exits first.
wait_for_log() {
	local deadline=$((SECONDS + 60))

	until docker logs "$2" 2>&1 | grep -q -E "$3"; do
		if [ "$(docker inspect -f '{{.State.Running}}' "$2" 2>/dev/null)" != true ]; then
			fail "$1 exited: $(docker logs --tail 20 "$2" 2>&1)"
		fi

		if [ "$SECONDS" -ge "$deadline" ]; then
			fail "$1 not ready"
		fi

		sleep 1
	done
}

# to_rows < results.json
#
# Reduces Playwright's JSON report to one deterministic row per test, the shape
# the committed baseline and the summary board read: the spec file's stem as
# the check, the test's title as the name.
to_rows() {
	jq -c '
		[.. | objects | select(has("tests") and has("title") and has("file"))]
		| map({
			check: (.file | split("/") | last | sub("\\.spec\\.ts$"; "")),
			name: .title,
			outcome: ([.tests[].status]
				| if   any(. == "unexpected") then "fail"
				  elif any(. == "flaky")      then "flaky"
				  elif any(. == "expected")   then "pass"
				  else                             "skip"
				  end)
		  })
		| unique_by([.check, .name]) | sort_by([.check, .name])[]
	'
}

###############################################################################
# Setup
###############################################################################

mkdir -p "$results_dir"
rm -rf "$logs_dir"
: >"$results"

# Pre-reclaim any prior attempt on this registration.
teardown
trap 'on_exit $?' EXIT
trap 'fail "interrupted"' INT

docker pull -q "$LIVEKIT_IMAGE" >/dev/null || true
docker network create --internal "$net" >/dev/null

log "starting LiveKit ($LIVEKIT_IMAGE)"
docker run -d --name "$lk" --network "$net" --network-alias livekit \
	-e LIVEKIT_CONFIG="$(cat <<-YAML
		port: 7880
		bind_addresses: ["0.0.0.0"]
		rtc:
		  tcp_port: 7881
		  port_range_start: 50000
		  port_range_end: 50100
		  use_external_ip: false
		keys:
		  ${LIVEKIT_API_KEY}: ${LIVEKIT_API_SECRET}
		webhook:
		  api_key: ${LIVEKIT_API_KEY}
		  urls:
		    - ${webhook_url}
		logging:
		  level: info
	YAML
	)" \
	"$LIVEKIT_IMAGE" >/dev/null

log "starting tuwunel ($testee_image)"
docker run -d --name "$hs" --network "$net" --network-alias "$SERVER_NAME" \
	--tmpfs /database \
	-v "$tls_dir/certificate.crt:/tls/certificate.crt:ro" \
	-v "$tls_dir/private_key.key:/tls/private_key.key:ro" \
	--entrypoint tuwunel \
	"$testee_image" \
	-Oserver_name="\"$SERVER_NAME\"" \
	-Odatabase_path='"/database"' \
	-Oaddress='"0.0.0.0"' \
	-Oport='[443, 8008]' \
	-Otls.certs='"/tls/certificate.crt"' \
	-Otls.key='"/tls/private_key.key"' \
	-Otls.dual_protocol=true \
	-Oallow_federation=false \
	-Ocreate_admin_room=false \
	-Oregistration_shared_secret="\"$REGISTRATION_SHARED_SECRET\"" \
	-Owell_known.client="\"https://$SERVER_NAME\"" \
	-Olivekit.url="\"$livekit_url\"" \
	-Olivekit.api_key="\"$LIVEKIT_API_KEY\"" \
	-Olivekit.api_secret="\"$LIVEKIT_API_SECRET\"" \
	>/dev/null

wait_for_log "LiveKit" "$lk" 'starting LiveKit server'
wait_for_log "tuwunel" "$hs" 'Listening on'

###############################################################################
# Test
###############################################################################

log "running the rtc tester ($tester_image)"
docker run -d --name "$tester" --network "$net" \
	-e SERVER_NAME="$SERVER_NAME" \
	-e HOMESERVER_URL="http://$SERVER_NAME:8008" \
	-e LIVEKIT_URL="$livekit_url" \
	-e LIVEKIT_API_KEY="$LIVEKIT_API_KEY" \
	-e LIVEKIT_API_SECRET="$LIVEKIT_API_SECRET" \
	-e REGISTRATION_SHARED_SECRET="$REGISTRATION_SHARED_SECRET" \
	-e RTC_RETRIES="${playwright_retries:-0}" \
	"$tester_image" >/dev/null

docker logs -f "$tester" || true
rc=$(docker wait "$tester")

docker cp "$tester:/rtc/out/results.json" "$results_dir/results.json" >/dev/null 2>&1 || true
if [ ! -s "$results_dir/results.json" ]; then
	fail "the tester wrote no report (exit $rc)"
fi

to_rows <"$results_dir/results.json" >"$results"
mkdir -p "$logs_dir"
mv "$results_dir/results.json" "$logs_dir/playwright.json"

if [ "$rc" != 0 ]; then
	fail "the tester exited $rc"
fi

log "accepted"
