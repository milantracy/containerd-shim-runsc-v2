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

//! The ttrpc server (`ttrpc/server.go`, `services.go`), unary calls only.
//!
//! Each connection has one reader task. Each request runs in its own local
//! task (the shim is single-threaded), as each runs in its own goroutine in
//! Go, and writes its response under the connection's write lock.
//!
//! Handlers always run to completion, as in Go: Go's server never abandons a
//! handler, it only cancels the handler's context. Here the request deadline
//! (`timeout_nano`) is passed to the handler in [`Context::deadline`] for it
//! to honor, and a closed connection is visible through
//! [`Context::cancelled`]. Not dropping handler futures halfway matters for
//! the shim: a dropped future could leave a half-created container behind.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

use prost::Message;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Mutex, Notify};

use crate::frame::{self, Frame, TYPE_DATA, TYPE_REQUEST, TYPE_RESPONSE};
use crate::wire::{Request, Response};
use crate::{Code, Status};

/// A boxed local future.
pub type LocalBoxFuture<T> = Pin<Box<dyn Future<Output = T> + 'static>>;

/// A unary method handler: decodes its request from the payload and returns
/// the encoded response.
pub type Handler = Rc<dyn Fn(Context, Vec<u8>) -> LocalBoxFuture<Result<Vec<u8>, Status>>>;

/// Per-request information.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// When the client gives up, from the request's `timeout_nano`.
    pub deadline: Option<Instant>,
    /// Request metadata, in wire order.
    pub metadata: Vec<(String, String)>,
    closed: Option<tokio::sync::watch::Receiver<()>>,
}

impl Context {
    /// A context with a deadline, for calling handlers directly.
    pub fn with_deadline(deadline: Option<Instant>) -> Context {
        Context {
            deadline,
            ..Context::default()
        }
    }

    /// Completes when the client connection that sent the request closes.
    /// Never completes for a context made with [`Context::with_deadline`].
    pub async fn cancelled(&self) {
        match &self.closed {
            Some(rx) => {
                let mut rx = rx.clone();
                while rx.changed().await.is_ok() {}
            }
            None => std::future::pending().await,
        }
    }
}

/// A named service and its methods.
pub struct Service {
    name: String,
    methods: HashMap<String, Handler>,
}

impl Service {
    /// Creates an empty service, for example `containerd.task.v3.Task`.
    pub fn new(name: impl Into<String>) -> Service {
        Service {
            name: name.into(),
            methods: HashMap::new(),
        }
    }

    /// Adds a method with a raw handler.
    pub fn method(mut self, name: &str, h: Handler) -> Service {
        self.methods.insert(name.to_string(), h);
        self
    }

    /// Adds a method with typed request and response messages. A payload that
    /// does not decode fails with the status Go's ttrpc returns.
    pub fn unary<Req, Resp, F, Fut>(self, name: &str, f: F) -> Service
    where
        Req: Message + Default + 'static,
        Resp: Message + 'static,
        F: Fn(Context, Req) -> Fut + 'static,
        Fut: Future<Output = Result<Resp, Status>> + 'static,
    {
        let f = Rc::new(f);
        let h: Handler = Rc::new(move |ctx, payload: Vec<u8>| {
            let f = f.clone();
            Box::pin(async move {
                let req = decode::<Req>(&payload)?;
                let resp = f(ctx, req).await?;
                Ok(resp.encode_to_vec())
            })
        });
        self.method(name, h)
    }
}

/// Decodes a request payload, failing like Go's `protoUnmarshal`.
pub fn decode<M: Message + Default>(payload: &[u8]) -> Result<M, Status> {
    M::decode(payload).map_err(|e| {
        Status::new(
            Code::Internal,
            format!("ttrpc: error unmarshalling payload: {e}"),
        )
    })
}

/// A ttrpc server.
pub struct Server {
    services: HashMap<String, Service>,
    require_same_user: bool,
    active: Cell<usize>,
    idle: Notify,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    /// Creates a server with no services.
    pub fn new() -> Server {
        Server {
            services: HashMap::new(),
            require_same_user: false,
            active: Cell::new(0),
            idle: Notify::new(),
        }
    }

    /// Requires peers to have this process's effective uid and gid
    /// (`ttrpc.UnixSocketRequireSameUser`). Others are disconnected.
    pub fn require_same_user(mut self) -> Server {
        self.require_same_user = true;
        self
    }

    /// Registers a service.
    pub fn register(mut self, s: Service) -> Server {
        self.services.insert(s.name.clone(), s);
        self
    }

    /// Serves connections from `listener` until `shutdown` completes, then
    /// stops accepting and waits, for at most `grace`, until no request is in
    /// flight, so that the response to a `Shutdown` RPC reaches the client.
    /// Must run inside a `tokio::task::LocalSet`.
    pub async fn serve(
        self: Rc<Self>,
        listener: UnixListener,
        shutdown: impl Future<Output = ()>,
        grace: Duration,
    ) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        if self.require_same_user && !same_user(&stream) {
                            // Go logs the handshake failure and closes.
                            drop(stream);
                            continue;
                        }
                        let s = self.clone();
                        tokio::task::spawn_local(async move { s.handle_conn(stream).await });
                    }
                    Err(e) => {
                        // EMFILE and friends: back off instead of spinning.
                        if is_transient_accept_error(&e) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                        break;
                    }
                },
            }
        }
        drop(listener);
        let _ = tokio::time::timeout(grace, async {
            while self.active.get() > 0 {
                self.idle.notified().await;
            }
        })
        .await;
    }

    /// Serves one connection until it closes (fuzzing entry point).
    #[cfg(feature = "fuzzing")]
    #[doc(hidden)]
    pub async fn serve_conn(self: Rc<Self>, stream: UnixStream) {
        self.handle_conn(stream).await
    }

    async fn handle_conn(self: Rc<Self>, stream: UnixStream) {
        let (mut rd, wr) = stream.into_split();
        let wr = Rc::new(Mutex::new(wr));
        // Dropped when the connection ends, which cancels in-flight requests.
        let (closed_tx, closed_rx) = tokio::sync::watch::channel(());
        let mut last_stream_id = 0u32;
        loop {
            let frame = frame::read_frame(&mut rd).await;
            let (h, payload) = match frame {
                Ok(Some(Frame::Message(h, p))) => (h, p),
                Ok(Some(Frame::TooLarge(h))) => {
                    let st = Status::new(
                        Code::ResourceExhausted,
                        format!(
                            "message length {} exceed maximum message size of {}",
                            h.length,
                            frame::MAX_PAYLOAD
                        ),
                    );
                    if send_status(&wr, h.stream_id, &st).await.is_err() {
                        break;
                    }
                    continue;
                }
                // EOF or a broken stream: drop in-flight requests.
                Ok(None) | Err(_) => break,
            };
            if h.stream_id % 2 != 1 {
                let st = Status::new(
                    Code::InvalidArgument,
                    "StreamID must be odd for client initiated streams",
                );
                if send_status(&wr, h.stream_id, &st).await.is_err() {
                    break;
                }
                continue;
            }
            match h.msg_type {
                TYPE_REQUEST => {}
                TYPE_DATA => {
                    let st = Status::new(Code::InvalidArgument, "StreamID is no longer active");
                    if send_status(&wr, h.stream_id, &st).await.is_err() {
                        break;
                    }
                    continue;
                }
                // Go ignores other message types.
                _ => continue,
            }
            if h.stream_id <= last_stream_id {
                let st = Status::new(
                    Code::InvalidArgument,
                    "StreamID cannot be re-used and must increment",
                );
                if send_status(&wr, h.stream_id, &st).await.is_err() {
                    break;
                }
                continue;
            }
            last_stream_id = h.stream_id;
            let req = match Request::decode(payload.as_slice()) {
                Ok(r) => r,
                Err(e) => {
                    let st = Status::new(
                        Code::InvalidArgument,
                        format!("unmarshal request error: {e}"),
                    );
                    if send_status(&wr, h.stream_id, &st).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            let handler = self
                .services
                .get(&req.service)
                .ok_or_else(|| Status::new(Code::Unimplemented, format!("service {}", req.service)))
                .and_then(|s| {
                    s.methods.get(&req.method).cloned().ok_or_else(|| {
                        Status::new(Code::Unimplemented, format!("method {}", req.method))
                    })
                });
            let handler = match handler {
                Ok(h) => h,
                Err(st) => {
                    if send_status(&wr, h.stream_id, &st).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            let deadline = (req.timeout_nano > 0)
                .then(|| Instant::now().checked_add(Duration::from_nanos(req.timeout_nano as u64)))
                .flatten();
            let ctx = Context {
                deadline,
                metadata: req
                    .metadata
                    .into_iter()
                    .map(|kv| (kv.key, kv.value))
                    .collect(),
                closed: Some(closed_rx.clone()),
            };
            let wr = wr.clone();
            let id = h.stream_id;
            let guard = ActiveGuard::new(self.clone());
            tokio::task::spawn_local(async move {
                let result = handler(ctx, req.payload).await;
                let resp = match result {
                    Ok(payload) => Response {
                        status: Some(Status::new(Code::Ok, "").to_wire()),
                        payload,
                    },
                    Err(st) => Response {
                        status: Some(st.to_wire()),
                        payload: Vec::new(),
                    },
                };
                let _ = send_response(&wr, id, &resp).await;
                drop(guard);
            });
        }
        drop(closed_tx);
    }
}

/// Counts in-flight requests so `serve` can wait for them on shutdown.
struct ActiveGuard(Rc<Server>);

impl ActiveGuard {
    fn new(s: Rc<Server>) -> ActiveGuard {
        s.active.set(s.active.get() + 1);
        ActiveGuard(s)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let n = self.0.active.get().saturating_sub(1);
        self.0.active.set(n);
        if n == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

async fn send_status(wr: &Mutex<OwnedWriteHalf>, id: u32, st: &Status) -> std::io::Result<()> {
    let resp = Response {
        status: Some(st.to_wire()),
        payload: Vec::new(),
    };
    send_response(wr, id, &resp).await
}

async fn send_response(
    wr: &Mutex<OwnedWriteHalf>,
    id: u32,
    resp: &Response,
) -> std::io::Result<()> {
    let mut payload = resp.encode_to_vec();
    if payload.len() > frame::MAX_PAYLOAD {
        // Go's channel.send refuses such a message; tell the client instead
        // of breaking the stream.
        let st = Status::new(
            Code::ResourceExhausted,
            format!(
                "message length {} exceed maximum message size of {}",
                payload.len(),
                frame::MAX_PAYLOAD
            ),
        );
        payload = Response {
            status: Some(st.to_wire()),
            payload: Vec::new(),
        }
        .encode_to_vec();
    }
    let mut w = wr.lock().await;
    frame::write_frame(&mut *w, id, TYPE_RESPONSE, 0, &payload).await
}

fn same_user(stream: &UnixStream) -> bool {
    match rustix::net::sockopt::socket_peercred(stream) {
        Ok(cred) => {
            cred.uid == rustix::process::geteuid() && cred.gid == rustix::process::getegid()
        }
        Err(_) => false,
    }
}

fn is_transient_accept_error(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc_errno::EMFILE)
            | Some(libc_errno::ENFILE)
            | Some(libc_errno::ENOBUFS)
            | Some(libc_errno::ENOMEM)
            | Some(libc_errno::ECONNABORTED)
            | Some(libc_errno::EINTR)
    )
}

/// The errno values `accept(2)` can return transiently.
mod libc_errno {
    use rustix::io::Errno;
    pub const EMFILE: i32 = Errno::MFILE.raw_os_error();
    pub const ENFILE: i32 = Errno::NFILE.raw_os_error();
    pub const ENOBUFS: i32 = Errno::NOBUFS.raw_os_error();
    pub const ENOMEM: i32 = Errno::NOMEM.raw_os_error();
    pub const ECONNABORTED: i32 = Errno::CONNABORTED.raw_os_error();
    pub const EINTR: i32 = Errno::INTR.raw_os_error();
}
