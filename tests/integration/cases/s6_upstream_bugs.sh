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

# Reproducers for Go shim bugs reported upstream (docs/GO-BUGS.md). Each
# test passes when the shim behaves correctly, so a failure with the Go shim
# reproduces the bug.

# gVisor #18137: a task created with a terminal whose spec has
# process.terminal = false. runsc create then never connects to the console
# socket (runsc/sandbox/sandbox.go: it sends the pty master only when the
# spec asks for a terminal), and the Go shim waits in ReceiveMaster() with no
# deadline. A correct shim fails the create instead of hanging.
#
# `ctr run --config` takes the spec from the file, but `-t` still creates the
# task with a terminal, so plain ctr produces the mismatch.
t_console_terminal_mismatch() {
	local mnt="$TDIR/rootfs" limit=60
	mkdir -p "$mnt"
	ctr images mount "$IMAGE" "$mnt" >/dev/null
	ctr oci spec | jq --arg r "$mnt" '
		.root.path = $r | .root.readonly = true |
		.process.terminal = false | .process.args = ["sleep", "1000"] |
		.linux.cgroupsPath = "/'"$NS"'/tc-mismatch"' >"$TDIR/spec.json"

	local start=$SECONDS r
	r="$(rc timeout -k 5 "$limit" bash -c "$(declare -f with_pty); with_pty \"$CTRD_DIR/ctr -a $SOCK -n $NS run --runtime $SHIM_PATH --runtime-config-path $SHIM_CFG --config $TDIR/spec.json -t tc-mismatch\"")"
	local took=$((SECONDS - start))
	record create_rc "$r"
	record create_seconds "$took"
	record create_error "$(grep -o 'failed to [^"]*console[^"]*' "$TDIR/cmd.log" | tail -1 || true)"

	timeout 10 "$CTRD_DIR/ctr" -a "$SOCK" -n "$NS" task kill -s KILL tc-mismatch >/dev/null 2>&1 || true
	timeout 10 "$CTRD_DIR/ctr" -a "$SOCK" -n "$NS" task delete -f tc-mismatch >/dev/null 2>&1 || true
	timeout 10 "$CTRD_DIR/ctr" -a "$SOCK" -n "$NS" container delete tc-mismatch >/dev/null 2>&1 || true
	ctr images unmount --rm "$mnt" >/dev/null 2>&1 || true

	[ "$r" != 124 ] && [ "$r" != 137 ] ||
		fail "create with a terminal but process.terminal=false hung for ${limit}s (gVisor #18137)"
	[ "$r" != 0 ] || fail "create with a terminal but process.terminal=false succeeded"
	# The Rust shim checks this before running runsc.
	[ "$took" -lt 10 ] || fail "create took ${took}s to fail; expected an immediate error"
}

# gVisor #18138: TaskExit can be published before TaskStart /
# TaskExecStarted, because the exit is sent from the exit goroutine while
# Start sends the start event only after runsc returns. Quick execs (`true`)
# make the window likely; a few quick containers cover the init process.
# Every event this test causes is in $TDIR/events.raw, in the order
# containerd published them.
t_event_order() {
	local n=${EVENT_ORDER_EXECS:-200} i
	ctr_run -d "$IMAGE" ev-order sleep 100000
	wait_for 10 is_status ev-order RUNNING
	for i in $(seq 1 "$n"); do
		ctr task exec --exec-id "q$i" ev-order true >/dev/null 2>&1 || true
	done
	ctr task kill -s KILL ev-order >/dev/null 2>&1 || true
	wait_for 10 is_status ev-order STOPPED
	ctr task delete ev-order >/dev/null 2>&1 || true
	ctr container delete ev-order
	for i in 1 2 3; do
		ctr_run --rm "$IMAGE" "ev-c$i" true >/dev/null 2>&1 || true
	done
	sleep 1

	local report
	report="$(python3 -I - "$TDIR/events.raw" <<'EOF'
import json, sys

started, bad, execs, inits = set(), [], 0, 0
for line in open(sys.argv[1]):
    parts = line.split(" ", 6)
    if len(parts) < 7:
        continue
    topic, body = parts[5], parts[6]
    try:
        e = json.loads(body)
    except ValueError:
        continue
    cid = e.get("container_id", "")
    if topic == "/tasks/start":
        started.add((cid, cid))
    elif topic == "/tasks/exec-started":
        started.add((cid, e.get("exec_id", "")))
    elif topic == "/tasks/exit":
        key = (cid, e.get("id", ""))
        if key[1] == cid:
            inits += 1
        else:
            execs += 1
        if key not in started:
            bad.append("%s/%s" % key)
print("exec_exits=%d init_exits=%d exit_before_start=%d %s"
      % (execs, inits, len(bad), " ".join(bad[:10])))
EOF
)"
	record event_order "$report"
	case "$report" in
	*" exit_before_start=0"*) ;;
	*) fail "TaskExit published before its start event (gVisor #18138): $report" ;;
	esac
}
