// Copyright 2026 The gVisor Authors.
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

//! Non-blocking reads and writes on pipes, FIFOs and ptys through the tokio
//! reactor, and blocking writes for regular files (which epoll rejects).

use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::io::Errno;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// A pipe, FIFO or pty end in non-blocking mode, driven by the reactor.
pub struct AsyncIo {
    fd: AsyncFd<OwnedFd>,
}

impl AsyncIo {
    /// Sets `fd` non-blocking and registers it with the reactor. Fails with
    /// `EPERM` for regular files.
    pub fn new(fd: OwnedFd) -> io::Result<AsyncIo> {
        rustix::io::ioctl_fionbio(&fd, true)?;
        // SAFETY: an `OwnedFd` is a valid open fd, and `as_raw_fd` returns
        // the same number for as long as it is owned; the `AsyncFd` owns it
        // until it is dropped or `into_inner` returns it.
        let fd = unsafe {
            AsyncFd::register_with_interest(fd, Interest::READABLE | Interest::WRITABLE)?
        };
        Ok(AsyncIo { fd })
    }

    /// The underlying fd.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.get_ref().as_fd()
    }

    /// Reads into `buf`. Returns 0 at end of file. A pty master's `EIO`
    /// (every slave closed) is end of file too.
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut g = self.fd.readable().await?;
            match rustix::io::read(g.get_inner(), &mut *buf) {
                Ok(n) => return Ok(n),
                Err(Errno::AGAIN) => g.clear_ready(),
                Err(Errno::INTR) => {}
                Err(Errno::IO) => return Ok(0),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Reads whatever is available now without waiting: `Ok(None)` when the
    /// read would block.
    pub fn try_read(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            match rustix::io::read(self.fd.get_ref(), &mut *buf) {
                Ok(n) => return Ok(Some(n)),
                Err(Errno::AGAIN) => return Ok(None),
                Err(Errno::INTR) => {}
                Err(Errno::IO) => return Ok(Some(0)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Writes all of `buf`.
    pub async fn write_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let mut g = self.fd.writable().await?;
            match rustix::io::write(g.get_inner(), buf) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => buf = buf.get(n..).unwrap_or_default(),
                Err(Errno::AGAIN) => g.clear_ready(),
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

/// Where copied output goes.
pub enum Sink {
    /// A FIFO or pipe.
    Async(AsyncIo),
    /// A regular file opened with `O_APPEND`.
    File(std::fs::File),
}

impl Sink {
    /// Wraps an fd, choosing the mode by what the reactor accepts.
    pub fn new(fd: OwnedFd) -> io::Result<Sink> {
        let st = rustix::fs::fstat(&fd)?;
        let ft = rustix::fs::FileType::from_raw_mode(st.st_mode);
        if ft == rustix::fs::FileType::RegularFile {
            return Ok(Sink::File(std::fs::File::from(fd)));
        }
        Ok(Sink::Async(AsyncIo::new(fd)?))
    }

    /// Writes all of `buf`.
    pub async fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Sink::Async(a) => a.write_all(buf).await,
            Sink::File(f) => f.write_all(buf),
        }
    }
}

/// The copy buffer size (Go's `bufPool`: 32 KiB).
pub const BUF_SIZE: usize = 32 << 10;

/// Copies `src` to `dst` until end of file or an error. The buffer exists
/// only while data is in flight, so an idle copy holds no buffer.
pub async fn copy(src: &AsyncIo, dst: &mut Sink) -> io::Result<u64> {
    let mut total = 0u64;
    loop {
        let mut g = src.fd.readable().await?;
        let mut buf = vec![0u8; BUF_SIZE];
        let n = loop {
            match rustix::io::read(g.get_inner(), &mut buf) {
                Ok(n) => break Some(n),
                Err(Errno::AGAIN) => {
                    g.clear_ready();
                    break None;
                }
                Err(Errno::INTR) => {}
                Err(Errno::IO) => break Some(0),
                Err(e) => return Err(e.into()),
            }
        };
        drop(g);
        match n {
            None => continue,
            Some(0) => return Ok(total),
            Some(n) => {
                dst.write_all(buf.get(..n).unwrap_or_default()).await?;
                total += n as u64;
            }
        }
    }
}
