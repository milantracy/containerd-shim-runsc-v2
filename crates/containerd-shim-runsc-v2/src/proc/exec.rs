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

//! An exec'd process (`proc/exec.go`, `exec_state.go`).

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::time::{Instant, SystemTime};

use tokio::sync::{Semaphore, watch};

use super::console::{CONSOLE_TIMEOUT, Console, ConsoleSocket, copy_console};
use super::io::{ProcIo, Stdio, WaitGroup, copy_pipes, open_stdin};
use super::{
    Init, ProcExit, RUNSC_LONG_TIMEOUT, RUNSC_TIMEOUT, cause, handle_stopped_kill, lock,
    lock_runtime_for, read_pid_file,
};
use crate::ctx::{Cause, Ctx};
use crate::debug;
use crate::errdefs::{Kind, Result, ShimError};
use crate::runsc::ExecOpts;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Created,
    Running,
    Stopped,
    Deleted,
}

#[derive(Default)]
struct Inner {
    status: i32,
    exited: Option<SystemTime>,
    pid: i32,
    internal_pid: i32,
    io: Option<ProcIo>,
    stdin: Option<OwnedFd>,
    console: Option<Console>,
    io_closed: bool,
}

/// `execProcess`.
pub struct ExecProcess {
    /// The exec id.
    pub id: String,
    /// Where the pid files go (the bundle).
    pub path: String,
    /// The process spec, with `terminal` set from the request.
    pub spec: serde_json::Value,
    /// The stdio paths.
    pub stdio: Stdio,
    parent: Rc<Init>,
    mu: Semaphore,
    state: RefCell<State>,
    inner: RefCell<Inner>,
    wg: Rc<WaitGroup>,
    closer: watch::Sender<bool>,
    wait_block: watch::Sender<bool>,
}

/// `proc.ExecConfig`.
pub struct ExecConfig {
    /// The exec id.
    pub id: String,
    /// The stdio.
    pub stdio: Stdio,
    /// The `specs.Process` JSON.
    pub spec: Vec<u8>,
}

impl ExecProcess {
    /// `(*Init).exec`: decodes the process spec. Go unmarshals it into
    /// `specs.Process`; we keep the JSON as is, so fields Go would drop are
    /// passed to runsc, which ignores what it does not know.
    pub fn new(parent: Rc<Init>, path: &str, r: ExecConfig) -> Result<Rc<ExecProcess>> {
        let mut spec: serde_json::Value =
            serde_json::from_slice(&r.spec).map_err(|e| ShimError::msg(e.to_string()))?;
        match &mut spec {
            serde_json::Value::Object(m) => {
                m.insert("terminal".into(), serde_json::Value::Bool(r.stdio.terminal));
            }
            serde_json::Value::Null => {
                let mut m = serde_json::Map::new();
                m.insert("terminal".into(), serde_json::Value::Bool(r.stdio.terminal));
                spec = serde_json::Value::Object(m);
            }
            _ => {
                return Err(ShimError::msg(
                    "json: cannot unmarshal non-object into Go value of type specs.Process",
                ));
            }
        }
        Ok(Rc::new(ExecProcess {
            id: r.id,
            path: path.to_string(),
            spec,
            stdio: r.stdio,
            parent,
            mu: Semaphore::new(1),
            state: RefCell::new(State::Created),
            inner: RefCell::new(Inner::default()),
            wg: Rc::new(WaitGroup::default()),
            closer: watch::channel(false).0,
            wait_block: watch::channel(false).0,
        }))
    }

    fn st(&self) -> State {
        *self.state.borrow()
    }

    fn transition(&self, s: State) {
        *self.state.borrow_mut() = s;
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

    /// `Pid()`.
    pub async fn pid(&self) -> i32 {
        let _g = lock(&self.mu).await;
        self.inner.borrow().pid
    }

    /// `ExitStatus()`.
    pub async fn exit_status(&self) -> i32 {
        let _g = lock(&self.mu).await;
        self.inner.borrow().status
    }

    /// `ExitedAt()`.
    pub async fn exited_at(&self) -> Option<SystemTime> {
        let _g = lock(&self.mu).await;
        self.inner.borrow().exited
    }

    /// `SetExited`.
    pub async fn set_exited(&self, status: i32) {
        let _g = lock(&self.mu).await;
        match self.st() {
            State::Created | State::Running => {
                self.set_exited_locked(status);
                self.transition(State::Stopped);
            }
            State::Stopped | State::Deleted => {}
        }
    }

    fn set_exited_locked(&self, status: i32) {
        {
            let mut i = self.inner.borrow_mut();
            if i.exited.is_some() {
                debug!(
                    "Exec: status already set to {}, ignoring status: {status}",
                    i.status
                );
                return;
            }
            debug!("Exec: setting status: {status}");
            i.status = status;
            i.exited = Some(SystemTime::now());
            if let Some(c) = &i.console {
                c.shutdown();
            }
        }
        self.wait_block.send_replace(true);
    }

    /// `Delete(ctx)`.
    pub async fn delete(&self, ctx: &Ctx) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        match self.st() {
            State::Created | State::Stopped => {
                self.delete_inner(&ctx).await?;
                self.transition(State::Deleted);
                Ok(())
            }
            State::Running => Err(ShimError::msg("cannot delete a running process")),
            State::Deleted => Err(ShimError::new(
                Kind::NotFound,
                "cannot delete a deleted container/process",
            )),
        }
    }

    async fn delete_inner(&self, ctx: &Ctx) -> Result<()> {
        let r = tokio::select! {
            _ = self.wg.wait() => Ok(()),
            _ = ctx.done() => Err(cause(ctx)),
        };
        self.close_io();
        r
    }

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

    /// `Resize`.
    pub async fn resize(&self, width: u16, height: u16) -> Result<()> {
        let _g = lock(&self.mu).await;
        match self.st() {
            State::Created | State::Running => match &self.inner.borrow().console {
                None => Ok(()),
                Some(c) => c.resize(width, height),
            },
            State::Stopped => Err(ShimError::msg("cannot resize a stopped container")),
            State::Deleted => Err(ShimError::msg("cannot resize a deleted container/process")),
        }
    }

    /// `Kill(ctx, sig, all)`; `all` is ignored for execs.
    pub async fn kill(&self, ctx: &Ctx, sig: u32) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_TIMEOUT).await?;
        match self.st() {
            State::Created | State::Running => {
                let internal = self.inner.borrow().internal_pid;
                if internal == 0 {
                    return Ok(());
                }
                self.parent
                    .runtime
                    .kill(&ctx, &self.parent.id, sig as i32, false, internal)
                    .await
                    .map_err(|e| ShimError::new(Kind::NotFound, e.message()))
            }
            State::Stopped | State::Deleted => handle_stopped_kill(sig),
        }
    }

    /// Closes the shim's write end of the stdin FIFO.
    pub fn close_stdin(&self) {
        self.inner.borrow_mut().stdin = None;
    }

    /// `Start(ctx)`.
    pub async fn start(&self, ctx: &Ctx) -> Result<()> {
        let (ctx, _g) = lock_runtime_for(&self.mu, ctx, RUNSC_LONG_TIMEOUT).await?;
        match self.st() {
            State::Created => {
                self.start_inner(&ctx).await?;
                self.transition(State::Running);
                Ok(())
            }
            State::Running => Err(ShimError::msg("cannot start a running process")),
            State::Stopped => Err(ShimError::msg("cannot start a stopped process")),
            State::Deleted => Err(ShimError::msg("cannot start a deleted container/process")),
        }
    }

    async fn start_inner(&self, ctx: &Ctx) -> Result<()> {
        let mut socket = None;
        if self.stdio.terminal {
            socket = Some(
                ConsoleSocket::new().map_err(|e| e.wrap("failed to create runc console socket"))?,
            );
        } else if self.stdio.is_null() {
            self.inner.borrow_mut().io =
                Some(ProcIo::null().map_err(|e| e.wrap("creating new NULL IO"))?);
        } else {
            let io = ProcIo::pipes(self.parent.io_uid, self.parent.io_gid, &self.stdio)
                .map_err(|e| e.wrap("failed to create runc io pipes"))?;
            self.inner.borrow_mut().io = Some(io);
        }
        let pid_file = format!("{}/{}.pid", self.path, self.id);
        let internal_pid_file = format!("{}/{}-internal.pid", self.path, self.id);
        let _rm = RemoveOnDrop(vec![pid_file.clone(), internal_pid_file.clone()]);
        let child_io = match self.inner.borrow_mut().io.as_mut() {
            Some(io) => io.take_child()?,
            None => None,
        };
        let opts = ExecOpts {
            io: child_io,
            console_socket: socket.as_ref().map(|s| s.path().to_string()),
            pid_file: pid_file.clone(),
            internal_pid_file: internal_pid_file.clone(),
            detach: true,
        };
        // Monitor.Subscribe(): only exits from now on count.
        let since = Instant::now();
        let data = serde_json::to_vec(&self.spec).map_err(|e| ShimError::msg(e.to_string()))?;
        if let Err(e) = self
            .parent
            .runtime
            .exec(ctx, &self.parent.id, &data, opts)
            .await
        {
            self.wait_block.send_replace(true);
            return Err(super::runtime_error(
                &self.parent.runtime.log,
                e,
                "OCI runtime exec failed",
            ));
        }
        let mut stdin_reader = None;
        if !self.stdio.stdin.is_empty() {
            let (r, w) = open_stdin(&self.stdio.stdin)?;
            self.inner.borrow_mut().stdin = Some(w);
            stdin_reader = Some(r);
        }
        let closer = self.closer.subscribe();
        if let Some(socket) = &socket {
            let master = socket
                // Bounded, unlike Go's ReceiveMaster (DESIGN §10 item 9).
                .receive_master(&Ctx::background().with_timeout(CONSOLE_TIMEOUT, Cause::Deadline))
                .await
                .map_err(|e| e.wrap("failed to retrieve console master"))?;
            let c = copy_console(master, stdin_reader, &self.stdio.stdout, &self.wg, &closer)
                .map_err(|e| e.wrap("failed to start console copy"))?;
            self.inner.borrow_mut().console = Some(c);
        } else if !self.stdio.is_null() {
            let mut i = self.inner.borrow_mut();
            if let Some(ProcIo::Pipe(p)) = i.io.as_mut() {
                copy_pipes(p, stdin_reader, &self.stdio, &self.wg, &closer)
                    .map_err(|e| e.wrap("failed to start io pipe copy"))?;
            }
        }
        let pid = read_pid_file(&pid_file)
            .map_err(|e| e.wrap("failed to retrieve OCI runtime exec pid"))?;
        self.inner.borrow_mut().pid = pid;
        let internal = read_pid_file(&internal_pid_file)
            .map_err(|e| e.wrap("failed to retrieve OCI runtime exec internal pid"))?;
        self.inner.borrow_mut().internal_pid = internal;
        let rx = crate::reaper::watch_since(pid, since);
        let exits = self.parent.exits().clone();
        let (cid, id) = (self.parent.id.clone(), self.id.clone());
        tokio::task::spawn_local(async move {
            if let Ok(e) = rx.await {
                let _ = exits.send(ProcExit {
                    container_id: cid,
                    id,
                    status: e.status,
                });
            }
        });
        Ok(())
    }

    /// `Status`.
    pub async fn status(&self) -> Result<String> {
        let _g = lock(&self.mu).await;
        let pid = self.inner.borrow().pid;
        if pid == 0 {
            return Ok("created".into());
        }
        let alive =
            crate::reaper::pid(pid).is_some_and(|p| rustix::process::test_kill_process(p).is_ok());
        Ok(if alive { "running" } else { "stopped" }.into())
    }
}

struct RemoveOnDrop(Vec<String>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}
