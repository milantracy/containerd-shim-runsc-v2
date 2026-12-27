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

//! The sandbox service (`containerd.runtime.sandbox.v1.Sandbox`): the shim
//! as containerd's sandbox controller in shim mode, booting the pod with
//! `runsc create --no-root-container`. See DESIGN.md §12. The pod spec and
//! pod files follow containerd's `podsandbox` controller
//! (`internal/cri/server/podsandbox/sandbox_run_linux.go`).
//!
//! The Go shim has no sandbox service; every method there returns
//! `Unimplemented`. Nothing here runs unless containerd is configured with
//! `sandboxer = "shim"`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{Instant, SystemTime};

use prost::Message;
use serde_json::{Map, Value, json};
use shim_protos::cri::{self, NamespaceMode, PodSandboxConfig};
use shim_protos::sandbox as sb;
use shim_protos::task as api;
use shim_protos::types as ctypes;
use shim_protos::types::linux_namespace::Scope;
use tokio::sync::watch;

use crate::ctx::{Cause, Ctx};
use crate::errdefs::{Kind, Result, ShimError};
use crate::proc::{RUNSC_LONG_TIMEOUT, RUNSC_TIMEOUT, read_pid_file};
use crate::runsc::Runsc;
use crate::service::{Service, State, new_runsc, oci_log};
use crate::time::to_timestamp;
use crate::{debug, warn};

/// containerd's runtime-spec type URL (`typeurl.Register(&specs.Spec{}, ...)`).
const SPEC_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
/// `defaultShmSize`: 64 MiB.
const DEFAULT_SHM_SIZE: u64 = 64 << 20;
/// `DefaultSandboxCPUshares`.
const DEFAULT_SANDBOX_CPU_SHARES: u64 = 2;
/// The pod files' directory in the sandbox bundle.
const POD_DIR: &str = "pod";

const ETC_HOSTNAME: &str = "/etc/hostname";
const ETC_HOSTS: &str = "/etc/hosts";
const RESOLV_CONF: &str = "/etc/resolv.conf";
const DEV_SHM: &str = "/dev/shm";

/// The pod annotation prefixes passed into the sandbox spec when containerd
/// sends no filtered annotations (before 2.5; DESIGN §12.5).
const PASSTHROUGH_PREFIXES: [&str; 2] = ["dev.gvisor.", "io.kubernetes.cri."];
/// The key of a `RuncSandboxConfig` in `Sandbox.extensions`.
const RUNC_SANDBOX_CONFIG_KEY: &str = "containerd.types.RuncSandboxConfig";

/// A resolver configuration (`DNSConfig`, `SandboxConfig.DNS`).
#[derive(Clone, Debug, Default, PartialEq)]
struct Dns {
    servers: Vec<String>,
    searches: Vec<String>,
    options: Vec<String>,
}

/// The pod configuration a sandbox is built from, in whichever form
/// containerd sent it (DESIGN §12.5).
#[derive(Clone, Debug, Default, PartialEq)]
struct PodConfig {
    hostname: String,
    /// `None`: the node's `/etc/resolv.conf` is copied.
    dns: Option<Dns>,
    netns_path: String,
    cgroup_parent: String,
    host_network: bool,
    host_uts: bool,
    host_pid: bool,
    host_ipc: bool,
    sysctls: BTreeMap<String, String>,
    /// Every annotation of the sandbox spec.
    annotations: BTreeMap<String, String>,
    shm_size: u64,
}

impl PodConfig {
    /// From the CRI `PodSandboxConfig` in `CreateSandboxRequest.options`,
    /// which is all containerd sends before 2.5. The shim then resolves
    /// what CRI does not: the sysctl defaults and the annotations.
    fn from_cri(id: &str, c: &PodSandboxConfig, netns_path: &str) -> PodConfig {
        let linux = c.linux.clone().unwrap_or_default();
        let host_network = ns_mode(c, |n| n.network) == NamespaceMode::Node;
        let mut sysctls: BTreeMap<String, String> = linux.sysctls.into_iter().collect();
        if !host_network {
            // containerd's defaults: enable_unprivileged_ports and
            // enable_unprivileged_icmp are on.
            sysctls
                .entry("net.ipv4.ip_unprivileged_port_start".into())
                .or_insert_with(|| "0".into());
            sysctls
                .entry("net.ipv4.ping_group_range".into())
                .or_insert_with(|| "0 2147483647".into());
        }
        let mut annotations: BTreeMap<String, String> = c
            .annotations
            .iter()
            .filter(|(k, _)| PASSTHROUGH_PREFIXES.iter().any(|p| k.starts_with(p)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(res) = &linux.resources {
            for (k, v) in [
                ("io.kubernetes.cri.sandbox-cpu-period", res.cpu_period),
                ("io.kubernetes.cri.sandbox-cpu-quota", res.cpu_quota),
                ("io.kubernetes.cri.sandbox-cpu-shares", res.cpu_shares),
                (
                    "io.kubernetes.cri.sandbox-memory",
                    res.memory_limit_in_bytes,
                ),
            ] {
                annotations.insert(k.into(), v.to_string());
            }
        }
        let md = c.metadata.clone().unwrap_or_default();
        for (k, v) in [
            (oci_rewrite::CONTAINERD_SANDBOX_ID_ANNOTATION, id),
            ("io.kubernetes.cri.sandbox-namespace", md.namespace.as_str()),
            (oci_rewrite::SANDBOX_UID_ANNOTATION, md.uid.as_str()),
            ("io.kubernetes.cri.sandbox-name", md.name.as_str()),
            (
                oci_rewrite::SANDBOX_LOG_DIR_ANNOTATION,
                c.log_directory.as_str(),
            ),
            ("io.kubernetes.cri.podsandbox.image-name", ""),
            (
                oci_rewrite::CONTAINER_TYPE_ANNOTATION,
                oci_rewrite::CONTAINER_TYPE_SANDBOX,
            ),
        ] {
            annotations.insert(k.to_string(), v.to_string());
        }
        PodConfig {
            hostname: c.hostname.clone(),
            dns: c.dns_config.as_ref().map(|d| Dns {
                servers: d.servers.clone(),
                searches: d.searches.clone(),
                options: d.options.clone(),
            }),
            netns_path: netns_path.to_string(),
            cgroup_parent: linux.cgroup_parent,
            host_network,
            host_uts: host_network,
            host_pid: ns_mode(c, |n| n.pid) == NamespaceMode::Node,
            host_ipc: ns_mode(c, |n| n.ipc) == NamespaceMode::Node,
            sysctls,
            annotations,
            shm_size: DEFAULT_SHM_SIZE,
        }
    }

    /// The pod configuration of a `CreateSandbox` request and the name of
    /// the field it came from: `sandbox.config` when there is one
    /// (containerd 2.5+ also sends the deprecated fields), else `options`.
    fn from_request(id: &str, r: &sb::CreateSandboxRequest) -> Result<(PodConfig, &'static str)> {
        #[allow(deprecated)] // containerd before 2.5 sends only these two.
        let (options, netns_path) = (&r.options, &r.netns_path);
        let sandbox = r
            .sandbox
            .as_ref()
            .and_then(|s| s.config.as_ref().map(|c| (s, c)));
        let config_source = if sandbox.is_some() {
            "sandbox.config"
        } else {
            "options"
        };
        let config = match (sandbox, options) {
            (Some((s, c)), _) => PodConfig::from_sandbox(id, s, c, &r.annotations)?,
            (None, None) => PodConfig::from_cri(id, &PodSandboxConfig::default(), netns_path),
            (None, Some(any)) if shim_protos::is_type::<PodSandboxConfig>(any) => {
                let c = PodSandboxConfig::decode(any.value.as_slice()).map_err(|e| {
                    ShimError::new(Kind::InvalidArgument, e.to_string())
                        .wrap("unmarshal sandbox config")
                })?;
                PodConfig::from_cri(id, &c, netns_path)
            }
            (None, Some(any)) => {
                return Err(ShimError::new(
                    Kind::InvalidArgument,
                    format!(
                        "unexpected sandbox options type {}",
                        crate::log::go_quote(&any.type_url)
                    ),
                ));
            }
        };
        Ok((config, config_source))
    }

    /// From `CreateSandboxRequest.sandbox` and `.annotations` (containerd
    /// 2.5+), which CRI has resolved: the annotations are already filtered
    /// by the runtime's `pod_annotations`, and the sysctls carry CRI's
    /// defaults.
    fn from_sandbox(
        id: &str,
        sandbox: &ctypes::Sandbox,
        config: &ctypes::SandboxConfig,
        annotations: &std::collections::HashMap<String, String>,
    ) -> Result<PodConfig> {
        let linux = config.linux.clone().unwrap_or_default();
        let mut pc = PodConfig {
            hostname: config.hostname.clone(),
            dns: config.dns.as_ref().map(|d| Dns {
                servers: d.servers.clone(),
                searches: d.searches.clone(),
                options: d.options.clone(),
            }),
            netns_path: config.netns_path.clone(),
            cgroup_parent: linux.host_cgroup_parent.clone(),
            // Zero is "not set", not a tmpfs without a limit.
            shm_size: linux
                .dev_shm_size_bytes
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_SHM_SIZE),
            annotations: annotations
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ..Default::default()
        };
        for ns in &linux.namespaces {
            let node = match Scope::try_from(ns.scope) {
                Ok(Scope::Node) => true,
                Ok(Scope::Sandbox | Scope::Container) => false,
                Ok(Scope::Unspecified) | Err(_) => {
                    return Err(ShimError::new(
                        Kind::InvalidArgument,
                        format!(
                            "sandbox namespace {} has no valid scope",
                            crate::log::go_quote(&ns.r#type)
                        ),
                    ));
                }
            };
            match ns.r#type.as_str() {
                "network" => pc.host_network = node,
                "uts" => pc.host_uts = node,
                "pid" => pc.host_pid = node,
                "ipc" => pc.host_ipc = node,
                // A pod user namespace is not applied (nor was it before
                // 2.5); say so.
                "user" if !node => warn!("Sandbox {id}: the pod user namespace is not applied"),
                _ => {}
            }
        }
        if let Some(any) = sandbox.extensions.get(RUNC_SANDBOX_CONFIG_KEY) {
            let rc = ctypes::RuncSandboxConfig::decode(any.value.as_slice()).map_err(|e| {
                ShimError::new(Kind::InvalidArgument, e.to_string())
                    .wrap("unmarshal runc sandbox config")
            })?;
            pc.sysctls = rc.sysctls.into_iter().collect();
        }
        // Other clients than CRI may not set these two; the shim's own
        // handling of the sandbox depends on them.
        pc.annotations.insert(
            oci_rewrite::CONTAINERD_SANDBOX_ID_ANNOTATION.into(),
            id.into(),
        );
        pc.annotations.insert(
            oci_rewrite::CONTAINER_TYPE_ANNOTATION.into(),
            oci_rewrite::CONTAINER_TYPE_SANDBOX.into(),
        );
        Ok(pc)
    }
}

/// Adds the pod-file mounts to a workload container's spec.
pub type PodMounts = Box<dyn Fn(&mut Value)>;

/// How the sandbox ended.
#[derive(Clone, Copy, Debug)]
struct Exited {
    status: u32,
    at: SystemTime,
}

/// A created sandbox.
struct Pod {
    sandbox_id: String,
    bundle: String,
    netns_path: String,
    /// Which request field the pod configuration came from: `sandbox.config`
    /// (containerd 2.5+) or `options`. Shown in the verbose status.
    config_source: &'static str,
    spec: Value,
    runtime: Runsc,
    pid: i32,
    created_at: SystemTime,
    started: bool,
    shut_down: bool,
    host_ipc: bool,
    exited: watch::Receiver<Option<Exited>>,
}

impl Pod {
    fn pod_dir(&self) -> String {
        format!("{}/{POD_DIR}", self.bundle)
    }

    fn exit(&self) -> Option<Exited> {
        *self.exited.borrow()
    }
}

/// The pod sandbox this shim controls, if containerd runs it in shim mode.
pub struct Sandbox {
    id: String,
    namespace: String,
    pod: RefCell<Option<Pod>>,
}

impl Sandbox {
    /// A controller for the sandbox `id` (the shim's `-id`).
    pub fn new(id: &str, namespace: &str) -> Rc<Sandbox> {
        Rc::new(Sandbox {
            id: id.to_string(),
            namespace: namespace.to_string(),
            pod: RefCell::new(None),
        })
    }

    /// A shim serves only the sandbox it was started for.
    fn check_id(&self, id: &str) -> Result<()> {
        if id != self.id {
            return Err(ShimError::new(Kind::NotFound, format!("sandbox {id}")));
        }
        Ok(())
    }

    /// Fails with NotFound unless the sandbox was created.
    fn check_created(&self, id: &str) -> Result<()> {
        self.check_id(id)?;
        if self.pod.borrow().is_none() {
            return Err(ShimError::new(Kind::NotFound, format!("sandbox {id}")));
        }
        Ok(())
    }

    /// The pod-file mounts for a workload container of this pod (§12.3.1),
    /// or `None` when containerd does not run this pod in shim mode.
    pub fn pod_mounts_for(&self, _r: &api::CreateTaskRequest) -> Option<PodMounts> {
        let pod = self.pod.borrow();
        let pod = pod.as_ref()?;
        if pod.shut_down {
            return None;
        }
        let sandbox_id = self.id.clone();
        let dir = pod.pod_dir();
        let host_ipc = pod.host_ipc;
        Some(Box::new(move |spec: &mut Value| {
            add_pod_mounts(spec, &sandbox_id, &dir, host_ipc)
        }))
    }

    /// Whether a live sandbox keeps the shim from shutting down.
    pub fn blocks_shutdown(&self) -> bool {
        self.pod.borrow().as_ref().is_some_and(|p| !p.shut_down)
    }

    /// Whether the shim should exit now: the sandbox was shut down and no
    /// task is left. containerd does not send a task `Shutdown` in shim
    /// mode; after `ShutdownSandbox` it only closes the connection and
    /// removes the bundle.
    pub fn should_exit(&self, svc: &Service) -> bool {
        self.pod.borrow().as_ref().is_some_and(|p| p.shut_down) && svc.len() == 0
    }

    /// `CreateSandbox`.
    pub async fn create(
        &self,
        ctx: &Ctx,
        svc: &Rc<Service>,
        r: &sb::CreateSandboxRequest,
    ) -> Result<sb::CreateSandboxResponse> {
        self.check_id(&r.sandbox_id)?;
        if self.pod.borrow().is_some() {
            return Err(ShimError::new(
                Kind::AlreadyExists,
                format!("sandbox {}", r.sandbox_id),
            ));
        }
        if !svc.unified() {
            return Err(ShimError::new(
                Kind::FailedPrecondition,
                "cgroup v1 is not supported",
            ));
        }
        let (config, config_source) = PodConfig::from_request(&self.id, r)?;
        if !r.rootfs.is_empty() {
            return Err(ShimError::new(
                Kind::InvalidArgument,
                "sandbox rootfs is not supported",
            ));
        }
        let bundle = r.bundle_path.clone();
        // As in task mode: without runtime options, the defaults.
        let opts = crate::service::start_options(&bundle)?.unwrap_or_default();
        if !opts.log_level.is_empty() {
            let l = crate::log::Level::parse(&opts.log_level).map_err(ShimError::msg)?;
            crate::log::set_level(l);
        }
        let host_ipc = config.host_ipc;

        // Pod files, then the spec that names them.
        let dir = format!("{bundle}/{POD_DIR}");
        if let Err(e) = setup_pod_files(&dir, &config).await {
            cleanup_pod_files(&dir).await;
            return Err(e);
        }
        let cleanup = |e: ShimError| async move {
            cleanup_pod_files(&format!("{}/{POD_DIR}", r.bundle_path)).await;
            Err(e)
        };
        let mut spec = sandbox_spec(&self.id, &config, &dir);
        let rewritten = {
            let mut s2 = spec.clone();
            tokio::task::spawn_blocking(move || {
                let res = oci_rewrite::update_volume_annotations_with(
                    &mut s2,
                    Path::new(oci_rewrite::KUBELET_PODS_DIR),
                    &oci_log,
                );
                res.map(|_| s2)
            })
            .await
            .map_err(|e| ShimError::msg(e.to_string()))
        };
        match rewritten {
            Ok(Ok(s)) => spec = s,
            Ok(Err(e)) => {
                return cleanup(ShimError::msg(e.to_string()).wrap("update volume annotations"))
                    .await;
            }
            Err(e) => return cleanup(e).await,
        }
        oci_rewrite::set_pod_cgroup(&mut spec);
        if let Err(e) = oci_rewrite::write_spec(Path::new(&bundle), &spec) {
            return cleanup(ShimError::msg(e.to_string())).await;
        }
        // `delete` reads state.json if the shim dies.
        let st = State {
            rootfs: format!("{bundle}/rootfs"),
            options: opts.clone(),
        };
        if let Err(e) = st.save(&bundle) {
            return cleanup(e).await;
        }

        let runtime = new_runsc(
            &opts.root,
            &bundle,
            &self.namespace,
            &opts.binary_name,
            opts.runsc_config.clone().unwrap_or_default(),
            oci_rewrite::panic_log_path(&spec),
        );
        let pid_file = format!("{bundle}/sandbox.pid");
        let since = Instant::now();
        let cctx = ctx.with_timeout(RUNSC_LONG_TIMEOUT, Cause::RunscTimeout);
        if let Err(e) = runtime
            .create_no_root(&cctx, &self.id, &bundle, &pid_file)
            .await
        {
            let e = cctx.cause().unwrap_or(e);
            let _ = runtime
                .delete(
                    &Ctx::background().with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout),
                    &self.id,
                    true,
                )
                .await;
            return cleanup(e.wrap("OCI runtime create failed")).await;
        }
        let pid = match read_pid_file(&pid_file) {
            Ok(p) => p,
            Err(e) => {
                let _ = runtime
                    .delete(
                        &Ctx::background().with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout),
                        &self.id,
                        true,
                    )
                    .await;
                return cleanup(e.wrap(format!(
                    "failed to retrieve OCI runtime sandbox pid from {pid_file}"
                )))
                .await;
            }
        };

        // The sandbox is reparented to the shim (a subreaper) once `runsc
        // create` exits, so the reaper sees its real exit status.
        let (tx, rx) = watch::channel(None);
        let exit_rx = crate::reaper::watch_since(pid, since);
        let id = self.id.clone();
        tokio::task::spawn_local(async move {
            let e = watch_sandbox_exit(pid, exit_rx).await;
            debug!("Sandbox {id} exited with status {}", e.status);
            tx.send_replace(Some(e));
        });

        match crate::oom::pid_group_path(pid)
            .and_then(|p| crate::oom::verify_group_path(&p).map(|_| p))
        {
            Ok(cg) => {
                let pod_parent =
                    oci_rewrite::has_pod_cgroup_parent_with(Path::new(&bundle), &cg, &oci_log);
                svc.oom().add(&self.id, &cg, pod_parent);
            }
            Err(e) => warn!(
                "Cannot watch sandbox {} for OOM: loading cgroup for {pid}: {e}",
                self.id
            ),
        }

        *self.pod.borrow_mut() = Some(Pod {
            sandbox_id: self.id.clone(),
            bundle,
            netns_path: config.netns_path,
            config_source,
            spec,
            runtime,
            pid,
            created_at: SystemTime::now(),
            started: false,
            shut_down: false,
            host_ipc,
            exited: rx,
        });
        Ok(sb::CreateSandboxResponse {})
    }

    fn runtime(&self) -> Option<Runsc> {
        self.pod.borrow().as_ref().map(|p| p.runtime.clone())
    }

    /// `StartSandbox`.
    pub async fn start(
        &self,
        ctx: &Ctx,
        _svc: &Rc<Service>,
        r: &sb::StartSandboxRequest,
    ) -> Result<sb::StartSandboxResponse> {
        self.check_created(&r.sandbox_id)?;
        let runtime = self
            .runtime()
            .ok_or_else(|| ShimError::new(Kind::NotFound, format!("sandbox {}", r.sandbox_id)))?;
        {
            let pod = self.pod.borrow();
            let pod = pod
                .as_ref()
                .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
            if pod.started {
                return Err(ShimError::new(
                    Kind::FailedPrecondition,
                    format!("sandbox {} already started", self.id),
                ));
            }
            if pod.exit().is_some() {
                return Err(ShimError::new(
                    Kind::FailedPrecondition,
                    format!("sandbox {} has exited", self.id),
                ));
            }
        }
        let sctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout);
        if let Err(e) = runtime.start(&sctx, &self.id, None).await {
            return Err(sctx.cause().unwrap_or(e).wrap("OCI runtime start failed"));
        }
        let mut pod = self.pod.borrow_mut();
        let pod = pod
            .as_mut()
            .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
        pod.started = true;
        let spec = crate::log::go_json_value(&pod.spec);
        // containerd 2.5+ reads the pod files from `attachments`; 2.3 and
        // 2.4 read them from `spec`; older ones skip both.
        #[allow(deprecated)]
        Ok(sb::StartSandboxResponse {
            pid: pod.pid as u32,
            created_at: Some(to_timestamp(Some(pod.created_at))),
            spec: Some(prost_types::Any {
                type_url: SPEC_TYPE_URL.to_string(),
                value: spec.into_bytes(),
            }),
            attachments: Some(attachments(&pod.pod_dir(), pod.host_ipc)),
        })
    }

    /// `Platform`.
    pub fn platform(&self, r: &sb::PlatformRequest) -> Result<sb::PlatformResponse> {
        self.check_id(&r.sandbox_id)?;
        let (arch, variant) = match std::env::consts::ARCH {
            "x86_64" => ("amd64", ""),
            "aarch64" => ("arm64", "v8"),
            a => (a, ""),
        };
        Ok(sb::PlatformResponse {
            platform: Some(shim_protos::types::Platform {
                os: "linux".into(),
                architecture: arch.into(),
                variant: variant.into(),
                os_version: String::new(),
            }),
        })
    }

    /// `StopSandbox`: SIGTERM each workload, wait up to `timeout_secs`,
    /// SIGKILL what is left, then `runsc delete --force` the sandbox and wait
    /// for it to exit. `runsc kill` refuses the root of a sandbox with no
    /// root container, so the root is never signalled.
    pub async fn stop(
        &self,
        ctx: &Ctx,
        svc: &Rc<Service>,
        r: &sb::StopSandboxRequest,
    ) -> Result<sb::StopSandboxResponse> {
        self.check_created(&r.sandbox_id)?;
        let runtime = self
            .runtime()
            .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
        let mut exited = match self.pod.borrow().as_ref() {
            Some(p) => p.exited.clone(),
            None => return Err(ShimError::sentinel(Kind::NotFound)),
        };
        if exited.borrow().is_some() {
            return Ok(sb::StopSandboxResponse {});
        }
        let containers = svc.containers();
        if r.timeout_secs > 0 {
            for c in &containers {
                if let Err(e) = c.task.kill(ctx, libc::SIGTERM as u32, false).await {
                    debug!("StopSandbox: SIGTERM {}: {}", c.id, e.message());
                }
            }
            // Waiting on each in turn ends when the last one has exited.
            let grace = std::time::Duration::from_secs(u64::from(r.timeout_secs));
            let all = async {
                for c in &containers {
                    c.task.wait().await;
                }
            };
            let _ = tokio::time::timeout(grace, all).await;
        }
        for c in &containers {
            if let Err(e) = c.task.kill(ctx, libc::SIGKILL as u32, true).await {
                debug!("StopSandbox: SIGKILL {}: {}", c.id, e.message());
            }
        }
        let dctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout);
        if let Err(e) = runtime.delete(&dctx, &self.id, true).await {
            // The sandbox may have exited by itself in the meantime.
            if exited.borrow().is_none() {
                return Err(dctx
                    .cause()
                    .unwrap_or(e)
                    .wrap(format!("failed to delete sandbox {}", self.id)));
            }
        }
        let wait = async {
            while exited.borrow_and_update().is_none() {
                if exited.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = wait => Ok(sb::StopSandboxResponse {}),
            _ = ctx.done() => Err(ctx
                .cause()
                .unwrap_or_else(|| ShimError::sentinel(Kind::DeadlineExceeded))
                .wrap(format!("waiting for sandbox {} to exit", self.id))),
        }
    }

    /// `WaitSandbox`: blocks until the sandbox process exits.
    pub async fn wait(&self, r: &sb::WaitSandboxRequest) -> Result<sb::WaitSandboxResponse> {
        self.check_created(&r.sandbox_id)?;
        let mut rx = match self.pod.borrow().as_ref() {
            Some(p) => p.exited.clone(),
            None => return Err(ShimError::sentinel(Kind::NotFound)),
        };
        loop {
            if let Some(e) = *rx.borrow_and_update() {
                return Ok(sb::WaitSandboxResponse {
                    exit_status: e.status,
                    exited_at: Some(to_timestamp(Some(e.at))),
                });
            }
            if rx.changed().await.is_err() {
                return Err(ShimError::new(
                    Kind::Unavailable,
                    format!("sandbox {} is no longer watched", self.id),
                ));
            }
        }
    }

    /// `SandboxStatus`.
    pub async fn status(
        &self,
        ctx: &Ctx,
        r: &sb::SandboxStatusRequest,
    ) -> Result<sb::SandboxStatusResponse> {
        self.check_created(&r.sandbox_id)?;
        let (pid, created_at, exit, started, runtime) = {
            let pod = self.pod.borrow();
            let p = pod
                .as_ref()
                .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
            (p.pid, p.created_at, p.exit(), p.started, p.runtime.clone())
        };
        let ready = started && exit.is_none();
        let mut info = std::collections::HashMap::new();
        if r.verbose {
            let process_status = if exit.is_some() {
                "stopped".to_string()
            } else {
                let sctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout);
                match runtime.state(&sctx, &self.id).await {
                    Ok(s) => s.status,
                    Err(e) => {
                        debug!("SandboxStatus: runsc state {}: {}", self.id, e.message());
                        "unknown".to_string()
                    }
                }
            };
            let pod = self.pod.borrow();
            if let Some(p) = pod.as_ref() {
                info.insert("info".to_string(), verbose_info(p, &process_status));
            }
        }
        Ok(sb::SandboxStatusResponse {
            sandbox_id: self.id.clone(),
            pid: pid as u32,
            state: if ready {
                "SANDBOX_READY"
            } else {
                "SANDBOX_NOTREADY"
            }
            .to_string(),
            info,
            created_at: Some(to_timestamp(Some(created_at))),
            exited_at: Some(to_timestamp(exit.map(|e| e.at))),
            #[allow(deprecated)]
            extra: None,
        })
    }

    /// `PingSandbox`.
    pub fn ping(&self, r: &sb::PingRequest) -> Result<sb::PingResponse> {
        self.check_created(&r.sandbox_id)?;
        Ok(sb::PingResponse {})
    }

    /// `ShutdownSandbox`: deletes the sandbox (which `runsc` allows without
    /// `--force` only when no container runs) and removes the pod files.
    pub async fn shutdown(
        &self,
        ctx: &Ctx,
        _svc: &Rc<Service>,
        r: &sb::ShutdownSandboxRequest,
    ) -> Result<sb::ShutdownSandboxResponse> {
        self.check_created(&r.sandbox_id)?;
        let (runtime, dir, exited, done) = {
            let pod = self.pod.borrow();
            let p = pod
                .as_ref()
                .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
            (
                p.runtime.clone(),
                p.pod_dir(),
                p.exit().is_some(),
                p.shut_down,
            )
        };
        if done {
            return Ok(sb::ShutdownSandboxResponse {});
        }
        let dctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout);
        if let Err(e) = runtime.delete(&dctx, &self.id, false).await {
            // Once the sandbox has exited, `runsc delete` may find nothing
            // left to delete; force it to clear any state.
            let forced = if exited {
                runtime.delete(&dctx, &self.id, true).await.err()
            } else {
                Some(e)
            };
            if let Some(e) = forced {
                return Err(dctx
                    .cause()
                    .unwrap_or(e)
                    .wrap(format!("failed to delete sandbox {}", self.id)));
            }
        }
        cleanup_pod_files(&dir).await;
        if let Some(p) = self.pod.borrow_mut().as_mut() {
            p.shut_down = true;
        }
        Ok(sb::ShutdownSandboxResponse {})
    }

    /// `SandboxMetrics`: the sandbox's cgroup stats as v2 metrics.
    pub async fn metrics(
        &self,
        ctx: &Ctx,
        r: &sb::SandboxMetricsRequest,
    ) -> Result<sb::SandboxMetricsResponse> {
        self.check_created(&r.sandbox_id)?;
        let runtime = self
            .runtime()
            .ok_or_else(|| ShimError::sentinel(Kind::NotFound))?;
        let sctx = ctx.with_timeout(RUNSC_TIMEOUT, Cause::RunscTimeout);
        let s = runtime
            .stats(&sctx, &self.id)
            .await
            .map_err(|e| sctx.cause().unwrap_or(e))?;
        Ok(sb::SandboxMetricsResponse {
            metrics: Some(shim_protos::types::Metric {
                timestamp: Some(to_timestamp(Some(SystemTime::now()))),
                id: self.id.clone(),
                data: Some(shim_protos::to_any(&crate::service::v2_metrics(&s))),
            }),
        })
    }
}

/// The status reported when the sandbox is gone but its wait status was
/// not seen (it was not reparented to the shim).
const UNKNOWN_EXIT_STATUS: u32 = 255;

/// Waits for the sandbox to exit. Normally the reaper reports it, since the
/// sandbox is reparented to the shim when `runsc create` exits. In case it
/// was not, the pid is also polled each second, so that `WaitSandbox` and
/// `StopSandbox` cannot hang on a process the shim cannot wait for.
async fn watch_sandbox_exit(
    pid: i32,
    mut rx: tokio::sync::oneshot::Receiver<crate::reaper::Exit>,
) -> Exited {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! {
            e = &mut rx => {
                return match e {
                    Ok(e) => Exited { status: e.status as u32, at: e.timestamp },
                    Err(_) => Exited { status: UNKNOWN_EXIT_STATUS, at: SystemTime::now() },
                };
            }
            _ = tick.tick() => {
                let gone = crate::reaper::pid(pid)
                    .is_none_or(|p| rustix::process::test_kill_process(p) == Err(rustix::io::Errno::SRCH));
                if gone {
                    // A reaped child is gone too: give the reaper's report
                    // a moment to arrive.
                    return match tokio::time::timeout(std::time::Duration::from_secs(1), &mut rx).await {
                        Ok(Ok(e)) => Exited { status: e.status as u32, at: e.timestamp },
                        _ => {
                            warn!("Sandbox process {pid} is gone; its exit status is unknown");
                            Exited { status: UNKNOWN_EXIT_STATUS, at: SystemTime::now() }
                        }
                    };
                }
            }
        }
    }
}

fn ns_mode(c: &PodSandboxConfig, f: impl Fn(&cri::NamespaceOption) -> i32) -> NamespaceMode {
    c.linux
        .as_ref()
        .and_then(|l| l.security_context.as_ref())
        .and_then(|s| s.namespace_options.as_ref())
        .map(|n| NamespaceMode::try_from(f(n)).unwrap_or(NamespaceMode::Pod))
        .unwrap_or(NamespaceMode::Pod)
}

/// `getCgroupsPath`.
fn cgroups_path(parent: &str, id: &str) -> String {
    let base = parent
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if base.ends_with(".slice") {
        return format!("{base}:cri-containerd:{id}");
    }
    crate::manager::go_clean(&format!("{parent}/{id}"))
}

/// `parseDNSOptions`.
fn resolv_conf(dns: &Dns) -> String {
    let mut s = String::new();
    if !dns.searches.is_empty() {
        s.push_str(&format!("search {}\n", dns.searches.join(" ")));
    }
    if !dns.servers.is_empty() {
        s.push_str(&format!(
            "nameserver {}\n",
            dns.servers.join("\nnameserver ")
        ));
    }
    if !dns.options.is_empty() {
        s.push_str(&format!("options {}\n", dns.options.join(" ")));
    }
    s
}

fn bind(source: String, destination: &str, options: &[&str]) -> Value {
    json!({"destination": destination, "type": "bind", "source": source, "options": options})
}

/// `sandboxContainerSpec`, for a sandbox with no root container: no
/// `process` and no `root`, so the image-derived parts (env, args, cwd) and
/// the process OOM score adjustment have nowhere to go.
fn sandbox_spec(id: &str, c: &PodConfig, pod_dir: &str) -> Value {
    let mut namespaces = Vec::new();
    for (t, host) in [
        ("pid", c.host_pid),
        ("ipc", c.host_ipc),
        ("uts", c.host_uts),
    ] {
        if !host {
            namespaces.push(json!({"type": t}));
        }
    }
    namespaces.push(json!({"type": "mount"}));
    if !c.host_network {
        namespaces.push(json!({"type": "network", "path": c.netns_path}));
    }

    let opts = ["rbind", "ro", "nosuid", "nodev", "noexec"];
    let shm_source = if c.host_ipc {
        DEV_SHM.to_string()
    } else {
        format!("{pod_dir}/shm")
    };
    // /dev/shm and resolv.conf as containerd mounts them for the sandbox;
    // hosts and hostname are listed too, so that containerd 2.3 and 2.4
    // finds every pod file through the spec StartSandbox returns.
    let mounts = vec![
        bind(shm_source, DEV_SHM, &opts),
        bind(format!("{pod_dir}/resolv.conf"), RESOLV_CONF, &opts),
        bind(format!("{pod_dir}/hosts"), ETC_HOSTS, &opts),
        bind(format!("{pod_dir}/hostname"), ETC_HOSTNAME, &opts),
    ];

    let annotations: Map<String, Value> = c
        .annotations
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();

    let mut lin = json!({
        "namespaces": namespaces,
        "resources": {"cpu": {"shares": DEFAULT_SANDBOX_CPU_SHARES}},
        "sysctl": c.sysctls,
    });
    if !c.cgroup_parent.is_empty() {
        lin["cgroupsPath"] = Value::String(cgroups_path(&c.cgroup_parent, id));
    }
    let mut spec = json!({
        "ociVersion": "1.1.0",
        "mounts": mounts,
        "annotations": annotations,
        "linux": lin,
    });
    if !c.host_uts && !c.hostname.is_empty() {
        spec["hostname"] = Value::String(c.hostname.clone());
    }
    spec
}

/// `setupSandboxFiles`, under `<bundle>/pod`, never through a symlink.
async fn setup_pod_files(dir: &str, c: &PodConfig) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if let Err(e) = std::fs::DirBuilder::new().mode(0o711).create(dir) {
        return Err(
            ShimError::from_io(&e, "mkdir", dir).wrap("failed to create pod files directory")
        );
    }
    let mut hostname = c.hostname.clone();
    if hostname.is_empty() {
        hostname = rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned();
    }
    let write = |name: &str, data: &[u8]| {
        let p = format!("{dir}/{name}");
        crate::fsutil::write_file_nofollow(&p, data, 0o644)
            .map_err(|e| ShimError::from_io(&e, "open", &p))
    };
    write("hostname", format!("{hostname}\n").as_bytes())
        .map_err(|e| e.wrap("failed to write hostname"))?;
    let hosts = std::fs::read(ETC_HOSTS).map_err(|e| ShimError::from_io(&e, "open", ETC_HOSTS))?;
    write("hosts", &hosts).map_err(|e| e.wrap("failed to generate sandbox hosts file"))?;
    let resolv = match &c.dns {
        Some(d) => resolv_conf(d).into_bytes(),
        None => std::fs::read(RESOLV_CONF).map_err(|e| {
            ShimError::from_io(&e, "open", RESOLV_CONF).wrap("failed to copy host's resolv.conf")
        })?,
    };
    write("resolv.conf", &resolv).map_err(|e| e.wrap("failed to write resolv content"))?;

    if c.host_ipc {
        std::fs::metadata(DEV_SHM).map_err(|e| {
            ShimError::from_io(&e, "stat", DEV_SHM).wrap(format!(
                "host {} is not available for host ipc",
                crate::log::go_quote(DEV_SHM)
            ))
        })?;
        return Ok(());
    }
    let shm = format!("{dir}/shm");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&shm)
        .map_err(|e| ShimError::from_io(&e, "mkdir", &shm).wrap("failed to create sandbox shm"))?;
    let m = rootfs_mount::Mount {
        mount_type: "tmpfs".into(),
        source: "shm".into(),
        target: String::new(),
        options: shm_options(c.shm_size),
    };
    tokio::task::spawn_blocking(move || m.mount(Path::new(&shm)))
        .await
        .map_err(|e| ShimError::msg(e.to_string()))?
        .map_err(|e| ShimError::msg(e.to_string()).wrap("failed to mount sandbox shm"))
}

/// The pod files that containerd 2.5+ mounts into each container of the pod
/// (`SandboxAttachments`). No namespaces: the pod's are inside the gVisor
/// sandbox, so CRI keeps deriving the host ones from the sandbox pid. No
/// `/dev/shm` with host IPC: CRI then mounts the node's.
fn attachments(pod_dir: &str, host_ipc: bool) -> ctypes::SandboxAttachments {
    let mut files = vec![
        (ETC_HOSTNAME, "hostname"),
        (ETC_HOSTS, "hosts"),
        (RESOLV_CONF, "resolv.conf"),
    ];
    if !host_ipc {
        files.push((DEV_SHM, "shm"));
    }
    ctypes::SandboxAttachments {
        mounts: files
            .into_iter()
            .map(|(target, name)| ctypes::Mount {
                r#type: "bind".into(),
                source: format!("{pod_dir}/{name}"),
                target: target.into(),
                options: Vec::new(),
            })
            .collect(),
        linux_namespaces: Vec::new(),
    }
}

/// `cleanupSandboxFiles`: unmounts the pod shm and removes the pod files.
async fn cleanup_pod_files(dir: &str) {
    let dir = dir.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        let shm = format!("{dir}/shm");
        if let Err(e) = rootfs_mount::unmount_all(Path::new(&shm), libc::MNT_DETACH) {
            warn!("failed to unmount sandbox shm {shm}: {e}");
        }
        for f in ["hostname", "hosts", "resolv.conf"] {
            let _ = std::fs::remove_file(format!("{dir}/{f}"));
        }
        let _ = std::fs::remove_dir(&shm);
        let _ = std::fs::remove_dir(&dir);
    })
    .await;
}

/// The mount options of the pod's `/dev/shm` tmpfs, as containerd's.
fn shm_options(size: u64) -> Vec<String> {
    vec![
        "nosuid".into(),
        "nodev".into(),
        "noexec".into(),
        "mode=1777".into(),
        format!("size={size}"),
    ]
}

/// The verbose `info` JSON, shaped like `podsandbox`'s `SandboxInfo`.
fn verbose_info(p: &Pod, process_status: &str) -> String {
    let v = json!({
        "pid": p.pid,
        "processStatus": process_status,
        "netNamespaceClosed": false,
        "runtimeType": crate::RUNTIME_NAME,
        "netNamespacePath": p.netns_path,
        "configSource": p.config_source,
        "sandboxID": p.sandbox_id,
        "runtimeSpec": p.spec,
    });
    crate::log::go_json_value(&v)
}

/// Whether `m` is the `/dev/shm` of containerd's default spec
/// (`oci.populateDefaultUnixSpec`).
fn is_default_dev_shm(m: &Value) -> bool {
    let s = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    crate::manager::go_clean(s("destination")) == DEV_SHM
        && s("type") == "tmpfs"
        && s("source") == "shm"
}

/// Adds the pod-file bind mounts to a workload container's spec
/// (`linuxContainerMounts`), if it belongs to sandbox `sandbox_id`.
fn add_pod_mounts(spec: &mut Value, sandbox_id: &str, dir: &str, host_ipc: bool) {
    let ann = |k: &str| {
        spec.get("annotations")
            .and_then(|a| a.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    if ann(oci_rewrite::CONTAINER_TYPE_ANNOTATION) != oci_rewrite::CONTAINER_TYPE_CONTAINER
        || ann(oci_rewrite::CONTAINERD_SANDBOX_ID_ANNOTATION) != sandbox_id
    {
        return;
    }
    let readonly = spec
        .get("root")
        .and_then(|r| r.get("readonly"))
        .and_then(|r| r.as_bool())
        .unwrap_or(false);
    let rw = if readonly { "ro" } else { "rw" };
    // containerd's default spec has a private /dev/shm tmpfs (source
    // "shm"). CRI's pod /dev/shm replaces it (WithMounts overrides default
    // mounts), so it must not count as the user's own /dev/shm.
    if let Some(m) = spec.get_mut("mounts").and_then(|m| m.as_array_mut()) {
        m.retain(|m| !is_default_dev_shm(m));
    }
    let existing: Vec<String> = spec
        .get("mounts")
        .and_then(|m| m.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.get("destination").and_then(|d| d.as_str()))
                .map(crate::manager::go_clean)
                .collect()
        })
        .unwrap_or_default();
    let mut add = Vec::new();
    for (dst, src) in [
        (ETC_HOSTNAME, "hostname"),
        (ETC_HOSTS, "hosts"),
        (RESOLV_CONF, "resolv.conf"),
    ] {
        if !existing.iter().any(|e| e == dst) {
            add.push(bind(
                format!("{dir}/{src}"),
                dst,
                &["rbind", "rprivate", rw],
            ));
        }
    }
    if !existing.iter().any(|e| e == DEV_SHM) {
        let src = if host_ipc {
            DEV_SHM.to_string()
        } else {
            format!("{dir}/shm")
        };
        add.push(bind(src, DEV_SHM, &["rbind", "rprivate", "rw"]));
    }
    if add.is_empty() {
        return;
    }
    if !spec.get("mounts").is_some_and(|m| m.is_array()) {
        spec["mounts"] = Value::Array(Vec::new());
    }
    if let Some(m) = spec.get_mut("mounts").and_then(|m| m.as_array_mut()) {
        m.extend(add);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shim_protos::cri::*;

    fn config() -> PodSandboxConfig {
        PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: "web".into(),
                uid: "u1".into(),
                namespace: "default".into(),
                attempt: 0,
            }),
            hostname: "web-0".into(),
            log_directory: "/var/log/pods/x".into(),
            annotations: [
                ("dev.gvisor.spec.mount.a".to_string(), "1".to_string()),
                ("io.kubernetes.cri.foo".to_string(), "2".to_string()),
                ("example.com/secret".to_string(), "no".to_string()),
            ]
            .into_iter()
            .collect(),
            linux: Some(LinuxPodSandboxConfig {
                cgroup_parent: "/kubepods.slice/kubepods-burstable.slice".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn spec_has_no_process_or_root_and_filters_annotations() {
        let c = PodConfig::from_cri("sb1", &config(), "/var/run/netns/cni-1");
        let s = sandbox_spec("sb1", &c, "/b/pod");
        assert!(s.get("process").is_none() && s.get("root").is_none());
        let a = &s["annotations"];
        assert_eq!(a["dev.gvisor.spec.mount.a"], "1");
        assert_eq!(a["io.kubernetes.cri.foo"], "2");
        assert!(a.get("example.com/secret").is_none());
        assert_eq!(a["io.kubernetes.cri.container-type"], "sandbox");
        assert_eq!(a["io.kubernetes.cri.sandbox-id"], "sb1");
        assert_eq!(a["io.kubernetes.cri.sandbox-name"], "web");
        assert_eq!(
            s["linux"]["cgroupsPath"],
            "kubepods-burstable.slice:cri-containerd:sb1"
        );
        assert_eq!(s["hostname"], "web-0");
        // CRI's defaults, which before 2.5 the shim adds.
        assert_eq!(
            s["linux"]["sysctl"]["net.ipv4.ip_unprivileged_port_start"],
            "0"
        );
        let ns: Vec<&str> = s["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert_eq!(ns, ["pid", "ipc", "uts", "mount", "network"]);
        assert_eq!(s["linux"]["namespaces"][4]["path"], "/var/run/netns/cni-1");
        assert_eq!(s["mounts"][0]["source"], "/b/pod/shm");
    }

    #[test]
    fn host_namespaces() {
        let mut c = config();
        c.linux.as_mut().unwrap().security_context = Some(LinuxSandboxSecurityContext {
            namespace_options: Some(NamespaceOption {
                network: NamespaceMode::Node as i32,
                pid: NamespaceMode::Node as i32,
                ipc: NamespaceMode::Node as i32,
                target_id: String::new(),
            }),
            ..Default::default()
        });
        let s = sandbox_spec("sb1", &PodConfig::from_cri("sb1", &c, ""), "/b/pod");
        let ns: Vec<&str> = s["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert_eq!(ns, ["mount"]);
        assert!(s.get("hostname").is_none());
        assert_eq!(s["mounts"][0]["source"], "/dev/shm");
        assert!(
            s["linux"]["sysctl"]
                .get("net.ipv4.ping_group_range")
                .is_none()
        );
    }

    #[test]
    fn cgroups_paths() {
        assert_eq!(
            cgroups_path("/kubepods/burstable", "x"),
            "/kubepods/burstable/x"
        );
        assert_eq!(cgroups_path("a.slice", "x"), "a.slice:cri-containerd:x");
    }

    #[test]
    fn resolv() {
        let d = Dns {
            servers: vec!["8.8.8.8".into(), "1.1.1.1".into()],
            searches: vec!["a.svc".into(), "svc".into()],
            options: vec!["ndots:5".into()],
        };
        assert_eq!(
            resolv_conf(&d),
            "search a.svc svc\nnameserver 8.8.8.8\nnameserver 1.1.1.1\noptions ndots:5\n"
        );
        assert_eq!(resolv_conf(&Dns::default()), "");
    }

    fn ns(t: &str, scope: Scope) -> ctypes::LinuxNamespace {
        ctypes::LinuxNamespace {
            r#type: t.into(),
            scope: scope as i32,
            path: String::new(),
        }
    }

    /// A `CreateSandboxRequest.sandbox` as containerd 2.5's CRI builds it.
    fn sandbox(namespaces: Vec<ctypes::LinuxNamespace>) -> ctypes::Sandbox {
        let runc = ctypes::RuncSandboxConfig {
            sysctls: [("net.core.somaxconn".to_string(), "512".to_string())]
                .into_iter()
                .collect(),
            oom_score_adj: Some(-998),
        };
        ctypes::Sandbox {
            sandbox_id: "sb1".into(),
            config: Some(ctypes::SandboxConfig {
                hostname: "web-0".into(),
                dns: Some(ctypes::sandbox_config::Dns {
                    servers: vec!["8.8.8.8".into()],
                    ..Default::default()
                }),
                netns_path: "/var/run/netns/cni-1".into(),
                linux: Some(ctypes::LinuxSandboxConfig {
                    host_cgroup_parent: "/kubepods.slice/kubepods-burstable.slice".into(),
                    namespaces,
                    dev_shm_size_bytes: Some(1 << 20),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            extensions: [(
                RUNC_SANDBOX_CONFIG_KEY.to_string(),
                shim_protos::to_any(&runc),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        }
    }

    fn pod_config(sb: &ctypes::Sandbox) -> Result<PodConfig> {
        // What CRI sends: the pod annotations the runtime allows, and its own.
        let annotations = [
            ("dev.gvisor.spec.mount.a", "1"),
            ("example.com/allowed", "yes"),
            ("io.kubernetes.cri.sandbox-uid", "u1"),
            ("io.kubernetes.cri.sandbox-id", "not-the-shims-id"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        PodConfig::from_sandbox("sb1", sb, sb.config.as_ref().unwrap(), &annotations)
    }

    #[test]
    fn sandbox_config_is_used_as_containerd_resolved_it() {
        let sb = sandbox(vec![
            ns("network", Scope::Sandbox),
            ns("uts", Scope::Sandbox),
            ns("ipc", Scope::Sandbox),
            ns("pid", Scope::Container),
        ]);
        let c = pod_config(&sb).unwrap();
        assert_eq!(c.shm_size, 1 << 20);
        assert_eq!(c.dns.as_ref().unwrap().servers, ["8.8.8.8"]);
        let s = sandbox_spec("sb1", &c, "/b/pod");
        // The annotations are the ones containerd sent, not filtered again.
        let a = &s["annotations"];
        assert_eq!(a["dev.gvisor.spec.mount.a"], "1");
        assert_eq!(a["example.com/allowed"], "yes");
        assert_eq!(a["io.kubernetes.cri.sandbox-uid"], "u1");
        assert_eq!(a["io.kubernetes.cri.container-type"], "sandbox");
        assert_eq!(a["io.kubernetes.cri.sandbox-id"], "sb1");
        // The sysctls are CRI's, with no defaults added.
        assert_eq!(s["linux"]["sysctl"], json!({"net.core.somaxconn": "512"}));
        assert_eq!(
            s["linux"]["cgroupsPath"],
            "kubepods-burstable.slice:cri-containerd:sb1"
        );
        assert_eq!(s["hostname"], "web-0");
        let types: Vec<&str> = s["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["pid", "ipc", "uts", "mount", "network"]);
        assert_eq!(s["linux"]["namespaces"][4]["path"], "/var/run/netns/cni-1");
    }

    #[test]
    fn sandbox_config_node_scopes() {
        let sb = sandbox(vec![
            ns("network", Scope::Node),
            ns("uts", Scope::Node),
            ns("ipc", Scope::Node),
            ns("pid", Scope::Node),
        ]);
        let c = pod_config(&sb).unwrap();
        assert!(c.host_network && c.host_uts && c.host_ipc && c.host_pid);
        let s = sandbox_spec("sb1", &c, "/b/pod");
        assert_eq!(s["linux"]["namespaces"], json!([{"type": "mount"}]));
        assert!(s.get("hostname").is_none());
        assert_eq!(s["mounts"][0]["source"], "/dev/shm");
    }

    #[test]
    fn sandbox_config_defaults_and_bad_scope() {
        // No DNS message: the node's resolv.conf; an empty one: an empty file.
        let mut sb = sandbox(Vec::new());
        sb.config.as_mut().unwrap().dns = None;
        sb.config.as_mut().unwrap().linux = None;
        sb.extensions.clear();
        let c = pod_config(&sb).unwrap();
        assert_eq!(c.dns, None);
        assert_eq!(c.shm_size, DEFAULT_SHM_SIZE);
        assert!(c.sysctls.is_empty());
        assert!(!c.host_network && !c.host_ipc);
        sb.config.as_mut().unwrap().dns = Some(Default::default());
        assert_eq!(pod_config(&sb).unwrap().dns, Some(Dns::default()));

        // Zero is "not set".
        sb.config.as_mut().unwrap().linux = Some(ctypes::LinuxSandboxConfig {
            dev_shm_size_bytes: Some(0),
            ..Default::default()
        });
        assert_eq!(pod_config(&sb).unwrap().shm_size, DEFAULT_SHM_SIZE);

        // A scope is required, for the types the shim does not use too.
        for bad in [
            ns("ipc", Scope::Unspecified),
            ns("cgroup", Scope::Unspecified),
            ctypes::LinuxNamespace {
                r#type: "pid".into(),
                scope: 99,
                path: String::new(),
            },
        ] {
            let e = pod_config(&sandbox(vec![bad])).unwrap_err();
            assert_eq!(e.kind(), Kind::InvalidArgument);
        }
        // Types the shim does not use are otherwise ignored.
        let c = pod_config(&sandbox(vec![
            ns("cgroup", Scope::Node),
            ns("user", Scope::Sandbox),
        ]))
        .unwrap();
        assert!(!c.host_network && !c.host_uts && !c.host_pid && !c.host_ipc);

        let mut sb = sandbox(Vec::new());
        sb.extensions
            .get_mut(RUNC_SANDBOX_CONFIG_KEY)
            .unwrap()
            .value = vec![0xff];
        let e = pod_config(&sb).unwrap_err();
        assert_eq!(e.kind(), Kind::InvalidArgument);
        assert!(e.to_string().contains("unmarshal runc sandbox config"));
    }

    #[test]
    fn sandbox_config_mixed_scopes() {
        // Each namespace on its own: host network and PID, pod UTS and IPC.
        let c = pod_config(&sandbox(vec![
            ns("network", Scope::Node),
            ns("uts", Scope::Sandbox),
            ns("pid", Scope::Node),
            ns("ipc", Scope::Sandbox),
        ]))
        .unwrap();
        assert!(c.host_network && !c.host_uts && c.host_pid && !c.host_ipc);
        let s = sandbox_spec("sb1", &c, "/b/pod");
        let ns_types: Vec<&str> = s["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert_eq!(ns_types, ["ipc", "uts", "mount"]);
        assert_eq!(s["hostname"], "web-0");
        assert_eq!(s["mounts"][0]["source"], "/b/pod/shm");

        let c = pod_config(&sandbox(vec![
            ns("network", Scope::Sandbox),
            ns("uts", Scope::Node),
            ns("pid", Scope::Sandbox),
            ns("ipc", Scope::Node),
        ]))
        .unwrap();
        assert!(!c.host_network && c.host_uts && !c.host_pid && c.host_ipc);
        let s = sandbox_spec("sb1", &c, "/b/pod");
        assert!(s.get("hostname").is_none());
        assert_eq!(s["mounts"][0]["source"], "/dev/shm");
    }

    #[test]
    fn config_source() {
        let cri = shim_protos::to_any(&config());
        let sandbox = sandbox(vec![ns("network", Scope::Node)]);
        #[allow(deprecated)]
        let req = |sandbox: Option<ctypes::Sandbox>, options: Option<prost_types::Any>| {
            sb::CreateSandboxRequest {
                sandbox_id: "sb1".into(),
                options,
                netns_path: "/var/run/netns/old".into(),
                sandbox,
                ..Default::default()
            }
        };
        // containerd 2.5 sends both: the new form wins.
        let (c, src) =
            PodConfig::from_request("sb1", &req(Some(sandbox.clone()), Some(cri.clone()))).unwrap();
        assert_eq!(src, "sandbox.config");
        assert!(c.host_network);
        assert_eq!(c.netns_path, "/var/run/netns/cni-1");
        // A sandbox without a config (not from CRI) leaves the old fields.
        let mut bare = sandbox.clone();
        bare.config = None;
        let (c, src) = PodConfig::from_request("sb1", &req(Some(bare), Some(cri.clone()))).unwrap();
        assert_eq!(src, "options");
        assert!(!c.host_network);
        assert_eq!(c.netns_path, "/var/run/netns/old");
        assert_eq!(c.hostname, "web-0");
        // Before 2.5.
        let (c, src) = PodConfig::from_request("sb1", &req(None, Some(cri))).unwrap();
        assert_eq!((src, c.hostname.as_str()), ("options", "web-0"));
        // Neither (ctr): defaults.
        let (c, src) = PodConfig::from_request("sb1", &req(None, None)).unwrap();
        assert_eq!((src, c.hostname.as_str()), ("options", ""));
        assert_eq!(c.netns_path, "/var/run/netns/old");
        // Options of another type.
        let other = prost_types::Any {
            type_url: "types.containerd.io/other".into(),
            value: Vec::new(),
        };
        let e = PodConfig::from_request("sb1", &req(None, Some(other))).unwrap_err();
        assert_eq!(e.kind(), Kind::InvalidArgument);
    }

    #[test]
    fn shm_size_reaches_the_mount() {
        let c = pod_config(&sandbox(Vec::new())).unwrap();
        assert_eq!(shm_options(c.shm_size).last().unwrap(), "size=1048576");
    }

    #[test]
    fn attachments_list_the_pod_files() {
        let a = attachments("/b/pod", false);
        let got: Vec<(&str, &str, &str)> = a
            .mounts
            .iter()
            .map(|m| (m.r#type.as_str(), m.source.as_str(), m.target.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("bind", "/b/pod/hostname", "/etc/hostname"),
                ("bind", "/b/pod/hosts", "/etc/hosts"),
                ("bind", "/b/pod/resolv.conf", "/etc/resolv.conf"),
                ("bind", "/b/pod/shm", "/dev/shm"),
            ]
        );
        assert!(a.mounts.iter().all(|m| m.options.is_empty()));
        assert!(a.linux_namespaces.is_empty());
        // With host IPC, CRI mounts the node's /dev/shm itself.
        let a = attachments("/b/pod", true);
        assert!(a.mounts.iter().all(|m| m.target != "/dev/shm"));
        assert_eq!(a.mounts.len(), 3);
    }

    #[test]
    fn workload_mounts() {
        let mut spec = json!({
            "root": {"path": "rootfs", "readonly": true},
            "annotations": {"io.kubernetes.cri.container-type": "container", "io.kubernetes.cri.sandbox-id": "sb1"},
            "mounts": [{"destination": "/etc/hosts/", "type": "bind", "source": "/x"}],
        });
        add_pod_mounts(&mut spec, "sb1", "/b/pod", false);
        let m = spec["mounts"].as_array().unwrap();
        let dst: Vec<&str> = m
            .iter()
            .map(|m| m["destination"].as_str().unwrap())
            .collect();
        assert_eq!(
            dst,
            [
                "/etc/hosts/",
                "/etc/hostname",
                "/etc/resolv.conf",
                "/dev/shm"
            ]
        );
        assert_eq!(m[1]["options"], json!(["rbind", "rprivate", "ro"]));
        assert_eq!(m[3]["options"], json!(["rbind", "rprivate", "rw"]));

        // containerd's default private /dev/shm is replaced by the pod's;
        // a /dev/shm the user asked for is kept.
        let default_shm = json!({"destination": "/dev/shm", "type": "tmpfs", "source": "shm", "options": ["nosuid"]});
        let mut spec = json!({
            "annotations": {"io.kubernetes.cri.container-type": "container", "io.kubernetes.cri.sandbox-id": "sb1"},
            "mounts": [default_shm],
        });
        add_pod_mounts(&mut spec, "sb1", "/b/pod", false);
        let shm: Vec<&Value> = spec["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["destination"] == "/dev/shm")
            .collect();
        assert_eq!(shm.len(), 1);
        assert_eq!(shm[0]["source"], "/b/pod/shm");
        let user_shm = json!({"destination": "/dev/shm", "type": "bind", "source": "/host/shm"});
        let mut spec = json!({
            "annotations": {"io.kubernetes.cri.container-type": "container", "io.kubernetes.cri.sandbox-id": "sb1"},
            "mounts": [user_shm],
        });
        add_pod_mounts(&mut spec, "sb1", "/b/pod", false);
        let shm: Vec<&Value> = spec["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["destination"] == "/dev/shm")
            .collect();
        assert_eq!(shm.len(), 1);
        assert_eq!(shm[0]["source"], "/host/shm");

        // Another pod's container, or the sandbox itself, is left alone.
        let mut other = json!({"annotations": {"io.kubernetes.cri.container-type": "container", "io.kubernetes.cri.sandbox-id": "sb2"}});
        add_pod_mounts(&mut other, "sb1", "/b/pod", false);
        assert!(other.get("mounts").is_none());
    }
}
