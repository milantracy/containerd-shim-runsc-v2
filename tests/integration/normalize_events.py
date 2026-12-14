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

"""Normalizes `ctr events` output so two runs can be diffed.

Input lines look like
  2026-11-29 01:02:03.123456789 +0000 UTC k8s.io /tasks/exit {"container_id":...}
Output keeps the namespace, topic and event body, in order, and replaces
values that differ between runs: timestamps, pids, random 64-hex ids (named
ID1, ID2, ... in order of first appearance), bundle paths and IPs.

Usage: python3 -I normalize_events.py < events.raw > events.norm
"""

import json
import re
import sys

LINE = re.compile(r"^\S+ \S+ [+-]\d{4} \S+ (\S+) (\S+) ?(.*)$")
HEX64 = re.compile(r"\b[0-9a-f]{64}\b")
IP = re.compile(r"\b\d{1,3}(\.\d{1,3}){3}\b")
ids = {}


def name_id(m):
    return ids.setdefault(m.group(0), "ID%d" % (len(ids) + 1))


def scrub(v, key=""):
    if isinstance(v, dict):
        return {k: scrub(x, k) for k, x in sorted(v.items())}
    if isinstance(v, list):
        return [scrub(x, key) for x in v]
    if key in ("pid",) and isinstance(v, int):
        return "PID" if v else 0
    if key in ("exited_at", "timestamp", "created_at"):
        return "TS"
    if isinstance(v, str):
        v = HEX64.sub(name_id, v)
        v = IP.sub("IP", v)
        v = re.sub(r"/(run|var/lib)/shim-test/[^/\s\"]+", "/STATE", v)
        return v
    return v


for raw in sys.stdin:
    m = LINE.match(raw.rstrip("\n"))
    if not m:
        continue
    ns, topic, body = m.groups()
    try:
        ev = scrub(json.loads(body)) if body else {}
    except ValueError:
        ev = scrub(body)
    # Image and snapshot events come from containerd, not the shim.
    if topic.startswith(("/images/", "/snapshot/", "/content/")):
        continue
    print(ns, topic, json.dumps(ev, sort_keys=True))
