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

//! `/proc/self/mountinfo` parsing (moby/sys/mountinfo
//! `GetMountsFromReader`) and containerd's `mount.Lookup`, as needed by the
//! FUSE helper path.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::error::{Error, go_quote, io_errno};

/// The fields of `mountinfo.Info` this crate uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Info {
    pub id: i64,
    pub mountpoint: Vec<u8>,
}

/// moby/sys/mountinfo `unescape` (octal `\NNN` sequences).
fn unescape(path: &[u8]) -> Result<Vec<u8>, String> {
    if !path.contains(&b'\\') {
        return Ok(path.to_vec());
    }
    let mut buf = Vec::with_capacity(path.len());
    let mut i = 0usize;
    while let Some(&c) = path.get(i) {
        if c != b'\\' {
            buf.push(c);
            i += 1;
            continue;
        }
        let s = path.get(i..).unwrap_or(&[]);
        if s.len() < 4 {
            return Err(format!("bad escape sequence {}: too short", go_quote(s)));
        }
        let s3 = s.get(..3).unwrap_or(&[]);
        match s.get(1) {
            Some(&d @ b'0'..=b'7') => {
                let mut v: u8 = d - b'0';
                for j in 2..4 {
                    let x = s.get(j).copied().unwrap_or(0);
                    if !(b'0'..=b'7').contains(&x) {
                        return Err(format!("bad escape sequence {}: not a digit", go_quote(s3)));
                    }
                    // Go computes this in a byte, so it wraps.
                    v = (v << 3) | (x - b'0');
                }
                buf.push(v);
                i += 4;
            }
            _ => {
                // Go: fmt.Errorf("bad escape sequence %q: not a digit" + s[:3])
                // -- the argument is concatenated into the format.
                return Err(format!(
                    "bad escape sequence %!q(MISSING): not a digit{}",
                    String::from_utf8_lossy(s3)
                ));
            }
        }
    }
    Ok(buf)
}

/// Go `strconv.Atoi` with errors ignored (0 on error).
fn atoi0(s: &[u8]) -> i64 {
    std::str::from_utf8(s)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// moby/sys/mountinfo `GetMountsFromReader`, with a filter on the mount
/// point.
pub(crate) fn parse_mountinfo(
    data: &[u8],
    keep: impl Fn(&[u8]) -> bool,
) -> Result<Vec<Info>, Error> {
    let mut out = Vec::new();
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if data.last() == Some(&b'\n') || data.is_empty() {
        lines.pop();
    }
    for line in lines {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let text = String::from_utf8_lossy(line);
        let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
        let n = fields.len();
        if n < 10 {
            return Err(Error::msg(format!(
                "parsing '{text}' failed: not enough fields ({n})"
            )));
        }
        let mut sep = n - 4;
        while fields.get(sep).copied() != Some(&b"-"[..]) {
            sep -= 1;
            if sep == 5 {
                return Err(Error::msg(format!(
                    "parsing '{text}' failed: missing - separator"
                )));
            }
        }
        let field = |i: usize| fields.get(i).copied().unwrap_or(&[]);
        let fail = |what: &str, f: &[u8], e: String| {
            Error::msg(format!(
                "parsing '{}' failed: {what}: {e}",
                String::from_utf8_lossy(f)
            ))
        };
        let mountpoint = unescape(field(4)).map_err(|e| fail("mount point", field(4), e))?;
        unescape(field(sep + 1)).map_err(|e| fail("fstype", field(sep + 1), e))?;
        unescape(field(sep + 2)).map_err(|e| fail("source", field(sep + 2), e))?;
        let id = atoi0(field(0));
        let mm: Vec<&[u8]> = field(2).splitn(3, |&b| b == b':').collect();
        if mm.len() != 2 {
            let mm: Vec<String> = mm
                .iter()
                .map(|m| String::from_utf8_lossy(m).into())
                .collect();
            return Err(Error::msg(format!(
                "parsing '{text}' failed: unexpected major:minor pair {}",
                crate::error::go_string_slice(&mm)
            )));
        }
        unescape(field(3)).map_err(|e| fail("root", field(3), e))?;
        if keep(&mountpoint) {
            out.push(Info { id, mountpoint });
        }
    }
    Ok(out)
}

fn read_mountinfo() -> Result<Vec<u8>, Error> {
    let path = if Path::new("/proc/thread-self/mountinfo").exists() {
        "/proc/thread-self/mountinfo"
    } else {
        "/proc/self/mountinfo"
    };
    std::fs::read(path).map_err(|e| Error::path_error("open", path.as_bytes(), io_errno(&e)))
}

/// containerd `mount.Lookup`: the mount info of the longest mount point
/// that is a (string) prefix of the canonicalized `dir`.
pub(crate) fn lookup(dir: &[u8]) -> Result<Info, Error> {
    let p = Path::new(OsStr::from_bytes(dir));
    let resolved = std::fs::canonicalize(p).map_err(|e| {
        // Go's EvalSymlinks names the component that failed; we only know
        // the whole path.
        Error::path_error("lstat", dir, io_errno(&e))
    })?;
    let resolved = resolved.as_os_str().as_bytes().to_vec();
    let data = read_mountinfo().map_err(|e| {
        Error::wrap(
            format!("failed to find the mount info for {}", go_quote(&resolved)),
            e,
        )
    })?;
    let mounts = parse_mountinfo(&data, |mp| resolved.starts_with(mp)).map_err(|e| {
        Error::wrap(
            format!("failed to find the mount info for {}", go_quote(&resolved)),
            e,
        )
    })?;
    let mut best: Option<&Info> = None;
    for m in &mounts {
        if m.mountpoint.len() > best.map_or(0, |b| b.mountpoint.len()) {
            best = Some(m);
        }
    }
    // Go starts with index 0 and only replaces it on a strictly longer
    // mount point.
    match best.or(mounts.first()) {
        Some(m) => Ok(m.clone()),
        None => Err(Error::msg(format!(
            "failed to find the mount info for {}",
            go_quote(&resolved)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
        30 22 0:25 / /a\\040b rw - tmpfs tmpfs rw\n\
        31 30 0:26 / /a\\040b/c rw shared:2 master:3 - tmpfs tmpfs rw\n";

    #[test]
    fn parse() {
        let all = parse_mountinfo(SAMPLE, |_| true).ok();
        assert_eq!(
            all,
            Some(vec![
                Info {
                    id: 22,
                    mountpoint: b"/".to_vec()
                },
                Info {
                    id: 30,
                    mountpoint: b"/a b".to_vec()
                },
                Info {
                    id: 31,
                    mountpoint: b"/a b/c".to_vec()
                },
            ])
        );
        let e = parse_mountinfo(b"1 2 3\n", |_| true)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            e.as_deref(),
            Some("parsing '1 2 3' failed: not enough fields (3)")
        );
        let e = parse_mountinfo(b"1 2 3:4 / /m rw a b c d e\n", |_| true)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            e.as_deref(),
            Some("parsing '1 2 3:4 / /m rw a b c d e' failed: missing - separator")
        );
        let e = parse_mountinfo(b"1 2 3 / /m rw - t s o\n", |_| true)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            e.as_deref(),
            Some("parsing '1 2 3 / /m rw - t s o' failed: unexpected major:minor pair [3]")
        );
        assert_eq!(parse_mountinfo(b"", |_| true).ok(), Some(vec![]));
    }

    #[test]
    fn unescapes() {
        assert_eq!(unescape(b"a\\040b").ok(), Some(b"a b".to_vec()));
        assert_eq!(unescape(b"\\777").ok(), Some(vec![0xff]));
        assert_eq!(
            unescape(b"a\\04").err().as_deref(),
            Some("bad escape sequence \"\\\\04\": too short")
        );
        assert_eq!(
            unescape(b"\\0x0").err().as_deref(),
            Some("bad escape sequence \"\\\\0x\": not a digit")
        );
        assert_eq!(
            unescape(b"\\x00").err().as_deref(),
            Some("bad escape sequence %!q(MISSING): not a digit\\x0")
        );
    }

    #[test]
    fn lookup_root() {
        // "/" is always a mount point that prefixes everything.
        let info = lookup(b"/").ok();
        assert!(info.is_some_and(|i| i.mountpoint == b"/"));
        let e = lookup(b"/nonexistent-rootfs-mount-test")
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            e.as_deref(),
            Some("lstat /nonexistent-rootfs-mount-test: no such file or directory")
        );
    }
}
