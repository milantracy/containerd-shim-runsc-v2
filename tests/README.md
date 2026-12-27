# Integration tests and benchmark

Both drive a shim through a **private containerd instance**:

- its own sockets and state live under `/run/shim-test/<inst>`;
- its own data lives under `/var/lib/shim-test/<inst>`;
- NRI is off, and a CNI bridge `shimtest0` uses 10.231.0.0/16.

The system containerd and `/etc` are not touched.

Everything needs root. Results are written to `test-results/` in this
checkout and owned by you, so they can be read without root.

## One-time setup

```sh
tools/fetch-test-deps.sh ~/shim-test-deps        # downloads, checks pinned checksums
sudo tools/install-test-deps.sh ~/shim-test-deps
```

CI (`.github/workflows/ci.yml`) does the same, then runs the suite with the
Rust shim against each containerd version.

This installs the following into `/opt/shim-test`, root-owned:

- `runsc` and the Go shim, from gVisor release-20261123.2;
- containerd 2.0.14, 2.1.9 and 2.4.2;
- crictl v1.37.0;
- the CNI plugins v1.10.0.

The first test run pulls `busybox:1.37.0` and `pause:3.10`, which needs
network access.

To also test against containerd's `main` branch (what becomes 2.5), build
it at the pinned commit before installing; it needs Go:

```sh
tools/build-containerd-main.sh ~/shim-test-deps
sudo tools/install-test-deps.sh ~/shim-test-deps
sudo tests/integration/run.sh --shim rust --containerd main
```

## Integration suite

```sh
# The Go shim: the baseline. Run this now.
sudo tests/integration/run.sh --shim go

# The Rust shim (build it first, as yourself).
cargo build --release -p containerd-shim-runsc-v2
sudo tests/integration/run.sh --shim rust

# Every supported containerd, or one test group.
sudo tests/integration/run.sh --shim go --containerd all
sudo tests/integration/run.sh --shim go --filter s2_exec
tests/integration/run.sh --list

# Diff a Go run against a Rust run (no root needed).
tests/integration/compare.sh test-results/integration-go-2.1.9-<ts> test-results/integration-rust-2.1.9-<ts>
```

`--debug` turns on shim and runsc debug logs. They go to
`test-results/.../logs/shim/` and `logs/runsc/`.

Each test leaves its results in `test-results/integration-<shim>-<ver>-<ts>/t/<name>/`:

| File | Contents |
|---|---|
| `output.log` | Test output, and the reason it failed |
| `cmd.log` | Output of commands whose exit code was checked |
| `observed.txt` | Observations that must match the Go shim: error texts, counts, exit codes |
| `events.raw`, `events.norm` | containerd events during the test. The normalized copy has ids, pids and times replaced, so it can be diffed |

`results.tsv` lists the PASS, FAIL or SKIP status of every test. With
`--debug`, the Rust shim's run also gets a `sandbox_pin_check` row: it fails
if any shim log says a sandbox could not be verified (GO-BUGS 23).

A test fails if it leaves any shim or runsc process behind.

| Group | Slice | What it covers |
|---|---|---|
| `s1_lifecycle` | 1 | Exit codes, stdio, create then start, kill (TERM, KILL, `--all`), deleting a running task, shim exit after delete, shim process attributes, containerd restarts (including an exit while containerd is down), a killed shim |
| `s2_exec_stdio` | 2 | stdin and EOF, 16 MiB of stdout and 8 MiB of stdin, tty for run and exec, exec exit codes, a missing binary, a duplicate exec id, exec kill, execs dying with init, 30 execs (fd leak check) |
| `s3_pods` | 3 | CRI pods: logs, exec and `exec -it`, two containers sharing a sandbox and one shim, pod stop, mounts and env, `/etc/hosts`, containerd restart |
| `s4_resources` | 4 | pause/resume, ps, metrics (v1 or v2 type recorded), update, OOM (exit 137 and the `/tasks/oom` event), `crictl stats` |
| `s5_shim_sandbox` | 5 | The shim-mode sandboxer (`sandboxer = "shim"`, no pause container). These skip for Go, which has no Sandbox API |

Until a slice of the Rust shim is implemented, its tests fail for `--shim rust`.

## Kubernetes (k3s)

`tests/k8s/run.sh` starts a single-node k3s (v1.37.3, containerd 2.3.7)
with the shim as two RuntimeClasses, `gvisor` (task mode) and `gvisor-shim`
(containerd's shim sandboxer), and runs every test against both: logs and
exit codes, exec, init containers and shared volumes, probes, a Service,
the memory limit, kubelet stats, graceful delete, pod start time, stress
(15 pods, 60 parallel execs, 30-pod churn), a containerd restart with pods
running, and a leak check. It changes the host (k3s installs network
interfaces and iptables rules), so it runs only in CI unless
`K8S_TEST_HOST_OK=1`.

    sudo K8S_TEST_HOST_OK=1 tests/k8s/run.sh

## Fuzzing

`fuzz/` is a cargo-fuzz crate (nightly) with targets for the ttrpc server,
config.json rewriting, and the mountinfo parsers. CI runs each for 4
minutes and keeps the corpus.

    cd fuzz && cargo +nightly fuzz run ttrpc_server -- -max_total_time=300


## Benchmark

Results of the CI run are in `docs/BENCHMARK.md`. To run it in CI, push a
commit to the `bench-run` branch, or `gh workflow run bench.yml`; add
`-f base=<git ref>` to also measure that build as `rust-base`.

```sh
cargo build --release -p containerd-shim-runsc-v2
sudo tests/bench/bench.sh --shims go,rust          # or --shims go for a baseline
sudo tests/bench/bench.sh --rounds 30 --pods 20 --mem-rounds 5
# Before vs after a change: build the older commit's shim into target/base/
sudo tests/bench/bench.sh --shims go,rust-base,rust
```

Each round runs every shim once, alternating the order (A B C, then C B A),
after one warm-up round that isn't recorded. The metrics are:

| Metric | Meaning |
|---|---|
| `idle_shim_start_ms` | `shim start` invoked until it prints its bootstrap JSON, with no container, as containerd invokes it |
| `idle_shim_ready_ms` | Until the daemon answers its first ttrpc request. This is the time to a ready socket |
| `idle_shim_{rss,pss}_kb`, `_threads`, `_fds` | The idle daemon with no container: the shim's own floor |
| `ctr_run_d_ms`, `ctr_kill_delete_ms` | One container through ctr |
| `ctr_shim_rss_kb`, `ctr_shim_threads` | The shim while it serves one running container |
| `cri_runp_ms`, `cri_create_start_ms`, `cri_stopp_rmp_ms` | One pod with one container through CRI |
| `mem_shim_{rss,pss}_per_pod_kb`, `mem_shim_threads_per_pod`, `mem_shims_per_pod` | `--pods` idle pods; shim memory summed over all its processes, divided by pods |
| `mem_runsc_pss_per_pod_kb`, `mem_runsc_procs_per_pod` | The runsc processes of those pods (`runsc wait`, `runsc exec`, the sandbox and gofer) |
| `mem_runsc_wait_procs_per_pod`, `mem_runsc_wait_pss_per_pod_kb` | Of those, the `runsc wait` processes the shim keeps |
| `mem_total_pss_per_pod_kb` | Shim plus runsc processes per pod |

`summary.md` shows, per metric, the median with p10 to p90 and the number of
samples, plus the last shim in `--shims` as a ratio of each earlier shim's
median with a bootstrap 95% confidence interval. An interval that contains
1.00x means no difference was shown.
`raw.csv` has every sample.

Latency numbers move with CPU frequency. A fixed governor, `sudo cpupower
frequency-set -g performance`, and an otherwise idle machine give tighter
intervals. `env.txt` records the governor.
