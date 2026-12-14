#!/bin/bash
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

# Kubernetes tests: a single-node k3s cluster whose containerd runs the shim
# under test through two RuntimeClasses, `gvisor` (task mode: CRI runs a pause
# container) and `gvisor-shim` (containerd's shim sandboxer: the shim's
# Sandbox API). Each test runs once per RuntimeClass, driven by kubectl.
#
# This changes the host: k3s writes /etc/rancher and /var/lib/rancher, adds
# network interfaces and iptables rules, and is not removed afterwards. It is
# meant for throwaway CI machines, and refuses to run elsewhere unless
# K8S_TEST_HOST_OK=1.
#
#   tools/fetch-test-deps.sh ~/shim-test-deps
#   sudo tools/install-test-deps.sh ~/shim-test-deps
#   cargo build --release -p containerd-shim-runsc-v2
#   sudo tests/k8s/run.sh [--shim PATH] [--only REGEX]
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OPT=/opt/shim-test
SHIM="$ROOT/target/release/containerd-shim-runsc-v2"
ONLY=""
while [ $# -gt 0 ]; do
	case "$1" in
	--shim) SHIM="$(realpath "$2")"; shift 2 ;;
	--only) ONLY="$2"; shift 2 ;;
	*) echo "usage: $0 [--shim PATH] [--only REGEX]" >&2; exit 2 ;;
	esac
done

[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
if [ "${CI:-}" != true ] && [ "${K8S_TEST_HOST_OK:-}" != 1 ]; then
	echo "this installs k3s on the host; set K8S_TEST_HOST_OK=1 to run outside CI" >&2
	exit 2
fi
[ -x "$SHIM" ] || { echo "no shim at $SHIM" >&2; exit 2; }
[ -x "$OPT/bin/k3s" ] || { echo "no k3s in $OPT/bin; run tools/install-test-deps.sh" >&2; exit 2; }

OUT="$ROOT/test-results/k8s-$(date -u +%Y%m%d-%H%M%S)"
RUN=/run/shim-test/k8s
CTRD_D=/var/lib/rancher/k3s/agent/etc/containerd/config-v3.toml.d
IMAGE=docker.io/library/busybox:1.37.0
NS=shimtest
mkdir -p "$OUT/logs/shim" "$OUT/logs/runsc" "$OUT/t" "$RUN/runsc" "$CTRD_D"
RESULTS="$OUT/results.tsv"
: >"$RESULTS"
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
kubectl() { "$OPT/bin/k3s" kubectl "$@"; }

log() { printf '%s %s\n' "$(date -u +%T)" "$*" >&2; }

# --- cluster -----------------------------------------------------------------

# The shim is installed where containerd also finds it by runtime type, for
# shims reloaded after a containerd restart.
install -m 0755 "$SHIM" /usr/local/bin/containerd-shim-runsc-v2
cat >"$RUN/runsc.toml" <<EOF
binary_name = "$OPT/bin/runsc"
root = "$RUN/runsc"
log_level = "debug"
log_path = "$OUT/logs/shim/%ID%.log"
[runsc_config]
debug = "true"
debug-log = "$OUT/logs/runsc/%ID%/"
EOF
cat >"$CTRD_D/runsc.toml" <<EOF
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc]
  runtime_type = "io.containerd.runsc.v2"
  runtime_path = "/usr/local/bin/containerd-shim-runsc-v2"
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc.options]
  TypeUrl = "io.containerd.runsc.v1.options"
  ConfigPath = "$RUN/runsc.toml"
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc-shim]
  runtime_type = "io.containerd.runsc.v2"
  runtime_path = "/usr/local/bin/containerd-shim-runsc-v2"
  sandboxer = "shim"
[plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.runsc-shim.options]
  TypeUrl = "io.containerd.runsc.v1.options"
  ConfigPath = "$RUN/runsc.toml"
EOF

# start_k3s: starts k3s (appending to its log) and waits for the node.
start_k3s() {
	"$OPT/bin/k3s" server \
		--disable traefik --disable servicelb --disable metrics-server \
		--write-kubeconfig-mode 0644 >>"$OUT/logs/k3s.log" 2>&1 &
	K3S_PID=$!
	local i
	for i in $(seq 120); do
		kubectl get nodes 2>/dev/null | grep -qw ' Ready' && break
		kill -0 "$K3S_PID" 2>/dev/null || { log "k3s exited"; tail -50 "$OUT/logs/k3s.log"; return 1; }
		sleep 2
	done
	kubectl wait --for=condition=Ready node --all --timeout=60s >/dev/null
}
# stop_k3s: stops k3s and its containerd. Shims and sandboxes keep running,
# as on a real node when containerd restarts.
stop_k3s() {
	kill -TERM "$K3S_PID" 2>/dev/null
	# Not always our child (tests run in subshells): poll, not wait.
	local i
	for i in $(seq 30); do kill -0 "$K3S_PID" 2>/dev/null || break; sleep 1; done
	kill -KILL "$K3S_PID" 2>/dev/null
	# k3s leaves its containerd running; stop it as a node restart would.
	pkill -TERM -x containerd
	for i in $(seq 30); do pgrep -x containerd >/dev/null || return 0; sleep 1; done
	pkill -KILL -x containerd
}

log "starting k3s ($("$OPT/bin/k3s" --version | head -1))"

collect() {
	kubectl get pods -A -o wide >"$OUT/logs/pods.txt" 2>&1
	kubectl get events -A --sort-by=.lastTimestamp >"$OUT/logs/events.txt" 2>&1
	cp /var/lib/rancher/k3s/agent/containerd/containerd.log "$OUT/logs/" 2>/dev/null
	cp /var/lib/rancher/k3s/agent/etc/containerd/config.toml "$OUT/logs/containerd-config.toml" 2>/dev/null
}
trap collect EXIT
start_k3s || exit 1
# k3s applies its manifests after the node is up.
for _ in $(seq 90); do
	kubectl -n kube-system get deploy/coredns >/dev/null 2>&1 && break
	sleep 2
done
kubectl -n kube-system rollout status deploy/coredns --timeout=180s >/dev/null || exit 1
"$OPT/bin/k3s" ctr version | grep -m1 -A1 Server | tail -1 | sed 's/^ */containerd: /' >&2

kubectl apply -f - >/dev/null <<EOF
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata: {name: gvisor}
handler: runsc
---
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata: {name: gvisor-shim}
handler: runsc-shim
---
apiVersion: v1
kind: Namespace
metadata: {name: $NS}
EOF
# One pull up front, so test timeouts do not include it.
"$OPT/bin/k3s" crictl pull "$IMAGE" >/dev/null || exit 1

# --- helpers -----------------------------------------------------------------

k() { kubectl -n "$NS" "$@"; }
fail() { echo "FAIL: $*" >&2; return 1; }
assert_eq() { [ "$1" = "$2" ] || fail "$3: got '$1', want '$2'"; }
record() { printf '%s: %s\n' "$1" "$2" >>"$TDIR/observed.txt"; }

# pod NAME RC [extra container fields as YAML lines] < command YAML list
# Writes a one-container pod with restartPolicy Never.
pod() {
	local name="$1" rc="$2" cmd="$3" extra="${4:-}"
	k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: $name}
spec:
  runtimeClassName: $rc
  restartPolicy: Never
  terminationGracePeriodSeconds: 5
  containers:
  - name: c
    image: $IMAGE
    command: $cmd
$extra
EOF
}
phase() { k get pod "$1" -o jsonpath='{.status.phase}'; }
wait_phase() { k wait --for=jsonpath='{.status.phase}'="$2" "pod/$1" --timeout="${3:-120}s" >/dev/null; }
wait_ready() { k wait --for=condition=Ready "pod/$1" --timeout="${2:-120}s" >/dev/null; }
term() { k get pod "$1" -o jsonpath="{.status.containerStatuses[0].state.terminated.$2}"; }

# --- tests: each takes the RuntimeClass as $1, its pod names end in -$S ------

t_logs_and_exit_code() {
	pod "logs-$S" "$1" '["sh", "-c", "echo out; echo err >&2; exit 7"]'
	wait_phase "logs-$S" Failed || fail "pod did not fail"
	assert_eq "$(term "logs-$S" exitCode)" 7 "exit code" || return 1
	assert_eq "$(term "logs-$S" reason)" Error "reason" || return 1
	local l
	l="$(k logs "logs-$S")"
	echo "$l" | grep -qx out || fail "stdout missing from logs: $l" || return 1
	echo "$l" | grep -qx err || fail "stderr missing from logs: $l"
}

t_success() {
	pod "ok-$S" "$1" '["sh", "-c", "test \"$(hostname)\" = ok-'"$S"'"]'
	wait_phase "ok-$S" Succeeded || fail "pod did not succeed: $(phase "ok-$S")"
}

t_exec() {
	pod "exec-$S" "$1" '["sleep", "3600"]'
	wait_ready "exec-$S" || return 1
	assert_eq "$(k exec "exec-$S" -- cat /etc/hostname)" "exec-$S" "hostname" || return 1
	k exec "exec-$S" -- sh -c 'exit 3'
	assert_eq "$?" 3 "exec exit code" || return 1
	assert_eq "$(echo piped | k exec -i "exec-$S" -- cat)" piped "exec stdin" || return 1
	# gVisor: the kernel inside the sandbox is the Sentry.
	k exec "exec-$S" -- dmesg 2>/dev/null | grep -qi gvisor || fail "not running in gVisor" || return 1
	k exec "exec-$S" -- sh -c 'yes | head -c 5000000' | wc -c >"$TDIR/big"
	assert_eq "$(tr -d ' ' <"$TDIR/big")" 5000000 "large exec output"
}

t_init_container_and_shared_volume() {
	k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: multi-$S}
spec:
  runtimeClassName: $1
  terminationGracePeriodSeconds: 5
  volumes: [{name: shared, emptyDir: {}}]
  initContainers:
  - name: init
    image: $IMAGE
    command: ["sh", "-c", "echo from-init > /shared/init"]
    volumeMounts: [{name: shared, mountPath: /shared}]
  containers:
  - name: writer
    image: $IMAGE
    command: ["sh", "-c", "echo from-writer > /shared/w; echo shm > /dev/shm/x; sleep 3600"]
    volumeMounts: [{name: shared, mountPath: /shared}]
  - name: reader
    image: $IMAGE
    command: ["sleep", "3600"]
    volumeMounts: [{name: shared, mountPath: /shared}]
EOF
	wait_ready "multi-$S" || return 1
	sleep 1
	assert_eq "$(k exec "multi-$S" -c reader -- cat /shared/init)" from-init "init container's file" || return 1
	assert_eq "$(k exec "multi-$S" -c reader -- cat /shared/w)" from-writer "shared emptyDir" || return 1
	assert_eq "$(k exec "multi-$S" -c reader -- cat /dev/shm/x)" shm "shared /dev/shm" || return 1
	local shims
	shims="$(pgrep -fc 'containerd-shim-runsc-v2.*-id' || true)"
	record shims_running "$shims"
}

t_probes_restart() {
	k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: probe-$S}
spec:
  runtimeClassName: $1
  terminationGracePeriodSeconds: 2
  containers:
  - name: c
    image: $IMAGE
    command: ["sh", "-c", "touch /tmp/healthy; sleep 8; rm /tmp/healthy; sleep 3600"]
    readinessProbe:
      exec: {command: ["true"]}
      periodSeconds: 2
    livenessProbe:
      exec: {command: ["cat", "/tmp/healthy"]}
      initialDelaySeconds: 2
      periodSeconds: 2
      failureThreshold: 2
EOF
	wait_ready "probe-$S" || fail "readiness probe never passed" || return 1
	local n=0
	for _ in $(seq 60); do
		n="$(k get pod "probe-$S" -o jsonpath='{.status.containerStatuses[0].restartCount}')"
		[ "${n:-0}" -ge 1 ] && break
		sleep 2
	done
	[ "${n:-0}" -ge 1 ] || fail "liveness failure did not restart the container" || return 1
	wait_ready "probe-$S" || fail "not ready again after the restart"
}

t_service() {
	k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: web-$S, labels: {app: web-$S}}
spec:
  runtimeClassName: $1
  terminationGracePeriodSeconds: 2
  containers:
  - name: c
    image: $IMAGE
    command: ["sh", "-c", "mkdir /www && echo hello-$S > /www/index.html && exec httpd -f -p 8080 -h /www"]
    readinessProbe:
      tcpSocket: {port: 8080}
      periodSeconds: 2
---
apiVersion: v1
kind: Service
metadata: {name: web-$S}
spec:
  selector: {app: web-$S}
  ports: [{port: 80, targetPort: 8080}]
EOF
	wait_ready "web-$S" || return 1
	# The Service rule can lag the pod's readiness by a moment, so the client
	# retries; failed tries go to /dev/null to keep the log to the body.
	pod "client-$S" "$1" '["sh", "-c", "for i in $(seq 30); do wget -qO- -T 3 http://web-'"$S"'/ 2>/dev/null && exit 0; sleep 1; done; exit 1"]'
	wait_phase "client-$S" Succeeded 120 || fail "client could not reach the service" || return 1
	assert_eq "$(k logs "client-$S")" "hello-$S" "body via Service and cluster DNS"
}

t_oom() {
	pod "oom-$S" "$1" '["sh", "-c", "tail /dev/zero"]' \
		'    resources: {limits: {memory: 64Mi}, requests: {memory: 64Mi}}'
	wait_phase "oom-$S" Failed 180 || fail "pod did not fail: $(phase "oom-$S")" || return 1
	record reason "$(term "oom-$S" reason)"
	record exit_code "$(term "oom-$S" exitCode)"
	record log "$(k logs "oom-$S" 2>&1 | tail -3)"
	# gVisor caps the sandbox at the limit itself: the allocation fails with
	# ENOMEM inside the sandbox, before the host cgroup would OOM-kill
	# anything, so the app exits with its own error (busybox: status 1).
	assert_eq "$(term "oom-$S" exitCode)" 1 "exit code" || return 1
	k logs "oom-$S" | grep -q 'out of memory' || fail "no ENOMEM in the log"
}

t_stats() {
	pod "stats-$S" "$1" '["sh", "-c", "head -c 30000000 /dev/zero > /dev/shm/fill; sleep 3600"]'
	wait_ready "stats-$S" || return 1
	local node uid mem=""
	node="$(kubectl get nodes -o jsonpath='{.items[0].metadata.name}')"
	uid="$(k get pod "stats-$S" -o jsonpath='{.metadata.uid}')"
	for _ in $(seq 30); do
		kubectl get --raw "/api/v1/nodes/$node/proxy/stats/summary" >"$TDIR/summary.json" 2>/dev/null
		mem="$(jq -r --arg u "$uid" '.pods[] | select(.podRef.uid == $u) | .memory.workingSetBytes // empty' "$TDIR/summary.json")"
		[ -n "$mem" ] && [ "$mem" -gt 0 ] && break
		sleep 2
	done
	record pod_working_set "$mem"
	record container_cpu "$(jq -r --arg u "$uid" '.pods[] | select(.podRef.uid == $u) | .containers[0].cpu.usageNanoCores // empty' "$TDIR/summary.json")"
	[ -n "$mem" ] && [ "$mem" -gt 0 ] || fail "no pod memory in the kubelet summary"
}

t_graceful_delete() {
	k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata: {name: term-$S}
spec:
  runtimeClassName: $1
  terminationGracePeriodSeconds: 30
  containers:
  - name: c
    image: $IMAGE
    command: ["sh", "-c", "trap 'echo got-term; exit 0' TERM; while true; do sleep 1; done"]
EOF
	wait_ready "term-$S" || return 1
	local t0 took
	t0=$(date +%s)
	k delete pod "term-$S" --wait=true --timeout=60s >/dev/null || fail "delete timed out" || return 1
	took=$(($(date +%s) - t0))
	record delete_seconds "$took"
	[ "$took" -lt 20 ] || fail "delete took ${took}s: SIGTERM not delivered?"
}

t_pause_free() {
	# Shim mode has no pause container; task mode has one, in the sandbox.
	local t0 took
	t0=$(date +%s%N)
	pod "nopause-$S" "$1" '["sleep", "3600"]'
	wait_ready "nopause-$S" || return 1
	took=$((($(date +%s%N) - t0) / 1000000))
	record ready_ms "$took"
	# The image is already pulled; a slow start is the shim waiting on
	# something (it was 5 s in shim mode, a runsc output pipe).
	[ "$took" -lt 4000 ] || fail "pod took ${took} ms to become ready" || return 1
	local n
	n="$(k get pod "nopause-$S" -o jsonpath='{.status.containerStatuses[*].name}' | wc -w)"
	assert_eq "$n" 1 "containers reported"
}

# --- containerd restart: both RuntimeClasses at once --------------------------

# Pods that run through a containerd (k3s) restart: one keeps running, one
# exits while containerd is down, one exits after it is back.
t_containerd_restart() {
	local rc s p
	for rc in gvisor gvisor-shim; do
		s="${rc#gvisor}"; s="${s#-}"; s="${s:-task}"
		pod "long-$s" "$rc" '["sleep", "3600"]'
		pod "down-$s" "$rc" '["sh", "-c", "sleep 8; exit 4"]'
		pod "late-$s" "$rc" '["sh", "-c", "sleep 45; exit 5"]'
	done
	for s in task shim; do
		for p in long down late; do wait_ready "$p-$s" || return 1; done
	done
	local before after cid_before cid_after
	before="$(pgrep -f 'containerd-shim-runsc-v2.*-id' | sort | tr '\n' ' ')"
	cid_before="$(k get pod long-task long-shim -o jsonpath='{.items[*].status.containerStatuses[0].containerID}')"
	record shims_before "$before"
	log "stopping k3s"
	stop_k3s
	sleep 20
	record shims_while_down "$(pgrep -f 'containerd-shim-runsc-v2.*-id' | sort | tr '\n' ' ')"
	log "starting k3s again"
	start_k3s || fail "k3s did not come back" || return 1
	after="$(pgrep -f 'containerd-shim-runsc-v2.*-id' | sort | tr '\n' ' ')"
	record shims_after "$after"
	assert_eq "$after" "$before" "the same shims after the restart" || return 1
	# The node reads Ready from before the restart until its heartbeat
	# times out; wait until the new kubelet serves exec.
	for p in $(seq 60); do k exec long-task -- true >/dev/null 2>&1 && break; sleep 2; done
	for s in task shim; do
		wait_ready "long-$s" 60 || fail "long-$s not ready after restart" || return 1
		assert_eq "$(k get pod "long-$s" -o jsonpath='{.status.containerStatuses[0].restartCount}')" 0 \
			"long-$s restarts" || return 1
		assert_eq "$(k exec "long-$s" -- echo alive)" alive "exec into long-$s after restart" || return 1
		wait_phase "down-$s" Failed 60 || fail "down-$s: $(phase "down-$s")" || return 1
		assert_eq "$(term "down-$s" exitCode)" 4 "exit while containerd was down ($s)" || return 1
		wait_phase "late-$s" Failed 90 || fail "late-$s: $(phase "late-$s")" || return 1
		assert_eq "$(term "late-$s" exitCode)" 5 "exit after containerd came back ($s)" || return 1
	done
	cid_after="$(k get pod long-task long-shim -o jsonpath='{.items[*].status.containerStatuses[0].containerID}')"
	assert_eq "$cid_after" "$cid_before" "containers kept"
}

# --- stress: per RuntimeClass -------------------------------------------------

ctrd_fds() { ls "/proc/$(pgrep -o -x containerd)/fd" 2>/dev/null | wc -l; }
our_shims() { pgrep -fc 'containerd-shim-runsc-v2.*-id' || true; }

# remove_stopped_sandboxes: what kubelet's garbage collection does, 4 to
# 200 s after a pod is deleted. In shim mode the shim exits only then
# (ShutdownSandbox), so a leak check must not wait for kubelet.
remove_stopped_sandboxes() {
	"$OPT/bin/k3s" crictl pods --namespace "$NS" --state NotReady -q |
		xargs -r "$OPT/bin/k3s" crictl rmp >/dev/null 2>&1
}

# many_pods PREFIX N RC: applies N sleeping pods in one request.
many_pods() {
	local i
	for i in $(seq 1 "$2"); do
		printf '%s\n' "---" "apiVersion: v1" "kind: Pod" \
			"metadata: {name: $1-$i, labels: {stress: \"$1\"}}" \
			"spec:" "  runtimeClassName: $3" "  terminationGracePeriodSeconds: 1" \
			"  containers:" "  - name: c" "    image: $IMAGE" \
			'    command: ["sleep", "3600"]'
	done | k apply -f - >/dev/null
}

t_stress() {
	local fds0 t0 n=15 i bad grew
	# Start from no pods, so that every shim at the end is a leak.
	k delete pods,services --all --wait=true --timeout=120s >/dev/null 2>&1
	remove_stopped_sandboxes
	for i in $(seq 30); do [ "$(our_shims)" = 0 ] && break; sleep 1; done
	record shims_at_start "$(our_shims)"
	fds0="$(ctrd_fds)"
	record containerd_fds_before "$fds0"
	t0=$(date +%s)
	many_pods "st-$S" "$n" "$1"
	k wait --for=condition=Ready pod -l "stress=st-$S" --timeout=300s >/dev/null ||
		fail "not all $n pods became ready" || return 1
	record "pods_${n}_ready_seconds" "$(($(date +%s) - t0))"
	# 60 execs, 12 at a time, each checking its own answer.
	t0=$(date +%s)
	seq 1 60 | xargs -P 12 -I{} sh -c '
		p=st-'"$S"'-$(( ({} % '"$n"') + 1 ))
		out=$('"$OPT"'/bin/k3s kubectl -n '"$NS"' exec "$p" -- sh -c "echo \$(({} * 7))" 2>&1)
		[ "$out" = "$(({} * 7))" ] || { echo "exec {} on $p: $out"; exit 1; }
	' >"$TDIR/exec-errors.txt" 2>&1
	bad="$(grep -c '^exec ' "$TDIR/exec-errors.txt" || true)"
	record execs_60_seconds "$(($(date +%s) - t0))"
	record exec_failures "$bad"
	[ "$bad" = 0 ] || fail "$bad of 60 parallel execs failed" || return 1
	t0=$(date +%s)
	k delete pod -l "stress=st-$S" --wait=true --timeout=300s >/dev/null || fail "delete timed out" || return 1
	record "pods_${n}_delete_seconds" "$(($(date +%s) - t0))"
	# Churn: 5 rounds of 6 pods.
	t0=$(date +%s)
	for i in 1 2 3 4 5; do
		many_pods "ch-$S-$i" 6 "$1"
		k wait --for=condition=Ready pod -l "stress=ch-$S-$i" --timeout=180s >/dev/null ||
			fail "churn round $i: pods not ready" || return 1
		k delete pod -l "stress=ch-$S-$i" --wait=true --timeout=180s >/dev/null ||
			fail "churn round $i: delete timed out" || return 1
	done
	record churn_30_pods_seconds "$(($(date +%s) - t0))"
	remove_stopped_sandboxes
	for i in $(seq 30); do [ "$(our_shims)" = 0 ] && break; sleep 1; done
	record shims_left "$(our_shims)"
	record containerd_fds_after "$(ctrd_fds)"
	[ "$(our_shims)" = 0 ] || fail "$(our_shims) shims left after the churn" || return 1
	grew=$(($(ctrd_fds) - fds0))
	[ "$grew" -lt 50 ] || fail "containerd holds $grew more fds after 45 pods"
}

# --- runner ------------------------------------------------------------------

TESTS="t_logs_and_exit_code t_success t_exec t_init_container_and_shared_volume
	t_probes_restart t_service t_oom t_stats t_graceful_delete t_pause_free t_stress"
pass=0 failed=0

# run_test NAME RC: runs NAME with RC as $1 in a subshell and records it.
run_test() {
	local t="$1" rc="$2" name="$1[$2]" r took t0
	[ -n "$ONLY" ] && ! [[ "$name" =~ $ONLY ]] && return
	TDIR="$OUT/t/$t-$rc"
	mkdir -p "$TDIR"
	log "== $name"
	t0=$(date +%s)
	( set +e; "$t" "$rc" ) >"$TDIR/output.txt" 2>&1
	r=$?
	took=$(($(date +%s) - t0))
	if [ "$r" = 0 ]; then
		res=PASS; pass=$((pass + 1))
	else
		res=FAIL; failed=$((failed + 1))
		k describe pods >"$TDIR/describe.txt" 2>&1
		sed 's/^/    /' "$TDIR/output.txt" >&2
	fi
	printf '%s\t%s\t%s\t%ss\n' "$res" "$rc" "$t" "$took" | tee -a "$RESULTS" >&2
}

for rc in gvisor gvisor-shim; do
	S="${rc#gvisor}"; S="${S#-}"; S="${S:-task}"
	for t in $TESTS; do run_test "$t" "$rc"; done
	k delete pods,services --all --wait=true --timeout=120s >/dev/null 2>&1
done
# Last, as it restarts the cluster.
run_test t_containerd_restart both
k delete pods,services --all --wait=true --timeout=120s >/dev/null 2>&1

# Nothing of the shim may be left once every gVisor pod is gone.
log "== leak check"
leaks=""
for _ in $(seq 30); do
	leaks="$(pgrep -fa 'containerd-shim-runsc-v2|runsc-sandbox|runsc-gofer' || true)"
	[ -z "$leaks" ] && break
	sleep 2
done
# Per-container state is a leak. Kept per runsc root, not per container:
# the namespace directory, runsc's shared null-netns (bind-mounted), and the
# shim's cleanup-lock directory, whose per-container files must be gone.
left="$(find "$RUN/runsc" -mindepth 2 -not -path '*/null-netns' \
	-not -path '*/.shim-rootfs-cleanup' 2>/dev/null || true)"
mounts="$(grep -c "$RUN\|runsc" /proc/self/mountinfo || true)"
if [ -z "$leaks" ] && [ -z "$left" ]; then
	res=PASS; pass=$((pass + 1))
else
	res=FAIL; failed=$((failed + 1))
	{ echo "processes:"; echo "$leaks"; echo "runsc state:"; echo "$left"; } | tee "$OUT/leaks.txt" >&2
fi
echo "runsc mounts left: $mounts" >>"$OUT/leaks.txt"
printf '%s\t%s\t%s\t-\n' "$res" all leak_check | tee -a "$RESULTS" >&2

log "$pass passed, $failed failed; results in $OUT"
[ "$failed" = 0 ]
