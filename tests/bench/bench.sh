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

# Benchmark: Go shim vs Rust shim on the same containerd, runsc and image.
# Shims alternate within every round (A B C, then C B A) so drift in the machine
# hits all equally. See tests/README.md.
#
#   sudo tests/bench/bench.sh [--shims go,rust-base,rust] [--rounds 20] [--pods 10]
#                             [--mem-rounds 3] [--containerd 2.1.9]
set -uo pipefail

SHIMS=go,rust
ROUNDS=20
PODS=10
MEM_ROUNDS=3
CTRD_VERSION=2.1.9
while [ $# -gt 0 ]; do
	case "$1" in
	--shims) SHIMS="$2"; shift 2 ;;
	--rounds) ROUNDS="$2"; shift 2 ;;
	--pods) PODS="$2"; shift 2 ;;
	--mem-rounds) MEM_ROUNDS="$2"; shift 2 ;;
	--containerd) CTRD_VERSION="$2"; shift 2 ;;
	-h|--help) sed -n '20,21p' "$0"; exit 0 ;;
	*) echo "unknown argument $1" >&2; exit 2 ;;
	esac
done

HERE="$(cd "$(dirname "$0")" && pwd)"
INST=bench
OUT=/nonexistent
# shellcheck source=../lib.sh
source "$HERE/../lib.sh"
require_root
OUT="$REPO/test-results/bench-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"
IFS=, read -r -a SHIM_NAMES <<<"$SHIMS"
declare -A SHIM_OF
for s in "${SHIM_NAMES[@]}"; do SHIM_OF[$s]="$(resolve_shim "$s")" || exit 1; done

{
	for s in "${SHIM_NAMES[@]}"; do
		echo "shim $s: ${SHIM_OF[$s]} sha256 $(sha256sum "${SHIM_OF[$s]}" | cut -d' ' -f1) size $(stat -c %s "${SHIM_OF[$s]}")"
	done
	echo "containerd: $("$CTRD_DIR/containerd" --version)"
	echo "runsc: $("$OPT/bin/runsc" --version | head -1)"
	echo "kernel: $(uname -r)"
	echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-) x $(nproc)"
	echo "governor: $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo n/a)"
	echo "rounds=$ROUNDS pods=$PODS mem_rounds=$MEM_ROUNDS"
	echo "date: $(date -u +%FT%TZ)"
} | tee "$OUT/env.txt"

# The shim under test is chosen per command: ctr takes --runtime PATH, and
# CRI gets one runtime handler per shim (runsc-<name>), all in pod-sandbox
# mode with logging at the default level.
SHIM_PATH="${SHIM_OF[${SHIM_NAMES[0]}]}"
stop_containerd; kill_leftovers
write_configs "$SHIM_PATH" 0
for s in "${SHIM_NAMES[@]}"; do
	cat >>"$RUN_DIR/config.toml" <<EOF
[plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc-$s]
  runtime_type = "$(runtime_type_of "${SHIM_OF[$s]}")"
  runtime_path = "${SHIM_OF[$s]}"
[plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc-$s.options]
  TypeUrl = "io.containerd.runsc.v1.options"
  ConfigPath = "$SHIM_CFG"
EOF
done
start_containerd
pull_images || die "image pull failed (needs network)"
trap 'cleanup_all; stop_containerd; kill_leftovers; own_results' EXIT

echo "round,shim,metric,value" >"$OUT/raw.csv"
emit() { echo "$1,$2,$3,$4" >>"$OUT/raw.csv"; }
now_ns() { date +%s%N; }
ms_since() { echo $(( ($(now_ns) - $1) / 1000 )) | awk '{printf "%.1f", $1 / 1000}'; }

# Shim cold start with no container (pure shim cost, no runsc).
bench_shim_start() {
	# Separate lines: bash expands every word of a `local` before assigning.
	local r="$1" s="$2"
	local b="$VAR_DIR/bundles/start-$s-$r"
	mkdir -p "$b"
	echo '{"ociVersion": "1.0.2", "annotations": {}}' >"$b/config.json"
	local j
	j="$(python3 -I "$HERE/shim_start.py" "${SHIM_OF[$s]}" "$b" "$RUN_DIR/bench-start.sock" "$SOCK.ttrpc" "start-$s-$r")" || {
		echo "shim_start $s failed: $j" >&2; return
	}
	local k
	for k in start_ms ready_ms rss_kb pss_kb threads fds; do
		emit "$r" "$s" "idle_shim_$k" "$(echo "$j" | jq -r ".$k")"
	done
	rm -rf "$b"
}

# One container through ctr: run -d (create + start), then kill + delete.
bench_ctr() {
	local r="$1" s="$2"
	local id="b-$s-$r" t
	t=$(now_ns)
	ctr run -d --runtime "${SHIM_OF[$s]}" --runtime-config-path "$SHIM_CFG" "$IMAGE" "$id" sleep 100000 >/dev/null || { echo "ctr run $s failed" >&2; return; }
	emit "$r" "$s" ctr_run_d_ms "$(ms_since "$t")"
	local spid; spid="$(pgrep -f "^${SHIM_OF[$s]} .*-id $id( |$)" | head -1)"
	if [ -n "$spid" ]; then
		emit "$r" "$s" ctr_shim_rss_kb "$(awk '/^VmRSS/ {print $2}' "/proc/$spid/status")"
		emit "$r" "$s" ctr_shim_threads "$(awk '/^Threads/ {print $2}' "/proc/$spid/status")"
	fi
	t=$(now_ns)
	ctr task kill -s KILL "$id"
	local i; for i in $(seq 1 200); do [ "$(ctr task ls | awk -v id="$id" '$1==id {print $3}')" = STOPPED ] && break; sleep 0.01; done
	ctr task delete "$id" >/dev/null 2>&1
	ctr container delete "$id"
	emit "$r" "$s" ctr_kill_delete_ms "$(ms_since "$t")"
}

pod_cfg() {
	cat <<EOF
{"metadata": {"name": "$1", "namespace": "bench", "uid": "uid-$1", "attempt": 0},
 "hostname": "$1", "log_directory": "$VAR_DIR/pods/$1", "linux": {}}
EOF
}
ctr_cfg() {
	cat <<EOF
{"metadata": {"name": "c"}, "image": {"image": "$IMAGE"}, "command": ["sleep", "100000"],
 "log_path": "c.log", "linux": {}}
EOF
}

# One pod with one container through CRI.
bench_pod() {
	local r="$1" s="$2"
	local name="p-$s-$r" t pod c
	pod_cfg "$name" >"$OUT/pod.json"; ctr_cfg >"$OUT/ctr.json"
	t=$(now_ns)
	pod="$(crictl runp --runtime "runsc-$s" "$OUT/pod.json")" || { echo "runp $s failed" >&2; return; }
	emit "$r" "$s" cri_runp_ms "$(ms_since "$t")"
	t=$(now_ns)
	c="$(crictl create "$pod" "$OUT/ctr.json" "$OUT/pod.json")" && crictl start "$c" >/dev/null
	emit "$r" "$s" cri_create_start_ms "$(ms_since "$t")"
	# Exec (CRI ExecSync: exec, start, wait, delete through the shim) and
	# Stats (runsc events --stats), a few times each.
	local i
	for i in 1 2 3 4 5; do
		t=$(now_ns)
		crictl exec --sync "$c" true >/dev/null 2>&1 && emit "$r" "$s" cri_exec_sync_ms "$(ms_since "$t")"
		t=$(now_ns)
		crictl stats -o json "$c" >/dev/null 2>&1 && emit "$r" "$s" cri_stats_ms "$(ms_since "$t")"
	done
	t=$(now_ns)
	crictl stopp "$pod" >/dev/null && crictl rmp "$pod" >/dev/null
	emit "$r" "$s" cri_stopp_rmp_ms "$(ms_since "$t")"
}

# PODS idle pods of CTRS containers each (default 1): memory of all shims
# of this shim type divided by PODS, as metrics PREFIX_*. PSS splits shared
# pages (binary text, libraries) between the shim processes, so it is the
# per-pod cost on a busy node.
bench_mem() {
	local r="$1" s="$2" ctrs="${3:-1}" m="${4:-mem}" i j pods=()
	for i in $(seq 1 "$PODS"); do
		pod_cfg "$m-$s-$r-$i" >"$OUT/pod-$i.json"
		local p; p="$(crictl runp --runtime "runsc-$s" "$OUT/pod-$i.json")" || continue
		for j in $(seq 1 "$ctrs"); do
			ctr_cfg | sed "s/\"name\": \"c\"/\"name\": \"c$j\"/; s/\"c.log\"/\"c$j.log\"/" >"$OUT/ctr.json"
			local c; c="$(crictl create "$p" "$OUT/ctr.json" "$OUT/pod-$i.json")" && crictl start "$c" >/dev/null
		done
		pods+=("$p")
	done
	sleep 10
	local pids; pids="$(pgrep -f "^${SHIM_OF[$s]} " | tr '\n' ' ')"
	local n=0 rss=0 pss=0 thr=0 p
	for p in $pids; do
		n=$((n + 1))
		rss=$((rss + $(awk '/^VmRSS/ {print $2}' "/proc/$p/status")))
		thr=$((thr + $(awk '/^Threads/ {print $2}' "/proc/$p/status")))
		pss=$((pss + $(awk '/^Pss:/ {print $2}' "/proc/$p/smaps_rollup")))
	done
	local np=${#pods[@]}
	if [ "$np" -gt 0 ]; then
		emit "$r" "$s" "${m}_shims_per_pod" "$(awk -v a="$n" -v b="$np" 'BEGIN {printf "%.2f", a / b}')"
		emit "$r" "$s" "${m}_shim_rss_per_pod_kb" "$((rss / np))"
		emit "$r" "$s" "${m}_shim_pss_per_pod_kb" "$((pss / np))"
		emit "$r" "$s" "${m}_shim_threads_per_pod" "$(awk -v a="$thr" -v b="$np" 'BEGIN {printf "%.1f", a / b}')"
		# Context: the runsc processes of these pods.
		# `runsc wait` processes are counted apart: the shim decides how
		# many there are (one per container, or none for a container that
		# owns its sandbox; DESIGN §10 item 18).
		local rp=0 rn=0 wp=0 wn=0 k
		for p in $(runsc_pids_here); do
			k="$(awk '/^Pss:/ {print $2}' "/proc/$p/smaps_rollup" 2>/dev/null || echo 0)"
			rp=$((rp + k)) rn=$((rn + 1))
			if tr '\0' '\n' <"/proc/$p/cmdline" 2>/dev/null | grep -qx wait; then wp=$((wp + k)) wn=$((wn + 1)); fi
		done
		emit "$r" "$s" "${m}_runsc_pss_per_pod_kb" "$((rp / np))"
		emit "$r" "$s" "${m}_runsc_procs_per_pod" "$(awk -v a="$rn" -v b="$np" 'BEGIN {printf "%.2f", a / b}')"
		emit "$r" "$s" "${m}_runsc_wait_procs_per_pod" "$(awk -v a="$wn" -v b="$np" 'BEGIN {printf "%.2f", a / b}')"
		emit "$r" "$s" "${m}_runsc_wait_pss_per_pod_kb" "$((wp / np))"
		emit "$r" "$s" "${m}_total_pss_per_pod_kb" "$(((pss + rp) / np))"
	fi
	for p in "${pods[@]}"; do crictl stopp "$p" >/dev/null; crictl rmp "$p" >/dev/null; done
}

order() { # alternate the shim order each round
	if (( $1 % 2 )); then printf '%s\n' "${SHIM_NAMES[@]}"; else printf '%s\n' "${SHIM_NAMES[@]}" | tac; fi
}

# One warm-up round, not recorded: fills page caches and image layers.
for s in "${SHIM_NAMES[@]}"; do bench_ctr 0 "$s"; bench_pod 0 "$s"; done
sed -i '2,$d' "$OUT/raw.csv"

for r in $(seq 1 "$ROUNDS"); do
	echo "round $r/$ROUNDS"
	for s in $(order "$r"); do
		bench_shim_start "$r" "$s"
		bench_ctr "$r" "$s"
		bench_pod "$r" "$s"
	done
done
for r in $(seq 1 "$MEM_ROUNDS"); do
	echo "memory round $r/$MEM_ROUNDS ($PODS pods per shim)"
	for s in $(order "$r"); do
		bench_mem "$r" "$s" 1 mem
		bench_mem "$r" "$s" 3 mem3ctr
	done
done

python3 -I "$HERE/stats.py" "$OUT/raw.csv" >"$OUT/summary.md"
cat "$OUT/summary.md"
echo "Results: $OUT"
