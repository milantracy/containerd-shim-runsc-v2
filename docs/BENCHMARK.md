# Benchmark: Go shim vs Rust shim

`tests/bench/bench.sh` in CI (`.github/workflows/bench.yml`), 2026-12-14,
on the code of this commit (only docs and comments changed since). One GitHub
runner per containerd version; the two shims alternate within every round
(A B, then B A) on the same runner, containerd, runsc and image.

| | |
|---|---|
| Shims | Go: `containerd-shim-runsc-v1` from gVisor release-20261123.2 (24.3 MB). Rust: this repo (1.7 MB). sha256 in `env.txt`. |
| containerd | 2.0.14, 2.1.9, 2.4.2, task mode (CRI with a pause container; the Go shim has no shim mode) |
| runsc | release-20261123.2 |
| Machines | GitHub `ubuntu-24.04`, 2 vCPUs: AMD EPYC 9V74 (2.0.14), Intel Xeon 6975P-C (2.1.9), Intel Xeon Platinum 8573C (2.4.2) |
| Rounds | 50 timing rounds (5 exec and 5 stats calls each); 5 memory rounds of 10 idle pods |

Values are medians. Ratios are Rust / Go (lower is better), with a
bootstrap 95% confidence interval where it matters; an interval containing
1.00x means no difference was shown. Full tables and raw samples:
[`bench/2026-12-14/`](bench/2026-12-14/).

## Results

Per containerd version: 2.0.14 / 2.1.9 / 2.4.2.

| metric | Go | Rust | Rust / Go |
|---|---|---|---|
| Shim cold start, to first reply (ms) | 11.8 / 8.4 / 10.5 | 2.7 / 1.9 / 2.4 | 0.23x |
| Idle shim PSS (MiB) | 16.1 | 1.7 | 0.11x |
| **Shim PSS per pod, 1 container (MiB)** | 5.7 / 5.6 / 6.1 | 0.63 / 0.63 / 0.65 | **0.11x** |
| Shim PSS per pod, 3 containers (MiB) | 6.1 / 6.1 / 6.9 | 0.71 / 0.71 / 0.73 | 0.11x to 0.12x |
| Shim RSS per pod, 1 container (MiB) | 18.1 / 18.0 / 18.6 | 3.9 | 0.21x to 0.22x |
| Shim threads per pod, 1 / 3 containers | 12 to 13 / 16 to 17 | 1 / 1 | |
| `runsc wait` processes per pod, 1 / 3 containers | 2 / 4 | 1 / 3 | |
| runsc PSS per pod, 1 container (MiB) | 25.8 / 26.6 / 26.0 | 24.0 / 24.1 / 23.5 | 0.93x (0.85-1.00) / 0.91x (0.83-1.03) / 0.91x (0.83-0.99) |
| **Shim + runsc PSS per pod, 1 container (MiB)** | 31.5 / 32.2 / 32.0 | 24.6 / 24.7 / 24.2 | **0.78x (0.73-0.84) / 0.77x (0.71-0.87) / 0.75x (0.70-0.82)** |
| Shim + runsc PSS per pod, 3 containers (MiB) | 39.3 / 40.9 / 41.4 | 33.7 / 32.9 / 34.3 | 0.86x / 0.81x / 0.83x |
| CRI RunPodSandbox (ms) | 155 / 111 / 124 | 114 / 80 / 99 | 0.73x / 0.72x / 0.80x |
| CRI StopPodSandbox + Remove (ms) | 216 / 99 / 163 | 157 / 83 / 135 | 0.72x / 0.84x / 0.83x |
| CRI ExecSync `true` (ms, n=250) | 38.4 / 27.2 / 32.4 | 32.0 / 22.7 / 26.7 | 0.82x to 0.83x |
| CRI create + start container (ms) | 99.5 / 72.2 / 88.2 | 86.4 / 68.1 / 82.7 | 0.87x / 0.94x / 0.94x |
| CRI container stats (ms, n=250) | 20.8 / 14.3 / 17.5 | 20.3 / 14.1 / 17.1 | 0.98x / 0.99x (0.97-1.00) / 0.98x |
| `ctr run -d` (ms) | 5099 / 5066 / 5083 | 90 / 65 / 79 | 0.01x to 0.02x |
| `ctr task kill` + delete (ms) | 141 / 69 / 146 | 121 / 70 / 134 | 0.86x / 1.01x (0.98-1.03) / 0.92x (0.83-1.00) |

## What this shows

- **Shim memory is the big win:** about 0.64 MiB PSS per pod against about
  6 MiB, one thread against 12 to 17, whatever the number of containers.
- **runsc still dominates a pod's memory** (24 to 27 MiB PSS idle). Shim
  plus runsc is 22 to 25% less per one-container pod (14 to 19% with three):
  about 5 MiB from the shim, about 1.9 MiB from one `runsc wait` fewer
  (DESIGN §10 item 18).
- **Pod start, stop and exec are 16 to 28% faster**; create + start 6 to
  13%, stats 2% (2.0.14, 2.4.2). The time is mostly in `runsc` processes,
  so the gain comes from running fewer of them; for exec, mostly from
  DESIGN §10 item 17 (see below).
- **`ctr run -d` takes 5.1 s with Go** on every run: Go gives a container
  without a CRI type annotation the wrong stdio and waits out a 5 s pipe
  timeout (gVisor #12198; DESIGN §10.1 item 5). CRI is not affected.
- **Nothing is worse.** Kill + delete (2.1.9, 2.4.2), stats (2.1.9) and
  runsc's own PSS (2.0.14, 2.1.9) showed no difference; every other row
  favors Rust.

## Items 17 and 18 alone

An earlier run the same day compared a pre-release Rust build with and
without DESIGN §10 items 17 and 18
([`bench/2026-12-14-items-17-18/`](bench/2026-12-14-items-17-18/)):
ExecSync 0.87x to 0.88x, RunPodSandbox 0.90x to 0.97x, StopPodSandbox +
Remove 0.85x to 0.97x, `runsc wait` PSS per pod 0.52x to 0.53x; create +
start, stats and kill + delete showed no difference.

## Limits

- Shared 2-vCPU runners with a different CPU per containerd version:
  compare shims within a version, not versions with each other.
- runsc's own PSS varies by 1 to 3 MiB between rounds, which widens the
  total PSS intervals.
- Task mode only: the Go shim has no shim mode.
- Idle pods only: no load or high-density test.

## Remaining cost

Each app container, `ctr run` container and shim-mode container still has a
`runsc wait` process (about 1.9 MiB PSS). Removing those needs a
sandbox-wide wait in runsc (DESIGN D6).
