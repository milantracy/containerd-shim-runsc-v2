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

//! Spawning child processes, and running one to completion with its output
//! captured: the parts of Go's `exec.Cmd` plus containerd's reaper monitor
//! that `runsccmd` uses.
//!
//! Children are always spawned from the runtime thread, which lives as long
//! as the shim, so `PR_SET_PDEATHSIG` (sent when the *thread* that forked the
//! child exits) only fires when the shim itself dies. This is the bug gVisor
//! fixed in Go by locking the starting goroutine to its thread.

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::ctx::Ctx;
use crate::fdio::AsyncIo;
use crate::reaper::{self, Exit};

/// What to spawn.
#[derive(Default)]
pub struct Spawn {
    /// The program; looked up in `PATH` if it has no slash.
    pub program: String,
    /// The arguments after the program name.
    pub args: Vec<String>,
    /// Standard input; `None` is `/dev/null`.
    pub stdin: Option<OwnedFd>,
    /// Standard output; `None` is `/dev/null`.
    pub stdout: Option<OwnedFd>,
    /// Standard error; `None` is `/dev/null`.
    pub stderr: Option<OwnedFd>,
    /// An fd to pass as fd 3 (the daemon's listening socket).
    pub fd3: Option<OwnedFd>,
    /// Send the child `SIGKILL` when the shim dies.
    pub pdeathsig: bool,
    /// Put the child in its own process group.
    pub setpgid: bool,
    /// The working directory.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
}

impl Spawn {
    /// A command with no stdio.
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Spawn {
        Spawn {
            program: program.into(),
            args,
            ..Spawn::default()
        }
    }
}

/// Spawns the child and registers its exit with the reaper. Returns its pid
/// and a receiver for its exit.
pub fn spawn(s: Spawn) -> io::Result<(i32, oneshot::Receiver<Exit>)> {
    let mut cmd = Command::new(OsStr::new(&s.program));
    cmd.args(&s.args);
    cmd.stdin(s.stdin.map_or_else(Stdio::null, Stdio::from));
    cmd.stdout(s.stdout.map_or_else(Stdio::null, Stdio::from));
    cmd.stderr(s.stderr.map_or_else(Stdio::null, Stdio::from));
    if let Some(d) = &s.cwd {
        cmd.current_dir(d);
    }
    for (k, v) in &s.env {
        cmd.env(k, v);
    }
    if s.setpgid {
        cmd.process_group(0);
    }
    let fd3 = s.fd3.as_ref().map(|f| f.as_raw_fd());
    let pdeathsig = s.pdeathsig;
    if pdeathsig || fd3.is_some() {
        // SAFETY: the closure runs in the forked child before exec, where only
        // async-signal-safe calls are allowed. It makes raw prctl, dup2 and
        // fcntl syscalls through libc, allocates nothing, and touches no
        // locks. `fd3` is a raw fd number copied before the fork; the OwnedFd
        // it came from is kept alive by `s.fd3` until after spawn returns, so
        // the number is valid in the child.
        unsafe {
            cmd.pre_exec(move || {
                if pdeathsig
                    && libc::prctl(
                        libc::PR_SET_PDEATHSIG,
                        libc::SIGKILL as libc::c_ulong,
                        0,
                        0,
                        0,
                    ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if let Some(fd) = fd3 {
                    if fd == 3 {
                        // dup2 onto itself keeps FD_CLOEXEC; clear it.
                        if libc::fcntl(3, libc::F_SETFD, 0) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else if libc::dup2(fd, 3) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let child = cmd.spawn()?;
    let pid = child.id() as i32;
    // The reaper owns the exit; dropping `Child` does not wait for it.
    drop(child);
    drop(s.fd3);
    Ok((pid, reaper::watch(pid)))
}

/// Spawns a child whose exit nobody waits for (the daemon `start` leaves
/// behind).
pub fn spawn_unwatched(s: Spawn) -> io::Result<i32> {
    let (pid, _rx) = spawn(s)?;
    reaper::unwatch(pid);
    Ok(pid)
}

/// The result of [`output`].
#[derive(Debug, Default)]
pub struct Output {
    /// The exit status (128 + signal if killed).
    pub status: i32,
    /// Standard output, or both streams when combined.
    pub stdout: Vec<u8>,
    /// Standard error when not combined.
    pub stderr: Vec<u8>,
}

/// Go's `cmd.WaitDelay` in runsccmd: how long to wait for output to close
/// after the process exits.
const WAIT_DELAY: Duration = Duration::from_secs(5);

/// The most output kept from one command.
const MAX_OUTPUT: usize = 32 << 20;

/// Runs a command to completion, capturing its output (`cmdOutput`). On the
/// context's deadline the process is killed with `SIGKILL`, as
/// `exec.CommandContext` does. `stdin` is written to the child's standard
/// input.
pub async fn output(
    mut s: Spawn,
    stdin: Option<Vec<u8>>,
    combined: bool,
    ctx: &Ctx,
) -> io::Result<Output> {
    let flags = rustix::pipe::PipeFlags::CLOEXEC;
    let (out_r, out_w) = rustix::pipe::pipe_with(flags)?;
    let err_pipe = if combined {
        s.stderr = Some(out_w.try_clone()?);
        None
    } else {
        let (r, w) = rustix::pipe::pipe_with(flags)?;
        s.stderr = Some(w);
        Some(r)
    };
    s.stdout = Some(out_w);
    let in_w = match stdin {
        Some(_) => {
            let (r, w) = rustix::pipe::pipe_with(flags)?;
            s.stdin = Some(r);
            Some(w)
        }
        None => None,
    };
    let (pid, exit_rx) = spawn(s)?;
    let out_r = AsyncIo::new(out_r)?;
    let err_r = err_pipe.map(AsyncIo::new).transpose()?;
    let writer = async {
        if let (Some(w), Some(data)) = (in_w, stdin)
            && let Ok(w) = AsyncIo::new(w)
        {
            let _ = w.write_all(&data).await;
        }
    };
    let readers = async {
        let (o, e) = tokio::join!(read_capped(&out_r), async {
            match &err_r {
                Some(r) => read_capped(r).await,
                None => Vec::new(),
            }
        });
        (o, e)
    };
    let mut io_done = Box::pin(async {
        let (_, r) = tokio::join!(writer, readers);
        r
    });
    let mut exit_rx = exit_rx;
    let mut killed = false;
    let mut io_result = None;
    let exit = loop {
        tokio::select! {
            e = &mut exit_rx => break e.ok(),
            r = &mut io_done, if io_result.is_none() => io_result = Some(r),
            _ = ctx.done(), if !killed => {
                killed = true;
                if let Some(p) = reaper::pid(pid) {
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                }
            }
        }
    };
    let (stdout, stderr) = match io_result {
        Some(r) => r,
        None => tokio::time::timeout(WAIT_DELAY, io_done)
            .await
            .unwrap_or_default(),
    };
    let status = match exit {
        Some(e) => e.status,
        None => return Err(io::Error::other("exit status lost")),
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Runs a command to completion with its stdout and stderr going to one
/// anonymous file, read once the command exits. For commands that leave a
/// daemon holding their output fds (`runsc create` starts the sandbox): with
/// a pipe, [`output`] would wait [`WAIT_DELAY`] for the daemon to close it.
/// Output written after the command exits is not read.
pub async fn output_to_file(mut s: Spawn, ctx: &Ctx) -> io::Result<Output> {
    use std::io::{Read, Seek};
    let f: OwnedFd = rustix::fs::memfd_create("runsc-output", rustix::fs::MemfdFlags::CLOEXEC)?;
    s.stdout = Some(f.try_clone()?);
    s.stderr = Some(f.try_clone()?);
    let (pid, exit_rx) = spawn(s)?;
    let (exit, _) = wait(pid, exit_rx, ctx).await?;
    crate::debug!(
        "Command exit code: {}, err: {}",
        exit.status,
        if exit.status == 0 {
            "<nil>"
        } else {
            "exit status"
        }
    );
    let mut file = std::fs::File::from(f);
    file.rewind()?;
    let mut stdout = Vec::new();
    file.take(MAX_OUTPUT as u64).read_to_end(&mut stdout)?;
    Ok(Output {
        status: exit.status,
        stdout,
        stderr: Vec::new(),
    })
}

async fn read_capped(r: &AsyncIo) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => return out,
            Ok(n) => {
                if out.len() < MAX_OUTPUT {
                    out.extend_from_slice(buf.get(..n).unwrap_or_default());
                }
            }
        }
    }
}

/// Waits for a spawned child's exit, killing it at the context's deadline.
pub async fn wait(
    pid: i32,
    mut exit_rx: oneshot::Receiver<Exit>,
    ctx: &Ctx,
) -> io::Result<(Exit, bool)> {
    let mut killed = false;
    loop {
        tokio::select! {
            e = &mut exit_rx => return e.map(|e| (e, killed)).map_err(|_| io::Error::other("exit status lost")),
            _ = ctx.done(), if !killed => {
                killed = true;
                if let Some(p) = reaper::pid(pid) {
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    // A daemon that keeps the output fds (as runsc's sandbox does) must not
    // hold the command for WAIT_DELAY.
    #[test]
    fn output_to_file_does_not_wait_for_inherited_fds() {
        let _g = reaper::TEST_REAP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let t0 = Instant::now();
        let out = rt
            .block_on(async {
                // The reaper is per thread: reap on this one.
                let reaping = async {
                    loop {
                        reaper::reap();
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let ctx = Ctx::background();
                let run = output_to_file(
                    Spawn::new(
                        "sh",
                        vec![
                            "-c".into(),
                            "echo out; echo err >&2; sleep 10 & exit 3".into(),
                        ],
                    ),
                    &ctx,
                );
                tokio::select! {
                    r = run => r,
                    () = reaping => unreachable!(),
                    () = tokio::time::sleep(Duration::from_secs(20)) => panic!("hung"),
                }
            })
            .unwrap();
        let took = t0.elapsed();
        assert_eq!(out.status, 3);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\nerr\n");
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }
}
