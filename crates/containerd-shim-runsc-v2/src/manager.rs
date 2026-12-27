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

//! The shim manager (`pkg/shim/v1/manager.go`): `start`, `delete`, `-info`.

use std::io::Write;

use prost::Message;
use shim_protos::types::{RuntimeInfo, RuntimeVersion};

use crate::errdefs::{Result, ShimError};
use crate::flags::Flags;
use crate::{debug, warn};
use std::os::fd::OwnedFd;

/// The type URL containerd registers for the OCI features struct
/// (`core/runtime/typeurl.go`). The value is its JSON encoding.
const FEATURES_TYPE_URL: &str =
    "types.containerd.io/opencontainers/runtime-spec/1/features/Features";

/// `specutils.Features()` as JSON. Regenerate with tools/gen-features.sh.
const FEATURES_JSON: &[u8] = include_bytes!("features.json");

/// `manager.Info`, printed by `runInfo` as a protobuf `RuntimeInfo`. Like
/// the Go shim, it does not read the options on stdin.
pub fn info() -> Result<()> {
    let info = RuntimeInfo {
        name: crate::RUNTIME_NAME.to_string(),
        version: Some(RuntimeVersion {
            version: "v1.0.0".to_string(),
            revision: String::new(),
        }),
        options: None,
        features: Some(prost_types::Any {
            type_url: FEATURES_TYPE_URL.to_string(),
            value: FEATURES_JSON.to_vec(),
        }),
        annotations: Default::default(),
    };
    std::io::stdout()
        .lock()
        .write_all(&info.encode_to_vec())
        .map_err(|e| ShimError::from_io(&e, "write", "/dev/stdout"))
}

/// Dispatches `start`, `delete`, or the daemon.
/// Dispatches the action: `start`, `delete`, or the daemon.
pub fn run(flags: Flags) -> Result<()> {
    match flags.action.as_str() {
        "start" => {
            set_subreaper()?;
            start(&flags)
        }
        "delete" => {
            if flags.debug {
                crate::log::set_level(crate::log::Level::Debug);
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| ShimError::msg(e.to_string()))?;
            let local = tokio::task::LocalSet::new();
            let resp = local.block_on(&rt, async {
                set_subreaper()?;
                let mut sigchld =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
                        .map_err(|e| ShimError::msg(e.to_string()))?;
                tokio::task::spawn_local(async move {
                    while sigchld.recv().await.is_some() {
                        crate::reaper::reap();
                    }
                });
                stop(&flags).await
            })?;
            std::io::stdout()
                .lock()
                .write_all(&resp.encode_to_vec())
                .map_err(|e| ShimError::from_io(&e, "write", "/dev/stdout"))
        }
        _ => crate::shim::serve(&flags),
    }
}

/// `reaper.SetSubreaper(1)`.
pub fn set_subreaper() -> Result<()> {
    rustix::process::set_child_subreaper(rustix::process::Pid::from_raw(1))
        .map_err(|e| ShimError::from_io(&e.into(), "", ""))
}

/// containerd's `socketRoot` + `/s`.
const SOCKET_DIR: &str = "/run/containerd/s";

/// The longest unix socket path (`socketPathLimit`).
const SOCKET_PATH_LIMIT: usize = 106;

/// `filepath.Join` + `Clean` for the hashed socket name.
fn go_join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("/");
    go_clean(&joined)
}

/// `filepath.Clean`.
pub fn go_clean(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    let body = out.join("/");
    match (rooted, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

/// `shim.SocketAddress`.
pub fn socket_address(containerd_address: &str, ns: &str, id: &str, debug: bool) -> String {
    use sha2::Digest;
    let mut path = go_join(&[containerd_address, ns, id]);
    if debug {
        path = go_join(&[&path, "debug"]);
    }
    let d = sha2::Sha256::digest(path.as_bytes());
    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
    format!("unix://{SOCKET_DIR}/{hex}")
}

fn socket_path(address: &str) -> Option<&str> {
    address.strip_prefix("unix://")
}

/// `shim.RemoveSocket`: abstract sockets are left alone.
pub fn remove_socket(address: &str) {
    if let Some(p) = socket_path(address) {
        let _ = std::fs::remove_file(p);
    }
}

/// `shim.ReadAddress`.
pub fn read_address(path: &str) -> Result<String> {
    let data = std::fs::read(path).map_err(|e| ShimError::from_io(&e, "open", path))?;
    if data.is_empty() {
        return Err(ShimError::msg("no shim address"));
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// `cleanupSockets`.
pub fn cleanup_sockets(flags: &Flags) {
    if let Ok(a) = read_address("address") {
        remove_socket(&a);
    }
    if !flags.socket.is_empty() {
        remove_socket(&format!("unix://{}", flags.socket));
    } else {
        remove_socket(&socket_address(
            &flags.address,
            &flags.namespace,
            &flags.id,
            false,
        ));
    }
    if !flags.debug_socket.is_empty() {
        remove_socket(&format!("unix://{}", flags.debug_socket));
    } else {
        remove_socket(&socket_address(
            &flags.address,
            &flags.namespace,
            &flags.id,
            true,
        ));
    }
}

/// `writeAddress`: `os.WriteFile(path, address, 0644)`.
fn write_address(path: &str, address: &str) -> Result<()> {
    crate::fsutil::write_file_nofollow(path, address.as_bytes(), 0o644)
        .map_err(|e| ShimError::from_io(&e, "open", path))
}

/// Why `NewSocket` failed.
enum SocketErr {
    InUse(ShimError),
    Other(ShimError),
}

/// `shim.NewSocket`.
fn new_socket(address: &str) -> std::result::Result<std::os::unix::net::UnixListener, SocketErr> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let Some(path) = socket_path(address) else {
        return Err(SocketErr::Other(ShimError::msg(format!(
            "unsupported socket address {address}"
        ))));
    };
    if path.len() > SOCKET_PATH_LIMIT {
        return Err(SocketErr::Other(ShimError::msg(format!(
            "{}: unix socket path too long (> {SOCKET_PATH_LIMIT})",
            crate::log::go_quote(path)
        ))));
    }
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o600)
            .create(dir)
            .map_err(|e| {
                SocketErr::Other(
                    ShimError::from_io(&e, "mkdir", &dir.to_string_lossy())
                        .wrap(format!("mkdir failed for {path}")),
                )
            })?;
    }
    let l = std::os::unix::net::UnixListener::bind(path).map_err(|e| {
        let err = ShimError::msg(format!(
            "listen unix {path}: bind: {}",
            crate::errdefs::go_errno_text(&e)
        ));
        if e.raw_os_error() == Some(libc::EADDRINUSE) {
            SocketErr::InUse(err)
        } else {
            SocketErr::Other(err)
        }
    })?;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        return Err(SocketErr::Other(
            ShimError::from_io(&e, "chmod", path).wrap(format!("chmod failed for {path}")),
        ));
    }
    Ok(l)
}

/// `shim.CanConnect`.
fn can_connect(address: &str) -> bool {
    let Some(p) = socket_path(address) else {
        return false;
    };
    // A unix connect does not wait for accept; it fails at once if nothing
    // listens, so it is well within Go's 100 ms dial timeout.
    std::os::unix::net::UnixStream::connect(p).is_ok()
}

/// The runtime options on the stdin of `start`: a `BootstrapParams` with
/// the options as an extension (containerd after v2.1), or the options
/// `Any` itself (v2.0, v2.1). The Go shim ignores stdin; only the sandbox
/// service needs them (DESIGN §12.4).
fn read_start_options(flags: &Flags) -> Option<prost_types::Any> {
    use prost::Message;
    use std::io::Read;
    if rustix::termios::isatty(rustix::stdio::stdin()) {
        return None;
    }
    let mut data = Vec::new();
    if std::io::stdin()
        .lock()
        .take(10 << 20)
        .read_to_end(&mut data)
        .is_err()
        || data.is_empty()
    {
        return None;
    }
    // The two messages share field numbers 1 and 2, so the bootstrap form
    // is recognized by its id and namespace matching the flags.
    if let Ok(p) = shim_protos::bootstrap::BootstrapParams::decode(data.as_slice())
        && p.instance_id == flags.id
        && p.namespace == flags.namespace
    {
        return p
            .extensions
            .into_iter()
            .filter_map(|e| e.value)
            .find(|a| a.type_url.rsplit('/').next() == Some("runtimeoptions.v1.Options"));
    }
    prost_types::Any::decode(data.as_slice())
        .ok()
        .filter(|a| !a.type_url.is_empty())
}

/// `manager.Start`.
fn start(flags: &Flags) -> Result<()> {
    let start_options = read_start_options(flags);
    if let Some(any) = &start_options {
        use prost::Message;
        let p = crate::service::START_OPTIONS_FILE;
        if let Err(e) = crate::fsutil::write_file_nofollow(p, &any.encode_to_vec(), 0o600) {
            warn!(
                "Cannot save the runtime options for the sandbox service: {}",
                crate::errdefs::go_errno_text(&e)
            );
        }
    }
    let id = &flags.id;
    // No grouping: since containerd 2.0, a container with a sandbox id is
    // sent to its sandbox's shim without running `start`, so `start` only
    // runs for a pod sandbox or a container outside any pod (DESIGN §10
    // item 12). The socket is keyed by the id.
    let exe = std::fs::read_link("/proc/self/exe")
        .map_err(|e| ShimError::from_io(&e, "readlink", "/proc/self/exe"))?;
    let cwd = std::env::current_dir().map_err(|e| ShimError::from_io(&e, "getwd", ""))?;
    let address = socket_address(&flags.address, &flags.namespace, id, flags.debug);
    let socket = match new_socket(&address) {
        Ok(l) => l,
        Err(SocketErr::Other(e)) => return Err(e.wrap("create new shim socket")),
        Err(SocketErr::InUse(_)) => {
            if can_connect(&address) {
                write_address("address", &address)
                    .map_err(|e| e.wrap("write existing socket for shim"))?;
                return print_bootstrap(&address);
            }
            if let Some(p) = socket_path(&address)
                && let Err(e) = std::fs::remove_file(p)
            {
                return Err(ShimError::from_io(&e, "remove", p).wrap("remove pre-existing socket"));
            }
            match new_socket(&address) {
                Ok(l) => l,
                Err(SocketErr::InUse(e) | SocketErr::Other(e)) => {
                    return Err(e.wrap("try create new shim socket 2x"));
                }
            }
        }
    };
    let fail = |child: Option<i32>| {
        if let Some(pid) = child.and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        remove_socket(&address);
    };
    if let Err(e) = write_address("address", &address) {
        fail(None);
        return Err(e);
    }
    let mut args = vec![
        "-namespace".to_string(),
        flags.namespace.clone(),
        "-address".to_string(),
        flags.address.clone(),
        "-id".to_string(),
        id.clone(),
    ];
    if flags.debug {
        args.push("-debug".into());
    }
    let mut sp = crate::cmd::Spawn::new(exe.to_string_lossy().into_owned(), args);
    sp.cwd = Some(cwd);
    sp.env = vec![("GOMAXPROCS".into(), "2".into())];
    sp.setpgid = true;
    sp.fd3 = Some(OwnedFd::from(socket));
    let pid = match spawn_daemon(sp) {
        Ok(p) => p,
        Err(e) => {
            fail(None);
            return Err(ShimError::msg(format!(
                "fork/exec {}: {}",
                exe.display(),
                crate::errdefs::go_errno_text(&e)
            )));
        }
    };
    if let Err(e) = crate::fsutil::atomic_write_file("shim.pid", pid.to_string().as_bytes(), 0o644)
        .map_err(|e| ShimError::from_io(&e, "open", "shim.pid"))
    {
        fail(Some(pid));
        return Err(e);
    }
    if let Err(e) = write_address("address", &address) {
        fail(Some(pid));
        return Err(e);
    }
    if let Err(e) = set_oom_score(pid, OOM_SCORE_MAX) {
        fail(Some(pid));
        return Err(e.wrap("failed to set OOM Score on shim"));
    }
    print_bootstrap(&address)
}

/// Spawns the daemon. It is not registered with the reaper: `start` exits
/// right away and the daemon is reparented.
fn spawn_daemon(sp: crate::cmd::Spawn) -> std::io::Result<i32> {
    crate::cmd::spawn_unwatched(sp)
}

/// `oomScoreMax`.
const OOM_SCORE_MAX: i32 = -999;

/// `sys.SetOOMScore`.
fn set_oom_score(pid: i32, score: i32) -> Result<()> {
    use std::io::Write as _;
    let path = format!("/proc/{pid}/oom_score_adj");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| ShimError::from_io(&e, "open", &path))?;
    if let Err(e) = f.write_all(score.to_string().as_bytes()) {
        let privileged = rustix::process::geteuid().is_root();
        if e.kind() == std::io::ErrorKind::PermissionDenied && (!privileged || running_in_userns())
        {
            return Ok(());
        }
        return Err(ShimError::from_io(&e, "write", &path));
    }
    Ok(())
}

/// `userns.RunningInUserNS`.
fn running_in_userns() -> bool {
    match std::fs::read_to_string("/proc/self/uid_map") {
        Ok(s) => {
            let f: Vec<&str> = s.split_whitespace().collect();
            !(f.len() >= 3
                && f.first() == Some(&"0")
                && f.get(1) == Some(&"0")
                && f.get(2) == Some(&"4294967295"))
        }
        Err(_) => false,
    }
}

/// `CAPABILITY_SANDBOX_CONFIG` (`bootstrap.v1.Capability`): the shim reads
/// `CreateSandboxRequest.sandbox` (containerd 2.5+).
const CAPABILITY_SANDBOX_CONFIG: i32 = 1;

/// The bootstrap version 3 reply, as JSON. containerd 2.4+ decodes the JSON
/// form into the whole `BootstrapResult`, capabilities included; older
/// versions read only the first three fields.
fn bootstrap_reply(address: &str) -> String {
    format!(
        "{{\"version\":3,\"address\":{},\"protocol\":\"ttrpc\",\"capabilities\":[{CAPABILITY_SANDBOX_CONFIG}]}}",
        crate::log::go_json_string(address)
    )
}

/// Prints the bootstrap reply.
fn print_bootstrap(address: &str) -> Result<()> {
    let s = bootstrap_reply(address);
    std::io::stdout()
        .lock()
        .write_all(s.as_bytes())
        .map_err(|e| ShimError::from_io(&e, "write", "/dev/stdout"))
}

/// `stopRunscTimeout`.
const STOP_RUNSC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `manager.Stop`: force-deletes the container and unmounts its rootfs.
async fn stop(flags: &Flags) -> Result<shim_protos::task::DeleteResponse> {
    let id = &flags.id;
    let ctx =
        crate::ctx::Ctx::background().with_timeout(STOP_RUNSC_TIMEOUT, crate::ctx::Cause::Deadline);
    debug!("StopShim, id: {id}");
    let path = std::env::current_dir()
        .map_err(|e| ShimError::from_io(&e, "getwd", ""))?
        .to_string_lossy()
        .into_owned();
    let st = crate::service::State::load(&path)?;
    let r = crate::service::new_runsc(
        &st.options.root,
        &path,
        &flags.namespace,
        &st.options.binary_name,
        Default::default(),
        String::new(),
    );
    let mut errs: Vec<ShimError> = Vec::new();
    if let Err(e) = r.delete(&ctx, id, true).await {
        let e = ctx.cause().unwrap_or(e);
        errs.push(e.wrap("delete runsc container"));
    }
    let cleanup = std::sync::Arc::new(teardown::Cleanup::<teardown::Error>::new());
    let key = teardown::cleanup_lock_path(std::path::Path::new(&r.root), id);
    let rootfs = st.rootfs.clone();
    let deadline = std::time::Instant::now() + STOP_RUNSC_TIMEOUT;
    let res = tokio::task::spawn_blocking(move || {
        cleanup.run(deadline, &key, move || {
            rootfs_mount::unmount_all(std::path::Path::new(&rootfs), 0)
                .map_err(|e| teardown::Error::new(e.to_string()))
        })
    })
    .await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => errs.push(ShimError::msg(e.to_string()).wrap("cleanup rootfs mount")),
        Err(e) => errs.push(ShimError::msg(e.to_string()).wrap("cleanup rootfs mount")),
    }
    if !errs.is_empty() {
        // errors.Join
        let msg: Vec<String> = errs.iter().map(|e| e.message().to_string()).collect();
        return Err(ShimError::msg(msg.join("\n")));
    }
    Ok(shim_protos::task::DeleteResponse {
        pid: 0,
        exit_status: 128 + libc::SIGKILL as u32,
        exited_at: Some(crate::time::to_timestamp(
            Some(std::time::SystemTime::now()),
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_reply_is_json_with_the_capability() {
        let r = bootstrap_reply("unix:///run/containerd/s/ab\"c");
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert_eq!(v["version"], 3);
        assert_eq!(v["address"], "unix:///run/containerd/s/ab\"c");
        assert_eq!(v["protocol"], "ttrpc");
        assert_eq!(v["capabilities"], serde_json::json!([1]));
    }

    #[test]
    fn clean_and_address() {
        assert_eq!(
            go_clean("/run/containerd//containerd.sock/k8s.io/x/"),
            "/run/containerd/containerd.sock/k8s.io/x"
        );
        assert_eq!(go_clean("a/../../b"), "../b");
        // sha256("/run/containerd/containerd.sock/default/c1")
        let a = socket_address("/run/containerd/containerd.sock", "default", "c1", false);
        assert!(a.starts_with("unix:///run/containerd/s/"));
        assert_eq!(a.len(), "unix:///run/containerd/s/".len() + 64);
    }
}
