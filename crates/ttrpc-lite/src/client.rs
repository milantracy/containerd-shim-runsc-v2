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

//! A serial ttrpc client: one call at a time on one connection. That is all
//! the event publisher needs, and it keeps the client to one task.

use std::path::{Path, PathBuf};
use std::time::Duration;

use prost::Message;
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::frame::{self, Frame, TYPE_REQUEST, TYPE_RESPONSE};
use crate::wire::{Request, Response};
use crate::{Code, Status};

/// Why a call failed.
#[derive(Debug)]
pub enum CallError {
    /// The server answered with a non-OK status.
    Status(Status),
    /// The connection is closed or broken (Go's `ttrpc.ErrClosed`). The
    /// caller may reconnect.
    Closed,
    /// The call did not finish within its timeout.
    Timeout,
    /// The response could not be decoded.
    Protocol(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Status(s) => s.fmt(f),
            CallError::Closed => f.write_str("ttrpc: closed"),
            CallError::Timeout => f.write_str("context deadline exceeded"),
            CallError::Protocol(m) => write!(f, "ttrpc: {m}"),
        }
    }
}

impl std::error::Error for CallError {}

/// A ttrpc client over a unix socket.
pub struct Client {
    path: PathBuf,
    conn: Mutex<Conn>,
}

struct Conn {
    stream: Option<UnixStream>,
    next_id: u32,
}

impl Client {
    /// Connects to the socket at `path`.
    pub async fn connect(path: impl AsRef<Path>) -> std::io::Result<Client> {
        let path = path.as_ref().to_path_buf();
        let stream = UnixStream::connect(&path).await?;
        Ok(Client {
            path,
            conn: Mutex::new(Conn {
                stream: Some(stream),
                next_id: 1,
            }),
        })
    }

    /// Creates a client that connects on first use.
    pub fn lazy(path: impl AsRef<Path>) -> Client {
        Client {
            path: path.as_ref().to_path_buf(),
            conn: Mutex::new(Conn {
                stream: None,
                next_id: 1,
            }),
        }
    }

    /// Drops the current connection and opens a new one.
    pub async fn reconnect(&self) -> std::io::Result<()> {
        let stream = UnixStream::connect(&self.path).await?;
        let mut c = self.conn.lock().await;
        c.stream = Some(stream);
        c.next_id = 1;
        Ok(())
    }

    /// Closes the connection.
    pub async fn close(&self) {
        self.conn.lock().await.stream = None;
    }

    /// Calls `service/method` with an encoded request and returns the encoded
    /// response. `timeout` is sent as the request's `timeout_nano` and also
    /// bounds the wait locally.
    pub async fn call_raw(
        &self,
        service: &str,
        method: &str,
        payload: Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, CallError> {
        let mut c = self.conn.lock().await;
        if c.stream.is_none() {
            match UnixStream::connect(&self.path).await {
                Ok(s) => {
                    c.stream = Some(s);
                    c.next_id = 1;
                }
                Err(_) => return Err(CallError::Closed),
            }
        }
        let id = c.next_id;
        c.next_id = c.next_id.wrapping_add(2);
        let req = Request {
            service: service.to_string(),
            method: method.to_string(),
            payload,
            timeout_nano: timeout.map_or(0, |t| i64::try_from(t.as_nanos()).unwrap_or(i64::MAX)),
            metadata: Vec::new(),
        };
        let fut = async {
            let Some(stream) = c.stream.as_mut() else {
                return Err(CallError::Closed);
            };
            frame::write_frame(stream, id, TYPE_REQUEST, 0, &req.encode_to_vec())
                .await
                .map_err(|_| CallError::Closed)?;
            loop {
                match frame::read_frame(stream).await {
                    Ok(Some(Frame::Message(h, p)))
                        if h.msg_type == TYPE_RESPONSE && h.stream_id == id =>
                    {
                        let resp = Response::decode(p.as_slice())
                            .map_err(|e| CallError::Protocol(format!("decode response: {e}")))?;
                        let st = resp.status.unwrap_or_default();
                        if st.code != Code::Ok as i32 {
                            return Err(CallError::Status(Status::new(
                                Code::from_i32(st.code),
                                st.message,
                            )));
                        }
                        return Ok(resp.payload);
                    }
                    // A late response to an earlier, timed-out call.
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => return Err(CallError::Closed),
                }
            }
        };
        let result = match timeout {
            Some(t) => tokio::time::timeout(t, fut)
                .await
                .unwrap_or(Err(CallError::Timeout)),
            None => fut.await,
        };
        // A timed-out call may have left a partial frame on the stream, so the
        // connection cannot be reused.
        if matches!(result, Err(CallError::Closed | CallError::Timeout)) {
            c.stream = None;
        }
        result
    }

    /// Calls a method with typed messages.
    pub async fn call<Req: Message, Resp: Message + Default>(
        &self,
        service: &str,
        method: &str,
        req: &Req,
        timeout: Option<Duration>,
    ) -> Result<Resp, CallError> {
        let p = self
            .call_raw(service, method, req.encode_to_vec(), timeout)
            .await?;
        Resp::decode(p.as_slice()).map_err(|e| CallError::Protocol(format!("decode payload: {e}")))
    }
}
