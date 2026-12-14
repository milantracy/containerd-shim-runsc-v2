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

# Slice 3: pods through CRI in the default pod-sandbox mode (a pause
# container per pod), single and multi-container (crictl).

remove_pod() { crictl stopp "$1" >/dev/null; crictl rmp "$1" >/dev/null; }

t_pod_container_exit_and_logs() {
	local pod c
	pod="$(run_pod p-logs)"
	c="$(run_ctr "$pod" p-logs c1 '["sh", "-c", "echo out-line; echo err-line >&2; exit 4"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_EXITED
	assert_eq "$(cri_exit_code "$c")" 4 "exit code"
	local logs; logs="$(crictl logs "$c" 2>&1)"
	assert_contains "$logs" out-line stdout
	assert_contains "$logs" err-line stderr
	# CRI log format: "<time> stdout F out-line".
	record log_streams "$(awk '{print $2, $3}' "$VAR_DIR/pods/p-logs/c1.log" | sort | tr '\n' ' ')"
	remove_pod "$pod"
}

t_pod_exec() {
	local pod c
	pod="$(run_pod p-exec)"
	c="$(run_ctr "$pod" p-exec c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	assert_eq "$(crictl exec "$c" sh -c 'echo hi')" hi "exec sync"
	# crictl exits 1 whenever the command fails; the command's own code is
	# only in its message ("exited with 6" for --sync, ExecSync).
	local m; m="$(crictl exec --sync "$c" sh -c 'exit 6' 2>&1 || true)"
	assert_contains "$m" "exited with 6" "exec exit code"
	local o; o="$(with_pty "$OPT/bin/crictl --config $RUN_DIR/crictl.yaml --runtime-endpoint unix://$SOCK --timeout 60s exec -it $c sh -c '[ -t 0 ] && echo cri-tty'" | tr -d '\r')"
	assert_contains "$o" cri-tty "exec -it"
	# ExecSync with a timeout: containerd kills the exec.
	record exec_timeout_rc "$(rc crictl exec --timeout 2 "$c" sleep 30)"
	remove_pod "$pod"
}

t_pod_two_containers_share_sandbox() {
	local pod a b
	pod="$(run_pod p-two)"
	a="$(run_ctr "$pod" p-two a '["sh", "-c", "echo shared > /dev/shm/x; sleep 100000"]')"
	b="$(run_ctr "$pod" p-two b '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$a" CONTAINER_RUNNING
	wait_for 30 is_cri_state "$b" CONTAINER_RUNNING
	sleep 1
	# Both run in one gVisor sandbox and share the pod's /dev/shm.
	assert_eq "$(crictl exec "$b" cat /dev/shm/x)" shared "shared /dev/shm"
	# Same network namespace: b sees the same hostname as the pod.
	assert_eq "$(crictl exec "$b" hostname)" p-two hostname
	# One shim serves the whole pod, without any option (as runc's does).
	assert_eq "$(shim_pids_here | wc -l)" 1 "one shim per pod"
	record runsc_sandboxes "$(pgrep -fc -- "runsc-sandbox.*$RUNSC_ROOT" || true)"
	crictl stop "$a" >/dev/null
	assert_eq "$(cri_exit_code "$a")" 137 "sleep stopped with SIGKILL after grace period"
	assert_eq "$(cri_state "$b")" CONTAINER_RUNNING "b unaffected by a stopping"
	remove_pod "$pod"
}

# Run from this shell, not `sh -c "...pgrep 'pattern'"`: that sh's own
# command line matches the pattern, so it would never clear.
no_sandbox_left() { [ -z "$(pgrep -f -- "runsc-sandbox.*$RUNSC_ROOT" || true)" ]; }

t_pod_stop_removes_everything() {
	local pod c
	pod="$(run_pod p-stop)"
	c="$(run_ctr "$pod" p-stop c1 '["sh", "-c", "trap \"\" TERM; sleep 100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	crictl stopp "$pod" >/dev/null
	assert_eq "$(cri_state "$c")" CONTAINER_EXITED "container stopped with pod"
	crictl rmp "$pod" >/dev/null
	wait_for 20 no_sandbox_left
}

t_pod_mounts_and_env() {
	local pod c
	pod="$(run_pod p-mounts)"
	mkdir -p "$VAR_DIR/vol-src"; echo vol-data >"$VAR_DIR/vol-src/f"
	c="$(run_ctr "$pod" p-mounts c1 '["sleep", "100000"]' \
		'"envs": [{"key": "K1", "value": "v1"}], "mounts": [{"container_path": "/vol", "host_path": "'"$VAR_DIR"'/vol-src", "readonly": true}]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	assert_eq "$(crictl exec "$c" cat /vol/f)" vol-data "bind mount"
	assert_eq "$(crictl exec "$c" sh -c 'echo $K1')" v1 env
	[ "$(rc crictl exec "$c" touch /vol/new)" != 0 ] || fail "readonly mount is writable"
	# containerd copies the host's /etc/hosts (the kubelet, not CRI, adds the
	# pod's name to it); the pod hostname is in /etc/hostname.
	assert_contains "$(crictl exec "$c" cat /etc/hostname)" p-mounts "/etc/hostname from CRI"
	assert_contains "$(crictl exec "$c" cat /etc/hosts)" localhost "/etc/hosts from CRI"
	assert_contains "$(crictl exec "$c" cat /etc/resolv.conf)" nameserver "resolv.conf from CRI"
	remove_pod "$pod"
}

t_pod_containerd_restart() {
	local pod c
	pod="$(run_pod p-restart)"
	c="$(run_ctr "$pod" p-restart c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	stop_containerd; sleep 1; start_containerd
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	assert_eq "$(crictl exec "$c" echo alive)" alive "exec after restart"
	remove_pod "$pod"
}

# DESIGN §10 item 18: in a pod, the pause container (which owns the
# sandbox) has no `runsc wait`; an app container still has one.
t_pod_runsc_waits() {
	local pod c
	pod="$(run_pod p-waits)"
	c="$(run_ctr "$pod" p-waits c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	# The app's runsc wait starts after the Start reply.
	wait_for 10 has_runsc_waits "$c" 1
	local wp wc; wp="$(runsc_waits "$pod")" wc="$(runsc_waits "$c")"
	record runsc_waits "pause=$wp app=$wc"
	is_go || assert_eq "pause=$wp app=$wc" "pause=0 app=1" "runsc wait processes"
	remove_pod "$pod"
}

