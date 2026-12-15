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

# Downloads the integration-test dependencies into $DEST, checks them against
# the pinned checksums below and unpacks them in the layout that
# tools/install-test-deps.sh expects. Runs as a normal user.
#
#   tools/fetch-test-deps.sh DOWNLOAD_DIR
#   sudo tools/install-test-deps.sh DOWNLOAD_DIR
set -eu
DEST="${1:?usage: $0 DOWNLOAD_DIR}"

GVISOR=20261123.2
CRICTL=v1.37.0
CNI=v1.10.0
# Bundles containerd 2.3.7 (k3s fork), for the Kubernetes tests.
K3S=v1.37.3+k3s1

# fetch URL FILE SUM: download URL to FILE unless it is already there, then
# check it. A 128-hex-digit SUM is sha512, otherwise sha256.
fetch() {
	if [ ! -f "$2" ]; then
		curl -fsSL --retry 3 -o "$2.part" "$1"
		mv "$2.part" "$2"
	fi
	if [ "${#3}" = 128 ]; then tool=sha512sum; else tool=sha256sum; fi
	echo "$3  $2" | "$tool" -c --quiet - || {
		echo "checksum mismatch: $2" >&2
		exit 1
	}
}

d="$DEST/gvisor-release-$GVISOR"
mkdir -p "$d/extracted"
fetch "https://storage.googleapis.com/gvisor/releases/release/$GVISOR/x86_64/gvisor.tar.bz2" \
	"$d/gvisor.tar.bz2" \
	bd0c27a0ad9489d5df82bce740512311db01755e2bc5be66564bbdf8febddf8eec46881a1d02fc79f7b2d167b6a320dc7596259df4d20f2e8dcf36db2273e967
tar -xjf "$d/gvisor.tar.bz2" -C "$d/extracted"

for pair in \
	2.0.14:a2e461a5d99148e170ff050bbb3983e25a0408900204bd986009000a7cf50706 \
	2.1.9:0083d2a4c2e77eeb20e55b6d955822fb957ff386c0c23959c8b27f598317586c \
	2.4.2:35880c1dd4627e8ce56526bfabb39c144e83458ffdb197ce6f05d17d94d7d91e; do
	v="${pair%%:*}"
	d="$DEST/containerd-$v"
	mkdir -p "$d/x"
	fetch "https://github.com/containerd/containerd/releases/download/v$v/containerd-$v-linux-amd64.tar.gz" \
		"$d/containerd-$v-linux-amd64.tar.gz" "${pair#*:}"
	tar -xzf "$d/containerd-$v-linux-amd64.tar.gz" -C "$d/x"
done

d="$DEST/crictl"
mkdir -p "$d/bin"
fetch "https://github.com/kubernetes-sigs/cri-tools/releases/download/$CRICTL/crictl-$CRICTL-linux-amd64.tar.gz" \
	"$d/crictl-$CRICTL-linux-amd64.tar.gz" \
	67c983ee8a6bbce73d39a186e633c5fe4f8a70e62171ac3bd92a9c1b2c601670
tar -xzf "$d/crictl-$CRICTL-linux-amd64.tar.gz" -C "$d/bin"

d="$DEST/cni-plugins"
mkdir -p "$d/bin"
fetch "https://github.com/containernetworking/plugins/releases/download/$CNI/cni-plugins-linux-amd64-$CNI.tgz" \
	"$d/cni-plugins-linux-amd64-$CNI.tgz" \
	ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853
tar -xzf "$d/cni-plugins-linux-amd64-$CNI.tgz" -C "$d/bin"

d="$DEST/k3s"
mkdir -p "$d"
fetch "https://github.com/k3s-io/k3s/releases/download/$(echo "$K3S" | sed 's/+/%2B/')/k3s" \
	"$d/k3s" \
	08ff1663d3e1aa392785c3d8928a33b296ccb6753037e00b490ce35a9810ec3c

echo "fetched into $DEST"
