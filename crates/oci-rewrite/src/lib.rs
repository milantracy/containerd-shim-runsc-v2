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

//! OCI spec reading and rewriting for the runsc shim: a port of gVisor's
//! `pkg/shim/v1/utils` (`utils.go`, `volumes.go`, `annotations.go`),
//! `setPodCgroup`/`hasPodCgroupParent` from `pkg/shim/v1/runsc/service.go`,
//! and the parts of `runsc/specutils` they use.
//!
//! A spec is a `serde_json::Value` and is edited in place, so fields the Go
//! `specs.Spec` does not know about, and key order, survive a rewrite
//! (decision D2). Bundle files and kubelet volume paths are opened without
//! following symlinks (decision D8).
//!
//! # API (Go name in parentheses)
//!
//! - [`read_spec`] (`utils.ReadSpec`), [`write_spec`] (`utils.WriteSpec`)
//! - [`is_sandbox`] (`utils.IsSandbox`), [`spec_container_type`] /
//!   [`ContainerType`] (`specutils.SpecContainerType`)
//! - [`user_log_path`] (`utils.UserLogPath`), [`panic_log_path`]
//!   (`utils.PanicLogPath`)
//! - [`pod_uid`] (`utils.PodUID`)
//! - [`update_volume_annotations`] (`utils.UpdateVolumeAnnotations`),
//!   [`update_volume_annotations_with`] (same, with the kubelet pods
//!   directory and a logger as parameters)
//! - [`change_mount_type`] (`specutils.ChangeMountType`)
//! - [`fuse_abort_on_teardown`] (`utils.FuseAbortOnTeardown`)
//! - [`set_pod_cgroup`] (`runsc.setPodCgroup`), [`has_pod_cgroup_parent`] /
//!   [`has_pod_cgroup_parent_with`] (`runsc.hasPodCgroupParent`)
//! - [`Error`]: `Display` is Go's `err.Error()` text.
//!
//! There is no logger in this crate. Functions for which Go logs take a
//! [`Logger`] in their `_with` variant.

#![deny(unsafe_code)]
#![cfg(target_os = "linux")]

mod annotations;
mod cgroup;
mod error;
mod gostr;
mod json;
mod kubelet;
mod spec;
mod volumes;

/// Entry points for the fuzz targets; not for other use.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use serde_json::Value;
    /// `json::decode_spec`.
    pub fn decode_spec(b: &[u8]) -> Result<Value, String> {
        crate::json::decode_spec(b)
    }
    /// `json::encode_go`.
    pub fn encode_go(v: &Value) -> Result<Vec<u8>, String> {
        crate::json::encode_go(v)
    }
}

#[cfg(test)]
mod testutil;

pub use annotations::{FUSE_ABORT_ON_TEARDOWN_ANNOTATION, fuse_abort_on_teardown};
pub use cgroup::{
    CGROUP_PARENT_ANNOTATION, has_pod_cgroup_parent, has_pod_cgroup_parent_with,
    lifecycle_cpu_limit_may_apply, set_pod_cgroup,
};
pub use error::Error;
pub use spec::{
    CONFIG_FILENAME, CONTAINER_TYPE_ANNOTATION, CONTAINER_TYPE_CONTAINER, CONTAINER_TYPE_SANDBOX,
    CONTAINERD_CONTAINER_NAME_ANNOTATION, CONTAINERD_SANDBOX_ID_ANNOTATION,
    CRIO_CONTAINER_TYPE_ANNOTATION, CRIO_CONTAINER_TYPE_CONTAINER, CRIO_CONTAINER_TYPE_SANDBOX,
    CRIO_SANDBOX_ID_ANNOTATION, ContainerType, SANDBOX_LOG_DIR_ANNOTATION, SANDBOX_UID_ANNOTATION,
    is_sandbox, panic_log_path, read_spec, spec_container_type, user_log_path, write_spec,
};
pub use volumes::{
    DEVSHM_NAME, EMPTY_DIR_ANNOTATION_PREFIX, EMPTY_DIR_FORCE_SHARED_FIELD, EMPTY_DIR_VOLUMES_DIR,
    GCS_FUSE_SIDECAR_TMP_VOLUME_NAME, KUBELET_PODS_DIR, SELF_FILESTORE_PREFIX, UDS_FLAG_ANNOTATION,
    VOLUME_KEY_PREFIX, change_mount_type, pod_uid, update_volume_annotations,
    update_volume_annotations_with,
};

/// The level of a message Go would log (`log.L.Infof` and so on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// `log.L.Infof`.
    Info,
    /// `log.L.Warningf`.
    Warn,
    /// `log.L.Errorf`.
    Error,
}

/// Receives the messages Go logs. Use a `RefCell` or similar to collect them.
pub type Logger<'a> = &'a dyn Fn(LogLevel, &str);
