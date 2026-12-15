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

//! The crate's error type.

use std::fmt;

/// An error whose `Display` text is the Go `err.Error()` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    msg: String,
    errno: Option<i32>,
}

impl Error {
    pub(crate) fn new(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            errno: None,
        }
    }

    /// A Go `*os.PathError`: `"<op> <path>: <errno text>"`.
    pub(crate) fn path(op: &str, path: &str, err: &std::io::Error) -> Self {
        Self {
            msg: format!("{op} {path}: {}", errno_text(err)),
            errno: err.raw_os_error(),
        }
    }

    /// Wraps the error like Go's `fmt.Errorf("<prefix>: %w", err)`.
    pub(crate) fn wrap(self, prefix: &str) -> Self {
        Self {
            msg: format!("{prefix}: {}", self.msg),
            errno: self.errno,
        }
    }

    /// The error text (same as `Display`).
    pub fn message(&self) -> &str {
        &self.msg
    }

    /// The OS error number, if the error came from a system call.
    pub fn raw_os_error(&self) -> Option<i32> {
        self.errno
    }

    /// Whether Go's `os.IsNotExist`/`errors.Is(err, fs.ErrNotExist)` would be
    /// true, i.e. the error is `ENOENT`.
    pub fn is_not_found(&self) -> bool {
        self.errno == Some(libc::ENOENT)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

/// The text Go's `syscall.Errno.Error()` gives for an OS error. Go has its
/// own table; it matches glibc's `strerror` with a lower-case first letter.
/// The common errnos are spelled out so the text does not depend on the C
/// library (musl's differ); others fall back to `strerror`.
pub(crate) fn errno_text(err: &std::io::Error) -> String {
    let Some(code) = err.raw_os_error() else {
        return err.to_string();
    };
    let known = match code {
        libc::EPERM => "operation not permitted",
        libc::ENOENT => "no such file or directory",
        libc::EINTR => "interrupted system call",
        libc::EIO => "input/output error",
        libc::ENXIO => "no such device or address",
        libc::EBADF => "bad file descriptor",
        libc::EAGAIN => "resource temporarily unavailable",
        libc::ENOMEM => "cannot allocate memory",
        libc::EACCES => "permission denied",
        libc::EBUSY => "device or resource busy",
        libc::EEXIST => "file exists",
        libc::EXDEV => "invalid cross-device link",
        libc::ENOTDIR => "not a directory",
        libc::EISDIR => "is a directory",
        libc::EINVAL => "invalid argument",
        libc::ENFILE => "too many open files in system",
        libc::EMFILE => "too many open files",
        libc::ETXTBSY => "text file busy",
        libc::EFBIG => "file too large",
        libc::ENOSPC => "no space left on device",
        libc::EROFS => "read-only file system",
        libc::ENAMETOOLONG => "file name too long",
        libc::ENOSYS => "function not implemented",
        libc::ELOOP => "too many levels of symbolic links",
        libc::EOVERFLOW => "value too large for defined data type",
        libc::EDQUOT => "disk quota exceeded",
        libc::EOPNOTSUPP => "operation not supported",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_owned();
    }
    let text = std::io::Error::from_raw_os_error(code).to_string();
    let text = match text.rfind(" (os error ") {
        Some(i) => text.get(..i).unwrap_or(&text).to_owned(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => format!("errno {code}"),
    }
}
