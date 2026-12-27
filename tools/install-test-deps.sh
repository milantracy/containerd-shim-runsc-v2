#!/bin/sh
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

# Installs the integration-test dependencies, already downloaded and
# checksum-verified into $SRC, under /opt/shim-test as root-owned files.
# Binaries that containerd runs as root must not be writable by the user.
# Nothing in /usr, /etc or the running system containerd is touched: the
# tests start their own containerd instances with their own sockets and
# state directories under /run/shim-test and /var/lib/shim-test.
#
#   tools/fetch-test-deps.sh ~/shim-test-deps
#   sudo tools/install-test-deps.sh ~/shim-test-deps
set -eu
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
SRC="${1:?usage: $0 DOWNLOAD_DIR}"
DST=/opt/shim-test

install -d -m 0755 "$DST" "$DST/bin" "$DST/cni/bin" "$DST/gvisor"
GV="${GVISOR_DIR:-$SRC/gvisor-release-20261123.2}/extracted"
install -m 0755 "$GV/runsc" "$DST/bin/runsc"
install -m 0755 "$GV/containerd-shim-runsc-v1" "$DST/bin/containerd-shim-runsc-v1-go"
# runsc looks for its helper binaries next to itself (gvisorbinaries).
if [ -d "$GV/gvisor-bin" ]; then
	install -d -m 0755 "$DST/bin/gvisor-bin"
	for f in "$GV"/gvisor-bin/*; do
		install -m 0755 "$f" "$DST/bin/gvisor-bin/"
	done
fi
install -m 0755 "$SRC/crictl/bin/crictl" "$DST/bin/crictl"
install -m 0755 "$SRC/k3s/k3s" "$DST/bin/k3s"
for f in bridge host-local loopback portmap; do
	install -m 0755 "$SRC/cni-plugins/bin/$f" "$DST/cni/bin/$f"
done
# containerd main is there only after tools/build-containerd-main.sh.
VERSIONS="2.0.14 2.1.9 2.4.2"
[ -d "$SRC/containerd-main/x/bin" ] && VERSIONS="$VERSIONS main"
for v in $VERSIONS; do
	install -d -m 0755 "$DST/containerd-$v"
	for f in containerd ctr containerd-shim-runc-v2; do
		install -m 0755 "$SRC/containerd-$v/x/bin/$f" "$DST/containerd-$v/$f"
	done
done
chown -R root:root "$DST"
echo "installed into $DST:"
"$DST/bin/runsc" --version | head -1
for v in $VERSIONS; do "$DST/containerd-$v/containerd" --version; done
"$DST/bin/crictl" --version
"$DST/bin/k3s" --version | head -1
