# containerd-shim-runsc-v2: a Rust port of gVisor's containerd shim

Status: draft for review. No implementation yet.

This is a port of gVisor's Go shim (`gvisor/pkg/shim/v1`, `gvisor/shim`) at
gVisor commit `f67d11062`. The Go shim targets containerd 2.1
(`containerd/v2 v2.1.5`, `containerd/api v1.10.0`, `ttrpc v1.2.7`). Where this
document and the Go code disagree, the Go code is right.

## 1. Goal and how it is measured

The goal is a binary (`containerd-shim-runsc-v2`, runtime type
`io.containerd.runsc.v2`, see D10) that behaves like the Go shim
(`containerd-shim-runsc-v1`) in everything containerd and the kubelet can
observe, with lower memory per pod and faster start.

We measure two things for both shims, on the same machine and with the same
`runsc`:

- the RSS and PSS of an idle shim process serving one pod, and
- the time from exec of `<shim> start` to the first
  successful ttrpc `Connect` on the returned address.

Anything that stays alive for the life of the pod (threads, heap, fds, child
processes) is a cost we have to justify.

## 2. What the Go shim does, as far as the design is concerned

These are the facts from the Go code that shape the design. Section 9 lists
the behaviors that look like bugs.

### 2.1 Process model

containerd runs the binary in four ways. The working directory is always the
bundle.

| Invocation | What it does |
|---|---|
| `-info` | Reads the runtime options from stdin and ignores them. Prints a `containerd.types.RuntimeInfo` proto: name, version `v1.0.0`, and the OCI `features.Features` JSON from `specutils.Features()` as an `Any`. |
| `-v` | Prints the version banner. |
| `... start` | (Ours does no grouping: §10 item 12.) If `grouping` is set in the shim config, reads the `config.json` annotations to pick the grouping key (`io.kubernetes.cri.sandbox-id`, then `io.kubernetes.cri-o.SandboxID`, else the container id). Computes `unix:///run/containerd/s/<sha256(address/ns/key)>`. If the socket is in use and accepts a connection, writes the `address` file and returns it (grouping: this container joins the existing shim). Otherwise it listens, writes `address`, re-execs itself as `-namespace NS -address ADDR -id ID [-debug]` in a new process group with the listener as fd 3, writes `shim.pid`, sets the child's `oom_score_adj` to -999, and prints `{"version":3,"address":...,"protocol":"ttrpc"}`. |
| `... delete` | Loads `state.json` from the bundle, runs `runsc delete --force ID` (30 s), unmounts `<bundle>/rootfs` under a cross-process lock file (`<root>/.shim-rootfs-cleanup/<sha256(id)>`), and prints a `DeleteResponse` with exit status 137. |
| (no action) | The daemon. Becomes a child subreaper, opens the `log` FIFO as stderr, serves ttrpc on fd 3, and reaps children on `SIGCHLD`. `SIGTERM` and `SIGINT` start shutdown. |

Bootstrap version 3 makes containerd use the **task v3** API
(`containerd.task.v3.Task`), not v2.

### 2.2 Wire surface

The daemon serves on the containerd socket:

- `containerd.task.v3.Task`: all methods. `Checkpoint` returns
  `ErrNotImplemented`, and `Shutdown` always returns `Empty` and exits only
  when no containers are left.
- `containerd.runtime.sandbox.v1.Sandbox`: every method returns
  `ErrNotImplemented` (`runsc/sandbox.go`). Parity for "the sandbox service"
  means reproducing exactly that.

When `enable_hibernate_server` is set, it also serves
`gvisor.task.TaskService` (`Checkpoint`, `Wait`, `State`, `Version`) on a
second socket, `<root>/<id>_sandbox.sock`. This is how checkpointing works
today: the task API's `Checkpoint` is not implemented.

`Restore` and `CreateWithFSRestore` exist only as Go interface methods. They
are reachable only through `extension.NewExtension` or
`extension.NewPodExtension`, and nothing in the checkout sets either, so they
are not on any socket. See question Q1.

The shim publishes events with the ttrpc client
`containerd.services.events.ttrpc.v1.Events/Forward` to `$TTRPC_ADDRESS`. Each
event gets a 5 s timeout, reconnects on `ErrClosed`, and is requeued up to 5
times with linear backoff.

### 2.3 How exit status is obtained

- **Init process of each container:** after `runsc start` (or `restore`), the
  shim spawns a `runsc wait ID` child that lives as long as the container. Its
  JSON output gives the exit status. If it fails, the shim kills the
  container and reports 128 (`InternalErrorCode`).
- **Exec'd process:** `runsc exec --detach` stays alive as long as the process
  inside the sandbox. Its own exit status, collected by the reaper, is the
  process's exit status.
- **Reaper:** the shim is a subreaper. The sandbox, gofer, and other daemons
  that `runsc create` forks are reparented to it. All children are reaped by
  `wait4(-1)` on `SIGCHLD` and fanned out to subscribers.

So **each pod keeps a few `runsc` processes alive besides the shim**: one
`runsc wait` per running container and one `runsc exec` per running exec.
These are Go binaries, and their memory outweighs the shim's own. This port
keeps them, except the `runsc wait` of a pod's sandbox container
(§10 item 18). The benchmark reports them separately.

### 2.4 Exits and events

Exits from `runsc wait` and from execs go through one channel to one
`processExits` loop. On an init exit, that loop:

1. runs `runsc kill --all SIGKILL`,
2. checks the cgroup synchronously for an OOM kill (v2 only),
3. sets the exit status,
4. sends `TaskOOM` if the OOM was not published yet, then
5. sends `TaskExit`.

Task events go through one 128-deep channel to one forwarder, so they are
published in the order they were sent. The OOM watchers publish
asynchronous `TaskOOM` events straight to the publisher, outside that
channel. Publish errors are logged and never fatal.

## 3. Crate layout

A single binary crate with internal modules, plus a small proto crate so the
generated code compiles once and can be reused by the test client.

```
Cargo.toml                    workspace
crates/
  shim-protos/                generated protobuf types and the ttrpc service glue
    proto/                    vendored .proto files (containerd/api v1.10.0,
                              cgroups v3.0.5 v2 stats, runtimeoptions, cri-api subset)
    src/gen/                  checked-in generated code (no protoc at build time)
  ttrpc-lite/                 minimal ttrpc framing, server, and client on tokio
  containerd-shim-runsc-v2/
    src/
      main.rs                 flag parsing (Go `flag` compatible), dispatch
      manager.rs              start / delete / info  (manager.go)
      shim.rs                 daemon setup: subreaper, signals, log FIFO, serve (containerd pkg/shim)
      redirector.rs           service.go shimRedirector, error mapping
      service/                runsc/service.go, container.go, sandbox.go, options.go, state.go
      proc/                   init.rs, exec.rs, states, io.rs (pipes, FIFOs), console.rs
      runsccmd.rs             argv building and output parsing for runsc
      reaper.rs               SIGCHLD + wait4(-1) + pid-keyed subscribers
      oom.rs                  cgroup v2 inotify watcher and exit-time isOOM
      cgroups.rs              /proc/<pid>/cgroup parsing, memory.events
      mount/                  rootfs mount and unmount (port of containerd core/mount, Linux)
      utils/                  volumes.rs, annotations.rs, fuse.rs, cleanup.rs, spec.rs
      publisher.rs            event forwarding with retry
      sandbox/                Sandbox API controller: spec generation, pod files, lifecycle (section 12)
      errdefs.rs              error kinds and the errgrpc mapping to ttrpc status codes
      log.rs                  logrus-compatible text logger
tests/
  integration/                ctr/crictl suite, parameterized by shim binary
  go-harness/                 copy of gvisor shim/tests + shimutils, pointed at either binary
bench/
  bench.sh                    RSS/PSS and time-to-ready for both shims
```

Every ported file keeps the gVisor (and where applicable containerd) copyright
header and the Apache 2.0 license. `LICENSE` and `NOTICE` at the root record
the attribution.

## 4. Building on rust-extensions or not

### State as of 2026-11-28

The facts below were checked against crates.io, the crate sources, and a
local build.

- `containerd-shim` 0.12.0 and `containerd-shim-protos` 0.12.0 were released
  on 2026-10-28. `ttrpc` 0.10.1 was released on 2026-11-16. All three are
  actively maintained and licensed Apache-2.0.
- The protos come from containerd v2.3.0. They contain task **v3** only, plus
  `sandbox.v1` behind the `sandbox` feature and the cgroup v1 and v2 metrics.
- In `start`, `containerd-shim` reads stdin and supports both the protobuf
  bootstrap protocol of containerd 2.3+ and the legacy JSON reply.
- **Sync mode:** about 136 crates and no tokio. It pulls three `nix` versions
  (0.25, 0.26, 0.31), two `thiserror` versions, `oci-spec` 0.10, and
  `cgroups-rs` 0.5.
  - The ttrpc sync server uses 2 global threads.
  - Each connection adds about 6 more: a handler, a sender, a receiver, and 3
    method workers by default.
  - The sync client used by the event publisher adds 2 more.
- **Measured here:** a do-nothing sync shim skeleton, built with release
  settings, idles at **3.08 MB RSS**, of which 0.2 MB is anonymous and 2.1 MB
  is file-backed. Its PSS is **0.99 MB**. It has 4 threads, and 10 once
  containerd connects. The async skeleton, on the default multi-thread
  runtime with 12 CPUs, idles at 4.38 MB RSS and 1.76 MB PSS with 14 threads.
- **Published comparison:** the only one is the runc-shim README, from the
  containerd 1.6 era. The Go `containerd-shim-runc-v2` used 11.0 MB RSS. The
  Rust sync version used 3.45 MB, and the async version with 2 workers used
  3.90 MB.

### Decision: do not build on `containerd-shim`, `containerd-shim-protos`, or `ttrpc`

Reuse the ideas and vendor the `.proto` files. Do not take the crates.

1. **The lifecycle is not the one we need to copy.** `containerd-shim::run()`
   owns `start`, `delete`, re-exec, socket handling and logging, and it
   behaves differently from the Go shim we have to match:
   - it reads stdin and may answer containerd 2.3+ in protobuf, where the Go
     shim built on 2.1.5 always answers JSON,
   - it passes `-socket` instead of fd 3,
   - it does not use `setpgid`,
   - it does not set `oom_score_adj` to -999, and
   - it signals readiness through stdout.

   Working around `run()` would leave little of the crate in use.
2. **Threads.** Ten threads with one connection, against our single thread,
   is the per-pod cost we are trying to remove. The async ttrpc server would
   avoid this, but it drags in `futures`, `async-trait`, `async-stream`,
   `tokio-vsock`, and nix 0.26.
3. **API version.** The protos are containerd 2.3's. The Go shim is built
   against `containerd/api` v1.10.0, and we generate from exactly those files
   so the message schemas match. Both versions are wire-compatible, but
   generating from the same source removes a class of doubt.
4. **What we build instead.** We write ttrpc ourselves. It is about 600 lines
   of framing, server and client, and the protocol is small:
   - a 10-byte header (length, stream id, type, flags),
   - `Request {service, method, payload, timeout_nano, metadata}`,
   - `Response {Status, payload}`, and
   - a 4 MiB frame limit.

   It is tested against Go's `ttrpc` v1.2.7 in both directions.

**What this costs and saves in resident memory.** Most of an idle shim's RSS
is file-backed: glibc, ld.so, and our own text pages. Those are shared
between pods, which is why PSS is the honest per-pod number. Against the
crate's sync skeleton:

- **Anonymous memory and threads:** the crate needs at least 0.2 MB anonymous
  memory and 10 thread stacks. We expect about the same heap with 1 thread,
  so roughly 0.1–0.3 MB less per pod (stacks, TLS, crossbeam buffers).
- **Binary size:** fewer crates make a smaller binary, so fewer text pages are
  faulted in at start.

These are estimates. Slice 0 measures the real numbers, and the benchmark
compares against the Go shim, which is what matters.

**What we give up.** Upstream maintenance of the ttrpc code, and of the
shim-protocol changes in future containerd versions. Section 11 Q7 asks
whether you want to follow containerd past 2.1's protocol.

## 5. Dependencies

Runtime dependencies. All are Apache-2.0 or MIT.

| Crate | Why | Lifetime cost |
|---|---|---|
| `tokio` (features `rt`, `net`, `io-util`, `time`, `signal`, `sync`; **no** `rt-multi-thread`, **no** `process`) | Reactor and timers for one thread. It also provides the blocking pool, and its `signal` gives `SIGCHLD`/`SIGTERM` delivery via a self-pipe. | 1 thread, about 50 KB of driver state. The blocking pool spawns threads only on demand. |
| `prost` | Protobuf encode and decode for the generated types. We use prost rather than rust-protobuf because it has no reflection and smaller code. | Code only. |
| `rustix` (`fs`, `process`, `mount`, `pipe`, `net`, `event`, `termios`, `pty`, `stdio`) | Safe syscall wrappers: `mount`, `umount2`, `openat`, `flock`, `statfs`, `pidfd_*`, `prctl`, `wait4`, `epoll`/`eventfd`/inotify, `SCM_RIGHTS`, `TIOCSWINSZ`, and `SO_PEERCRED`. Keeps `unsafe` out of our code. | Code only. |
| `libc` | The few calls rustix lacks, such as `mallopt`. It is already a transitive dependency of std. | None. |
| `serde`, `serde_json` | OCI spec, `runsc` JSON output (`state`, `wait`, `events`, `ps`), `state.json`, bootstrap JSON, and features JSON. | Heap only while parsing. |
| `toml` (`parse` + `serde` only, no `display`) | The `ConfigPath` file from the CRI runtime options. | Heap only while parsing. |
| `sha2` | The socket address hash and the cleanup lock name. Both must match Go byte for byte. | Code only. |

The generated proto code needs `prost-build` and `protoc` only when the protos
are regenerated (`cargo xtask protos`). It is not a build-time dependency.

Development dependencies are `tempfile` and `cargo-fuzz`. The integration
tests have their own small Go module that uses the containerd client.

Explicitly not used: `oci-spec` (builder and getter machinery, heavy compile,
and it would re-serialize fields we do not touch), `cgroups-rs`, `nix`
(overlaps `rustix`), `tracing`, `async-trait`, `futures`.

## 6. Threading and async model

**Single-threaded tokio runtime (`current_thread`) on the main thread.** The
shim is idle almost all the time. Every wait it has is on an fd: the ttrpc
socket, child stdout pipes, stdio FIFOs, the pty master, inotify, eventfd,
and the `SIGCHLD` self-pipe. All of these are nonblocking fds registered with
the reactor. An idle shim has exactly one thread. The Go shim has
`GOMAXPROCS=2` plus the runtime's system threads, and one OS thread blocked in
`read(2)` per cgroup v2 OOM watcher (containerd's `EventChan` uses a blocking
inotify read).

**Blocking pool for calls that can wedge.** `mount(2)`, `umount2(2)`,
`statfs(2)` on volume paths, and reads that may hit a FUSE mount run in
`spawn_blocking`. These are the calls the Go code bounds with goroutines and
timeouts. The pool keeps idle threads for a short time (we set
`thread_keep_alive` to 1 s), so an idle shim goes back to one thread. Where Go
leaves a goroutine blocked forever on purpose (`Cleanup.Run` sharing one
in-flight unmount per key), we do the same with a blocking-pool thread and the
same single-flight map.

**Child processes are spawned only on the main thread.** `runsc` children get
`PR_SET_PDEATHSIG=SIGKILL`, and Linux delivers it when the *thread* that
forked them exits. A blocking-pool thread exits after its keep-alive, which
would kill `runsc wait` and `runsc exec`. So spawning never happens from
`spawn_blocking`. This is enforced by a debug assertion on the thread id.

**Reaper.** We do not use `tokio::process`, which installs its own `SIGCHLD`
reaping. We spawn with `std::process::Command` and never call `wait`.
`reaper.rs`:

- holds a mutex across `spawn` and the registration of the child's pid, so a
  fast exit cannot be reaped before its waiter exists,
- calls `wait4(-1, WNOHANG)` in a loop under the same mutex when `SIGCHLD`
  arrives, and
- hands each exit to the waiter for its pid, or to the broadcast subscribers.
  The broadcast mirrors containerd's `reaper.Default`, which exec processes
  subscribe to before they start.

**Concurrency semantics match Go.**

- Each ttrpc request runs in its own task.
- The per-process "runtime mutex" is a tokio `Semaphore(1)`, acquired under
  one deadline that also bounds the `runsc` call (`lockRuntimeFor`).
- A request handler runs to completion, as a Go handler does. A ttrpc
  request's `timeout_nano` becomes the deadline of its `Ctx`, which bounds the
  `runsc` calls the handler makes; a closed connection does not cancel the
  handler. Dropping a handler midway could leave a process half-created.
- `runsc` children are killed on cancellation, as `exec.CommandContext` does,
  and their pipes are force-closed 5 s after exit (`WaitDelay`).

**Memory budget.** For an idle shim with one pod, the target is under 1 MiB
of PSS and under 3 MiB of RSS. Most of the RSS is shared glibc and binary text
pages. The anonymous memory should come to about 200–300 KiB, and there is
one stack. The Go shim is on the order of 10 MB RSS; we measure it, not
assume it. We use the system allocator (glibc malloc) with
`M_ARENA_MAX=1` set at startup, and we build with `opt-level="s"`,
`lto="fat"`, `codegen-units=1`, `panic="abort"`, and `strip`.

## 7. Safety and robustness rules

- **Errors.** Every fallible path returns a `ShimError { kind, msg }`. Its
  kinds mirror `errdefs` (`NotFound`, `AlreadyExists`, `FailedPrecondition`,
  `InvalidArgument`, `NotImplemented`, `Unknown`, `DeadlineExceeded`,
  `Canceled`). Messages are built the way Go's `fmt.Errorf("...: %w")` chains
  build them, so `err.Error()` text matches. The ttrpc layer maps kinds to
  gRPC codes exactly as `errgrpc.ToGRPC` does. `Unknown` is used for errors
  that Go returns unwrapped, as in `Pause` "container must be created".
- **No panics on input.** Protobuf decode errors, malformed JSON from `runsc`,
  oversized frames (over the 4 MiB ttrpc limit), bad UTF-8, and integer
  overflows all become errors. The release profile uses `panic="abort"`, so a
  panic would kill every container in the pod. Untrusted-input parsers are
  fuzzed (`cargo fuzz`: ttrpc frames, `runsc` JSON, mountinfo, memory.events,
  the TOML config).
- **File descriptors.** Everything is opened with `O_CLOEXEC` (rustix does
  this by default). The only fds a child inherits are the ones placed
  explicitly: stdio pipes, and fd 3 for the daemon re-exec.
- **Symlinks.** We follow symlinks exactly where Go does and no more:
  - The cleanup lease file uses `O_NOFOLLOW` plus `fstat`/`lstat` identity
    checks, as in Go.
  - FIFO opens go through `fifo.OpenFifo` semantics: `O_PATH`, then reopen via
    `/proc/self/fd`.
  - Spec and state files are opened relative to a bundle directory fd
    (`openat`).

  We do not add `O_NOFOLLOW` where Go follows, because that would change
  behavior. Q6 asks whether you want hardening beyond parity.
- **`unsafe`.** Expected uses, each commented with its invariant:
  - the `pre_exec` closure that calls `prctl(PR_SET_PDEATHSIG)` and `setpgid`
    (async-signal-safe calls only),
  - adopting inherited fd 3 (`OwnedFd::from_raw_fd`, after an `fcntl(F_GETFD)`
    check),
  - `mallopt` at startup.

  Everything else goes through rustix. `#![deny(unsafe_op_in_unsafe_fn)]` is
  set crate-wide.

## 8. Build order

Each slice ends with the integration suite for that slice passing against
both the Go shim and the Rust shim, through a real containerd and `runsc`.

0. **Skeleton.**
   - Vendored protos and generated code.
   - `ttrpc-lite` with unit tests against the Go `ttrpc` package: a Go test
     client and server in `tests/go-harness`.
   - Flag parsing, `-v`, `-info` (features JSON checked against
     `runsc features`), the logger, and `errdefs`.
1. **Create, start, wait, kill, delete of one container.**
   - The manager's `start` and `delete`, and the daemon.
   - Rootfs mount and unmount, `state.json`, and the reaper.
   - `runsc create`/`start`/`wait`/`kill`/`delete`/`state`.
   - The init state machine, null IO, and the publisher with `TaskStart` and
     `TaskExit`.
   - `Connect`, `Shutdown`, and the `delete` path after a shim crash.
   - Test reconnection: restart containerd while the container runs and
     check that it re-attaches through the `address` file.
2. **Exec and stdio.**
   - Pipe IO with uid/gid, FIFOs (including stdout == stderr to a regular
     file), and stdin with `CloseIO`.
   - The console socket and pty master over `SCM_RIGHTS`, the console copy,
     and `ResizePty`.
   - The exec state machine and the `runsc exec --detach` pid files.
   - `TaskExecAdded` and `TaskExecStarted`.
3. **Multi-container pods.**
   - One shim per pod (containerd routes the containers to the sandbox's
     shim; §10 item 12).
   - Volume and annotation rewriting, `/dev/shm`, and the pod cgroup
     annotation.
   - `hasPodCgroupParent`, `UserLog` and `PanicLog`, and `PodUID` lookup
     through the sandbox bundle.
   - FUSE abort and the gofer monitor.
   - The sandbox pidfd pinning.
   - The `crictl` pod lifecycle.
4. **Stats, update, pause, resume, OOM.**
   - `runsc events --stats` mapped to the **v2** metrics proto (decision D3),
     `Pids` with `ProcessDetails`, and `Update` with resources on stdin.
   - `TaskPaused` and `TaskResumed`.
   - The cgroup v2 inotify watcher, with exit-time `isOOM` and the pod-parent
     fallback. There is no cgroup v1 path (decision D4).
5. **Sandbox service, real implementation.** This is the shim-mode
   sandboxer described in section 12. It has sub-slices:
   - 5a: create, start, and status of an empty pod in `crictl` with
     `sandboxer = "shim"`.
   - 5b: containers placed into the sandbox through the task API.
   - 5c: stop, wait, and shutdown, plus recovery after a containerd restart.
   - 5d: metrics and platform.
6. **Checkpoint and restore.** Dropped (decision D1). The task API's
   `Checkpoint` returns `Unimplemented` as in Go. There is no
   `gvisor.task.TaskService`, and no `Restore` or `CreateWithFSRestore`.

Unit tests are ported with the code they cover. That includes
`volumes_test`, `fuse_test`, `cleanup_test`, `runsc_test`, `oom_v2_test`,
`manager_test` (`resolveGrouping`, wedged `Stop`), `service_test`,
`init_*_test` (wedged runtime, lock semantics, pidfd), `runtimeoptions_test`,
`state_test`, and `update_test`. `epoll_test` and `taskserver/server_test` are
not ported, because their code is dropped. Wedged-`runsc` tests use a fake `runsc` shell script, as the Go
tests do.

## 9. Testing and benchmarking

- **Integration (`tests/integration`).** A Rust test binary, or a bats suite
  (decided in slice 1), that drives containerd with `ctr` and `crictl`. It is
  parameterized by the shim binary and points the runtime's `runtime_path`
  at it in a private containerd instance:
  - its own `--root`, `--state`, and socket under a temp dir,
  - its own config with the runsc runtime and a CNI config for `crictl`.

  The same suite runs against the Go and the Rust shim. Results are compared
  on:
  - exit codes and stdout of `ctr`/`crictl`,
  - the ordered event stream (`ctr events`),
  - the files left in the bundle and the runsc root, and
  - ttrpc error codes for the negative cases.
- **Go harness (`tests/go-harness`).** gVisor's own `shim/tests` and
  `shimutils` (a mock containerd that talks ttrpc directly to the shim
  binary), copied with attribution. `GetShimPath` and `GetRunscPath` read
  environment variables instead of Bazel runfiles. This gives
  method-by-method differential coverage with no containerd in the loop.
- **Benchmark (`bench/bench.sh`).** For N iterations per shim, interleaved:
  - Start a pod with `crictl runp` and wait until it is ready.
  - Record the shim's RSS and PSS from `/proc/<pid>/smaps_rollup`, its
    thread count, and the RSS and PSS of every `runsc` descendant, listed
    separately.
  - Measure time to ready by exec'ing `start` directly against a mock
    `TTRPC_ADDRESS` and timing until a `Connect` round trip succeeds.

  The script reports the median and p90 with plain numbers. If the Rust shim
  is not better, it says so.

What needs to be installed on the test machine:

- **`runsc`**, built from the same gVisor checkout. It is not installed now.
- **`crictl`**, matching the containerd minor version. It is not installed
  now.
- **CNI plugins** (`bridge`, `host-local`, `loopback`, `portmap`) in
  `/opt/cni/bin`.
- **The Go shim binary**, built from the checkout (`make` or
  `bazel build //shim:containerd-shim-runsc-v1`). `go build ./shim` also
  works.
- **containerd.** It is already here, at v2.4.2. The Go shim targets 2.1, so
  we also run the suite against a containerd 2.1.x binary, kept in a test
  directory; nothing on the system is replaced.
- **A cgroup v2 host** with the systemd driver (this host). The cgroup v1 OOM
  path is covered by unit tests and by a v1 VM, if you have one.
- **Root**, for the integration suite and the benchmark.
- **Rust 1.100** (installed) and `protoc`, which is needed only to
  regenerate protos.

## 10. Go behaviors that look like bugs, and what we do

The Go shim is a reference, not a spec (policy since 2026-12-13): where its
behavior is a bug or a poor choice, we fix it and note it here and in
`docs/GO-BUGS.md`, keeping compatibility with containerd and runsc.

1. **Stats metrics version from `runsc_config`, not the host.** Go sends the
   v1 metrics proto on cgroup v2 hosts with cgroupfs. Ours always sends v2
   (D3, D4).
2. **`TaskExit` before `TaskStart`.** Fixed: the exit is held while `Start`
   runs (§10.1 item 6).
3. **Async OOM events after `TaskExit`.** Ours sends `TaskOOM` through the
   ordered channel (§10.1 item 1); it can still follow `TaskExit` only when
   the kernel reports the OOM late.
4. **Error codes for a container that is not created.** Ours returns
   `NotFound`, and `Process("")` is the init process.
5. **`runsc_config` flags in random order.** Ours sorts them.
6. **Rewriting `config.json` drops unknown fields.** Ours keeps them (D2).
7. **`Features` are compiled in.** Same as Go: a checked-in JSON generated
   by `tools/gen-features.sh`.
8. **`isDaemon()` scans all of `os.Args`.** Not applicable: no hibernate
   server (D1).
9. **`ReceiveMaster` has no timeout** (gVisor #18137). Ours gives up after
   30 s, and rejects up front a root container whose task asks for a
   terminal its spec does not have (`check_terminal`), which is the case
   where runsc never connects. Go hangs forever.
10. **`getLastRuntimeError` decodes all of `log.json` on every error.** Kept:
    it is only on the error path.
11. **`Features` reports cgroup v1 supported and v2 not.** Ours reports v2
    only, the one it supports.
12. **`grouping` is a legacy option.** Since containerd 2.0, a container
    with a sandbox id is sent straight to its sandbox's shim; containerd
    does not run `start` for it (`ShimManager.Start`, which needs bootstrap
    version 3 in 2.1+; ours reports 3). So `start` only runs for a pod
    sandbox or a container outside any pod, and a pod always has one shim.
    Ours has no grouping: no option, and `start` keys the socket by the id
    (2026-12-13). In two full CI runs the annotation grouping never fired.
    A `grouping` key in `config.toml` is ignored.
13. **The extension interface** (`extension.TaskServiceExt`,
    `NewExtension`, `NewPodExtension`, the `shimRedirector` around them) is
    a hook for builds that add restore. Ours has none (D1).
14. **`runsc kill --all` after the sandbox is gone.** Go runs it at a root
    container's exit and again at `Delete`, and both fail with "sandbox is
    not running" (104 of 161 kills in one CI run). Ours skips it when the
    container owns its sandbox and the pinned sandbox has exited.
15. **Config keys and paths dropped.** Ours reads the shim config only
    from the `ConfigPath` that containerd passes in the runtime options,
    in task mode as in shim mode. Dropped, and ignored if present:
    - the fixed paths `/run/containerd/runsc/config.toml`,
      `/etc/containerd/runsc/config.toml` and `./config.toml`. Go read them
      only for `grouping` and `enable_hibernate_server`;
    - `shim_cgroup`: never read, in Go either;
    - `grouping` (item 12) and `enable_hibernate_server` (D1).

    Kept: `binary_name`, `root`, `runsc_config`, `log_level`, `log_path`,
    `io_uid`, `io_gid`.
16. **`Pids` empty for an exited container.** containerd's shim loader,
    after a restart, cleans up a shim whose task lists no pids, which turns
    a container that exited while containerd was down into exit 255,
    reason Unknown. Ours lists the init pid whenever there is one
    (GO-BUGS 22).
17. **`State` of a running container answers from the shim's record**
    (2026-12-14). Go runs `runsc state` for every `State` of a created or
    running container. containerd calls `State` after every task or exec
    start and on every task lookup (CRI `ExecSync` looks the task up
    first), so that is one runsc process per call. Ours answers from its
    own record, and for a container that owns its sandbox, also checks the
    pinned sandbox pidfd, so a dead sandbox reads as stopped as `runsc
    state` would say. It still asks runsc when:
    - the container is created, not started: nothing waits on it yet, so
      the record would not see its sandbox die;
    - a `Pause` was sent and no `Resume` has succeeded since (both under
      the runtime lock): only runsc knows whether the pause took;
    - FUSE abort is on, which uses `runsc state` to detect a sandbox
      wedged in `Kernel.Pause`.

    `Kill` keeps `runsc state` for its check and retries: it holds the
    runtime lock, so the shim's record cannot change while it waits.
    The record turns `stopped` when the exit is processed: for a
    subcontainer when `runsc wait` returns (milliseconds after the exit),
    for a pod's sandbox container when the sandbox process has exited,
    after its teardown. `runsc state` asks the sandbox and can say
    `stopped` during that teardown. The record is updated before `TaskExit`
    is published, so a caller acting on that event sees `stopped`.
18. **No `runsc wait` for a pod's sandbox container** (2026-12-14; this
    is the design note that D6 asks for). Go keeps a `runsc wait` process
    alive for every container. For a root container, `runsc wait` returns
    only after the sandbox process exits (`Sandbox.Wait`, `waitForStopped`),
    and the sandbox exits with the root container's status
    (`runsc/cli/cli.go`, 128 + signal if killed). The shim is the
    sandbox's subreaper, so for a pod's sandbox (pause) container
    (`io.kubernetes.cri.container-type: sandbox`) ours waits for that exit
    itself: one process fewer per pod. App containers, other root
    containers (`ctr run`), and every container in shim mode keep their
    `runsc wait`.

    Only the pod's sandbox container, because `runsc wait` also bounds a
    wedged teardown: it gives up 2 minutes after the root container exits
    (`waitTimeout` in `waitForStopped`, `runsc/sandbox/sandbox.go`), and the
    shim then kills the sandbox and reports exit 128. The shim cannot see
    when the root container exits without asking runsc, but a pause
    container exits only when killed. So from the first `SIGKILL` the shim
    sends it, the shim gives the sandbox 2 minutes to exit and then kills
    it; the exit is then 137. A root container that can exit by itself has
    no such starting point, so it keeps `runsc wait`.

    Ours also falls back to `runsc wait` when:
    - the sandbox was not pinned at create (not verified as this bundle's
      `runsc-sandbox`), or is not the shim's child;
    - runsc's lifecycle CPU policy may apply: it is on by default
      (`max(4x,1000m)`) and applies when the spec sets a CPU quota and the
      sandbox is not in a pod (`runsc/container/container.go`). `runsc
      wait` is what switches the sandbox to that CPU limit for teardown.
      A pause container in a pod has the pod cgroup, so this applies only
      to a sandbox container run outside one;
    - FUSE abort is on: those setups expect teardown to wedge, and use
      `runsc wait`'s bound together with the FUSE abort on kill.

    Other differences: a sandbox that fails after its root container exited
    (a failed final metrics export, a panic in teardown) exits with its own
    status, which ours reports; `runsc wait` reported the container's. And
    if the pause process exits by itself (it does not, short of a crash),
    a wedged teardown after that has no bound until a `SIGKILL` arrives.

Kept on purpose, after review:

- **The 5 s `WaitDelay` on runsc commands**: it now only guards against a
  child that keeps an output pipe open; no normal create hits it.
- **Log format and messages** (D7), and Go's error texts: operators and
  containerd see the same messages.

### 10.1 Deviations taken while implementing (approved 2026-11-29)

1. **`TaskOOM` goes through the ordered event channel.** Go publishes it
   straight to the publisher (item 3), so it can overtake earlier events. In
   ours it queues behind them. It can still come after `TaskExit` when the
   kernel reports the OOM late. Reverting means a second, unordered path.
2. **Queued events are flushed at shutdown.** The forwarder stops taking
   events and publishes what is queued, within containerd's 5 s shutdown
   wait. Go closes the channel and may exit before the forwarder drains it.
3. **`start` reads the runtime options from stdin** (§12.4). Only the
   sandbox service uses them.
4. **A lost exit status is taken from the reaped sandbox** (approved
   2026-12-02). If a root container exits before `runsc wait` reaches its
   sandbox, the sandbox is gone too, and runsc, which is not its parent,
   fails with "sandbox no longer running and its exit status is
   unavailable". Go then reports 128 (`InternalErrorCode`); the integration
   test `t_run_exit_code` hit this with both shims for `ctr run ... true`.
   The shim is the sandbox's subreaper and the sandbox exits with the
   container's status (`runsc/cli/cli.go`, 128 + signal if killed), so on
   exactly that error we use the reaped exit of the container's pid (reaped
   after `runsc create` started), waiting up to 2 s for it. Otherwise we
   behave as Go does.
5. **A container without a CRI type annotation owns its sandbox**
   (approved 2026-12-02). Go sets `Init.Sandbox` only for the CRI `sandbox`
   type, so for `ctr run` or BuildKit containers it gives the stdio to
   `runsc start`, which ignores it for a root container. The app then gets
   `runsc create`'s output pipe as its stdio: output is lost, writes fail,
   and every create waits out the 5 s `WaitDelay` (gVisor #12198, open fix
   PR #12873). Like that PR, we treat `Unspecified` as `Sandbox`.
6. **`TaskExit` never comes before the start event** (2026-12-13). In Go,
   the exit of a process that ends at once can be published before
   `Start` sends `TaskStart` / `TaskExecStarted` (gVisor #18138). While a
   `Start` runs, an exit for that process is held, and queued again once
   the start event is queued or the start fails (`HeldExits` in
   `service.rs`), as containerd's runc shim does.

### 10.2 Supported containerd versions per mode

Task mode works on containerd 2.0 and later. Shim mode (`sandboxer =
"shim"`) needs containerd 2.4 or later: before v2.4.0 (fix b88ab5af4),
containerd's CRI starts a sandboxed task with `WithTaskAPIEndpoint`, which
decodes the runtime options as runc options and fails for runsc's. The pod
starts but none of its containers can. Approved 2026-12-02.

## 11. Decisions (2026-11-28)

Each decision says what changes relative to the Go shim.

- **D1. No restore and no checkpoint server.**
  - `Restore`, `CreateWithFSRestore`, and `gvisor.task.TaskService`
    (`enable_hibernate_server`) are not implemented.
  - The `enable_hibernate_server` key is ignored (§10 item 15).
  - The task API's `Checkpoint` returns `Unimplemented`, as in Go.
- **D2. `config.json` rewriting keeps unknown fields.** The spec is edited as
  a JSON value and written back. This deviates from Go, which drops them.
- **D3. Stats always use the cgroup v2 metrics proto**
  (`io.containerd.cgroups.v2.Metrics`). This fixes §10 item 1.
- **D4. cgroup v2 only.**
  - The cgroup v1 OOM epoller is not ported.
  - On a host that is not unified, the daemon logs an error, and `Create`
    fails with `FailedPrecondition`
    (`"cgroup v1 is not supported: failed precondition"`).
- **D5. containerd 2.0+ only.** This means the task v3 API and the bootstrap
  version 3 JSON reply. The JSON reply is accepted by every 2.x version; this
  is checked against 2.0, 2.1, and 2.4. We do not read stdin
  `BootstrapParams` or answer with a protobuf `BootstrapResult`. There is no
  task v2 API.
- **D6. `runsc wait` per container is kept**, except for a pod's sandbox
  container (§10 item 18). Removing it for app containers would
  need a sandbox-wide wait in runsc; any such change gets its own design
  note first.
- **D7. Logging.** The format (logrus text) and levels are the same as Go's,
  but the lines need not be byte-identical.
- **D8. Symlink hardening beyond Go.** Paths that a container image, a pod
  spec, or a volume can influence are resolved without following symlinks.
  - **Bundle files** (`config.json`, `state.json`, `log.json`, the pid files,
    `rootfs`) are opened with `openat2(bundle_fd, name,
    RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`.
  - **The rootfs mount target** is opened `O_PATH | O_NOFOLLOW`, and the mount
    is done through `/proc/self/fd/N`.
  - **Kubelet volume paths:**
    - The glob under `/var/lib/kubelet/pods/<uid>/volumes/*/<name>` is matched
      by walking the tree with `openat2(RESOLVE_NO_SYMLINKS)`.
    - `isEmptyDirEmpty` and `statfs` work on that fd (`fdopendir`,
      `fstatfs`).
    - A symlinked component makes the lookup fail. The volume is then treated
      as not found, which for the sandbox is a `Create` error, as Go's
      "unexpected matched volume list" is.
  - **The sandbox bundle** reached through `io.kubernetes.cri.sandbox-id`
    (`<bundle>/../<sandbox-id>`) is opened the same way.
  - **Two paths are left as Go has them:** the stdio FIFOs and the console
    socket, which containerd creates (same `fifo.OpenFifo` semantics, with
    `O_NOFOLLOW` added), and the `runsc` binary path from the options.

  `openat2` requires Linux 5.6, which is below what cgroup v2 with systemd
  needs in practice.
- **D9. Sandbox API: a real implementation.** Section 12 has the design.

### D10. Name: `containerd-shim-runsc-v2`, runtime type `io.containerd.runsc.v2` (2026-11-29)

The user chose to name the Rust shim `containerd-shim-runsc-v2`. containerd
derives the binary name from the runtime type, so the runtime type is
`io.containerd.runsc.v2` and both shims can be installed side by side; a
node switches by changing `runtime_type` (or `runtime_path`). What changes
from Go: the name in `-info` (`RuntimeInfo.name`) and the
`io.containerd.runsc.v2: ` prefix of fatal errors (`shim.Run` prints
`manager.Name()`). Everything else stays as in Go: the options proto
(`runtimeoptions.v1.Options`, and any `TypeUrl`, including the documented
`io.containerd.runsc.v1.options`), socket and state layout,
annotations, events and error codes. `RuntimeInfo.version` stays `v1.0.0`
as in Go.

## 12. Sandbox API: the shim as a containerd sandbox controller

containerd 2.x can run CRI pods in **shim mode**: `sandboxer = "shim"` on the
runtime handler. In that mode, containerd's CRI plugin does not create a pause
container itself. It calls the shim's `containerd.runtime.sandbox.v1.Sandbox`
service and then places the pod's containers into the shim's address through
the task API. The Go gVisor shim cannot do this today: all nine methods return
`Unimplemented`. In the default `podsandbox` mode the sandbox service is never
called, so implementing it does not change any existing behavior.

### 12.1 What containerd does

This is read from containerd v2.1.5: `internal/cri/server/sandbox_run.go`,
`plugins/sandbox/controller.go`, and `container_create.go`.

1. **`RunPodSandbox`.**
   1. CRI creates the network namespace and runs CNI.
   2. The controller creates a bundle and runs `shim start` with
      id = sandbox id.
   3. It calls `CreateSandbox{sandbox_id, bundle_path, options, netns_path}`.
      `options` is the CRI `runtime.v1.PodSandboxConfig` as an `Any`. `rootfs`
      is empty: no pause image is pulled.
   4. It calls `StartSandbox`, which returns `{pid, created_at}`. The shim's
      address becomes the pod's endpoint.
   5. It starts a goroutine that blocks in `WaitSandbox`.
2. **Containers.**
   - `CreateContainer` calls `SandboxStatus` (for the sandbox id and pid) and
     `Platform`.
   - It mounts the sandbox's `/etc/hosts`, `/etc/resolv.conf`, `/etc/hostname`
     and `/dev/shm` *only if they exist* under CRI's own sandbox root
     directory. In shim mode they do not exist, because their ownership is
     delegated to the sandbox controller.
   - The container's task is then created on our socket with
     `io.kubernetes.cri.container-type=container` and
     `io.kubernetes.cri.sandbox-id=<sandbox id>`.
3. **`PodSandboxStatus`** calls `SandboxStatus`.
   - `state` must be a CRI enum name: `SANDBOX_READY` or `SANDBOX_NOTREADY`.
   - `NotFound` is read as "the shim died", which shows as `NOTREADY`.
   - After a containerd restart, recovery calls `SandboxStatus` and
     `WaitSandbox` again.
4. **`StopPodSandbox`** calls `StopSandbox{timeout_secs}`. `NotFound` and
   `Unavailable` are ignored.
5. **`RemovePodSandbox`** calls `ShutdownSandbox`, then deletes the shim, which
   runs our `delete` action.
6. **Stats** (`ListPodSandboxStats`) call `SandboxMetrics`.

### 12.2 What the shim does

- **`CreateSandbox`.**
  1. Decode `PodSandboxConfig`. We vendor the needed messages from
     `k8s.io/cri-api` (Apache-2.0).
  2. Generate the root container's OCI spec by porting containerd's
     `podsandbox` `sandboxContainerSpec` (Linux parts):
     - hostname, and the UTS, IPC and PID namespace options,
     - the network namespace from `netns_path`,
     - the cgroups path from `cgroup_parent`, in systemd `slice:prefix:id`
       form when the parent ends in `.slice`,
     - sysctls, resources and overhead,
     - the CRI annotations (`container-type=sandbox`, `sandbox-id`, `-name`,
       `-namespace`, `-uid`, `-log-directory`), and
     - the pod annotations allowed by the handler (see S3).
  3. Create the pod files in the bundle: `hosts`, `resolv.conf` (from
     `dns_config`), `hostname`, and the `/dev/shm` tmpfs. Mount them into the
     root container. Workload containers get them through §12.3.
  4. Write `config.json` with no `process` and no `root`, then run:
     - volume and annotation rewriting, and `setPodCgroup`,
     - `runsc create --no-root-container` and the sandbox pidfd pin, and
     - OOM watching on the sandbox cgroup.
- **`StartSandbox`** runs `runsc start <sid>` and starts watching the sandbox
  pidfd (§12.3). It returns the sandbox pid and `created_at`.
- **`WaitSandbox`** blocks until the root container exits and returns its exit
  status. The root container is not in the task container map. No `TaskExit`
  is published for it, because CRI does not track it as a task.
- **`SandboxStatus`** returns:
  - `state`: `SANDBOX_READY` while the root container runs,
    `SANDBOX_NOTREADY` afterwards,
  - the pid, `created_at` and `exited_at`, and
  - with `verbose`, an `info` JSON shaped like `podsandbox`'s
    (`pid`, `processStatus`, `netNamespacePath`, `runtimeSpec`,
    `sandboxID`).
- **`StopSandbox`:** the sequence in §12.3. It then waits for the sandbox
  process to exit.
- **`ShutdownSandbox`:**
  1. `runsc delete` the root container.
  2. Unmount and remove the pod files.
  3. Mark the shim for exit once no containers are left. The existing
     `Shutdown` logic applies.
- **`PingSandbox`** returns OK if the sandbox exists, and `NotFound`
  otherwise.
- **`Platform`** returns `linux/amd64`, or `linux/arm64/v8`.
- **`SandboxMetrics`** returns a `containerd.types.Metric{id, timestamp,
  data = v2 Metrics}` built from `runsc events --stats <sandbox id>`.

A shim serves exactly one sandbox, the one whose id it was started with. Any
other id gets `NotFound`.

### 12.3 No root container: `runsc create --no-root-container`

`runsc` in this checkout (`runsc/cmd/create.go`, `container.Args.NoRootContainer`)
can boot a sandbox with no root container process. We use that instead of a
pause container. The relevant behavior:

- **Spec.** The sandbox spec must have no `process` and no `root`, and no gofer
  is started. It still carries the `linux` section (namespaces with the CNI
  netns path, cgroups path, sysctls, resources) and the annotations, including
  the `dev.gvisor.spec.mount.*` hints that `UpdateVolumeAnnotations` and
  `configureShm` add.
- **Start.** `runsc create --no-root-container --bundle B --pid-file P <sid>`
  is followed by `runsc start <sid>`, as the gVisor tests do. There is no
  console socket and no stdio for the root.
- **Kill.** `runsc kill <sid>` is refused for the root ("use `runsc delete`
  to stop it"), so `StopSandbox` never signals the root:
  1. SIGTERM each workload container (`runsc kill <cid> 15`).
  2. Wait up to `timeout_secs`.
  3. SIGKILL (`runsc kill --all <cid> 9`).
  4. `runsc delete --force <sid>`.
- **Delete.** `runsc delete <sid>` without `--force` succeeds only when no
  container is running, which `ShutdownSandbox` relies on.
- **Wait.** `runsc wait <sid>` on the root returns status 0 once the sandbox
  stops. Instead of keeping a `runsc wait` process for the sandbox, we watch
  the pinned sandbox pidfd from `pinSandboxPidfd`, which the reactor polls.
  - Because the shim is a subreaper, the sandbox is its child, and the reaper
    gives the real wait status.
  - `WaitSandbox` reports that status: the exit code, or 128 + signal.
  - This saves one Go `runsc` process per pod compared with a pause-style
    design.
  - It is a design choice, not Go parity, since Go has no shim mode.

### 12.3.1 Pod files for workload containers

In `podsandbox` mode, containerd creates `hosts`, `resolv.conf`, `hostname`
and the `/dev/shm` mount under its own sandbox root and bind-mounts them into
every workload container. In shim mode it delegates that to the controller.
So the shim:

- creates them in `<sandbox bundle>/pod/` with `openat2` and no symlinks:
  - `hosts` is a copy of the host's `/etc/hosts`, as containerd makes it,
  - `hostname` comes from `PodSandboxConfig.hostname`,
  - `resolv.conf` is built from `dns_config` the way containerd builds it, or
    copied from the host's `/etc/resolv.conf` when `dns_config` is empty, and
  - `/dev/shm` is a size-limited tmpfs (64 MiB, containerd's default), unless
    the pod uses the host IPC namespace;
- adds the corresponding bind mounts during the workload container's task
  `Create`, with the same rules containerd applies:
  - skip any path already in the container's mounts, except the private
    `/dev/shm` tmpfs (`source: shm`) from containerd's default spec, which
    the pod's `/dev/shm` replaces, as CRI's `WithMounts` does (before
    containerd's `sandboxSharedFile`, which is newer than v2.4.0, CRI adds
    no pod files in shim mode, so the shim must),
  - `readonly` follows `readonly_rootfs`,
  - `/dev/shm` is not added with host IPC, and
  - the `/dev/shm` mount gets the gVisor pod-shared annotation path
    (`configureShm`), as it does today.

### 12.4 Verified against containerd (2026-11-29)

Read from containerd `main` (v2.4.0-348-g59228e1af) and v2.1.0.

- **Runtime options.** `CreateSandbox` carries only the `PodSandboxConfig`.
  containerd passes the runtime options (with `ConfigPath`) on the stdin of
  `shim start`: as a marshaled `Any` up to v2.1, and as a `BootstrapParams`
  extension after. The Go gVisor shim ignores stdin. Ours reads it in
  `start`, saves the `Any` to `<bundle>/runtime-options.pb` (0600), and
  `CreateSandbox` loads it; without it, the defaults are used, as in task
  mode. Task-mode containers still take their options from `Create`, as in
  Go. The bootstrap form is told apart from a bare `Any` (fields 1 and 2
  overlap) by its id and namespace matching the flags.
- **`config.json`.** CRI sets `info.Spec` only after `StartSandbox`, so the
  sandbox bundle has no `config.json` at `start`. Ours does not read it
  there.
- **Bootstrap reply.** containerd after v2.1 tries a protobuf
  `BootstrapResult` first and falls back to the JSON v3 reply we print.
- **Pod files after v2.1.** `StartSandboxResponse` gained `spec` (field 3),
  and CRI then finds the pod files through that spec's mounts
  (`sandboxSharedFile`). We return the spec, with `/etc/hosts` and
  `/etc/hostname` mounts listed too. The vendored v1.10.0 proto lacks the
  field, so the response type is written by hand in `shim-protos::cri`.
  The task `Create` path still adds the mounts and skips any destination
  already present, so both containerd generations work.
- **Exit.** In shim mode containerd never sends a task `Shutdown`; after
  `ShutdownSandbox` it closes the connection and removes the bundle. The
  shim exits on its own once the sandbox is shut down and no task is left,
  and `ShutdownSandbox` unmounts the pod shm first so the bundle can be
  removed.
- **Not done here, for the integration run to show:** the exact verbose
  `info` that `crictl inspectp` prints, 2.0 versus 2.1+ differences, and
  exec, logs, attach and port-forward in a shim-mode pod.

Differences from `podsandbox` that follow from having no root process:
`process.oomScoreAdj` (`WithPodOOMScoreAdj`) and the image-derived env,
args and cwd are not set. `enable_unprivileged_ports` and
`enable_unprivileged_icmp` are containerd settings the shim cannot see;
it applies their defaults (on). User namespace options are not read.

### 12.4.1 Original questions

- How the runtime options (`ConfigPath`, and from it `config.toml`) reach the
  shim in shim mode, given that `CreateSandbox` carries only
  `PodSandboxConfig`.
- Whether containerd writes a `config.json` into the sandbox bundle in shim
  mode (`info.Spec` may be nil).

  The Go `start` with `grouping` enabled fails when `config.json` is missing.
  Ours does not read `config.json` in `start`.
- The exact verbose `info` fields that `crictl inspectp` shows.
- Differences between containerd 2.0 and 2.1+ in shim-mode CRI. Shim mode was
  marked experimental in 2.0.
- That `ctr`/`crictl` exec, logs, attach, and port-forward work for workload
  containers in a shim-mode pod.

## 13. Answers to the follow-up questions (2026-11-28)

- **S1.** No pause container. We use `runsc create --no-root-container`
  (§12.3).
- **S2.** We add the pod files to workload containers, as containerd does in
  `podsandbox` mode (§12.3.1).
- **S3.** In shim mode, we pass through only the `dev.gvisor.*` and
  `io.kubernetes.cri.*` annotations from `PodSandboxConfig`.
- **S4.** We support containerd 2.0 and later.
