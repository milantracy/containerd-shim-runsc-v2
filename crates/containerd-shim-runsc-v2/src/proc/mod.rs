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

//! Container processes (`pkg/shim/v1/proc`): the init process of each
//! container and its exec'd processes, with their state machines.

pub mod console;
pub mod exec;
pub mod init;
pub mod io;

use std::rc::Rc;
use std::time::{Duration, SystemTime};

use tokio::sync::{Semaphore, SemaphorePermit, mpsc};
use ttrpc_lite::Code;

use crate::ctx::{Cause, Ctx};
use crate::errdefs::{Result, ShimError};

pub use exec::ExecProcess;
pub use init::Init;

/// `RunscRoot`.
pub const RUNSC_ROOT: &str = "/run/containerd/runsc";

/// `InternalErrorCode`.
pub const INTERNAL_ERROR_CODE: i32 = crate::runsc::INTERNAL_ERROR_CODE;

/// `runscTimeout`.
pub const RUNSC_TIMEOUT: Duration = Duration::from_secs(30);

/// `runscLongOperationTimeout`.
pub const RUNSC_LONG_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// A process exit for the service's exit loop (`proc.Exit`).
#[derive(Clone, Debug)]
pub struct ProcExit {
    /// The container the process belongs to. Go matches on the process id
    /// alone; this avoids confusing an exec id with another container's id.
    pub container_id: String,
    /// The process id: the container id for init, the exec id otherwise.
    pub id: String,
    /// The exit status.
    pub status: i32,
}

/// The sending side of `proc.ExitCh`.
pub type ExitTx = mpsc::UnboundedSender<ProcExit>;

/// `lockRuntimeFor`: takes the runtime semaphore within `timeout`, and
/// returns a context bounded by the same deadline. The error is the
/// deadline's cause, as in Go.
pub async fn lock_runtime_for<'a>(
    mu: &'a Semaphore,
    parent: &Ctx,
    timeout: Duration,
) -> Result<(Ctx, SemaphorePermit<'a>)> {
    let ctx = parent.with_timeout(timeout, Cause::RunscTimeout);
    let permit = tokio::select! {
        p = mu.acquire() => p.map_err(|_| ShimError::msg("runtime mutex closed"))?,
        _ = ctx.done() => return Err(cause(&ctx)),
    };
    if let Some(c) = ctx.cause() {
        return Err(c);
    }
    Ok((ctx, permit))
}

/// `mu.Lock()`: takes the runtime semaphore with no deadline.
pub async fn lock<'a>(mu: &'a Semaphore) -> Option<SemaphorePermit<'a>> {
    mu.acquire().await.ok()
}

/// `context.Cause(ctx)` for a context known to be done.
pub fn cause(ctx: &Ctx) -> ShimError {
    ctx.cause()
        .unwrap_or_else(|| ShimError::sentinel(crate::errdefs::Kind::DeadlineExceeded))
}

/// `handleStoppedKill`.
pub fn handle_stopped_kill(signal: u32) -> Result<()> {
    if signal == libc::SIGTERM as u32 || signal == libc::SIGKILL as u32 {
        return Ok(());
    }
    Err(ShimError::status(
        Code::NotFound,
        "process not found: not found",
    ))
}

/// `runc.ReadPidFile`: `strconv.Atoi` of the whole file.
pub fn read_pid_file(path: &str) -> Result<i32> {
    let data = crate::fsutil::read_file_nofollow(path)
        .map_err(|e| ShimError::from_io(&e, "open", path))?;
    let s = String::from_utf8_lossy(&data);
    atoi(&s)
}

/// Go's `strconv.Atoi`, with its error text.
pub fn atoi(s: &str) -> Result<i32> {
    let err = |what: &str| {
        ShimError::msg(format!(
            "strconv.Atoi: parsing {}: {what}",
            crate::log::go_quote(s)
        ))
    };
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err("invalid syntax"));
    }
    // Go's int is 64-bit; pids fit in i32, and anything bigger is not a pid.
    let v: i64 = s.parse().map_err(|_| err("value out of range"))?;
    i32::try_from(v).map_err(|_| err("value out of range"))
}

/// `getLastRuntimeError`: the message of the last `"error"` entry in the
/// runsc JSON log. As Go decodes every line into one reused struct, a line
/// without a `level` keeps the previous line's level.
pub fn last_runtime_error(log_path: &str) -> std::result::Result<String, String> {
    if log_path.is_empty() {
        return Ok(String::new());
    }
    let data = std::fs::read(log_path).map_err(|e| {
        ShimError::from_io(&e, "open", log_path)
            .message()
            .to_string()
    })?;
    let mut level = String::new();
    let mut msg = String::new();
    let mut err_msg = String::new();
    for v in serde_json::Deserializer::from_slice(&data).into_iter::<serde_json::Value>() {
        let v = v.map_err(|e| e.to_string())?;
        if let serde_json::Value::Object(m) = &v {
            // encoding/json matches keys case-insensitively; the last
            // matching key wins.
            for (k, val) in m {
                if k.eq_ignore_ascii_case("level") {
                    if let Some(s) = val.as_str() {
                        level = s.to_string();
                    }
                } else if k.eq_ignore_ascii_case("msg")
                    && let Some(s) = val.as_str()
                {
                    msg = s.to_string();
                }
            }
        }
        if level == "error" {
            err_msg = msg.trim().to_string();
        }
    }
    Ok(err_msg)
}

/// `(*Init).runtimeError`.
pub fn runtime_error(log_path: &str, r_err: ShimError, msg: &str) -> ShimError {
    match last_runtime_error(log_path) {
        Err(e) => r_err
            .wrap(msg)
            .append(format!(" (unable to retrieve OCI runtime error: {e})")),
        Ok(m) if m.is_empty() => r_err.wrap(msg),
        Ok(m) => ShimError::msg(format!("{msg}: {m}")),
    }
}

/// A process of a container: its init or an exec.
#[derive(Clone)]
pub enum Process {
    /// The container's init.
    Init(Rc<Init>),
    /// An exec'd process.
    Exec(Rc<ExecProcess>),
}

impl Process {
    /// `ID()`.
    pub fn id(&self) -> &str {
        match self {
            Process::Init(p) => &p.id,
            Process::Exec(p) => &p.id,
        }
    }

    /// `Pid()`.
    pub async fn pid(&self) -> i32 {
        match self {
            Process::Init(p) => p.pid(),
            Process::Exec(p) => p.pid().await,
        }
    }

    /// `ExitStatus()`.
    pub async fn exit_status(&self) -> i32 {
        match self {
            Process::Init(p) => p.exit_status().await,
            Process::Exec(p) => p.exit_status().await,
        }
    }

    /// `ExitedAt()`.
    pub async fn exited_at(&self) -> Option<SystemTime> {
        match self {
            Process::Init(p) => p.exited_at().await,
            Process::Exec(p) => p.exited_at().await,
        }
    }

    /// `Stdio()`.
    pub fn stdio(&self) -> &io::Stdio {
        match self {
            Process::Init(p) => &p.stdio,
            Process::Exec(p) => &p.stdio,
        }
    }

    /// `Status(ctx)`.
    pub async fn status(&self, ctx: &Ctx) -> Result<String> {
        match self {
            Process::Init(p) => p.status(ctx).await,
            Process::Exec(p) => p.status().await,
        }
    }

    /// `Start(ctx)`.
    pub async fn start(&self, ctx: &Ctx) -> Result<()> {
        match self {
            Process::Init(p) => p.start(ctx).await,
            Process::Exec(p) => p.start(ctx).await,
        }
    }

    /// `Delete(ctx)`.
    pub async fn delete(&self, ctx: &Ctx) -> Result<()> {
        match self {
            Process::Init(p) => p.delete(ctx).await,
            Process::Exec(p) => p.delete(ctx).await,
        }
    }

    /// `Kill(ctx, sig, all)`.
    pub async fn kill(&self, ctx: &Ctx, sig: u32, all: bool) -> Result<()> {
        match self {
            Process::Init(p) => p.kill(ctx, sig, all).await,
            Process::Exec(p) => p.kill(ctx, sig).await,
        }
    }

    /// `Resize(ws)`.
    pub async fn resize(&self, width: u16, height: u16) -> Result<()> {
        match self {
            Process::Init(p) => p.resize(width, height).await,
            Process::Exec(p) => p.resize(width, height).await,
        }
    }

    /// `SetExited(status)`.
    pub async fn set_exited(&self, status: i32) {
        match self {
            Process::Init(p) => p.set_exited(status).await,
            Process::Exec(p) => p.set_exited(status).await,
        }
    }

    /// `Wait()`.
    pub async fn wait(&self) {
        match self {
            Process::Init(p) => p.wait().await,
            Process::Exec(p) => p.wait().await,
        }
    }

    /// `Stdin().Close()`: closes the shim's write end of the stdin FIFO.
    pub fn close_stdin(&self) {
        match self {
            Process::Init(p) => p.close_stdin(),
            Process::Exec(p) => p.close_stdin(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atoi_like_go() {
        assert_eq!(atoi("42").unwrap(), 42);
        assert_eq!(atoi("+7").unwrap(), 7);
        assert_eq!(
            atoi("").unwrap_err().message(),
            "strconv.Atoi: parsing \"\": invalid syntax"
        );
        assert_eq!(
            atoi("12\n").unwrap_err().message(),
            "strconv.Atoi: parsing \"12\\n\": invalid syntax"
        );
        assert_eq!(
            atoi("99999999999").unwrap_err().message(),
            "strconv.Atoi: parsing \"99999999999\": value out of range"
        );
    }

    #[test]
    fn last_error_line() {
        let d = std::env::temp_dir().join(format!("shim-test-log-{}", std::process::id()));
        std::fs::write(
            &d,
            "{\"level\":\"info\",\"msg\":\"a\",\"time\":\"x\"}\n{\"level\":\"error\",\"msg\":\" boom \\n\"}\n{\"level\":\"debug\",\"msg\":\"c\"}\n",
        )
        .unwrap();
        let p = d.to_string_lossy().into_owned();
        assert_eq!(last_runtime_error(&p).unwrap(), "boom");
        let e = runtime_error(&p, ShimError::msg("x"), "OCI runtime create failed");
        assert_eq!(e.message(), "OCI runtime create failed: boom");
        std::fs::write(&d, "{\"level\":\"info\"}\n").unwrap();
        let e = runtime_error(&p, ShimError::msg("x"), "kill timeout");
        assert_eq!(e.message(), "kill timeout: x");
        std::fs::write(&d, "{bad").unwrap();
        let e = runtime_error(&p, ShimError::msg("x"), "m");
        assert!(
            e.message()
                .starts_with("m: x (unable to retrieve OCI runtime error: ")
        );
        let _ = std::fs::remove_file(&d);
    }

    #[test]
    fn stopped_kill() {
        assert!(handle_stopped_kill(9).is_ok());
        assert!(handle_stopped_kill(15).is_ok());
        let e = handle_stopped_kill(1).unwrap_err();
        assert_eq!(e.to_status().code, Code::NotFound);
        assert_eq!(e.to_status().message, "process not found: not found");
    }
}
