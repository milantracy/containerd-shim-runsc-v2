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

# Slice 5: the shim-mode sandboxer (runtime "runsc-shim", sandboxer = "shim").
# CRI drives the shim's Sandbox API; the shim starts the sandbox with
# `runsc --no-root-container`, so there is no pause container. The Go shim
# returns Unimplemented for the Sandbox API, so these fail for Go by design.

go_unsupported() {
	# containerd < 2.4 decodes the runtime options of a sandboxed task as
	# runc options (client WithTaskAPIEndpoint; fixed in containerd
	# b88ab5af4, v2.4.0), so no runsc container can start in such a pod.
	local mm="${CTRD_VERSION%.*}"
	if [ "${mm%%.*}" -eq 2 ] && [ "${mm#*.}" -lt 4 ]; then
		skip "shim mode needs containerd 2.4+ (have $CTRD_VERSION)"
	fi
	if [ "$(basename "$SHIM_PATH")" = containerd-shim-runsc-v1-go ]; then
		record go_runp "$(out crictl runp --runtime runsc-shim "$TDIR/pod-$1.json" | tail -1)"
		skip "Go shim has no Sandbox API"
	fi
}

t_sb_lifecycle() {
	pod_json sb-life >"$TDIR/pod-sb-life.json"
	go_unsupported sb-life
	local pod c
	pod="$(crictl runp --runtime runsc-shim "$TDIR/pod-sb-life.json")"
	assert_eq "$(crictl inspectp "$pod" | jq -r .status.state)" SANDBOX_READY "pod ready"
	c="$(run_ctr "$pod" sb-life c1 '["sh", "-c", "echo sb-out; sleep 100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	assert_eq "$(crictl exec "$c" echo in-sandbox)" in-sandbox exec
	assert_contains "$(crictl logs "$c" 2>&1)" sb-out logs
	crictl stopp "$pod" >/dev/null
	assert_eq "$(crictl inspectp "$pod" | jq -r .status.state)" SANDBOX_NOTREADY "pod stopped"
	assert_eq "$(cri_state "$c")" CONTAINER_EXITED "container stopped with pod"
	crictl rmp "$pod" >/dev/null
}

t_sb_pod_files() {
	pod_json sb-files >"$TDIR/pod-sb-files.json"
	go_unsupported sb-files
	local pod c
	pod="$(crictl runp --runtime runsc-shim "$TDIR/pod-sb-files.json")"
	c="$(run_ctr "$pod" sb-files c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	assert_eq "$(crictl exec "$c" hostname)" sb-files hostname
	# The pod's hosts file is a copy of the host's, as containerd makes it;
	# kubelet, not CRI, adds the pod's own name.
	assert_eq "$(crictl exec "$c" cat /etc/hosts)" "$(cat /etc/hosts)" "/etc/hosts"
	assert_contains "$(crictl exec "$c" cat /etc/resolv.conf)" nameserver "resolv.conf"
	assert_contains "$(crictl exec "$c" cat /proc/mounts)" " /dev/shm " "/dev/shm mount"
	crictl stopp "$pod" >/dev/null; crictl rmp "$pod" >/dev/null
}

t_sb_two_containers_one_shim() {
	pod_json sb-two >"$TDIR/pod-sb-two.json"
	go_unsupported sb-two
	local pod a b
	pod="$(crictl runp --runtime runsc-shim "$TDIR/pod-sb-two.json")"
	a="$(run_ctr "$pod" sb-two a '["sh", "-c", "echo s > /dev/shm/x; sleep 100000"]')"
	b="$(run_ctr "$pod" sb-two b '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$b" CONTAINER_RUNNING
	sleep 1
	assert_eq "$(crictl exec "$b" cat /dev/shm/x)" s "shared /dev/shm"
	assert_eq "$(shim_pids_here | wc -l)" 1 "one shim per pod"
	# No pause image is needed or run.
	[ -z "$(pgrep -f -- "runsc-sandbox.*pause")" ] || fail "a pause container runs"
	crictl stopp "$pod" >/dev/null; crictl rmp "$pod" >/dev/null
}

t_sb_sandbox_dies() {
	pod_json sb-die >"$TDIR/pod-sb-die.json"
	go_unsupported sb-die
	local pod c
	pod="$(crictl runp --runtime runsc-shim "$TDIR/pod-sb-die.json")"
	c="$(run_ctr "$pod" sb-die c1 '["sleep", "100000"]')"
	wait_for 30 is_cri_state "$c" CONTAINER_RUNNING
	pkill -9 -f -- "runsc-sandbox.*$RUNSC_ROOT" || fail "no sandbox process"
	wait_for 30 sh -c "[ \"\$($OPT/bin/crictl --config $RUN_DIR/crictl.yaml --runtime-endpoint unix://$SOCK inspectp $pod | jq -r .status.state)\" = SANDBOX_NOTREADY ]"
	wait_for 30 is_cri_state "$c" CONTAINER_EXITED
	crictl stopp "$pod" >/dev/null; crictl rmp "$pod" >/dev/null
}
