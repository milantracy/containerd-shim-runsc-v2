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

//! The cgroup v2 OOM watcher (`runsc/oom_v2.go`) and the cgroup helpers it
//! needs from containerd's `cgroups/v2`.
//!
//! Go starts one goroutine per container, each blocked in `read(2)` on its
//! own inotify fd (containerd's `EventChan`). Here one inotify fd watches
//! every container's `memory.events`, driven by the reactor.

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::rc::Rc;

use rustix::fs::inotify;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

use crate::events::{Event, Sender};
use crate::log::go_quote;
use crate::{debug, error, warn};

/// `unifiedMountpoint`.
const UNIFIED_MOUNTPOINT: &str = "/sys/fs/cgroup";

/// `oomStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OomStatus {
    /// `oomNotKilled`.
    NotKilled,
    /// `oomKilledPublished`.
    KilledPublished,
    /// `oomKilledUnpublished`.
    KilledUnpublished,
}

impl OomStatus {
    /// `killed()`.
    pub fn killed(self) -> bool {
        self != OomStatus::NotKilled
    }
}

/// Whether `/sys/fs/cgroup` is cgroup v2 (`cgroups.Mode() == Unified`).
pub fn is_unified() -> bool {
    match rustix::fs::statfs(UNIFIED_MOUNTPOINT) {
        Ok(s) => s.f_type == libc::CGROUP2_SUPER_MAGIC,
        Err(_) => false,
    }
}

/// `cgroupsv2.PidGroupPath`: the v2 path of a process, from the `0::` line
/// of `/proc/<pid>/cgroup`.
pub fn pid_group_path(pid: i32) -> Result<String, String> {
    let p = format!("/proc/{pid}/cgroup");
    let data = std::fs::read_to_string(&p)
        .map_err(|e| format!("open {p}: {}", crate::errdefs::go_errno_text(&e)))?;
    for line in data.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(ctrl), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if ctrl.is_empty() {
            return Ok(path.to_string());
        }
    }
    Err(format!("cgroup path not found for pid {pid}"))
}

/// `cgroupsv2.VerifyGroupPath`, as `Load` does.
pub fn verify_group_path(g: &str) -> Result<(), String> {
    if !g.starts_with('/') {
        return Err("invalid group path: invalid argument".to_string());
    }
    Ok(())
}

/// The counters of `memory.events` (`cgroupsv2.Event`).
#[derive(Clone, Copy, Debug, Default)]
struct MemEvents {
    low: u64,
    high: u64,
    max: u64,
    oom: u64,
    oom_kill: u64,
}

fn read_mem_events(group: &str) -> std::io::Result<MemEvents> {
    let data = std::fs::read_to_string(format!("{UNIFIED_MOUNTPOINT}{group}/memory.events"))?;
    let mut e = MemEvents::default();
    for line in data.lines() {
        let mut f = line.split_whitespace();
        let (Some(k), Some(v), None) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(v) = v.parse::<u64>() else { continue };
        match k {
            "low" => e.low = v,
            "high" => e.high = v,
            "max" => e.max = v,
            "oom" => e.oom = v,
            "oom_kill" => e.oom_kill = v,
            _ => {}
        }
    }
    Ok(e)
}

/// The error of `readOOMKill`, and whether it means the cgroup is gone.
struct StatErr {
    msg: String,
    gone: bool,
}

/// `parseOOMKill`.
fn parse_oom_kill(data: &str, name: &str) -> Result<u64, String> {
    for line in data.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 2 || fields.first() != Some(&"oom_kill") {
            continue;
        }
        let v = fields.get(1).copied().unwrap_or_default();
        return parse_go_uint(v).map_err(|e| format!("parse oom_kill in {name}: {e}"));
    }
    Err(format!("no oom_kill entry in {name}"))
}

/// `strconv.ParseUint(s, 10, 64)` with its error text.
fn parse_go_uint(s: &str) -> Result<u64, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "strconv.ParseUint: parsing {}: invalid syntax",
            go_quote(s)
        ));
    }
    s.parse::<u64>().map_err(|_| {
        format!(
            "strconv.ParseUint: parsing {}: value out of range",
            go_quote(s)
        )
    })
}

/// `readOOMKill`.
fn read_oom_kill(group: &str) -> Result<u64, StatErr> {
    let name = format!("{UNIFIED_MOUNTPOINT}{group}/memory.events");
    match std::fs::read_to_string(&name) {
        Ok(d) => parse_oom_kill(&d, &name).map_err(|msg| StatErr { msg, gone: false }),
        Err(e) => {
            let gone =
                e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENODEV);
            Err(StatErr {
                msg: format!("open {name}: {}", crate::errdefs::go_errno_text(&e)),
                gone,
            })
        }
    }
}

struct Entry {
    path: String,
    base: u64,
    parent_path: String,
    parent_base: u64,
}

#[derive(Default)]
struct State {
    cgroups: HashMap<String, Entry>,
    last_oom: HashMap<String, u64>,
    watches: HashMap<i32, String>,
}

/// `watcherV2`.
pub struct Watcher {
    inotify: Option<Rc<AsyncFd<OwnedFd>>>,
    state: RefCell<State>,
    events: Sender,
}

impl Watcher {
    /// Creates the watcher and starts its event loop.
    pub fn new(events: Sender) -> Rc<Watcher> {
        let fd = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)
            .ok()
            // SAFETY: an OwnedFd is a valid open fd that keeps its number
            // for as long as the AsyncFd owns it.
            .and_then(|fd| unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }.ok())
            .map(Rc::new);
        if fd.is_none() {
            error!("cgroups: inotify init failed, no longer reporting OOM events");
        }
        let w = Rc::new(Watcher {
            inotify: fd,
            state: RefCell::new(State::default()),
            events,
        });
        if let Some(fd) = w.inotify.clone() {
            let w2 = Rc::downgrade(&w);
            tokio::task::spawn_local(async move {
                let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
                loop {
                    let Ok(mut g) = fd.readable().await else {
                        return;
                    };
                    let mut hits: Vec<(i32, bool)> = Vec::new();
                    let mut rd = inotify::Reader::new(g.get_inner(), &mut buf);
                    loop {
                        match rd.next() {
                            Ok(e) => hits
                                .push((e.wd(), e.events().contains(inotify::ReadFlags::IGNORED))),
                            Err(rustix::io::Errno::AGAIN) => break,
                            Err(rustix::io::Errno::INTR) => continue,
                            Err(_) => break,
                        }
                    }
                    g.clear_ready();
                    let Some(w) = w2.upgrade() else { return };
                    for (wd, ignored) in hits {
                        w.on_event(wd, ignored).await;
                    }
                }
            });
        }
        w
    }

    async fn on_event(&self, wd: i32, ignored: bool) {
        let id = if ignored {
            self.state.borrow_mut().watches.remove(&wd)
        } else {
            self.state.borrow().watches.get(&wd).cloned()
        };
        let Some(id) = id else { return };
        if ignored {
            return;
        }
        let path = match self.state.borrow().cgroups.get(&id) {
            Some(e) => e.path.clone(),
            None => return,
        };
        let Ok(ev) = read_mem_events(&path) else {
            return;
        };
        debug!(
            "Received OOM event, id: {}, event: {{Low:{} High:{} Max:{} OOM:{} OOMKill:{}}}",
            go_quote(&id),
            ev.low,
            ev.high,
            ev.max,
            ev.oom,
            ev.oom_kill
        );
        let publish = {
            let mut st = self.state.borrow_mut();
            match st.last_oom.get_mut(&id) {
                Some(last) if ev.oom_kill > *last => {
                    *last = ev.oom_kill;
                    true
                }
                _ => false,
            }
        };
        if publish {
            self.events
                .send(Event::Oom(shim_protos::events::TaskOom {
                    container_id: id,
                }))
                .await;
        }
    }

    /// `add`: records the base counts and starts watching.
    pub fn add(&self, id: &str, path: &str, pod_parent: bool) {
        let mut entry = Entry {
            path: path.to_string(),
            base: 0,
            parent_path: String::new(),
            parent_base: 0,
        };
        match read_oom_kill(path) {
            Ok(b) => entry.base = b,
            Err(e) => crate::log::log(
                crate::log::Level::Error,
                &[("error", &e.msg)],
                format_args!(
                    "Failed to read OOM kill count for {}; earlier kills in the pod may be attributed to this container, id: {}",
                    go_quote(path),
                    go_quote(id)
                ),
            ),
        }
        let parent = parent_dir(path);
        if !pod_parent {
            debug!(
                "Parent cgroup {} is not the pod cgroup; cannot fall back to it once {} is removed, id: {}",
                go_quote(&parent),
                go_quote(path),
                go_quote(id)
            );
        } else {
            match read_oom_kill(&parent) {
                Ok(b) => {
                    entry.parent_path = parent;
                    entry.parent_base = b;
                }
                Err(e) => crate::log::log(
                    crate::log::Level::Error,
                    &[("error", &e.msg)],
                    format_args!(
                        "Failed to read pod cgroup {}; cannot fall back to it once {} is removed, id: {}",
                        go_quote(&parent),
                        go_quote(path),
                        go_quote(id)
                    ),
                ),
            }
        }
        let base = entry.base;
        {
            let mut st = self.state.borrow_mut();
            st.cgroups.insert(id.to_string(), entry);
            st.last_oom.insert(id.to_string(), base);
        }
        let Some(fd) = &self.inotify else { return };
        let file = format!("{UNIFIED_MOUNTPOINT}{path}/memory.events");
        match inotify::add_watch(fd.get_ref(), file.as_str(), inotify::WatchFlags::MODIFY) {
            Ok(wd) => {
                self.state.borrow_mut().watches.insert(wd, id.to_string());
            }
            Err(e) => {
                let msg = crate::errdefs::errno_text(e.raw_os_error());
                debug!("Error listening for OOM, id: {}: {msg}", go_quote(id));
                crate::log::log(
                    crate::log::Level::Warn,
                    &[("error", &msg)],
                    format_args!("error from eventChan"),
                );
            }
        }
    }

    /// `isOOM`: checks, at exit, whether the container was OOM killed, and
    /// forgets it.
    pub fn is_oom(&self, id: &str) -> OomStatus {
        let (entry, last) = {
            let mut st = self.state.borrow_mut();
            let e = st.cgroups.remove(id);
            let last = st.last_oom.remove(id).unwrap_or(0);
            st.watches.retain(|_, v| v != id);
            (e, last)
        };
        let Some(entry) = entry else {
            return OomStatus::NotKilled;
        };
        match count_oom_kills(id, &entry) {
            Some(k) if k > last => OomStatus::KilledUnpublished,
            Some(k) if k > entry.base => OomStatus::KilledPublished,
            _ if last > entry.base => OomStatus::KilledPublished,
            _ => OomStatus::NotKilled,
        }
    }
}

/// `countOOMKills`.
fn count_oom_kills(id: &str, e: &Entry) -> Option<u64> {
    match read_oom_kill(&e.path) {
        Ok(k) => Some(k),
        Err(err) if !err.gone => {
            crate::log::log(
                crate::log::Level::Warn,
                &[("error", &err.msg)],
                format_args!(
                    "Failed to read OOM kill count for OOM check, id: {}",
                    go_quote(id)
                ),
            );
            None
        }
        Err(err) => {
            if e.parent_path.is_empty() {
                crate::log::log(
                    crate::log::Level::Warn,
                    &[("error", &err.msg)],
                    format_args!(
                        "Cgroup is gone and no pod cgroup to fall back to for OOM check, id: {}",
                        go_quote(id)
                    ),
                );
                return None;
            }
            match read_oom_kill(&e.parent_path) {
                Ok(pk) if pk > e.parent_base => Some(e.base + (pk - e.parent_base)),
                Ok(_) => Some(e.base),
                Err(perr) => {
                    crate::log::log(
                        crate::log::Level::Warn,
                        &[("error", &perr.msg)],
                        format_args!(
                            "Failed to read pod cgroup {} OOM kill count for OOM check, id: {}",
                            go_quote(&e.parent_path),
                            go_quote(id)
                        ),
                    );
                    None
                }
            }
        }
    }
}

/// `filepath.Dir` for a cgroup path.
fn parent_dir(p: &str) -> String {
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => t.get(..i).unwrap_or("/").to_string(),
        None => ".".to_string(),
    }
}

#[allow(dead_code)]
fn _log_unused() {
    warn!("");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_oom_kill_like_go() {
        let n = "/sys/fs/cgroup/x/memory.events";
        assert_eq!(
            parse_oom_kill("low 0\nhigh 0\nmax 1\noom 1\noom_kill 3\n", n).unwrap(),
            3
        );
        assert_eq!(
            parse_oom_kill("low 0\n", n).unwrap_err(),
            format!("no oom_kill entry in {n}")
        );
        assert_eq!(
            parse_oom_kill("oom_kill x\n", n).unwrap_err(),
            format!("parse oom_kill in {n}: strconv.ParseUint: parsing \"x\": invalid syntax")
        );
        // A malformed line is skipped, as Go's len(fields) != 2 check does.
        assert_eq!(parse_oom_kill("oom_kill 1 2\noom_kill 4\n", n).unwrap(), 4);
    }

    #[test]
    fn dir() {
        assert_eq!(parent_dir("/kubepods/pod1/c1"), "/kubepods/pod1");
        assert_eq!(parent_dir("/c1"), "/");
    }
}
