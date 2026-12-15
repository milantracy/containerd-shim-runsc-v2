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

# Assertions and helpers for test cases. Each test runs in its own bash
# process with `set -euo pipefail`; TDIR is its results directory.
#
# Two kinds of checks:
#   assert_*   must hold for every correct shim (pass/fail).
#   record     writes an observation (an error text, a count) to
#              observed.txt. compare.sh diffs these between a Go run and a
#              Rust run, which is how "same behavior as Go" is checked.

fail() { echo "FAIL: $*" >&2; exit 1; }
skip() { echo "SKIP: $*" >&2; exit 77; }

assert_eq() { [ "$1" = "$2" ] || fail "${3:-value}: got '$1', want '$2'"; }
assert_contains() { case "$1" in *"$2"*) ;; *) fail "${3:-output}: '$1' does not contain '$2'" ;; esac; }
assert_ge() { [ "$1" -ge "$2" ] || fail "${3:-value}: got $1, want >= $2"; }

record() { local k="$1"; shift; printf '%s: %s\n' "$k" "$*" >>"$TDIR/observed.txt"; }

# rc CMD...: runs CMD, prints its exit code; output goes to the test log.
rc() { local r=0; "$@" >>"$TDIR/cmd.log" 2>&1 || r=$?; echo "$r"; }

# out CMD...: stdout+stderr of CMD, never failing.
out() { "$@" 2>&1 || true; }

# wait_for SECONDS CMD...: polls until CMD succeeds.
wait_for() {
	local t="$1"; shift
	local end=$((SECONDS + t))
	until "$@" >/dev/null 2>&1; do
		[ "$SECONDS" -lt "$end" ] || fail "timed out after ${t}s waiting for: $*"
		sleep 0.1
	done
}

task_status() { ctr task ls 2>/dev/null | awk -v id="$1" '$1 == id { print $3 }'; }
gone_or_stopped() { local s; s="$(task_status "$1")"; [ -z "$s" ] || [ "$s" = STOPPED ]; }
task_pid() { ctr task ls 2>/dev/null | awk -v id="$1" '$1 == id { print $2 }'; }
is_status() { [ "$(task_status "$1")" = "$2" ]; }

# is_go: the shim under test is the Go shim.
is_go() { [ "$(basename "$SHIM_PATH")" = containerd-shim-runsc-v1-go ]; }

# runsc_waits ID: how many `runsc wait ID` processes are running.
runsc_waits() { pgrep -fc -- " wait $1\$" || true; }
has_runsc_waits() { [ "$(runsc_waits "$1")" = "$2" ]; }
# state_logs DIR: how many `runsc state` runs left a --debug log in DIR.
state_logs() { find "$1" -name '*.state.txt' | wc -l; }

# task_delete_status ID: deletes a stopped task, prints its exit code (ctr
# only reports non-zero codes, as a warning).
task_delete_status() {
	local o code
	o="$(ctr task delete "$1" 2>&1)" || fail "task delete $1: $o"
	code="$(echo "$o" | sed -n 's/.*exit with non-zero exit code \([0-9]*\).*/\1/p')"
	echo "${code:-0}"
}

# Runs an interactive command under a pseudo-terminal.
with_pty() { script -qefc "$*" /dev/null; }

# CRI helpers. Pods get fixed names, so ids are the only random values.
pod_json() {
	local name="$1"
	cat <<EOF
{"metadata": {"name": "$name", "namespace": "shimtest", "uid": "uid-$name", "attempt": 0},
 "hostname": "$name", "log_directory": "$VAR_DIR/pods/$name",
 "linux": {"security_context": {"namespace_options": {"network": 0}}}}
EOF
}

# ctr_json NAME ARGV-JSON [EXTRA-JSON]
ctr_json() {
	local name="$1" cmd="$2" extra="${3:-}"
	cat <<EOF
{"metadata": {"name": "$name"}, "image": {"image": "$IMAGE"},
 "command": $cmd, "log_path": "$name.log", "linux": {}${extra:+, $extra}}
EOF
}

# run_pod NAME [RUNTIME]: prints the pod id.
run_pod() {
	pod_json "$1" >"$TDIR/pod-$1.json"
	crictl runp --runtime "${2:-runsc}" "$TDIR/pod-$1.json"
}

# run_ctr POD_ID POD_NAME NAME ARGV-JSON [EXTRA-JSON]: creates and starts,
# prints the container id.
run_ctr() {
	local pod="$1" podname="$2" name="$3"
	ctr_json "$name" "$4" "${5:-}" >"$TDIR/ctr-$name.json"
	local id
	id="$(crictl create "$pod" "$TDIR/ctr-$name.json" "$TDIR/pod-$podname.json")"
	crictl start "$id" >/dev/null
	echo "$id"
}

cri_state() { crictl inspect "$1" | jq -r .status.state; }
cri_exit_code() { crictl inspect "$1" | jq -r .status.exitCode; }
is_cri_state() { [ "$(cri_state "$1")" = "$2" ]; }
