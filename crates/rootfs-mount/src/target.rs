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

//! Symlink-safe handles on mount targets (design decision D8).
//!
//! The parent directory is opened once (`O_PATH | O_DIRECTORY`, following
//! symlinks in it as Go does), and the last component is opened from it
//! with `O_PATH | O_NOFOLLOW | O_DIRECTORY` each time an operation needs
//! the target. Reopening matters: `/proc/self/fd/N` of an fd taken before
//! a mount still names the covered directory, so the remount and
//! propagation calls that follow a mount need a fresh fd that sees the new
//! mount on top.

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

const TARGET_FLAGS: OFlags = OFlags::PATH
    .union(OFlags::NOFOLLOW)
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const PARENT_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// Splits `path` into (parent, last name) when its last component is a
/// normal name; `None` for "/", "..", "" and the like.
pub(crate) fn split_last(path: &[u8]) -> Option<(&Path, &OsStr)> {
    let p = Path::new(OsStr::from_bytes(path));
    match p.components().next_back() {
        Some(Component::Normal(name)) => {
            let parent = p.parent().filter(|p| !p.as_os_str().is_empty());
            Some((parent.unwrap_or(Path::new(".")), name))
        }
        _ => None,
    }
}

/// `/proc/self/fd/<fd>`.
pub(crate) fn fd_path(fd: &OwnedFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// A mount target resolved without following a symlink at its last
/// component.
pub(crate) struct MountTarget<'a> {
    path: &'a [u8],
    parent: Option<(OwnedFd, &'a OsStr)>,
}

impl<'a> MountTarget<'a> {
    pub(crate) fn new(path: &'a [u8]) -> Self {
        MountTarget { path, parent: None }
    }

    /// Opens the target as it is now (seeing any mount on top of it).
    pub(crate) fn open(&mut self) -> Result<OwnedFd, Errno> {
        if self.parent.is_none()
            && let Some((parent, name)) = split_last(self.path)
        {
            let pfd = rustix::fs::open(parent, PARENT_FLAGS, Mode::empty())?;
            self.parent = Some((pfd, name));
        }
        match &self.parent {
            Some((pfd, name)) => rustix::fs::openat(pfd, *name, TARGET_FLAGS, Mode::empty()),
            None => rustix::fs::open(OsStr::from_bytes(self.path), TARGET_FLAGS, Mode::empty()),
        }
    }
}

/// An unmount target: the parent opened `O_PATH`, the last component
/// unmounted with `UMOUNT_NOFOLLOW` through `/proc/self/fd/<parent>/name`.
pub(crate) struct UnmountTarget {
    parent: Option<(OwnedFd, OsString)>,
}

impl UnmountTarget {
    /// Opens the parent of `path`. `Err(ENOENT)` if the parent does not
    /// exist. Other open errors fall back to plain path operations, so
    /// that the errors are the ones Go's path-based calls give.
    pub(crate) fn new(path: &[u8]) -> Result<Self, Errno> {
        let Some((parent, name)) = split_last(path) else {
            return Ok(UnmountTarget { parent: None });
        };
        match rustix::fs::open(parent, PARENT_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(UnmountTarget {
                parent: Some((fd, name.to_os_string())),
            }),
            Err(Errno::NOENT) => Err(Errno::NOENT),
            Err(_) => Ok(UnmountTarget { parent: None }),
        }
    }

    /// Go `os.Stat(path)` existence check (follows symlinks, as Go does).
    pub(crate) fn exists(&self, path: &[u8]) -> bool {
        let r = match &self.parent {
            Some((pfd, name)) => {
                rustix::fs::statat(pfd, name.as_os_str(), rustix::fs::AtFlags::empty())
            }
            None => rustix::fs::stat(OsStr::from_bytes(path)),
        };
        !matches!(r, Err(Errno::NOENT))
    }

    /// The path to pass to umount2 and whether to add `UMOUNT_NOFOLLOW`.
    pub(crate) fn umount_path(&self, path: &[u8]) -> (Vec<u8>, bool) {
        match &self.parent {
            Some((pfd, name)) => {
                let mut p = fd_path(pfd).into_bytes();
                p.push(b'/');
                p.extend_from_slice(name.as_bytes());
                (p, true)
            }
            None => (path.to_vec(), false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    #[test]
    fn split() {
        let s =
            |p: &str| split_last(p.as_bytes()).map(|(a, b)| (a.to_path_buf(), b.to_os_string()));
        assert_eq!(s("/a/b"), Some(("/a".into(), "b".into())));
        assert_eq!(s("/a/b/"), Some(("/a".into(), "b".into())));
        assert_eq!(s("b"), Some((".".into(), "b".into())));
        assert_eq!(s("/b"), Some(("/".into(), "b".into())));
        assert_eq!(s("/"), None);
        assert_eq!(s("/a/.."), None);
        assert_eq!(s(""), None);
    }

    #[test]
    fn open_refuses_symlink_and_missing() {
        let td = TempDir::new("target");
        let dir = td.path().join("d");
        std::fs::create_dir(&dir).ok();
        std::os::unix::fs::symlink(&dir, td.path().join("link")).ok();
        std::fs::write(td.path().join("f"), b"").ok();

        let b = |p: &Path| p.as_os_str().as_bytes().to_vec();
        let d = b(&dir);
        assert!(MountTarget::new(&d).open().is_ok());
        let l = b(&td.path().join("link"));
        assert_eq!(MountTarget::new(&l).open().err(), Some(Errno::NOTDIR));
        let f = b(&td.path().join("f"));
        assert_eq!(MountTarget::new(&f).open().err(), Some(Errno::NOTDIR));
        let m = b(&td.path().join("missing"));
        assert_eq!(MountTarget::new(&m).open().err(), Some(Errno::NOENT));
        let m = b(&td.path().join("missing/x"));
        assert_eq!(MountTarget::new(&m).open().err(), Some(Errno::NOENT));
        assert_eq!(MountTarget::new(b"").open().err(), Some(Errno::NOENT));
        assert!(MountTarget::new(b"/").open().is_ok());

        // A symlink in the parent is followed (as in Go).
        let via = b(&td.path().join("link/.."));
        assert!(MountTarget::new(&via).open().is_ok());
    }

    #[test]
    fn unmount_target() {
        let td = TempDir::new("utarget");
        let p = td.path().join("x");
        let pb = p.as_os_str().as_bytes();
        let t = UnmountTarget::new(pb).ok();
        assert!(t.as_ref().is_some_and(|t| !t.exists(pb)));
        std::fs::create_dir(&p).ok();
        assert!(t.as_ref().is_some_and(|t| t.exists(pb)));
        let (up, nofollow) = t.map(|t| t.umount_path(pb)).unwrap_or_default();
        assert!(nofollow);
        assert!(up.starts_with(b"/proc/self/fd/") && up.ends_with(b"/x"));
        let missing = td.path().join("no/x");
        assert_eq!(
            UnmountTarget::new(missing.as_os_str().as_bytes()).err(),
            Some(Errno::NOENT)
        );
    }
}
