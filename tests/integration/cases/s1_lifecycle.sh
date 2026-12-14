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

# Slice 1: create, start, wait, kill, delete of a single container (ctr).

t_run_exit_code() {
	assert_eq "$(rc ctr_run --rm "$IMAGE" lc-exit0 true)" 0 "exit 0"
	assert_eq "$(rc ctr_run --rm "$IMAGE" lc-exit7 sh -c 'exit 7')" 7 "exit 7"
}

t_stdout_stderr() {
	local o e
	o="$(ctr_run --rm "$IMAGE" lc-out sh -c 'echo to-out; echo to-err >&2' 2>"$TDIR/stderr")"
	e="$(cat "$TDIR/stderr")"
	assert_eq "$o" to-out stdout
	assert_contains "$e" to-err stderr
}

t_create_then_start() {
	ctr container create --runtime "$SHIM_PATH" --runtime-config-path "$SHIM_CFG" "$IMAGE" lc-cs sleep 1000
	ctr task start -d lc-cs
	wait_for 10 is_status lc-cs RUNNING
	local pid; pid="$(task_pid lc-cs)"
	assert_ge "$pid" 1 "task pid"
	# The reported pid is the host pid of the runsc process (Go: runsc
	# state's .pid), so it must exist on the host.
	[ -d "/proc/$pid" ] || fail "pid $pid not on host"
	record start_again "$(out ctr task start -d lc-cs | sed 's/^ctr: //')"
	ctr task kill -s KILL lc-cs
	wait_for 10 is_status lc-cs STOPPED
	assert_eq "$(task_delete_status lc-cs)" 137 "exit after SIGKILL"
	ctr container delete lc-cs
}

t_kill_term_trapped() {
	ctr_run -d "$IMAGE" lc-term sh -c 'trap "exit 42" TERM; echo ready >/tmp/ready; while :; do sleep 0.1; done'
	wait_for 10 is_status lc-term RUNNING
	wait_for 10 ctr task exec --exec-id chk lc-term test -f /tmp/ready
	ctr task kill -s TERM lc-term
	wait_for 10 is_status lc-term STOPPED
	assert_eq "$(task_delete_status lc-term)" 42 "exit after trapped TERM"
	ctr container delete lc-term
}

t_kill_all() {
	ctr_run -d "$IMAGE" lc-killall sh -c 'sleep 1000 & sleep 1000 & wait'
	wait_for 10 is_status lc-killall RUNNING
	ctr task kill -a -s KILL lc-killall
	wait_for 10 is_status lc-killall STOPPED
	assert_eq "$(task_delete_status lc-killall)" 137 "exit after kill --all"
	ctr container delete lc-killall
}

t_delete_running_fails() {
	ctr_run -d "$IMAGE" lc-delrun sleep 1000
	wait_for 10 is_status lc-delrun RUNNING
	local r; r="$(rc ctr task delete lc-delrun)"
	[ "$r" != 0 ] || fail "deleting a running task succeeded"
	record delete_running "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	assert_eq "$(task_status lc-delrun)" RUNNING "still running"
	# --force kills and deletes.
	ctr task delete -f lc-delrun >/dev/null 2>&1 || true
	ctr container delete lc-delrun
}

t_kill_stopped() {
	ctr_run -d "$IMAGE" lc-killstopped true
	wait_for 10 is_status lc-killstopped STOPPED
	local r; r="$(rc ctr task kill -s KILL lc-killstopped)"
	record kill_stopped_rc "$r"
	record kill_stopped "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	task_delete_status lc-killstopped >/dev/null
	ctr container delete lc-killstopped
}

t_shim_exits_after_delete() {
	ctr_run -d "$IMAGE" lc-shimexit sleep 1000
	wait_for 10 is_status lc-shimexit RUNNING
	assert_eq "$(shim_pids_here | wc -l)" 1 "one shim"
	local spid; spid="$(shim_pids_here)"
	record shim_threads "$(awk '/^Threads/ {print $2}' "/proc/$spid/status")"
	ctr task kill -s KILL lc-shimexit
	wait_for 10 is_status lc-shimexit STOPPED
	ctr task delete lc-shimexit >/dev/null 2>&1 || true
	ctr container delete lc-shimexit
	wait_for 10 sh -c "! kill -0 $spid"
}

t_shim_process_attributes() {
	ctr_run -d "$IMAGE" lc-attr sleep 1000
	wait_for 10 is_status lc-attr RUNNING
	local spid; spid="$(shim_pids_here)"
	# containerd's shim framework: own process group, oom_score_adj -999
	# (or containerd's own +1 when it is lower), child subreaper.
	assert_eq "$(ps -o pgid= -p "$spid" | tr -d ' ')" "$spid" "shim is its process group leader"
	record oom_score_adj "$(cat "/proc/$spid/oom_score_adj")"
	# The runsc sandbox is a child of the shim (via subreaper or directly).
	local pid; pid="$(task_pid lc-attr)"
	record task_parent_is_shim "$([ "$(ps -o ppid= -p "$pid" | tr -d ' ')" = "$spid" ] && echo yes || echo no)"
	# Open fds of the idle shim: a leak shows up as a growing count.
	record shim_fd_count "$(ls "/proc/$spid/fd" | wc -l)"
	ctr task kill -s KILL lc-attr
	wait_for 10 is_status lc-attr STOPPED
	ctr task delete lc-attr >/dev/null 2>&1 || true
	ctr container delete lc-attr
}

t_containerd_restart() {
	ctr_run -d "$IMAGE" lc-restart sh -c 'while :; do sleep 0.1; done'
	wait_for 10 is_status lc-restart RUNNING
	local spid; spid="$(shim_pids_here)"
	stop_containerd
	sleep 1
	kill -0 "$spid" || fail "shim died with containerd"
	start_containerd
	wait_for 20 is_status lc-restart RUNNING
	assert_eq "$(shim_pids_here)" "$spid" "same shim after restart"
	ctr task kill -s KILL lc-restart
	wait_for 10 is_status lc-restart STOPPED
	assert_eq "$(task_delete_status lc-restart)" 137 "exit after restart"
	ctr container delete lc-restart
}

t_exit_while_containerd_down() {
	ctr_run -d "$IMAGE" lc-exitdown sh -c 'sleep 3; exit 5'
	wait_for 10 is_status lc-exitdown RUNNING
	stop_containerd
	sleep 5
	start_containerd
	# The exit happened while nobody listened. On reload containerd 2.x
	# deletes a non-sandbox shim whose Pids is empty as "leaked"
	# (core/runtime/v2/shim_load.go), and once the root container exited
	# its gVisor sandbox is gone, so `runsc ps` fails and the task may be
	# gone instead of STOPPED. Either is acceptable; a kept task must carry
	# the real exit code.
	wait_for 20 gone_or_stopped lc-exitdown
	local s; s="$(task_status lc-exitdown)"
	record after_restart "${s:-gone}"
	if [ -n "$s" ]; then
		assert_eq "$(task_delete_status lc-exitdown)" 5 "exit code seen after restart"
	fi
	ctr container delete lc-exitdown
}

gone_or_stopped() { local s; s="$(task_status "$1")"; [ -z "$s" ] || [ "$s" = STOPPED ]; }

t_shim_killed() {
	ctr_run -d "$IMAGE" lc-shimkill sleep 1000
	wait_for 10 is_status lc-shimkill RUNNING
	local spid pid; spid="$(shim_pids_here)"; pid="$(task_pid lc-shimkill)"
	kill -9 "$spid"
	# containerd notices the dead shim and cleans up via `shim delete`.
	wait_for 30 gone_or_stopped lc-shimkill
	record after_shim_kill "$(task_status lc-shimkill)"
	ctr task delete -f lc-shimkill >/dev/null 2>&1 || true
	ctr container delete lc-shimkill >/dev/null 2>&1 || true
	# `shim delete` must have torn the sandbox down.
	wait_for 20 sh -c "! kill -0 $pid 2>/dev/null"
}

t_many_sequential() {
	local i
	for i in $(seq 1 10); do
		assert_eq "$(rc ctr_run --rm "$IMAGE" "lc-seq$i" sh -c "exit $i")" "$i" "run $i"
	done
}

# A pod's sandbox container, as CRI marks it, run through ctr.
SANDBOX_TYPE=io.kubernetes.cri.container-type=sandbox

# DESIGN §10 item 18: a pod's sandbox container is waited on through the
# sandbox process, with no `runsc wait` alive beside it.
t_sandbox_owner_wait() {
	ctr_run -d --annotation "$SANDBOX_TYPE" "$IMAGE" lc-ownwait sh -c 'sleep 2; exit 9'
	wait_for 10 is_status lc-ownwait RUNNING
	local w; w="$(runsc_waits lc-ownwait)"
	record runsc_waits "$w"
	is_go || assert_eq "$w" 0 "runsc wait processes"
	# The count can miss a runsc wait not yet exec'd; the shim's debug log
	# names the fallback for certain.
	if [ "$DEBUG" = 1 ] && ! is_go && grep -rqE 'lc-ownwait[^ ]* with runsc wait' "$OUT/logs/shim"; then
		fail "the shim fell back to runsc wait"
	fi
	wait_for 20 is_status lc-ownwait STOPPED
	assert_eq "$(task_delete_status lc-ownwait)" 9 "exit status"
	ctr container delete lc-ownwait
}

# DESIGN §10 item 18: any other root container can exit by itself, with no
# kill to start the shim's teardown bound, so it keeps `runsc wait`.
t_ctr_root_keeps_runsc_wait() {
	ctr_run -d "$IMAGE" lc-rootwait sleep 100000
	wait_for 10 is_status lc-rootwait RUNNING
	wait_for 10 has_runsc_waits lc-rootwait 1
	ctr task kill -s KILL lc-rootwait
	wait_for 10 is_status lc-rootwait STOPPED
	assert_eq "$(task_delete_status lc-rootwait)" 137 "exit status"
	ctr container delete lc-rootwait
}

# The sandbox process dies under a running container: State says STOPPED
# and the exit is the sandbox's (137 for SIGKILL). Go reports 128 here
# (DESIGN §10.1 item 4).
t_sandbox_killed() {
	ctr_run -d "$IMAGE" lc-sbkill sleep 100000
	wait_for 10 is_status lc-sbkill RUNNING
	local pid; pid="$(task_pid lc-sbkill)"
	assert_contains "$(tr '\0' ' ' <"/proc/$pid/cmdline")" runsc-sandbox "task pid is the sandbox"
	kill -KILL "$pid"
	wait_for 10 is_status lc-sbkill STOPPED
	local code; code="$(task_delete_status lc-sbkill)"
	record sandbox_killed_exit "$code"
	is_go || assert_eq "$code" 137 "exit status"
	ctr container delete lc-sbkill
}

# DESIGN §10 item 18: with a CPU quota and no pod cgroup, runsc's
# lifecycle CPU policy (on by default) can apply, and `runsc wait` is what
# switches the sandbox to it for teardown, so the shim keeps `runsc wait`.
t_cpu_quota_keeps_runsc_wait() {
	ctr_run -d --annotation "$SANDBOX_TYPE" --cpus 0.5 "$IMAGE" lc-cpuwait sleep 100000
	wait_for 10 is_status lc-cpuwait RUNNING
	wait_for 10 has_runsc_waits lc-cpuwait 1
	ctr task kill -s KILL lc-cpuwait
	wait_for 10 is_status lc-cpuwait STOPPED
	assert_eq "$(task_delete_status lc-cpuwait)" 137 "exit status"
	ctr container delete lc-cpuwait
}

# DESIGN §10 item 18: with FUSE abort on, the shim keeps `runsc wait`,
# whose bound on a wedged teardown those setups rely on.
t_fuse_abort_keeps_runsc_wait() {
	ctr_run -d --annotation "$SANDBOX_TYPE" --annotation dev.gvisor.fuse.abort-on-teardown=true \
		"$IMAGE" lc-fusewait sleep 100000
	wait_for 10 is_status lc-fusewait RUNNING
	wait_for 10 has_runsc_waits lc-fusewait 1
	ctr task kill -s KILL lc-fusewait
	wait_for 20 is_status lc-fusewait STOPPED
	assert_eq "$(task_delete_status lc-fusewait)" 137 "exit status"
	ctr container delete lc-fusewait
}
