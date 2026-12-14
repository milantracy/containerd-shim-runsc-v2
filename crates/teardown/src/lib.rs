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

//! Rootfs cleanup lock and FUSE teardown for the runsc shim.
//!
//! A port of gVisor's `pkg/shim/v1/utils/cleanup.go` and `fuse.go`, plus the
//! logic of `pkg/shim/v1/proc/fuse.go` (`abortFuse`, `monitorGofer`) as plain
//! functions.
//!
//! # Threading
//!
//! Everything here is **blocking** and does not use tokio. Run it on a
//! blocking pool (`spawn_blocking`). Where Go leaves a goroutine polling,
//! there is a blocking function with an explicit stop signal
//! ([`ExitSignal`], [`Ctx`]), plus building blocks for an event loop
//! ([`open_pidfd`], [`process_gone`], and the timing constants).
//!
//! # Logging
//!
//! Go logs through `log.L`. This crate sends the same messages, at the same
//! levels, to the sink installed with [`set_logger`] (none by default).

#![deny(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

mod cleanup;
mod fuse;
mod gostr;
mod json;
mod process;
mod sha256;

/// Entry points for the fuzz targets; not for other use.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    /// FUSE minors of the mounts whose unescaped mount point is `target`.
    pub fn parse_fuse_minors(content: &[u8], target: &[u8]) -> Vec<u32> {
        crate::fuse::parse_fuse_minors(content, |m| crate::gostr::unescape_octal(m) == target)
    }
}
#[cfg(test)]
mod testutil;

use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub use cleanup::{Cleanup, cleanup_lock_path};
pub use fuse::{
    HostPaths, SpecMount, abort_container_fuse, abort_fuse, abort_fuse_minors,
    abort_mount_fuse_connections, abort_pod_fuse_connections, find_fuse_mount_minors,
    find_pod_csi_fuse_minors,
};
pub use process::{
    ExitSignal, FUSE_ABORT_GRACE, GOFER_DEATH_GRACE, GOFER_PID_LOOKUP_ATTEMPTS,
    GOFER_PID_LOOKUP_INTERVAL, GoferMonitor, GoferMonitorOutcome, PROCESS_EXIT_POLL_INTERVAL,
    find_gofer_pid, is_process_dead_or_zombie, monitor_gofer, open_pidfd, process_gone,
    wait_for_process_exit,
};

/// What an [`Error`] is, for callers that branch on it (Go's `errors.Is`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// `context.DeadlineExceeded`.
    DeadlineExceeded,
    /// `context.Canceled`.
    Canceled,
    /// `ErrProcessWaitStopped`.
    ProcessWaitStopped,
    /// Anything else; [`Error::raw_os_error`] gives the wrapped errno, if any.
    Other,
}

/// An error whose `Display` is Go's `err.Error()` text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    errno: Option<i32>,
    msg: String,
}

impl Error {
    /// An error with the given text (for example a `ReadSpec` failure the
    /// caller hands back to this crate).
    pub fn new(msg: impl Into<String>) -> Self {
        Error {
            kind: ErrorKind::Other,
            errno: None,
            msg: msg.into(),
        }
    }

    /// The kind of error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The errno this error wraps, as `errors.Is(err, unix.EXXX)` would see.
    pub fn raw_os_error(&self) -> Option<i32> {
        self.errno
    }

    pub(crate) fn kind_msg(kind: ErrorKind, msg: &str) -> Self {
        Error {
            kind,
            errno: None,
            msg: msg.to_owned(),
        }
    }

    /// A bare `syscall.Errno`.
    pub(crate) fn errno(e: rustix::io::Errno) -> Self {
        let n = e.raw_os_error();
        Error {
            kind: ErrorKind::Other,
            errno: Some(n),
            msg: gostr::errno_text(n),
        }
    }

    /// `&os.PathError{Op: op, Path: path, Err: errno}`.
    pub(crate) fn path(op: &str, path: &[u8], e: rustix::io::Errno) -> Self {
        let n = e.raw_os_error();
        Error {
            kind: ErrorKind::Other,
            errno: Some(n),
            msg: format!("{op} {}: {}", gostr::show(path), gostr::errno_text(n)),
        }
    }

    /// `fmt.Errorf(prefix + ": %w", self)`.
    pub(crate) fn wrap(self, prefix: impl fmt::Display) -> Self {
        Error {
            msg: format!("{prefix}: {}", self.msg),
            ..self
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

/// Log levels of the messages this crate emits (logrus names).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// `warning`
    Warn,
    /// `info`
    Info,
    /// `debug`
    Debug,
}

/// A log sink.
pub type LogFn = fn(Level, fmt::Arguments<'_>);

static LOGGER: OnceLock<LogFn> = OnceLock::new();

/// Installs the log sink, once per process. Returns false if one was set.
pub fn set_logger(f: LogFn) -> bool {
    LOGGER.set(f).is_ok()
}

pub(crate) fn emit(level: Level, args: fmt::Arguments<'_>) {
    if let Some(f) = LOGGER.get() {
        f(level, args);
    }
}

macro_rules! log {
    ($lvl:ident, $($arg:tt)*) => {
        $crate::emit($crate::Level::$lvl, format_args!($($arg)*))
    };
}
pub(crate) use log;

/// A cancellation flag shared between a caller and the blocking work it
/// started (the `cancel` half of Go's `context.WithCancel`).
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A token that is not canceled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels every [`Ctx`] holding this token. Waiters notice within
    /// [`Ctx::CANCEL_POLL`].
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether [`CancelToken::cancel`] was called.
    pub fn is_canceled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The parts of a Go `context.Context` this crate uses: an optional
/// deadline and an optional cancel token.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    deadline: Option<Instant>,
    cancel: Option<CancelToken>,
}

impl Ctx {
    /// How often a wait re-checks a [`CancelToken`].
    pub const CANCEL_POLL: Duration = Duration::from_millis(10);

    /// `context.Background()`.
    pub fn background() -> Self {
        Self::default()
    }

    /// `context.WithDeadline`.
    pub fn with_deadline(deadline: Instant) -> Self {
        Ctx {
            deadline: Some(deadline),
            cancel: None,
        }
    }

    /// Adds a cancel token.
    pub fn cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Sets the deadline.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// `context.Cause(ctx)`: `None` while the context is live.
    pub fn cause(&self) -> Option<Error> {
        if self.cancel.as_ref().is_some_and(CancelToken::is_canceled) {
            return Some(Error::kind_msg(ErrorKind::Canceled, "context canceled"));
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(Error::kind_msg(
                ErrorKind::DeadlineExceeded,
                "context deadline exceeded",
            ));
        }
        None
    }

    /// How long a wait may block before re-checking [`Ctx::cause`], capped at
    /// `max`. `None` means "forever".
    pub(crate) fn slice(&self, max: Option<Duration>) -> Option<Duration> {
        let mut d = max;
        if self.cancel.is_some() {
            d = Some(d.map_or(Self::CANCEL_POLL, |d| d.min(Self::CANCEL_POLL)));
        }
        if let Some(dl) = self.deadline {
            let left = dl.saturating_duration_since(Instant::now());
            d = Some(d.map_or(left, |d| d.min(left)));
        }
        d
    }

    /// Sleeps for `d` or until the context is done. Returns the cause if the
    /// context is done (`select { case <-ctx.Done(): ... case <-tick: }`).
    pub(crate) fn sleep(&self, d: Duration) -> Result<(), Error> {
        let end = Instant::now() + d;
        loop {
            if let Some(e) = self.cause() {
                return Err(e);
            }
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            let step = self.slice(Some(end - now)).unwrap_or(end - now);
            std::thread::sleep(step);
        }
    }
}
