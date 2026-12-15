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

//! Errors, modeled on `github.com/containerd/errdefs` and the
//! `errgrpc.ToGRPC` mapping, so that ttrpc status codes and messages match
//! the Go shim.
//!
//! A Go error is a chain built with `fmt.Errorf("...: %w", err)`. Its
//! `Error()` text is the whole chain, and its errdefs class is whatever
//! sentinel the chain wraps. [`ShimError`] keeps exactly those two things: the
//! message text and the class. [`ShimError::wrap`] is `%w` (class kept);
//! [`ShimError::wrap_lossy`] is `%v`/`%s` (class dropped).

use std::fmt;

use ttrpc_lite::{Code, Status};

/// The errdefs class of an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Not classified: Go's ttrpc reports it as `Unknown`, except for the
    /// plain `os` errors `convertCode` recognizes (see [`ShimError::from_io`]).
    Unclassified,
    /// `errdefs.ErrUnknown`.
    Unknown,
    /// `errdefs.ErrInvalidArgument`.
    InvalidArgument,
    /// `errdefs.ErrNotFound`.
    NotFound,
    /// `errdefs.ErrAlreadyExists`.
    AlreadyExists,
    /// `errdefs.ErrPermissionDenied`.
    PermissionDenied,
    /// `errdefs.ErrResourceExhausted`.
    ResourceExhausted,
    /// `errdefs.ErrFailedPrecondition`.
    FailedPrecondition,
    /// `errdefs.ErrAborted`.
    Aborted,
    /// `errdefs.ErrOutOfRange`.
    OutOfRange,
    /// `errdefs.ErrNotImplemented`.
    NotImplemented,
    /// `errdefs.ErrInternal`.
    Internal,
    /// `errdefs.ErrUnavailable`.
    Unavailable,
    /// `context.DeadlineExceeded`.
    DeadlineExceeded,
    /// `context.Canceled`.
    Canceled,
}

impl Kind {
    /// The sentinel's own `Error()` text.
    pub fn sentinel_text(self) -> &'static str {
        match self {
            Kind::Unclassified | Kind::Unknown => "unknown",
            Kind::InvalidArgument => "invalid argument",
            Kind::NotFound => "not found",
            Kind::AlreadyExists => "already exists",
            Kind::PermissionDenied => "permission denied",
            Kind::ResourceExhausted => "resource exhausted",
            Kind::FailedPrecondition => "failed precondition",
            Kind::Aborted => "aborted",
            Kind::OutOfRange => "out of range",
            Kind::NotImplemented => "not implemented",
            Kind::Internal => "internal",
            Kind::Unavailable => "unavailable",
            Kind::DeadlineExceeded => "context deadline exceeded",
            Kind::Canceled => "context canceled",
        }
    }

    fn code(self) -> Code {
        match self {
            Kind::Unclassified | Kind::Unknown => Code::Unknown,
            Kind::InvalidArgument => Code::InvalidArgument,
            Kind::NotFound => Code::NotFound,
            Kind::AlreadyExists => Code::AlreadyExists,
            Kind::PermissionDenied => Code::PermissionDenied,
            Kind::ResourceExhausted => Code::ResourceExhausted,
            Kind::FailedPrecondition => Code::FailedPrecondition,
            Kind::Aborted => Code::Aborted,
            Kind::OutOfRange => Code::OutOfRange,
            Kind::NotImplemented => Code::Unimplemented,
            Kind::Internal => Code::Internal,
            Kind::Unavailable => Code::Unavailable,
            Kind::DeadlineExceeded => Code::DeadlineExceeded,
            Kind::Canceled => Code::Canceled,
        }
    }
}

/// An error with Go-compatible text and errdefs class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimError {
    kind: Kind,
    msg: String,
    /// The code Go's `convertCode` would give a bare `os` error. Only set
    /// while the error is unwrapped, as `os.IsNotExist` and friends do not
    /// look through `%w` chains.
    bare_os_code: Option<Code>,
    /// Set when the error already is a ttrpc status (Go's `status.FromError`
    /// succeeds), which `ToGRPC` passes through unchanged.
    status: Option<Code>,
}

/// Result alias.
pub type Result<T> = std::result::Result<T, ShimError>;

impl ShimError {
    /// The bare sentinel, for example `errdefs.ErrNotFound`.
    pub fn sentinel(kind: Kind) -> ShimError {
        ShimError {
            kind,
            msg: kind.sentinel_text().to_string(),
            bare_os_code: None,
            status: None,
        }
    }

    /// `fmt.Errorf("<msg>: %w", sentinel)`.
    pub fn new(kind: Kind, msg: impl fmt::Display) -> ShimError {
        ShimError::sentinel(kind).wrap(msg)
    }

    /// `errors.New(msg)` / `fmt.Errorf` with no `%w`: unclassified.
    pub fn msg(msg: impl Into<String>) -> ShimError {
        ShimError {
            kind: Kind::Unclassified,
            msg: msg.into(),
            bare_os_code: None,
            status: None,
        }
    }

    /// A ttrpc status error (`status.Errorf(code, msg)`), passed through by
    /// `ToGRPC`.
    pub fn status(code: Code, msg: impl Into<String>) -> ShimError {
        ShimError {
            kind: Kind::Unclassified,
            msg: msg.into(),
            bare_os_code: None,
            status: Some(code),
        }
    }

    /// A bare `os`/`syscall` error, such as `os.ReadFile` returns. Its text is
    /// Go's `*PathError` form when `op`/`path` are given.
    pub fn from_io(e: &std::io::Error, op: &str, path: &str) -> ShimError {
        let text = go_errno_text(e);
        let msg = if op.is_empty() {
            text
        } else {
            format!("{op} {path}: {text}")
        };
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => Some(Code::NotFound),
            std::io::ErrorKind::AlreadyExists => Some(Code::AlreadyExists),
            std::io::ErrorKind::PermissionDenied => Some(Code::PermissionDenied),
            _ => None,
        };
        ShimError {
            kind: Kind::Unclassified,
            msg,
            bare_os_code: code,
            status: None,
        }
    }

    /// `fmt.Errorf("<ctx>: %w", self)`.
    pub fn wrap(mut self, ctx: impl fmt::Display) -> ShimError {
        self.msg = format!("{ctx}: {}", self.msg);
        self.bare_os_code = None;
        self
    }

    /// `fmt.Errorf("%w: %s", self, detail)`.
    pub fn suffix(mut self, detail: impl fmt::Display) -> ShimError {
        self.msg = format!("{}: {detail}", self.msg);
        self.bare_os_code = None;
        self
    }

    /// Appends text to the message, keeping the class (`"%w<text>"`).
    pub fn append(mut self, text: impl fmt::Display) -> ShimError {
        self.msg = format!("{}{text}", self.msg);
        self.bare_os_code = None;
        self
    }

    /// `fmt.Errorf("<ctx>: %v", self)`: same text, class dropped.
    pub fn wrap_lossy(self, ctx: impl fmt::Display) -> ShimError {
        ShimError::msg(format!("{ctx}: {}", self.msg))
    }

    /// The errdefs class.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Whether the error is `errdefs.ErrNotFound`.
    pub fn is_not_found(&self) -> bool {
        self.kind == Kind::NotFound || self.status == Some(Code::NotFound)
    }

    /// The `Error()` text.
    pub fn message(&self) -> &str {
        &self.msg
    }

    /// `errgrpc.ToGRPC` followed by ttrpc's `status.FromError`/`convertCode`.
    pub fn to_status(&self) -> Status {
        let code = if let Some(c) = self.status {
            c
        } else if self.kind != Kind::Unclassified {
            self.kind.code()
        } else {
            self.bare_os_code.unwrap_or(Code::Unknown)
        };
        Status::new(code, self.msg.clone())
    }
}

impl fmt::Display for ShimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for ShimError {}

impl From<ShimError> for Status {
    fn from(e: ShimError) -> Status {
        e.to_status()
    }
}

/// The text Go's `syscall.Errno.Error()` gives for an I/O error. Rust's
/// `io::Error` display appends " (os error N)"; Go prints only the
/// lower-case strerror text.
pub fn go_errno_text(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => errno_text(n),
        None => e.to_string(),
    }
}

/// Go's `syscall.Errno.Error()` for an errno value.
pub fn errno_text(n: i32) -> String {
    let s = std::io::Error::from_raw_os_error(n).to_string();
    let s = s.split(" (os error").next().unwrap_or(&s);
    // Go's table is all lower case at the start ("no such file or directory").
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_mapping_matches_errgrpc() {
        // errgrpc.ToGRPCf(errdefs.ErrNotFound, "container not created")
        let e = ShimError::new(Kind::NotFound, "container not created");
        assert_eq!(
            e.to_status(),
            Status::new(Code::NotFound, "container not created: not found")
        );
        // fmt.Errorf("container must be created") is unclassified.
        let e = ShimError::msg("container must be created");
        assert_eq!(e.to_status().code, Code::Unknown);
        // %w keeps the class through wrapping.
        let e = ShimError::new(Kind::FailedPrecondition, "container must be created").wrap("outer");
        assert_eq!(
            e.to_status(),
            Status::new(
                Code::FailedPrecondition,
                "outer: container must be created: failed precondition"
            )
        );
        // %v drops it.
        let e = ShimError::new(Kind::NotFound, "x").wrap_lossy("y");
        assert_eq!(e.to_status().code, Code::Unknown);
        assert_eq!(
            ShimError::sentinel(Kind::NotImplemented).to_status(),
            Status::new(Code::Unimplemented, "not implemented")
        );
    }

    #[test]
    fn bare_os_errors_follow_convert_code() {
        let io = std::io::Error::from_raw_os_error(2);
        let e = ShimError::from_io(&io, "open", "/x/state.json");
        assert_eq!(
            e.to_status(),
            Status::new(
                Code::NotFound,
                "open /x/state.json: no such file or directory"
            )
        );
        // Once wrapped, os.IsNotExist no longer sees it.
        assert_eq!(e.wrap("load").to_status().code, Code::Unknown);
    }
}
