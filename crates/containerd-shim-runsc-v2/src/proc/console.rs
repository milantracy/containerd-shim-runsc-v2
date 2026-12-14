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

//! Terminals: the console socket that receives the pty master from `runsc`
//! (go-runc `console.go`), and the console copy (`service_linux.go`
//! `CopyConsole`, containerd/console `EpollConsole`).

use std::cell::Cell;
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::rc::Rc;

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use tokio::net::UnixListener;
use tokio::sync::Notify;

use crate::ctx::Ctx;
use crate::errdefs::{Result, ShimError};
use crate::fdio::{AsyncIo, BUF_SIZE, Sink};
use crate::proc::io::{Closer, WaitGroup, open_fifo_writer};

/// A listening socket in a private temp dir (`runc.NewTempConsoleSocket`).
pub struct ConsoleSocket {
    dir: PathBuf,
    path: String,
    listener: UnixListener,
}

impl ConsoleSocket {
    /// Creates `<dir>/pty<random>/pty.sock`, in `$XDG_RUNTIME_DIR` or the
    /// temp dir.
    pub fn new() -> Result<ConsoleSocket> {
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
        let base = if runtime_dir.is_empty() {
            std::env::temp_dir()
        } else {
            PathBuf::from(&runtime_dir)
        };
        let dir = mkdtemp(&base, "pty")?;
        let path = dir.join("pty.sock");
        let path_s = path.to_string_lossy().into_owned();
        let std_l = match std::os::unix::net::UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(ShimError::msg(format!(
                    "listen unix {path_s}: bind: {}",
                    crate::errdefs::go_errno_text(&e)
                )));
            }
        };
        let cleanup = |e: std::io::Error, op: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            ShimError::from_io(&e, op, &path_s)
        };
        if !runtime_dir.is_empty() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o1755))
                .map_err(|e| cleanup(e, "chmod"))?;
        }
        std_l
            .set_nonblocking(true)
            .map_err(|e| cleanup(e, "fcntl"))?;
        let listener = UnixListener::from_std(std_l).map_err(|e| cleanup(e, "listen"))?;
        Ok(ConsoleSocket {
            dir,
            path: path_s,
            listener,
        })
    }

    /// The socket path for `--console-socket`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Accepts one connection and receives the pty master (`ReceiveMaster`).
    /// `runsc` has sent it by the time `create`/`exec` returns; the deadline
    /// only guards against a `runsc` that never does (Go waits forever).
    pub async fn receive_master(&self, ctx: &Ctx) -> Result<OwnedFd> {
        let conn = tokio::select! {
            r = self.listener.accept() => r.map_err(|e| ShimError::from_io(&e, "accept", &self.path))?.0,
            _ = ctx.done() => return Err(ctx.cause().unwrap_or_else(|| ShimError::msg("context deadline exceeded"))),
        };
        loop {
            tokio::select! {
                r = conn.readable() => r.map_err(|e| ShimError::from_io(&e, "read", &self.path))?,
                _ = ctx.done() => return Err(ctx.cause().unwrap_or_else(|| ShimError::msg("context deadline exceeded"))),
            }
            match conn.try_io(tokio::io::Interest::READABLE, || {
                recv_fd(&conn).map_err(std::io::Error::from)
            }) {
                Ok(r) => return r,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(ShimError::from_io(&e, "read", &self.path)),
            }
        }
    }
}

/// How long `runsc` has to send the console master. Go waits forever
/// (DESIGN §10 item 9).
pub const CONSOLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl Drop for ConsoleSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `recvFd`: one message of under 4096 bytes carrying exactly one fd.
fn recv_fd(
    conn: &tokio::net::UnixStream,
) -> std::result::Result<Result<OwnedFd>, rustix::io::Errno> {
    const MAX_NAME_LEN: usize = 4096;
    let mut name = vec![0u8; MAX_NAME_LEN];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut cmsg = RecvAncillaryBuffer::new(&mut space);
    let mut iov = [IoSliceMut::new(&mut name)];
    let r = rustix::net::recvmsg(conn, &mut iov, &mut cmsg, RecvFlags::CMSG_CLOEXEC)?;
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut msgs = 0;
    for m in cmsg.drain() {
        msgs += 1;
        if let RecvAncillaryMessage::ScmRights(it) = m {
            fds.extend(it);
        }
    }
    if r.bytes >= MAX_NAME_LEN || r.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
        return Ok(Err(ShimError::msg(format!(
            "recvfd: incorrect number of bytes read (n={})",
            r.bytes
        ))));
    }
    if msgs != 1 {
        return Ok(Err(ShimError::msg(format!(
            "recvfd: number of SCMs is not 1: {msgs}"
        ))));
    }
    if fds.len() != 1 {
        return Ok(Err(ShimError::msg(format!(
            "recvfd: number of fds is not 1: {}",
            fds.len()
        ))));
    }
    Ok(Ok(fds.remove(0)))
}

fn mkdtemp(base: &std::path::Path, prefix: &str) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for _ in 0..10000 {
        let p = base.join(format!("{prefix}{}", crate::runsc::random_suffix()));
        match std::fs::DirBuilder::new().mode(0o700).create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ShimError::from_io(&e, "mkdirtemp", &p.to_string_lossy())),
        }
    }
    Err(ShimError::msg("mkdirtemp: too many collisions"))
}

/// A pty master being copied (`EpollConsole`).
pub struct Console {
    master: Rc<AsyncIo>,
    shutdown: Rc<Shutdown>,
}

#[derive(Default)]
struct Shutdown {
    done: Cell<bool>,
    notify: Notify,
}

impl Console {
    /// `Resize`.
    pub fn resize(&self, width: u16, height: u16) -> Result<()> {
        let ws = rustix::termios::Winsize {
            ws_row: height,
            ws_col: width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(self.master.fd(), ws)
            .map_err(|e| ShimError::from_io(&e.into(), "", ""))
    }

    /// `ShutdownConsole`: reads that would block now end the copy, so it
    /// stops once the output already written is drained.
    pub fn shutdown(&self) {
        self.shutdown.done.set(true);
        self.shutdown.notify.notify_waiters();
    }
}

/// `CopyConsole`: copies the stdin FIFO into the pty and the pty to the
/// stdout FIFO.
pub fn copy_console(
    master: OwnedFd,
    stdin_reader: Option<OwnedFd>,
    stdout: &str,
    wg: &Rc<WaitGroup>,
    closer: &Closer,
) -> Result<Console> {
    let master = Rc::new(AsyncIo::new(master).map_err(|e| ShimError::from_io(&e, "", ""))?);
    let shutdown = Rc::new(Shutdown::default());
    if let Some(r) = stdin_reader {
        let m = master.clone();
        let closer = closer.clone();
        tokio::task::spawn_local(async move {
            let copy = async {
                let src = AsyncIo::new(r)?;
                let mut buf = vec![0u8; BUF_SIZE];
                loop {
                    let n = src.read(&mut buf).await?;
                    if n == 0 {
                        return Ok::<_, std::io::Error>(());
                    }
                    m.write_all(buf.get(..n).unwrap_or_default()).await?;
                }
            };
            tokio::select! {
                _ = copy => {}
                _ = super::io::closed(closer) => {}
            }
        });
    }
    let (w, keep) =
        open_fifo_writer(stdout).map_err(|e| ShimError::from_io(&e.into(), "open", stdout))?;
    let tok = wg.add();
    let m = master.clone();
    let sd = shutdown.clone();
    let closer = closer.clone();
    tokio::task::spawn_local(async move {
        let copy = async {
            let mut dst = Sink::new(w)?;
            let mut buf = vec![0u8; BUF_SIZE];
            loop {
                let n = if sd.done.get() {
                    m.try_read(&mut buf)?.unwrap_or_default()
                } else {
                    tokio::select! {
                        r = m.read(&mut buf) => r?,
                        _ = sd.notify.notified() => continue,
                    }
                };
                if n == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                dst.write_all(buf.get(..n).unwrap_or_default()).await?;
            }
        };
        tokio::select! {
            _ = copy => {}
            _ = super::io::closed(closer) => {}
        }
        drop(keep);
        drop(tok);
    });
    Ok(Console { master, shutdown })
}
