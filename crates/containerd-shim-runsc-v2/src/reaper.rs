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

//! The child reaper (containerd `pkg/sys/reaper`). The shim is a child
//! subreaper, so it reaps its own children and every orphan below it, such as
//! the detached `runsc exec` waiters.
//!
//! On `SIGCHLD`, [`reap`] collects every exited child with
//! `waitpid(-1, WNOHANG)` and hands each exit to whoever registered for that
//! pid. Exits nobody registered for are kept for a while, because a waiter
//! may learn its pid only after the process has already exited (a `runsc exec
//! --detach` child whose pid is read from a pid file).
//!
//! Everything runs on the single runtime thread. A child is spawned and
//! registered in one synchronous step, so the reaper can never see an exit
//! before its waiter exists.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use rustix::process::{Pid, WaitOptions};
use tokio::sync::oneshot;

/// An exited process (`runc.Exit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    /// The process id.
    pub pid: i32,
    /// The exit code, or 128 + the signal number if it was killed.
    pub status: i32,
    /// When the shim reaped it.
    pub timestamp: SystemTime,
}

/// How long an exit nobody waits for is kept.
const UNCLAIMED_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Reaper {
    waiters: HashMap<i32, oneshot::Sender<Exit>>,
    unclaimed: HashMap<i32, (Exit, Instant)>,
}

thread_local! {
    static REAPER: RefCell<Reaper> = RefCell::new(Reaper::default());
}

/// Registers interest in the exit of `pid`. If it already exited unclaimed,
/// the receiver is ready at once.
pub fn watch(pid: i32) -> oneshot::Receiver<Exit> {
    let (tx, rx) = oneshot::channel();
    REAPER.with_borrow_mut(|r| match r.unclaimed.remove(&pid) {
        Some((e, _)) => {
            let _ = tx.send(e);
        }
        None => {
            r.waiters.insert(pid, tx);
        }
    });
    rx
}

/// Like [`watch`], but an unclaimed exit counts only if it was reaped at
/// or after `since`. This is Go's "subscribe before starting": an exec
/// subscribes before `runsc exec` runs, so it never sees an older process
/// that had the same pid.
pub fn watch_since(pid: i32, since: Instant) -> oneshot::Receiver<Exit> {
    let (tx, rx) = oneshot::channel();
    REAPER.with_borrow_mut(|r| match r.unclaimed.remove(&pid) {
        Some((e, t)) if t >= since => {
            let _ = tx.send(e);
        }
        _ => {
            r.waiters.insert(pid, tx);
        }
    });
    rx
}

/// Drops interest in `pid`.
pub fn unwatch(pid: i32) {
    REAPER.with_borrow_mut(|r| {
        r.waiters.remove(&pid);
    });
}

/// `exitStatus`: 128 + signal for a killed process, else the exit code.
fn exit_status(st: rustix::process::WaitStatus) -> i32 {
    if let Some(sig) = st.terminating_signal() {
        return 128 + sig;
    }
    st.exit_status().unwrap_or(0)
}

/// Reaps every exited child (`reaper.Reap`). Call on `SIGCHLD`.
pub fn reap() {
    loop {
        // `wait` is `waitpid(-1)`: any child. rustix's `waitpid(None)` is
        // `waitpid(0)`, which skips children in another process group, such
        // as the sandbox and exec waiters (each runs in its own session).
        match rustix::process::wait(WaitOptions::NOHANG) {
            Ok(Some((pid, st))) => {
                let e = Exit {
                    pid: pid.as_raw_nonzero().get(),
                    status: exit_status(st),
                    timestamp: SystemTime::now(),
                };
                deliver(e);
            }
            // No more exited children, or no children at all.
            Ok(None) => break,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
    }
}

fn deliver(e: Exit) {
    crate::debug!("Reaped pid {}, status {}", e.pid, e.status);
    REAPER.with_borrow_mut(|r| match r.waiters.remove(&e.pid) {
        Some(tx) => {
            let _ = tx.send(e);
        }
        None => {
            let now = Instant::now();
            r.unclaimed
                .retain(|_, (_, t)| now.duration_since(*t) < UNCLAIMED_TTL);
            r.unclaimed.insert(e.pid, (e, now));
        }
    });
}

/// Converts a raw pid from a pid file or `runsc` output.
pub fn pid(raw: i32) -> Option<Pid> {
    Pid::from_raw(raw)
}

/// Held by tests that reap: `reap` collects any child of the process but
/// delivers on the calling thread, so tests on parallel threads would take
/// each other's children.
#[cfg(test)]
pub(crate) static TEST_REAP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclaimed_exit_is_kept_for_a_late_waiter() {
        let e = Exit {
            pid: 424242,
            status: 3,
            timestamp: SystemTime::now(),
        };
        deliver(e);
        let mut rx = watch(424242);
        assert_eq!(rx.try_recv().unwrap(), e);
        let mut rx = watch(424243);
        assert!(rx.try_recv().is_err());
        deliver(Exit {
            pid: 424243,
            status: 137,
            timestamp: SystemTime::now(),
        });
        assert_eq!(rx.try_recv().unwrap().status, 137);
    }

    // The sandbox and exec waiters run in their own session, so the reaper
    // must collect children outside the shim's process group.
    #[test]
    fn reaps_child_in_another_process_group() {
        use std::os::unix::process::CommandExt;
        let _g = TEST_REAP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 5"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        drop(child);
        let mut rx = watch(pid);
        let deadline = Instant::now() + Duration::from_secs(10);
        let e = loop {
            reap();
            if let Ok(e) = rx.try_recv() {
                break e;
            }
            assert!(Instant::now() < deadline, "child {pid} was never reaped");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(e.status, 5);
    }
}
