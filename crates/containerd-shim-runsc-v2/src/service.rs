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

//! The task service (`runsc/service.go`, `container.go`, `options.go`,
//! `state.go`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use shim_protos::events as ev;
use shim_protos::task as api;
use shim_protos::task_types::{ProcessInfo, Status as TaskStatus};
use tokio::sync::mpsc;

use crate::ctx::Ctx;
use crate::errdefs::{Kind, Result, ShimError};
use crate::events::{Event, Sender};
use crate::log::go_quote;
use crate::oom::{OomStatus, Watcher};
use crate::proc::exec::ExecConfig;
use crate::proc::init::{CreateConfig, InitConfig};
use crate::proc::io::Stdio;
use crate::proc::{ExecProcess, ExitTx, INTERNAL_ERROR_CODE, Init, ProcExit, Process, RUNSC_ROOT};
use crate::runsc::Runsc;
use crate::time::to_timestamp;
use crate::{debug, error};

/// `Options`: the shim's TOML config, read only from the `ConfigPath` of
/// the runtime options containerd passes, and the `options` field of
/// `state.json`. Unknown keys are ignored, including the Go shim's
/// `shim_cgroup` (never read, in Go either), `grouping` and
/// `enable_hibernate_server` (DESIGN §10 item 15).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Options {
    /// `io_uid`.
    #[serde(rename = "ioUid", alias = "io_uid")]
    pub io_uid: u32,
    /// `io_gid`.
    #[serde(rename = "ioGid", alias = "io_gid")]
    pub io_gid: u32,
    /// `binary_name`.
    #[serde(rename = "binaryName", alias = "binary_name")]
    pub binary_name: String,
    /// `root`.
    #[serde(rename = "root")]
    pub root: String,
    /// `log_level`.
    #[serde(rename = "logLevel", alias = "log_level")]
    pub log_level: String,
    /// `log_path`.
    #[serde(rename = "logPath", alias = "log_path")]
    pub log_path: String,
    /// `runsc_config`: extra runsc flags.
    #[serde(rename = "runscConfig", alias = "runsc_config")]
    pub runsc_config: Option<BTreeMap<String, String>>,
}

impl Options {
    /// Go's `%+v` of the struct.
    fn go_display(&self) -> String {
        let cfg = match &self.runsc_config {
            None => "map[]".to_string(),
            Some(m) => {
                let v: Vec<String> = m.iter().map(|(k, v)| format!("{k}:{v}")).collect();
                format!("map[{}]", v.join(" "))
            }
        };
        format!(
            "{{IoUID:{} IoGID:{} BinaryName:{} Root:{} LogLevel:{} LogPath:{} RunscConfig:{cfg}}}",
            self.io_uid, self.io_gid, self.binary_name, self.root, self.log_level, self.log_path,
        )
    }
}

fn decode_toml(path: &str) -> std::result::Result<Options, String> {
    let data = std::fs::read_to_string(path)
        .map_err(|e| ShimError::from_io(&e, "open", path).message().to_string())?;
    toml::from_str(&data).map_err(|e| format!("toml: {}", e.message()))
}

/// The shim options from a task's (or `shim start`'s) runtime options:
/// `runtimeoptions.v1.Options`, whose `ConfigPath` names the TOML file.
pub fn options_from_any(any: &prost_types::Any) -> Result<Options> {
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    if name != "runtimeoptions.v1.Options" {
        return Err(ShimError::msg(format!(
            "can't unmarshal type {} to output \"runtimeoptions.v1.Options\"",
            go_quote(&any.type_url)
        ))
        .wrap("unmarshal runtime options"));
    }
    let ro =
        <shim_protos::runtimeoptions::v1::Options as prost::Message>::decode(any.value.as_slice())
            .map_err(|e| ShimError::msg(e.to_string()).wrap("unmarshal runtime options"))?;
    if ro.config_path.is_empty() {
        return Ok(Options::default());
    }
    decode_toml(&ro.config_path).map_err(|e| {
        ShimError::msg(e).wrap(format!("decode config file {}", go_quote(&ro.config_path)))
    })
}

/// Where `start` saves the runtime options containerd gave it, for the
/// sandbox service (§12.4): `CreateSandbox` carries only the pod config.
pub const START_OPTIONS_FILE: &str = "runtime-options.pb";

/// The runtime options `start` saved in `bundle`, or `None`.
pub fn start_options(bundle: &str) -> Result<Option<Options>> {
    let path = format!("{bundle}/{START_OPTIONS_FILE}");
    let data = match crate::fsutil::read_file_nofollow(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ShimError::from_io(&e, "open", &path)),
    };
    let any = <prost_types::Any as prost::Message>::decode(data.as_slice())
        .map_err(|e| ShimError::msg(e.to_string()).wrap("unmarshal runtime options"))?;
    options_from_any(&any).map(Some)
}

/// `State`: `state.json` in the bundle, read by `delete`.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct State {
    /// The rootfs mount point.
    #[serde(default)]
    pub rootfs: String,
    /// The options the container was created with.
    #[serde(default)]
    pub options: Options,
}

impl State {
    /// `Load`.
    pub fn load(path: &str) -> Result<State> {
        let f = format!("{path}/state.json");
        let data = crate::fsutil::read_file_nofollow(&f)
            .map_err(|e| ShimError::from_io(&e, "open", &f))?;
        serde_json::from_slice(&data).map_err(|e| ShimError::msg(e.to_string()))
    }

    /// `Save`: mode 0644, not through a symlink.
    pub fn save(&self, path: &str) -> Result<()> {
        let f = format!("{path}/state.json");
        let data = serde_json::to_vec(self).map_err(|e| ShimError::msg(e.to_string()))?;
        crate::fsutil::write_file_nofollow(&f, &data, 0o644)
            .map_err(|e| ShimError::from_io(&e, "open", &f))
    }
}

/// `runsccmd.FormatShimLogPath`.
pub fn format_shim_log_path(path: &str, id: &str) -> String {
    let mut p = path.to_string();
    if p.ends_with('/') {
        p.push_str(&format!("runsc-shim-{id}.log"));
    }
    p.replace("%ID%", id)
}

/// `proc.NewRunsc`.
pub fn new_runsc(
    root: &str,
    bundle: &str,
    ns: &str,
    binary: &str,
    config: BTreeMap<String, String>,
    panic_log: String,
) -> Runsc {
    let root = if root.is_empty() { RUNSC_ROOT } else { root };
    Runsc {
        command: binary.to_string(),
        root: format!("{}/{ns}", root.trim_end_matches('/')),
        log: format!("{bundle}/log.json"),
        log_format: "json".into(),
        panic_log,
        config,
        debug: false,
        debug_log: String::new(),
    }
}

/// `Container`.
pub struct Container {
    /// The container id.
    pub id: String,
    /// The bundle path.
    pub bundle: String,
    /// The init process.
    pub task: Rc<Init>,
    processes: RefCell<HashMap<String, Rc<ExecProcess>>>,
}

impl Container {
    /// `Process(id)`.
    pub fn process(&self, id: &str) -> Result<Process> {
        if id.is_empty() {
            return Ok(Process::Init(self.task.clone()));
        }
        match self.processes.borrow().get(id) {
            Some(p) => Ok(Process::Exec(p.clone())),
            None => Err(ShimError::new(
                Kind::NotFound,
                format!("process does not exist {id}"),
            )),
        }
    }

    /// `All()`.
    fn all(&self) -> Vec<Process> {
        let mut v: Vec<Process> = self
            .processes
            .borrow()
            .values()
            .map(|p| Process::Exec(p.clone()))
            .collect();
        v.push(Process::Init(self.task.clone()));
        v
    }
}

/// The parts of a `CreateTaskRequest` that `NewContainer` uses.
pub struct ContainerConfig<'a> {
    /// The request.
    pub req: &'a api::CreateTaskRequest,
    /// Extra bind mounts for a workload container of a shim-mode pod
    /// (§12.3.1), added to its spec before `runsc create`.
    pub pod_mounts: Option<&'a dyn Fn(&mut serde_json::Value)>,
}

/// `runscService`.
pub struct Service {
    /// The shim's namespace (`-namespace`).
    pub namespace: String,
    containers: RefCell<HashMap<String, Rc<Container>>>,
    events: Sender,
    oom: Rc<Watcher>,
    exits: ExitTx,
    /// Processes whose `Start` is running, with an exit that arrived
    /// meanwhile. See [`HeldExits`].
    starting: Starting,
    unified: bool,
}

/// `(container id, process id)` of processes being started, each with the
/// exit held back until its start event is sent.
type Starting = Rc<RefCell<HashMap<(String, String), Option<ProcExit>>>>;

/// Holds back the exit of a process while its `Start` runs, so `TaskExit`
/// is never published before `TaskStart` / `TaskExecStarted`. The Go shim
/// has no such ordering (gVisor #18138); containerd's runc shim does the
/// same. Dropping it, after the start event or on any failure or
/// cancellation, puts a held exit back on the exit queue.
struct HeldExits {
    key: (String, String),
    starting: Starting,
    exits: ExitTx,
}

impl HeldExits {
    /// Starts holding exits for `key`, unless another `Start` already is.
    fn new(starting: &Starting, exits: &ExitTx, key: (String, String)) -> Option<HeldExits> {
        let mut m = starting.borrow_mut();
        if m.contains_key(&key) {
            return None;
        }
        m.insert(key.clone(), None);
        Some(HeldExits {
            key,
            starting: starting.clone(),
            exits: exits.clone(),
        })
    }
}

impl Drop for HeldExits {
    fn drop(&mut self) {
        let held = self.starting.borrow_mut().remove(&self.key).flatten();
        if let Some(e) = held {
            let _ = self.exits.send(e);
        }
    }
}

/// Holds `e` if its process is being started; otherwise returns it.
fn hold_if_starting(starting: &Starting, e: ProcExit) -> Option<ProcExit> {
    let mut m = starting.borrow_mut();
    match m.get_mut(&(e.container_id.clone(), e.id.clone())) {
        Some(slot) => {
            *slot = Some(e);
            None
        }
        None => Some(e),
    }
}

impl Service {
    /// `NewTaskService`: starts the exit loop.
    pub fn new(namespace: &str, events: Sender) -> Rc<Service> {
        let unified = crate::oom::is_unified();
        if !unified {
            error!("cgroup v1 is not supported; containers cannot be created on this host");
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let s = Rc::new(Service {
            namespace: namespace.to_string(),
            containers: RefCell::new(HashMap::new()),
            oom: Watcher::new(events.clone()),
            events,
            exits: tx,
            starting: Rc::default(),
            unified,
        });
        let s2 = Rc::downgrade(&s);
        tokio::task::spawn_local(async move {
            let mut rx = rx;
            while let Some(e) = rx.recv().await {
                let Some(s) = s2.upgrade() else { return };
                if let Some(e) = hold_if_starting(&s.starting, e) {
                    s.check_processes(e).await;
                }
            }
        });
        s
    }

    /// The OOM watcher.
    pub fn oom(&self) -> &Rc<Watcher> {
        &self.oom
    }

    /// Whether the host uses cgroup v2 only.
    pub fn unified(&self) -> bool {
        self.unified
    }

    /// The task containers.
    pub fn containers(&self) -> Vec<Rc<Container>> {
        self.containers.borrow().values().cloned().collect()
    }

    /// The number of containers.
    pub fn len(&self) -> usize {
        self.containers.borrow().len()
    }

    /// `getContainer`.
    pub fn get_container(&self, id: &str) -> Result<Rc<Container>> {
        self.containers.borrow().get(id).cloned().ok_or_else(|| {
            ShimError::status(
                ttrpc_lite::Code::NotFound,
                "container not created: not found",
            )
        })
    }

    async fn send(&self, e: Event) {
        self.events.send(e).await;
    }

    /// `Create`.
    pub async fn create(
        &self,
        ctx: &Ctx,
        ns: &str,
        conf: ContainerConfig<'_>,
    ) -> Result<api::CreateTaskResponse> {
        if !self.unified {
            return Err(ShimError::new(
                Kind::FailedPrecondition,
                "cgroup v1 is not supported",
            ));
        }
        let r = conf.req;
        let c = self.new_container(ctx, ns, &conf).await?;
        let c = Rc::new(c);
        self.containers.borrow_mut().insert(r.id.clone(), c.clone());
        let pid = c.task.pid();
        if pid > 0 {
            let cg = crate::oom::pid_group_path(pid)
                .and_then(|p| crate::oom::verify_group_path(&p).map(|_| p));
            let cg_path =
                cg.map_err(|e| ShimError::msg(e).wrap(format!("loading cgroup for {pid}")))?;
            let pod_parent =
                oci_rewrite::has_pod_cgroup_parent_with(Path::new(&r.bundle), &cg_path, &oci_log);
            self.oom.add(&r.id, &cg_path, pod_parent);
        }
        Ok(api::CreateTaskResponse { pid: pid as u32 })
    }

    /// `NewContainer`.
    async fn new_container(
        &self,
        ctx: &Ctx,
        ns: &str,
        conf: &ContainerConfig<'_>,
    ) -> Result<Container> {
        let r = conf.req;
        if ns.is_empty() {
            return Err(
                ShimError::new(Kind::FailedPrecondition, "namespace is required")
                    .wrap("create namespace"),
            );
        }
        let opts = match &r.options {
            Some(any) => options_from_any(any)?,
            None => Options::default(),
        };
        if !opts.log_level.is_empty() {
            let l = crate::log::Level::parse(&opts.log_level).map_err(ShimError::msg)?;
            crate::log::set_level(l);
        }
        if !opts.log_path.is_empty() {
            let log_path = format_shim_log_path(&opts.log_path, &r.id);
            let dir = Path::new(&log_path)
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default();
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(&dir).map_err(|e| {
                    ShimError::from_io(&e, "mkdir", &dir.to_string_lossy())
                        .wrap("failed to create log dir")
                })?;
            }
            let f = std::fs::File::create(&log_path).map_err(|e| {
                ShimError::from_io(&e, "open", &log_path).wrap("failed to create log file")
            })?;
            crate::log::add_output(f);
            debug!("Create runsc container");
            debug!("***************************");
            let args: Vec<String> = std::env::args().collect();
            debug!("Args: [{}]", args.join(" "));
            debug!("PID: {}", std::process::id());
            debug!("ID: {}", r.id);
            debug!("Options: {}", opts.go_display());
            debug!("Bundle: {}", r.bundle);
            debug!("Terminal: {}", r.terminal);
            debug!("stdin: {}", r.stdin);
            debug!("stdout: {}", r.stdout);
            debug!("stderr: {}", r.stderr);
            debug!("***************************");
        }
        let st = State {
            rootfs: format!("{}/rootfs", r.bundle),
            options: opts.clone(),
        };
        st.save(&r.bundle)?;
        {
            use std::os::unix::fs::DirBuilderExt;
            if let Err(e) = std::fs::DirBuilder::new().mode(0o711).create(&st.rootfs)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(ShimError::from_io(&e, "mkdir", &st.rootfs));
            }
        }
        let rootfs = st.rootfs.clone();
        let mounts: Vec<rootfs_mount::Mount> = r
            .rootfs
            .iter()
            .map(|m| rootfs_mount::Mount {
                mount_type: m.r#type.clone(),
                source: m.source.clone(),
                target: String::new(),
                options: m.options.clone(),
            })
            .collect();
        let mount_result = {
            let rootfs = rootfs.clone();
            tokio::task::spawn_blocking(move || {
                for m in &mounts {
                    if let Err(e) = m.mount(Path::new(&rootfs)) {
                        let err = ShimError::msg(e.to_string())
                            .wrap(format!("failed to mount rootfs component {m}"));
                        let _ = rootfs_mount::unmount_all(Path::new(&rootfs), 0).map_err(|e| {
                            crate::warn!("failed to cleanup rootfs mount: {e}");
                        });
                        return Err(err);
                    }
                }
                Ok(())
            })
            .await
            .map_err(|e| ShimError::msg(e.to_string()))?
        };
        mount_result?;
        let r2 = self
            .new_init_and_create(ctx, ns, conf, &opts, &rootfs)
            .await;
        match r2 {
            Ok(task) => Ok(Container {
                id: r.id.clone(),
                bundle: r.bundle.clone(),
                task,
                processes: RefCell::new(HashMap::new()),
            }),
            Err(e) => {
                let rootfs = rootfs.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = rootfs_mount::unmount_all(Path::new(&rootfs), 0) {
                        crate::warn!("failed to cleanup rootfs mount: {e}");
                    }
                })
                .await;
                Err(e)
            }
        }
    }

    /// `newInit` + `process.Create`.
    async fn new_init_and_create(
        &self,
        ctx: &Ctx,
        ns: &str,
        conf: &ContainerConfig<'_>,
        opts: &Options,
        rootfs: &str,
    ) -> Result<Rc<Init>> {
        let r = conf.req;
        let bundle = Path::new(&r.bundle);
        let mut spec = oci_rewrite::read_spec(bundle)
            .map_err(|e| ShimError::msg(e.to_string()).wrap("read oci spec"))?;
        check_terminal(r.terminal, &spec)?;
        // Pod-file mounts (shim mode, §12.3.1) go in first, so that
        // configureShm sees the pod's /dev/shm.
        let mut pod_updated = false;
        if let Some(f) = conf.pod_mounts {
            let before = spec.clone();
            f(&mut spec);
            pod_updated = before != spec;
        }
        let volumes_updated = {
            let mut s2 = spec.clone();
            let r = tokio::task::spawn_blocking(move || {
                let r = oci_rewrite::update_volume_annotations_with(
                    &mut s2,
                    Path::new(oci_rewrite::KUBELET_PODS_DIR),
                    &oci_log,
                );
                (r, s2)
            })
            .await
            .map_err(|e| ShimError::msg(e.to_string()))?;
            let (res, s2) = r;
            let u =
                res.map_err(|e| ShimError::msg(e.to_string()).wrap("update volume annotations"))?;
            spec = s2;
            u
        };
        let mut updated = pod_updated || volumes_updated;
        updated = oci_rewrite::set_pod_cgroup(&mut spec) || updated;
        if updated {
            oci_rewrite::write_spec(bundle, &spec).map_err(|e| ShimError::msg(e.to_string()))?;
        }
        let runtime = new_runsc(
            &opts.root,
            &r.bundle,
            ns,
            &opts.binary_name,
            opts.runsc_config.clone().unwrap_or_default(),
            oci_rewrite::panic_log_path(&spec),
        );
        let stdio = Stdio {
            stdin: r.stdin.clone(),
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            terminal: r.terminal,
        };
        let p = Init::new(
            InitConfig {
                id: r.id.clone(),
                bundle: r.bundle.clone(),
                rootfs: rootfs.to_string(),
                runtime,
                stdio: stdio.clone(),
                io_uid: opts.io_uid,
                io_gid: opts.io_gid,
                sandbox: owns_sandbox(oci_rewrite::spec_container_type(&spec)),
                pod_sandbox: oci_rewrite::spec_container_type(&spec)
                    == oci_rewrite::ContainerType::Sandbox,
                user_log: oci_rewrite::user_log_path(&spec),
                fuse_abort: oci_rewrite::fuse_abort_on_teardown(&spec, bundle),
                lifecycle_cpu_limit_may_apply: oci_rewrite::lifecycle_cpu_limit_may_apply(&spec),
                k8s_pod_uid: oci_rewrite::pod_uid(&spec, bundle).unwrap_or_default(),
            },
            self.exits.clone(),
        );
        p.create(
            ctx,
            &CreateConfig {
                id: r.id.clone(),
                bundle: r.bundle.clone(),
                stdio,
            },
        )
        .await?;
        Ok(p)
    }

    /// `Start`.
    pub async fn start(&self, ctx: &Ctx, r: &api::StartRequest) -> Result<api::StartResponse> {
        let c = self.get_container(&r.id)?;
        let p = c.process(&r.exec_id)?;
        let id = if r.exec_id.is_empty() {
            &r.id
        } else {
            &r.exec_id
        };
        // Released when this returns, after the start event is queued.
        let _held = HeldExits::new(&self.starting, &self.exits, (r.id.clone(), id.clone()));
        p.start(ctx).await?;
        let pid = p.pid().await as u32;
        if r.exec_id.is_empty() {
            self.send(Event::Start(ev::TaskStart {
                container_id: r.id.clone(),
                pid,
            }))
            .await;
        } else {
            self.send(Event::ExecStarted(ev::TaskExecStarted {
                container_id: r.id.clone(),
                exec_id: r.exec_id.clone(),
                pid,
            }))
            .await;
        }
        Ok(api::StartResponse { pid })
    }

    /// `Delete`.
    pub async fn delete(&self, ctx: &Ctx, r: &api::DeleteRequest) -> Result<api::DeleteResponse> {
        let c = self.get_container(&r.id)?;
        let p = c.process(&r.exec_id)?;
        p.delete(ctx).await?;
        if r.exec_id.is_empty() {
            self.containers.borrow_mut().remove(&r.id);
        } else {
            c.processes.borrow_mut().remove(&r.exec_id);
        }
        Ok(api::DeleteResponse {
            exit_status: p.exit_status().await as u32,
            exited_at: Some(to_timestamp(p.exited_at().await)),
            pid: p.pid().await as u32,
        })
    }

    /// `Exec`.
    pub async fn exec(&self, ctx: &Ctx, r: &api::ExecProcessRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        if c.process(&r.exec_id).is_ok() {
            return Err(ShimError::status(
                ttrpc_lite::Code::AlreadyExists,
                format!("id {}: already exists", r.exec_id),
            ));
        }
        c.task.check_exec(ctx).await?;
        let spec = r.spec.as_ref().map(|a| a.value.clone()).unwrap_or_default();
        if spec.is_empty() {
            return Err(ShimError::msg("unexpected end of JSON input"));
        }
        let p = ExecProcess::new(
            c.task.clone(),
            &c.bundle,
            ExecConfig {
                id: r.exec_id.clone(),
                stdio: Stdio {
                    stdin: r.stdin.clone(),
                    stdout: r.stdout.clone(),
                    stderr: r.stderr.clone(),
                    terminal: r.terminal,
                },
                spec,
            },
        )?;
        c.processes
            .borrow_mut()
            .insert(r.exec_id.clone(), p.clone());
        self.send(Event::ExecAdded(ev::TaskExecAdded {
            container_id: r.id.clone(),
            exec_id: p.id.clone(),
        }))
        .await;
        Ok(())
    }

    /// `ResizePty`.
    pub async fn resize_pty(&self, r: &api::ResizePtyRequest) -> Result<()> {
        let c = self.get_container(&r.id).map_err(|_| {
            ShimError::status(
                ttrpc_lite::Code::FailedPrecondition,
                "container must be created: failed precondition",
            )
        })?;
        let p = c.process(&r.exec_id)?;
        p.resize(r.width as u16, r.height as u16).await
    }

    /// `State`.
    pub async fn state(&self, ctx: &Ctx, r: &api::StateRequest) -> Result<api::StateResponse> {
        let c = self.get_container(&r.id)?;
        let p = match c.process(&r.exec_id) {
            Ok(p) => p,
            Err(e) => {
                debug!("State failed to find process: {}", e.message());
                return Err(e);
            }
        };
        let st = match p.status(ctx).await {
            Ok(s) => s,
            Err(e) => {
                debug!("State failed: {}", e.message());
                return Err(e);
            }
        };
        let status = match st.as_str() {
            "created" => TaskStatus::Created,
            "running" => TaskStatus::Running,
            "stopped" => TaskStatus::Stopped,
            "pausing" => TaskStatus::Pausing,
            "paused" => TaskStatus::Paused,
            _ => TaskStatus::Unknown,
        };
        let sio = p.stdio().clone();
        Ok(api::StateResponse {
            id: p.id().to_string(),
            bundle: c.bundle.clone(),
            pid: p.pid().await as u32,
            status: status as i32,
            stdin: sio.stdin,
            stdout: sio.stdout,
            stderr: sio.stderr,
            terminal: sio.terminal,
            exit_status: p.exit_status().await as u32,
            exited_at: Some(to_timestamp(p.exited_at().await)),
            exec_id: String::new(),
        })
    }

    /// `Pause`.
    pub async fn pause(&self, ctx: &Ctx, r: &api::PauseRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        c.task.pause(ctx).await?;
        self.send(Event::Paused(ev::TaskPaused {
            container_id: c.id.clone(),
        }))
        .await;
        Ok(())
    }

    /// `Resume`.
    pub async fn resume(&self, ctx: &Ctx, r: &api::ResumeRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        c.task.resume(ctx).await?;
        self.send(Event::Resumed(ev::TaskResumed {
            container_id: c.id.clone(),
        }))
        .await;
        Ok(())
    }

    /// `Kill`.
    pub async fn kill(&self, ctx: &Ctx, r: &api::KillRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        let p = match c.process(&r.exec_id) {
            Ok(p) => p,
            Err(e) => {
                debug!("Kill failed: {}", e.message());
                return Err(e);
            }
        };
        p.kill(ctx, r.signal, r.all).await
    }

    /// `Pids`.
    pub async fn pids(&self, ctx: &Ctx, r: &api::PidsRequest) -> Result<api::PidsResponse> {
        let c = self.get_container(&r.id)?;
        let id = c.id.clone();
        let ps = if c.task.is_exited() {
            Vec::new()
        } else {
            c.task
                .runtime_call(ctx, |ctx, rt| async move { rt.ps(&ctx, &id).await })
                .await?
        };
        let ps = with_init_pid(ps, c.task.pid());
        let execs: Vec<Rc<ExecProcess>> = c.processes.borrow().values().cloned().collect();
        let mut processes = Vec::new();
        for pid in ps {
            let pid = pid as u32;
            let mut info = ProcessInfo { pid, info: None };
            for p in &execs {
                if p.pid().await as u32 == pid {
                    info.info = Some(shim_protos::to_any(&shim_protos::runc::ProcessDetails {
                        exec_id: p.id.clone(),
                    }));
                    break;
                }
            }
            processes.push(info);
        }
        Ok(api::PidsResponse { processes })
    }

    /// `CloseIO`.
    pub async fn close_io(&self, r: &api::CloseIoRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        let p = c.process(&r.exec_id)?;
        p.close_stdin();
        Ok(())
    }

    /// `Connect`.
    pub fn connect(&self, r: &api::ConnectRequest) -> api::ConnectResponse {
        let pid = self.get_container(&r.id).map(|c| c.task.pid()).unwrap_or(0);
        api::ConnectResponse {
            shim_pid: std::process::id(),
            task_pid: pid as u32,
            version: String::new(),
        }
    }

    /// `Shutdown`.
    pub fn shutdown(&self) -> Result<()> {
        let n = self.containers.borrow().len();
        if n > 0 {
            return Err(ShimError::msg(format!(
                "shim still servicing {n} containers"
            )));
        }
        Ok(())
    }

    /// `Stats`.
    pub async fn stats(&self, ctx: &Ctx, r: &api::StatsRequest) -> Result<api::StatsResponse> {
        let c = self.get_container(&r.id)?;
        let s = match c.task.stats(ctx, &c.id).await {
            Ok(s) => s,
            Err(e) => {
                debug!("Stats error, id: {}: {}", c.id, e.message());
                return Err(e);
            }
        };
        Ok(api::StatsResponse {
            stats: Some(shim_protos::to_any(&v2_metrics(&s))),
        })
    }

    /// `Update`.
    pub async fn update(&self, ctx: &Ctx, r: &api::UpdateTaskRequest) -> Result<()> {
        let c = self.get_container(&r.id)?;
        if r.resources.is_none() {
            return Err(ShimError::new(
                Kind::InvalidArgument,
                "resources are required",
            ));
        }
        c.task.update(ctx, r.resources.as_ref()).await
    }

    /// `Wait`.
    pub async fn wait(&self, r: &api::WaitRequest) -> Result<api::WaitResponse> {
        let c = self.get_container(&r.id)?;
        let p = c.process(&r.exec_id)?;
        p.wait().await;
        let res = api::WaitResponse {
            exit_status: p.exit_status().await as u32,
            exited_at: Some(to_timestamp(p.exited_at().await)),
        };
        if let Some(t) = &res.exited_at {
            debug!(
                "Wait succeeded, response: &{{ExitStatus:{} ExitedAt:seconds:{} nanos:{}}}",
                res.exit_status, t.seconds, t.nanos
            );
        }
        Ok(res)
    }

    /// `checkProcesses`.
    async fn check_processes(&self, mut e: ProcExit) {
        let found = {
            let cs = self.containers.borrow();
            cs.get(&e.container_id)
                .and_then(|c| c.all().into_iter().find(|p| p.id() == e.id))
        };
        let Some(p) = found else { return };
        let is_init = matches!(p, Process::Init(_));
        if let Process::Init(ip) = &p {
            debug!("Container init process exited, killing all container processes");
            ip.kill_all(&Ctx::background()).await;
        }
        let oom = if is_init {
            self.oom.is_oom(&e.container_id)
        } else {
            OomStatus::NotKilled
        };
        if oom.killed() && e.status == INTERNAL_ERROR_CODE {
            e.status = 128 + libc::SIGKILL;
        }
        p.set_exited(e.status).await;
        if oom == OomStatus::KilledUnpublished {
            self.send(Event::Oom(ev::TaskOom {
                container_id: e.container_id.clone(),
            }))
            .await;
        }
        let pid = p.pid().await as u32;
        let exited_at = Some(to_timestamp(p.exited_at().await));
        self.send(Event::Exit(ev::TaskExit {
            container_id: e.container_id.clone(),
            id: p.id().to_string(),
            pid,
            exit_status: e.status as u32,
            exited_at,
        }))
        .await;
    }
}

/// Logs what the spec helpers log, at their level.
pub fn oci_log(level: oci_rewrite::LogLevel, msg: &str) {
    let l = match level {
        oci_rewrite::LogLevel::Info => crate::log::Level::Info,
        oci_rewrite::LogLevel::Warn => crate::log::Level::Warn,
        oci_rewrite::LogLevel::Error => crate::log::Level::Error,
    };
    crate::log::log(l, &[], format_args!("{msg}"));
}

/// `getV2Stats`.
pub fn v2_metrics(s: &crate::runsc::Stats) -> shim_protos::cgroups_v2::Metrics {
    use shim_protos::cgroups_v2 as v2;
    v2::Metrics {
        cpu: Some(v2::CpuStat {
            usage_usec: s.cpu.usage.total / 1000,
            user_usec: s.cpu.usage.user / 1000,
            system_usec: s.cpu.usage.kernel / 1000,
            nr_periods: s.cpu.throttling.periods,
            nr_throttled: s.cpu.throttling.throttled_periods,
            throttled_usec: s.cpu.throttling.throttled_time / 1000,
            ..Default::default()
        }),
        memory: Some(v2::MemoryStat {
            usage: s.memory.usage.usage,
            usage_limit: s.memory.usage.limit,
            swap_usage: s.memory.swap.usage,
            swap_limit: s.memory.swap.limit,
            slab: s.memory.kernel.usage,
            file: s.memory.cache,
            ..Default::default()
        }),
        pids: Some(v2::PidsStat {
            current: s.pids.current,
            limit: s.pids.limit,
        }),
        ..Default::default()
    }
}

/// Whether the container is its sandbox's root, the one whose stdio goes to
/// `runsc create`. Deviation from Go (DESIGN §10.1 item 5): Go checks for the
/// CRI `sandbox` type only, so a container without a CRI annotation (`ctr
/// run`, BuildKit) has its stdio given to `runsc start`, which ignores it for
/// a root container (gVisor #12198). An unannotated container is always a
/// root container, as upstream PR #12873 also treats it.
/// `runsc ps` lists nothing for a container that is created but not
/// started, or has exited but is not deleted. containerd reads an empty
/// list, when it reloads shims after a restart, as a shim with no task and
/// cleans it up as leaked: the container is then reported with exit 255
/// and reason Unknown instead of its real status (seen on k3s). So the
/// init pid is listed whenever there is one.
fn with_init_pid(mut ps: Vec<i64>, init_pid: i32) -> Vec<i64> {
    if ps.is_empty() && init_pid > 0 {
        ps.push(i64::from(init_pid));
    }
    ps
}

/// Rejects a terminal the root container's spec does not ask for. `runsc
/// create` sends the pty master only when `process.terminal` is set, so the
/// console wait would only time out, after `runsc create` itself has waited
/// out its output pipe: 35 s in all, with an unhelpful error. The Go shim
/// hangs forever (gVisor #18137). runc rejects the same mismatch.
/// Subcontainers send the master whenever a console socket is given.
fn check_terminal(terminal: bool, spec: &serde_json::Value) -> Result<()> {
    let spec_terminal = spec
        .get("process")
        .and_then(|p| p.get("terminal"))
        .and_then(|t| t.as_bool())
        .unwrap_or(false);
    if terminal && !spec_terminal && owns_sandbox(oci_rewrite::spec_container_type(spec)) {
        return Err(ShimError::new(
            Kind::InvalidArgument,
            "a terminal was requested, but the container spec has process.terminal=false",
        ));
    }
    Ok(())
}

fn owns_sandbox(t: oci_rewrite::ContainerType) -> bool {
    matches!(
        t,
        oci_rewrite::ContainerType::Sandbox | oci_rewrite::ContainerType::Unspecified
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn unannotated_container_owns_its_sandbox() {
        use oci_rewrite::ContainerType as T;
        assert!(super::owns_sandbox(T::Sandbox));
        assert!(super::owns_sandbox(T::Unspecified));
        assert!(!super::owns_sandbox(T::Container));
        assert!(!super::owns_sandbox(T::Unknown));
    }

    #[test]
    fn pids_never_empty_while_a_task_exists() {
        assert_eq!(super::with_init_pid(vec![], 42), vec![42]);
        assert_eq!(super::with_init_pid(vec![7, 8], 42), vec![7, 8]);
        assert!(super::with_init_pid(vec![], 0).is_empty());
    }

    #[test]
    fn terminal_must_match_root_spec() {
        use serde_json::json;
        let root = |t: bool| json!({"process": {"terminal": t}});
        assert!(super::check_terminal(true, &root(false)).is_err());
        assert!(super::check_terminal(true, &json!({})).is_err());
        assert!(super::check_terminal(true, &root(true)).is_ok());
        assert!(super::check_terminal(false, &root(false)).is_ok());
        // A subcontainer gets the master whenever a socket is given.
        let sub = json!({
            "process": {"terminal": false},
            "annotations": {"io.kubernetes.cri.container-type": "container"},
        });
        assert!(super::check_terminal(true, &sub).is_ok());
    }

    fn exit(c: &str, id: &str, status: i32) -> super::ProcExit {
        super::ProcExit {
            container_id: c.into(),
            id: id.into(),
            status,
        }
    }

    // An exit that arrives while its process is being started is held, and
    // queued again once the start is over; other exits pass through.
    #[test]
    fn exit_is_held_until_start_finishes() {
        let starting = super::Starting::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let held = super::HeldExits::new(&starting, &tx, ("c1".into(), "e1".into())).unwrap();
        // A second Start of the same process does not take over.
        assert!(super::HeldExits::new(&starting, &tx, ("c1".into(), "e1".into())).is_none());

        assert!(super::hold_if_starting(&starting, exit("c1", "e1", 3)).is_none());
        let other = super::hold_if_starting(&starting, exit("c1", "e2", 4)).unwrap();
        assert_eq!(other.id, "e2");
        // Same exec id in another container is not held.
        assert!(super::hold_if_starting(&starting, exit("c2", "e1", 5)).is_some());
        assert!(rx.try_recv().is_err());

        drop(held);
        let e = rx.try_recv().unwrap();
        assert_eq!(
            (e.container_id.as_str(), e.id.as_str(), e.status),
            ("c1", "e1", 3)
        );
        assert!(starting.borrow().is_empty());
        // Nothing is held any more.
        assert!(super::hold_if_starting(&starting, exit("c1", "e1", 6)).is_some());
    }

    #[test]
    fn nothing_queued_when_no_exit_was_held() {
        let starting = super::Starting::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        drop(super::HeldExits::new(
            &starting,
            &tx,
            ("c1".into(), "c1".into()),
        ));
        assert!(rx.try_recv().is_err());
        assert!(starting.borrow().is_empty());
    }

    use super::*;

    #[test]
    fn shim_log_path() {
        assert_eq!(
            format_shim_log_path("/var/log/", "c1"),
            "/var/log/runsc-shim-c1.log"
        );
        assert_eq!(
            format_shim_log_path("/var/log/%ID%/shim.log", "c1"),
            "/var/log/c1/shim.log"
        );
        assert_eq!(
            format_shim_log_path("/x/%ID%/", "c"),
            "/x/c/runsc-shim-c.log"
        );
    }

    #[test]
    fn options_toml_and_state_json() {
        let o: Options = toml::from_str(
            "log_level = \"debug\"\nbinary_name = \"/usr/bin/runsc\"\nunknown = 1\nshim_cgroup = \"/x\"\ngrouping = true\nenable_hibernate_server = true\n[runsc_config]\nplatform = \"systrap\"\n",
        )
        .unwrap();
        assert_eq!(o.binary_name, "/usr/bin/runsc");
        let st = State {
            rootfs: "/b/rootfs".into(),
            options: Options::default(),
        };
        assert_eq!(
            serde_json::to_string(&st).unwrap(),
            "{\"rootfs\":\"/b/rootfs\",\"options\":{\"ioUid\":0,\"ioGid\":0,\"binaryName\":\"\",\"root\":\"\",\"logLevel\":\"\",\"logPath\":\"\",\"runscConfig\":null}}"
        );
        let st: State = serde_json::from_str(
            &serde_json::to_string(&State {
                rootfs: "r".into(),
                options: o.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st.options.runsc_config.unwrap().get("platform").unwrap(),
            "systrap"
        );
        assert_eq!(
            o.go_display(),
            "{IoUID:0 IoGID:0 BinaryName:/usr/bin/runsc Root: LogLevel:debug LogPath: RunscConfig:map[platform:systrap]}"
        );
    }

    #[test]
    fn runsc_root() {
        let r = new_runsc("", "/b", "k8s.io", "", BTreeMap::new(), String::new());
        assert_eq!(
            (r.root.as_str(), r.log.as_str()),
            ("/run/containerd/runsc/k8s.io", "/b/log.json")
        );
    }
}
