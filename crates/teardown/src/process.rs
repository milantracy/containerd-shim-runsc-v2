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

//! Port of the process half of `fuse.go` (`FindGoferPID`,
//! `IsProcessDeadOrZombie`, `WaitForProcessExit`) and of `monitorGofer` in
//! `proc/fuse.go`.
//!
//! # Driving the gofer monitor
//!
//! Go runs `monitorGofer` as a goroutine that polls. There are two ways to
//! do the same here:
//!
//! 1. **Blocking**: run [`monitor_gofer`] on a blocking-pool thread, and call
//!    [`ExitSignal::set`] when the container's `runsc wait` returns (Go's
//!    `waitBlock` closing). Every wait in the monitor wakes on the signal
//!    immediately. The thread lives as long as the gofer, so this costs one
//!    parked thread per monitored container.
//! 2. **Event loop**: the same steps with no thread:
//!    - up to [`GOFER_PID_LOOKUP_ATTEMPTS`] calls to [`find_gofer_pid`]
//!      (small local files; fine on a blocking pool or inline), with a
//!      [`GOFER_PID_LOOKUP_INTERVAL`] sleep after each miss, raced against
//!      the container's exit;
//!    - [`open_pidfd`] on the gofer and await the fd becoming readable
//!      (`AsyncFd`), which happens when the whole thread group has exited.
//!      `ESRCH` from `open_pidfd` means it is already gone. **Also** tick
//!      every [`PROCESS_EXIT_POLL_INTERVAL`] and call [`process_gone`]: Go
//!      treats a zombie thread-group leader (main thread exited, other
//!      threads alive) as dead, and a pidfd does not report that state, so
//!      the poll cannot be dropped without changing behavior. The pidfd
//!      only makes the common case faster and immune to PID reuse after it
//!      is opened;
//!    - then sleep [`GOFER_DEATH_GRACE`], call the caller's `abortFuse` (on
//!      the blocking pool: it writes to fusectl), sleep [`FUSE_ABORT_GRACE`],
//!      and `KillAll`, each step skipped once the container has exited.

use std::os::fd::OwnedFd;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::Pid;

use crate::fuse::read_file;
use crate::gostr::{self, path_bytes};
use crate::{Error, ErrorKind, HostPaths, json, log};

/// Attempts at finding the gofer PID before giving up.
pub const GOFER_PID_LOOKUP_ATTEMPTS: u32 = 30;
/// Wait after each failed gofer PID lookup.
pub const GOFER_PID_LOOKUP_INTERVAL: Duration = Duration::from_millis(100);
/// `WaitForProcessExit` poll interval.
pub const PROCESS_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Grace period for the container to exit on its own after its gofer died.
pub const GOFER_DEATH_GRACE: Duration = Duration::from_secs(2);
/// Grace period for the container to exit after the FUSE abort.
pub const FUSE_ABORT_GRACE: Duration = Duration::from_secs(1);

const ERR_PROCESS_WAIT_STOPPED: &str = "process wait stopped by caller";

#[derive(Clone, Copy)]
struct Timings {
    lookup_interval: Duration,
    poll: Duration,
    death_grace: Duration,
    abort_grace: Duration,
}

const GO_TIMINGS: Timings = Timings {
    lookup_interval: GOFER_PID_LOOKUP_INTERVAL,
    poll: PROCESS_EXIT_POLL_INTERVAL,
    death_grace: GOFER_DEATH_GRACE,
    abort_grace: FUSE_ABORT_GRACE,
};

/// A one-shot "closed channel" (Go's `waitBlock` / `stopCh`): set once, and
/// every wait returns immediately from then on.
#[derive(Debug, Default)]
pub struct ExitSignal {
    set: Mutex<bool>,
    cv: Condvar,
}

impl ExitSignal {
    /// An unset signal.
    pub fn new() -> Self {
        Self::default()
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, bool> {
        self.set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets the signal and wakes all waiters. Does not block beyond a short
    /// mutex hold, so it may be called from an event loop.
    pub fn set(&self) {
        *self.guard() = true;
        self.cv.notify_all();
    }

    /// Whether the signal is set (`select { case <-ch: default: }`).
    pub fn is_set(&self) -> bool {
        *self.guard()
    }

    /// Waits up to `d`; returns true if the signal is (or becomes) set.
    pub fn wait_timeout(&self, d: Duration) -> bool {
        self.wait_until(Instant::now() + d)
    }

    /// Waits until `deadline`; returns true if the signal is (or becomes) set.
    pub fn wait_until(&self, deadline: Instant) -> bool {
        let mut g = self.guard();
        loop {
            if *g {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

/// `readGoferPIDFromStateFile`.
fn read_gofer_pid_from_state_file(path: &[u8]) -> i64 {
    let Ok(data) = read_file(&gostr::bytes_path(path.to_vec())) else {
        return 0;
    };
    match json::gofer_pid(&data) {
        Err(e) => {
            log!(
                Debug,
                "FindGoferPID: failed to unmarshal JSON from {}: {e}",
                gostr::show(path)
            );
            0
        }
        Ok(pid) if pid > 0 => {
            log!(
                Debug,
                "FindGoferPID: found goferPid={pid} in {}",
                gostr::show(path)
            );
            pid
        }
        Ok(_) => 0,
    }
}

/// `FindGoferPID`: the gofer PID from runsc's container state file in
/// `root_dir`, or 0 if not found or on error.
///
/// `sandbox_id_of(bundle_dir)` is Go's `ReadSpec(bundleDir)` followed by
/// `specutils.SandboxID`: `Some(id)` when the spec reads and has a
/// containerd or CRI-O sandbox-id annotation, else `None`. It is called only
/// when `bundle_dir` is non-empty.
///
/// The result is Go's `int` (64-bit); a value outside the PID range simply
/// names no process, as in Go.
pub fn find_gofer_pid(
    root_dir: &str,
    bundle_dir: &str,
    container_id: &str,
    sandbox_id_of: impl FnOnce(&str) -> Option<String>,
) -> i64 {
    if root_dir.is_empty() || container_id.is_empty() {
        return 0;
    }
    let state_file = |sandbox: &str| {
        gostr::join(&[
            root_dir.as_bytes(),
            format!("{container_id}_sandbox:{sandbox}.state").as_bytes(),
        ])
    };
    // A subcontainer's state file is named after its sandbox.
    if !bundle_dir.is_empty()
        && let Some(sb) = sandbox_id_of(bundle_dir)
        && !sb.is_empty()
        && sb != container_id
    {
        let pid = read_gofer_pid_from_state_file(&state_file(&sb));
        if pid > 0 {
            return pid;
        }
    }
    // A root container is its own sandbox.
    read_gofer_pid_from_state_file(&state_file(container_id))
}

/// `kill(pid, 0)` failing with `ESRCH`. Go passes its `int` to the syscall,
/// which truncates it to `pid_t`; so do we.
fn kill0_esrch(pid: i64) -> bool {
    #[allow(clippy::cast_possible_truncation)]
    let raw = pid as i32;
    let r = match raw {
        0 => rustix::process::test_kill_current_process_group(),
        r if r > 0 => Pid::from_raw(r).map_or(Ok(()), rustix::process::test_kill_process),
        r => r
            .checked_neg()
            .and_then(Pid::from_raw)
            .map_or(Err(Errno::SRCH), rustix::process::test_kill_process_group),
    };
    r == Err(Errno::SRCH)
}

impl HostPaths {
    /// `IsProcessDeadOrZombie`: reads `<proc_root>/<pid>/status`; true if
    /// its `State:` is `Z` or `X`, or if it does not exist (`ENOENT` or
    /// `ESRCH`). Other read errors give false, unlike Go.
    pub fn is_process_dead_or_zombie(&self, pid: i64) -> bool {
        let path = gostr::join(&[
            path_bytes(&self.proc_root),
            pid.to_string().as_bytes(),
            b"status",
        ]);
        // Only a missing /proc entry means the process is gone. Go counts any
        // read error as dead, so a transient failure (EMFILE, ENOMEM, EACCES)
        // could start the gofer-death escalation; here it means "unknown",
        // and the caller polls again.
        let data = match read_file(&gostr::bytes_path(path)) {
            Ok(d) => d,
            Err(e) => return matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
        };
        for line in data.split(|&b| b == b'\n') {
            if line.starts_with(b"State:") {
                let f = gostr::fields(line);
                if let Some(state) = f.get(1) {
                    return *state == b"Z" || *state == b"X";
                }
                break;
            }
        }
        false
    }

    /// One poll of `WaitForProcessExit`: dead, zombie, missing, or
    /// `kill(pid, 0)` says `ESRCH`.
    pub fn process_gone(&self, pid: i64) -> bool {
        self.is_process_dead_or_zombie(pid) || kill0_esrch(pid)
    }

    /// `WaitForProcessExit(pid, stop)`: polls every
    /// [`PROCESS_EXIT_POLL_INTERVAL`] until the process is gone (`Ok`) or
    /// `stop` is set (an error with kind
    /// [`ErrorKind::ProcessWaitStopped`], "process wait stopped by caller").
    pub fn wait_for_process_exit(&self, pid: i64, stop: &ExitSignal) -> Result<(), Error> {
        self.wait_for_process_exit_every(pid, stop, PROCESS_EXIT_POLL_INTERVAL)
    }

    fn wait_for_process_exit_every(
        &self,
        pid: i64,
        stop: &ExitSignal,
        interval: Duration,
    ) -> Result<(), Error> {
        if self.is_process_dead_or_zombie(pid) {
            return Ok(());
        }
        let mut next = Instant::now() + interval;
        loop {
            if stop.wait_until(next) {
                return Err(Error::kind_msg(
                    ErrorKind::ProcessWaitStopped,
                    ERR_PROCESS_WAIT_STOPPED,
                ));
            }
            if self.is_process_dead_or_zombie(pid) {
                return Ok(());
            }
            if kill0_esrch(pid) {
                return Ok(());
            }
            // A time.Ticker: fixed cadence, ticks missed while busy dropped.
            next += interval;
            let now = Instant::now();
            if next <= now {
                next = now + interval;
            }
        }
    }

    /// [`monitor_gofer`] with injectable host paths.
    pub fn monitor_gofer(&self, m: GoferMonitor<'_>, exited: &ExitSignal) -> GoferMonitorOutcome {
        self.monitor_gofer_with(m, exited, GO_TIMINGS)
    }

    fn monitor_gofer_with(
        &self,
        m: GoferMonitor<'_>,
        exited: &ExitSignal,
        t: Timings,
    ) -> GoferMonitorOutcome {
        let GoferMonitor {
            root,
            bundle,
            id,
            pod_uid,
            sandbox_id_of,
            abort_fuse,
            kill_all,
        } = m;
        let qid = gostr::quote(id.as_bytes());
        let mut pid = 0;
        for _ in 0..GOFER_PID_LOOKUP_ATTEMPTS {
            pid = find_gofer_pid(root, bundle, id, sandbox_id_of);
            if pid > 0 {
                break;
            }
            if exited.wait_timeout(t.lookup_interval) {
                return GoferMonitorOutcome::ExitedBeforeGoferFound;
            }
        }
        if pid <= 0 {
            log!(
                Debug,
                "monitorGofer: gofer PID not found for container {qid}, giving up"
            );
            return GoferMonitorOutcome::GoferNotFound;
        }
        log!(
            Debug,
            "Monitoring gofer (PID={pid}) for container {qid} (pod {})",
            gostr::quote(pod_uid.as_bytes())
        );
        if let Err(e) = self.wait_for_process_exit_every(pid, exited, t.poll) {
            log!(Debug, "monitorGofer: WaitForProcessExit returned err={e}");
            return GoferMonitorOutcome::WaitStopped;
        }
        log!(
            Debug,
            "monitorGofer: gofer PID {pid} exited for container {qid}"
        );
        if exited.is_set() {
            return GoferMonitorOutcome::ContainerExited;
        }
        log!(
            Warn,
            "Gofer (PID={pid}) for container {qid} died; starting H4 wedge escalation"
        );
        if exited.wait_timeout(t.death_grace) {
            log!(
                Debug,
                "monitorGofer: Container {qid} exited naturally within 2s grace window"
            );
            return GoferMonitorOutcome::ExitedInGrace;
        }
        if exited.is_set() {
            return GoferMonitorOutcome::ExitedInGrace;
        }
        log!(
            Warn,
            "Container {qid} wedged in Kernel.Pause following gofer death (PID={pid}); aborting FUSE connections"
        );
        if let Err(e) = abort_fuse() {
            log!(
                Warn,
                "abortFuse failed during gofer death escalation for container {qid}: {e}"
            );
        }
        if exited.wait_timeout(t.abort_grace) {
            log!(
                Info,
                "Container {qid} exited after FUSE abort following gofer death"
            );
            return GoferMonitorOutcome::ExitedAfterFuseAbort;
        }
        if exited.is_set() {
            return GoferMonitorOutcome::ExitedAfterFuseAbort;
        }
        log!(
            Warn,
            "Container {qid} did not exit after FUSE abort; escalating to SIGKILL"
        );
        kill_all();
        GoferMonitorOutcome::Killed
    }
}

/// Inputs of [`monitor_gofer`]: the fields of Go's `Init` it reads, and the
/// two `Init` methods it calls.
pub struct GoferMonitor<'a> {
    /// `p.runtime.Root` (the caller skips the monitor if there is no runtime,
    /// as Go returns early on `p.runtime == nil`).
    pub root: &'a str,
    /// `p.Bundle`
    pub bundle: &'a str,
    /// `p.id`
    pub id: &'a str,
    /// `p.K8sPodUID` (only logged).
    pub pod_uid: &'a str,
    /// `ReadSpec` + `specutils.SandboxID`; see [`find_gofer_pid`]. Called on
    /// every lookup attempt, as Go re-reads the spec each time.
    pub sandbox_id_of: &'a dyn Fn(&str) -> Option<String>,
    /// `p.abortFuse()`, e.g. a call to [`crate::abort_fuse`].
    pub abort_fuse: &'a mut dyn FnMut() -> Result<(), Error>,
    /// `p.KillAll(context.Background())`.
    pub kill_all: &'a mut dyn FnMut(),
}

/// How [`monitor_gofer`] ended (Go returns nothing; this is for callers and
/// tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoferMonitorOutcome {
    /// The container exited while the gofer PID was being looked up.
    ExitedBeforeGoferFound,
    /// No gofer PID after all attempts.
    GoferNotFound,
    /// The container exited while the gofer was being watched.
    WaitStopped,
    /// The gofer died, but the container had already exited.
    ContainerExited,
    /// The container exited within [`GOFER_DEATH_GRACE`].
    ExitedInGrace,
    /// FUSE was aborted and the container then exited.
    ExitedAfterFuseAbort,
    /// FUSE was aborted, the container did not exit, `kill_all` was called.
    Killed,
}

/// `monitorGofer`: waits for the container's gofer to exit; if the container
/// does not exit within [`GOFER_DEATH_GRACE`] after that, aborts FUSE, and
/// if it still has not exited [`FUSE_ABORT_GRACE`] later, calls `kill_all`.
/// Blocks for the gofer's lifetime; `exited` (Go's `waitBlock`) stops it.
/// See the module docs for driving the same steps from an event loop.
pub fn monitor_gofer(m: GoferMonitor<'_>, exited: &ExitSignal) -> GoferMonitorOutcome {
    HostPaths::host().monitor_gofer(m, exited)
}

/// [`HostPaths::is_process_dead_or_zombie`] on the host.
pub fn is_process_dead_or_zombie(pid: i64) -> bool {
    HostPaths::host().is_process_dead_or_zombie(pid)
}

/// [`HostPaths::process_gone`] on the host.
pub fn process_gone(pid: i64) -> bool {
    HostPaths::host().process_gone(pid)
}

/// [`HostPaths::wait_for_process_exit`] on the host.
pub fn wait_for_process_exit(pid: i64, stop: &ExitSignal) -> Result<(), Error> {
    HostPaths::host().wait_for_process_exit(pid, stop)
}

/// `pidfd_open(pid, 0)`: an fd (always close-on-exec) that becomes readable
/// when the process's thread group has exited, for an event loop to await.
/// `ESRCH` means the process is already gone. Not in Go.
pub fn open_pidfd(pid: i32) -> std::io::Result<OwnedFd> {
    let pid = Pid::from_raw(pid).ok_or(std::io::Error::from_raw_os_error(libc::EINVAL))?;
    Ok(rustix::process::pidfd_open(
        pid,
        rustix::process::PidfdFlags::empty(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::process::{Child, Command};
    use std::sync::Arc;

    fn fast() -> Timings {
        Timings {
            lookup_interval: Duration::from_millis(5),
            poll: Duration::from_millis(10),
            death_grace: Duration::from_millis(100),
            abort_grace: Duration::from_millis(100),
        }
    }

    fn sleeper() -> Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    fn write_state(root: &std::path::Path, cid: &str, sid: &str, pid: i64) {
        std::fs::write(
            root.join(format!("{cid}_sandbox:{sid}.state")),
            format!(r#"{{"id":"{cid}","goferPid":{pid}}}"#),
        )
        .unwrap();
    }

    #[test]
    fn find_gofer_pid_paths() {
        let dir = TempDir::new();
        let root = dir.path().to_str().unwrap();
        assert_eq!(find_gofer_pid("", "b", "c", |_| panic!()), 0);
        assert_eq!(find_gofer_pid(root, "b", "", |_| panic!()), 0);
        assert_eq!(find_gofer_pid(root, "", "c", |_| panic!()), 0);
        write_state(dir.path(), "c", "c", 11);
        assert_eq!(find_gofer_pid(root, "", "c", |_| panic!()), 11);
        // Subcontainer: the sandbox-named file wins.
        write_state(dir.path(), "c", "sb", 22);
        assert_eq!(
            find_gofer_pid(root, "/bundle", "c", |b| {
                assert_eq!(b, "/bundle");
                Some("sb".into())
            }),
            22
        );
        // Falls back to the root-container name.
        assert_eq!(
            find_gofer_pid(root, "/bundle", "c", |_| Some("other".into())),
            11
        );
        assert_eq!(find_gofer_pid(root, "/bundle", "c", |_| None), 11);
        // Malformed or non-positive values count as not found.
        std::fs::write(dir.path().join("d_sandbox:d.state"), "{\"goferPid\":").unwrap();
        assert_eq!(find_gofer_pid(root, "", "d", |_| None), 0);
        write_state(dir.path(), "e", "e", -3);
        assert_eq!(find_gofer_pid(root, "", "e", |_| None), 0);
    }

    #[test]
    fn dead_or_zombie() {
        let dir = TempDir::new();
        let p = HostPaths {
            proc_root: dir.path().to_path_buf(),
            ..HostPaths::host()
        };
        let put = |pid: i64, body: &[u8]| {
            let d = dir.path().join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("status"), body).unwrap();
        };
        put(1, b"Name:\tx (y) z\nState:\tS (sleeping)\n");
        put(2, b"Name:\t)) Z (\nState:\tZ (zombie)\n");
        put(3, b"State:\tX (dead)");
        put(4, b"State:\n");
        put(5, b"\xff\xfe\nState:\t\xffZ\n");
        put(6, b"nothing\n");
        put(7, b"");
        assert!(!p.is_process_dead_or_zombie(1));
        assert!(p.is_process_dead_or_zombie(2));
        assert!(p.is_process_dead_or_zombie(3));
        assert!(!p.is_process_dead_or_zombie(4));
        assert!(!p.is_process_dead_or_zombie(5));
        assert!(!p.is_process_dead_or_zombie(6));
        assert!(!p.is_process_dead_or_zombie(7));
        assert!(p.is_process_dead_or_zombie(8)); // no such entry
        // Unreadable for another reason (here EISDIR): not known to be dead.
        std::fs::create_dir_all(dir.path().join("9").join("status")).unwrap();
        assert!(!p.is_process_dead_or_zombie(9));
        assert!(p.is_process_dead_or_zombie(-1));
        // The real /proc.
        assert!(!is_process_dead_or_zombie(i64::from(std::process::id())));
        assert!(is_process_dead_or_zombie(0));
        assert!(is_process_dead_or_zombie(1 << 40));
    }

    #[test]
    fn wait_for_zombie_child() {
        let mut child = sleeper();
        let pid = i64::from(child.id());
        let stop = ExitSignal::new();
        assert!(!process_gone(pid));
        let fd = open_pidfd(child.id() as i32).unwrap();
        child.kill().unwrap();
        // Not reaped: a zombie, which Go's status check sees.
        HostPaths::host()
            .wait_for_process_exit_every(pid, &stop, Duration::from_millis(10))
            .unwrap();
        assert!(process_gone(pid));
        // The pidfd reports the exit too.
        let mut pfd = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        let n = rustix::event::poll(&mut pfd, None).unwrap();
        assert_eq!(n, 1);
        child.wait().unwrap();
        assert!(process_gone(pid));
        assert!(open_pidfd(0).is_err());
    }

    #[test]
    fn wait_stopped() {
        let mut child = sleeper();
        let stop = Arc::new(ExitSignal::new());
        let s2 = Arc::clone(&stop);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            s2.set();
        });
        let start = Instant::now();
        let err = wait_for_process_exit(i64::from(child.id()), &stop).unwrap_err();
        assert!(
            start.elapsed() < PROCESS_EXIT_POLL_INTERVAL,
            "stop wakes the wait at once"
        );
        assert_eq!(err.kind(), ErrorKind::ProcessWaitStopped);
        assert_eq!(err.to_string(), "process wait stopped by caller");
        t.join().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    struct Run {
        outcome: GoferMonitorOutcome,
        aborts: u32,
        kills: u32,
    }

    fn run_monitor(root: &str, exited: &ExitSignal, abort_sets_exit: bool) -> Run {
        let (mut aborts, mut kills) = (0, 0);
        let outcome = HostPaths::host().monitor_gofer_with(
            GoferMonitor {
                root,
                bundle: "",
                id: "c",
                pod_uid: "pod",
                sandbox_id_of: &|_| None,
                abort_fuse: &mut || {
                    aborts += 1;
                    if abort_sets_exit {
                        exited.set();
                    }
                    Err(Error::new("no fusectl"))
                },
                kill_all: &mut || kills += 1,
            },
            exited,
            fast(),
        );
        Run {
            outcome,
            aborts,
            kills,
        }
    }

    #[test]
    fn monitor_escalates_to_kill() {
        let dir = TempDir::new();
        let mut child = sleeper();
        write_state(dir.path(), "c", "c", i64::from(child.id()));
        child.kill().unwrap();
        let r = run_monitor(dir.path().to_str().unwrap(), &ExitSignal::new(), false);
        assert_eq!(r.outcome, GoferMonitorOutcome::Killed);
        assert_eq!((r.aborts, r.kills), (1, 1));
        child.wait().unwrap();
    }

    #[test]
    fn monitor_stops_after_fuse_abort() {
        let dir = TempDir::new();
        write_state(dir.path(), "c", "c", 1 << 40); // names no process: "dead"
        let r = run_monitor(dir.path().to_str().unwrap(), &ExitSignal::new(), true);
        assert_eq!(r.outcome, GoferMonitorOutcome::ExitedAfterFuseAbort);
        assert_eq!((r.aborts, r.kills), (1, 0));
    }

    #[test]
    fn monitor_container_exits_in_grace() {
        let dir = TempDir::new();
        write_state(dir.path(), "c", "c", 1 << 40);
        let exited = Arc::new(ExitSignal::new());
        let e2 = Arc::clone(&exited);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            e2.set();
        });
        let r = run_monitor(dir.path().to_str().unwrap(), &exited, false);
        assert_eq!(r.outcome, GoferMonitorOutcome::ExitedInGrace);
        assert_eq!((r.aborts, r.kills), (0, 0));
        t.join().unwrap();
    }

    #[test]
    fn monitor_not_found_and_stopped() {
        let dir = TempDir::new();
        let root = dir.path().to_str().unwrap();
        let r = run_monitor(root, &ExitSignal::new(), false);
        assert_eq!(r.outcome, GoferMonitorOutcome::GoferNotFound);
        let exited = ExitSignal::new();
        exited.set();
        let r = run_monitor(root, &exited, false);
        assert_eq!(r.outcome, GoferMonitorOutcome::ExitedBeforeGoferFound);
        // Live gofer, container exits: the wait is stopped.
        let mut child = sleeper();
        write_state(dir.path(), "c", "c", i64::from(child.id()));
        let r = run_monitor(root, &exited, false);
        assert_eq!(r.outcome, GoferMonitorOutcome::WaitStopped);
        child.kill().unwrap();
        // Dead gofer but the container already exited.
        child.wait().unwrap();
        write_state(dir.path(), "c", "c", 1 << 40);
        let r = run_monitor(root, &exited, false);
        assert_eq!(r.outcome, GoferMonitorOutcome::ContainerExited);
    }
}
