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

# Regenerates the OCI features JSON that `containerd-shim-runsc-v2 -info`
# reports. The Go shim compiles in specutils.Features() from the gVisor tree
# it is built from; `runsc features` prints the same struct. Run this with a
# runsc built from the gVisor commit this shim tracks:
#
#   tools/gen-features.sh /path/to/runsc
#
# The output is compacted to match Go's json.Marshal, which is how typeurl
# encodes the value inside the RuntimeInfo Any.
set -eu
runsc="${1:-runsc}"
out="$(dirname "$0")/../crates/containerd-shim-runsc-v2/src/features.json"
# runsc reports cgroup v1 supported and v2 not (specutils.Features); this
# shim runs only on cgroup v2 hosts, so report that instead.
"$runsc" features | python3 -c 'import json,sys; f=json.load(sys.stdin); f.setdefault("linux",{}).setdefault("cgroup",{}).update(v1=False, v2=True); sys.stdout.write(json.dumps(f, separators=(",", ":")))' > "$out"
echo "wrote $out"
