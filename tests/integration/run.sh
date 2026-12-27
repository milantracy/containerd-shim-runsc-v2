#!/usr/bin/env bash
# Copyright 2026 The gVisor Authors.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Integration suite: drives a shim through a private containerd with ctr and
# crictl. See tests/README.md.
#
#   sudo tests/integration/run.sh [--shim go|rust|PATH] [--containerd VER|main|all]
#                                 [--filter REGEX] [--debug] [--list]
# ("all" is the released versions, without main.)
set -uo pipefail

SHIM_ARG=go
VERSIONS=2.1.9
FILTER=.
DEBUG=0
LIST=0
TEST_TIMEOUT=${TEST_TIMEOUT:-180}
while [ $# -gt 0 ]; do
	case "$1" in
	--shim) SHIM_ARG="$2"; shift 2 ;;
	--containerd) VERSIONS="$2"; shift 2 ;;
	--filter) FILTER="$2"; shift 2 ;;
	--debug) DEBUG=1; shift ;;
	--list) LIST=1; shift ;;
	-h|--help) sed -n '19,21p' "$0"; exit 0 ;;
	*) echo "unknown argument $1" >&2; exit 2 ;;
	esac
done
[ "$VERSIONS" = all ] && VERSIONS="2.0.14 2.1.9 2.4.2"

HERE="$(cd "$(dirname "$0")" && pwd)"
CASES=("$HERE"/cases/*.sh)

list_tests() {
	local f
	for f in "${CASES[@]}"; do
		grep -o '^t_[a-z0-9_]*' "$f" | sed "s|^|$(basename "$f" .sh) |"
	done | awk -v re="$FILTER" '$2 ~ re || $1 ~ re'
}
if [ "$LIST" = 1 ]; then list_tests; exit 0; fi

INST=it
CTRD_VERSION=${VERSIONS%% *}
OUT=/nonexistent
# shellcheck source=../lib.sh
source "$HERE/../lib.sh"
require_root
for f in "$OPT/bin/runsc" "$OPT/bin/crictl" "$OPT/cni/bin/bridge"; do
	[ -x "$f" ] || die "$f missing; run tools/install-test-deps.sh first"
done
SHIM_PATH="$(resolve_shim "$SHIM_ARG")" || exit 1
export SHIM_PATH

overall=0
for CTRD_VERSION in $VERSIONS; do
	[ -x "$OPT/containerd-$CTRD_VERSION/containerd" ] || die "containerd $CTRD_VERSION not installed"
	OUT="$REPO/test-results/integration-$(basename "$SHIM_ARG")-$CTRD_VERSION-$(date +%Y%m%d-%H%M%S)"
	source "$HERE/../lib.sh" # recompute paths for this version
	mkdir -p "$OUT"
	{
		echo "shim: $SHIM_ARG ($SHIM_PATH)"
		echo "shim sha256: $(sha256sum "$SHIM_PATH" | cut -d' ' -f1)"
		echo "containerd: $("$CTRD_DIR/containerd" --version)"
		echo "runsc: $("$OPT/bin/runsc" --version | head -1)"
		echo "kernel: $(uname -r)"
		echo "date: $(date -u +%FT%TZ)"
	} >"$OUT/env.txt"
	cat "$OUT/env.txt"

	# Start from a clean instance.
	stop_containerd; kill_leftovers
	write_configs "$SHIM_PATH" "$DEBUG"
	start_containerd
	echo "pulling images..."
	pull_images || die "image pull failed (needs network)"
	export INST CTRD_VERSION OUT SHIM_PATH DEBUG

	pass=0 failn=0 skipn=0
	: >"$OUT/results.tsv"
	while read -r file name <&3; do
		TDIR="$OUT/t/$name"
		mkdir -p "$TDIR"
		: >"$TDIR/observed.txt"
		"$CTRD_DIR/ctr" -a "$SOCK" events >"$TDIR/events.raw" 2>/dev/null &
		evpid=$!
		sleep 0.2
		start=$SECONDS
		TDIR="$TDIR" timeout -k 10 "$TEST_TIMEOUT" bash -c '
			set -eEuo pipefail
			source "$1/../lib.sh"; source "$1/helpers.sh"; source "$1/cases/$2.sh"
			trap '\''echo "at line $LINENO: $BASH_COMMAND" >&2'\'' ERR
			"$3"' _ "$HERE" "$file" "$name" </dev/null >"$TDIR/output.log" 2>&1
		r=$?
		dur=$((SECONDS - start))
		sleep 0.5
		kill "$evpid" 2>/dev/null; wait "$evpid" 2>/dev/null
		python3 -I "$HERE/normalize_events.py" <"$TDIR/events.raw" >"$TDIR/events.norm"

		# containerd may have been left stopped by a failed restart test.
		ctr version >/dev/null 2>&1 || start_containerd
		# Every test must leave no shim or runsc process behind.
		cleanup_all
		leak=""
		for _ in $(seq 1 100); do
			[ -z "$(shim_pids_here)$(runsc_pids_here)" ] && break
			sleep 0.1
		done
		if [ -n "$(shim_pids_here)$(runsc_pids_here)" ]; then
			leak="leaked: shim pids [$(shim_pids_here | tr '\n' ' ')] runsc pids [$(runsc_pids_here | tr '\n' ' ')]"
			echo "$leak" >>"$TDIR/output.log"
			for p in $(shim_pids_here) $(runsc_pids_here); do kill -9 "$p" 2>/dev/null; done
		fi
		if [ "$r" = 0 ] && [ -z "$leak" ]; then status=PASS; pass=$((pass + 1))
		elif [ "$r" = 77 ]; then status=SKIP; skipn=$((skipn + 1))
		else
			status=FAIL; failn=$((failn + 1))
			[ "$r" = 124 ] && echo "timed out after ${TEST_TIMEOUT}s" >>"$TDIR/output.log"
		fi
		printf '%s\t%s\t%s\t%ss\n' "$status" "$file" "$name" "$dur" | tee -a "$OUT/results.tsv"
		if [ "$status" = FAIL ]; then sed 's/^/    /' "$TDIR/output.log" | tail -5; fi
	done 3< <(list_tests)

	# GO-BUGS 23: every sandbox the shim started must have been verified.
	# With --debug the shim logs any that was not; the Go shim has the bug.
	if [ "$(basename "$SHIM_PATH")" != containerd-shim-runsc-v1-go ] && [ -d "$OUT/logs/shim" ]; then
		if grep -rl "Cannot verify sandbox process" "$OUT/logs/shim" >"$OUT/unverified-sandboxes.txt"; then
			status=FAIL; failn=$((failn + 1))
			echo "Unverified sandboxes, in these shim logs:" >&2
			sed 's/^/  /' "$OUT/unverified-sandboxes.txt" >&2
		else
			status=PASS; pass=$((pass + 1))
		fi
		printf '%s\t%s\t%s\t%s\n' "$status" all sandbox_pin_check - | tee -a "$OUT/results.tsv"
	fi

	cleanup_all
	stop_containerd
	kill_leftovers
	echo "containerd $CTRD_VERSION: $pass passed, $failn failed, $skipn skipped. Results: $OUT"
	own_results
	[ "$failn" = 0 ] || overall=1
done
exit "$overall"
