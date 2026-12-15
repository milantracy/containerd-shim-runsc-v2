# Bugs found in the Go shim while porting it

Found while porting `pkg/shim/v1` to Rust (2026-11/12). Paths are relative to
the gVisor repo unless they name another project. "Rust" says what the port
does: **fixed** (approved deviation, see DESIGN §10.1), **guarded** (keeps the
behavior but closes the hole), or **same** (reproduced on purpose).

Status of upstream reports:

- #18133 (filed): the exit-128 race, item 2.
- #18137 (filed): the console accept hang, item 4.
- #18138 (filed): event ordering, items 9 and 10.
- #12198 (closed as stale, unfixed) and open PR #12873: the `ctr run` stdio
  bug, item 1.
- Item 3 was first listed as a security escape; re-checked 2026-12-02, it is
  not one (see the item).

## gVisor shim (`pkg/shim/v1`)

### Seen failing in the integration tests

1. **`ctr run` / BuildKit containers get no stdio.** `runsc/service.go:858`
   sets `p.Sandbox` only for the CRI `sandbox` type. A container with no
   annotation is a root container to runsc, but `proc/init.go:169` gives its
   I/O to `runsc start` (`init.go:426`), which ignores it for a root
   container. The app inherits `runsc create`'s output pipe as its stdio.
   Output is lost and writes fail; `t_stdout_stderr`, `t_stdin*` and
   `t_large_*` fail. Every create also waits out the 5 s `WaitDelay`
   (`runsccmd/runsc.go:756`). Before that delay was added (9d1aa3e70), create
   hung forever. Upstream: #12198, PR #12873. Rust: fixed.
2. **Fast-exiting containers report exit 128.** `proc/init.go:443` starts
   `runsc wait` after `runsc start` returns. If the root container exits
   first, the sandbox is gone too. runsc, which is not its parent, fails
   with "sandbox no longer running and its exit status is unavailable", and
   the shim reports `InternalErrorCode`. This is intermittent. Upstream:
   #18133. Rust: falls back to the reaped sandbox status (under
   investigation).

### Security / correctness

3. **Volume names go into a glob unescaped.** `utils/volumes.go:139`
   (`volumePath`) builds `/var/lib/kubelet/pods/<uid>/volumes/*/<name>`
   from the pod UID and the volume name, unescaped. The name comes from a
   pod annotation, so `*`, `?` and `[` act as glob characters: a hint can
   resolve to a different path in the pod's own directory, and a malformed
   pattern fails the sandbox create. It is **not** an escape under
   Kubernetes: `volumeName` cuts the name at the first `.` (no `..`), and
   the UID comes from `io.kubernetes.cri.sandbox-uid`, which containerd sets
   after the passthrough annotations, so a pod cannot override it. A UID
   with `..` needs control of the OCI spec, which gVisor's SECURITY.md puts
   out of scope. Hardening, not a vulnerability. Rust: guarded.
4. **`ReceiveMaster` has no timeout** (`proc/init.go:201`,
   `proc/exec.go:267`). runsc sends the pty master before it exits
   successfully, so the trigger is not runsc dying. It is a root container
   whose create request asks for a terminal while the spec has
   `process.terminal: false`: `runsc create` then ignores the socket
   (`runsc/sandbox/sandbox.go:1525`) and the shim waits in `Accept()`
   forever. Upstream: #18137 (reproduced with `t_console_terminal_mismatch`:
   the Go create hangs; reproducer posted). Rust: fixed (rejected up front; the console wait is bounded at 30 s).
5. **Stats return cgroup v1 metrics on cgroup v2 hosts** unless
   `runsc_config["systemd-cgroup"]` is set (`runsc/container.go:214`).
   cAdvisor and `crictl stats` misread them. Rust: fixed (always v2).
6. **Any read error counts as "process dead".** `IsProcessDeadOrZombie`
   (`utils/fuse.go:290`) can wrongly start FUSE-abort-then-kill. Rust:
   fixed (only `ENOENT`/`ESRCH` means gone).
7. **FUSE mounts with a space in the path are never aborted.** mountinfo
   mount points are octal-escaped but compared unescaped (`utils/fuse.go`).
   Rust: fixed (unescaped before matching).
8. **A mountinfo line of 64 KiB or more silently ends the scan**
   (`bufio.Scanner`, `utils/fuse.go:49`, `runsc/oom_v2.go:137`). Rust:
   fixed (no line limit in the FUSE scan or in `rootfs-mount`, which
   failed with "token too long"; the OOM watcher never had one).

### Ordering / races

9. **`TaskExit` can be published before `TaskStart` / `TaskExecStarted`**
   (`runsc/service.go:328`). Upstream: #18138. Rust: fixed (held until
   the start event is sent).
10. **`TaskOOM` can still arrive after `TaskExit`.** The #12838 fix checks
    OOM synchronously at exit, but the async watcher marks the kill
    published before its direct `Publish` (`runsc/oom_v2.go:186-199`), so a
    `TaskExit` sent in that window can overtake it. Upstream: #18138.
    Rust: fixed (ordered channel).
11. **Queued events can be lost at shutdown.** Rust: fixed (drained).
12. **The gofer monitor polls by pid** every 250 ms, so a reused pid hides the
    gofer's death; a pidfd would fix it. Rust: waits on a pidfd as well as
   polling, so a reused pid cannot hide the death.
13. **`Cleanup.Run` can drop the lock file without running the cleanup**
    when the deadline passes just after the lock is taken
    (`utils/cleanup.go:48`). Rust: fixed (once the lease is held, the
    cleanup always runs; the caller still returns at its deadline).

### Minor

14. `runsc_config` flags are emitted in random (map) order. Rust: sorted.
15. `isDaemon()` (`service.go:172`) scans every argument, so an id or
    namespace named `state`/`delete`/`info`/`stats` disables the hibernate
    server. Rust: not applicable (no hibernate server).
16. Pause, Resume and Exec on an uncreated container return Unknown;
    `Process("")` returns FailedPrecondition. Rust: NotFound for an
    uncreated container; `Process("")` is the init process.
17. Features report cgroup v1 supported and v2 not (`specutils.Features()`).
    Rust: fixed (reports v2 only, the one it supports).
18. `getLastRuntimeError` re-decodes all of `log.json` on every error
    (`proc/utils.go:40`). Rust: same; only on the error path, so kept.
19. The GCS FUSE sub-container's `--host-uds=open` is not saved unless
    something else changed the spec (`utils/volumes.go:274`). Rust: fixed.
20. `hostTmpfsSize` can overflow (`utils/volumes.go:341`); a PodUID failure
    in the sandbox branch returns early (skipping `configureShm`);
    `monitorGofer` waits an extra 100 ms. Rust: all three fixed.
21. `grouping` is read only from the fixed `config.toml` paths
    (`manager.go:255`), never from `ConfigPath`. Rust: not applicable; there
    is no grouping (containerd 2.x routes a pod's containers to its
    sandbox's shim itself).
22. `Pids` returns `runsc ps` as is, which is empty for a container that has
    exited but is not deleted (`runsc/service.go:521`). After a containerd
    restart, containerd's shim loader treats an empty list as a leaked shim
    and cleans the task up, so a container that exited while containerd was
    down is reported with exit 255 and reason Unknown. Found on k3s with
    the Rust shim; the Go code has the same path (by reading, not run).
    Rust: fixed (the init pid is listed whenever there is one).
23. `sandboxExecutableMatches` (`proc/init.go:274`) accepts only
    `gvisor_sentry` and `gvisor_sentry_plugin_stack`. runsc can start the
    sandbox through `gvisor-sentry-prewarmer` (`runsc/sandbox/sandbox.go`),
    which execs the Sentry under the same pid, and `runsc create` can
    return before that exec. Then the pin fails ("Cannot verify sandbox
    process"), and a timed-out sandbox termination fails closed for that
    container. Seen in CI for 8 of 448 sandboxes (2026-12-14). Rust:
    fixed (the prewarmer from the same directory is accepted).

## Vendored containerd / moby code (report there)

- `getUnprivilegedMountFlags` ranges over indices, giving `f_flags & 7`; NOEXEC
  and the atime flags are never preserved. containerd `main` fixed the loop
  but still tests `ST_*` statfs bits against `MS_*` values, so `relatime` is
  lost. Rust: fixed (maps each `ST_*` flag to its `MS_*` flag).
- `parseMountOptions` has no propagation entries, so its propagation branch is
  dead.
- `UnmountAll` treats every EINVAL as success. Rust: kept; with our fixed
  flags EINVAL means "not a mount point".
- `Mount.Mount` reports the root as `""` (`target, err :=` shadows it).
  Rust: fixed.
- moby mountinfo `unescape` formats its error as `%!q(MISSING)`. Rust:
  correct message.

## containerd itself

- Before v2.4.0, CRI starts a sandboxed task with `WithTaskAPIEndpoint`, which
  decodes the runtime options as runc options, so shim-mode pods cannot run
  non-runc containers. Fixed in b88ab5af4 (v2.4.0). See DESIGN §10.2.
