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

//! A minimal implementation of the ttrpc protocol, compatible with
//! `github.com/containerd/ttrpc` v1.2.7, for unary calls only.
//!
//! Wire format: every message is a 10-byte header (payload length `u32` BE,
//! stream id `u32` BE, message type `u8`, flags `u8`) followed by the payload.
//! Requests (type 1) carry a protobuf [`wire::Request`], responses (type 2) a
//! [`wire::Response`]. Payloads are limited to 4 MiB. Client stream ids are
//! odd and strictly increasing.
//!
//! Streaming RPCs are not implemented: the containerd shim services this
//! crate serves are unary. A data message (type 3) is answered with the
//! `InvalidArgument` status the Go server uses for an inactive stream.

#![deny(unsafe_code)]

pub mod client;
pub mod frame;
pub mod server;
pub mod wire;

pub use client::Client;
pub use server::{Context, Handler, Server, Service};

/// gRPC status codes, as used by ttrpc.
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Code {
    Ok = 0,
    Canceled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
}

impl Code {
    /// Converts a wire code. Unknown values map to [`Code::Unknown`], as in
    /// grpc-go.
    pub fn from_i32(v: i32) -> Code {
        use Code::*;
        match v {
            0 => Ok,
            1 => Canceled,
            2 => Unknown,
            3 => InvalidArgument,
            4 => DeadlineExceeded,
            5 => NotFound,
            6 => AlreadyExists,
            7 => PermissionDenied,
            8 => ResourceExhausted,
            9 => FailedPrecondition,
            10 => Aborted,
            11 => OutOfRange,
            12 => Unimplemented,
            13 => Internal,
            14 => Unavailable,
            15 => DataLoss,
            16 => Unauthenticated,
            _ => Unknown,
        }
    }
}

/// An RPC status: a code and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The status code.
    pub code: Code,
    /// The human-readable message.
    pub message: String,
}

impl Status {
    /// Creates a status.
    pub fn new(code: Code, message: impl Into<String>) -> Status {
        Status {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn to_wire(&self) -> wire::RpcStatus {
        wire::RpcStatus {
            code: self.code as i32,
            message: self.message.clone(),
            details: Vec::new(),
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // grpc-go's `status.Error` format.
        write!(
            f,
            "rpc error: code = {:?} desc = {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for Status {}
