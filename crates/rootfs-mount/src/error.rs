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

//! Go-compatible error texts: `syscall.Errno.Error()`, `strconv.Quote`
//! (`%q`), `*os.PathError`, and `*os.ProcessState` strings.

use std::fmt;

use rustix::io::Errno;

/// An error from this crate. `Display` is the text Go's `err.Error()` gives
/// for the same failure; [`Error::errno`] is the errno that Go's
/// `errors.Is` would find in the chain (`None` when Go wraps with `%v` or
/// the error has no errno).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    msg: String,
    errno: Option<Errno>,
}

impl Error {
    /// A bare errno, as Go returns a `syscall.Errno`.
    pub(crate) fn from_errno(errno: Errno) -> Self {
        Error {
            msg: errno_string(errno),
            errno: Some(errno),
        }
    }

    /// An error with no errno in its chain (`errors.New`, or `%v` wrapping).
    pub(crate) fn msg(msg: impl Into<String>) -> Self {
        Error {
            msg: msg.into(),
            errno: None,
        }
    }

    /// `fmt.Errorf("<prefix>: %w", err)`.
    pub(crate) fn wrap(prefix: impl fmt::Display, err: Error) -> Self {
        Error {
            msg: format!("{prefix}: {}", err.msg),
            errno: err.errno,
        }
    }

    /// An error with the given text that wraps `errno` (`%w`).
    pub(crate) fn with_errno(msg: impl Into<String>, errno: Option<Errno>) -> Self {
        Error {
            msg: msg.into(),
            errno,
        }
    }

    /// `&os.PathError{Op: op, Path: path, Err: errno}`.
    pub(crate) fn path_error(op: &str, path: &[u8], errno: Errno) -> Self {
        Error {
            msg: format!(
                "{op} {}: {}",
                String::from_utf8_lossy(path),
                errno_string(errno)
            ),
            errno: Some(errno),
        }
    }

    /// The errno in the error chain, if Go's `errors.Is` would find one.
    pub fn errno(&self) -> Option<Errno> {
        self.errno
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

/// Converts a `std::io::Error` to an errno (EIO when it carries none).
pub(crate) fn io_errno(err: &std::io::Error) -> Errno {
    Errno::from_io_error(err).unwrap_or(Errno::IO)
}

/// Go's `syscall.Errno.Error()` for Linux (table from
/// `syscall/zerrors_linux_amd64.go`).
pub fn errno_string(errno: Errno) -> String {
    let n = errno.raw_os_error();
    match errno_text(n) {
        Some(s) => s.to_string(),
        None => format!("errno {n}"),
    }
}

fn errno_text(n: i32) -> Option<&'static str> {
    Some(match n {
        1 => "operation not permitted",
        2 => "no such file or directory",
        3 => "no such process",
        4 => "interrupted system call",
        5 => "input/output error",
        6 => "no such device or address",
        7 => "argument list too long",
        8 => "exec format error",
        9 => "bad file descriptor",
        10 => "no child processes",
        11 => "resource temporarily unavailable",
        12 => "cannot allocate memory",
        13 => "permission denied",
        14 => "bad address",
        15 => "block device required",
        16 => "device or resource busy",
        17 => "file exists",
        18 => "invalid cross-device link",
        19 => "no such device",
        20 => "not a directory",
        21 => "is a directory",
        22 => "invalid argument",
        23 => "too many open files in system",
        24 => "too many open files",
        25 => "inappropriate ioctl for device",
        26 => "text file busy",
        27 => "file too large",
        28 => "no space left on device",
        29 => "illegal seek",
        30 => "read-only file system",
        31 => "too many links",
        32 => "broken pipe",
        33 => "numerical argument out of domain",
        34 => "numerical result out of range",
        35 => "resource deadlock avoided",
        36 => "file name too long",
        37 => "no locks available",
        38 => "function not implemented",
        39 => "directory not empty",
        40 => "too many levels of symbolic links",
        42 => "no message of desired type",
        43 => "identifier removed",
        44 => "channel number out of range",
        45 => "level 2 not synchronized",
        46 => "level 3 halted",
        47 => "level 3 reset",
        48 => "link number out of range",
        49 => "protocol driver not attached",
        50 => "no CSI structure available",
        51 => "level 2 halted",
        52 => "invalid exchange",
        53 => "invalid request descriptor",
        54 => "exchange full",
        55 => "no anode",
        56 => "invalid request code",
        57 => "invalid slot",
        59 => "bad font file format",
        60 => "device not a stream",
        61 => "no data available",
        62 => "timer expired",
        63 => "out of streams resources",
        64 => "machine is not on the network",
        65 => "package not installed",
        66 => "object is remote",
        67 => "link has been severed",
        68 => "advertise error",
        69 => "srmount error",
        70 => "communication error on send",
        71 => "protocol error",
        72 => "multihop attempted",
        73 => "RFS specific error",
        74 => "bad message",
        75 => "value too large for defined data type",
        76 => "name not unique on network",
        77 => "file descriptor in bad state",
        78 => "remote address changed",
        79 => "can not access a needed shared library",
        80 => "accessing a corrupted shared library",
        81 => ".lib section in a.out corrupted",
        82 => "attempting to link in too many shared libraries",
        83 => "cannot exec a shared library directly",
        84 => "invalid or incomplete multibyte or wide character",
        85 => "interrupted system call should be restarted",
        86 => "streams pipe error",
        87 => "too many users",
        88 => "socket operation on non-socket",
        89 => "destination address required",
        90 => "message too long",
        91 => "protocol wrong type for socket",
        92 => "protocol not available",
        93 => "protocol not supported",
        94 => "socket type not supported",
        95 => "operation not supported",
        96 => "protocol family not supported",
        97 => "address family not supported by protocol",
        98 => "address already in use",
        99 => "cannot assign requested address",
        100 => "network is down",
        101 => "network is unreachable",
        102 => "network dropped connection on reset",
        103 => "software caused connection abort",
        104 => "connection reset by peer",
        105 => "no buffer space available",
        106 => "transport endpoint is already connected",
        107 => "transport endpoint is not connected",
        108 => "cannot send after transport endpoint shutdown",
        109 => "too many references: cannot splice",
        110 => "connection timed out",
        111 => "connection refused",
        112 => "host is down",
        113 => "no route to host",
        114 => "operation already in progress",
        115 => "operation now in progress",
        116 => "stale file handle",
        117 => "structure needs cleaning",
        118 => "not a XENIX named type file",
        119 => "no XENIX semaphores available",
        120 => "is a named type file",
        121 => "remote I/O error",
        122 => "disk quota exceeded",
        123 => "no medium found",
        124 => "wrong medium type",
        125 => "operation canceled",
        126 => "required key not available",
        127 => "key has expired",
        128 => "key has been revoked",
        129 => "key was rejected by service",
        130 => "owner died",
        131 => "state not recoverable",
        132 => "operation not possible due to RF-kill",
        #[cfg(not(target_arch = "x86_64"))]
        133 => "memory page has hardware error",
        _ => return None,
    })
}

/// Go's `syscall.Signal.String()` for Linux.
pub(crate) fn signal_string(sig: i32) -> String {
    let s = match sig {
        1 => "hangup",
        2 => "interrupt",
        3 => "quit",
        4 => "illegal instruction",
        5 => "trace/breakpoint trap",
        6 => "aborted",
        7 => "bus error",
        8 => "floating point exception",
        9 => "killed",
        10 => "user defined signal 1",
        11 => "segmentation fault",
        12 => "user defined signal 2",
        13 => "broken pipe",
        14 => "alarm clock",
        15 => "terminated",
        16 => "stack fault",
        17 => "child exited",
        18 => "continued",
        19 => "stopped (signal)",
        20 => "stopped",
        21 => "stopped (tty input)",
        22 => "stopped (tty output)",
        23 => "urgent I/O condition",
        24 => "CPU time limit exceeded",
        25 => "file size limit exceeded",
        26 => "virtual timer expired",
        27 => "profiling timer expired",
        28 => "window changed",
        29 => "I/O possible",
        30 => "power failure",
        31 => "bad system call",
        _ => return format!("signal {sig}"),
    };
    s.to_string()
}

/// Go's `strconv.Quote` (what `%q` prints for a string), over raw bytes so
/// non-UTF-8 paths quote as Go quotes them (`\xNN` per invalid byte).
///
/// `unicode.IsPrint` is approximated for non-ASCII code points: control,
/// non-ASCII whitespace, format/private-use and noncharacter code points
/// are escaped; everything else is printed literally. Go's tables also
/// escape unassigned code points, which this does not.
pub fn go_quote(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut rest = s;
    while !rest.is_empty() {
        let (ch, width) = decode_utf8(rest);
        match ch {
            None => {
                let b = rest.first().copied().unwrap_or(0);
                out.push_str(&format!("\\x{b:02x}"));
            }
            Some(c) => escape_rune(&mut out, c),
        }
        rest = rest.get(width..).unwrap_or(&[]);
    }
    out.push('"');
    out
}

/// Decodes one UTF-8 sequence; `None` with width 1 for an invalid byte, as
/// Go's `utf8.DecodeRune` returns `(RuneError, 1)`.
fn decode_utf8(s: &[u8]) -> (Option<char>, usize) {
    let max = s.len().min(4);
    for w in 1..=max {
        if let Some(prefix) = s.get(..w)
            && let Ok(st) = std::str::from_utf8(prefix)
        {
            return (st.chars().next(), w);
        }
    }
    (None, 1)
}

fn escape_rune(out: &mut String, c: char) {
    if c == '"' || c == '\\' {
        out.push('\\');
        out.push(c);
        return;
    }
    if is_print(c) {
        out.push(c);
        return;
    }
    match c {
        '\u{07}' => out.push_str("\\a"),
        '\u{08}' => out.push_str("\\b"),
        '\u{0c}' => out.push_str("\\f"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\u{0b}' => out.push_str("\\v"),
        _ => {
            let n = c as u32;
            if n < 0x20 || n == 0x7f {
                out.push_str(&format!("\\x{n:02x}"));
            } else if n < 0x10000 {
                out.push_str(&format!("\\u{n:04x}"));
            } else {
                out.push_str(&format!("\\U{n:08x}"));
            }
        }
    }
}

fn is_print(c: char) -> bool {
    let n = c as u32;
    if n < 0x80 {
        return (0x20..0x7f).contains(&n);
    }
    if c.is_control() || c.is_whitespace() {
        return false;
    }
    !matches!(n,
        0xad                    // soft hyphen (Cf)
        | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x180e
        | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f
        | 0xfeff | 0xfff9..=0xfffb
        | 0xe000..=0xf8ff       // private use
        | 0xfdd0..=0xfdef       // noncharacters
        | 0xf0000..=0x10ffff
        | 0xe0000..=0xe007f)
        && (n & 0xfffe) != 0xfffe
}

/// Go's `%v` of a `[]string`: `[a b c]`.
pub(crate) fn go_string_slice(v: &[impl AsRef<str>]) -> String {
    let mut s = String::from("[");
    for (i, e) in v.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(e.as_ref());
    }
    s.push(']');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_strings() {
        assert_eq!(errno_string(Errno::NOENT), "no such file or directory");
        assert_eq!(errno_string(Errno::INVAL), "invalid argument");
        assert_eq!(errno_string(Errno::BUSY), "device or resource busy");
        assert_eq!(errno_string(Errno::from_raw_os_error(4000)), "errno 4000");
    }

    #[test]
    fn quote() {
        assert_eq!(go_quote(b"abc"), r#""abc""#);
        assert_eq!(go_quote(b"a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(go_quote(b"\n\t\x00\x7f"), r#""\n\t\x00\x7f""#);
        assert_eq!(go_quote(b"\xff/x"), r#""\xff/x""#);
        assert_eq!(go_quote("héllo".as_bytes()), "\"héllo\"");
        assert_eq!(go_quote("\u{200b}".as_bytes()), r#""\u200b""#);
        assert_eq!(go_quote("\u{a0}".as_bytes()), r#""\u00a0""#);
        assert_eq!(go_quote(b""), r#""""#);
        // Truncated multi-byte sequence: each byte escaped.
        assert_eq!(go_quote(b"\xe2\x82"), r#""\xe2\x82""#);
    }

    #[test]
    fn slices() {
        assert_eq!(go_string_slice(&[] as &[&str]), "[]");
        assert_eq!(go_string_slice(&["a", "b"]), "[a b]");
    }

    #[test]
    fn signals() {
        assert_eq!(signal_string(9), "killed");
        assert_eq!(signal_string(40), "signal 40");
    }
}
