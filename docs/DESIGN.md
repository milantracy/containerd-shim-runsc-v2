# containerd-shim-runsc-v2: design

A Rust port of gVisor's containerd shim (`gvisor/pkg/shim/v1`, `gvisor/shim`,
gVisor commit `f67d11062`, built against containerd 2.1). The Go shim is a
reference, not a spec: where it has a bug or a poor choice, we fix it and
record it in §10 and `docs/GO-BUGS.md`.

## 1. Goal

A binary (`containerd-shim-runsc-v2`, runtime type `io.containerd.runsc.v2`,
D10) that behaves like `containerd-shim-runsc-v1` in everything containerd
and the kubelet can observe, with less memory per pod and faster start.
Anything alive for the life of a pod (threads, heap, fds, child processes)
is a cost to justify. Results: `docs/BENCHMARK.md`.

## 2. What the Go shim does

### 2.1 Process model

containerd runs the binary in the bundle directory, in four ways:

| Invocation | What it does |
|---|---|
| `-info` | Prints a `RuntimeInfo` proto: name, version `v1.0.0`, the OCI features JSON. |
| `-v` | Prints the version. |
| `start` | Listens on `unix:///run/containerd/s/<sha256(address/ns/id)>`, writes `address`, re-execs itself as the daemon with the listener as fd 3 in a new process group, writes `shim.pid`, sets its `oom_score_adj` to -999, and prints the bootstrap v3 JSON. (Go also groups containers by annotation; ours does not: §10 item 12.) |
| `delete` | `runsc delete --force`, unmounts `<bundle>/rootfs` under a cross-process lock, prints a `DeleteResponse` with exit 137. |
| (none) | The daemon: child subreaper, `log` FIFO as stderr, ttrpc on fd 3, reaps on `SIGCHLD`, shuts down on `SIGTERM`/`SIGINT`. |

Bootstrap v3 makes containerd use the task v3 API.

### 2.2 Wire surface

- `containerd.task.v3.Task`, all methods. `Checkpoint` returns
  `NotImplemented`; `Shutdown` exits only when no containers are left.
- `containerd.runtime.sandbox.v1.Sandbox`: all `NotImplemented` in Go; ours
  implements it (§12).
- Go's optional `gvisor.task.TaskService` (hibernate server) and
  `Restore`/`CreateWithFSRestore` are not ported (D1).
- Events go to `$TTRPC_ADDRESS` (`Events/Forward`), 5 s timeout each,
  requeued up to 5 times with backoff.

### 2.3 How exit status is obtained

- **Container init:** after `runsc start`, a `runsc wait ID` child lives as
  long as the container; its JSON gives the exit status. If it fails, the
  shim kills the container and reports 128. Ours skips it for a pod's
  sandbox container (§10 item 18).
- **Exec:** `runsc exec --detach` lives as long as the process; its own exit
  status is the process's.
- **Reaper:** the sandbox, gofer and other `runsc create` daemons are
  reparented to the shim, which reaps everything with `wait4(-1)`.

So each pod keeps `runsc` processes besides the shim: one `runsc wait` per
running container and one `runsc exec` per running exec. They are Go
binaries and outweigh the shim's own memory.

### 2.4 Exits and events

On an init exit: `runsc kill --all SIGKILL`, check the cgroup for an OOM
kill, set the status, send `TaskOOM` if not yet sent, then `TaskExit`. Task
events go through one ordered channel to one forwarder. Publish errors are
logged, never fatal.

## 3. Crate layout

```
crates/
  shim-protos/              generated protobuf types (containerd/api v1.10.0, the sandbox
                            API from containerd main, cgroups v2 stats, runtimeoptions,
                            CRI subset); no protoc at build time
  ttrpc-lite/               ttrpc framing, server and client on tokio
  oci-rewrite/              config.json edits: volumes, annotations, pod cgroup
  rootfs-mount/             rootfs mount and unmount (port of containerd core/mount)
  teardown/                 delete-time cleanup: unmount lock, FUSE abort, processes
  containerd-shim-runsc-v2/ the binary: manager (start/delete/info), shim (daemon),
                            service, sandbox (§12), proc/ (init, exec, io, console),
                            runsc, reaper, oom, events, log
fuzz/                       ttrpc server, OCI spec, mountinfo, FUSE minors
tests/integration/          ctr/crictl suite, run against either shim
tests/k8s/                  k3s smoke test
tests/go-harness/           ttrpc interop against Go's ttrpc
tests/bench/                benchmark (docs/BENCHMARK.md)
```

Ported files keep the gVisor (and containerd) copyright headers; `LICENSE`
and `NOTICE` record the attribution.

## 4. Not building on rust-extensions

We vendor the `.proto` files but not the `containerd-shim`,
`containerd-shim-protos` or `ttrpc` crates (checked 2026-11-28, v0.12/0.10):

- `containerd-shim::run()` owns start, delete, re-exec and sockets, and does
  them differently from Go (`-socket` instead of fd 3, no `setpgid`, no
  `oom_score_adj`), so little of it would stay in use.
- Its sync ttrpc server runs about 10 threads per connected shim; the async
  one pulls `futures`, `async-trait`, `tokio-vsock` and nix 0.26. One thread
  is the point of the port.
- Its protos are containerd 2.3's; we generate from the exact files Go uses.

ttrpc itself is small (10-byte header, request/response messages, 4 MiB
frame limit), about 600 lines, and tested against Go's `ttrpc` both ways.
The cost is maintaining it and following future shim-protocol changes.

## 5. Dependencies

| Crate | Why |
|---|---|
| `tokio` (`rt`, `net`, `io-util`, `time`, `signal`, `sync`, `macros`; no multi-thread runtime, no `process`) | One-thread reactor, timers, signals, blocking pool. |
| `prost` | Protobuf; no reflection, small code. |
| `rustix` | Safe syscalls: mount, `openat2`, flock, pidfd, wait4, inotify, `SCM_RIGHTS`, pty. |
| `libc` | The few calls rustix lacks (`prctl`, loop-device `ioctl`). |
| `serde`, `serde_json` | OCI spec, runsc JSON output, `state.json`, bootstrap. |
| `toml` (parse only) | The `ConfigPath` file. |
| `sha2` | Socket address and lock names, byte-identical to Go. |

Not used: `oci-spec` (would re-serialize fields we do not touch),
`cgroups-rs`, `nix`, `tracing`, `async-trait`, `futures`. Protos are
regenerated with `cargo xtask protos`.

## 6. Threading and async model

- **One thread.** A `current_thread` tokio runtime. Every wait is on a
  nonblocking fd: the ttrpc socket, child pipes, FIFOs, the pty, inotify,
  the `SIGCHLD` self-pipe. Go has `GOMAXPROCS=2`, runtime threads, and one
  blocked thread per OOM watcher.
- **Blocking pool for calls that can wedge:** mount, unmount, `statfs`,
  reads that may hit FUSE. `thread_keep_alive` is 1 s, so an idle shim is
  back to one thread. Where Go leaves a goroutine blocked on purpose (one
  in-flight unmount per key), we do the same with a pool thread.
- **runsc children are spawned on the runtime thread.** `PR_SET_PDEATHSIG`
  fires when the forking *thread* exits, so a pool thread would kill
  `runsc wait` on its way out, and the reaper is per thread.
- **Reaper.** No `tokio::process`. A child is spawned and registered in one
  synchronous step, so its exit cannot be reaped before its waiter exists.
  On `SIGCHLD` the reaper drains `waitpid(-1, WNOHANG)` and hands each exit
  to its waiter; exits nobody waits for yet (a `runsc exec --detach` child
  whose pid comes from a pid file) are kept for 60 s.
- **Concurrency as in Go.** Each request is its own task. The per-process
  runtime lock is a `Semaphore(1)` acquired under the same deadline that
  bounds the `runsc` call. A ttrpc `timeout_nano` becomes the request's
  deadline; a closed connection does not cancel a handler, which could leave
  a process half-created. `runsc` children are killed on cancellation and
  their pipes force-closed 5 s after exit (`WaitDelay`).
- **Memory.** glibc malloc; release profile `opt-level="s"`, fat LTO, one
  codegen unit, `panic="abort"`, stripped.

## 7. Safety rules

- **Errors** are `ShimError { kind, msg }`, kinds mirroring `errdefs`, texts
  built like Go's `%w` chains, mapped to ttrpc codes as `errgrpc.ToGRPC`
  does.
- **No panics on input.** Bad protobuf, JSON, frames over 4 MiB, bad UTF-8
  and overflow are errors: a panic aborts and kills the pod. Parsers of
  untrusted input are fuzzed.
- **fds** are `O_CLOEXEC`; a child inherits only what is placed explicitly.
- **Symlinks:** see D8.
- **`unsafe`** only in the binary (the `pre_exec` closure, adopting fd 3,
  registering fds with the reactor) and `rootfs-mount` (loop-device
  `ioctl`, `unshare`), each with a SAFETY comment. `ttrpc-lite`,
  `oci-rewrite` and `teardown` deny `unsafe_code`.

## 8. Build order (done)

0. Protos, ttrpc, flags, `-v`, `-info`, logging.
1. One container's lifecycle, rootfs, reaper, publisher.
2. Exec and stdio, console.
3. Pods: annotations, volumes, pod cgroup, FUSE abort, sandbox pinning.
4. Stats, update, pause, resume, OOM.
5. Sandbox API (§12).
6. Checkpoint and restore: dropped (D1).

Go's unit tests were ported with the code they cover.

## 9. Testing

See `tests/README.md`. In short: unit tests per crate; fuzzing (`fuzz/`); the
integration suite runs the same `ctr`/`crictl` cases against the Go and the
Rust shim in a private containerd (2.0, 2.1, 2.4), comparing exit codes,
output, the ordered event stream and leftover files; a k3s smoke test; ttrpc
interop against Go. Needs root, cgroup v2, `runsc`, `crictl` and CNI
plugins.

## 10. Go behaviors that look like bugs, and what we do

1. **Stats metrics version from `runsc_config`, not the host.** Go sends v1
   metrics on cgroup v2 with cgroupfs. Ours always sends v2 (D3, D4).
2. **`TaskExit` before `TaskStart`.** Fixed (§10.1 item 6).
3. **Async OOM events after `TaskExit`.** Ours orders `TaskOOM` with the
   other events (§10.1 item 1); it can follow `TaskExit` only when the
   kernel reports the OOM late.
4. **Error codes for a container that is not created.** Ours returns
   `NotFound`; `Process("")` is the init process.
5. **`runsc_config` flags in random order.** Ours sorts them.
6. **Rewriting `config.json` drops unknown fields.** Ours keeps them (D2).
7. **`Features` are compiled in.** Same as Go, generated by
   `tools/gen-features.sh`.
8. **`isDaemon()` scans all of `os.Args`.** Not applicable (D1).
9. **`ReceiveMaster` has no timeout** (gVisor #18137). Ours gives up after
   30 s and rejects up front a root container whose task asks for a
   terminal its spec lacks (`check_terminal`), where runsc never connects.
10. **`getLastRuntimeError` decodes all of `log.json` on every error.**
    Kept: error path only.
11. **`Features` reports cgroup v1 supported and v2 not.** Ours reports v2
    only.
12. **`grouping` is legacy.** Since containerd 2.0 a container with a
    sandbox id goes straight to its sandbox's shim without `start`
    (bootstrap v3 needed from 2.1). So a pod always has one shim. Ours has
    no grouping; `start` keys the socket by id, and a `grouping` key is
    ignored.
13. **The extension interface** (restore hooks). Not ported (D1).
14. **`runsc kill --all` after the sandbox is gone.** Go runs it at a root
    container's exit and again at `Delete`, and both fail (104 of 161 kills
    in one CI run). Ours skips it when the container owns its sandbox and
    the pinned sandbox has exited.
15. **Config keys and paths.** Ours reads the shim config only from the
    runtime options' `ConfigPath`. Ignored: the fixed paths
    `/run/containerd/runsc/config.toml`, `/etc/containerd/runsc/config.toml`
    and `./config.toml`; `shim_cgroup` (never read in Go either);
    `grouping`; `enable_hibernate_server`. Kept: `binary_name`, `root`,
    `runsc_config`, `log_level`, `log_path`, `io_uid`, `io_gid`.
16. **`Pids` empty for an exited container.** After a restart containerd
    cleans up a shim with no pids, turning an exit that happened while it
    was down into exit 255. Ours lists the init pid while there is one
    (GO-BUGS 22).
17. **`State` answers from the shim's record.** Go runs `runsc state` for
    every `State` of a created or running container, and containerd calls
    `State` after every start and every task lookup (CRI `ExecSync` looks
    the task up first). Ours answers from its record; for a container that owns its sandbox it also
    checks the pinned sandbox pidfd. It still asks runsc when:
    - the container is created but not started (nothing waits on it yet);
    - a `Pause` was sent and no `Resume` has succeeded since (both under the
      runtime lock): only runsc knows whether it took;
    - FUSE abort is on: it uses `runsc state` to detect a sandbox wedged in
      `Kernel.Pause`.

    `Kill` keeps `runsc state`: it holds the runtime lock, so the record
    cannot change under it. The record turns `stopped` before `TaskExit` is
    published: for a subcontainer when `runsc wait` returns, for a pod's
    sandbox container when the sandbox process exits (after teardown, where
    `runsc state` may say `stopped` slightly earlier).
18. **No `runsc wait` for a pod's sandbox container** (D6). For a root
    container, `runsc wait` returns when the sandbox process exits, and the sandbox exits with the root container's status
    (128 + signal if killed). The shim is the sandbox's subreaper, so for a
    pod's sandbox (pause) container (`io.kubernetes.cri.container-type:
    sandbox`) it waits for that exit itself: one process fewer per pod. App
    containers, other root containers (`ctr run`) and shim mode keep
    `runsc wait`.

    `runsc wait` also bounds a wedged teardown: it gives up 2 minutes after
    the root container exits (`waitForStopped`), and the shim then kills the
    sandbox (exit 128). A pause container exits only when killed, so ours
    starts the same 2 minutes at the first `SIGKILL`, then kills the sandbox
    (exit 137). A root container that can exit by itself has no such
    starting point, so it keeps `runsc wait`.

    Ours also keeps `runsc wait` when:
    - the sandbox was not pinned at create or is not the shim's child;
    - runsc's lifecycle CPU policy may apply (on by default; applies when
      the spec has a CPU quota and no pod cgroup parent). `runsc wait` is
      what applies that limit for teardown;
    - FUSE abort is on: such setups expect teardown to wedge and rely on
      `runsc wait`'s bound.

    Other differences: a sandbox that fails after its root container exited
    exits with its own status, which ours reports. A pause process that
    exits by itself (only by crashing) and then wedges teardown has no bound
    until a `SIGKILL` arrives.

Kept on purpose: the 5 s `WaitDelay` on runsc commands (only a child that
holds an output pipe hits it), and Go's log format and error texts (D7).

### 10.1 Deviations taken while implementing

1. **`TaskOOM` goes through the ordered event channel**, so it cannot
   overtake earlier events.
2. **Queued events are flushed at shutdown**, within containerd's 5 s
   shutdown wait. Go may exit before draining.
3. **`start` reads the runtime options from stdin** (§12.4).
4. **A lost exit status is taken from the reaped sandbox.** If a root
   container exits before `runsc wait` reaches its sandbox, runsc fails
   with "exit status is unavailable" and Go reports 128 (seen for `ctr run
   ... true`). On exactly that error ours uses the reaped exit of the
   container's pid, waiting up to 2 s for it.
5. **A container without a CRI type annotation owns its sandbox.** Go gives
   a `ctr run` or BuildKit container's stdio to `runsc start`, which
   ignores it; output is lost and every create waits out the 5 s
   `WaitDelay` (gVisor #12198, fix PR #12873). Like that PR, we treat
   `Unspecified` as `Sandbox`.
6. **`TaskExit` never comes before the start event** (gVisor #18138). An
   exit arriving during `Start` is held until the start event is queued or
   the start fails (`HeldExits`), as containerd's runc shim does.

### 10.2 Supported containerd versions per mode

Task mode: containerd 2.0+. Shim mode (`sandboxer = "shim"`): 2.4+. Before
v2.4.0 (b88ab5af4), CRI decodes the runtime options of a sandboxed task as
runc options, so no container in the pod can start.

## 11. Decisions

- **D1. No restore and no checkpoint server.** `Restore`,
  `CreateWithFSRestore` and `gvisor.task.TaskService` are not implemented;
  `enable_hibernate_server` is ignored; `Checkpoint` returns
  `Unimplemented` as in Go.
- **D2. `config.json` rewriting keeps unknown fields**: edited as a JSON
  value.
- **D3. Stats always use the cgroup v2 metrics proto.**
- **D4. cgroup v2 only.** On a host that is not unified, `Create` fails
  with `FailedPrecondition`.
- **D5. containerd 2.0+ only**: task v3 and the JSON bootstrap v3 reply,
  which every 2.x accepts. No protobuf `BootstrapResult`, no task v2.
- **D6. `runsc wait` per container is kept**, except for a pod's sandbox
  container (§10 item 18). Removing it for other containers needs a
  sandbox-wide wait in runsc.
- **D7. Logging**: logrus text format and Go's levels and messages, not
  byte-identical.
- **D8. Symlink hardening beyond Go.** Paths an image, pod spec or volume
  can influence are resolved without following symlinks:
  - bundle files (`config.json`, `state.json`, `log.json`, pid files,
    `rootfs`): `openat2(bundle_fd, name, RESOLVE_BENEATH |
    RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`;
  - the rootfs mount target: `O_PATH | O_NOFOLLOW`, mounted through
    `/proc/self/fd/N`;
  - kubelet volume paths: walked with `RESOLVE_NO_SYMLINKS`, then
    `fstatfs` and `fdopendir` on the fd; a symlinked component means "not
    found";
  - the sandbox bundle reached through `io.kubernetes.cri.sandbox-id`.

  Left as in Go: the stdio FIFOs and console socket that containerd creates
  (with `O_NOFOLLOW` added), and the `runsc` path from the options.
  `openat2` needs Linux 5.6.
- **D9. Sandbox API: a real implementation** (§12).
- **D10. Name.** `containerd-shim-runsc-v2`, runtime type
  `io.containerd.runsc.v2`, so both shims can be installed side by side.
  Only the `-info` name and the fatal-error prefix differ from Go; the
  options proto (any `TypeUrl`), socket and state layout, annotations,
  events, error codes and `RuntimeInfo.version` (`v1.0.0`) are the same.

## 12. Sandbox API: the shim as a containerd sandbox controller

With `sandboxer = "shim"` on a runtime handler, containerd's CRI does not
create a pause container: it calls the shim's
`containerd.runtime.sandbox.v1.Sandbox` service, then creates the pod's
containers on the shim's address through the task API. Go returns
`Unimplemented` for all of it. The default `podsandbox` mode never calls
this service, so it changes nothing there.

### 12.1 What containerd does

1. **`RunPodSandbox`:** CNI, then `shim start` with id = sandbox id, then
   `CreateSandbox{sandbox_id, bundle_path, options = PodSandboxConfig,
   netns_path}` (no rootfs), `StartSandbox` (returns pid, `created_at`),
   and a goroutine blocked in `WaitSandbox`.
2. **Containers:** `CreateContainer` calls `SandboxStatus` and `Platform`,
   mounts the pod files only if CRI's own sandbox directory has them (in
   shim mode it does not), and creates the task with
   `container-type=container` and `sandbox-id`.
3. **`PodSandboxStatus`** calls `SandboxStatus`; `NotFound` reads as
   `NOTREADY`. Recovery after a restart calls `SandboxStatus` and
   `WaitSandbox` again.
4. **`StopPodSandbox`** calls `StopSandbox{timeout_secs}`.
5. **`RemovePodSandbox`** calls `ShutdownSandbox`, then the shim's `delete`.
6. **Stats** call `SandboxMetrics`.

### 12.2 What the shim does

- **`CreateSandbox`:** reads the pod configuration (§12.5); generates the
  root spec as containerd's `sandboxContainerSpec` does (hostname,
  namespaces, netns, cgroups path, sysctls, annotations); creates the pod
  files (§12.3.1); writes `config.json` with no `process` and no `root`;
  then the usual rewriting, `runsc create --no-root-container`, sandbox
  pinning and OOM watching.
- **`StartSandbox`:** `runsc start`, watch the sandbox pidfd, return pid,
  `created_at` and the pod files (§12.5).
- **`WaitSandbox`:** blocks until the sandbox exits. The root is not a task,
  so no `TaskExit` for it.
- **`SandboxStatus`:** `SANDBOX_READY` or `SANDBOX_NOTREADY`, pid,
  timestamps, and with `verbose` an `info` JSON shaped like `podsandbox`'s.
- **`StopSandbox`:** §12.3, then waits for the sandbox to exit.
- **`ShutdownSandbox`:** `runsc delete`, unmount and remove the pod files,
  exit once no task is left.
- **`PingSandbox`**, **`Platform`** (`linux/amd64` or `linux/arm64/v8`),
  **`SandboxMetrics`** (`runsc events --stats`, v2 metrics).

A shim serves only the sandbox it was started for; other ids get
`NotFound`.

### 12.3 No root container: `runsc create --no-root-container`

runsc can boot a sandbox with no root process, so there is no pause
container:

- **Spec:** no `process`, no `root`, no gofer; it keeps the `linux` section
  and the annotations, including the `dev.gvisor.spec.mount.*` hints.
- **Start:** `runsc create --no-root-container`, then `runsc start`. No
  console and no stdio.
- **Stop:** runsc refuses `kill` on the root, so: SIGTERM each workload
  container, wait up to `timeout_secs`, `runsc kill --all <cid> 9`, then
  `runsc delete --force <sid>`.
- **Delete:** `runsc delete <sid>` without `--force` succeeds only when no
  container runs; `ShutdownSandbox` relies on that.
- **Wait:** no `runsc wait`. The shim watches the pinned sandbox pidfd and,
  as its subreaper, gets the real status (exit code, or 128 + signal). One
  Go process fewer per pod than a pause-style design.

### 12.3.1 Pod files for workload containers

In `podsandbox` mode containerd creates `hosts`, `resolv.conf`, `hostname`
and `/dev/shm` and bind-mounts them into every container; in shim mode the
controller must. The shim creates them in `<sandbox bundle>/pod/` (with
`openat2`, no symlinks): `hosts` copied from the host, `hostname` from the
config, `resolv.conf` from the pod's DNS config (or the host's), and a
tmpfs for `/dev/shm` (64 MiB, or the size containerd 2.5 gives, §12.5)
unless the pod uses host IPC. At each workload container's
task `Create` it adds the bind mounts as containerd would: skip paths
already mounted (except containerd's private `/dev/shm` tmpfs, which the
pod's replaces), `readonly` follows `readonly_rootfs`, and `/dev/shm` gets
the gVisor pod-shared annotation.

### 12.4 Verified against containerd

Read from containerd v2.1.0 and `main` (v2.4.0-348-g59228e1af):

- **Runtime options** reach the shim only on `shim start`'s stdin (an `Any`
  up to 2.1, a `BootstrapParams` after; told apart by matching id and
  namespace). Ours saves them to `<bundle>/runtime-options.pb` (0600) for
  `CreateSandbox`; without them, defaults apply. Task-mode containers take
  options from `Create`, as in Go.
- **No `config.json` at `start`**: CRI sets the spec after `StartSandbox`.
  Ours does not read it there.
- **Bootstrap:** after 2.1, containerd tries protobuf first and falls back
  to our JSON.
- **Pod files after 2.1:** `StartSandboxResponse.spec` lists the pod-file
  mounts, which CRI 2.3 and 2.4 uses; 2.5 uses `attachments` (§12.5). The
  task `Create` path still adds missing ones, so every generation works.
- **Exit:** in shim mode containerd sends no task `Shutdown`; the shim
  exits once the sandbox is shut down and no task is left, after unmounting
  the pod shm so the bundle can be removed.

Differences from `podsandbox`, since there is no root process:
`oomScoreAdj` and image env, args and cwd are not set;
before 2.5, `enable_unprivileged_ports` and `enable_unprivileged_icmp`
take their defaults (on), and from 2.5 CRI's configured values (§12.5);
user namespace options are not applied.

### 12.5 containerd 2.5: sandbox config and attachments

containerd 2.5 (checked on `main` at 8a19275ea, 2026-12-26; not released
yet) defines the contract between CRI and a sandbox shim
(`docs/sandbox-api.md` there). The shim supports both forms:

| | containerd 2.4 | containerd 2.5 |
|---|---|---|
| Pod configuration | `options`: the CRI `PodSandboxConfig` | `sandbox.config`: a `SandboxConfig` that CRI has resolved (`options` and `netns_path` are still sent, deprecated) |
| Annotations | The shim passes the pod's `dev.gvisor.*` and `io.kubernetes.cri.*` annotations and builds the CRI ones | `annotations`: the pod annotations that the runtime's `pod_annotations` allows, plus the CRI ones. Used as sent |
| Sysctls | The pod's, plus the shim's copy of CRI's defaults | The `RuncSandboxConfig` extension: the pod's with CRI's configured defaults. Used as sent |
| `/dev/shm` size | 64 MiB | `dev_shm_size_bytes`, else 64 MiB |
| Pod files for containers | `StartSandboxResponse.spec` | `StartSandboxResponse.attachments` |

The shim uses `sandbox.config` whenever the request has one, and says so
with `CAPABILITY_SANDBOX_CONFIG` in the bootstrap reply (still JSON: every
containerd since 2.4 decodes the capabilities from it, older ones skip
them). `crictl inspectp` shows which form was used as `info.configSource`.

What changes for a user on 2.5: pod annotations (`dev.gvisor.*`, and
`io.kubernetes.cri.*` ones the pod sets itself) reach the sandbox only if
the runtime handler lists them in `pod_annotations`, as in task mode.
Before, shim mode passed them regardless of that list. The
`sandbox-cpu-*`, `sandbox-memory` and `podsandbox.image-name` annotations
are no longer set; neither the shim nor runsc reads them.

Choices:

- **Attachments list the four pod files and no namespaces.** The pod's
  namespaces are inside the gVisor sandbox, so the shim reports none, as a
  VM-based shim does, and CRI keeps deriving the host ones from the sandbox
  pid. With host IPC there is no `/dev/shm` entry: CRI mounts the node's.
- **A namespace with `SCOPE_UNSPECIFIED` or an unknown scope is
  rejected**, as the contract asks, whatever its type. A
  `dev_shm_size_bytes` of 0 counts as not set.
- **Not applied:** the pod user namespace and ID mappings (logged; also not
  applied before), SELinux labels, `oom_score_adj` (no sandbox process of
  the pod's to set it on) and `config.resources` (the kubelet limits the
  pod cgroup).
- **`UpdateSandbox`, `CheckpointSandbox`, `RestoreSandbox`** are not
  registered, so ttrpc answers `Unimplemented`, which containerd accepts.

Tests: the integration suite also runs against containerd `main`, built at
that commit by `tools/build-containerd-main.sh`.
