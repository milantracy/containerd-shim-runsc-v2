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

//! The shim daemon (containerd `pkg/shim/shim.go` `run`): the ttrpc task
//! and sandbox services, signals, and shutdown. The Go shim routes calls
//! through `shimRedirector` so that a build can plug in a task-service
//! extension (`extension.NewExtension`); this shim has no extension point,
//! so the services are called directly.

use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::time::Duration;

use shim_protos::sandbox as sb;
use shim_protos::task as api;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use ttrpc_lite::{Context, Server, Service as TtrpcService, Status};

use crate::ctx::Ctx;
use crate::errdefs::{Kind, Result, ShimError};
use crate::events::{Publisher, start_forwarder};
use crate::flags::Flags;
use crate::sandbox::Sandbox;
use crate::service::{ContainerConfig, Service};
use crate::{debug, manager};

/// `google.protobuf.Empty`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Empty {}

/// The services behind the ttrpc server.
pub struct Shim {
    /// The task service.
    pub svc: Rc<Service>,
    /// The sandbox controller.
    pub sandbox: Rc<Sandbox>,
    shutdown: watch::Sender<bool>,
}

impl Shim {
    fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }
}

fn ctx_of(c: &Context) -> Ctx {
    Ctx::with_request_deadline(c.deadline)
}

fn st<T>(r: Result<T>) -> std::result::Result<T, Status> {
    r.map_err(|e| e.to_status())
}

macro_rules! method {
    ($svc:ident, $shim:ident, $name:literal, $req:ty, |$s:ident, $ctx:ident, $r:ident| $body:expr) => {{
        let sh = $shim.clone();
        $svc = $svc.unary($name, move |c: Context, $r: $req| {
            let $s = sh.clone();
            async move {
                let $ctx = ctx_of(&c);
                let _ = &$ctx;
                $body
            }
        });
    }};
}

/// `task.RegisterTTRPCTaskService`.
fn task_service(shim: &Rc<Shim>) -> TtrpcService {
    let mut svc = TtrpcService::new("containerd.task.v3.Task");
    method!(svc, shim, "Create", api::CreateTaskRequest, |s, ctx, r| {
        debug!(
            "Create, id: {}, bundle: {}",
            r.id,
            crate::log::go_quote(&r.bundle)
        );
        let pod = s.sandbox.pod_mounts_for(&r);
        let conf = ContainerConfig {
            req: &r,
            pod_mounts: pod.as_ref().map(|f| f as &dyn Fn(&mut serde_json::Value)),
        };
        st(s.svc.create(&ctx, &s.svc.namespace, conf).await)
    });
    method!(svc, shim, "Start", api::StartRequest, |s, ctx, r| {
        debug!("Start, id: {}, execID: {}", r.id, r.exec_id);
        st(s.svc.start(&ctx, &r).await)
    });
    method!(svc, shim, "Delete", api::DeleteRequest, |s, ctx, r| {
        debug!("Delete, id: {}, execID: {}", r.id, r.exec_id);
        let res = st(s.svc.delete(&ctx, &r).await);
        if res.is_ok() && s.sandbox.should_exit(&s.svc) {
            s.shutdown();
        }
        res
    });
    method!(svc, shim, "Exec", api::ExecProcessRequest, |s, ctx, r| {
        debug!("Exec, id: {}, execID: {}", r.id, r.exec_id);
        st(s.svc.exec(&ctx, &r).await.map(|_| Empty {}))
    });
    method!(
        svc,
        shim,
        "ResizePty",
        api::ResizePtyRequest,
        |s, ctx, r| {
            debug!(
                "ResizePty, id: {}, execID: {}, dimension: {}x{}",
                r.id, r.exec_id, r.height, r.width
            );
            st(s.svc.resize_pty(&r).await.map(|_| Empty {}))
        }
    );
    method!(svc, shim, "State", api::StateRequest, |s, ctx, r| {
        debug!("State, id: {}, execID: {}", r.id, r.exec_id);
        st(s.svc.state(&ctx, &r).await)
    });
    method!(svc, shim, "Pause", api::PauseRequest, |s, ctx, r| {
        debug!("Pause, id: {}", r.id);
        st(s.svc.pause(&ctx, &r).await.map(|_| Empty {}))
    });
    method!(svc, shim, "Resume", api::ResumeRequest, |s, ctx, r| {
        debug!("Resume, id: {}", r.id);
        st(s.svc.resume(&ctx, &r).await.map(|_| Empty {}))
    });
    method!(svc, shim, "Kill", api::KillRequest, |s, ctx, r| {
        debug!(
            "Kill, id: {}, execID: {}, signal: {}, all: {}",
            r.id, r.exec_id, r.signal, r.all
        );
        st(s.svc.kill(&ctx, &r).await.map(|_| Empty {}))
    });
    method!(svc, shim, "Pids", api::PidsRequest, |s, ctx, r| {
        debug!("Pids, id: {}", r.id);
        st(s.svc.pids(&ctx, &r).await)
    });
    method!(svc, shim, "CloseIO", api::CloseIoRequest, |s, ctx, r| {
        debug!(
            "CloseIO, id: {}, execID: {}, stdin: {}",
            r.id, r.exec_id, r.stdin
        );
        st(s.svc.close_io(&r).await.map(|_| Empty {}))
    });
    method!(
        svc,
        shim,
        "Checkpoint",
        api::CheckpointTaskRequest,
        |s, ctx, r| {
            debug!("Checkpoint, id: {}", r.id);
            let _ = &s;
            st::<Empty>(Err(ShimError::sentinel(Kind::NotImplemented)))
        }
    );
    method!(svc, shim, "Connect", api::ConnectRequest, |s, ctx, r| {
        debug!("Connect, id: {}", r.id);
        Ok::<_, Status>(s.svc.connect(&r))
    });
    method!(svc, shim, "Shutdown", api::ShutdownRequest, |s, ctx, r| {
        debug!("Shutdown, id: {}", r.id);
        if let Err(e) = s.svc.shutdown() {
            debug!("Shutdown, shim did not shutdown due to: {}", e.message());
            return Ok(Empty {});
        }
        if s.sandbox.blocks_shutdown() {
            debug!("Shutdown, shim did not shutdown due to: sandbox is not shut down");
            return Ok(Empty {});
        }
        s.shutdown();
        Ok::<_, Status>(Empty {})
    });
    method!(svc, shim, "Stats", api::StatsRequest, |s, ctx, r| {
        debug!("Stats, id: {}", r.id);
        st(s.svc.stats(&ctx, &r).await)
    });
    method!(svc, shim, "Update", api::UpdateTaskRequest, |s, ctx, r| {
        debug!("Update, id: {}", r.id);
        st(s.svc.update(&ctx, &r).await.map(|_| Empty {}))
    });
    method!(svc, shim, "Wait", api::WaitRequest, |s, ctx, r| {
        debug!("Wait, id: {}, execID: {}", r.id, r.exec_id);
        st(s.svc.wait(&r).await)
    });
    svc
}

/// `api.RegisterTTRPCSandboxService`.
fn sandbox_service(shim: &Rc<Shim>) -> TtrpcService {
    let mut svc = TtrpcService::new("containerd.runtime.sandbox.v1.Sandbox");
    method!(
        svc,
        shim,
        "CreateSandbox",
        sb::CreateSandboxRequest,
        |s, ctx, r| {
            debug!("CreateSandbox, id: {}", r.sandbox_id);
            st(s.sandbox.create(&ctx, &s.svc, &r).await)
        }
    );
    method!(
        svc,
        shim,
        "StartSandbox",
        sb::StartSandboxRequest,
        |s, ctx, r| {
            debug!("StartSandbox, id: {}", r.sandbox_id);
            st(s.sandbox.start(&ctx, &s.svc, &r).await)
        }
    );
    method!(svc, shim, "Platform", sb::PlatformRequest, |s, ctx, r| {
        debug!("Platform, id: {}", r.sandbox_id);
        st(s.sandbox.platform(&r))
    });
    method!(
        svc,
        shim,
        "StopSandbox",
        sb::StopSandboxRequest,
        |s, ctx, r| {
            debug!("StopSandbox, id: {}", r.sandbox_id);
            st(s.sandbox.stop(&ctx, &s.svc, &r).await)
        }
    );
    method!(
        svc,
        shim,
        "WaitSandbox",
        sb::WaitSandboxRequest,
        |s, ctx, r| {
            debug!("WaitSandbox, id: {}", r.sandbox_id);
            st(s.sandbox.wait(&r).await)
        }
    );
    method!(
        svc,
        shim,
        "SandboxStatus",
        sb::SandboxStatusRequest,
        |s, ctx, r| {
            debug!("SandboxStatus, id: {}", r.sandbox_id);
            st(s.sandbox.status(&ctx, &r).await)
        }
    );
    method!(svc, shim, "PingSandbox", sb::PingRequest, |s, ctx, r| {
        debug!("PingSandbox, id: {}", r.sandbox_id);
        st(s.sandbox.ping(&r))
    });
    method!(
        svc,
        shim,
        "ShutdownSandbox",
        sb::ShutdownSandboxRequest,
        |s, ctx, r| {
            debug!("ShutdownSandbox, id: {}", r.sandbox_id);
            let res = st(s.sandbox.shutdown(&ctx, &s.svc, &r).await);
            if res.is_ok() && s.sandbox.should_exit(&s.svc) {
                s.shutdown();
            }
            res
        }
    );
    method!(
        svc,
        shim,
        "SandboxMetrics",
        sb::SandboxMetricsRequest,
        |s, ctx, r| {
            debug!("SandboxMetrics, id: {}", r.sandbox_id);
            st(s.sandbox.metrics(&ctx, &r).await)
        }
    );
    svc
}

fn teardown_log(l: teardown::Level, args: std::fmt::Arguments<'_>) {
    let l = match l {
        teardown::Level::Warn => crate::log::Level::Warn,
        teardown::Level::Info => crate::log::Level::Info,
        teardown::Level::Debug => crate::log::Level::Debug,
    };
    crate::log::log(l, &[], args);
}

/// `openLog`: opens the bundle's `log` FIFO for writing and makes it
/// stderr. containerd opens the read side before starting the daemon; if it
/// has not yet, the open blocks as Go's does. The fd is then made
/// non-blocking, so a stalled reader loses log lines instead of stalling
/// the shim.
fn open_log() -> Result<()> {
    use rustix::fs::{Mode, OFlags};
    let fd = match rustix::fs::open(
        "log",
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NXIO) => {
            rustix::fs::open("log", OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())
                .map_err(|e| ShimError::from_io(&e.into(), "open", "log"))?
        }
        Err(e) => return Err(ShimError::from_io(&e.into(), "open", "log")),
    };
    rustix::stdio::dup2_stderr(&fd).map_err(|e| ShimError::from_io(&e.into(), "dup2", "log"))?;
    let _ = rustix::io::ioctl_fionbio(rustix::stdio::stderr(), true);
    Ok(())
}

/// The daemon: serves the shim API on fd 3 until shut down.
pub fn serve(flags: &Flags) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_keep_alive(Duration::from_secs(1))
        .max_blocking_threads(16)
        .build()
        .map_err(|e| ShimError::msg(e.to_string()))?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, serve_async(flags))
}

async fn serve_async(flags: &Flags) -> Result<()> {
    let mut sigchld = signal(SignalKind::child()).map_err(|e| ShimError::msg(e.to_string()))?;
    let mut sigterm = signal(SignalKind::terminate()).map_err(|e| ShimError::msg(e.to_string()))?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|e| ShimError::msg(e.to_string()))?;
    manager::set_subreaper()?;
    let ttrpc_address = std::env::var("TTRPC_ADDRESS").unwrap_or_default();
    open_log()?;
    if flags.debug {
        crate::log::set_level(crate::log::Level::Debug);
    }
    let _ = teardown::set_logger(teardown_log);

    // The reaper runs before anything can spawn a child.
    tokio::task::spawn_local(async move {
        while sigchld.recv().await.is_some() {
            crate::reaper::reap();
        }
    });

    let publisher = Publisher::new(&ttrpc_address, &flags.namespace);
    let (events, forwarder) = start_forwarder(publisher);
    let svc = Service::new(&flags.namespace, events);
    // At shutdown, remove the socket named in `address`.
    let address_socket = manager::read_address("address").ok();
    let (sd_tx, mut sd_rx) = watch::channel(false);
    let shim = Rc::new(Shim {
        sandbox: Sandbox::new(&flags.id, &flags.namespace),
        svc: svc.clone(),
        shutdown: sd_tx,
    });

    let server = Rc::new(
        Server::new()
            .require_same_user()
            .register(task_service(&shim))
            .register(sandbox_service(&shim)),
    );
    let listener = if flags.socket.is_empty() {
        // SAFETY: containerd's `start` passes the listening socket as fd 3,
        // and nothing else in this process owns fd 3.
        let fd = unsafe { OwnedFd::from_raw_fd(3) };
        let std_l = std::os::unix::net::UnixListener::from(fd);
        std_l
            .set_nonblocking(true)
            .map_err(|e| ShimError::msg(e.to_string()))?;
        tokio::net::UnixListener::from_std(std_l).map_err(|e| ShimError::msg(e.to_string()))?
    } else {
        tokio::net::UnixListener::bind(&flags.socket).map_err(|e| ShimError::msg(e.to_string()))?
    };
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::log::log(
        crate::log::Level::Debug,
        &[("socket", &"[inherited from parent]")],
        format_args!("serving api on socket"),
    );

    let stop = async {
        tokio::select! {
            _ = sigterm.recv() => debug_signal(&cwd, &flags.namespace, "terminated"),
            _ = sigint.recv() => debug_signal(&cwd, &flags.namespace, "interrupt"),
            _ = async { while !*sd_rx.borrow_and_update() { if sd_rx.changed().await.is_err() { break; } } } => {}
        }
    };
    server.serve(listener, stop, Duration::from_secs(2)).await;

    manager::cleanup_sockets(flags);
    if let Some(a) = address_socket {
        manager::remove_socket(&a);
    }
    // Shutdown callbacks: close the event channel and let the forwarder
    // drain it, within containerd's 5 s.
    drop(shim);
    drop(svc);
    match tokio::time::timeout(Duration::from_secs(5), forwarder.close()).await {
        Ok(_) => Ok(()),
        Err(_) => Err(ShimError::msg("shim shutdown timeout")),
    }
}

fn debug_signal(cwd: &str, ns: &str, sig: &str) {
    let pid = std::process::id();
    crate::log::log(
        crate::log::Level::Debug,
        &[
            ("namespace", &ns),
            ("path", &cwd),
            ("pid", &pid),
            ("signal", &sig),
        ],
        format_args!("Caught exit signal"),
    );
}
