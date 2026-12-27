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

# Builds containerd from its main branch at the commit pinned below, into
# DOWNLOAD_DIR/containerd-main, where tools/install-test-deps.sh picks it up
# as version "main". It is how the tests cover what containerd has not
# released yet: the sandbox config and attachments of 2.5. Needs git, make
# and the Go version in containerd's go.mod. Runs as a normal user.
#
#   tools/build-containerd-main.sh DOWNLOAD_DIR
set -eu
DEST="${1:?usage: $0 DOWNLOAD_DIR}"

# The commit the vendored sandbox protos come from (crates/shim-protos).
COMMIT=8a19275eac2b844abe9bfbff0625dee7f2d20d23

d="$DEST/containerd-main"
if [ "$(cat "$d/commit" 2>/dev/null)" = "$COMMIT" ] && [ -x "$d/x/bin/containerd" ]; then
	echo "containerd $COMMIT is already built in $d"
	exit 0
fi
rm -rf "$d"
mkdir -p "$d/src" "$d/x/bin"
git -C "$d/src" init -q
git -C "$d/src" fetch -q --depth 1 https://github.com/containerd/containerd "$COMMIT"
git -C "$d/src" checkout -q FETCH_HEAD
[ "$(git -C "$d/src" rev-parse HEAD)" = "$COMMIT" ] || { echo "unexpected commit" >&2; exit 1; }
make -C "$d/src" bin/containerd bin/ctr bin/containerd-shim-runc-v2 VERSION="main-$(echo "$COMMIT" | cut -c1-9)" REVISION="$COMMIT"
for f in containerd ctr containerd-shim-runc-v2; do
	cp "$d/src/bin/$f" "$d/x/bin/$f"
done
rm -rf "$d/src"
echo "$COMMIT" >"$d/commit"
echo "built containerd $COMMIT into $d"
