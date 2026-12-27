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

# Shared by the integration suite and the benchmark. Runs a private
# containerd instance so the system containerd is never touched:
#
#   state:   /run/shim-test/<inst>       (sockets, runsc root, shim config)
#   data:    /var/lib/shim-test/<inst>   (content store, snapshots, pod logs)
#
# Source with these set: INST, SHIM (go|rust|/abs/path), CTRD_VERSION,
# OUT (results directory).

OPT=/opt/shim-test
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${IMAGE:-docker.io/library/busybox:1.37.0}"
PAUSE_IMAGE="${PAUSE_IMAGE:-registry.k8s.io/pause:3.10}"
NS=shimtest

RUN_DIR="/run/shim-test/$INST"
VAR_DIR="/var/lib/shim-test/$INST"
SOCK="$RUN_DIR/containerd.sock"
CTRD_DIR="$OPT/containerd-$CTRD_VERSION"
SHIM_CFG="$RUN_DIR/runsc.toml"
RUNSC_ROOT="$RUN_DIR/runsc"

die() { echo "error: $*" >&2; exit 1; }

require_root() { [ "$(id -u)" = 0 ] || die "run with sudo"; }

# resolve_shim go|rust|PATH: prints the absolute shim path. For rust, copies
# the release build into $OPT as a root-owned file first.
resolve_shim() {
	case "$1" in
	go) echo "$OPT/bin/containerd-shim-runsc-v1-go" ;;
	rust)
		local src="$REPO/target/release/containerd-shim-runsc-v2"
		[ -x "$src" ] || die "build it first: cargo build --release -p containerd-shim-runsc-v2"
		install -o root -g root -m 0755 "$src" "$OPT/bin/containerd-shim-runsc-v2"
		echo "$OPT/bin/containerd-shim-runsc-v2"
		;;
	rust-base)
		# The Rust shim before a change, for A/B runs: build the base
		# commit into target/base (see .github/workflows/bench.yml).
		local src="$REPO/target/base/containerd-shim-runsc-v2"
		[ -x "$src" ] || die "no base build at $src"
		install -o root -g root -m 0755 "$src" "$OPT/bin/containerd-shim-runsc-v2-base"
		echo "$OPT/bin/containerd-shim-runsc-v2-base"
		;;
	/*) echo "$1" ;;
	*) die "--shim must be go, rust, rust-base, or an absolute path" ;;
	esac
}

# The Go shim is io.containerd.runsc.v1; the Rust shim is
# io.containerd.runsc.v2 (binary containerd-shim-runsc-v2), so both can be
# installed side by side. runtime_path points at the binary either way.
runtime_type_of() {
	case "$(basename "$1")" in
	containerd-shim-runsc-v1*) echo io.containerd.runsc.v1 ;;
	*) echo io.containerd.runsc.v2 ;;
	esac
}

# write_configs SHIM_PATH DEBUG(0|1): containerd config.toml, the shim's
# runsc.toml (passed as ConfigPath, as gVisor's docs configure it), and CNI.
write_configs() {
	local shim="$1" debug="$2" rtype
	rtype="$(runtime_type_of "$shim")"
	mkdir -p "$RUN_DIR/cni" "$RUN_DIR/bin" "$RUNSC_ROOT" "$VAR_DIR" "$OUT/logs"
	# After a restart containerd reloads a task's shim by resolving its
	# runtime type (io.containerd.runsc.v1 -> containerd-shim-runsc-v1) on
	# PATH unless the bundle recorded runtime_path, which CRI containers
	# grouped into the pod's shim do not. Put the shim under test there.
	ln -sfn "$shim" "$RUN_DIR/bin/containerd-shim-$(echo "${rtype#io.containerd.}" | tr . -)"
	local bin_dirs='bin_dirs = ["'"$OPT"'/cni/bin"]'
	[ "${CTRD_VERSION%%.*}.$(echo "$CTRD_VERSION" | cut -d. -f2)" = "2.0" ] && bin_dirs='bin_dir = "'"$OPT"'/cni/bin"'

	# crictl warns about a missing /etc/crictl.yaml; the flags set everything.
	printf 'runtime-endpoint: unix://%s\nimage-endpoint: unix://%s\n' "$SOCK" "$SOCK" >"$RUN_DIR/crictl.yaml"

	cat >"$RUN_DIR/config.toml" <<EOF
version = 3
root = "$VAR_DIR/root"
state = "$RUN_DIR/state"
[grpc]
  address = "$SOCK"
[ttrpc]
  address = "$SOCK.ttrpc"
[debug]
  address = "$RUN_DIR/debug.sock"
  level = "$([ "$debug" = 1 ] && echo debug || echo info)"
[plugins."io.containerd.internal.v1.opt"]
  path = "$VAR_DIR/opt"
[plugins."io.containerd.nri.v1.nri"]
  disable = true
[plugins."io.containerd.grpc.v1.cri"]
  stream_server_address = "127.0.0.1"
  stream_server_port = "0"
[plugins."io.containerd.cri.v1.images".pinned_images]
  sandbox = "$PAUSE_IMAGE"
[plugins."io.containerd.cri.v1.runtime"]
  [plugins."io.containerd.cri.v1.runtime".cni]
    $bin_dirs
    conf_dir = "$RUN_DIR/cni"
  [plugins."io.containerd.cri.v1.runtime".containerd]
    default_runtime_name = "runsc"
  # The default pod-sandbox mode: CRI runs a pause container through the task
  # API. Both shims must pass.
  [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc]
    runtime_type = "$rtype"
    runtime_path = "$shim"
  [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc.options]
    TypeUrl = "io.containerd.runsc.v1.options"
    ConfigPath = "$SHIM_CFG"
  # Shim-mode sandboxer: CRI drives the shim's Sandbox API, no pause
  # container. Only the Rust shim implements it; Go returns Unimplemented.
  [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc-shim]
    runtime_type = "$rtype"
    runtime_path = "$shim"
    sandboxer = "shim"
    # From containerd 2.5 the pod annotations a sandbox shim gets are the
    # ones listed here; before, the shim filters them itself.
    pod_annotations = ["io.kubernetes.cri.shimtest"]
  [plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runsc-shim.options]
    TypeUrl = "io.containerd.runsc.v1.options"
    ConfigPath = "$SHIM_CFG"
EOF

	{
		echo "binary_name = \"$OPT/bin/runsc\""
		echo "root = \"$RUNSC_ROOT\""
		if [ "$debug" = 1 ]; then
			echo "log_level = \"debug\""
			echo "log_path = \"$OUT/logs/shim/%ID%.log\""
			echo "[runsc_config]"
			echo "  debug = \"true\""
			echo "  debug-log = \"$OUT/logs/runsc/%ID%/\""
		fi
	} >"$SHIM_CFG"

	cat >"$RUN_DIR/cni/10-shimtest.conflist" <<EOF
{
  "cniVersion": "1.0.0",
  "name": "shimtest",
  "plugins": [
    {"type": "bridge", "bridge": "shimtest0", "isGateway": true, "ipMasq": false,
     "ipam": {"type": "host-local", "dataDir": "$VAR_DIR/cni-ipam",
              "ranges": [[{"subnet": "10.231.0.0/16"}]], "routes": [{"dst": "0.0.0.0/0"}]}},
    {"type": "loopback"}
  ]
}
EOF
}

CTRD_PID=
start_containerd() {
	[ -S "$SOCK" ] && ctr version >/dev/null 2>&1 && die "a containerd is already serving $SOCK"
	rm -f "$SOCK" "$SOCK.ttrpc" "$RUN_DIR/containerd.pid"
	# In its own session, so a test that restarts containerd and then times
	# out (timeout kills its process group) does not take containerd along.
	setsid sh -c 'echo $$ >"$1"; shift; exec "$@"' sh "$RUN_DIR/containerd.pid" \
		env PATH="$RUN_DIR/bin:$OPT/bin:$CTRD_DIR:$PATH" "$CTRD_DIR/containerd" --config "$RUN_DIR/config.toml" \
		>>"$OUT/logs/containerd.log" 2>&1 </dev/null &
	local i
	for i in $(seq 1 150); do
		ctr version >/dev/null 2>&1 && { CTRD_PID="$(cat "$RUN_DIR/containerd.pid")"; return 0; }
		if [ -s "$RUN_DIR/containerd.pid" ] && ! kill -0 "$(cat "$RUN_DIR/containerd.pid")" 2>/dev/null; then
			die "containerd exited; see $OUT/logs/containerd.log"
		fi
		sleep 0.1
	done
	die "containerd did not come up"
}

# stop_containerd: SIGTERM, as systemd stops it. Shims keep running.
stop_containerd() {
	local pid
	pid="$(cat "$RUN_DIR/containerd.pid" 2>/dev/null)" || return 0
	kill "$pid" 2>/dev/null || return 0
	local i
	for i in $(seq 1 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
	kill -9 "$pid" 2>/dev/null || true
	rm -f "$RUN_DIR/containerd.pid"
}

ctr() { "$CTRD_DIR/ctr" -a "$SOCK" -n "$NS" "$@"; }
ctrk() { "$CTRD_DIR/ctr" -a "$SOCK" -n k8s.io "$@"; }
crictl() { "$OPT/bin/crictl" --config "$RUN_DIR/crictl.yaml" --runtime-endpoint "unix://$SOCK" --image-endpoint "unix://$SOCK" --timeout 60s "$@"; }

# ctr run with the shim under test.
ctr_run() { ctr run --runtime "$SHIM_PATH" --runtime-config-path "$SHIM_CFG" "$@"; }

# Each step must succeed: a function returns only its last status.
pull_images() {
	{ ctr images ls -q | grep -qx "$IMAGE"; } || ctr images pull "$IMAGE" >/dev/null || return 1
	crictl inspecti "$IMAGE" >/dev/null 2>&1 || crictl pull "$IMAGE" >/dev/null || return 1
	crictl inspecti "$PAUSE_IMAGE" >/dev/null 2>&1 || crictl pull "$PAUSE_IMAGE" >/dev/null || return 1
}

# Processes of the shim under test, one pid per line.
shim_pids() { pgrep -f "^$SHIM_PATH " || true; }
# Shims started by this containerd instance (their -address is $SOCK).
shim_pids_here() {
	local p
	for p in $(shim_pids); do
		tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null | grep -q -- "-address $SOCK " && echo "$p"
	done
}
runsc_pids_here() { pgrep -f -- "--root=$RUNSC_ROOT|--root $RUNSC_ROOT" || true; }

# Removes every task, container and pod of this instance.
cleanup_all() {
	local id
	for id in $(crictl pods -q 2>/dev/null); do crictl stopp "$id" >/dev/null 2>&1; crictl rmp -f "$id" >/dev/null 2>&1; done
	for id in $(ctr task ls -q 2>/dev/null); do ctr task kill -a -s KILL "$id" >/dev/null 2>&1; done
	sleep 0.5
	for id in $(ctr task ls -q 2>/dev/null); do ctr task delete -f "$id" >/dev/null 2>&1; done
	for id in $(ctr containers ls -q 2>/dev/null); do ctr containers delete "$id" >/dev/null 2>&1; done
}

# Kills anything left over, after containerd is stopped.
kill_leftovers() {
	local p
	for p in $(shim_pids_here) $(runsc_pids_here); do kill -9 "$p" 2>/dev/null; done
	grep -o " $RUN_DIR/[^ ]*\| $VAR_DIR/[^ ]*" /proc/self/mountinfo | sort -r | while read -r m; do umount -l "$m" 2>/dev/null; done
}

# Hands the results to the invoking user so they can be read without root.
own_results() { [ -n "${SUDO_UID:-}" ] && chown -R "$SUDO_UID:$SUDO_GID" "$OUT" || true; }
