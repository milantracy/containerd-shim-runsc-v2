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

//! Rootfs mounting for the runsc shim: a port of containerd v2.1.5
//! `core/mount` for Linux (`Mount.Mount`, `Unmount`, `UnmountAll`).
//!
//! All functions block; call them from a blocking thread pool.
//!
//! Beyond Go (design decision D8), the mount target is opened with
//! `O_PATH | O_NOFOLLOW | O_DIRECTORY` and mounted through
//! `/proc/self/fd/N`, and unmounts go through an `O_PATH` fd of the parent
//! directory with `UMOUNT_NOFOLLOW`, so a symlink swapped in at the target
//! cannot redirect the operation. Error texts still name the original
//! paths, as Go's do.

#![deny(unsafe_op_in_unsafe_fn)]

mod error;
mod gopath;
mod losetup;
mod mount_linux;
mod mountinfo;
mod options;
mod target;
mod unmount;

/// Entry points for the fuzz targets; not for other use.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    /// Parses mountinfo, keeping every mount; returns how many parsed.
    pub fn parse_mountinfo(data: &[u8]) -> Result<usize, String> {
        crate::mountinfo::parse_mountinfo(data, |_| true)
            .map(|v| v.len())
            .map_err(|e| e.to_string())
    }
}

use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub use error::{Error, errno_string, go_quote};
pub use unmount::{unmount, unmount_all};

/// containerd `mount.Mount`: a serialized mount syscall.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mount {
    /// The filesystem type (`overlay`, `bind`, `fuse3.x`, ...).
    pub mount_type: String,
    /// The source path or device.
    pub source: String,
    /// An optional subdirectory of the mount root to mount on.
    pub target: String,
    /// fstab-style mount options.
    pub options: Vec<String>,
}

impl Mount {
    /// Go `(*Mount).Mount`: mounts onto `target` joined (symlink-scoped)
    /// with `self.target`.
    pub fn mount(&self, target: &Path) -> Result<(), Error> {
        let root = target.as_os_str().as_bytes();
        let joined = gopath::root_path(root, self.target.as_bytes()).map_err(|e| {
            // Go assigns RootPath's "" result to `target` before formatting,
            // so its message names the root as ""; name the real one.
            Error::wrap(
                format!(
                    "failed to join path {} with root {}",
                    go_quote(self.target.as_bytes()),
                    go_quote(root)
                ),
                e,
            )
        })?;
        mount_linux::mount(self, &joined)
    }

    /// Go `(*Mount).ReadOnly`: whether the options contain `ro`.
    pub fn read_only(&self) -> bool {
        self.options.iter().any(|o| o == "ro")
    }

    /// What Go's `%v` prints for `&mount.Mount{...}`:
    /// `&{Type Source Target [opt1 opt2]}`.
    pub fn go_display(&self) -> String {
        format!(
            "&{{{} {} {} {}}}",
            self.mount_type,
            self.source,
            self.target,
            error::go_string_slice(&self.options)
        )
    }
}

impl fmt::Display for Mount {
    /// Same as [`Mount::go_display`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.go_display())
    }
}

/// Go `mount.All`: mounts each mount onto `target` in order.
pub fn mount_all(mounts: &[Mount], target: &Path) -> Result<(), Error> {
    for m in mounts {
        m.mount(target)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A temporary directory removed on drop (no dev-deps allowed).
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "rootfs-mount-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).ok();
            TempDir(p)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn is_root() -> bool {
        rustix::process::geteuid().is_root()
    }

    #[test]
    fn go_display() {
        let m = Mount {
            mount_type: "overlay".into(),
            source: "overlay".into(),
            target: String::new(),
            options: vec![
                "workdir=/w".into(),
                "upperdir=/u".into(),
                "lowerdir=/l1:/l2".into(),
            ],
        };
        assert_eq!(
            m.go_display(),
            "&{overlay overlay  [workdir=/w upperdir=/u lowerdir=/l1:/l2]}"
        );
        assert_eq!(m.to_string(), m.go_display());
        assert_eq!(Mount::default().go_display(), "&{   []}");
        let m = Mount {
            mount_type: "bind".into(),
            source: "/a b".into(),
            target: "t".into(),
            options: vec!["rbind".into()],
        };
        assert_eq!(m.go_display(), "&{bind /a b t [rbind]}");
        // How the shim formats it.
        let err = Error::from_errno(rustix::io::Errno::NOENT);
        assert_eq!(
            format!("failed to mount rootfs component {m}: {err}"),
            "failed to mount rootfs component &{bind /a b t [rbind]}: no such file or directory"
        );
    }

    #[test]
    fn read_only() {
        let mut m = Mount::default();
        assert!(!m.read_only());
        m.options = vec!["rw".into(), "ro".into()];
        assert!(m.read_only());
    }

    #[test]
    fn root_path_error_text() {
        let td = TempDir::new("rp");
        std::os::unix::fs::symlink("l", td.path().join("l")).ok();
        let m = Mount {
            mount_type: "bind".into(),
            source: "/".into(),
            target: "l".into(),
            options: vec![],
        };
        let e = m.mount(td.path()).err();
        let want = format!(
            "failed to join path \"l\" with root {:?}: too many links",
            td.path().display().to_string()
        );
        assert_eq!(e.map(|e| e.to_string()).as_deref(), Some(want.as_str()));
    }
}
