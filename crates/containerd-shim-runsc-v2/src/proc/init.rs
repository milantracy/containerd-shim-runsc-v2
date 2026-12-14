// Copyright 2026 The gVisor Authors.
// Copyright The containerd Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A container's init process (`proc/init.go`, `init_state.go`,
//! `deleted_state.go`, `fuse.go`).

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Semaphore, watch};

use super::console::{CONSOLE_TIMEOUT, Console, ConsoleSocket, copy_console};
use super::io::{ProcIo, Stdio, WaitGroup, copy_pipes, open_stdin};
use super::{
    ExitTx, INTERNAL_ERROR_CODE, ProcExit, RUNSC_LONG_TIMEOUT, RUNSC_TIMEOUT, cause,
    handle_stopped_kill, lock, lock_runtime_for, read_pid_file,
};
use crate::ctx::{Cause, Ctx};
use crate::errdefs::{Kind, Result, ShimError};
use crate::log::{Level, go_quote};
use crate::runsc::{CreateOpts, Runsc};
use crate::{debug, error, info, warn};

/// What `runsc wait` says when the root container's sandbox is gone and it
/// cannot get the exit status (`runsc/sandbox/sandbox.go` `Sandbox.Wait`).
const SANDBOX_STATUS_LOST: &str = "sandbox no longer running and its exit status is unavailable";
/// How long to wait for the reaper to deliver the sandbox's exit once
/// `runsc wait` has reported it gone.
const SANDBOX_EXIT_GRACE: Duration = Duration::from_secs(2);

const STATUS_STOPPED: &str = "stopped";
/// How long a sandbox the shim waits for itself may take to exit after a
/// `SIGKILL`, before the shim kills it ([`Init::arm_teardown_bound`]): the
/// bound `runsc wait` would put on it (`waitTimeout` in `waitForStopped`).
const TEARDOWN_BOUND: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Created,
    Running,
    Stopped,
    Deleted,
}

/// `proc.CreateConfig`.
#[derive(Clone, Debug, Default)]
pub struct CreateConfig {
    /// The container id.
    pub id: String,
    /// The bundle path.
    pub bundle: String,
    /// The stdio.
    pub stdio: Stdio,
}

#[derive(Default)]
struct Inner {
    status: i32,
    exited: Option<SystemTime>,
    pid: i32,
    io: Option<ProcIo>,
    stdin: Option<OwnedFd>,
    console: Option<Console>,
    sandbox_pidfd: Option<OwnedFd>,
    /// The pinned sandbox was seen to exit (its pidfd is then closed).
    sandbox_exited: bool,
    io_closed: bool,
    /// When `runsc create` was started: a reaped exit of `pid` counts as
    /// this container's sandbox only if it came after.
    create_started: Option<Instant>,
    /// A `Pause` was sent and no `Resume` has succeeded since: `State`
    /// asks runsc, the only one that knows whether the pause took.
    pause_requested: bool,
    /// The shim waits for the sandbox process itself, without `runsc wait`
    /// ([`Init::direct_wait`]).
    waits_directly: bool,
    /// [`Init::arm_teardown_bound`] ran.
    teardown_bound_armed: bool,
}

/// `proc.Init`.
pub struct Init {
    /// The container id.
    pub id: String,
    /// The bundle path.
    pub bundle: String,
    /// The rootfs mount point.
    pub rootfs: String,
    /// The runsc command wrapper.
    pub runtime: Runsc,
    /// The process's stdio paths.
    pub stdio: Stdio,
    /// The owner of the stdio pipes.
    pub io_uid: u32,
    /// The group of the stdio pipes.
    pub io_gid: u32,
    /// Whether this is the pod sandbox (root) container.
    pub sandbox: bool,
    /// `--user-log` for the sandbox.
    pub user_log: String,
    /// Abort FUSE connections when teardown wedges.
    pub fuse_abort: bool,
    /// A pod's sandbox (pause) container: `ContainerType::Sandbox`.
    pub pod_sandbox: bool,
    /// runsc may give the sandbox a lifecycle CPU limit
    /// ([`oci_rewrite::lifecycle_cpu_limit_may_apply`] of the rewritten spec).
    pub lifecycle_cpu_limit_may_apply: bool,
    /// The Kubernetes pod UID, for FUSE abort.
    pub k8s_pod_uid: String,
    mu: Semaphore,
    state: RefCell<State>,
    inner: RefCell<Inner>,
    wg: Rc<WaitGroup>,
    closer: watch::Sender<bool>,
    wait_block: watch::Sender<bool>,
    exits: ExitTx,
    rootfs_cleanup: Arc<teardown::Cleanup>,
}

/// The fields `newInit` sets.
pub struct InitConfig {
    /// See [`Init::id`].
    pub id: String,
    /// See [`Init::bundle`].
    pub bundle: String,
    /// See [`Init::rootfs`].
    pub rootfs: String,
    /// See [`Init::runtime`].
    pub runtime: Runsc,
    /// See [`Init::stdio`].
    pub stdio: Stdio,
    /// See [`Init::io_uid`].
    pub io_uid: u32,
    /// See [`Init::io_gid`].
    pub io_gid: u32,
    /// See [`Init::sandbox`].
    pub sandbox: bool,
    /// See [`Init::user_log`].
    pub user_log: String,
    /// See [`Init::fuse_abort`].
    pub fuse_abort: bool,
    /// See [`Init::pod_sandbox`].
    pub pod_sandbox: bool,
    /// See [`Init::lifecycle_cpu_limit_may_apply`].
    pub lifecycle_cpu_limit_may_apply: bool,
    /// See [`Init::k8s_pod_uid`].
    pub k8s_pod_uid: String,
}

fn has_no_io(s: &Stdio) -> bool {
    s.is_null()
}

fn log_err(level: Level, err: &dyn std::fmt::Display, args: std::fmt::Arguments<'_>) {
    crate::log::log(level, &[("error", err)], args);
}

impl Init {
    /// `proc.New` plus the fields `newInit` fills in.
    pub fn new(c: InitConfig, exits: ExitTx) -> Rc<Init> {
        Rc::new(Init {
            id: c.id,
            bundle: c.bundle,
            rootfs: c.rootfs,
            runtime: c.runtime,
            stdio: c.stdio,
            io_uid: c.io_uid,
            io_gid: c.io_gid,
            sandbox: c.sandbox,
            user_log: c.user_log,
            fuse_abort: c.fuse_abort,
            pod_sandbox: c.pod_sandbox,
            lifecycle_cpu_limit_may_apply: c.lifecycle_cpu_limit_may_apply,
            k8s_pod_uid: c.k8s_pod_uid,
            mu: Semaphore::new(1),
            state: RefCell::new(State::Created),
            inner: RefCell::new(Inner::default()),
            wg: Rc::new(WaitGroup::default()),
            closer: watch::channel(false).0,
            wait_block: watch::channel(false).0,
            exits,
            rootfs_cleanup: Arc::new(teardown::Cleanup::new()),
        })
    }

    fn st(&self) -> State {
        *self.state.borrow()
    }

    fn transition(&self, s: State) {
        *self.state.borrow_mut() = s;
    }

    fn runtime_error(&self, e: ShimError, msg: &str) -> ShimError {
        super::runtime_error(&self.runtime.log, e, msg)
    }

    /// `Create`.
    pub async fn create(self: &Rc<Self>, ctx: &Ctx, r: &CreateConfig) -> Result<()> {
        let ctx = ctx.with_timeout(RUNSC_LONG_TIMEOUT, Cause::RunscTimeout);
        let mut socket = None;
        if r.stdio.terminal {
            socket = Some(
                ConsoleSocket::new()
                    .map_err(|e| e.wrap("failed to create OCI runtime console socket"))?,
            );
        } else if has_no_io(&r.stdio) {
            let io = ProcIo::null().map_err(|e| e.wrap("creating new NULL IO"))?;
            self.inner.borrow_mut().io = Some(io);
        } else {
            let io = ProcIo::pipes(self.io_uid, self.io_gid, &self.stdio)
                .map_err(|e| e.wrap("failed to create OCI runtime io pipes"))?;
            self.inner.borrow_mut().io = Some(io);
        }
        let pid_file = format!("{}/init.pid", self.bundle);
        let mut opts = CreateOpts {
            pid_file: pid_file.clone(),
            console_socket: socket.as_ref().map(|s| s.path().to_string()),
            ..Default::default()
        };
        if self.sandbox {
            opts.io = match self.inner.borrow_mut().io.as_mut() {
                Some(io) => io.take_child()?,
                None => None,
            };
            opts.user_log = self.user_log.clone();
        }
        self.inner.borrow_mut().create_started = Some(Instant::now());
        if let Err(e) = self.runtime.create(&ctx, &r.id, &r.bundle, opts).await {
            return Err(self.runtime_error(e, "OCI runtime create failed"));
        }
        let pid = read_pid_file(&pid_file)
            .map_err(|e| e.wrap("failed to retrieve OCI runtime container pid"))?;
        self.inner.borrow_mut().pid = pid;
        if self.sandbox {
            self.pin_sandbox_pidfd();
        }
        let r2 = self.create_io(r, socket.as_ref()).await;
        if r2.is_err() && self.sandbox {
            self.close_sandbox_pidfd();
        }
        r2
    }

    async fn create_io(&self, r: &CreateConfig, socket: Option<&ConsoleSocket>) -> Result<()> {
        let mut stdin_reader = None;
        if !r.stdio.stdin.is_empty() {
            let (rd, w) = open_stdin(&r.stdio.stdin)?;
            self.inner.borrow_mut().stdin = Some(w);
            stdin_reader = Some(rd);
        }
        let closer = self.closer.subscribe();
        if let Some(socket) = socket {
            let master = socket
                // Bounded, unlike Go's ReceiveMaster (DESIGN §10 item 9).
                .receive_master(&Ctx::background().with_timeout(CONSOLE_TIMEOUT, Cause::Deadline))
                .await
                .map_err(|e| e.wrap("failed to retrieve console master"))?;
            let console = copy_console(master, stdin_reader, &r.stdio.stdout, &self.wg, &closer)
                .map_err(|e| e.wrap("failed to start console copy"))?;
            self.inner.borrow_mut().console = Some(console);
        } else if !has_no_io(&r.stdio) {
            let mut inner = self.inner.borrow_mut();
            if let Some(ProcIo::Pipe(p)) = inner.io.as_mut() {
                copy_pipes(p, stdin_reader, &r.stdio, &self.wg, &closer)
                    .map_err(|e| e.wrap("failed to start io pipe copy"))?;
            }
        }
        Ok(())
    }

    /// `pinSandboxPidfd`: keeps a pidfd to the sandbox, only if it really is
    /// this bundle's `runsc-sandbox` and has not exited.
    fn pin_sandbox_pidfd(&self) {
        let pid = self.pid();
        let fd = match teardown::open_pidfd(pid) {
            Ok(fd) => fd,
            Err(e) => {
                log_err(
                    Level::Warn,
                    &crate::errdefs::go_errno_text(&e),
                    format_args!(
                        "Cannot pin sandbox process {pid}; timed-out sandbox termination will fail closed"
                    ),
                );
                return;
            }
        };
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let mut matching_bundle = false;
        for a in &args {
            if let Some(b) = a.strip_prefix(b"--bundle=") {
                let b = String::from_utf8_lossy(b);
                matching_bundle = same_file(&self.bundle, &b);
                break;
            }
        }
        let matching_exe = self.sandbox_executable_matches(pid);
        let arg0 = args
            .first()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .unwrap_or_default();
        let base = std::path::Path::new(&arg0)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let polled = poll_now(&fd);
        if polled != Some(false) || base != "runsc-sandbox" || !matching_bundle || !matching_exe {
            warn!(
                "Cannot verify sandbox process {pid} for container {}; timed-out sandbox termination will fail closed (exited {polled:?}, name {}, bundle {matching_bundle}, executable {matching_exe})",
                go_quote(&self.id),
                go_quote(&base)
            );
            return;
        }
        self.inner.borrow_mut().sandbox_pidfd = Some(fd);
    }

    /// `sandboxExecutableMatches`.
    fn sandbox_executable_matches(&self, pid: i32) -> bool {
        let Some(path) = look_path(self.runtime.command_name()) else {
            return false;
        };
        executable_is_gvisor(pid, &path)
    }

    /// `Wait()`.
    pub async fn wait(&self) {
        let mut rx = self.wait_block.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn is_exited(&self) -> bool {
        *self.wait_block.borrow()
    }

    /// `Pid()`.
    pub fn pid(&self) -> i32 {
        self.inner.borrow().pid
    }

    /// `ExitStatus()`: waits for any runtime operation in progress.
    pub async fn exit_status(&self) -> i32 {
        let _g = lock(&self.mu).await;
        self.inner.borrow().status
    }

    /// `ExitedAt()`.
    pub async fn exited_at(&self) -> Option<SystemTime> {
        let _g = lock(&self.mu).await;
        self.inner.borrow().exited
    }

    /// `Status(ctx)`, for the `State` RPC.
    ///
    /// Deviation from Go (DESIGN §10 item 17): a started container's status
    /// comes from the shim's own record, without `runsc state`, except in
    /// the cases of [`status_needs_runsc`]. The record is updated before
    /// `TaskExit` is published.
    pub async fn status(&self, ctx: &Ctx) -> Result<String> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        if status_needs_runsc(
            self.fuse_abort,
            self.inner.borrow().pause_requested,
            self.st(),
        ) {
            return self.state_of(&ctx).await;
        }
        Ok(self.recorded_status().to_string())
    }

    /// The status of a started container from the shim's own record. A
    /// container that owns its sandbox is stopped once the pinned sandbox
    /// process has exited, as `runsc state` would say.
    fn recorded_status(&self) -> &'static str {
        match self.st() {
            State::Stopped | State::Deleted => STATUS_STOPPED,
            _ if self.own_sandbox_exited() => STATUS_STOPPED,
            State::Created => "created",
            State::Running => "running",
        }
    }

    /// `runsc pause`. Marks the pause under the runtime lock first, so that
    /// [`Init::status`] asks runsc until a [`Init::resume`] succeeds.
    pub async fn pause(&self, ctx: &Ctx) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        self.inner.borrow_mut().pause_requested = true;
        self.runtime.pause(&ctx, &self.id).await
    }

    /// `runsc resume`. Clears the pause mark, under the runtime lock, once
    /// runsc succeeded.
    pub async fn resume(&self, ctx: &Ctx) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        self.runtime.resume(&ctx, &self.id).await?;
        self.inner.borrow_mut().pause_requested = false;
        Ok(())
    }

    /// `initState.State`.
    async fn state_of(&self, ctx: &Ctx) -> Result<String> {
        match self.st() {
            State::Created | State::Running => self.state(ctx).await,
            State::Stopped | State::Deleted => Ok(STATUS_STOPPED.to_string()),
        }
    }

    /// `state`: `runsc state`, with "does not exist" read as stopped.
    async fn state(&self, ctx: &Ctx) -> Result<String> {
        if self.fuse_abort {
            if self.is_exited() {
                return Ok(STATUS_STOPPED.to_string());
            }
            let sctx = ctx.with_timeout(Duration::from_secs(1), Cause::Deadline);
            match self.runtime.state(&sctx, &self.id).await {
                Ok(c) => return Ok(self.convert_status(&c.status)),
                Err(e) => {
                    if sctx.expired() && !ctx.expired() {
                        warn!(
                            "State query for container {} wedged in Kernel.Pause, aborting FUSE",
                            go_quote(&self.id)
                        );
                        self.abort_fuse().await;
                        let rctx = ctx.with_timeout(Duration::from_secs(1), Cause::Deadline);
                        return match self.runtime.state(&rctx, &self.id).await {
                            Ok(c) => Ok(self.convert_status(&c.status)),
                            Err(e) if e.message().contains("does not exist") => {
                                Ok(STATUS_STOPPED.to_string())
                            }
                            Err(e) => Err(self.runtime_error(e, "OCI runtime state failed")),
                        };
                    }
                    if e.message().contains("does not exist") {
                        return Ok(STATUS_STOPPED.to_string());
                    }
                    return Err(self.runtime_error(e, "OCI runtime state failed"));
                }
            }
        }
        match self.runtime.state(ctx, &self.id).await {
            Ok(c) => Ok(self.convert_status(&c.status)),
            Err(e) if e.message().contains("does not exist") => Ok(STATUS_STOPPED.to_string()),
            Err(e) => Err(self.runtime_error(e, "OCI runtime state failed")),
        }
    }

    fn convert_status(&self, status: &str) -> String {
        if status == "created" && !self.sandbox && self.inner.borrow().status == INTERNAL_ERROR_CODE
        {
            return STATUS_STOPPED.to_string();
        }
        status.to_string()
    }

    /// `Start(ctx)`.
    pub async fn start(self: &Rc<Self>, ctx: &Ctx) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_LONG_TIMEOUT).await?;
        match self.st() {
            State::Created => match self.start_inner(&ctx).await {
                Ok(()) => {
                    self.transition(State::Running);
                    Ok(())
                }
                Err(e) => {
                    if !self.sandbox {
                        // io.Close(): drop the shim's ends of the pipes.
                        self.inner.borrow_mut().io = None;
                        self.set_exited_locked(INTERNAL_ERROR_CODE);
                        self.transition(State::Stopped);
                    }
                    Err(e)
                }
            },
            State::Running => Err(ShimError::msg("cannot start a running container")),
            State::Stopped => Err(ShimError::msg("cannot start a stopped container")),
            State::Deleted => Err(ShimError::msg("cannot start a deleted container/process")),
        }
    }

    async fn start_inner(self: &Rc<Self>, ctx: &Ctx) -> Result<()> {
        let cio = if self.sandbox {
            None
        } else {
            match self.inner.borrow_mut().io.as_mut() {
                Some(io) => io.take_child()?,
                None => None,
            }
        };
        if let Err(e) = self.runtime.start(ctx, &self.id, cio).await {
            return Err(self.runtime_error(e, "OCI runtime start failed"));
        }
        let p = self.clone();
        let direct = self.direct_wait();
        self.inner.borrow_mut().waits_directly = direct.is_some();
        tokio::task::spawn_local(async move {
            let status = match direct {
                Some(rx) => match rx.await {
                    Ok(exit) => exit.status,
                    Err(_) => {
                        warn!(
                            "Lost the wait on the sandbox of container {}; using runsc wait",
                            go_quote(&p.id)
                        );
                        p.inner.borrow_mut().waits_directly = false;
                        p.runsc_wait().await
                    }
                },
                None => p.runsc_wait().await,
            };
            let _ = p.exits.send(ProcExit {
                container_id: p.id.clone(),
                id: p.id.clone(),
                status,
            });
        });
        if self.fuse_abort {
            let p = self.clone();
            tokio::task::spawn_local(async move { p.monitor_gofer().await });
        }
        Ok(())
    }

    /// The exit status from `runsc wait`, for a container whose sandbox the
    /// shim cannot wait on itself (see [`Init::direct_wait`]).
    async fn runsc_wait(&self) -> i32 {
        match self.runtime.wait(&Ctx::background(), &self.id).await {
            Ok(s) => s,
            Err(e) => match self.reaped_sandbox_exit(&e).await {
                Some(s) => {
                    info!(
                        "runsc wait could not get the exit status of {}; using the sandbox's: {s}",
                        go_quote(&self.id)
                    );
                    s
                }
                None => {
                    log_err(
                        Level::Error,
                        &e,
                        format_args!("Failed to wait for container {}", go_quote(&self.id)),
                    );
                    self.kill_all(&Ctx::background()).await;
                    INTERNAL_ERROR_CODE
                }
            },
        }
    }

    /// Deviation from Go (DESIGN §10 item 18, which gives the reasons): for
    /// a pod's sandbox (pause) container, waits for the sandbox process
    /// itself instead of running `runsc wait`, when [`can_wait_directly`].
    /// [`Init::arm_teardown_bound`] then bounds a wedged teardown.
    fn direct_wait(&self) -> Option<tokio::sync::oneshot::Receiver<crate::reaper::Exit>> {
        if !self.pod_sandbox {
            return None;
        }
        let (pid, since, pinned) = {
            let i = self.inner.borrow();
            (i.pid, i.create_started, i.sandbox_pidfd.is_some())
        };
        let cpu_limit = self.lifecycle_cpu_limit_may_apply;
        let ppid = parent_pid(pid);
        let me = std::process::id() as i32;
        let needs_runsc = cpu_limit || self.fuse_abort;
        match since {
            Some(since) if can_wait_directly(pinned, pid, ppid, me, needs_runsc) => {
                Some(crate::reaper::watch_since(pid, since))
            }
            _ => {
                info!(
                    "Waiting for container {} with runsc wait: sandbox pid {pid}, pinned {pinned}, parent {ppid:?}, shim {me}, lifecycle CPU limit {cpu_limit}, FUSE abort {}",
                    go_quote(&self.id),
                    self.fuse_abort
                );
                None
            }
        }
    }

    /// Deviation from Go (DESIGN §10.1 item 4): the root container's exit status
    /// when `runsc wait` lost it. If the container exits before `runsc wait`
    /// reaches the sandbox, the sandbox is gone too, and runsc, not being its
    /// parent, reports [`SANDBOX_STATUS_LOST`]. The shim is the sandbox's
    /// subreaper, and the sandbox exits with the container's status
    /// (`runsc/cli/cli.go`: 128 + signal if killed), so the reaped exit of
    /// the container's pid (the sandbox's) is that status.
    async fn reaped_sandbox_exit(&self, e: &ShimError) -> Option<i32> {
        if !e.to_string().contains(SANDBOX_STATUS_LOST) {
            return None;
        }
        let (pid, since) = {
            let i = self.inner.borrow();
            (i.pid, i.create_started?)
        };
        if pid <= 0 {
            return None;
        }
        let rx = crate::reaper::watch_since(pid, since);
        match tokio::time::timeout(SANDBOX_EXIT_GRACE, rx).await {
            Ok(Ok(exit)) => Some(exit.status),
            _ => {
                crate::reaper::unwatch(pid);
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .unwrap_or_else(|e| e.to_string());
                warn!(
                    "No exit for sandbox pid {pid} within {:?} of runsc wait failing; /proc/{pid}/stat: {}",
                    SANDBOX_EXIT_GRACE,
                    stat.trim()
                );
                None
            }
        }
    }

    /// `SetExited`.
    pub async fn set_exited(&self, status: i32) {
        let _g = lock(&self.mu).await;
        match self.st() {
            State::Created | State::Running => {
                self.set_exited_locked(status);
                self.transition(State::Stopped);
            }
            State::Stopped => self.set_exited_locked(status),
            State::Deleted => {}
        }
    }

    /// `setExited`.
    fn set_exited_locked(&self, status: i32) {
        {
            let mut i = self.inner.borrow_mut();
            if i.exited.is_some() {
                debug!(
                    "Status already set to {}, ignoring status: {status}",
                    i.status
                );
                return;
            }
            debug!("Setting status: {status}");
            i.exited = Some(SystemTime::now());
            i.status = status;
        }
        self.close_exited_sandbox_pidfd();
        if let Some(c) = &self.inner.borrow().console {
            c.shutdown();
        }
        self.wait_block.send_replace(true);
    }

    /// `Delete(ctx)`.
    pub async fn delete(&self, ctx: &Ctx) -> Result<()> {
        let r = async {
            let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
            match self.st() {
                State::Created | State::Stopped => {
                    self.delete_inner(&ctx).await?;
                    self.transition(State::Deleted);
                    Ok(())
                }
                State::Running => Err(ShimError::msg("cannot delete a running container")),
                State::Deleted => Err(ShimError::new(
                    Kind::NotFound,
                    "cannot delete a deleted container/process",
                )),
            }
        }
        .await;
        self.close_exited_sandbox_pidfd();
        r
    }

    async fn delete_inner(&self, ctx: &Ctx) -> Result<()> {
        let kill_err = self.kill_all_locked(ctx).await;
        if let Some(c) = ctx.cause() {
            self.close_io();
            if kill_err.is_err() {
                self.kill_sandbox_after_timeout(ctx.is_runsc_timeout(), "Delete");
            }
            return Err(c);
        }
        if let Err(e) = self.wait_for_io(ctx).await {
            self.close_io();
            return Err(e);
        }
        if let Some(c) = ctx.cause() {
            self.close_io();
            return Err(c);
        }
        let mut err = if self.fuse_abort {
            let wctx = ctx.with_timeout(Duration::from_secs(1), Cause::Deadline);
            let r = self.runtime.delete(&wctx, &self.id, false).await;
            match r {
                Err(_) if wctx.expired() && !ctx.expired() => {
                    warn!(
                        "Container {} delete wedged in Kernel.Pause, aborting FUSE connections",
                        go_quote(&self.id)
                    );
                    self.abort_fuse().await;
                    self.runtime.delete(ctx, &self.id, false).await
                }
                r => r,
            }
        } else {
            self.runtime.delete(ctx, &self.id, false).await
        };
        if err.is_err() && ctx.is_runsc_timeout() {
            self.close_io();
            self.kill_sandbox_after_timeout(true, "Delete");
        }
        if let Err(e) = err {
            err = if e.message().contains("does not exist") {
                Ok(())
            } else {
                Err(self.runtime_error(e, "failed to delete task"))
            };
        }
        self.close_io();
        if err.is_ok() {
            self.close_sandbox_pidfd();
        }
        if let Err(e2) = self.cleanup_rootfs(ctx).await {
            log_err(
                Level::Warn,
                &e2,
                format_args!("failed to cleanup rootfs mount"),
            );
            if err.is_ok() {
                err = Err(e2.wrap("failed rootfs umount"));
            }
        }
        err
    }

    /// `rootfsCleanup.Run(ctx, CleanupLockPath(root, id), unmount(rootfs))`
    /// on the blocking pool, as `umount2` can wedge.
    async fn cleanup_rootfs(&self, ctx: &Ctx) -> Result<()> {
        let cleanup = self.rootfs_cleanup.clone();
        let key = teardown::cleanup_lock_path(std::path::Path::new(&self.runtime.root), &self.id);
        let rootfs = self.rootfs.clone();
        let deadline = ctx.deadline();
        let r = tokio::task::spawn_blocking(move || {
            let f = move || {
                rootfs_mount::unmount_all(std::path::Path::new(&rootfs), 0)
                    .map_err(|e| teardown::Error::new(e.to_string()))
            };
            match deadline {
                Some(d) => cleanup.run(d, &key, f),
                None => cleanup.run_ctx(&teardown::Ctx::background(), &key, f),
            }
        })
        .await;
        match r {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(teardown_err(e)),
            Err(e) => Err(ShimError::msg(e.to_string())),
        }
    }

    /// `waitForIO`.
    async fn wait_for_io(&self, ctx: &Ctx) -> Result<()> {
        tokio::select! {
            _ = self.wg.wait() => Ok(()),
            _ = ctx.done() => Err(cause(ctx)),
        }
    }

    /// `closeIO`.
    fn close_io(&self) {
        let mut i = self.inner.borrow_mut();
        if i.io_closed {
            return;
        }
        i.io_closed = true;
        self.closer.send_replace(true);
        i.stdin = None;
        i.io = None;
    }

    /// `killSandboxAfterTimeout`.
    fn kill_sandbox_after_timeout(&self, runsc_timeout: bool, operation: &str) {
        if !self.sandbox || !runsc_timeout {
            return;
        }
        let mut i = self.inner.borrow_mut();
        let Some(fd) = i.sandbox_pidfd.as_ref() else {
            return;
        };
        if let Err(e) = rustix::process::pidfd_send_signal(fd, rustix::process::Signal::KILL) {
            log_err(
                Level::Error,
                &crate::errdefs::errno_text(e.raw_os_error()),
                format_args!(
                    "Failed to terminate unresponsive sandbox {} after {operation} timed out",
                    go_quote(&self.id)
                ),
            );
            return;
        }
        error!(
            "Terminated unresponsive sandbox {} after its {operation} exceeded {}",
            go_quote(&self.id),
            "30s"
        );
        i.sandbox_pidfd = None;
    }

    /// Deviation from Go (DESIGN §10 item 18): the bound on a sandbox
    /// teardown when the shim waits for the sandbox itself. `runsc wait`
    /// gives up [`TEARDOWN_BOUND`] after the container exits and the shim
    /// then kills the sandbox. A pod's sandbox container exits only when
    /// killed, so from the first `SIGKILL` the shim gives the sandbox that
    /// long to exit, then kills it. Runs once, whatever the kill's result.
    fn arm_teardown_bound(&self, sig: u32) {
        let fd = {
            let mut i = self.inner.borrow_mut();
            if !arms_teardown_bound(sig, i.waits_directly, i.teardown_bound_armed) {
                return;
            }
            i.teardown_bound_armed = true;
            match i.sandbox_pidfd.as_ref().map(|fd| fd.try_clone()) {
                Some(Ok(fd)) => fd,
                _ => return,
            }
        };
        let id = self.id.clone();
        tokio::task::spawn_local(async move {
            match kill_if_alive_after(fd, TEARDOWN_BOUND).await {
                Ok(true) => error!(
                    "Killed the sandbox of container {}: it had not exited {TEARDOWN_BOUND:?} after SIGKILL",
                    go_quote(&id)
                ),
                Ok(false) => {}
                Err(e) => log_err(
                    Level::Error,
                    &crate::errdefs::errno_text(e.raw_os_error()),
                    format_args!(
                        "Failed to kill the wedged sandbox of container {}",
                        go_quote(&id)
                    ),
                ),
            }
        });
    }

    /// `closeExitedSandboxPidfd`.
    fn close_exited_sandbox_pidfd(&self) {
        let mut i = self.inner.borrow_mut();
        if i.sandbox_pidfd
            .as_ref()
            .is_some_and(|fd| poll_now(fd) == Some(true))
        {
            i.sandbox_pidfd = None;
            i.sandbox_exited = true;
        }
    }

    /// Whether this container owns its sandbox and the pinned sandbox
    /// process has exited, so nothing of the container can be left.
    fn own_sandbox_exited(&self) -> bool {
        if !self.sandbox {
            return false;
        }
        let i = self.inner.borrow();
        i.sandbox_exited
            || i.sandbox_pidfd
                .as_ref()
                .is_some_and(|fd| poll_now(fd) == Some(true))
    }

    fn close_sandbox_pidfd(&self) {
        self.inner.borrow_mut().sandbox_pidfd = None;
    }

    /// `Resize`.
    pub async fn resize(&self, width: u16, height: u16) -> Result<()> {
        let _g = lock(&self.mu).await;
        match &self.inner.borrow().console {
            None => Ok(()),
            Some(c) => c.resize(width, height),
        }
    }

    /// `Kill(ctx, sig, all)`.
    pub async fn kill(&self, ctx: &Ctx, sig: u32, all: bool) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        let r = match self.st() {
            State::Created | State::Running => self.kill_inner(&ctx, sig, all).await,
            State::Stopped | State::Deleted => handle_stopped_kill(sig),
        };
        if r.is_err() && sig == libc::SIGKILL as u32 && all {
            self.kill_sandbox_after_timeout(ctx.is_runsc_timeout(), "explicit SIGKILL --all");
        }
        r
    }

    /// `kill`: retries for a second while the container is not stopped.
    async fn kill_inner(&self, ctx: &Ctx, sig: u32, all: bool) -> Result<()> {
        self.arm_teardown_bound(sig);
        let ctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::Deadline);
        let mut backoff = Duration::from_millis(100);
        let timeout = if self.fuse_abort {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(1)
        };
        let start = Instant::now();
        let mut kill_err = None;
        while start.elapsed() < timeout {
            let (state, err) = if self.fuse_abort {
                let sctx = ctx.with_timeout(Duration::from_secs(1), Cause::Deadline);
                match self.state_of(&sctx).await {
                    Ok(s) => (s, None),
                    Err(e) => {
                        if sctx.expired() && !ctx.expired() {
                            warn!(
                                "State query for container {} wedged in Kernel.Pause; aborting FUSE connections",
                                go_quote(&self.id)
                            );
                            self.abort_fuse().await;
                            if self.sandbox && sig == libc::SIGKILL as u32 && all {
                                let r = self.kill_runtime(&ctx, sig as i32, true).await;
                                if r.is_err() && ctx.expired() {
                                    return Err(cause(&ctx));
                                }
                                return r;
                            }
                            (STATUS_STOPPED.to_string(), Some(e))
                        } else {
                            (String::new(), Some(e))
                        }
                    }
                }
            } else {
                match self.state_of(&ctx).await {
                    Ok(s) => (s, None),
                    Err(e) => (String::new(), Some(e)),
                }
            };
            if let Some(e) = err
                && state != STATUS_STOPPED
            {
                return Err(self.runtime_error(e, "OCI runtime state failed"));
            }
            if state == STATUS_STOPPED {
                return Err(ShimError::new(Kind::NotFound, "no such process"));
            }
            match self.kill_runtime(&ctx, sig as i32, all).await {
                Ok(()) => return Ok(()),
                Err(e) => kill_err = Some(e),
            }
            tokio::select! {
                _ = ctx.done() => return Err(cause(&ctx)),
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff *= 2;
        }
        match kill_err {
            Some(e) => Err(self.runtime_error(e, "kill timeout")),
            // Go's runtimeError(nil) is nil.
            None => Ok(()),
        }
    }

    /// `KillAll`.
    pub async fn kill_all(&self, ctx: &Ctx) {
        let (ctx, _g) = match lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "Cannot lock container {} for KillAll: {}",
                    go_quote(&self.id),
                    e.message()
                );
                return;
            }
        };
        let _ = self.kill_all_locked(&ctx).await;
    }

    /// `killAllLocked`.
    async fn kill_all_locked(&self, ctx: &Ctx) -> Result<()> {
        // Go runs `runsc kill --all` anyway, which fails with "sandbox is
        // not running": twice per root container exit, at the exit and at
        // Delete.
        if self.own_sandbox_exited() {
            debug!(
                "Sandbox of container {} has exited; nothing to kill",
                go_quote(&self.id)
            );
            return Ok(());
        }
        let ctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::Deadline);
        if let Err(e) = self.kill_runtime(&ctx, libc::SIGKILL, true).await {
            warn!(
                "Ignoring error killing container {}: {}",
                go_quote(&self.id),
                e.message()
            );
            return Err(e);
        }
        Ok(())
    }

    /// `killRuntime`.
    async fn kill_runtime(&self, ctx: &Ctx, sig: i32, all: bool) -> Result<()> {
        if self.fuse_abort {
            let mut t = if sig == libc::SIGKILL {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(2)
            };
            if all {
                t = Duration::from_millis(500);
            }
            let wctx = ctx.with_timeout(t, Cause::Deadline);
            let r = self.runtime.kill(&wctx, &self.id, sig, all, 0).await;
            if r.is_err() && wctx.expired() && !ctx.expired() {
                warn!(
                    "Container {} kill (signal {sig}) wedged in Kernel.Pause, aborting FUSE connections",
                    go_quote(&self.id)
                );
                self.abort_fuse().await;
                return self.runtime.kill(ctx, &self.id, sig, all, 0).await;
            }
            return r;
        }
        self.runtime.kill(ctx, &self.id, sig, all, 0).await
    }

    /// Takes the shim's write end of the stdin FIFO (`Stdin().Close()`).
    pub fn close_stdin(&self) {
        self.inner.borrow_mut().stdin = None;
    }

    /// `Exec(ctx, path, r)`: checks the state under the runtime lock.
    pub async fn check_exec(&self, ctx: &Ctx) -> Result<()> {
        let (_ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        match self.st() {
            State::Created | State::Running => Ok(()),
            State::Stopped => Err(ShimError::msg("cannot exec in a stopped state")),
            State::Deleted => Err(ShimError::msg("cannot exec in a deleted state")),
        }
    }

    /// `Stats(ctx, id)`.
    pub async fn stats(&self, ctx: &Ctx, id: &str) -> Result<crate::runsc::Stats> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        match self.st() {
            State::Created | State::Running => self.runtime.stats(&ctx, id).await,
            State::Stopped => Err(ShimError::msg("cannot stat a stopped container")),
            State::Deleted => Err(ShimError::msg("cannot stat a stopped container/process")),
        }
    }

    /// `Update(ctx, resources)`.
    pub async fn update(&self, ctx: &Ctx, resources: Option<&prost_types::Any>) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        let Some(r) = resources else {
            return Err(ShimError::new(
                Kind::InvalidArgument,
                "resources are required",
            ));
        };
        let v: serde_json::Value = serde_json::from_slice(&r.value)
            .map_err(|e| ShimError::msg(e.to_string()).wrap("decoding resources"))?;
        let v = match v {
            serde_json::Value::Null => serde_json::Value::Object(Default::default()),
            serde_json::Value::Object(_) => v,
            _ => {
                return Err(ShimError::msg(
                    "json: cannot unmarshal non-object into Go value of type specs.LinuxResources",
                )
                .wrap("decoding resources"));
            }
        };
        let data = serde_json::to_vec(&v).map_err(|e| ShimError::msg(e.to_string()))?;
        self.runtime.update(&ctx, &self.id, data).await
    }

    /// `RuntimeCall`: runs `f` with the runtime under the runtime lock.
    pub async fn runtime_call<T, F, Fut>(&self, ctx: &Ctx, f: F) -> Result<T>
    where
        F: FnOnce(Ctx, Runsc) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        f(ctx, self.runtime.clone()).await
    }

    /// The exit channel, for exec processes.
    pub fn exits(&self) -> &ExitTx {
        &self.exits
    }

    /// `abortFuse`.
    async fn abort_fuse(&self) {
        if !self.fuse_abort {
            return;
        }
        let (uid, bundle, id) = (
            self.k8s_pod_uid.clone(),
            self.bundle.clone(),
            self.id.clone(),
        );
        let r = tokio::task::spawn_blocking(move || {
            teardown::abort_container_fuse(&uid, &bundle, &id, spec_mounts)
        })
        .await;
        let r = match r {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = r {
            warn!(
                "Failed to abort FUSE connections for container {}: {e}",
                go_quote(&self.id)
            );
        }
    }

    /// `monitorGofer`, on the event loop: find the gofer, wait on its pidfd,
    /// then escalate if the container does not exit.
    async fn monitor_gofer(self: Rc<Self>) {
        let mut gofer = 0i64;
        for attempt in 1..=teardown::GOFER_PID_LOOKUP_ATTEMPTS {
            let (root, bundle, id) = (
                self.runtime.root.clone(),
                self.bundle.clone(),
                self.id.clone(),
            );
            gofer = tokio::task::spawn_blocking(move || {
                teardown::find_gofer_pid(&root, &bundle, &id, sandbox_id_of)
            })
            .await
            .unwrap_or(0);
            // No sleep after the last attempt (Go sleeps once more).
            if gofer > 0 || attempt == teardown::GOFER_PID_LOOKUP_ATTEMPTS {
                break;
            }
            tokio::select! {
                _ = self.wait() => return,
                _ = tokio::time::sleep(teardown::GOFER_PID_LOOKUP_INTERVAL) => {}
            }
        }
        if gofer <= 0 {
            debug!(
                "monitorGofer: gofer PID not found for container {}, giving up",
                go_quote(&self.id)
            );
            return;
        }
        debug!(
            "Monitoring gofer (PID={gofer}) for container {} (pod {})",
            go_quote(&self.id),
            go_quote(&self.k8s_pod_uid)
        );
        let gone = async {
            let pidfd = i32::try_from(gofer)
                .ok()
                .and_then(|p| teardown::open_pidfd(p).ok());
            let afd = pidfd.and_then(|fd| {
                // SAFETY: an OwnedFd is a valid open fd that stays open, with
                // the same number, for as long as the AsyncFd owns it.
                unsafe {
                    tokio::io::unix::AsyncFd::register_with_interest(
                        fd,
                        tokio::io::Interest::READABLE,
                    )
                }
                .ok()
            });
            loop {
                if teardown::process_gone(gofer) {
                    return;
                }
                match &afd {
                    Some(a) => {
                        tokio::select! {
                            r = a.readable() => { if r.is_ok() { return; } }
                            _ = tokio::time::sleep(teardown::PROCESS_EXIT_POLL_INTERVAL) => {}
                        }
                    }
                    None => tokio::time::sleep(teardown::PROCESS_EXIT_POLL_INTERVAL).await,
                }
            }
        };
        tokio::select! {
            _ = self.wait() => {
                debug!("monitorGofer: WaitForProcessExit returned err=container exited");
                return;
            }
            _ = gone => {}
        }
        debug!(
            "monitorGofer: gofer PID {gofer} exited for container {}",
            go_quote(&self.id)
        );
        if self.is_exited() {
            return;
        }
        warn!(
            "Gofer (PID={gofer}) for container {} died; starting H4 wedge escalation",
            go_quote(&self.id)
        );
        tokio::select! {
            _ = self.wait() => {
                debug!("monitorGofer: Container {} exited naturally within 2s grace window", go_quote(&self.id));
                return;
            }
            _ = tokio::time::sleep(teardown::GOFER_DEATH_GRACE) => {}
        }
        if self.is_exited() {
            return;
        }
        warn!(
            "Container {} wedged in Kernel.Pause following gofer death (PID={gofer}); aborting FUSE connections",
            go_quote(&self.id)
        );
        self.abort_fuse().await;
        tokio::select! {
            _ = self.wait() => {
                info!("Container {} exited after FUSE abort following gofer death", go_quote(&self.id));
                return;
            }
            _ = tokio::time::sleep(teardown::FUSE_ABORT_GRACE) => {}
        }
        if self.is_exited() {
            return;
        }
        warn!(
            "Container {} did not exit after FUSE abort; escalating to SIGKILL",
            go_quote(&self.id)
        );
        self.kill_all(&Ctx::background()).await;
    }
}

fn teardown_err(e: teardown::Error) -> ShimError {
    match e.kind() {
        teardown::ErrorKind::DeadlineExceeded => ShimError::new(
            Kind::DeadlineExceeded,
            e.to_string()
                .trim_end_matches(": context deadline exceeded"),
        ),
        _ => ShimError::msg(e.to_string()),
    }
}

/// `ReadSpec(bundle)` + `specutils.SandboxID`.
fn sandbox_id_of(bundle: &str) -> Option<String> {
    let spec = oci_rewrite::read_spec(std::path::Path::new(bundle)).ok()?;
    let a = spec.get("annotations")?;
    for k in [
        oci_rewrite::CONTAINERD_SANDBOX_ID_ANNOTATION,
        oci_rewrite::CRIO_SANDBOX_ID_ANNOTATION,
    ] {
        if let Some(v) = a.get(k).and_then(|v| v.as_str()) {
            return Some(v.to_string());
        }
    }
    None
}

/// The spec's mounts, for FUSE abort.
fn spec_mounts(bundle: &str) -> std::result::Result<Vec<teardown::SpecMount>, teardown::Error> {
    let spec = oci_rewrite::read_spec(std::path::Path::new(bundle))
        .map_err(|e| teardown::Error::new(e.message()))?;
    let mut out = Vec::new();
    if let Some(ms) = spec.get("mounts").and_then(|m| m.as_array()) {
        for m in ms {
            let s = |k: &str| {
                m.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            out.push(teardown::SpecMount {
                destination: s("destination"),
                mount_type: s("type"),
                source: s("source"),
                options: m
                    .get("options")
                    .and_then(|o| o.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            });
        }
    }
    Ok(out)
}

/// Whether the executable of `pid` is runsc (`runsc` is its path on `PATH`)
/// or one of the gVisor binaries it starts a sandbox with, in its
/// `gvisor-bin` directory.
fn executable_is_gvisor(pid: i32, runsc: &std::path::Path) -> bool {
    let exe = format!("/proc/{pid}/exe");
    let Ok(actual) = std::fs::metadata(&exe) else {
        return false;
    };
    let matches = |p: &std::path::Path| {
        std::fs::metadata(p).is_ok_and(|m| {
            use std::os::unix::fs::MetadataExt;
            m.dev() == actual.dev() && m.ino() == actual.ino()
        })
    };
    if matches(runsc) {
        return true;
    }
    let Ok(path) = std::fs::canonicalize(runsc) else {
        return false;
    };
    let Some(dir) = dir_for_executable(&path) else {
        return false;
    };
    // Deviation from Go (GO-BUGS 23): runsc may start the sandbox through
    // `gvisor-sentry-prewarmer`, which execs the Sentry under the same pid;
    // until it does, that is the sandbox's executable.
    matches(&dir.join("gvisor_sentry"))
        || matches(&dir.join("gvisor_sentry_plugin_stack"))
        || matches(&dir.join("gvisor-sentry-prewarmer"))
}

/// The parent of `pid`, from `/proc/<pid>/stat`.
fn parent_pid(pid: i32) -> Option<i32> {
    parse_stat_ppid(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The ppid field of a `/proc/<pid>/stat` line. The command name is in
/// parentheses and may hold spaces or parentheses, so fields are counted
/// after the last `)`.
fn parse_stat_ppid(stat: &str) -> Option<i32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `Status` must ask runsc instead of the shim's record
/// (DESIGN §10 item 17): with FUSE abort on, after a `Pause` until a
/// `Resume` succeeds, and for a created container.
fn status_needs_runsc(fuse_abort: bool, pause_requested: bool, st: State) -> bool {
    fuse_abort || pause_requested || st == State::Created
}

/// Whether the shim can wait for a pod sandbox's process itself instead of
/// running `runsc wait` (DESIGN §10 item 18): the sandbox was pinned at
/// create, is the shim's child (`ppid == me`; the reaper sees only
/// children's exits), and nothing needs `runsc wait` (`needs_runsc`: a
/// lifecycle CPU limit may apply, or FUSE abort is on).
fn can_wait_directly(
    pinned: bool,
    pid: i32,
    ppid: Option<i32>,
    me: i32,
    needs_runsc: bool,
) -> bool {
    pinned && pid > 0 && ppid == Some(me) && !needs_runsc
}

/// Whether a `Kill` starts [`Init::arm_teardown_bound`]: the first
/// `SIGKILL` of a container whose sandbox the shim waits for itself. With
/// `runsc wait`, runsc bounds the teardown.
fn arms_teardown_bound(sig: u32, waits_directly: bool, armed: bool) -> bool {
    sig == libc::SIGKILL as u32 && waits_directly && !armed
}

/// Sends `SIGKILL` to the process of `fd` if it has not exited after
/// `delay`. Returns whether it did.
async fn kill_if_alive_after(fd: OwnedFd, delay: Duration) -> rustix::io::Result<bool> {
    // A pidfd turns readable when its process exits: stop waiting then.
    let afd = fd.try_clone().ok().and_then(|fd| {
        // SAFETY: an OwnedFd is a valid open fd that stays open, with the
        // same number, for as long as the AsyncFd owns it.
        unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
        }
        .ok()
    });
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    if let Some(a) = &afd {
        tokio::select! {
            r = a.readable() => {
                if r.is_ok() && poll_now(&fd) == Some(true) {
                    return Ok(false);
                }
            }
            _ = &mut sleep => {}
        }
    }
    (&mut sleep).await;
    if poll_now(&fd) != Some(false) {
        return Ok(false);
    }
    rustix::process::pidfd_send_signal(&fd, rustix::process::Signal::KILL)?;
    Ok(true)
}

/// Polls a pidfd without waiting: `Some(true)` if the process exited,
/// `None` on error.
fn poll_now(fd: &OwnedFd) -> Option<bool> {
    let mut fds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
    match rustix::event::poll(
        &mut fds,
        Some(&rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    ) {
        Ok(n) => Some(n != 0),
        Err(_) => None,
    }
}

/// `os.SameFile(os.Stat(a), os.Stat(b))`.
fn same_file(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// `exec.LookPath`.
pub fn look_path(cmd: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &std::path::Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if cmd.contains('/') {
        let p = std::path::PathBuf::from(cmd);
        return is_exec(&p).then_some(p);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let p = std::path::Path::new(dir).join(cmd);
        if is_exec(&p) {
            return Some(p);
        }
    }
    None
}

/// `gvisorbinaries.DirForExecutable`.
fn dir_for_executable(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(d) = std::env::var("GVISOR_SIDECAR_BINARIES_DIR")
        && !d.is_empty()
    {
        return Some(d.into());
    }
    let parent = exe.parent()?;
    let dir = parent.join("gvisor-bin");
    if std::fs::metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Some(dir);
    }
    let real = std::fs::canonicalize(exe).ok()?;
    Some(real.parent()?.join("gvisor-bin"))
}

#[cfg(test)]
mod tests {
    use super::{
        arms_teardown_bound, can_wait_directly, executable_is_gvisor, kill_if_alive_after,
        parse_stat_ppid, status_needs_runsc,
    };

    #[test]
    fn status_asks_runsc_only_when_needed() {
        use super::State::*;
        // (fuse abort, pause requested, state) -> asks runsc
        let table = [
            (false, false, Running, false),
            (false, false, Stopped, false),
            (false, false, Deleted, false),
            (false, false, Created, true),
            (false, true, Running, true),
            (false, true, Stopped, true),
            (true, false, Running, true),
            (true, false, Stopped, true),
        ];
        for (fuse, paused, st, want) in table {
            assert_eq!(
                status_needs_runsc(fuse, paused, st),
                want,
                "{fuse} {paused} {st:?}"
            );
        }
    }

    #[test]
    fn only_the_first_sigkill_on_the_direct_path_arms_the_bound() {
        let (kill, term) = (libc::SIGKILL as u32, libc::SIGTERM as u32);
        assert!(arms_teardown_bound(kill, true, false));
        assert!(!arms_teardown_bound(kill, true, true), "already armed");
        assert!(
            !arms_teardown_bound(kill, false, false),
            "runsc wait bounds it"
        );
        assert!(!arms_teardown_bound(term, true, false), "not SIGKILL");
    }

    #[test]
    fn direct_wait_needs_every_condition() {
        // The shim's pid is 7; the sandbox's is 42.
        assert!(can_wait_directly(true, 42, Some(7), 7, false));
        assert!(
            !can_wait_directly(false, 42, Some(7), 7, false),
            "not pinned"
        );
        assert!(!can_wait_directly(true, 0, Some(7), 7, false), "no pid");
        assert!(
            !can_wait_directly(true, 42, Some(1), 7, false),
            "not the shim's child"
        );
        assert!(
            !can_wait_directly(true, 42, None, 7, false),
            "parent unknown"
        );
        assert!(
            !can_wait_directly(true, 42, Some(7), 7, true),
            "needs runsc wait"
        );
    }

    /// GO-BUGS 23: a sandbox still running `gvisor-sentry-prewarmer` from
    /// runsc's `gvisor-bin` directory is runsc's.
    #[test]
    fn prewarmer_is_a_gvisor_executable() {
        // The reaper tests reap any child of the process.
        let _reap = crate::reaper::TEST_REAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("shim-exe-test-{}", std::process::id()));
        let bin = dir.join("gvisor-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let runsc = dir.join("runsc");
        std::fs::write(&runsc, b"not runsc").unwrap();
        let prewarmer = bin.join("gvisor-sentry-prewarmer");
        std::fs::copy("/bin/sleep", &prewarmer).unwrap();
        // A fork in a parallel test can briefly hold the copy's write fd.
        let spawn = |p: &std::path::Path| loop {
            // argv[0] "sleep", for a multicall coreutils that dispatches on it.
            match std::os::unix::process::CommandExt::arg0(
                &mut std::process::Command::new(p),
                "sleep",
            )
            .arg("5")
            .spawn()
            {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                r => break r.unwrap(),
            }
        };
        let mut warm = spawn(&prewarmer);
        let mut other = spawn(std::path::Path::new("/bin/sleep"));
        let warm_pid = warm.id() as i32;
        let other_pid = other.id() as i32;
        let got = (
            executable_is_gvisor(warm_pid, &runsc),
            executable_is_gvisor(other_pid, &runsc),
        );
        for c in [&mut warm, &mut other] {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, (true, false));
    }

    /// DESIGN §10 item 18: a sandbox still alive after the bound is killed;
    /// one that exits before is left alone, without waiting out the bound.
    #[test]
    fn kill_if_alive_after_the_bound() {
        use std::os::unix::process::ExitStatusExt;
        use std::time::{Duration, Instant};
        let _reap = crate::reaper::TEST_REAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let run = |secs: &str, delay_ms: u64| {
            let mut c = std::process::Command::new("/bin/sleep")
                .arg(secs)
                .spawn()
                .unwrap();
            let fd = teardown::open_pidfd(c.id() as i32).unwrap();
            let t = Instant::now();
            let got = rt.block_on(kill_if_alive_after(fd, Duration::from_millis(delay_ms)));
            let took = t.elapsed();
            // Its own exit status, before the test's cleanup kill.
            let mut own = None;
            for _ in 0..50 {
                if let Some(st) = c.try_wait().unwrap() {
                    own = Some(st);
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
            (got.unwrap(), own.and_then(|st| st.signal()), took)
        };
        let (killed, sig, took) = run("0.1", 5000);
        assert_eq!((killed, sig), (false, None), "exited in time");
        assert!(
            took < Duration::from_secs(3),
            "waited out the bound: {took:?}"
        );
        let (killed, sig, _) = run("30", 200);
        assert_eq!((killed, sig), (true, Some(libc::SIGKILL)));
    }

    #[test]
    fn stat_ppid_survives_odd_command_names() {
        assert_eq!(parse_stat_ppid("42 (runsc-sandbox) S 7 42 42 0"), Some(7));
        assert_eq!(parse_stat_ppid("42 (a) b (c)) S 9 1"), Some(9));
        assert_eq!(parse_stat_ppid("42 (x y) Z 1 0"), Some(1));
        assert_eq!(parse_stat_ppid("42 (trunc"), None);
        assert_eq!(parse_stat_ppid(""), None);
    }
}
