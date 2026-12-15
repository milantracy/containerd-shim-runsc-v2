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

//! Task events: the service's ordered event channel and forwarder
//! (`runscService.send`/`forward`), and containerd's remote publisher
//! (`pkg/shim/publisher.go`).

use std::rc::Rc;
use std::time::{Duration, SystemTime};

use prost::Message;
use shim_protos::events as ev;
use shim_protos::events_ttrpc::ForwardRequest;
use shim_protos::types::Envelope;
use tokio::sync::mpsc;

use crate::error;

/// A task event and its topic.
#[derive(Clone, Debug)]
pub enum Event {
    /// `/tasks/start`.
    Start(ev::TaskStart),
    /// `/tasks/oom`.
    Oom(ev::TaskOom),
    /// `/tasks/exit`.
    Exit(ev::TaskExit),
    /// `/tasks/exec-added`.
    ExecAdded(ev::TaskExecAdded),
    /// `/tasks/exec-started`.
    ExecStarted(ev::TaskExecStarted),
    /// `/tasks/paused`.
    Paused(ev::TaskPaused),
    /// `/tasks/resumed`.
    Resumed(ev::TaskResumed),
}

impl Event {
    /// `getTopic`.
    pub fn topic(&self) -> &'static str {
        match self {
            Event::Start(_) => "/tasks/start",
            Event::Oom(_) => "/tasks/oom",
            Event::Exit(_) => "/tasks/exit",
            Event::ExecAdded(_) => "/tasks/exec-added",
            Event::ExecStarted(_) => "/tasks/exec-started",
            Event::Paused(_) => "/tasks/paused",
            Event::Resumed(_) => "/tasks/resumed",
        }
    }

    fn to_any(&self) -> prost_types::Any {
        use shim_protos::to_any;
        match self {
            Event::Start(e) => to_any(e),
            Event::Oom(e) => to_any(e),
            Event::Exit(e) => to_any(e),
            Event::ExecAdded(e) => to_any(e),
            Event::ExecStarted(e) => to_any(e),
            Event::Paused(e) => to_any(e),
            Event::Resumed(e) => to_any(e),
        }
    }
}

/// The depth of `s.events`.
const EVENTS_DEPTH: usize = 128;
/// `maxRequeue`.
const MAX_REQUEUE: u32 = 5;
/// The Forward call timeout.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// The sending side of the ordered event channel (`s.send`).
#[derive(Clone)]
pub struct Sender(mpsc::Sender<Event>);

impl Sender {
    /// `s.send(event)`: blocks while the channel is full, as Go's does.
    pub async fn send(&self, e: Event) {
        let _ = self.0.send(e).await;
    }
}

/// `RemoteEventsPublisher`.
pub struct Publisher {
    client: Option<ttrpc_lite::Client>,
    namespace: String,
}

impl Publisher {
    /// Connects lazily to `$TTRPC_ADDRESS`.
    pub fn new(ttrpc_address: &str, namespace: &str) -> Rc<Publisher> {
        let client = (!ttrpc_address.is_empty()).then(|| ttrpc_lite::Client::lazy(ttrpc_address));
        Rc::new(Publisher {
            client,
            namespace: namespace.to_string(),
        })
    }

    fn envelope(&self, e: &Event) -> Envelope {
        Envelope {
            timestamp: Some(crate::time::to_timestamp(Some(SystemTime::now()))),
            namespace: self.namespace.clone(),
            topic: e.topic().to_string(),
            event: Some(e.to_any()),
        }
    }

    /// `forwardRequest`: one Forward call, retried once on a closed
    /// connection after reconnecting.
    async fn forward(&self, env: &Envelope) -> Result<(), String> {
        let Some(c) = &self.client else {
            return Err("dial unix : connect: no such file or directory".into());
        };
        let req = ForwardRequest {
            envelope: Some(env.clone()),
        }
        .encode_to_vec();
        let svc = "containerd.services.events.ttrpc.v1.Events";
        match c
            .call_raw(svc, "Forward", req.clone(), Some(FORWARD_TIMEOUT))
            .await
        {
            Ok(_) => Ok(()),
            Err(ttrpc_lite::client::CallError::Closed) => {
                c.reconnect().await.map_err(|e| e.to_string())?;
                c.call_raw(svc, "Forward", req, Some(FORWARD_TIMEOUT))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// `Publish`: tries once; on failure the event is retried in the
    /// background (1 s, 2 s, ... up to 5 times) and the error is returned.
    pub async fn publish(self: &Rc<Self>, e: &Event) -> Result<(), String> {
        let env = self.envelope(e);
        match self.forward(&env).await {
            Ok(()) => Ok(()),
            Err(err) => {
                let p = self.clone();
                tokio::task::spawn_local(async move { p.requeue(env).await });
                Err(err)
            }
        }
    }

    async fn requeue(&self, env: Envelope) {
        let mut count = 0u32;
        loop {
            count += 1;
            tokio::time::sleep(Duration::from_secs(u64::from(count))).await;
            if count > MAX_REQUEUE {
                error!("evicting {} from queue because of retry count", env.topic);
                return;
            }
            match self.forward(&env).await {
                Ok(()) => return,
                Err(e) => crate::log::log(
                    crate::log::Level::Error,
                    &[("error", &e)],
                    format_args!("forward event"),
                ),
            }
        }
    }
}

/// The running forwarder.
pub struct Forwarder {
    close: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl Forwarder {
    /// `close(s.events)`: no more events are accepted; the ones already
    /// queued are still published. Completes when the queue is drained.
    pub async fn close(self) {
        let _ = self.close.send(());
        let _ = self.handle.await;
    }
}

/// Starts the forwarder (`s.forward`) and returns the channel's sender.
pub fn start_forwarder(publisher: Rc<Publisher>) -> (Sender, Forwarder) {
    let (tx, mut rx) = mpsc::channel::<Event>(EVENTS_DEPTH);
    let (ctx, mut crx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::task::spawn_local(async move {
        let mut closing = false;
        loop {
            let e = if closing {
                rx.recv().await
            } else {
                tokio::select! {
                    e = rx.recv() => e,
                    _ = &mut crx => {
                        closing = true;
                        rx.close();
                        continue;
                    }
                }
            };
            let Some(e) = e else { break };
            let topic = e.topic();
            if let Err(err) = publisher.publish(&e).await {
                crate::log::log(
                    crate::log::Level::Warn,
                    &[("error", &err)],
                    format_args!(
                        "Failed to post event, topic: {}",
                        crate::log::go_quote(topic)
                    ),
                );
            }
        }
    });
    (Sender(tx), Forwarder { close: ctx, handle })
}
