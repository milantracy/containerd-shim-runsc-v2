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

//! Port of `cleanup.go`: a cross-process rootfs-cleanup lease with one
//! in-flight operation per key.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::fs::{FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;

use crate::gostr::{self, path_bytes};
use crate::{Ctx, Error, sha256};

/// Go's lease retry ticker.
const LEASE_RETRY: Duration = Duration::from_millis(10);

/// `CleanupLockPath`: `<root>/.shim-rootfs-cleanup/<hex(sha256(id))>`. This
/// is outside the container state that `runsc delete` removes.
pub fn cleanup_lock_path(root: &Path, id: &str) -> PathBuf {
    let name = sha256::hex(&sha256::sha256(id.as_bytes()));
    gostr::bytes_path(gostr::join(&[
        path_bytes(root),
        b".shim-rootfs-cleanup",
        name.as_bytes(),
    ]))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Outcome<E> {
    result: Result<(), E>,
    /// The lease owner was canceled before `f` started.
    retry: bool,
}

struct Call<E> {
    done: Mutex<Option<Outcome<E>>>,
    cv: Condvar,
}

impl<E: Clone> Call<E> {
    /// `select { case <-call.done: ... case <-ctx.Done(): ... }`. `None`
    /// means the context ended first.
    fn wait(&self, ctx: &Ctx) -> Option<(Result<(), E>, bool)> {
        let mut g = lock(&self.done);
        loop {
            if let Some(o) = g.as_ref() {
                return Some((o.result.clone(), o.retry));
            }
            if ctx.cause().is_some() {
                return None;
            }
            g = match ctx.slice(None) {
                None => self
                    .cv
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some(d) => {
                    self.cv
                        .wait_timeout(g, d)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

type Pending<E> = Arc<Mutex<HashMap<PathBuf, Arc<Call<E>>>>>;

/// `Cleanup`: bounds waits while sharing one in-flight operation per key.
///
/// The key is the lease file path (from [`cleanup_lock_path`]). Within one
/// `Cleanup`, concurrent callers with the same key join one worker thread.
/// Across instances and processes, the worker holds an exclusive `flock` on
/// the lease file while `f` runs, so operations never overlap.
///
/// The worker is a dedicated thread, as Go uses a goroutine: a caller whose
/// deadline passes returns, while a wedged `f` (an unmount stuck on FUSE)
/// keeps its thread and keeps later callers of the same key joined to it
/// rather than starting another blocked worker.
///
/// `E` is the caller's error type. Lease and context errors are converted
/// with `From<Error>`; joiners receive a clone of the owner's result.
pub struct Cleanup<E = Error> {
    pending: Pending<E>,
    #[cfg(test)]
    joins: std::sync::atomic::AtomicUsize,
}

impl<E> Default for Cleanup<E> {
    fn default() -> Self {
        Cleanup {
            pending: Arc::default(),
            #[cfg(test)]
            joins: Default::default(),
        }
    }
}

impl<E> Cleanup<E>
where
    E: From<Error> + Clone + Send + 'static,
{
    /// An empty `Cleanup`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `Cleanup.Run` with `context.WithDeadline(ctx, deadline)`.
    pub fn run<F>(&self, deadline: Instant, key: &Path, f: F) -> Result<(), E>
    where
        F: FnOnce() -> Result<(), E> + Send + 'static,
    {
        self.run_ctx(&Ctx::with_deadline(deadline), key, f)
    }

    /// `Cleanup.Run(ctx, key, fn)`.
    ///
    /// Semantics, as in Go:
    /// - If no operation for `key` is in flight, starts a worker that takes
    ///   the lease under *this caller's* `ctx` and then runs `f`. Otherwise
    ///   joins the in-flight one; this caller's `f` is then not run.
    /// - Returns the worker's result, or this caller's context cause if that
    ///   ends first (the worker keeps running).
    /// - If the worker's owner context ended before `f` started, joiners
    ///   retry: one of them starts a fresh worker under its own context.
    /// - Once the lease is taken, `f` runs even if the context ends (unlike
    ///   Go). The lease file is removed after `f` returns, if it is still
    ///   the locked inode.
    pub fn run_ctx<F>(&self, ctx: &Ctx, key: &Path, f: F) -> Result<(), E>
    where
        F: FnOnce() -> Result<(), E> + Send + 'static,
    {
        let mut f = Some(f);
        loop {
            if let Some(e) = ctx.cause() {
                return Err(e.into());
            }
            let call = {
                let mut pending = lock(&self.pending);
                match pending.get(key) {
                    Some(call) => {
                        #[cfg(test)]
                        self.joins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Arc::clone(call)
                    }
                    None => {
                        let Some(func) = f.take() else {
                            // Only reachable if our own worker asked for a
                            // retry, which implies our context has ended.
                            return Err(ctx
                                .cause()
                                .unwrap_or_else(|| Error::new("cleanup retry without a function"))
                                .into());
                        };
                        let call = Arc::new(Call {
                            done: Mutex::new(None),
                            cv: Condvar::new(),
                        });
                        pending.insert(key.to_path_buf(), Arc::clone(&call));
                        let worker = Worker {
                            pending: Arc::clone(&self.pending),
                            call: Arc::clone(&call),
                            key: key.to_path_buf(),
                            ctx: ctx.clone(),
                        };
                        let spawned = std::thread::Builder::new()
                            .name("shim-cleanup".into())
                            .spawn(move || worker.run(func));
                        if let Err(e) = spawned {
                            pending.remove(key);
                            return Err(
                                Error::new(format!("failed to start cleanup worker: {e}")).into()
                            );
                        }
                        call
                    }
                }
            };
            match call.wait(ctx) {
                Some((_, true)) => continue,
                Some((result, false)) => return result,
                None => {
                    return Err(ctx
                        .cause()
                        .unwrap_or_else(|| Error::new("context done"))
                        .into());
                }
            }
        }
    }
}

struct Worker<E> {
    pending: Pending<E>,
    call: Arc<Call<E>>,
    key: PathBuf,
    ctx: Ctx,
}

impl<E: From<Error>> Worker<E> {
    fn run<F: FnOnce() -> Result<(), E>>(self, f: F) {
        let mut started = false;
        let result = run_locked_cleanup(&self.ctx, &self.key, || {
            started = true;
            // A panic would otherwise leave every joiner waiting forever.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .unwrap_or_else(|_| Err(Error::new("cleanup function panicked").into()))
        });
        let retry = !started && self.ctx.cause().is_some();
        let mut pending = lock(&self.pending);
        *lock(&self.call.done) = Some(Outcome { result, retry });
        if pending
            .get(&self.key)
            .is_some_and(|c| Arc::ptr_eq(c, &self.call))
        {
            pending.remove(&self.key);
        }
        self.call.cv.notify_all();
        drop(pending);
    }
}

/// Retries a syscall on `EINTR`, as Go's `os` package does.
fn retry_eintr<T>(mut f: impl FnMut() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
    loop {
        match f() {
            Err(Errno::INTR) => continue,
            r => return r,
        }
    }
}

/// `os.MkdirAll(path, perm)`, including its error texts.
pub(crate) fn mkdir_all(path: &[u8], perm: u32) -> Result<(), Error> {
    match rustix::fs::stat(path) {
        Ok(st) if FileType::from_raw_mode(st.st_mode).is_dir() => return Ok(()),
        Ok(_) => return Err(Error::path("mkdir", path, Errno::NOTDIR)),
        Err(_) => {}
    }
    let mut i = path.len();
    while i > 0 && path.get(i - 1) == Some(&b'/') {
        i -= 1;
    }
    let mut j = i;
    while j > 0 && path.get(j - 1) != Some(&b'/') {
        j -= 1;
    }
    if j > 1
        && let Some(parent) = path.get(..j - 1)
    {
        mkdir_all(parent, perm)?;
    }
    if let Err(e) = retry_eintr(|| rustix::fs::mkdir(path, Mode::from_raw_mode(perm))) {
        if let Ok(st) = rustix::fs::lstat(path)
            && FileType::from_raw_mode(st.st_mode).is_dir()
        {
            return Ok(());
        }
        return Err(Error::path("mkdir", path, e));
    }
    Ok(())
}

/// Unlinks the lease file on drop if it is still the inode we locked, then
/// closes (and so unlocks) it. Waiters blocked on an unlinked inode re-open
/// and verify the current lock.
struct Lease<'a> {
    path: &'a [u8],
    dev: u64,
    ino: u64,
    _fd: OwnedFd,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Ok(st) = rustix::fs::lstat(self.path)
            && same_file(&st, self.dev, self.ino)
            // os.Remove: unlink, else rmdir; errors are ignored.
            && rustix::fs::unlink(self.path).is_err()
        {
            let _ = rustix::fs::rmdir(self.path);
        }
    }
}

fn same_file(st: &rustix::fs::Stat, dev: u64, ino: u64) -> bool {
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let (d, i) = (st.st_dev as u64, st.st_ino as u64);
    d == dev && i == ino
}

fn run_locked_cleanup<E: From<Error>>(
    ctx: &Ctx,
    path: &Path,
    f: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let path = path_bytes(path);
    mkdir_all(&gostr::dir(path), 0o700)?;
    loop {
        if let Some(e) = ctx.cause() {
            return Err(e.into());
        }
        let fd = retry_eintr(|| {
            rustix::fs::open(
                path,
                OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
        })
        .map_err(|e| Error::path("open", path, e))?;
        loop {
            match rustix::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(Errno::WOULDBLOCK | Errno::INTR) => {}
                Err(e) => return Err(Error::errno(e).into()),
            }
            ctx.sleep(LEASE_RETRY)?;
        }
        let owned = rustix::fs::fstat(&fd).map_err(|e| Error::path("stat", path, e))?;
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        let (dev, ino) = (owned.st_dev as u64, owned.st_ino as u64);
        match rustix::fs::lstat(path) {
            Ok(cur) if same_file(&cur, dev, ino) => {}
            // Someone removed or replaced the file after we opened it.
            _ => continue,
        }
        let _lease = Lease {
            path,
            dev,
            ino,
            _fd: fd,
        };
        // Once the lease is ours, run `f` even if the context has just
        // ended. Go checks the context again here and, in that window,
        // returns without cleaning up. The caller is not held: `run_ctx`
        // returns at its own deadline while this worker finishes.
        return f();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use crate::{CancelToken, ErrorKind};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsFd;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicI32, Ordering};

    const LEASE_ENV: &str = "TEARDOWN_TEST_CLEANUP_LEASE";

    fn open_plain(path: &Path) -> OwnedFd {
        rustix::fs::open(
            path,
            OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .unwrap()
    }

    /// Re-exec target for the cross-process test (Go's `init` hook). A no-op
    /// unless the environment variable is set.
    #[test]
    fn cleanup_lease_helper() {
        let Some(path) = std::env::var_os(LEASE_ENV) else {
            return;
        };
        let fd = open_plain(Path::new(&path));
        rustix::fs::flock(&fd, FlockOperation::LockExclusive).unwrap();
        let mut out = std::io::stdout();
        out.write_all(b"locked\n").unwrap();
        out.flush().unwrap();
        let mut release = [0u8; 1];
        let _ = std::io::stdin().read(&mut release);
        std::process::exit(0);
    }

    #[test]
    fn lease_coordinates_separate_processes() {
        let dir = TempDir::new();
        let path = cleanup_lock_path(dir.path(), "same-container");
        mkdir_all(&gostr::dir(path_bytes(&path)), 0o700).unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cleanup::tests::cleanup_lease_helper",
                "--nocapture",
                "-q",
            ])
            .env(LEASE_ENV, &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = BufReader::new(owner.stdout.take().unwrap());
        let mut line = String::new();
        // libtest may print its own lines first; wait for ours.
        while line != "locked\n" {
            line.clear();
            assert!(
                ready.read_line(&mut line).unwrap() > 0,
                "lease owner exited"
            );
        }
        for _ in 0..2 {
            let cleanup: Cleanup = Cleanup::new();
            let err = cleanup
                .run(Instant::now() + Duration::from_millis(50), &path, || {
                    Err(Error::new("another process still owns cleanup"))
                })
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::DeadlineExceeded, "{err}");
            assert_eq!(err.to_string(), "context deadline exceeded");
        }
        owner.stdin.take().unwrap().write_all(b"R").unwrap();
        assert!(owner.wait().unwrap().success());
        let cleanup: Cleanup = Cleanup::new();
        cleanup
            .run(Instant::now() + Duration::from_secs(5), &path, || Ok(()))
            .unwrap();
        assert_eq!(
            rustix::fs::lstat(&path).unwrap_err(),
            Errno::NOENT,
            "lock file left"
        );
    }

    #[test]
    fn rejects_symlink_lease() {
        let dir = TempDir::new();
        let target = dir.path().join("target");
        let path = dir.path().join("lock");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let cleanup: Cleanup = Cleanup::new();
        let err = cleanup
            .run_ctx(&Ctx::background(), &path, || Ok(()))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
        assert_eq!(
            err.to_string(),
            format!("open {}: too many levels of symbolic links", path.display())
        );
    }

    #[test]
    fn fresh_instances_remain_serialized() {
        let dir = TempDir::new();
        let path = cleanup_lock_path(dir.path(), "same-container");
        let active = Arc::new(AtomicI32::new(0));
        let deadline = Instant::now() + Duration::from_secs(5);
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (path, active) = (path.clone(), Arc::clone(&active));
                std::thread::spawn(move || {
                    let cleanup: Cleanup = Cleanup::new();
                    cleanup.run(deadline, &path, move || {
                        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        let r = if count != 1 {
                            Err(Error::new(format!("{count} cleanup operations overlap")))
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                            Ok(())
                        };
                        active.fetch_sub(1, Ordering::SeqCst);
                        r
                    })
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
    }

    #[test]
    fn canceled_lease_owner_does_not_cancel_joiner() {
        let dir = TempDir::new();
        let path = cleanup_lock_path(dir.path(), "same-container");
        mkdir_all(&gostr::dir(path_bytes(&path)), 0o700).unwrap();
        let held = open_plain(&path);
        rustix::fs::flock(&held, FlockOperation::LockExclusive).unwrap();

        let cleanup: Arc<Cleanup> = Arc::new(Cleanup::new());
        let cancel_first = CancelToken::new();
        let first = {
            let (cleanup, path) = (Arc::clone(&cleanup), path.clone());
            let ctx = Ctx::background().cancel_token(cancel_first.clone());
            std::thread::spawn(move || {
                cleanup.run_ctx(&ctx, &path, || {
                    Err(Error::new("canceled owner must not unmount"))
                })
            })
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while !lock(&cleanup.pending).contains_key(&path) {
            assert!(Instant::now() < deadline, "first cleanup did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let calls = Arc::new(AtomicI32::new(0));
        let second = {
            let (cleanup, path, calls) = (Arc::clone(&cleanup), path.clone(), Arc::clone(&calls));
            std::thread::spawn(move || {
                cleanup.run(Instant::now() + Duration::from_secs(2), &path, move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while cleanup.joins.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "second caller did not join cleanup"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        cancel_first.cancel();
        let err = first.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Canceled, "{err}");
        rustix::fs::flock(held.as_fd(), FlockOperation::Unlock).unwrap();
        second
            .join()
            .unwrap()
            .expect("healthy joiner inherited first caller's failure");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn joiners_share_one_result() {
        let dir = TempDir::new();
        let path = cleanup_lock_path(dir.path(), "x");
        let cleanup: Arc<Cleanup> = Arc::new(Cleanup::new());
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let owner = {
            let (cleanup, path) = (Arc::clone(&cleanup), path.clone());
            std::thread::spawn(move || {
                cleanup.run(Instant::now() + Duration::from_secs(5), &path, move || {
                    let _ = rx.recv();
                    Err(Error::new("umount failed"))
                })
            })
        };
        while !lock(&cleanup.pending).contains_key(&path) {
            std::thread::sleep(Duration::from_millis(1));
        }
        // A joiner whose deadline passes returns while the worker runs on.
        let err = cleanup
            .run(Instant::now() + Duration::from_millis(30), &path, || Ok(()))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DeadlineExceeded);
        let joiner = {
            let (cleanup, path) = (Arc::clone(&cleanup), path.clone());
            std::thread::spawn(move || {
                cleanup.run(Instant::now() + Duration::from_secs(5), &path, || Ok(()))
            })
        };
        while cleanup.joins.load(Ordering::SeqCst) < 2 {
            std::thread::sleep(Duration::from_millis(1));
        }
        tx.send(()).unwrap();
        assert_eq!(
            owner.join().unwrap().unwrap_err().to_string(),
            "umount failed"
        );
        assert_eq!(
            joiner.join().unwrap().unwrap_err().to_string(),
            "umount failed"
        );
        assert!(rustix::fs::lstat(&path).is_err());
    }

    #[test]
    fn lock_path_format() {
        let p = cleanup_lock_path(Path::new("/run/x/"), "abc");
        assert_eq!(
            p,
            Path::new(
                "/run/x/.shim-rootfs-cleanup/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            )
        );
    }

    #[test]
    fn mkdir_all_errors() {
        let dir = TempDir::new();
        let file = dir.path().join("f");
        std::fs::write(&file, b"").unwrap();
        let err = mkdir_all(path_bytes(&file.join("sub")), 0o700).unwrap_err();
        // As Go: the parent's MkdirAll reports the non-directory component.
        assert_eq!(
            err.to_string(),
            format!("mkdir {}: not a directory", file.display())
        );
        let err = mkdir_all(path_bytes(&file), 0o700).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("mkdir {}: not a directory", file.display())
        );
    }
}
