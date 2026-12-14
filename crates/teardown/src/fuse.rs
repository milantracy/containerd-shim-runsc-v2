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

//! Port of the FUSE half of `fuse.go` and of `abortFuse` in `proc/fuse.go`:
//! find the FUSE connections behind a container's mounts by parsing
//! mountinfo (never `stat`ing the mounts, which would hang on a wedged FUSE
//! daemon) and abort them through fusectl.

use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::gostr::{self, path_bytes};
use crate::{Error, log};

/// The fields of an OCI `specs.Mount` this crate needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpecMount {
    /// `destination`
    pub destination: String,
    /// `type`
    pub mount_type: String,
    /// `source`
    pub source: String,
    /// `options`
    pub options: Vec<String>,
}

/// The host paths this crate reads, injectable for tests. Go keeps the first
/// two as package variables; `proc_root` is a literal `/proc` there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPaths {
    /// `/proc/self/mountinfo`
    pub mountinfo: PathBuf,
    /// `/sys/fs/fuse/connections`
    pub fuse_connections_dir: PathBuf,
    /// `/proc` (for `/proc/<pid>/status`)
    pub proc_root: PathBuf,
}

impl Default for HostPaths {
    fn default() -> Self {
        Self::host()
    }
}

impl HostPaths {
    /// The real host paths.
    pub fn host() -> Self {
        HostPaths {
            mountinfo: PathBuf::from("/proc/self/mountinfo"),
            fuse_connections_dir: PathBuf::from("/sys/fs/fuse/connections"),
            proc_root: PathBuf::from("/proc"),
        }
    }
}

fn retry_eintr<T>(mut f: impl FnMut() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
    loop {
        match f() {
            Err(Errno::INTR) => continue,
            r => return r,
        }
    }
}

/// `os.ReadFile`, with Go's error texts.
pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, Error> {
    let p = path_bytes(path);
    let fd = retry_eintr(|| rustix::fs::open(p, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()))
        .map_err(|e| Error::path("open", p, e))?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = retry_eintr(|| rustix::io::read(&fd, &mut buf))
            .map_err(|e| Error::path("read", p, e))?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(buf.get(..n).unwrap_or(&[]));
    }
}

/// `parseFuseMinorsFromMountinfo`: unique FUSE minors, in first-seen order,
/// of the mounts whose (still octal-escaped) mount point `matches`.
pub(crate) fn parse_fuse_minors(content: &[u8], matches: impl Fn(&[u8]) -> bool) -> Vec<u32> {
    let mut minors = Vec::new();
    for line in gostr::scan_lines(content) {
        let fields = gostr::fields(line);
        // 6 fixed fields, optional fields, "-", fstype, source, super options.
        if fields.len() < 7 {
            continue;
        }
        let Some(sep) = fields.iter().position(|f| *f == b"-") else {
            continue;
        };
        let Some(fs_type) = fields.get(sep + 1) else {
            continue;
        };
        if *fs_type != b"fuse" && !fs_type.starts_with(b"fuse.") {
            continue;
        }
        let Some(dev) = fields.get(2) else { continue };
        let parts: Vec<&[u8]> = dev.split(|&b| b == b':').collect();
        let [_, minor] = parts.as_slice() else {
            continue;
        };
        let Some(minor) = gostr::parse_u32(minor) else {
            continue;
        };
        let Some(mount_point) = fields.get(4) else {
            continue;
        };
        // Go compares the escaped form, so a mount point with a space
        // (`\040`) never matched.
        if !matches(&gostr::unescape_octal(mount_point)) {
            continue;
        }
        if !minors.contains(&minor) {
            minors.push(minor);
        }
    }
    minors
}

/// `isMountOrSubpath`.
fn is_mount_or_subpath(source: &[u8], mount_point: &[u8]) -> bool {
    let src = gostr::clean(source);
    let mut mp = gostr::clean(mount_point);
    if src == mp {
        return true;
    }
    if mp != b"/" {
        mp.push(b'/');
    }
    src.starts_with(&mp)
}

impl HostPaths {
    fn read_mountinfo(&self) -> Option<Vec<u8>> {
        match read_file(&self.mountinfo) {
            Ok(c) => Some(c),
            Err(e) => {
                log!(Warn, "Failed to read {}: {e}", self.mountinfo.display());
                None
            }
        }
    }

    /// `FindFuseMountMinors`.
    pub fn find_fuse_mount_minors(&self, mounts: &[SpecMount]) -> Vec<u32> {
        let sources: Vec<Vec<u8>> = mounts
            .iter()
            .filter(|m| !m.source.is_empty())
            .map(|m| gostr::clean(m.source.as_bytes()))
            .collect();
        if sources.is_empty() {
            return Vec::new();
        }
        let Some(content) = self.read_mountinfo() else {
            return Vec::new();
        };
        parse_fuse_minors(&content, |mp| {
            sources.iter().any(|s| is_mount_or_subpath(s, mp))
        })
    }

    /// `FindPodCSIFuseMinors`.
    pub fn find_pod_csi_fuse_minors(&self, pod_uid: &str) -> Vec<u32> {
        if pod_uid.is_empty() {
            return Vec::new();
        }
        let Some(content) = self.read_mountinfo() else {
            return Vec::new();
        };
        let mut sub = vec![b'/'];
        sub.extend(gostr::join(&[b"pods", pod_uid.as_bytes()]));
        sub.push(b'/');
        parse_fuse_minors(&content, |mp| {
            gostr::contains(mp, &sub)
                && (gostr::contains(mp, b"kubernetes.io~csi")
                    || gostr::contains(mp, b"volume-subpaths"))
        })
    }

    /// `abortFuseConnection`.
    pub(crate) fn abort_fuse_connection(&self, minor: u32) -> Result<(), Error> {
        let dir = path_bytes(&self.fuse_connections_dir);
        if let Err(e) = rustix::fs::stat(dir) {
            let q = gostr::quote(dir);
            if e == Errno::NOENT {
                log!(Warn, "sysfs fusectl directory {q} is not mounted on host");
                return Err(Error::new(format!(
                    "sysfs fusectl directory {q} is not mounted on host"
                )));
            }
            return Err(Error::path("stat", dir, e)
                .wrap(format!("failed to stat sysfs fusectl directory {q}")));
        }
        let abort = gostr::join(&[dir, minor.to_string().as_bytes(), b"abort"]);
        let fd = match retry_eintr(|| {
            rustix::fs::open(
                abort.as_slice(),
                OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )
        }) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(Error::path("open", &abort, e)),
        };
        let wrap = || {
            format!(
                "failed to write to fuse abort file {}",
                gostr::quote(&abort)
            )
        };
        match retry_eintr(|| rustix::io::write(&fd, b"1")) {
            Ok(1) => Ok(()),
            // poll.FD.Write turns a zero-byte write into io.ErrUnexpectedEOF.
            Ok(_) => Err(
                Error::new(format!("write {}: unexpected EOF", gostr::show(&abort))).wrap(wrap()),
            ),
            Err(e) => Err(Error::path("write", &abort, e).wrap(wrap())),
        }
    }

    /// `AbortFuseMinors`: writes `1` to each minor's fusectl `abort` file.
    /// A minor whose directory is gone (connection already closed) is fine.
    pub fn abort_fuse_minors(&self, minors: &[u32]) -> Result<(), Error> {
        let mut errs = Vec::new();
        for &minor in minors {
            match self.abort_fuse_connection(minor) {
                Ok(()) => log!(Info, "Aborted FUSE connection {minor}"),
                Err(e) => {
                    log!(Warn, "Failed to abort FUSE connection {minor}: {e}");
                    errs.push(e.wrap(format!("failed to abort FUSE connection {minor}")));
                }
            }
        }
        // errors.Join: newline-separated; a single error keeps its errno.
        match errs.len() {
            0 => Ok(()),
            1 => Err(errs.swap_remove(0)),
            _ => Err(Error::new(
                errs.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )),
        }
    }

    /// `AbortMountFuseConnections`.
    pub fn abort_mount_fuse_connections(&self, mounts: &[SpecMount]) -> Result<(), Error> {
        self.abort_fuse_minors(&self.find_fuse_mount_minors(mounts))
    }

    /// `AbortPodFuseConnections`.
    pub fn abort_pod_fuse_connections(&self, pod_uid: &str) -> Result<(), Error> {
        self.abort_fuse_minors(&self.find_pod_csi_fuse_minors(pod_uid))
    }

    /// `AbortContainerFuse`: aborts the pod's CSI FUSE mounts if `pod_uid`
    /// is set, else the FUSE mounts behind the bundle spec's mounts.
    ///
    /// `read_mounts(bundle_dir)` is Go's `ReadSpec(bundleDir)` followed by
    /// `.Mounts`; it is called only in the bundle branch. Its error is
    /// returned (and logged) as is.
    pub fn abort_container_fuse(
        &self,
        pod_uid: &str,
        bundle_dir: &str,
        container_id: &str,
        read_mounts: impl FnOnce(&str) -> Result<Vec<SpecMount>, Error>,
    ) -> Result<(), Error> {
        log!(
            Debug,
            "AbortContainerFuse called: containerID={}, podUID={}, bundleDir={}",
            q(container_id),
            q(pod_uid),
            q(bundle_dir)
        );
        if !pod_uid.is_empty() {
            if let Err(e) = self.abort_pod_fuse_connections(pod_uid) {
                log!(
                    Warn,
                    "Failed to abort pod FUSE connections for container {} (pod {}): {e}",
                    q(container_id),
                    q(pod_uid)
                );
                return Err(e);
            }
            log!(
                Info,
                "AbortPodFuseConnections succeeded for container {} (pod {})",
                q(container_id),
                q(pod_uid)
            );
            return Ok(());
        }
        if !bundle_dir.is_empty() {
            let mounts = match read_mounts(bundle_dir) {
                Ok(m) => m,
                Err(e) => {
                    log!(
                        Warn,
                        "ReadSpec failed for container {} bundle {}: {e}",
                        q(container_id),
                        q(bundle_dir)
                    );
                    return Err(e);
                }
            };
            if let Err(e) = self.abort_mount_fuse_connections(&mounts) {
                log!(
                    Warn,
                    "Failed to abort mount FUSE connections for container {}: {e}",
                    q(container_id)
                );
                return Err(e);
            }
            log!(
                Info,
                "AbortMountFuseConnections succeeded for container {}",
                q(container_id)
            );
            return Ok(());
        }
        log!(
            Warn,
            "AbortContainerFuse: neither podUID nor bundleDir provided for container {}",
            q(container_id)
        );
        Err(Error::new(format!(
            "neither podUID nor bundleDir provided for container {}",
            q(container_id)
        )))
    }

    /// `(*Init).abortFuse` without its `FuseAbort` check (the caller owns
    /// that flag and must return `Ok(())` itself when it is off).
    pub fn abort_fuse(
        &self,
        pod_uid: &str,
        bundle: &str,
        id: &str,
        read_mounts: impl FnOnce(&str) -> Result<Vec<SpecMount>, Error>,
    ) -> Result<(), Error> {
        self.abort_container_fuse(pod_uid, bundle, id, read_mounts)
            .inspect_err(|e| {
                log!(
                    Warn,
                    "Failed to abort FUSE connections for container {}: {e}",
                    q(id)
                );
            })
    }
}

fn q(s: &str) -> String {
    gostr::quote(s.as_bytes())
}

/// [`HostPaths::find_fuse_mount_minors`] on the host.
pub fn find_fuse_mount_minors(mounts: &[SpecMount]) -> Vec<u32> {
    HostPaths::host().find_fuse_mount_minors(mounts)
}

/// [`HostPaths::find_pod_csi_fuse_minors`] on the host.
pub fn find_pod_csi_fuse_minors(pod_uid: &str) -> Vec<u32> {
    HostPaths::host().find_pod_csi_fuse_minors(pod_uid)
}

/// [`HostPaths::abort_fuse_minors`] on the host.
pub fn abort_fuse_minors(minors: &[u32]) -> Result<(), Error> {
    HostPaths::host().abort_fuse_minors(minors)
}

/// [`HostPaths::abort_mount_fuse_connections`] on the host.
pub fn abort_mount_fuse_connections(mounts: &[SpecMount]) -> Result<(), Error> {
    HostPaths::host().abort_mount_fuse_connections(mounts)
}

/// [`HostPaths::abort_pod_fuse_connections`] on the host.
pub fn abort_pod_fuse_connections(pod_uid: &str) -> Result<(), Error> {
    HostPaths::host().abort_pod_fuse_connections(pod_uid)
}

/// [`HostPaths::abort_container_fuse`] on the host.
pub fn abort_container_fuse(
    pod_uid: &str,
    bundle_dir: &str,
    container_id: &str,
    read_mounts: impl FnOnce(&str) -> Result<Vec<SpecMount>, Error>,
) -> Result<(), Error> {
    HostPaths::host().abort_container_fuse(pod_uid, bundle_dir, container_id, read_mounts)
}

/// [`HostPaths::abort_fuse`] on the host.
pub fn abort_fuse(
    pod_uid: &str,
    bundle: &str,
    id: &str,
    read_mounts: impl FnOnce(&str) -> Result<Vec<SpecMount>, Error>,
) -> Result<(), Error> {
    HostPaths::host().abort_fuse(pod_uid, bundle, id, read_mounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    const MOUNTINFO: &str = "36 26 0:30 / /sys rw,nosuid shared:1 - sysfs sysfs rw
2611 61 0:391 / /var/lib/kubelet/pods/pod123/volumes/kubernetes.io~csi/gcs-workspace/mount rw,relatime shared:981 - fuse zkoopmans-gke-dev-gke-bucket rw
2668 61 0:399 / /var/lib/kubelet/pods/pod123/volumes/kubernetes.io~csi/wazuh-state/mount rw,relatime shared:1173 - fuse.gcsfuse zkoopmans-gke-dev-gke-bucket rw
2670 61 0:401 / /var/lib/kubelet/pods/pod123/volume-subpaths/gcs-workspace/container1/0 rw,relatime shared:1180 - fuse zkoopmans-gke-dev-gke-bucket rw
2700 61 0:405 / /var/lib/kubelet/pods/otherpod/volumes/kubernetes.io~csi/vol/mount rw,relatime shared:1200 - fuse gcs rw
";

    fn paths(dir: &TempDir, conn: &str) -> HostPaths {
        HostPaths {
            mountinfo: dir.path().join("mountinfo"),
            fuse_connections_dir: dir.path().join(conn),
            proc_root: PathBuf::from("/proc"),
        }
    }

    fn make_abort(conn: &Path, minor: u32) -> PathBuf {
        let d = conn.join(minor.to_string());
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("abort");
        std::fs::write(&f, b"0").unwrap();
        f
    }

    fn mount(source: &str) -> SpecMount {
        SpecMount {
            source: source.into(),
            ..Default::default()
        }
    }

    #[test]
    fn abort_fuse_connection() {
        let dir = TempDir::new();
        let p = paths(&dir, "");
        let f = make_abort(dir.path(), 319);
        p.abort_fuse_connection(319).unwrap();
        assert_eq!(std::fs::read(f).unwrap(), b"1");
    }

    #[test]
    fn abort_fuse_connection_non_existent() {
        let dir = TempDir::new();
        paths(&dir, "").abort_fuse_connection(999).unwrap();
    }

    #[test]
    fn abort_mount_fuse_connections_non_fuse() {
        let dir = TempDir::new();
        let mounts = [
            SpecMount {
                source: dir.path().display().to_string(),
                destination: "/data".into(),
                mount_type: "bind".into(),
                ..Default::default()
            },
            SpecMount {
                source: "/nonexistent/path/that/does/not/exist".into(),
                destination: "/other".into(),
                mount_type: "bind".into(),
                ..Default::default()
            },
            SpecMount {
                destination: "/empty".into(),
                ..Default::default()
            },
        ];
        abort_mount_fuse_connections(&mounts).unwrap();
    }

    #[test]
    fn abort_pod_fuse_connections_empty_or_missing() {
        abort_pod_fuse_connections("").unwrap();
        abort_pod_fuse_connections("nonexistent-uid-12345").unwrap();
    }

    #[test]
    fn abort_fuse_minors_writes_each() {
        let dir = TempDir::new();
        let p = paths(&dir, "");
        let files = [make_abort(dir.path(), 101), make_abort(dir.path(), 102)];
        p.abort_fuse_minors(&[101, 102]).unwrap();
        for f in files {
            assert_eq!(std::fs::read(f).unwrap(), b"1");
        }
    }

    #[test]
    fn find_fuse_mount_minors_non_fuse() {
        let dir = TempDir::new();
        let mounts = [
            mount(&dir.path().display().to_string()),
            mount("/nonexistent/path"),
            mount(""),
        ];
        assert!(find_fuse_mount_minors(&mounts).is_empty());
    }

    #[test]
    fn find_fuse_mount_minors_from_mountinfo() {
        let dir = TempDir::new();
        let p = paths(&dir, "");
        std::fs::write(&p.mountinfo, MOUNTINFO).unwrap();
        let mounts = [
            mount("/var/lib/kubelet/pods/pod123/volumes/kubernetes.io~csi/gcs-workspace/mount"),
            mount("/some/nonexistent/mount"),
        ];
        assert_eq!(p.find_fuse_mount_minors(&mounts), [391]);
        let sub = [mount(
            "/var/lib/kubelet/pods/pod123/volumes/kubernetes.io~csi/gcs-workspace/mount/sub/directory",
        )];
        assert_eq!(p.find_fuse_mount_minors(&sub), [391]);
        // A sibling with a shared name prefix is not a subpath.
        let sib = [mount(
            "/var/lib/kubelet/pods/pod123/volumes/kubernetes.io~csi/gcs-workspace/mountx",
        )];
        assert!(p.find_fuse_mount_minors(&sib).is_empty());
        // No sources: mountinfo is not read at all.
        let missing = paths(&dir, "");
        std::fs::remove_file(&missing.mountinfo).unwrap();
        assert!(missing.find_fuse_mount_minors(&[mount("")]).is_empty());
    }

    #[test]
    fn find_pod_csi_fuse_minors_from_mountinfo() {
        let dir = TempDir::new();
        let p = paths(&dir, "");
        std::fs::write(&p.mountinfo, MOUNTINFO).unwrap();
        assert_eq!(p.find_pod_csi_fuse_minors("pod123"), [391, 399, 401]);
        assert_eq!(p.find_pod_csi_fuse_minors("otherpod"), [405]);
        assert!(p.find_pod_csi_fuse_minors("").is_empty());
    }

    #[test]
    fn abort_fuse_connection_missing_sysfs() {
        let dir = TempDir::new();
        let p = paths(&dir, "missing-fusectl");
        let err = p.abort_fuse_connection(42).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "sysfs fusectl directory \"{}\" is not mounted on host",
                p.fuse_connections_dir.display()
            )
        );
        // And through AbortFuseMinors, wrapped.
        let err = p.abort_fuse_minors(&[42]).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("failed to abort FUSE connection 42: sysfs fusectl")
        );
    }

    #[test]
    fn abort_fuse_connection_success() {
        let dir = TempDir::new();
        let p = paths(&dir, "connections");
        let f = make_abort(&p.fuse_connections_dir, 42);
        p.abort_fuse_connection(42).unwrap();
        assert_eq!(std::fs::read(f).unwrap(), b"1");
    }

    #[test]
    fn abort_fuse_connection_connection_not_exist() {
        let dir = TempDir::new();
        let p = paths(&dir, "connections");
        std::fs::create_dir_all(&p.fuse_connections_dir).unwrap();
        p.abort_fuse_connection(999).unwrap();
    }

    #[test]
    fn abort_fuse_connection_open_error() {
        if crate::testutil::is_root() {
            return; // root ignores the mode bits.
        }
        let dir = TempDir::new();
        let p = paths(&dir, "connections");
        let f = make_abort(&p.fuse_connections_dir, 7);
        std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o444)).unwrap();
        let err = p.abort_fuse_connection(7).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("open {}: permission denied", f.display())
        );
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));
    }

    #[test]
    fn abort_container_fuse_branches() {
        let dir = TempDir::new();
        let p = paths(&dir, "connections");
        std::fs::write(
            &p.mountinfo,
            "1 2 0:77 / /src/fuse rw - fuse.x x rw\n3 4 0:78 / /var/lib/kubelet/pods/u1/volumes/kubernetes.io~csi/v/mount rw - fuse x rw\n",
        )
        .unwrap();
        let a77 = make_abort(&p.fuse_connections_dir, 77);
        let a78 = make_abort(&p.fuse_connections_dir, 78);
        // Pod UID wins; the spec is not read.
        p.abort_container_fuse("u1", "/bundle", "c", |_| panic!("spec read"))
            .unwrap();
        assert_eq!(std::fs::read(&a78).unwrap(), b"1");
        assert_eq!(std::fs::read(&a77).unwrap(), b"0");
        // Bundle branch.
        p.abort_container_fuse("", "/bundle", "c", |b| {
            assert_eq!(b, "/bundle");
            Ok(vec![mount("/src/fuse/sub")])
        })
        .unwrap();
        assert_eq!(std::fs::read(&a77).unwrap(), b"1");
        // ReadSpec error passes through.
        let err = p
            .abort_container_fuse("", "/b", "c", |_| Err(Error::new("open /b/config.json: x")))
            .unwrap_err();
        assert_eq!(err.to_string(), "open /b/config.json: x");
        let err = p.abort_fuse("", "", "c1", |_| panic!()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "neither podUID nor bundleDir provided for container \"c1\""
        );
    }

    #[test]
    fn mountinfo_parser_is_robust() {
        let all = |_: &[u8]| true;
        // Too short, no separator, separator last, bad dev, sign in minor,
        // overflow, three-part dev, non-UTF-8, unicode space splitting.
        let input: &[u8] = b"1 2 0:5 / /a rw\n\
            1 2 0:6 / /a rw x y z\n\
            1 2 0:7 / /a rw x -\n\
            1 2 07 / /a rw - fuse s o\n\
            1 2 0:+8 / /a rw - fuse s o\n\
            1 2 0:4294967296 / /a rw - fuse s o\n\
            1 2 0:9:1 / /a rw - fuse s o\n\
            1 2 0:10 / /\xff\xfe rw - fuse s o\n\
            1 2 0:11 / /n\xc2\xa0b rw - fuse s o\n\
            1 2 0:13 / /a rw - fuseblk s o\n\
            1 2 0:12 / /a rw - fuse.sshfs s o\r\n\
            1 2 0:10 / /dup rw - fuse s o\n\
            \n\
            - - - - - - - fuse\n";
        assert_eq!(parse_fuse_minors(input, all), [10, 11, 12]);
        let matched = |mp: &[u8]| mp == b"/\xff\xfe";
        assert_eq!(parse_fuse_minors(input, matched), [10]);
        // strings.Fields splits at U+00A0, so the mount point is "/n".
        let matched = |mp: &[u8]| mp == b"/n";
        assert_eq!(parse_fuse_minors(input, matched), [11]);
        assert!(parse_fuse_minors(b"", all).is_empty());
        assert!(parse_fuse_minors(b"\xff\xff\xff", all).is_empty());
        // A line of 64 KiB or more does not end the scan (Go's
        // bufio.Scanner stops there).
        let mut long = b"1 2 0:1 / /a rw - fuse s o\n".to_vec();
        long.extend(vec![b'x'; 65536]);
        long.extend_from_slice(b"\n1 2 0:2 / /a rw - fuse s o\n");
        assert_eq!(parse_fuse_minors(&long, all), [1, 2]);
        // A mount point with a space is matched unescaped (Go compares the
        // escaped "\040" form, so it never matched).
        let spaced = b"1 2 0:7 / /mnt/my\\040vol rw - fuse.s3 s o\n";
        let matched = |mp: &[u8]| mp == b"/mnt/my vol";
        assert_eq!(parse_fuse_minors(spaced, matched), [7]);
    }

    #[test]
    fn subpath_rules() {
        assert!(is_mount_or_subpath(b"/a/b/", b"/a/b"));
        assert!(is_mount_or_subpath(b"/a/b/c", b"/a/b"));
        assert!(!is_mount_or_subpath(b"/a/bc", b"/a/b"));
        assert!(is_mount_or_subpath(b"/x", b"/"));
        assert!(!is_mount_or_subpath(b"x", b"/"));
        assert!(is_mount_or_subpath(b"/a/../b/c", b"/b"));
    }

    #[test]
    fn pod_uid_is_joined_like_go() {
        let dir = TempDir::new();
        let p = paths(&dir, "");
        std::fs::write(
            &p.mountinfo,
            "1 2 0:3 / /var/x/kubernetes.io~csi/m rw - fuse s o\n",
        )
        .unwrap();
        // filepath.Join("pods", "../x") == "x".
        assert_eq!(p.find_pod_csi_fuse_minors("../x"), [3]);
    }
}
