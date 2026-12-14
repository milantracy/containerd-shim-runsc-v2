# Benchmark: Go shim vs Rust shim

`tests/bench/bench.sh` in CI (`.github/workflows/bench.yml`), 2026-12-14,
one GitHub runner per containerd version. Three shims alternate within
every round (A B C, then C B A) on the same runner, containerd, runsc and
image:

- **go**: `containerd-shim-runsc-v1` from gVisor release-20261123.2;
- **rust-base**: a pre-release build of this shim without DESIGN.md §10
  items 17 and 18 (`State` from the shim's record, no `runsc wait` for a
  pod's sandbox container);
- **rust**: a pre-release build with them and the GO-BUGS 23 fix.

Each binary's sha256 is in `env.txt` under `bench/2026-12-14/`. Later
changes, not re-measured: `runsc state` for a created container, and
`runsc wait` kept for every root container but a pod's sandbox container.
The pods measured here are unaffected, except possibly a `State` call
between a task's create and start; a `ctr run` container now keeps its
`runsc wait`.

Values are medians. A ratio is a ratio of medians with a bootstrap 95%
confidence interval in parentheses; an interval that contains 1.00x means
no difference was shown. The full tables, environment and raw samples are
in [`bench/2026-12-14/`](bench/2026-12-14/).

## Setup

| | |
|---|---|
| containerd | 2.0.14, 2.1.9, 2.4.2; task mode (CRI with a pause container; the Go shim has no shim mode) |
| runsc | release-20261123.2 |
| Machines | GitHub `ubuntu-24.04` runners, **2 vCPUs** each: Intel Xeon 6975P-C (2.0.14), AMD EPYC 9V45 (2.1.9), AMD EPYC 9V74 (2.4.2); kernel 7.0.0-1020-azure |
| Rounds | 50 timing rounds (5 exec and 5 stats calls each); 5 memory rounds of 10 idle pods |
| Binaries | Go 24.3 MB, Rust 1.6 MB |

## Rust vs Go

Per containerd version: 2.0.14 / 2.1.9 / 2.4.2.

| metric | Go | Rust | Rust vs Go |
|---|---|---|---|
| Shim cold start, to first reply (ms) | 8.6 / 11.4 / 11.8 | 1.9 / 2.9 / 2.6 | 0.22x to 0.25x |
| Idle shim PSS (MiB) | 16.1 | 1.7 | 0.11x |
| Idle shim threads | 8 | 1 | |
| **Shim PSS per pod, 1 container (MiB)** | 5.6 / 5.7 / 6.0 | 0.63 / 0.63 / 0.65 | **0.11x** |
| Shim PSS per pod, 3 containers (MiB) | 6.1 / 6.1 / 6.9 | 0.71 / 0.71 / 0.72 | 0.10x to 0.12x |
| Shim RSS per pod, 1 container (MiB) | 18.0 / 18.1 / 18.5 | 3.9 | 0.21x to 0.22x |
| Shim threads per pod, 1 / 3 containers | 12 to 13 / 16 to 17 | 1 / 1 | |
| `runsc wait` processes per pod, 1 / 3 containers | 2 / 4 | 1 / 3 | |
| **Shim + runsc PSS per pod, 1 container (MiB)** | 33.1 / 31.5 / 33.5 | 26.3 / 24.7 / 24.2 | **0.80x (0.72-0.86) / 0.78x (0.75-0.81) / 0.72x (0.70-0.78)** |
| Shim + runsc PSS per pod, 3 containers (MiB) | 40.0 / 40.0 / 42.2 | 33.7 / 32.9 / 32.7 | 0.84x / 0.82x / 0.78x |
| CRI RunPodSandbox (ms) | 112 / 139 / 142 | 87 / 109 / 114 | 0.77x / 0.79x / 0.80x |
| CRI StopPodSandbox + Remove (ms) | 100 / 164 / 197 | 82 / 140 / 165 | 0.82x / 0.85x / 0.84x |
| CRI ExecSync `true` (ms, n=250) | 27.9 / 37.4 / 39.8 | 23.3 / 31.6 / 32.9 | 0.84x / 0.84x / 0.83x |
| CRI create + start container (ms) | 73.9 / 84.3 / 92.1 | 70.2 / 80.0 / 84.3 | 0.95x / 0.95x / 0.92x |
| CRI container stats (ms, n=250) | 14.5 / 20.5 / 21.4 | 14.2 / 20.0 / 20.9 | 0.98x |
| `ctr run -d` (ms) | 5066 / 5086 / 5085 | 62 / 84 / 82 | 0.01x to 0.02x |
| `ctr task kill` + delete (ms) | 69 / 124 / 135 | 71 / 112 / 121 | 1.03x (0.99-1.04) / 0.90x / 0.89x |

## Effect of DESIGN.md §10 items 17 and 18 (rust vs rust-base)

| metric | 2.0.14 | 2.1.9 | 2.4.2 |
|---|---|---|---|
| CRI ExecSync | 0.88x (0.87-0.89) | 0.88x (0.87-0.89) | 0.87x (0.86-0.88) |
| CRI RunPodSandbox | 0.97x (0.94-1.00) | 0.90x (0.88-0.92) | 0.91x (0.87-0.93) |
| CRI StopPodSandbox + Remove | 0.85x (0.84-0.86) | 0.93x (0.90-0.95) | 0.97x (0.90-1.02) |
| `ctr run -d` | 0.84x (0.82-0.87) | 0.88x (0.83-0.93) | 0.84x (0.79-0.94) |
| `runsc wait` PSS per pod | 0.53x | 0.52x | 0.52x |
| Shim + runsc PSS per pod, 1 container | 0.96x (0.88-1.03) | 0.91x (0.88-0.94) | 0.93x (0.88-0.99) |
| Create + start, stats, kill + delete | no difference shown | no difference shown | no difference shown |

`State` without `runsc state` (item 17) saves one runsc process per
`ExecSync` (CRI looks the task up first) and per task start. No `runsc
wait` for the pause container (item 18) saves one process per pod, about
1.9 MiB PSS. The measured build also skipped `runsc wait` for a `ctr run`
container; the current code keeps it, so the `ctr run -d` row may not
hold for it.

## What this shows

- **The shim's own memory is the big win.** 0.63 MiB PSS per pod against
  5.6 to 6.0 MiB for Go, one thread against 12 to 17. The number of
  containers in a pod barely changes it.
- **The sandbox still dominates a pod's memory.** runsc uses 23 to 28 MiB
  PSS per idle pod with either shim. Shim plus runsc per idle
  one-container pod is 20 to 28% less with the Rust shim (16 to 22% with
  three containers): about 5 MiB from the shim and about 1.9 MiB from one
  `runsc wait` process fewer. The rest of the spread (up to 2 MiB on
  2.4.2) is runsc's own variation between rounds.
- **Latency: 15 to 23% faster for pod start, pod stop and exec**; container
  create and stats are 2 to 8% faster. Most of each operation is spent in
  `runsc` processes, so the gains come from running fewer of them, not from
  the shim's own code.
- **`ctr run -d`: Go takes 5.1 s on every run.** That is a fixed delay in
  the Go shim on this path, not variance: gVisor #12198. A container
  without a CRI container-type annotation (`ctr`, BuildKit) is not treated
  as owning its sandbox, so Go hands its stdio to `runsc start`, which
  ignores it for a root container. The sandbox then keeps `runsc create`'s
  output pipe, and the shim waits out the 5 s `WaitDelay` on it. The Rust
  shim treats such a container as owning its sandbox (DESIGN §10.1 item 5,
  as the open fix PR #12873 does). The CRI path (what Kubernetes uses) does
  not show it.
- **Nothing was worse with the Rust shim.** `ctr task kill + delete` showed
  no difference on containerd 2.0.14. One rust vs rust-base row was
  slightly above 1.00x: cold start on 2.1.9, 1.04x (1.01-1.06), 0.1 ms. The
  changes do not touch startup, and the other two versions show 0.99x and
  1.01x, so we read it as noise.

## Limits

- Shared 2-vCPU CI runners, a different CPU model for each containerd
  version. Compare the shims within a version, not the versions with each
  other: absolute times differ by up to 2x between runners (for example
  pod stop + remove).
- runsc's own PSS (without `runsc wait`) varies by 1 to 3 MiB between
  rounds with the same shim, which is why the total PSS intervals are
  wider than the shim's.
- Task mode only. Shim mode (containerd's shim sandboxer, no pause
  container) cannot be compared: the Go shim does not implement it.
- Idle pods. There is no throughput test under load, and no test of many
  concurrent pods per node beyond the 10 idle pods per memory round.

## Where the Rust shim could still gain

Each app container in a pod, each `ctr run` container, and every
container in shim mode, still has a `runsc wait` process for its lifetime (about 1.9 MiB PSS each). Removing
them would need one sandbox-wide wait from runsc instead of one process per
container; runsc has no such command today (DESIGN.md D6). The remaining
latency is in `runsc create`, `start`, `exec` and `kill`, which any shim
has to run.
