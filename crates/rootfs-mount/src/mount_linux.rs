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

//! `(*Mount).mount`, `mountAt`, `mountWithHelper` and
//! `getUnprivilegedMountFlags` from `core/mount/mount_linux.go`.

use std::ffi::{CString, OsStr};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use rustix::io::Errno;
use rustix::mount::MountFlags;

use crate::Mount;
use crate::error::{Error, errno_string, go_quote, go_string_slice, io_errno, signal_string};
use crate::losetup::{self, LoopParams};
use crate::mountinfo;
use crate::options::*;
use crate::target::{MountTarget, fd_path};

const ALLOWED_HELPER_BINARIES: [&str; 2] = ["mount.fuse", "mount.fuse3"];

/// Propagation types.
const PTYPES: u64 = MS_SHARED | MS_PRIVATE | MS_SLAVE | MS_UNBINDABLE;

fn pagesize() -> usize {
    rustix::param::page_size()
}

/// `mount(2)` as Go's `unix.Mount` does it: empty data is passed as NULL,
/// a NUL byte in any argument is EINVAL.
fn sys_mount(
    source: &[u8],
    target: &str,
    fstype: &[u8],
    flags: u64,
    data: &str,
) -> Result<(), Errno> {
    let flags = u32::try_from(flags).map_err(|_| Errno::INVAL)?;
    let data_c = if data.is_empty() {
        None
    } else {
        Some(CString::new(data).map_err(|_| Errno::INVAL)?)
    };
    rustix::mount::mount(
        source,
        target,
        fstype,
        MountFlags::from_bits_retain(flags),
        data_c.as_deref(),
    )
}

/// The error text of Go's `mountAt`.
fn mount_error(
    source: &[u8],
    target: &[u8],
    fstype: &str,
    flags: u64,
    data: &str,
    e: Errno,
) -> Error {
    Error::with_errno(
        format!(
            "mount source: {}, target: {}, fstype: {fstype}, flags: {flags}, data: {}, err: {}",
            go_quote(source),
            go_quote(target),
            go_quote(data.as_bytes()),
            errno_string(e)
        ),
        Some(e),
    )
}

/// Go `mountAt`, with the target given as an open fd (`fd_target`) and
/// its original path (`target`, for the error text).
fn mount_at(
    chdir: &str,
    source: &[u8],
    target: &[u8],
    fd_target: &str,
    fstype: &str,
    flags: u64,
    data: &str,
) -> Result<(), Error> {
    if chdir.is_empty() {
        return sys_mount(source, fd_target, fstype.as_bytes(), flags, data)
            .map_err(|e| mount_error(source, target, fstype, flags, data, e));
    }

    // Change directory in a thread of its own that has unshared its fs
    // attributes, so the cwd of the rest of the process is untouched. The
    // thread ends right after the mount.
    std::thread::scope(|s| {
        let h = std::thread::Builder::new()
            .name("rootfs-mountat".into())
            .spawn_scoped(s, || -> Result<(), Error> {
                // SAFETY: CLONE_FS only unshares cwd, root and umask of this
                // thread; it does not unshare the fd table, so the fds this
                // thread uses (the target fd) stay valid, and no other
                // thread observes the change.
                unsafe { rustix::thread::unshare_unsafe(rustix::thread::UnshareFlags::FS) }
                    .map_err(Error::from_errno)?;
                rustix::process::chdir(chdir).map_err(Error::from_errno)?;
                sys_mount(source, fd_target, fstype.as_bytes(), flags, data)
                    .map_err(|e| mount_error(source, target, fstype, flags, data, e))
            });
        match h {
            Ok(h) => h
                .join()
                .unwrap_or_else(|_| Err(Error::msg("mount thread panicked"))),
            Err(e) => Err(Error::with_errno(
                format!("failed to start mount thread: {e}"),
                Errno::from_io_error(&e),
            )),
        }
    })
}

/// moby/sys/userns `RunningInUserNS`.
fn running_in_user_ns() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| match std::fs::read("/proc/self/uid_map") {
        Ok(data) => uid_map_in_user_ns(&data),
        Err(_) => false,
    })
}

/// `bufio.ReadLine` of the first line, then `uidMapInUserNS`.
fn uid_map_in_user_ns(data: &[u8]) -> bool {
    if data.is_empty() {
        // ReadLine returns io.EOF: Go reports "not in a user namespace".
        return false;
    }
    let line = data.split(|&b| b == b'\n').next().unwrap_or(&[]);
    if line.is_empty() {
        return true;
    }
    let text = String::from_utf8_lossy(line);
    let nums: Vec<Option<i64>> = text
        .split_whitespace()
        .take(3)
        .map(|s| s.parse().ok())
        .collect();
    match nums.as_slice() {
        [Some(a), Some(b), Some(c)] => !(*a == 0 && *b == 0 && *c == 4294967295),
        _ => false,
    }
}

/// Go `getUnprivilegedMountFlags`: the locked mount flags of the mount
/// holding `fd`, which a remount in a user namespace must keep.
fn get_unprivileged_mount_flags(fd: &std::os::fd::OwnedFd) -> Result<u64, Errno> {
    let st = rustix::fs::fstatfs(fd)?;
    #[allow(clippy::unnecessary_cast)]
    Ok(locked_flags_from_statfs(st.f_flags as u64))
}

/// Maps `statfs` `ST_*` flags to the `MS_*` flags the kernel locks
/// (fs/namespace.c `MNT_LOCK_*`). The Go code tests the statfs flags against
/// the `MS_*` values directly and, in the version ported, ranges over the
/// list's indices, so it keeps only `f_flags & 7` and loses `noexec` and the
/// atime flags; `ST_RELATIME` (4096) also differs from `MS_RELATIME`.
fn locked_flags_from_statfs(f: u64) -> u64 {
    const ST_TO_MS: [(u64, u64); 7] = [
        (libc::ST_RDONLY, MS_RDONLY),
        (libc::ST_NOSUID, MS_NOSUID),
        (libc::ST_NODEV, MS_NODEV),
        (libc::ST_NOEXEC, MS_NOEXEC),
        (libc::ST_NOATIME, MS_NOATIME),
        (libc::ST_NODIRATIME, MS_NODIRATIME),
        (libc::ST_RELATIME, MS_RELATIME),
    ];
    ST_TO_MS
        .iter()
        .filter(|(st, _)| f & st != 0)
        .fold(0, |acc, (_, ms)| acc | ms)
}

/// Go `(*Mount).mount` for an already-joined target path.
pub(crate) fn mount(m: &Mount, target: &[u8]) -> Result<(), Error> {
    for helper in ALLOWED_HELPER_BINARIES {
        let prefix = format!("{}.", helper.trim_start_matches("mount."));
        if m.mount_type.starts_with(&prefix) {
            return mount_with_helper(m, helper, &prefix, target);
        }
    }

    let mut options = m.options.clone();
    let mut opt = parse_mount_options(&options);
    // Only remapping both UIDs and GIDs is supported (as in Go).
    if !opt.uidmap.is_empty() && !opt.gidmap.is_empty() {
        // Validate the mappings as Go's GetUsernsFD does first, so bad
        // options give Go's errors.
        parse_id_mapping_list(&opt.uidmap)?;
        parse_id_mapping_list(&opt.gidmap)?;
        return Err(Error::with_errno(
            "idmapped mounts (uidmap=/gidmap= options) are not supported",
            Some(Errno::NOTSUP),
        ));
    }

    // Avoid hitting the one-page limit of the mount data buffer.
    let mut chdir = String::new();
    if m.mount_type == "overlay" && options_size(&options) >= pagesize().saturating_sub(512) {
        (chdir, options) = compact_lowerdir_option(&options);
        opt = parse_mount_options(&options);
    }

    // Keep propagation changes out of the other calls.
    let oflags = opt.flags & !PTYPES;

    let mut loop_params = LoopParams::default();
    let mut data = std::mem::take(&mut opt.data);
    if opt.losetup {
        loop_params.readonly = oflags & MS_RDONLY == MS_RDONLY;
        loop_params.autoclear = true;
        (loop_params.direct, data) = has_direct_io(data);
    }

    let data = data.join(",");
    if data.len() > pagesize() {
        return Err(Error::msg("mount options is too long"));
    }

    let mut tgt = MountTarget::new(target);

    // A remount with changed data needs the mount call (moby/moby#34077).
    if opt.flags & MS_REMOUNT == 0 || !data.is_empty() {
        let mut source = m.source.as_bytes().to_vec();
        // Held until the end of this block; with autoclear, closing it after
        // the mount lets the kernel free the device on unmount.
        let mut _loop_dev = None;
        if opt.losetup {
            let dev = losetup::setup_loop(&m.source, loop_params)?;
            source = dev.name.as_bytes().to_vec();
            _loop_dev = Some(dev);
        }
        let fd = tgt
            .open()
            .map_err(|e| mount_error(&source, target, &m.mount_type, oflags, &data, e))?;
        mount_at(
            &chdir,
            &source,
            target,
            &fd_path(&fd),
            &m.mount_type,
            oflags,
            &data,
        )?;
    }

    if opt.flags & PTYPES != 0 {
        const PFLAGS: u64 = PTYPES | MS_REC | MS_SILENT;
        let fd = tgt.open().map_err(Error::from_errno)?;
        sys_mount(b"", &fd_path(&fd), b"", opt.flags & PFLAGS, "").map_err(Error::from_errno)?;
    }

    const BROFLAGS: u64 = MS_BIND | MS_RDONLY;
    if oflags & BROFLAGS == BROFLAGS {
        let fd = tgt.open().map_err(Error::from_errno)?;
        // Preserve the CL_UNPRIVILEGED locked flags of the bind mount when
        // remounting it read-only inside a user namespace.
        let unpriv = if running_in_user_ns() {
            get_unprivileged_mount_flags(&fd).map_err(Error::from_errno)?
        } else {
            0
        };
        sys_mount(b"", &fd_path(&fd), b"", oflags | unpriv | MS_REMOUNT, "")
            .map_err(Error::from_errno)?;
    }
    Ok(())
}

/// Why a helper run failed.
struct HelperFailure {
    output: Vec<u8>,
    text: String,
    echild: bool,
}

/// Go `exec.Command(helper, args...).CombinedOutput()`.
fn run_combined(helper: &str, args: &[Vec<u8>]) -> Result<(), HelperFailure> {
    let fail = |text: String, echild: bool| HelperFailure {
        output: Vec::new(),
        text,
        echild,
    };
    let (mut reader, writer) = std::io::pipe().map_err(|e| fail(format!("pipe: {e}"), false))?;
    let writer2 = writer
        .try_clone()
        .map_err(|e| fail(format!("pipe: {e}"), false))?;
    let mut cmd = Command::new(helper);
    cmd.args(args.iter().map(|a| OsStr::from_bytes(a)))
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(writer2);
    let spawned = cmd.spawn();
    // Drop our copies of the write end so the read below sees EOF.
    drop(cmd);
    let mut child = spawned.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            fail(
                format!(
                    "exec: {}: executable file not found in $PATH",
                    go_quote(helper.as_bytes())
                ),
                false,
            )
        } else {
            fail(
                format!("fork/exec {helper}: {}", errno_string(io_errno(&e))),
                false,
            )
        }
    })?;
    let mut output = Vec::new();
    let _ = reader.read_to_end(&mut output);
    match child.wait() {
        Err(e) => Err(HelperFailure {
            output,
            echild: e.raw_os_error() == Some(libc::ECHILD),
            text: format!("wait: {}", errno_string(io_errno(&e))),
        }),
        Ok(st) if st.success() => Ok(()),
        Ok(st) => {
            let mut text = if let Some(code) = st.code() {
                format!("exit status {code}")
            } else if let Some(sig) = st.signal() {
                format!("signal: {}", signal_string(sig))
            } else {
                format!("{st}")
            };
            if st.core_dumped() {
                text.push_str(" (core dumped)");
            }
            Err(HelperFailure {
                output,
                text,
                echild: false,
            })
        }
    }
}

/// Go `(*Mount).mountWithHelper`. The helper gets the target path, not an
/// fd path: it resolves the path itself.
fn mount_with_helper(m: &Mount, helper: &str, prefix: &str, target: &[u8]) -> Result<(), Error> {
    let mut args: Vec<Vec<u8>> = vec![m.source.as_bytes().to_vec(), target.to_vec()];
    for o in &m.options {
        args.push(b"-o".to_vec());
        args.push(o.as_bytes().to_vec());
    }
    args.push(b"-t".to_vec());
    args.push(
        m.mount_type
            .strip_prefix(prefix)
            .unwrap_or(&m.mount_type)
            .as_bytes()
            .to_vec(),
    );
    let args_text: Vec<String> = args
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let args_text = go_string_slice(&args_text);

    let before = mountinfo::lookup(target)?;

    // The wait may fail with ECHILD when the shim's reaper collects the
    // child first; retry, undoing a mount that may have happened.
    const RETRIES_ON_ECHILD: u32 = 10;
    for _ in 0..RETRIES_ON_ECHILD {
        match run_combined(helper, &args) {
            Ok(()) => return Ok(()),
            Err(f) if !f.echild => {
                return Err(Error::msg(format!(
                    "mount helper [{helper} {args_text}] failed: {}: {}",
                    go_quote(&f.output),
                    f.text
                )));
            }
            Err(_) => {
                let after = mountinfo::lookup(target)?;
                if after.id != before.id {
                    let _ = crate::unmount::unmount_once(target, 0);
                }
            }
        }
    }
    Err(Error::msg(format!(
        "mount helper [{helper} {args_text}] failed with ECHILD (retried {RETRIES_ON_ECHILD} times)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TempDir, is_root};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn mnt(t: &str, src: &str, opts: &[&str]) -> Mount {
        Mount {
            mount_type: t.into(),
            source: src.into(),
            target: String::new(),
            options: opts.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn uid_map_parse() {
        assert!(!uid_map_in_user_ns(b"         0          0 4294967295\n"));
        assert!(uid_map_in_user_ns(b"         0       1000          1\n"));
        assert!(uid_map_in_user_ns(b"\n"));
        assert!(!uid_map_in_user_ns(b""));
        assert!(!uid_map_in_user_ns(b"garbage"));
    }

    #[test]
    fn mount_error_text() {
        let e = mount_error(
            b"overlay",
            b"/r/rootfs",
            "overlay",
            0,
            "lowerdir=/a",
            Errno::NOENT,
        );
        assert_eq!(
            e.to_string(),
            "mount source: \"overlay\", target: \"/r/rootfs\", fstype: overlay, flags: 0, data: \"lowerdir=/a\", err: no such file or directory"
        );
        assert_eq!(e.errno(), Some(Errno::NOENT));
    }

    #[test]
    fn missing_target_is_enoent_mount_error() {
        let td = TempDir::new("mnt-enoent");
        let t = td.path().join("nope");
        let m = mnt("overlay", "overlay", &["lowerdir=/a", "nosuid"]);
        let e = m.mount(&t).err();
        let want = format!(
            "mount source: \"overlay\", target: {}, fstype: overlay, flags: 2, data: \"lowerdir=/a\", err: no such file or directory",
            go_quote(t.as_os_str().as_bytes())
        );
        assert_eq!(e.as_ref().map(|e| e.to_string()), Some(want));
        assert_eq!(e.and_then(|e| e.errno()), Some(Errno::NOENT));
    }

    #[test]
    fn symlink_target_refused() {
        let td = TempDir::new("mnt-link");
        std::fs::create_dir(td.path().join("d")).ok();
        std::os::unix::fs::symlink(td.path().join("d"), td.path().join("l")).ok();
        let m = mnt("tmpfs", "tmpfs", &[]);
        let e = m.mount(&td.path().join("l")).err();
        assert_eq!(e.and_then(|e| e.errno()), Some(Errno::NOTDIR));
    }

    #[test]
    fn options_too_long() {
        let big = "x".repeat(pagesize() + 1);
        let m = mnt("tmpfs", "tmpfs", &[&big]);
        let e = m.mount(Path::new("/nonexistent")).err();
        assert_eq!(
            e.map(|e| e.to_string()).as_deref(),
            Some("mount options is too long")
        );
    }

    #[test]
    fn nul_in_data_is_einval() {
        let td = TempDir::new("mnt-nul");
        let m = mnt("tmpfs", "tmpfs", &["a\0b"]);
        let e = m.mount(td.path()).err();
        assert_eq!(e.as_ref().and_then(|e| e.errno()), Some(Errno::INVAL));
        assert!(e.is_some_and(|e| {
            e.to_string()
                .ends_with("data: \"a\\x00b\", err: invalid argument")
        }));
    }

    #[test]
    fn idmap_not_supported() {
        let m = mnt("bind", "/", &["uidmap=0:1000:1", "gidmap=0:1000:1"]);
        let e = m.mount(Path::new("/nonexistent")).err();
        assert_eq!(e.and_then(|e| e.errno()), Some(Errno::NOTSUP));
        let m = mnt("bind", "/", &["uidmap=0:1000", "gidmap=0:1000:1"]);
        let e = m.mount(Path::new("/nonexistent")).err();
        assert_eq!(
            e.map(|e| e.to_string()).as_deref(),
            Some("user namespace mappings require the format `container-id:host-id:size`")
        );
    }

    #[test]
    fn remount_only_does_nothing_without_data() {
        // Go makes no syscall for "remount" without data or other flags.
        let m = mnt("none", "none", &["remount"]);
        assert!(m.mount(Path::new("/nonexistent")).is_ok());
    }

    #[test]
    fn helper_not_found() {
        let r = run_combined("rootfs-mount-no-such-helper", &[b"a".to_vec()]);
        assert_eq!(
            r.err().map(|f| f.text).as_deref(),
            Some("exec: \"rootfs-mount-no-such-helper\": executable file not found in $PATH")
        );
    }

    #[test]
    fn helper_lookup_error() {
        let m = mnt("fuse3.fuse-overlayfs", "overlay", &["lowerdir=/a"]);
        let e = m.mount(Path::new("/nonexistent-rootfs-mount-helper")).err();
        assert_eq!(
            e.map(|e| e.to_string()).as_deref(),
            Some("lstat /nonexistent-rootfs-mount-helper: no such file or directory")
        );
    }

    #[test]
    fn helper_exit_status() {
        let r = run_combined(
            "sh",
            &[b"-c".to_vec(), b"echo out; echo err >&2; exit 3".to_vec()],
        );
        let f = r.err();
        assert_eq!(f.as_ref().map(|f| f.text.as_str()), Some("exit status 3"));
        assert_eq!(f.map(|f| f.output), Some(b"out\nerr\n".to_vec()));
        assert!(run_combined("true", &[]).is_ok());
    }

    #[test]
    fn root_bind_ro_and_unmount_all() {
        if !is_root() {
            eprintln!("skipping root_bind_ro_and_unmount_all: needs root");
            return;
        }
        let td = TempDir::new("mnt-root");
        let src = td.path().join("src");
        let dst = td.path().join("dst");
        std::fs::create_dir(&src).ok();
        std::fs::create_dir(&dst).ok();
        std::fs::write(src.join("f"), b"x").ok();
        let m = mnt("bind", &src.to_string_lossy(), &["rbind", "ro"]);
        assert_eq!(m.mount(&dst).err(), None);
        assert_eq!(std::fs::read(dst.join("f")).ok(), Some(b"x".to_vec()));
        // Read-only took effect on the new mount (not the covered dir).
        assert!(std::fs::write(dst.join("g"), b"").is_err());
        // Stack a second mount and remove both.
        assert_eq!(mnt("tmpfs", "tmpfs", &[]).mount(&dst).err(), None);
        assert_eq!(crate::unmount_all(&dst, 0).err(), None);
        assert!(!dst.join("f").exists());
        assert!(std::fs::write(dst.join("g"), b"").is_ok());
    }

    #[test]
    fn locked_flags_map_statfs_bits() {
        assert_eq!(locked_flags_from_statfs(0), 0);
        let st = libc::ST_RDONLY | libc::ST_NOEXEC | libc::ST_RELATIME;
        assert_eq!(
            locked_flags_from_statfs(st),
            MS_RDONLY | MS_NOEXEC | MS_RELATIME
        );
        let all = libc::ST_RDONLY
            | libc::ST_NOSUID
            | libc::ST_NODEV
            | libc::ST_NOEXEC
            | libc::ST_NOATIME
            | libc::ST_NODIRATIME
            | libc::ST_RELATIME
            | libc::ST_SYNCHRONOUS;
        assert_eq!(
            locked_flags_from_statfs(all),
            MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME | MS_NODIRATIME | MS_RELATIME
        );
    }

    #[test]
    fn root_overlay_compaction() {
        if !is_root() {
            eprintln!("skipping root_overlay_compaction: needs root");
            return;
        }
        let td = TempDir::new("mnt-ovl");
        // A long common prefix, so 40 lowerdirs exceed a page of options
        // but their compacted, relative form ("0/fs:1/fs:...") does not.
        let snaps = td.path().join("z".repeat(100)).join("snapshots");
        let mut lowers = Vec::new();
        for i in 0..40 {
            let d = snaps.join(i.to_string()).join("fs");
            std::fs::create_dir_all(&d).ok();
            lowers.push(d.to_string_lossy().into_owned());
        }
        std::fs::write(Path::new(&lowers[0]).join("top"), b"1").ok();
        let up = td.path().join("up");
        let work = td.path().join("work");
        let merged = td.path().join("merged");
        for d in [&up, &work, &merged] {
            std::fs::create_dir_all(d).ok();
        }
        let opts = vec![
            format!("workdir={}", work.display()),
            format!("upperdir={}", up.display()),
            format!("lowerdir={}", lowers.join(":")),
        ];
        assert!(options_size(&opts) >= pagesize() - 512);
        let m = Mount {
            mount_type: "overlay".into(),
            source: "overlay".into(),
            target: String::new(),
            options: opts,
        };
        let cwd = std::env::current_dir().ok();
        assert_eq!(m.mount(&merged).err(), None);
        assert_eq!(std::env::current_dir().ok(), cwd);
        assert!(merged.join("top").exists());
        assert_eq!(crate::unmount_all(&merged, 0).err(), None);
        assert!(!merged.join("top").exists());
    }
}
