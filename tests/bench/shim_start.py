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

"""Measures one shim cold start the way containerd performs it, without a
container: run `<shim> ... start` in a bundle directory, then call the
daemon over ttrpc until it answers. Then measures the idle daemon.

Prints one JSON object:
  start_ms   `start` invoked -> it printed the bootstrap JSON and exited
  ready_ms   `start` invoked -> the daemon answered its first ttrpc request
  rss_kb, pss_kb, threads, fds   of the idle daemon after --idle seconds

Usage: python3 -I shim_start.py SHIM BUNDLE CONTAINERD_ADDRESS TTRPC_ADDRESS ID
"""

import json
import os
import socket
import struct
import subprocess
import sys
import threading
import time


def pb_string(field, s):
    b = s.encode()
    return bytes([field << 3 | 2]) + varint(len(b)) + b


def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out += bytes([b | 0x80])
        else:
            return out + bytes([b])


def ttrpc_call(path, service, method, payload, stream_id=1, timeout=5.0):
    """One ttrpc unary call; returns once any response frame arrives."""
    req = pb_string(1, service) + pb_string(2, method)
    req += bytes([3 << 3 | 2]) + varint(len(payload)) + payload
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall(struct.pack(">IIBB", len(req), stream_id, 1, 0) + req)
        hdr = b""
        while len(hdr) < 10:
            chunk = s.recv(10 - len(hdr))
            if not chunk:
                raise ConnectionError("closed")
            hdr += chunk
        return hdr
    finally:
        s.close()


def proc_stats(pid):
    st = {}
    with open("/proc/%d/status" % pid) as f:
        for line in f:
            k, _, v = line.partition(":")
            if k in ("VmRSS", "Threads"):
                st[k] = int(v.split()[0])
    pss = 0
    with open("/proc/%d/smaps_rollup" % pid) as f:
        for line in f:
            if line.startswith("Pss:"):
                pss = int(line.split()[1])
    return {
        "rss_kb": st.get("VmRSS", 0),
        "pss_kb": pss,
        "threads": st.get("Threads", 0),
        "fds": len(os.listdir("/proc/%d/fd" % pid)),
    }


def main():
    shim, bundle, address, ttrpc_address, cid = sys.argv[1:6]
    idle = float(os.environ.get("IDLE_SECONDS", "2"))
    os.chdir(bundle)
    # containerd creates the `log` FIFO and reads it; the daemon blocks
    # opening it otherwise.
    if not os.path.exists("log"):
        os.mkfifo("log", 0o700)
    logfd = os.open("log", os.O_RDONLY | os.O_NONBLOCK)
    stop = threading.Event()

    def drain():
        with open(os.path.join(bundle, "shim-daemon.log"), "ab") as out:
            while not stop.is_set():
                try:
                    b = os.read(logfd, 65536)
                    if b:
                        out.write(b)
                        continue
                except BlockingIOError:
                    pass
                time.sleep(0.01)

    threading.Thread(target=drain, daemon=True).start()
    env = dict(os.environ, TTRPC_ADDRESS=ttrpc_address)
    argv = [shim, "-namespace", "bench", "-address", address, "-id", cid, "start"]
    t0 = time.perf_counter()
    # containerd writes the runtime options to stdin; none here.
    p = subprocess.run(argv, env=env, stdin=subprocess.DEVNULL, capture_output=True)
    t1 = time.perf_counter()
    if p.returncode != 0:
        print(json.dumps({"error": "start failed: %s" % p.stderr.decode(errors="replace")}))
        sys.exit(1)
    out = p.stdout.decode().strip()
    try:
        sock_addr = json.loads(out)["address"]
    except ValueError:
        sock_addr = out  # bootstrap v2 style
    sock_path = sock_addr.split("://", 1)[-1]
    # Connect for an unknown id: any response (an error status) proves the
    # daemon is serving.
    payload = pb_string(1, cid)
    ready = None
    deadline = t0 + 10
    while time.perf_counter() < deadline:
        try:
            ttrpc_call(sock_path, "containerd.task.v3.Task", "Connect", payload)
            ready = time.perf_counter()
            break
        except OSError:
            time.sleep(0.0005)
    with open("shim.pid") as f:
        pid = int(f.read().strip())
    res = {"start_ms": (t1 - t0) * 1e3, "ready_ms": (ready - t0) * 1e3 if ready else None, "pid": pid}
    time.sleep(idle)
    try:
        res.update(proc_stats(pid))
    finally:
        try:
            os.kill(pid, 9)
        except ProcessLookupError:
            pass
        stop.set()
        try:
            os.unlink(sock_path)
        except FileNotFoundError:
            pass
    print(json.dumps(res))


if __name__ == "__main__":
    main()
