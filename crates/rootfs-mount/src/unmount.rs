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

//! `unmount`, `Unmount` and `UnmountAll` from `core/mount/mount_unix.go`,
//! and `isFUSE` / `unmountFUSE` from `fuse_linux.go`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use rustix::io::Errno;
use rustix::mount::UnmountFlags;

use crate::error::{Error, errno_string};
use crate::target::UnmountTarget;

/// `FUSE_SUPER_MAGIC` from statfs(2).
const FUSE_SUPER_MAGIC: i64 = 0x65735546;
/// `UMOUNT_NOFOLLOW` from linux/fs.h.
const UMOUNT_NOFOLLOW: u32 = 0x8;

/// An `unmount` failure: Go compares bare errnos with `==`, so keep them
/// apart from wrapped errors.
enum UnmountErr {
    Bare(Errno),
    Other(Error),
}

impl From<UnmountErr> for Error {
    fn from(e: UnmountErr) -> Error {
        match e {
            UnmountErr::Bare(e) => Error::from_errno(e),
            UnmountErr::Other(e) => e,
        }
    }
}

/// Go `isFUSE`.
fn is_fuse(dir: &[u8]) -> bool {
    match rustix::fs::statfs(OsStr::from_bytes(dir)) {
        #[allow(clippy::unnecessary_cast)]
        Ok(st) => st.f_type as i64 == FUSE_SUPER_MAGIC,
        Err(_) => false,
    }
}

/// Go `unmountFUSE`: `fusermount3 -u`, then `fusermount -u`.
fn unmount_fuse(target: &[u8]) -> bool {
    for helper in ["fusermount3", "fusermount"] {
        let ok = Command::new(helper)
            .arg("-u")
            .arg(OsStr::from_bytes(target))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return true;
        }
    }
    false
}

/// Go `unmount`: FUSE helpers first, then umount2 with up to 50 tries
/// 50ms apart while it returns EBUSY.
fn unmount_inner(target: &[u8], ut: Option<&UnmountTarget>, flags: i32) -> Result<(), UnmountErr> {
    if is_fuse(target) && unmount_fuse(target) {
        return Ok(());
    }
    let (path, nofollow) = match ut {
        Some(ut) => ut.umount_path(target),
        None => (target.to_vec(), false),
    };
    let mut bits = flags as u32;
    if nofollow {
        bits |= UMOUNT_NOFOLLOW;
    }
    for _ in 0..50 {
        match rustix::mount::unmount(path.as_slice(), UnmountFlags::from_bits_retain(bits)) {
            Ok(()) => return Ok(()),
            Err(Errno::BUSY) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => return Err(UnmountErr::Bare(e)),
        }
    }
    Err(UnmountErr::Other(Error::with_errno(
        format!(
            "failed to unmount target {}: {}",
            String::from_utf8_lossy(target),
            errno_string(Errno::BUSY)
        ),
        Some(Errno::BUSY),
    )))
}

/// One Go `unmount(target, flags)` (used by the FUSE helper retry path).
pub(crate) fn unmount_once(target: &[u8], flags: i32) -> Result<(), Error> {
    let ut = UnmountTarget::new(target).ok();
    unmount_inner(target, ut.as_ref(), flags).map_err(Error::from)
}

/// Go `mount.Unmount`: unmounts `target` once, ignoring EINVAL (not a
/// mount point).
pub fn unmount(target: &Path, flags: i32) -> Result<(), Error> {
    let t = target.as_os_str().as_bytes();
    let ut = UnmountTarget::new(t).ok();
    match unmount_inner(t, ut.as_ref(), flags) {
        Ok(()) | Err(UnmountErr::Bare(Errno::INVAL)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Go `mount.UnmountAll`: unmounts `mount` repeatedly until umount2 says
/// it is not a mount point (EINVAL). A no-op for an empty path or a path
/// that does not exist.
pub fn unmount_all(mount: &Path, flags: i32) -> Result<(), Error> {
    let m = mount.as_os_str().as_bytes();
    if m.is_empty() {
        return Ok(());
    }
    let ut = match UnmountTarget::new(m) {
        Ok(ut) => ut,
        // The parent is missing, so os.Stat would say IsNotExist.
        Err(_) => return Ok(()),
    };
    if !ut.exists(m) {
        return Ok(());
    }
    loop {
        match unmount_inner(m, Some(&ut), flags) {
            Ok(()) => continue,
            // EINVAL: not a mount point (or bad flags, which Go squelches
            // too).
            Err(UnmountErr::Bare(Errno::INVAL)) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TempDir, is_root};

    #[test]
    fn unmount_all_noop_cases() {
        assert_eq!(unmount_all(Path::new(""), 0).err(), None);
        assert_eq!(
            unmount_all(Path::new("/nonexistent-rootfs-mount/x"), 0).err(),
            None
        );
        let td = TempDir::new("umount");
        assert_eq!(unmount_all(&td.path().join("missing"), 0).err(), None);
        // A dangling symlink: os.Stat fails with ENOENT.
        std::os::unix::fs::symlink("/nonexistent-target", td.path().join("dangling")).ok();
        assert_eq!(unmount_all(&td.path().join("dangling"), 0).err(), None);
    }

    #[test]
    fn unmount_all_not_a_mountpoint() {
        let td = TempDir::new("umount-einval");
        let d = td.path().join("d");
        std::fs::create_dir(&d).ok();
        if is_root() {
            // EINVAL (not a mount point) ends the loop.
            assert_eq!(unmount_all(&d, 0).err(), None);
            assert_eq!(unmount(&d, 0).err(), None);
        } else {
            // Without CAP_SYS_ADMIN umount2 fails with EPERM, which Go
            // returns as is.
            let e = unmount_all(&d, 0).err();
            assert_eq!(
                e.as_ref().map(|e| e.to_string()).as_deref(),
                Some("operation not permitted")
            );
            assert_eq!(e.and_then(|e| e.errno()), Some(Errno::PERM));
        }
    }

    #[test]
    fn bad_flags_are_einval_and_ignored() {
        if !is_root() {
            eprintln!("skipping bad_flags_are_einval_and_ignored: needs root");
            return;
        }
        let td = TempDir::new("umount-flags");
        // Unknown umount2 flag bits give EINVAL, which UnmountAll squelches.
        assert_eq!(unmount_all(td.path(), 0x4000_0000).err(), None);
    }

    #[test]
    fn root_symlink_not_followed() {
        if !is_root() {
            eprintln!("skipping root_symlink_not_followed: needs root");
            return;
        }
        let td = TempDir::new("umount-link");
        let d = td.path().join("d");
        std::fs::create_dir(&d).ok();
        let m = crate::Mount {
            mount_type: "tmpfs".into(),
            source: "tmpfs".into(),
            target: String::new(),
            options: vec![],
        };
        assert_eq!(m.mount(&d).err(), None);
        std::fs::write(d.join("marker"), b"").ok();
        std::os::unix::fs::symlink(&d, td.path().join("l")).ok();
        // Through the symlink: not a mount point at the link itself.
        assert_eq!(unmount_all(&td.path().join("l"), 0).err(), None);
        assert!(d.join("marker").exists());
        assert_eq!(unmount_all(&d, 0).err(), None);
        assert!(!d.join("marker").exists());
    }
}
