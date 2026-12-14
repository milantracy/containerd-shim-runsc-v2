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

//! Process stdio (`proc/io.go`, go-runc `io.go`/`io_unix.go`).
//!
//! containerd's `fifo` package opens FIFOs "asynchronously": the open blocks
//! in a goroutine until the other end shows up. Here every FIFO open is
//! non-blocking and never waits, which gives the same result:
//!
//! - A FIFO we write to (stdout, stderr) gets a keep-alive reader opened
//!   first, as Go's `copyPipes` also keeps one, so the write end opens at once
//!   and output buffers in the FIFO until containerd reads it.
//! - A FIFO we read (stdin) is opened for reading first, and then the shim's
//!   own write end (`p.stdin` in Go), which is what `CloseIO` closes: the
//!   container sees end of file only after that.
//!
//! These paths come from containerd, not from the container, so they are
//! opened following symlinks, as Go does.

use std::cell::Cell;
use std::os::fd::OwnedFd;
use std::rc::Rc;

use rustix::fs::{Mode, OFlags};
use tokio::sync::{Notify, watch};

use crate::errdefs::{Result, ShimError};
use crate::fdio::{self, AsyncIo, Sink};
use crate::runsc::ChildIo;
use crate::warn;

/// The stdio paths of a process (`stdio.Stdio`).
#[derive(Clone, Debug, Default)]
pub struct Stdio {
    /// The stdin FIFO.
    pub stdin: String,
    /// The stdout FIFO or file.
    pub stdout: String,
    /// The stderr FIFO or file.
    pub stderr: String,
    /// Whether the process has a terminal.
    pub terminal: bool,
}

impl Stdio {
    /// `IsNull`: no stdio at all.
    pub fn is_null(&self) -> bool {
        self.stdin.is_empty() && self.stdout.is_empty() && self.stderr.is_empty()
    }
}

/// A `sync.WaitGroup` for copy tasks.
#[derive(Default)]
pub struct WaitGroup {
    n: Cell<usize>,
    idle: Notify,
}

/// One `wg.Add(1)`; dropping it is `wg.Done()`.
pub struct WgToken(Rc<WaitGroup>);

impl WaitGroup {
    /// `wg.Add(1)`.
    pub fn add(self: &Rc<Self>) -> WgToken {
        self.n.set(self.n.get() + 1);
        WgToken(self.clone())
    }

    /// `wg.Wait()`.
    pub async fn wait(&self) {
        while self.n.get() > 0 {
            self.idle.notified().await;
        }
    }
}

impl Drop for WgToken {
    fn drop(&mut self) {
        let n = self.0.n.get().saturating_sub(1);
        self.0.n.set(n);
        if n == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

/// The stdio a process gives `runsc`, and the shim's ends of it
/// (`runc.IO`).
pub enum ProcIo {
    /// `NewNullIO`: output goes to `/dev/null`.
    Null,
    /// `NewPipeIO`.
    Pipe(PipeIo),
}

/// Pipes between `runsc` and the shim.
#[derive(Default)]
pub struct PipeIo {
    /// The child's ends, used once.
    pub child: Option<ChildIo>,
    /// The write end of the child's stdin.
    pub stdin: Option<OwnedFd>,
    /// The read end of the child's stdout.
    pub stdout: Option<OwnedFd>,
    /// The read end of the child's stderr.
    pub stderr: Option<OwnedFd>,
}

fn dev_null() -> Result<OwnedFd> {
    rustix::fs::open("/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| ShimError::from_io(&e.into(), "open", "/dev/null"))
}

impl ProcIo {
    /// `NewNullIO`.
    pub fn null() -> Result<ProcIo> {
        // Go opens /dev/null up front and fails here if it cannot.
        drop(dev_null()?);
        Ok(ProcIo::Null)
    }

    /// `NewPipeIO(uid, gid, withConditionalIO(stdio))`.
    pub fn pipes(uid: u32, gid: u32, stdio: &Stdio) -> Result<ProcIo> {
        let pipe = || {
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
                .map_err(|e| ShimError::from_io(&e.into(), "pipe", ""))
        };
        let owner = (
            Some(rustix::fs::Uid::from_raw(uid)),
            Some(rustix::fs::Gid::from_raw(gid)),
        );
        let mut p = PipeIo::default();
        let mut child = ChildIo::default();
        if !stdio.stdin.is_empty() {
            let (r, w) = pipe()?;
            rustix::fs::fchown(&r, owner.0, owner.1)
                .map_err(|e| ShimError::from_io(&e.into(), "", "").wrap("failed to chown stdin"))?;
            child.stdin = Some(r);
            p.stdin = Some(w);
        }
        if !stdio.stdout.is_empty() {
            let (r, w) = pipe()?;
            rustix::fs::fchown(&w, owner.0, owner.1).map_err(|e| {
                ShimError::from_io(&e.into(), "", "").wrap("failed to chown stdout")
            })?;
            child.stdout = Some(w);
            p.stdout = Some(r);
        }
        if !stdio.stderr.is_empty() {
            let (r, w) = pipe()?;
            rustix::fs::fchown(&w, owner.0, owner.1).map_err(|e| {
                ShimError::from_io(&e.into(), "", "").wrap("failed to chown stderr")
            })?;
            child.stderr = Some(w);
            p.stderr = Some(r);
        }
        p.child = Some(child);
        Ok(ProcIo::Pipe(p))
    }

    /// The child's stdio for one `runsc` command (`IO.Set`). Null IO gives
    /// fresh `/dev/null` fds each time, as Go's shared `/dev/null` file does.
    pub fn take_child(&mut self) -> Result<Option<ChildIo>> {
        match self {
            ProcIo::Null => Ok(Some(ChildIo {
                stdin: None,
                stdout: Some(dev_null()?),
                stderr: Some(dev_null()?),
            })),
            ProcIo::Pipe(p) => Ok(p.child.take()),
        }
    }
}

/// `isFifo`: false if the path does not exist.
fn is_fifo(path: &str) -> Result<bool> {
    match rustix::fs::stat(path) {
        Ok(st) => Ok(rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Fifo),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(ShimError::from_io(&e.into(), "stat", path)),
    }
}

fn open_err(path: &str, e: rustix::io::Errno) -> ShimError {
    let inner = ShimError::from_io(&e.into(), "open", path);
    ShimError::msg(format!(
        "gvisor-containerd-shim: opening {path} failed: {}",
        inner.message()
    ))
}

/// Opens a FIFO for writing, with a keep-alive reader. Returns
/// `(writer, reader)`.
pub fn open_fifo_writer(path: &str) -> std::result::Result<(OwnedFd, OwnedFd), rustix::io::Errno> {
    let r = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let w = rustix::fs::open(
        path,
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok((w, r))
}

/// Opens a stdin FIFO: the shim's reader, and the shim's own writer that
/// holds end of file back until `CloseIO`. Returns `(reader, writer)`.
pub fn open_stdin(path: &str) -> Result<(OwnedFd, OwnedFd)> {
    let o = |flags| {
        rustix::fs::open(
            path,
            flags | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    let wrap = |e: rustix::io::Errno| {
        ShimError::from_io(&e.into(), "open", path)
            .wrap(format!("failed to open stdin fifo {path}"))
    };
    let r = o(OFlags::RDONLY).map_err(wrap)?;
    let w = o(OFlags::WRONLY).map_err(wrap)?;
    Ok((r, w))
}

/// Cancels the copy tasks of a process when it closes its IO.
pub type Closer = watch::Receiver<bool>;

pub async fn closed(mut c: Closer) {
    while !*c.borrow() {
        if c.changed().await.is_err() {
            // The process is gone; nothing will close us any more.
            std::future::pending::<()>().await;
        }
    }
}

/// Starts copying a process's output pipes to its stdout and stderr, and its
/// stdin FIFO to its stdin pipe (`copyPipes`).
pub fn copy_pipes(
    io: &mut PipeIo,
    stdin_reader: Option<OwnedFd>,
    stdio: &Stdio,
    wg: &Rc<WaitGroup>,
    closer: &Closer,
) -> Result<()> {
    let same = stdio.stdout == stdio.stderr;
    let mut shared: Option<OwnedFd> = None;
    for (name, src, what) in [
        (&stdio.stdout, io.stdout.take(), "stdout"),
        (&stdio.stderr, io.stderr.take(), "stderr"),
    ] {
        let fifo = is_fifo(name)?;
        let (w, keep) = if fifo {
            let (w, r) = open_fifo_writer(name).map_err(|e| open_err(name, e))?;
            (w, Some(r))
        } else if let Some(s) = &shared {
            // countingWriteCloser: both streams write to one open file.
            (
                s.try_clone()
                    .map_err(|e| ShimError::from_io(&e, "dup", name))?,
                None,
            )
        } else {
            let w = rustix::fs::open(
                name.as_str(),
                OFlags::WRONLY | OFlags::APPEND | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| open_err(name, e))?;
            if same {
                shared = Some(
                    w.try_clone()
                        .map_err(|e| ShimError::from_io(&e, "dup", name))?,
                );
            }
            (w, None)
        };
        // Go copies from rio.Stdout() even when the pipe was not opened; a
        // copy from nothing ends at once.
        let Some(src) = src else {
            continue;
        };
        let tok = wg.add();
        let closer = closer.clone();
        tokio::task::spawn_local(async move {
            let copy = async {
                let src = AsyncIo::new(src)?;
                let mut dst = Sink::new(w)?;
                fdio::copy(&src, &mut dst).await
            };
            tokio::select! {
                r = copy => if r.is_err() { warn!("error copying {what}") },
                _ = closed(closer) => {}
            }
            drop(tok);
            drop(keep);
        });
    }
    if stdio.stdin.is_empty() {
        return Ok(());
    }
    let (Some(r), Some(dst)) = (stdin_reader, io.stdin.take()) else {
        return Ok(());
    };
    let closer = closer.clone();
    tokio::task::spawn_local(async move {
        let copy = async {
            let src = AsyncIo::new(r)?;
            let mut dst = Sink::new(dst)?;
            fdio::copy(&src, &mut dst).await
        };
        tokio::select! {
            _ = copy => {}
            _ = closed(closer) => {}
        }
        // Dropping the pipe's write end gives the container end of file.
    });
    Ok(())
}
