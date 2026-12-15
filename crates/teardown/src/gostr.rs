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

//! Byte-exact ports of the Go standard library helpers whose behavior the
//! ported code depends on: `filepath.Clean`/`Join`/`Dir`, `strings.Fields`,
//! `bufio.ScanLines` (including its 64 KiB token limit), `strconv.Quote`, and
//! `syscall.Errno.Error()`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// `filepath.Clean` on bytes.
pub(crate) fn clean(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path.first() == Some(&b'/');
    let n = path.len();
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut r = 0;
    let mut dotdot = 0;
    if rooted {
        out.push(b'/');
        r = 1;
        dotdot = 1;
    }
    let at = |i: usize| path.get(i).copied();
    while r < n {
        let c = at(r);
        let next = at(r + 1);
        if c == Some(b'/') || (c == Some(b'.') && (next.is_none() || next == Some(b'/'))) {
            // Empty or "." element.
            r += 1;
        } else if c == Some(b'.')
            && next == Some(b'.')
            && (at(r + 2).is_none() || at(r + 2) == Some(b'/'))
        {
            r += 2;
            if out.len() > dotdot {
                let mut w = out.len() - 1;
                while w > dotdot && out.get(w) != Some(&b'/') {
                    w -= 1;
                }
                out.truncate(w);
            } else if !rooted {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(b"..");
                dotdot = out.len();
            }
        } else {
            if (rooted && out.len() != 1) || (!rooted && !out.is_empty()) {
                out.push(b'/');
            }
            while let Some(b) = at(r) {
                if b == b'/' {
                    break;
                }
                out.push(b);
                r += 1;
            }
        }
    }
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// `filepath.Join` on bytes: joins the non-empty elements with `/` and
/// cleans the result; all-empty gives an empty path.
pub(crate) fn join(elems: &[&[u8]]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut any = false;
    for e in elems.iter().filter(|e| !e.is_empty()) {
        if any {
            buf.push(b'/');
        }
        buf.extend_from_slice(e);
        any = true;
    }
    if !any {
        return Vec::new();
    }
    clean(&buf)
}

/// `filepath.Dir` on bytes.
pub(crate) fn dir(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => clean(path.get(..=i).unwrap_or(path)),
        None => clean(b""),
    }
}

pub(crate) fn path_bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}

pub(crate) fn bytes_path(b: Vec<u8>) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&b))
}

/// Text of a path as Go would print it (Go strings carry raw bytes; Rust
/// display needs UTF-8, so invalid bytes become U+FFFD).
pub(crate) fn show(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// `strings.Fields`: splits around runs of `unicode.IsSpace` runes. Invalid
/// UTF-8 bytes are never space, as in Go. Rust's `char::is_whitespace` is
/// the Unicode `White_Space` property, which is exactly Go's set.
pub(crate) fn fields(s: &[u8]) -> Vec<&[u8]> {
    // (byte offset, is_space) for every rune; invalid bytes are runes too.
    let mut units: Vec<(usize, bool)> = Vec::new();
    let mut pos = 0;
    for chunk in s.utf8_chunks() {
        for (i, c) in chunk.valid().char_indices() {
            units.push((pos + i, c.is_whitespace()));
        }
        pos += chunk.valid().len();
        for i in 0..chunk.invalid().len() {
            units.push((pos + i, false));
        }
        pos += chunk.invalid().len();
    }
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (off, space) in units {
        match (space, start) {
            (true, Some(st)) => {
                out.extend(s.get(st..off));
                start = None;
            }
            (false, None) => start = Some(off),
            _ => {}
        }
    }
    if let Some(st) = start {
        out.extend(s.get(st..));
    }
    out
}

/// The lines of `content`, as a `bufio.Scanner` with `ScanLines` yields
/// them: split on `\n`, one trailing `\r` dropped. Unlike Go's scanner
/// (whose callers ignore `scanner.Err()`), a line of 64 KiB or more does not
/// silently end the scan.
pub(crate) fn scan_lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(content);
    std::iter::from_fn(move || {
        let cur = rest.take()?;
        if cur.is_empty() {
            return None;
        }
        let (line, next) = match cur.iter().position(|&b| b == b'\n') {
            Some(i) => (cur.get(..i)?, cur.get(i + 1..)?),
            None => (cur, &[][..]),
        };
        rest = Some(next);
        Some(line.strip_suffix(b"\r").unwrap_or(line))
    })
}

/// Undoes the kernel's octal escapes in a mountinfo field (`\040` for a
/// space, `\011`, `\012`, `\134`). Anything that is not a valid three-digit
/// escape is kept as it is.
pub(crate) fn unescape_octal(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while let Some(&c) = s.get(i) {
        if c == b'\\'
            && let Some(&[a @ b'0'..=b'3', b @ b'0'..=b'7', d @ b'0'..=b'7']) = s.get(i + 1..i + 4)
        {
            out.push(((a - b'0') << 6) | ((b - b'0') << 3) | (d - b'0'));
            i += 4;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `strconv.Quote` (what `%q` prints). Printability is approximated as "not
/// a control character"; Go additionally escapes unassigned code points.
pub(crate) fn quote(s: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for chunk in s.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{7}' => out.push_str("\\a"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{b}' => out.push_str("\\v"),
                c if (c as u32) < 0x20 || c == '\u{7f}' => {
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c if c.is_control() => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out.push('"');
    out
}

/// `syscall.Errno(e).Error()`. Go's Linux table is glibc's `strerror` text
/// with a lowercase first letter; we derive it the same way.
pub(crate) fn errno_text(errno: i32) -> String {
    let full = std::io::Error::from_raw_os_error(errno).to_string();
    let msg = match full.rfind(" (os error ") {
        Some(i) => full.get(..i).unwrap_or(&full),
        None => &full,
    };
    let mut chars = msg.chars();
    match chars.next() {
        Some(c) => c.to_ascii_lowercase().to_string() + chars.as_str(),
        None => format!("errno {errno}"),
    }
}

/// `strconv.ParseUint(s, 10, 32)` success value.
pub(crate) fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(v)
}

/// `bytes.Contains`.
pub(crate) fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_matches_go() {
        for (i, o) in [
            ("", "."),
            ("abc", "abc"),
            ("abc/def/", "abc/def"),
            ("a/b/c/..", "a/b"),
            ("../../abc", "../../abc"),
            ("/../abc", "/abc"),
            ("/", "/"),
            ("//abc//def//", "/abc/def"),
            ("abc/./../def", "def"),
            ("abc/../../././../def", "../../def"),
            ("./", "."),
            ("..", ".."),
            ("/..", "/"),
        ] {
            assert_eq!(clean(i.as_bytes()), o.as_bytes(), "clean({i:?})");
        }
        assert_eq!(join(&[b"pods", b"../x"]), b"x");
        assert_eq!(join(&[b"", b""]), b"");
        assert_eq!(dir(b"/a/b/c"), b"/a/b");
        assert_eq!(dir(b"c"), b".");
        assert_eq!(dir(b"/c"), b"/");
        assert_eq!(dir(b"a//b"), b"a");
    }

    #[test]
    fn fields_and_lines() {
        let f = fields(b" a\tb\xc2\xa0c \xff d ");
        assert_eq!(f, vec![&b"a"[..], b"b", b"c", b"\xff", b"d"]);
        let l: Vec<_> = scan_lines(b"a\r\n\nb").collect();
        assert_eq!(l, vec![&b"a"[..], b"", b"b"]);
        // A long line does not end the scan.
        let mut big = vec![b'x'; 1 << 20];
        big.extend_from_slice(b"\nok\n");
        assert_eq!(scan_lines(&big).count(), 2);
        assert_eq!(
            unescape_octal(br"/a\040b\011c\134e\08\9"),
            b"/a b\tc\\e\\08\\9"
        );
    }

    #[test]
    fn quote_and_errno() {
        assert_eq!(quote(b"a\"b\n\xff"), "\"a\\\"b\\n\\xff\"");
        assert_eq!(errno_text(libc::ELOOP), "too many levels of symbolic links");
        assert_eq!(errno_text(libc::ENOENT), "no such file or directory");
        assert_eq!(parse_u32(b"+1"), None);
        assert_eq!(parse_u32(b"4294967295"), Some(u32::MAX));
        assert_eq!(parse_u32(b"4294967296"), None);
    }
}
