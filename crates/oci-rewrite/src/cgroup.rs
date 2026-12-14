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

//! Ports of `setPodCgroup` and `hasPodCgroupParent` from
//! `pkg/shim/v1/runsc/service.go`.

use std::path::Path;

use serde_json::Value;

use crate::spec::{ContainerType, is_sandbox, read_spec, spec_container_type};
use crate::{LogLevel, Logger, gostr, json};

/// `cgroupParentAnnotation`.
pub const CGROUP_PARENT_ANNOTATION: &str = "dev.gvisor.spec.cgroup-parent";

/// `linux.cgroupsPath`, `None` if `linux` is missing (Go: `spec.Linux == nil`).
fn cgroups_path(spec: &Value) -> Option<&str> {
    json::linux(spec).map(|l| json::str_field(l, "cgroupsPath"))
}

/// `setPodCgroup`: for a sandbox, finds the last component of
/// `linux.cgroupsPath` that starts with `pod` and stores the path up to it
/// in the `dev.gvisor.spec.cgroup-parent` annotation, so the sandbox joins
/// the pod cgroup instead of the pause container's. Returns true if the spec
/// changed. Example: `/kubepods/burstable/pod123/container123` =>
/// `/kubepods/burstable/pod123`.
pub fn set_pod_cgroup(spec: &mut Value) -> bool {
    if !is_sandbox(spec) {
        return false;
    }
    let Some(cg) = cgroups_path(spec)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
    else {
        return false;
    };
    // Search backwards for the pod cgroup path to make the sandbox use it,
    // instead of the pause container's cgroup.
    let parts: Vec<&[u8]> = cg.as_bytes().split(|&c| c == b'/').collect();
    for i in (0..parts.len()).rev() {
        if !parts.get(i).is_some_and(|p| p.starts_with(b"pod")) {
            continue;
        }
        let mut path: Vec<u8> = Vec::new();
        for part in parts.iter().take(i + 1) {
            path = gostr::join(&[&path, part]);
        }
        // Add back the initial '/' that may have been lost above.
        if gostr::is_abs(cg.as_bytes()) {
            path.insert(0, b'/');
        }
        if cg.as_bytes() == path.as_slice() {
            return false;
        }
        json::set_annotation(spec, CGROUP_PARENT_ANNOTATION, gostr::lossy(&path));
        return true;
    }
    false
}

/// `hasPodCgroupParent`: whether the sandbox's cgroup at `cg_path` is nested
/// directly under the pod cgroup. Only Kubernetes (a CRI container-type
/// annotation) with the systemd cgroup driver (`slice:prefix:name`) is
/// recognized. Go logs `Failed to read spec from %q: %v` at error level
/// when the spec cannot be read; [`has_pod_cgroup_parent_with`] passes that
/// message to a logger.
pub fn has_pod_cgroup_parent(bundle: &Path, cg_path: &str) -> bool {
    has_pod_cgroup_parent_with(bundle, cg_path, &|_, _| {})
}

/// [`has_pod_cgroup_parent`] with a logger.
pub fn has_pod_cgroup_parent_with(bundle: &Path, cg_path: &str, log: Logger<'_>) -> bool {
    let spec = match read_spec(bundle) {
        Ok(s) => s,
        Err(e) => {
            use std::os::unix::ffi::OsStrExt;
            log(
                LogLevel::Error,
                &format!(
                    "Failed to read spec from {}: {e}",
                    gostr::quote(bundle.as_os_str().as_bytes())
                ),
            );
            return false;
        }
    };
    if spec_container_type(&spec) == ContainerType::Unspecified {
        // No CRI annotation, so not Kubernetes.
        return false;
    }
    let Some(cg) = cgroups_path(&spec) else {
        return false;
    };
    // runc reads a "slice:prefix:name" cgroups path as the systemd driver and
    // anything else as a cgroupfs path.
    let fields: Vec<&str> = cg.split(':').collect();
    let [slice, _, _] = fields.as_slice() else {
        return false;
    };
    // The slice the spec asked for has to be the one the sandbox actually
    // landed in, otherwise the parent of cgPath is some other cgroup.
    slice.as_bytes() == gostr::base(&gostr::dir(cg_path.as_bytes()))
}

/// Whether runsc may give the sandbox of this (rewritten) spec a lifecycle
/// CPU limit. The policy is on by default (`max(4x,1000m)`), and runsc
/// applies it only when the spec sets a CPU quota
/// (`linux.resources.cpu.quota` above 0, or a numeric quota in the unified
/// `cpu.max`) and the sandbox is not in a pod
/// ([`CGROUP_PARENT_ANNOTATION`], set by [`set_pod_cgroup`];
/// `runsc/container/container.go`).
/// runsc also skips it when it did not create the cgroup; we cannot see
/// that, so this may say yes when runsc says no, which only keeps a
/// `runsc wait` that was not needed.
pub fn lifecycle_cpu_limit_may_apply(spec: &Value) -> bool {
    if spec["annotations"][CGROUP_PARENT_ANNOTATION].is_string() {
        return false;
    }
    let res = &spec["linux"]["resources"];
    res["cpu"]["quota"].as_i64().is_some_and(|q| q > 0)
        || res["unified"]["cpu.max"]
            .as_str()
            .and_then(|v| v.split_whitespace().next())
            .is_some_and(|q| q != "max")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{
        CONTAINER_TYPE_ANNOTATION, CONTAINER_TYPE_CONTAINER, CONTAINER_TYPE_SANDBOX,
        CRIO_CONTAINER_TYPE_ANNOTATION, CRIO_CONTAINER_TYPE_SANDBOX, write_spec,
    };
    use crate::testutil::TempDir;
    use serde_json::json;

    // TestCgroupPath.
    #[test]
    fn cgroup_path() {
        for (name, path, want) in [
            ("simple", "foo/pod123/container", "foo/pod123"),
            ("absolute", "/foo/pod123/container", "/foo/pod123"),
            ("no-container", "foo/pod123", ""),
            ("no-container-absolute", "/foo/pod123", ""),
            (
                "double-pod",
                "/foo/podium/pod123/container",
                "/foo/podium/pod123",
            ),
            ("start-pod", "pod123/container", "pod123"),
            ("start-pod-absolute", "/pod123/container", "/pod123"),
            ("slashes", "///foo/////pod123//////container", "/foo/pod123"),
            ("no-pod", "/foo/nopod123/container", ""),
        ] {
            let mut spec = json!({"linux": {"cgroupsPath": path}});
            let updated = set_pod_cgroup(&mut spec);
            let got = json::annotation_or_empty(&spec, CGROUP_PARENT_ANNOTATION);
            assert_eq!(got, want, "{name}");
            assert_eq!(updated, !want.is_empty(), "{name}");
        }
    }

    // TestCgroupNoUpdate.
    #[test]
    fn cgroup_no_update() {
        for (name, mut spec) in [
            ("empty", json!({})),
            (
                "subcontainer",
                json!({
                    "linux": {"cgroupsPath": "foo/pod123/container"},
                    "annotations": {CONTAINER_TYPE_ANNOTATION: CONTAINER_TYPE_CONTAINER},
                }),
            ),
        ] {
            let before = spec.clone();
            assert!(!set_pod_cgroup(&mut spec), "{name}");
            assert_eq!(spec, before, "{name}");
        }
    }

    // TestHasPodCgroupParent.
    #[test]
    fn has_pod_cgroup_parent_cases() {
        let containerd_sandbox = json!({CONTAINER_TYPE_ANNOTATION: CONTAINER_TYPE_SANDBOX});
        for (name, annotations, cgroups_path, cg_path, no_linux, want) in [
            (
                "k8s-systemd-containerd",
                Some(containerd_sandbox.clone()),
                "kubepods-burstable-pod4a846df6_57ff_4ead_b37f_51b0d766508e.slice:cri-containerd:6bb325afe8a0",
                "/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod4a846df6_57ff_4ead_b37f_51b0d766508e.slice/cri-containerd-6bb325afe8a0.scope",
                false,
                true,
            ),
            (
                "k8s-systemd-crio",
                Some(json!({CRIO_CONTAINER_TYPE_ANNOTATION: CRIO_CONTAINER_TYPE_SANDBOX})),
                "kubepods-besteffort-pod4a846df6.slice:crio:6bb325afe8a0",
                "/kubepods.slice/kubepods-besteffort.slice/kubepods-besteffort-pod4a846df6.slice/crio-6bb325afe8a0.scope",
                false,
                true,
            ),
            (
                "k8s-systemd-parent-mismatch",
                Some(containerd_sandbox.clone()),
                "kubepods-burstable-pod4a846df6.slice:cri-containerd:6bb325afe8a0",
                "/system.slice/cri-containerd-6bb325afe8a0.scope",
                false,
                false,
            ),
            (
                "k8s-cgroupfs",
                Some(containerd_sandbox.clone()),
                "/kubepods/burstable/pod4a846df6/6bb325afe8a0",
                "/kubepods/burstable/pod4a846df6",
                false,
                false,
            ),
            (
                "docker-systemd",
                None,
                "system.slice:docker:6bb325afe8a0",
                "/system.slice/docker-6bb325afe8a0.scope",
                false,
                false,
            ),
            (
                "docker-cgroupfs",
                None,
                "/docker/6bb325afe8a0",
                "/docker/6bb325afe8a0",
                false,
                false,
            ),
            (
                "no-linux-section",
                Some(containerd_sandbox.clone()),
                "",
                "",
                true,
                false,
            ),
        ] {
            let bundle = TempDir::new();
            let mut spec = json!({"ociVersion": ""});
            if let Some(a) = annotations {
                spec["annotations"] = a;
            }
            if !no_linux {
                spec["linux"] = json!({"cgroupsPath": cgroups_path});
            }
            write_spec(bundle.path(), &spec).unwrap();
            assert_eq!(
                has_pod_cgroup_parent(bundle.path(), cg_path),
                want,
                "{name}"
            );
        }
    }

    // TestHasPodCgroupParentNoSpec.
    #[test]
    fn has_pod_cgroup_parent_no_spec() {
        let d = TempDir::new();
        let logged = std::cell::RefCell::new(Vec::new());
        let missing = d.path().join("missing");
        assert!(!has_pod_cgroup_parent_with(
            &missing,
            "/kubepods.slice/pod.slice/c.scope",
            &|l, m| { logged.borrow_mut().push((l, m.to_owned())) }
        ));
        assert_eq!(
            logged.into_inner(),
            vec![(
                LogLevel::Error,
                format!(
                    "Failed to read spec from \"{0}\": open {0}/config.json: no such file or directory",
                    missing.display()
                )
            )]
        );
    }

    #[test]
    fn lifecycle_cpu_limit_from_spec() {
        let quota = |res: serde_json::Value| {
            lifecycle_cpu_limit_may_apply(&json!({"linux": {"resources": res}}))
        };
        assert!(quota(json!({"cpu": {"quota": 50000, "period": 100000}})));
        assert!(!quota(json!({"cpu": {"quota": -1}})));
        assert!(!quota(json!({"cpu": {"quota": 0}})));
        assert!(!quota(json!({"cpu": {"shares": 1024}})));
        assert!(quota(json!({"unified": {"cpu.max": "50000 100000"}})));
        assert!(!quota(json!({"unified": {"cpu.max": "max 100000"}})));
        assert!(!quota(json!({})));
        assert!(!lifecycle_cpu_limit_may_apply(&json!({})));
        // A pod: runsc leaves its CPU limits to the orchestrator.
        assert!(!lifecycle_cpu_limit_may_apply(&json!({
            "annotations": {"dev.gvisor.spec.cgroup-parent": "/kubepods/pod1"},
            "linux": {"resources": {"cpu": {"quota": 50000}}},
        })));
    }
}
