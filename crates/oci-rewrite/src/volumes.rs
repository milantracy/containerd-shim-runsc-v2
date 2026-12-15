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

//! Port of `pkg/shim/v1/utils/volumes.go`.

use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde_json::Value;

use crate::error::Error;
use crate::gostr::{self, BadPattern};
use crate::json;
use crate::kubelet::{self, Env, StatfsTarget, TMPFS_MAGIC};
use crate::spec::{
    CONTAINERD_SANDBOX_ID_ANNOTATION, SANDBOX_LOG_DIR_ANNOTATION, SANDBOX_UID_ANNOTATION,
    is_sandbox, read_spec,
};
use crate::{LogLevel, Logger};

/// `volumeKeyPrefix`.
pub const VOLUME_KEY_PREFIX: &str = "dev.gvisor.spec.mount.";
/// `udsFlagAnnotation`.
pub const UDS_FLAG_ANNOTATION: &str = "dev.gvisor.flag.host-uds";
/// `emptyDirAnnotationPrefix`.
pub const EMPTY_DIR_ANNOTATION_PREFIX: &str = "dev.gvisor.empty-dir.";
/// `emptyDirForceSharedField`.
pub const EMPTY_DIR_FORCE_SHARED_FIELD: &str = "force-shared";
/// `devshmName`: the volume name used for `/dev/shm`.
pub const DEVSHM_NAME: &str = "gvisorinternaldevshm";
/// `emptyDirVolumesDir`.
pub const EMPTY_DIR_VOLUMES_DIR: &str = "kubernetes.io~empty-dir";
/// `selfFilestorePrefix`.
pub const SELF_FILESTORE_PREFIX: &str = ".gvisor.filestore.";
/// `gcsFuseSidecarTmpVolumeName`.
pub const GCS_FUSE_SIDECAR_TMP_VOLUME_NAME: &str = "gke-gcsfuse-tmp";
/// `kubeletPodsDir`.
pub const KUBELET_PODS_DIR: &str = "/var/lib/kubelet/pods";

/// `volumeName`: `dev.gvisor.spec.mount.NAME.share` => `NAME`.
fn volume_name(k: &str) -> &str {
    let rest = k.strip_prefix(VOLUME_KEY_PREFIX).unwrap_or(k);
    rest.split('.').next().unwrap_or(rest)
}

/// `volumeFieldName`: `dev.gvisor.spec.mount.NAME.type` => `type`.
fn volume_field_name(k: &str) -> &str {
    let rest = k.strip_prefix(VOLUME_KEY_PREFIX).unwrap_or(k);
    rest.rsplit('.').next().unwrap_or(rest)
}

fn volume_source_key(volume: &str) -> String {
    format!("{VOLUME_KEY_PREFIX}{volume}.source")
}

fn volume_share_key(volume: &str) -> String {
    format!("{VOLUME_KEY_PREFIX}{volume}.share")
}

fn volume_options_key(volume: &str) -> String {
    format!("{VOLUME_KEY_PREFIX}{volume}.options")
}

fn no_uid() -> Error {
    Error::new("could not determine pod UID from spec")
}

/// `utils.PodUID`: the Kubernetes pod UID from the
/// `io.kubernetes.cri.sandbox-uid` annotation, else from the base name of
/// `io.kubernetes.cri.sandbox-log-directory` (`<uid>` or `<ns>_<name>_<uid>`).
/// If neither is set and `bundle` is non-empty, falls back to the sandbox's
/// spec at `<dir(bundle)>/<io.kubernetes.cri.sandbox-id>` (read with
/// [`read_spec`](crate::read_spec); read errors are ignored, as in Go).
///
/// Error: `"could not determine pod UID from spec"`.
pub fn pod_uid(spec: &Value, bundle: &Path) -> Result<String, Error> {
    if json::annotations(spec).is_none() {
        return Err(no_uid());
    }
    let uid = json::annotation_or_empty(spec, SANDBOX_UID_ANNOTATION);
    if !uid.is_empty() {
        return Ok(uid.to_owned());
    }
    let log_dir = json::annotation_or_empty(spec, SANDBOX_LOG_DIR_ANNOTATION);
    if !log_dir.is_empty() {
        let base = gostr::base(log_dir.as_bytes());
        let fields: Vec<&[u8]> = base.split(|&c| c == b'_').collect();
        match fields.as_slice() {
            // This is the old CRI logging path.
            [uid] => return Ok(gostr::lossy(uid)),
            // This is the new CRI logging path.
            [_, _, uid] => return Ok(gostr::lossy(uid)),
            _ => {}
        }
    }
    let bundle = bundle.as_os_str().as_bytes();
    if !bundle.is_empty() {
        let sandbox_id = json::annotation_or_empty(spec, CONTAINERD_SANDBOX_ID_ANNOTATION);
        if !sandbox_id.is_empty() {
            let sandbox_bundle = gostr::join(&[&gostr::dir(bundle), sandbox_id.as_bytes()]);
            if let Ok(sandbox_spec) =
                read_spec(Path::new(std::ffi::OsStr::from_bytes(&sandbox_bundle)))
            {
                return pod_uid(&sandbox_spec, Path::new(""));
            }
        }
    }
    Err(no_uid())
}

/// `volumePath`: globs `<pods>/<uid>/volumes/*/<volume>` (see
/// [`kubelet`](crate::kubelet) for how symlinks are handled).
fn volume_path(env: &Env<'_>, volume: &str, uid: &str) -> Result<kubelet::Entry, Error> {
    let mut pattern = env.pods_dir.to_vec();
    pattern.extend_from_slice(format!("/{uid}/volumes/*/{volume}").as_bytes());
    let mut dirs = kubelet::glob(env, &pattern).map_err(|_| Error::new(BadPattern::TEXT))?;
    if dirs.len() != 1 {
        let list: Vec<String> = dirs.iter().map(|d| gostr::lossy(&d.path)).collect();
        return Err(Error::new(format!(
            "unexpected matched volume list [{}]",
            list.join(" ")
        )));
    }
    dirs.pop()
        .ok_or_else(|| Error::new("unexpected matched volume list []"))
}

/// `isVolumePath`: whether `path` matches `<pods>/*/volumes/*/<volume>`.
/// A bad pattern is an error in Go, which the only caller ignores.
fn is_volume_path(env: &Env<'_>, volume: &str, path: &str) -> bool {
    let mut pattern = env.pods_dir.to_vec();
    pattern.extend_from_slice(format!("/*/volumes/*/{volume}").as_bytes());
    gostr::go_match(&pattern, path.as_bytes()).unwrap_or(false)
}

/// `specutils.ChangeMountType`: sets `m.type` to `new_type` and, unless it
/// is `"bind"`, drops `bind`/`rbind` from `m.options`. Returns true if `m`
/// changed.
///
/// Go always replaces `Options` with the filtered list, and `json.Marshal`
/// then leaves out an empty list; here a missing `options` stays missing and
/// a present one is replaced by the filtered array (possibly `[]`).
pub fn change_mount_type(m: &mut Value, new_type: &str) -> bool {
    let Value::Object(obj) = m else {
        return false;
    };
    let mut updated = false;
    if obj.get("type").and_then(Value::as_str).unwrap_or("") != new_type {
        obj.insert("type".to_owned(), Value::String(new_type.to_owned()));
        updated = true;
    }
    // OCI spec allows bind mounts to be specified in options only. So if new
    // type is not bind, remove bind/rbind from options.
    if new_type != "bind"
        && let Some(Value::Array(opts)) = obj.get_mut("options")
    {
        let before = opts.len();
        opts.retain(|o| !matches!(o.as_str(), Some("rbind" | "bind")));
        if opts.len() != before {
            updated = true;
        }
    }
    updated
}

/// `utils.UpdateVolumeAnnotations`: adds the OCI annotations for gVisor's
/// volume optimizations and returns whether the spec changed. Looks up
/// volumes under `/var/lib/kubelet/pods` and drops log messages; see
/// [`update_volume_annotations_with`].
pub fn update_volume_annotations(spec: &mut Value) -> Result<bool, Error> {
    update_volume_annotations_with(spec, Path::new(KUBELET_PODS_DIR), &|_, _| {})
}

/// [`update_volume_annotations`] with the kubelet pods directory (Go's
/// `kubeletPodsDir`) as a parameter, and a logger for the messages Go logs
/// (Info: EmptyDirs configured as bind mounts, `--host-uds=open` for the GCS
/// FUSE sidecar, tmpfs sizes; Warn: invalid `force-shared` values, failures
/// to read an EmptyDir or `statfs` it, and symlinks met during the volume
/// lookup).
///
/// The Go doc comment applies; in short, for the sandbox each
/// `dev.gvisor.spec.mount.<name>.type` annotation gets a `.source`
/// annotation with the volume's host path, EmptyDirs become `tmpfs` (or
/// `bind` + `share=shared` when non-empty or forced shared), and
/// memory-backed EmptyDirs get the host tmpfs size. For other containers the
/// mount types are changed to match. `/dev/shm` is turned into a pod-shared
/// tmpfs.
///
/// Errors: `get volume path for "<name>": unexpected matched volume list
/// [...]` (or `...: syntax error in pattern`) for a sandbox volume that is
/// not found exactly once. If the pod UID cannot be determined for the
/// sandbox, returns `Ok(false)` immediately, as Go does.
///
/// Differences from Go: annotations are visited in document order (Go's map
/// order is random, which only matters for which error is returned when
/// several volumes are missing, and for volume names with glob
/// metacharacters that match each other's mounts); new annotations are
/// appended to the `annotations` object.
pub fn update_volume_annotations_with(
    spec: &mut Value,
    kubelet_pods_dir: &Path,
    log: Logger<'_>,
) -> Result<bool, Error> {
    let env = Env {
        pods_dir: kubelet_pods_dir.as_os_str().as_bytes(),
        statfs: &kubelet::real_statfs,
        log,
    };
    update_volume_annotations_env(spec, &env)
}

pub(crate) fn update_volume_annotations_env(
    spec: &mut Value,
    env: &Env<'_>,
) -> Result<bool, Error> {
    let mut updated = false;
    // Go ranges over the map while changing it; the keys it adds are never
    // ".type" keys, so a snapshot visits the same keys.
    let entries: Vec<(String, String)> = json::annotations(spec)
        .map(|a| {
            a.iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k.clone(), s.clone())),
                    Value::Null => Some((k.clone(), String::new())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for (k, v) in entries {
        if !k.starts_with(VOLUME_KEY_PREFIX) {
            continue;
        }
        if volume_field_name(&k) != "type" {
            continue;
        }
        let volume = volume_name(&k);
        if is_sandbox(spec) {
            // This is the root (first) container. Mount annotations are only
            // consumed from this container's spec. So fix mount annotations
            // by:
            // 1. Adding source annotation.
            // 2. Fixing type annotation.
            // 3. Adding size option for memory-backed EmptyDirs.
            let Ok(uid) = pod_uid(spec, Path::new("")) else {
                // Skip the volumes if we can't get the pod UID (containerd
                // 1.1). Go returns here and so also skips configureShm.
                break;
            };
            let entry = volume_path(env, volume, &uid).map_err(|e| {
                e.wrap(&format!(
                    "get volume path for {}",
                    gostr::quote(volume.as_bytes())
                ))
            })?;
            let path = gostr::lossy(&entry.path);
            json::set_annotation(spec, &volume_source_key(volume), path.clone());
            if path.contains(EMPTY_DIR_VOLUMES_DIR) {
                let force_shared = empty_dir_force_shared(env, spec, volume);
                let empty = kubelet::is_empty_dir_empty(
                    env,
                    Some(entry.fd.as_fd()),
                    &entry.path,
                    SELF_FILESTORE_PREFIX.as_bytes(),
                );
                if !force_shared && empty {
                    json::set_annotation(spec, &k, "tmpfs".to_owned()); // See note about EmptyDir.
                    if v == "tmpfs" {
                        // Memory-backed EmptyDir. See note about EmptyDir sizes.
                        let target = StatfsTarget {
                            path: &entry.path,
                            fd: Some(entry.fd.as_fd()),
                        };
                        set_size_from_host_tmpfs(env, spec, volume, &target);
                    }
                } else {
                    // The EmptyDir was either forced to be shared by
                    // annotation or it is non-empty. Configure it as a bind
                    // mount.
                    let q = gostr::quote(volume.as_bytes());
                    if force_shared {
                        env.log(LogLevel::Info, &format!("EmptyDir volume {q} forced to be shared, configuring bind mount annotations"));
                    } else {
                        env.log(
                            LogLevel::Info,
                            &format!(
                                "Non-empty EmptyDir volume {q}, configuring bind mount annotations"
                            ),
                        );
                    }
                    json::set_annotation(spec, &k, "bind".to_owned());
                    json::set_annotation(spec, &volume_share_key(volume), "shared".to_owned());
                    if volume == GCS_FUSE_SIDECAR_TMP_VOLUME_NAME
                        && json::annotation_or_empty(spec, UDS_FLAG_ANNOTATION).is_empty()
                    {
                        // Enable host UDS flag to allow communication with the gcsfuse driver.
                        env.log(
                            LogLevel::Info,
                            "GCS Fuse sidecar detected in Pod, setting --host-uds=open",
                        );
                        json::set_annotation(spec, UDS_FLAG_ANNOTATION, "open".to_owned());
                    }
                }
            }
            updated = true;
        } else {
            // This is a sub-container. Mount annotations are ignored. So no
            // need to bother fixing those. An error is returned for sandbox
            // if source annotation is not successfully applied, so it is
            // guaranteed that the source annotation for sandbox has already
            // been successfully applied at this point. Update mount type in
            // spec.Mounts if required.
            let n = json::mounts(spec).len();
            for i in 0..n {
                let Some(source) = json::mounts(spec)
                    .get(i)
                    .map(|m| json::str_field(m, "source").to_owned())
                else {
                    continue;
                };
                // The volume name is unique inside a pod, so matching without
                // podUID is fine here.
                if !is_volume_path(env, volume, &source) {
                    continue;
                }
                if source.contains(EMPTY_DIR_VOLUMES_DIR) {
                    let force_shared = empty_dir_force_shared(env, spec, volume);
                    let fd = kubelet::open_literal(env, source.as_bytes());
                    let empty = kubelet::is_empty_dir_empty(
                        env,
                        fd.as_ref().map(|f| f.as_fd()),
                        source.as_bytes(),
                        SELF_FILESTORE_PREFIX.as_bytes(),
                    );
                    if force_shared || !empty {
                        // The EmptyDir was either forced to be shared by
                        // annotation or it is non-empty. Keep it as a bind
                        // mount by not changing its mount type.
                        let q = gostr::quote(volume.as_bytes());
                        if force_shared {
                            env.log(LogLevel::Info, &format!("EmptyDir volume {q} forced to be shared, not changing its mount type"));
                        } else {
                            env.log(
                                LogLevel::Info,
                                &format!(
                                    "Non-empty EmptyDir volume {q}, not changing its mount type"
                                ),
                            );
                        }
                        if volume == GCS_FUSE_SIDECAR_TMP_VOLUME_NAME
                            && json::annotation_or_empty(spec, UDS_FLAG_ANNOTATION).is_empty()
                        {
                            // Enable host UDS flag to allow communication with
                            // the gcsfuse driver. Do this for subcontainers too
                            // to update fsgofer's UDS configuration because
                            // each subcontainer has its own fsgofer.
                            env.log(
                                LogLevel::Info,
                                "This is a GCS Fuse sidecar container, setting --host-uds=open",
                            );
                            json::set_annotation(spec, UDS_FLAG_ANNOTATION, "open".to_owned());
                            // Go does not report this change, so the flag is
                            // lost unless something else updates the spec.
                            updated = true;
                        }
                        continue;
                    }
                }
                // Container mount type must match the mount type specified by
                // admission controller. See note about EmptyDir.
                if let Some(m) = json::mounts_mut(spec).and_then(|ms| ms.get_mut(i))
                    && change_mount_type(m, &v)
                {
                    updated = true;
                }
            }
        }
    }

    if configure_shm(env, spec) {
        updated = true;
    }
    Ok(updated)
}

/// `emptyDirForceShared`.
fn empty_dir_force_shared(env: &Env<'_>, spec: &Value, volume: &str) -> bool {
    let key = format!("{EMPTY_DIR_ANNOTATION_PREFIX}{volume}.{EMPTY_DIR_FORCE_SHARED_FIELD}");
    let Some(v) = json::annotation(spec, &key) else {
        return false;
    };
    match gostr::parse_bool(v) {
        Ok(b) => b,
        Err(e) => {
            env.log(
                LogLevel::Warn,
                &format!(
                    "Ignoring invalid value {} for annotation {}: {e}",
                    gostr::quote(v.as_bytes()),
                    gostr::quote(key.as_bytes())
                ),
            );
            false
        }
    }
}

/// `hostTmpfsSize`: the size limit in bytes of the host tmpfs containing the
/// target, or `None` if it is not a tmpfs or has no size limit.
pub(crate) fn host_tmpfs_size(env: &Env<'_>, target: &StatfsTarget<'_>) -> Option<u64> {
    let st = match (env.statfs)(target) {
        Ok(st) => st,
        Err(e) => {
            env.log(
                LogLevel::Warn,
                &format!(
                    "Failed to statfs {} to get its tmpfs size: {}",
                    gostr::quote(target.path),
                    crate::error::errno_text(&e)
                ),
            );
            return None;
        }
    };
    if st.f_type != TMPFS_MAGIC {
        return None;
    }
    // f_blocks is in units of f_frsize, which equals f_bsize for tmpfs. Fall
    // back to f_bsize in case f_frsize isn't set. A negative size is not a
    // size (Go wraps it with uint64()).
    let positive = |v| u64::try_from(v).ok().filter(|&v| v > 0);
    let block_size = positive(st.frsize).or_else(|| positive(st.bsize))?;
    // A tmpfs mounted with size=0 has no size limit and reports f_blocks=0.
    if st.blocks == 0 {
        return None;
    }
    // Go's product can overflow into a small, wrong limit; treat an
    // overflow as no known limit.
    st.blocks.checked_mul(block_size)
}

/// `hasSizeOption`.
fn has_size_option(opts: &str) -> bool {
    opts.split(',').any(|o| o.starts_with("size="))
}

/// `setSizeFromHostTmpfs`: appends `size=<host tmpfs size>` to the volume's
/// options annotation unless it already has a size option.
pub(crate) fn set_size_from_host_tmpfs(
    env: &Env<'_>,
    spec: &mut Value,
    volume: &str,
    target: &StatfsTarget<'_>,
) {
    let key = volume_options_key(volume);
    let opts = json::annotation_or_empty(spec, &key).to_owned();
    let qv = gostr::quote(volume.as_bytes());
    let qp = gostr::quote(target.path);
    if has_size_option(&opts) {
        env.log(
            LogLevel::Info,
            &format!(
                "Volume {qv} already has a size option in {}, not using the size of host tmpfs {qp}",
                gostr::quote(opts.as_bytes())
            ),
        );
        return;
    }
    let Some(size) = host_tmpfs_size(env, target) else {
        return;
    };
    env.log(
        LogLevel::Info,
        &format!("Setting size of volume {qv} to {size} bytes, matching host tmpfs {qp}"),
    );
    let value = if opts.is_empty() {
        format!("size={size}")
    } else {
        format!("{opts},size={size}")
    };
    json::set_annotation(spec, &key, value);
}

/// `configureShm`: sets up annotations to mount `/dev/shm` as a pod shared
/// tmpfs mount inside containers. The host path is `statfs`ed by name,
/// following symlinks, as in Go: it is the containerd-created shm path.
fn configure_shm(env: &Env<'_>, spec: &mut Value) -> bool {
    const SHM_PATH: &str = "/dev/shm";
    const DEVSHM_TYPE: &str = "tmpfs";

    // Some containers contain a duplicate mount entry for /dev/shm using
    // tmpfs. If this is detected, remove the extraneous entry to ensure the
    // correct one is used.
    let duplicate = json::mounts(spec).iter().position(|m| {
        json::str_field(m, "destination") == SHM_PATH && json::str_field(m, "type") == DEVSHM_TYPE
    });
    let Some(i) = json::mounts(spec).iter().position(|m| {
        json::str_field(m, "destination") == SHM_PATH && json::str_field(m, "type") == "bind"
    }) else {
        return false;
    };

    let mut updated = false;
    if is_sandbox(spec) {
        let source = json::mounts(spec)
            .get(i)
            .map(|m| json::str_field(m, "source").to_owned())
            .unwrap_or_default();
        let prefix = format!("{VOLUME_KEY_PREFIX}{DEVSHM_NAME}");
        json::set_annotation(spec, &format!("{prefix}.source"), source.clone());
        json::set_annotation(spec, &format!("{prefix}.type"), DEVSHM_TYPE.to_owned());
        json::set_annotation(spec, &format!("{prefix}.share"), "pod".to_owned());
        // Given that we don't have visibility into mount options for all
        // containers, assume broad access for the master mount (it's tmpfs
        // inside the sandbox anyways) and apply options to subcontainers as
        // they bind mount individually.
        json::set_annotation(spec, &format!("{prefix}.options"), "rw".to_owned());
        // The host /dev/shm is usually a size-limited tmpfs, e.g. containerd
        // mounts a 64MiB tmpfs for each pod. Apply the same limit inside the
        // sandbox.
        let target = StatfsTarget {
            path: source.as_bytes(),
            fd: None,
        };
        set_size_from_host_tmpfs(env, spec, DEVSHM_NAME, &target);
        updated = true;
    }

    if let Some(m) = json::mounts_mut(spec).and_then(|ms| ms.get_mut(i))
        && change_mount_type(m, DEVSHM_TYPE)
    {
        updated = true;
    }

    // Remove the duplicate entry now that we found the shared /dev/shm mount.
    if let Some(d) = duplicate
        && let Some(ms) = json::mounts_mut(spec)
        && d < ms.len()
    {
        ms.remove(d);
        updated = true;
    }
    updated
}

#[cfg(test)]
#[path = "volumes_test.rs"]
mod tests;
