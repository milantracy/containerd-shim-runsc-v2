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

//! Go's `path`/`path/filepath` helpers for Unix (`Clean`, `Join`, `Split`,
//! `Dir`) over bytes, and continuity's `fs.RootPath`.

use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use crate::error::{Error, io_errno};

/// Go `path.Clean`.
pub(crate) fn clean(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path.first() == Some(&b'/');
    let n = path.len();
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut r = 0usize;
    let mut dotdot = 0usize;
    if rooted {
        out.push(b'/');
        r = 1;
        dotdot = 1;
    }
    let at = |i: usize| path.get(i).copied();
    while r < n {
        if at(r) == Some(b'/') || (at(r) == Some(b'.') && (r + 1 == n || at(r + 1) == Some(b'/'))) {
            // Empty path element, or a "." element.
            r += 1;
        } else if at(r) == Some(b'.')
            && at(r + 1) == Some(b'.')
            && (r + 2 == n || at(r + 2) == Some(b'/'))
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
            while r < n && at(r) != Some(b'/') {
                if let Some(c) = at(r) {
                    out.push(c);
                }
                r += 1;
            }
        }
    }
    if out.is_empty() {
        return b".".to_vec();
    }
    out
}

/// Go `path.Join`.
pub(crate) fn join(elems: &[&[u8]]) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut any = false;
    for e in elems {
        if e.is_empty() && !any {
            continue;
        }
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

/// Go `path.Split`: `(dir, file)` split after the last slash.
pub(crate) fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => path.split_at(i + 1),
        None => (&[], path),
    }
}

/// Go `path.Dir`.
pub(crate) fn dir(path: &[u8]) -> Vec<u8> {
    clean(split(path).0)
}

/// The error continuity returns for symlink cycles.
const TOO_MANY_LINKS: &str = "too many links";

/// continuity `fs.RootPath`: joins `path` onto `root`, resolving symlinks
/// in `path` as if `root` were `/`. Missing components are kept as is.
pub(crate) fn root_path(root: &[u8], path: &[u8]) -> Result<Vec<u8>, Error> {
    if path.is_empty() {
        return Ok(root.to_vec());
    }
    let mut links = 0u32;
    let mut path = path.to_vec();
    loop {
        let before = links;
        let newpath = walk_links(root, &path, &mut links)?;
        path = newpath;
        if before == links {
            let newpath = join(&[b"/", &path]);
            if path == newpath {
                return Ok(join(&[root, &newpath]));
            }
            path = newpath;
        }
    }
}

fn walk_link(root: &[u8], path: &[u8], links: &mut u32) -> Result<(Vec<u8>, bool), Error> {
    if *links > 255 {
        return Err(Error::msg(TOO_MANY_LINKS));
    }
    let path = join(&[b"/", path]);
    if path == b"/" {
        return Ok((path, false));
    }
    let real = join(&[root, &path]);
    let real_p = Path::new(OsStr::from_bytes(&real));
    let md = match std::fs::symlink_metadata(real_p) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((path, false)),
        Err(e) => return Err(Error::path_error("lstat", &real, io_errno(&e))),
    };
    if !md.file_type().is_symlink() {
        return Ok((path, false));
    }
    let target = std::fs::read_link(real_p)
        .map_err(|e| Error::path_error("readlink", &real, io_errno(&e)))?;
    *links += 1;
    Ok((target.into_os_string().into_vec(), true))
}

fn walk_links(root: &[u8], path: &[u8], links: &mut u32) -> Result<Vec<u8>, Error> {
    let (d, file) = split(path);
    if d.is_empty() {
        return Ok(walk_link(root, file, links)?.0);
    }
    if file.is_empty() {
        // `d` ends in '/'.
        if d == b"/" {
            return Ok(d.to_vec());
        }
        return walk_links(root, d.get(..d.len() - 1).unwrap_or(&[]), links);
    }
    let newdir = walk_links(root, d, links)?;
    let (newpath, islink) = walk_link(root, &join(&[&newdir, file]), links)?;
    if !islink {
        return Ok(newpath);
    }
    if newpath.first() == Some(&b'/') {
        return Ok(newpath);
    }
    Ok(join(&[&newdir, &newpath]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_cases() {
        let cases = [
            ("", "."),
            ("abc", "abc"),
            ("abc/def/", "abc/def"),
            ("a/b/c/", "a/b/c"),
            (".", "."),
            ("..", ".."),
            ("../..", "../.."),
            ("../../abc", "../../abc"),
            ("/abc", "/abc"),
            ("/", "/"),
            ("abc//def//ghi", "abc/def/ghi"),
            ("//abc", "/abc"),
            ("abc/./def", "abc/def"),
            ("/./abc/def", "/abc/def"),
            ("abc/.", "abc"),
            ("abc/def/ghi/../jkl", "abc/def/jkl"),
            ("abc/def/../ghi/../jkl", "abc/jkl"),
            ("abc/def/..", "abc"),
            ("abc/def/../..", "."),
            ("/abc/def/../..", "/"),
            ("abc/def/../../..", ".."),
            ("/abc/def/../../..", "/"),
            ("abc/def/../../../ghi/jkl/../../../mno", "../../mno"),
            ("abc/./../def", "def"),
            ("abc//./../def", "def"),
            ("abc/../../././../def", "../../def"),
        ];
        for (i, o) in cases {
            assert_eq!(clean(i.as_bytes()), o.as_bytes(), "{i}");
        }
    }

    #[test]
    fn dir_split_join() {
        assert_eq!(dir(b"/a/b/c"), b"/a/b");
        assert_eq!(dir(b"/snapshots/1"), b"/snapshots");
        assert_eq!(dir(b"a"), b".");
        assert_eq!(dir(b"/"), b"/");
        assert_eq!(split(b"a/b"), (&b"a/"[..], &b"b"[..]));
        assert_eq!(split(b"b"), (&b""[..], &b"b"[..]));
        assert_eq!(join(&[b"", b"a", b"b/"]), b"a/b");
        assert_eq!(join(&[b"", b""]), b"");
        assert_eq!(join(&[b"/r", b"/x/../y"]), b"/r/y");
    }

    #[test]
    fn root_path_resolves_in_root() {
        let td = crate::tests::TempDir::new("rootpath");
        let root = td.path().as_os_str().as_bytes().to_vec();
        std::fs::create_dir(td.path().join("d")).ok();
        std::os::unix::fs::symlink("/d", td.path().join("abs")).ok();
        std::os::unix::fs::symlink("../../d", td.path().join("rel")).ok();
        std::os::unix::fs::symlink("loop", td.path().join("loop")).ok();
        let j = |p: &[u8]| {
            let mut r = root.clone();
            r.extend_from_slice(p);
            r
        };
        assert_eq!(root_path(&root, b"").ok(), Some(root.clone()));
        assert_eq!(root_path(&root, b"abs/x").ok(), Some(j(b"/d/x")));
        assert_eq!(root_path(&root, b"rel").ok(), Some(j(b"/d")));
        assert_eq!(root_path(&root, b"/missing/../d/").ok(), Some(j(b"/d")));
        assert_eq!(
            root_path(&root, b"loop").err().map(|e| e.to_string()),
            Some(TOO_MANY_LINKS.to_string())
        );
    }
}
