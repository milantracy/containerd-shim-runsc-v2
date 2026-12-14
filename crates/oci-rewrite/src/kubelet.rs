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

//! File system access for kubelet volume lookups (D8).
//!
//! Go globs `/var/lib/kubelet/pods/<uid>/volumes/*/<name>` with
//! `filepath.Glob` and then opens and `statfs`es the matched path by name.
//! Here the same glob algorithm walks the tree by fd: the kubelet pods
//! directory is opened normally (it is host configuration, and may be a
//! symlink on hosts that relocate the kubelet root), and everything below it
//! is opened with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_MAGICLINKS)`. A symlink at any level below the pods directory
//! is not a match, so the lookup behaves as if the volume did not exist.
//! Emptiness checks and `fstatfs` then use the fd of the match.

use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

use rustix::fs::{CWD, Dir, FileType, Mode, OFlags, ResolveFlags};

use crate::gostr::{self, BadPattern};
use crate::spec::RESOLVE_STRICT;
use crate::{LogLevel, Logger};

/// `unix.TMPFS_MAGIC`.
pub(crate) const TMPFS_MAGIC: i64 = 0x0102_1994;
/// `unix.EXT4_SUPER_MAGIC`.
#[cfg(test)]
pub(crate) const EXT4_SUPER_MAGIC: i64 = 0xEF53;

/// The fields of Go's `unix.Statfs_t` that are used, with Go's types.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FsStat {
    pub(crate) f_type: i64,
    pub(crate) bsize: i64,
    pub(crate) frsize: i64,
    pub(crate) blocks: u64,
}

/// What to `statfs`: a path (followed, as Go's `statfs(2)` does) or an fd
/// from the volume walk. `path` is always set, for logs and test fakes.
pub(crate) struct StatfsTarget<'a> {
    pub(crate) path: &'a [u8],
    pub(crate) fd: Option<BorrowedFd<'a>>,
}

/// `statfs` is a variable in Go so tests can fake it; same here.
pub(crate) type StatfsFn<'a> = dyn Fn(&StatfsTarget<'_>) -> std::io::Result<FsStat> + 'a;

#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
fn to_fsstat(st: &rustix::fs::StatFs) -> FsStat {
    FsStat {
        f_type: st.f_type as i64,
        bsize: st.f_bsize as i64,
        frsize: st.f_frsize as i64,
        blocks: st.f_blocks as u64,
    }
}

/// The real `statfs`/`fstatfs`.
pub(crate) fn real_statfs(t: &StatfsTarget<'_>) -> std::io::Result<FsStat> {
    let st = match t.fd {
        Some(fd) => rustix::fs::fstatfs(fd),
        None => rustix::fs::statfs(OsStr::from_bytes(t.path)),
    };
    st.map(|s| to_fsstat(&s)).map_err(std::io::Error::from)
}

/// Everything volume handling needs from the host.
pub(crate) struct Env<'a> {
    /// `kubeletPodsDir`.
    pub(crate) pods_dir: &'a [u8],
    pub(crate) statfs: &'a StatfsFn<'a>,
    pub(crate) log: Logger<'a>,
}

impl Env<'_> {
    pub(crate) fn log(&self, level: LogLevel, msg: &str) {
        (self.log)(level, msg);
    }
}

/// A match: its path as Go would print it, and an `O_PATH` fd to it.
pub(crate) struct Entry {
    pub(crate) path: Vec<u8>,
    pub(crate) fd: OwnedFd,
}

fn os(b: &[u8]) -> &OsStr {
    OsStr::from_bytes(b)
}

/// Opens `name` under `dir` as `O_PATH | O_NOFOLLOW` without following any
/// symlink; returns `None` if that fails or `name` is a symlink.
fn open_child(env: &Env<'_>, dir: BorrowedFd<'_>, name: &[u8], path: &[u8]) -> Option<OwnedFd> {
    let fd = rustix::fs::openat2(
        dir,
        os(name),
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        RESOLVE_STRICT,
    )
    .ok()?;
    let st = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(st.st_mode) == FileType::Symlink {
        env.log(
            LogLevel::Warn,
            &format!(
                "Ignoring symlink {} in kubelet volume lookup",
                gostr::quote(path)
            ),
        );
        return None;
    }
    Some(fd)
}

/// Opens a path with no glob metacharacters. Below the pods directory, no
/// symlink is followed. Returns `None` on any failure; Go's `glob` ignores
/// I/O errors.
pub(crate) fn open_literal(env: &Env<'_>, path: &[u8]) -> Option<OwnedFd> {
    let root = env.pods_dir;
    if let Some(rest) = path.strip_prefix(root)
        && (rest.is_empty() || rest.first() == Some(&b'/'))
    {
        let root_fd = rustix::fs::open(
            os(root),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let rel: &[u8] = {
            let mut r = rest;
            while r.first() == Some(&b'/') {
                r = &r[1..];
            }
            r
        };
        if rel.is_empty() {
            return Some(root_fd);
        }
        return open_child(env, root_fd.as_fd(), rel, path);
    }
    // Only reachable if the pods directory itself contains glob
    // metacharacters. Follow no symlinks at all then.
    let fd = rustix::fs::openat2(
        CWD,
        os(path),
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .ok()?;
    let st = rustix::fs::fstat(&fd).ok()?;
    (FileType::from_raw_mode(st.st_mode) != FileType::Symlink).then_some(fd)
}

/// Reopens an `O_PATH` fd as a readable directory.
fn reopen_dir(fd: BorrowedFd<'_>) -> std::io::Result<OwnedFd> {
    rustix::fs::openat2(
        fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        RESOLVE_STRICT,
    )
    .map_err(std::io::Error::from)
}

/// Reads up to `limit` names (all if `None`), skipping `.` and `..`.
/// Returns the names read and the first error, if any.
fn read_names(dir: OwnedFd, limit: Option<usize>) -> (Vec<Vec<u8>>, Option<std::io::Error>) {
    let mut names = Vec::new();
    let mut d = match Dir::new(dir) {
        Ok(d) => d,
        Err(e) => return (names, Some(e.into())),
    };
    while limit.is_none_or(|l| names.len() < l) {
        match d.read() {
            None => break,
            Some(Ok(e)) => {
                let n = e.file_name().to_bytes();
                if n != b"." && n != b".." {
                    names.push(n.to_vec());
                }
            }
            Some(Err(e)) => return (names, Some(e.into())),
        }
    }
    (names, None)
}

/// Go's `glob(dir, pattern, matches)`.
fn glob_dir(
    env: &Env<'_>,
    d: &Entry,
    pattern: &[u8],
    out: &mut Vec<Entry>,
) -> Result<(), BadPattern> {
    let Ok(dfd) = reopen_dir(d.fd.as_fd()) else {
        return Ok(()); // Not a directory, or I/O error: ignored, as in Go.
    };
    let (mut names, _) = read_names(dfd, None);
    names.sort();
    for n in names {
        if gostr::go_match(pattern, &n)? {
            let mut joined = d.path.clone();
            joined.push(b'/');
            joined.extend_from_slice(&n);
            let path = gostr::clean(&joined);
            if let Some(fd) = open_child(env, d.fd.as_fd(), &n, &path) {
                out.push(Entry { path, fd });
            }
        }
    }
    Ok(())
}

/// `filepath.cleanGlobPath` (Unix).
fn clean_glob_path(path: &[u8]) -> Vec<u8> {
    match path {
        b"" => b".".to_vec(),
        b"/" => path.to_vec(),
        _ => path[..path.len() - 1].to_vec(),
    }
}

/// `filepath.Glob`, iteratively (Go recurses once per path component after
/// the first one with a metacharacter, up to 10000 levels). Errors happen in
/// the same order as in Go.
pub(crate) fn glob(env: &Env<'_>, pattern: &[u8]) -> Result<Vec<Entry>, BadPattern> {
    const PATH_SEPARATORS_LIMIT: usize = 10000;
    let mut levels: Vec<Vec<u8>> = Vec::new();
    let mut p = pattern.to_vec();
    let base_dir = loop {
        if levels.len() == PATH_SEPARATORS_LIMIT {
            return Err(BadPattern);
        }
        gostr::go_match(&p, b"")?;
        if !gostr::has_meta(&p) {
            // Go: os.Lstat(pattern) succeeds => [pattern].
            if levels.is_empty() {
                return Ok(open_literal(env, &p)
                    .map(|fd| {
                        vec![Entry {
                            path: p.clone(),
                            fd,
                        }]
                    })
                    .unwrap_or_default());
            }
            // Unreachable: deeper levels are only entered when the directory
            // part has metacharacters.
            return Ok(Vec::new());
        }
        let (dir, file) = gostr::split(&p);
        let dir = clean_glob_path(dir);
        levels.push(file.to_vec());
        if !gostr::has_meta(&dir) {
            break dir;
        }
        if dir == p {
            return Err(BadPattern);
        }
        p = dir;
    };
    let mut current = match open_literal(env, &base_dir) {
        Some(fd) => vec![Entry { path: base_dir, fd }],
        None => Vec::new(),
    };
    for file in levels.iter().rev() {
        let mut next = Vec::new();
        for d in &current {
            glob_dir(env, d, file, &mut next)?;
        }
        current = next;
    }
    Ok(current)
}

/// `isEmptyDirEmpty`, on an fd from the walk. `fd == None` means opening the
/// path failed, which Go treats as empty (with a warning).
pub(crate) fn is_empty_dir_empty(
    env: &Env<'_>,
    fd: Option<BorrowedFd<'_>>,
    path: &[u8],
    self_filestore_prefix: &[u8],
) -> bool {
    let q = || gostr::quote(path);
    let Some(fd) = fd else {
        env.log(
            LogLevel::Warn,
            &format!(
                "failed to open {} to check if it is empty: not found or symlink",
                q()
            ),
        );
        return true;
    };
    let dfd = match reopen_dir(fd) {
        Ok(d) => d,
        Err(e) => {
            env.log(
                LogLevel::Warn,
                &format!(
                    "failed to readdirnames {} to check if it is empty: {}",
                    q(),
                    crate::error::errno_text(&e)
                ),
            );
            return true;
        }
    };
    let (names, err) = read_names(dfd, Some(2));
    if let Some(e) = err {
        env.log(
            LogLevel::Warn,
            &format!(
                "failed to readdirnames {} to check if it is empty: {}",
                q(),
                crate::error::errno_text(&e)
            ),
        );
        return true;
    }
    match names.as_slice() {
        [] => true,
        // The gVisor filestore file is the only file in the directory. This
        // means that a previous container already created a shared mount
        // for this EmptyDir. This is expected and should be considered empty.
        [only] => only.starts_with(self_filestore_prefix),
        _ => false,
    }
}
