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

# Slice 4: stats, update, pause, resume, ps, OOM.

t_pause_resume() {
	ctr_run -d "$IMAGE" rs-pause sh -c 'while :; do date +%s >/tmp/t; sleep 0.2; done'
	wait_for 10 is_status rs-pause RUNNING
	ctr task pause rs-pause
	# DESIGN §10 item 17: State asks runsc while paused, and answers from
	# the shim's record again once resumed. With --debug, runsc writes one
	# log file per command (runsc.log.<time>.state.txt).
	local d="$OUT/logs/runsc/rs-pause" check=0 n0 n1 n2
	if [ "$DEBUG" = 1 ] && ! is_go; then
		check=1
		[ -d "$d" ] || fail "no runsc debug logs in $d"
	fi
	[ "$check" = 0 ] || n0="$(state_logs "$d")"
	assert_eq "$(task_status rs-pause)" PAUSED status
	[ "$check" = 0 ] || n1="$(state_logs "$d")"
	[ "$check" = 0 ] || [ "$n1" -gt "$n0" ] || fail "State ran no runsc state while paused"
	record exec_while_paused_rc "$(rc ctr task exec --exec-id e1 rs-pause true)"
	ctr task resume rs-pause
	assert_eq "$(task_status rs-pause)" RUNNING status
	if [ "$check" = 1 ]; then
		n1="$(state_logs "$d")"
		task_status rs-pause >/dev/null
		n2="$(state_logs "$d")"
		assert_eq "$n2" "$n1" "runsc state runs for State after resume"
	fi
	ctr task kill -s KILL rs-pause
	wait_for 10 is_status rs-pause STOPPED
	ctr task delete rs-pause >/dev/null 2>&1 || true
	ctr container delete rs-pause
}

t_ps() {
	ctr_run -d "$IMAGE" rs-ps sh -c 'sleep 1000 & sleep 1000 & wait'
	wait_for 10 is_status rs-ps RUNNING
	sleep 1
	# PIDs reported are sandbox-internal (runsc ps).
	local n; n="$(ctr task ps rs-ps | tail -n +2 | wc -l)"
	assert_ge "$n" 3 "processes"
	record ps_count "$n"
	ctr task kill -s KILL rs-ps
	wait_for 10 is_status rs-ps STOPPED
	ctr task delete rs-ps >/dev/null 2>&1 || true
	ctr container delete rs-ps
}

t_metrics() {
	ctr_run -d "$IMAGE" rs-metrics sh -c 'x=$(head -c 20000000 /dev/zero | tr "\0" a); sleep 1000'
	wait_for 10 is_status rs-metrics RUNNING
	sleep 2
	local m; m="$(ctr task metrics --format json rs-metrics)"
	echo "$m" >"$TDIR/metrics.json"
	# Which cgroup metrics type the shim reports (v1 or v2). The Rust shim
	# always sends v2 (design D3); Go picks by the systemd-cgroup flag.
	record metrics_type "$(echo "$m" | jq -r 'if .memory.usage != null then "v2" elif .memory.usage_bytes? then "v2" elif .memory != null then (.memory | keys | join(",")) else "none" end')"
	record metrics_keys "$(echo "$m" | jq -c 'keys')"
	ctr task kill -s KILL rs-metrics
	wait_for 10 is_status rs-metrics STOPPED
	ctr task delete rs-metrics >/dev/null 2>&1 || true
	ctr container delete rs-metrics
}

t_update_resources() {
	ctr_run -d "$IMAGE" rs-update sleep 1000
	wait_for 10 is_status rs-update RUNNING
	record update_memory_rc "$(rc ctr task update --memory-limit 268435456 rs-update)"
	record update_memory "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	record update_cpu_rc "$(rc ctr task update --cpu-quota 50000 --cpu-period 100000 rs-update)"
	ctr task kill -s KILL rs-update
	wait_for 10 is_status rs-update STOPPED
	ctr task delete rs-update >/dev/null 2>&1 || true
	ctr container delete rs-update
}

t_oom_kill() {
	# 64 MiB limit; tail /dev/zero buffers an endless line.
	local r; r="$(rc ctr_run --rm --memory-limit 67108864 "$IMAGE" rs-oom tail /dev/zero)"
	record oom_exit "$r"
	# Not necessarily 137: the limit is on the sandbox's host cgroup, and
	# with swap the host reclaims instead of OOM-killing; tail then gets
	# ENOMEM from the sentry and exits 1 ("memory exhausted"). A host OOM
	# kill takes down the sandbox, not a task. compare.sh checks Go = Rust.
	[ "$r" != 0 ] || fail "tail /dev/zero under a 64 MiB limit exited 0"
	grep -q ' /tasks/oom ' "$TDIR/events.raw" 2>/dev/null || sleep 1
	record oom_event "$(grep -c ' /tasks/oom ' "$TDIR/events.raw" 2>/dev/null || echo 0)"
}

t_cri_stats() {
	local pod c
	pod="$(run_pod p-stats)"
	c="$(run_ctr "$pod" p-stats c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	sleep 3
	local s; s="$(crictl stats -o json "$c")"
	echo "$s" >"$TDIR/stats.json"
	local mem; mem="$(echo "$s" | jq -r '.stats[0].memory.workingSetBytes.value // 0')"
	assert_ge "$mem" 1 "working set bytes"
	record cri_stats_has_cpu "$(echo "$s" | jq -r '.stats[0].cpu.usageCoreNanoSeconds.value != null')"
	crictl stopp "$pod" >/dev/null; crictl rmp "$pod" >/dev/null
}
