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

//! Reading and writing `config.json`, and the container-type helpers
//! (`pkg/shim/v1/utils/utils.go`, `runsc/specutils/cri.go`).

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use serde_json::Value;

use crate::error::Error;
use crate::{gostr, json};

/// `configFilename`.
pub const CONFIG_FILENAME: &str = "config.json";

/// `sandboxLogDirAnnotation` (CRI).
pub const SANDBOX_LOG_DIR_ANNOTATION: &str = "io.kubernetes.cri.sandbox-log-directory";
/// `sandboxUIDAnnotation` (CRI).
pub const SANDBOX_UID_ANNOTATION: &str = "io.kubernetes.cri.sandbox-uid";
/// `utils.ContainerTypeAnnotation` / `specutils.ContainerdContainerTypeAnnotation`.
pub const CONTAINER_TYPE_ANNOTATION: &str = "io.kubernetes.cri.container-type";
/// `containerTypeSandbox` / `specutils.ContainerdContainerTypeSandbox`.
pub const CONTAINER_TYPE_SANDBOX: &str = "sandbox";
/// `utils.ContainerTypeContainer` / `specutils.ContainerdContainerTypeContainer`.
pub const CONTAINER_TYPE_CONTAINER: &str = "container";
/// `specutils.ContainerdSandboxIDAnnotation`.
pub const CONTAINERD_SANDBOX_ID_ANNOTATION: &str = "io.kubernetes.cri.sandbox-id";
/// `specutils.ContainerdContainerNameAnnotation`.
pub const CONTAINERD_CONTAINER_NAME_ANNOTATION: &str = "io.kubernetes.cri.container-name";
/// `specutils.CRIOContainerTypeAnnotation`.
pub const CRIO_CONTAINER_TYPE_ANNOTATION: &str = "io.kubernetes.cri-o.ContainerType";
/// `specutils.CRIOContainerTypeSandbox`.
pub const CRIO_CONTAINER_TYPE_SANDBOX: &str = "sandbox";
/// `specutils.CRIOContainerTypeContainer`.
pub const CRIO_CONTAINER_TYPE_CONTAINER: &str = "container";
/// `specutils.CRIOSandboxIDAnnotation`.
pub const CRIO_SANDBOX_ID_ANNOTATION: &str = "io.kubernetes.cri-o.SandboxID";

/// `specutils.ContainerType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerType {
    /// No known container type annotation was found in the spec.
    Unspecified,
    /// A container type was specified but is unknown.
    Unknown,
    /// The container should be run in a new sandbox.
    Sandbox,
    /// The container should be run in an existing sandbox.
    Container,
}

/// Flags for opening files under a directory fd without following any
/// symlink (decision D8).
pub(crate) const RESOLVE_STRICT: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS);

fn path_str(p: &[u8]) -> String {
    gostr::lossy(p)
}

/// `filepath.Join(bundle, "config.json")`, as text for error messages.
fn config_path(bundle: &[u8]) -> String {
    path_str(&gostr::join(&[bundle, CONFIG_FILENAME.as_bytes()]))
}

/// Opens the bundle directory (following symlinks: the bundle path comes
/// from containerd) as an `O_PATH` fd.
fn open_bundle_dir(bundle: &[u8]) -> std::io::Result<OwnedFd> {
    let p: &[u8] = if bundle.is_empty() { b"." } else { bundle };
    rustix::fs::open(
        OsStr::from_bytes(p),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)
}

fn openat_strict(
    dir: BorrowedFd<'_>,
    name: &str,
    flags: OFlags,
    mode: Mode,
) -> std::io::Result<OwnedFd> {
    rustix::fs::openat2(dir, name, flags | OFlags::CLOEXEC, mode, RESOLVE_STRICT)
        .map_err(std::io::Error::from)
}

/// `utils.ReadSpec`: reads `<bundle>/config.json`.
///
/// `config.json` is opened relative to the bundle directory with
/// `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS` (D8), so a
/// symlinked `config.json` fails with `"open <path>: too many levels of
/// symbolic links"`; Go would follow it. Error texts are Go's
/// (`"open /b/config.json: no such file or directory"`, JSON errors as
/// described on [`decode_spec`](crate::json)).
pub fn read_spec(bundle: &Path) -> Result<Value, Error> {
    let bundle = bundle.as_os_str().as_bytes();
    let path = config_path(bundle);
    let dir = open_bundle_dir(bundle).map_err(|e| Error::path("open", &path, &e))?;
    let fd = openat_strict(dir.as_fd(), CONFIG_FILENAME, OFlags::RDONLY, Mode::empty())
        .map_err(|e| Error::path("open", &path, &e))?;
    let mut f = std::fs::File::from(fd);
    let mut b = Vec::new();
    f.read_to_end(&mut b)
        .map_err(|e| Error::path("read", &path, &e))?;
    json::decode_spec(&b).map_err(Error::new)
}

static TMP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// `utils.WriteSpec`: writes `spec` to `<bundle>/config.json` as compact JSON
/// with Go's `json.Marshal` escaping.
///
/// Go uses `os.WriteFile(path, b, 0666)`, which truncates and rewrites the
/// file in place. This writes a temporary file in the bundle directory and
/// renames it over `config.json`, so readers never see a partial file. To
/// keep what is observable the same, a new file is created with mode `0666`
/// (less the umask), and when `config.json` already exists its permission
/// bits (and, if possible, owner) are copied to the new file. What still
/// differs: the inode changes (hard links to the old file keep the old
/// content), a symlinked `config.json` is replaced instead of written
/// through, the bundle directory must be writable, and a crash can leave a
/// `.config.json.*.tmp` file behind.
pub fn write_spec(bundle: &Path, spec: &Value) -> Result<(), Error> {
    let bundle = bundle.as_os_str().as_bytes();
    let path = config_path(bundle);
    let b = json::encode_go(spec).map_err(Error::new)?;
    let dir = open_bundle_dir(bundle).map_err(|e| Error::path("open", &path, &e))?;

    let existing = rustix::fs::statat(dir.as_fd(), CONFIG_FILENAME, AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .filter(|st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile);

    let (tmp_name, fd) = create_temp(dir.as_fd()).map_err(|e| Error::path("open", &path, &e))?;
    let cleanup = |dir: BorrowedFd<'_>| {
        let _ = rustix::fs::unlinkat(dir, tmp_name.as_str(), AtFlags::empty());
    };
    if let Some(st) = existing {
        let _ = rustix::fs::fchmod(&fd, Mode::from_raw_mode(st.st_mode & 0o7777));
        let (uid, gid) = (st.st_uid, st.st_gid);
        if let Ok(own) = rustix::fs::fstat(&fd)
            && (own.st_uid != uid || own.st_gid != gid)
        {
            // Without privilege this fails and the new file is owned by
            // the shim's user; the shim normally runs as root.
            let _ = rustix::fs::fchown(
                &fd,
                Some(rustix::fs::Uid::from_raw(uid)),
                Some(rustix::fs::Gid::from_raw(gid)),
            );
        }
    }
    let mut f = std::fs::File::from(fd);
    if let Err(e) = f.write_all(&b) {
        cleanup(dir.as_fd());
        return Err(Error::path("write", &path, &e));
    }
    drop(f);
    if let Err(e) =
        rustix::fs::renameat(dir.as_fd(), tmp_name.as_str(), dir.as_fd(), CONFIG_FILENAME)
    {
        cleanup(dir.as_fd());
        let e = std::io::Error::from(e);
        let tmp_path = path_str(&gostr::join(&[bundle, tmp_name.as_bytes()]));
        return Err(Error::new(format!(
            "rename {tmp_path} {path}: {}",
            crate::error::errno_text(&e)
        )));
    }
    Ok(())
}

fn create_temp(dir: BorrowedFd<'_>) -> std::io::Result<(String, OwnedFd)> {
    let mut last = std::io::Error::from_raw_os_error(libc::EEXIST);
    for _ in 0..16 {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{CONFIG_FILENAME}.{}.{n}.tmp", std::process::id());
        match openat_strict(
            dir,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            Mode::from_raw_mode(0o666),
        ) {
            Ok(fd) => return Ok((name, fd)),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// `utils.IsSandbox`: true if the container-type annotation is missing or
/// is `"sandbox"`.
pub fn is_sandbox(spec: &Value) -> bool {
    match json::annotation(spec, CONTAINER_TYPE_ANNOTATION) {
        None => true,
        Some(t) => t == CONTAINER_TYPE_SANDBOX,
    }
}

/// `specutils.SpecContainerType`.
pub fn spec_container_type(spec: &Value) -> ContainerType {
    let classify = |t: &str, sandbox: &str, container: &str| {
        if t == sandbox {
            ContainerType::Sandbox
        } else if t == container {
            ContainerType::Container
        } else {
            ContainerType::Unknown
        }
    };
    if let Some(t) = json::annotation(spec, CONTAINER_TYPE_ANNOTATION) {
        return classify(t, CONTAINER_TYPE_SANDBOX, CONTAINER_TYPE_CONTAINER);
    }
    if let Some(t) = json::annotation(spec, CRIO_CONTAINER_TYPE_ANNOTATION) {
        return classify(
            t,
            CRIO_CONTAINER_TYPE_SANDBOX,
            CRIO_CONTAINER_TYPE_CONTAINER,
        );
    }
    ContainerType::Unspecified
}

fn log_dir_file(spec: &Value, name: &str) -> String {
    let dir = json::annotation_or_empty(spec, SANDBOX_LOG_DIR_ANNOTATION);
    if dir.is_empty() {
        return String::new();
    }
    path_str(&gostr::join(&[dir.as_bytes(), name.as_bytes()]))
}

/// `utils.UserLogPath`: `<sandbox-log-directory>/gvisor.log`, or `""`.
pub fn user_log_path(spec: &Value) -> String {
    log_dir_file(spec, "gvisor.log")
}

/// `utils.PanicLogPath`: `<sandbox-log-directory>/gvisor_panic.log`, or `""`.
pub fn panic_log_path(spec: &Value) -> String {
    log_dir_file(spec, "gvisor_panic.log")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn read_missing() {
        let d = TempDir::new();
        let b = d.path().join("nope");
        let err = read_spec(&b).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "open {}/config.json: no such file or directory",
                b.display()
            )
        );
        assert!(err.is_not_found());
        let err = read_spec(d.path()).unwrap_err();
        assert!(err.is_not_found());
    }

    #[test]
    fn write_read_round_trip_keeps_unknown_fields_and_order() {
        let d = TempDir::new();
        let input = r#"{"ociVersion":"1.2.0","zzz":{"b":1,"a":[true,null]},"process":{"args":["sh"],"futureField":"x"},"annotations":{"z":"1","a":"<&>"},"aaa":18446744073709551615,"neg":-1}"#;
        std::fs::write(d.path().join("config.json"), input).unwrap();
        let spec = read_spec(d.path()).unwrap();
        write_spec(d.path(), &spec).unwrap();
        let out = std::fs::read_to_string(d.path().join("config.json")).unwrap();
        assert_eq!(out, input.replace("<&>", "\\u003c\\u0026\\u003e"));
    }

    #[test]
    fn write_mode() {
        let d = TempDir::new();
        write_spec(d.path(), &json!({})).unwrap();
        let p = d.path().join("config.json");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode & !0o666, 0, "mode {mode:o}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_spec(d.path(), &json!({"a": 1})).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), r#"{"a":1}"#);
        // No temporary files are left behind.
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("config.json")]);
    }

    #[test]
    fn symlinked_config_rejected() {
        let d = TempDir::new();
        let real = d.path().join("real.json");
        std::fs::write(&real, "{}").unwrap();
        let b = d.path().join("bundle");
        std::fs::create_dir(&b).unwrap();
        std::os::unix::fs::symlink(&real, b.join("config.json")).unwrap();
        let err = read_spec(&b).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "open {}/config.json: too many levels of symbolic links",
                b.display()
            )
        );
        // Writing replaces the link, and does not write through it.
        write_spec(&b, &json!({"x": 1})).unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{}");
        assert!(
            !std::fs::symlink_metadata(b.join("config.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn bundle_dir_symlink_followed() {
        // The bundle path itself comes from containerd and is followed.
        let d = TempDir::new();
        let real = d.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("config.json"), r#"{"a":"b"}"#).unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_spec(&link).unwrap(), json!({"a": "b"}));
    }

    #[test]
    fn read_type_error() {
        let d = TempDir::new();
        std::fs::write(d.path().join("config.json"), r#"{"annotations":{"a":1}}"#).unwrap();
        assert_eq!(
            read_spec(d.path()).unwrap_err().to_string(),
            "json: cannot unmarshal number into Go struct field Spec.annotations.a of type string"
        );
    }

    #[test]
    fn container_types() {
        assert!(is_sandbox(&json!({})));
        assert!(is_sandbox(
            &json!({"annotations": {CONTAINER_TYPE_ANNOTATION: "sandbox"}})
        ));
        assert!(!is_sandbox(
            &json!({"annotations": {CONTAINER_TYPE_ANNOTATION: "container"}})
        ));
        assert!(!is_sandbox(
            &json!({"annotations": {CONTAINER_TYPE_ANNOTATION: null}})
        ));
        assert_eq!(spec_container_type(&json!({})), ContainerType::Unspecified);
        assert_eq!(
            spec_container_type(&json!({"annotations": {CONTAINER_TYPE_ANNOTATION: "x"}})),
            ContainerType::Unknown
        );
        assert_eq!(
            spec_container_type(
                &json!({"annotations": {CRIO_CONTAINER_TYPE_ANNOTATION: "container"}})
            ),
            ContainerType::Container
        );
        assert_eq!(
            spec_container_type(&json!({"annotations": {
                CONTAINER_TYPE_ANNOTATION: "sandbox", CRIO_CONTAINER_TYPE_ANNOTATION: "container"}})),
            ContainerType::Sandbox
        );
    }

    #[test]
    fn log_paths() {
        let s = json!({"annotations": {SANDBOX_LOG_DIR_ANNOTATION: "/var/log/pods/x/"}});
        assert_eq!(user_log_path(&s), "/var/log/pods/x/gvisor.log");
        assert_eq!(panic_log_path(&s), "/var/log/pods/x/gvisor_panic.log");
        assert_eq!(user_log_path(&json!({})), "");
        assert_eq!(panic_log_path(&json!({"annotations": {}})), "");
    }
}
