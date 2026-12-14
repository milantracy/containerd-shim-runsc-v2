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

//! Pure option handling from `core/mount/mount_linux.go`:
//! `parseMountOptions`, `hasDirectIO`, `compactLowerdirOption`,
//! `findOverlayLowerdirs`, `longestCommonPrefix`, `optionsSize`, and the
//! ID-mapping parsers from `mount_idmapped_linux.go`.

use crate::error::Error;
use crate::gopath;

// Mount flags (linux/mount.h). Go uses the `unix.MS_*` values.
pub(crate) const MS_RDONLY: u64 = 0x1;
pub(crate) const MS_NOSUID: u64 = 0x2;
pub(crate) const MS_NODEV: u64 = 0x4;
pub(crate) const MS_NOEXEC: u64 = 0x8;
pub(crate) const MS_SYNCHRONOUS: u64 = 0x10;
pub(crate) const MS_REMOUNT: u64 = 0x20;
pub(crate) const MS_MANDLOCK: u64 = 0x40;
pub(crate) const MS_DIRSYNC: u64 = 0x80;
pub(crate) const MS_NOATIME: u64 = 0x400;
pub(crate) const MS_NODIRATIME: u64 = 0x800;
pub(crate) const MS_BIND: u64 = 0x1000;
pub(crate) const MS_REC: u64 = 0x4000;
pub(crate) const MS_SILENT: u64 = 0x8000;
pub(crate) const MS_UNBINDABLE: u64 = 0x20000;
pub(crate) const MS_PRIVATE: u64 = 0x40000;
pub(crate) const MS_SLAVE: u64 = 0x80000;
pub(crate) const MS_SHARED: u64 = 0x100000;
pub(crate) const MS_RELATIME: u64 = 0x200000;
pub(crate) const MS_STRICTATIME: u64 = 0x1000000;

/// Parsed mount options (Go `mountOpt`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MountOpt {
    pub flags: u64,
    pub data: Vec<String>,
    pub losetup: bool,
    pub uidmap: String,
    pub gidmap: String,
}

/// The flags table of `parseMountOptions`: (option, clear, flag).
///
/// Go's table has no propagation entries (`private`, `rshared`, ...), so
/// those options end up in the data string, as in Go.
const FLAGS: &[(&str, bool, u64)] = &[
    ("async", true, MS_SYNCHRONOUS),
    ("atime", true, MS_NOATIME),
    ("bind", false, MS_BIND),
    ("defaults", false, 0),
    ("dev", true, MS_NODEV),
    ("diratime", true, MS_NODIRATIME),
    ("dirsync", false, MS_DIRSYNC),
    ("exec", true, MS_NOEXEC),
    ("mand", false, MS_MANDLOCK),
    ("noatime", false, MS_NOATIME),
    ("nodev", false, MS_NODEV),
    ("nodiratime", false, MS_NODIRATIME),
    ("noexec", false, MS_NOEXEC),
    ("nomand", true, MS_MANDLOCK),
    ("norelatime", true, MS_RELATIME),
    ("nostrictatime", true, MS_STRICTATIME),
    ("nosuid", false, MS_NOSUID),
    ("rbind", false, MS_BIND | MS_REC),
    ("relatime", false, MS_RELATIME),
    ("remount", false, MS_REMOUNT),
    ("ro", false, MS_RDONLY),
    ("rw", true, MS_RDONLY),
    ("strictatime", false, MS_STRICTATIME),
    ("suid", true, MS_NOSUID),
    ("sync", false, MS_SYNCHRONOUS),
];

/// Go `parseMountOptions`.
pub(crate) fn parse_mount_options(options: &[String]) -> MountOpt {
    let mut opt = MountOpt::default();
    for o in options {
        let entry = FLAGS.iter().find(|(name, _, _)| *name == o.as_str());
        match entry {
            // "defaults" has flag 0, so Go treats it as data.
            Some(&(_, clear, flag)) if flag != 0 => {
                if clear {
                    opt.flags &= !flag;
                } else {
                    opt.flags |= flag;
                }
            }
            _ => {
                if o == "loop" {
                    opt.losetup = true;
                } else if let Some(v) = o.strip_prefix("uidmap=") {
                    opt.uidmap = v.to_string();
                } else if let Some(v) = o.strip_prefix("gidmap=") {
                    opt.gidmap = v.to_string();
                } else {
                    opt.data.push(o.clone());
                }
            }
        }
    }
    opt
}

/// Go `hasDirectIO`: removes the first `direct-io` option.
pub(crate) fn has_direct_io(mut opts: Vec<String>) -> (bool, Vec<String>) {
    if let Some(idx) = opts.iter().position(|o| o == "direct-io") {
        opts.remove(idx);
        return (true, opts);
    }
    (false, opts)
}

/// Go `optionsSize`: the summed byte length of the options.
pub(crate) fn options_size(opts: &[String]) -> usize {
    opts.iter()
        .fold(0usize, |acc, o| acc.saturating_add(o.len()))
}

/// Go `findOverlayLowerdirs`: index of the first `lowerdir=` option and its
/// colon-separated dirs.
pub(crate) fn find_overlay_lowerdirs(opts: &[String]) -> Option<(usize, Vec<&str>)> {
    let idx = opts.iter().position(|o| o.starts_with("lowerdir="))?;
    let v = opts.get(idx)?.strip_prefix("lowerdir=")?;
    Some((idx, v.split(':').collect()))
}

/// Go `longestCommonPrefix` (bytewise; the result may end inside a UTF-8
/// sequence, as in Go).
pub(crate) fn longest_common_prefix<'a>(strs: &[&'a [u8]]) -> &'a [u8] {
    let (first, rest) = match strs.split_first() {
        None => return &[],
        Some(x) => x,
    };
    if rest.is_empty() {
        return first;
    }
    let mut min = *first;
    let mut max = *first;
    for s in rest {
        if min > *s {
            min = s;
        }
        if max < *s {
            max = s;
        }
    }
    for (i, (a, b)) in min.iter().zip(max.iter()).enumerate() {
        if a != b {
            return min.get(..i).unwrap_or(&[]);
        }
    }
    min
}

/// Go `compactLowerdirOption`: returns the common dir (with a trailing
/// slash, or empty when nothing was compacted) and the new options, with
/// the `lowerdir=` option moved to the end and made relative.
pub(crate) fn compact_lowerdir_option(opts: &[String]) -> (String, Vec<String>) {
    let unchanged = || (String::new(), opts.to_vec());
    let Some((idx, dirs)) = find_overlay_lowerdirs(opts) else {
        return unchanged();
    };
    if dirs.len() == 1 {
        return unchanged();
    }
    let bytes: Vec<&[u8]> = dirs.iter().map(|d| d.as_bytes()).collect();
    let common = longest_common_prefix(&bytes);
    if common.is_empty() {
        return unchanged();
    }
    let mut commondir = gopath::dir(common);
    if commondir == b"/" || commondir == b"." {
        return unchanged();
    }
    commondir.push(b'/');

    let mut newdirs: Vec<&str> = Vec::with_capacity(dirs.len());
    for dir in &dirs {
        if dir.len() <= commondir.len() {
            return unchanged();
        }
        // commondir ends in '/', so this is a char boundary whenever `dir`
        // starts with it; `get` also covers the (Go-unchecked) case where
        // it does not.
        match dir.get(commondir.len()..) {
            Some(d) => newdirs.push(d),
            None => return unchanged(),
        }
    }
    let Ok(commondir) = String::from_utf8(commondir) else {
        return unchanged();
    };

    let mut newopts = opts.to_vec();
    newopts.remove(idx);
    newopts.push(format!("lowerdir={}", newdirs.join(":")));
    (commondir, newopts)
}

/// One `container-id:host-id:size` entry (Go `syscall.SysProcIDMap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdMap {
    pub container_id: i64,
    pub host_id: i64,
    pub size: i64,
}

/// Go `strconv.Atoi` error text: `strconv.Atoi: parsing "x": invalid syntax`
/// (or `value out of range`).
fn atoi(s: &str) -> Result<i64, Error> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::msg(format!(
            "strconv.Atoi: parsing {}: invalid syntax",
            crate::error::go_quote(s.as_bytes())
        )));
    }
    s.parse::<i64>().map_err(|_| {
        Error::msg(format!(
            "strconv.Atoi: parsing {}: value out of range",
            crate::error::go_quote(s.as_bytes())
        ))
    })
}

/// Go `parseIDMapping`.
pub(crate) fn parse_id_mapping(mapping: &str) -> Result<IdMap, Error> {
    let parts: Vec<&str> = mapping.split(':').collect();
    let [c, h, s] = parts.as_slice() else {
        return Err(Error::msg(
            "user namespace mappings require the format `container-id:host-id:size`",
        ));
    };
    let container_id = atoi(c).map_err(|e| {
        Error::msg(format!(
            "invalid container id for user namespace remapping, {e}"
        ))
    })?;
    let host_id = atoi(h)
        .map_err(|e| Error::msg(format!("invalid host id for user namespace remapping, {e}")))?;
    let size = atoi(s)
        .map_err(|e| Error::msg(format!("invalid size for user namespace remapping, {e}")))?;
    if container_id < 0 || host_id < 0 || size < 0 {
        return Err(Error::msg(format!(
            "invalid mapping {mapping}, all IDs and size must be positive integers"
        )));
    }
    Ok(IdMap {
        container_id,
        host_id,
        size,
    })
}

/// Go `parseIDMappingList`.
pub(crate) fn parse_id_mapping_list(mappings: &str) -> Result<Vec<IdMap>, Error> {
    mappings.split(',').map(parse_id_mapping).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_flags_and_data() {
        let o = parse_mount_options(&s(&[
            "ro", "nosuid", "nodev", "bind", "foo=bar", "defaults",
        ]));
        assert_eq!(o.flags, MS_RDONLY | MS_NOSUID | MS_NODEV | MS_BIND);
        assert_eq!(o.data, s(&["foo=bar", "defaults"]));
        assert!(!o.losetup);

        let o = parse_mount_options(&s(&["ro", "rw"]));
        assert_eq!(o.flags, 0);
        let o = parse_mount_options(&s(&["rbind", "suid", "nosuid", "remount"]));
        assert_eq!(o.flags, MS_BIND | MS_REC | MS_NOSUID | MS_REMOUNT);

        // Propagation and x- options are not in Go's table: they are data.
        let o = parse_mount_options(&s(&["rprivate", "x-foo", "lowerdir=/a"]));
        assert_eq!(o.flags, 0);
        assert_eq!(o.data, s(&["rprivate", "x-foo", "lowerdir=/a"]));

        let o = parse_mount_options(&s(&["loop", "uidmap=0:1:2", "gidmap=0:3:4", "uidmap"]));
        assert!(o.losetup);
        assert_eq!(o.uidmap, "0:1:2");
        assert_eq!(o.gidmap, "0:3:4");
        assert_eq!(o.data, s(&["uidmap"]));

        assert_eq!(parse_mount_options(&[]), MountOpt::default());
    }

    #[test]
    fn direct_io() {
        assert_eq!(
            has_direct_io(s(&["a", "direct-io", "b", "direct-io"])),
            (true, s(&["a", "b", "direct-io"]))
        );
        assert_eq!(has_direct_io(s(&["a"])), (false, s(&["a"])));
    }

    // From containerd mount_linux_test.go TestLongestCommonPrefix.
    #[test]
    fn lcp() {
        let cases: &[(&[&str], &str)] = &[
            (&[], ""),
            (&["foo"], "foo"),
            (&["foo", "bar"], ""),
            (&["foo", "foo"], "foo"),
            (&["foo", "foobar"], "foo"),
            (&["foo", "", "foobar"], ""),
        ];
        for (i, (input, want)) in cases.iter().enumerate() {
            let b: Vec<&[u8]> = input.iter().map(|x| x.as_bytes()).collect();
            assert_eq!(longest_common_prefix(&b), want.as_bytes(), "case {}", i + 1);
        }
    }

    // From containerd mount_linux_test.go TestCompactLowerdirOption.
    #[test]
    fn compact() {
        let cases: &[(&[&str], &str, &[&str])] = &[
            (&["workdir=a"], "", &["workdir=a"]),
            (
                &["workdir=a", "lowerdir=b"],
                "",
                &["workdir=a", "lowerdir=b"],
            ),
            (
                &["lowerdir=/snapshots/1/fs:/snapshots/10/fs"],
                "/snapshots/",
                &["lowerdir=1/fs:10/fs"],
            ),
            (
                &["lowerdir=/snapshots/1/fs:/snapshots/10/fs:/snapshots/2/fs"],
                "/snapshots/",
                &["lowerdir=1/fs:10/fs:2/fs"],
            ),
            (
                &["lowerdir=/snapshots/1/fs:/other_snapshots/1/fs"],
                "",
                &["lowerdir=/snapshots/1/fs:/other_snapshots/1/fs"],
            ),
            (&["lowerdir=a:aaa"], "", &["lowerdir=a:aaa"]),
            // Extra cases.
            (
                &["workdir=w", "lowerdir=/s/x/1:/s/x/2", "upperdir=u"],
                "/s/x/",
                &["workdir=w", "upperdir=u", "lowerdir=1:2"],
            ),
            // A dir equal to the common dir: unchanged.
            (&["lowerdir=/s/a/:/s/a/b"], "", &["lowerdir=/s/a/:/s/a/b"]),
            (&["lowerdir="], "", &["lowerdir="]),
            (&["lowerdir=::"], "", &["lowerdir=::"]),
            // Multi-byte characters around the split point.
            (&["lowerdir=/sé/1é:/sé/1ê"], "/sé/", &["lowerdir=1é:1ê"]),
        ];
        for (i, (opts, dir, newopts)) in cases.iter().enumerate() {
            let (d, o) = compact_lowerdir_option(&s(opts));
            assert_eq!(d, *dir, "case {}", i + 1);
            assert_eq!(o, s(newopts), "case {}", i + 1);
        }
    }

    #[test]
    fn size() {
        assert_eq!(options_size(&s(&["ab", "cde"])), 5);
        assert_eq!(options_size(&[]), 0);
    }

    #[test]
    fn idmap_parse() {
        assert_eq!(
            parse_id_mapping_list("0:1000:65536,1:2:3").ok(),
            Some(vec![
                IdMap {
                    container_id: 0,
                    host_id: 1000,
                    size: 65536
                },
                IdMap {
                    container_id: 1,
                    host_id: 2,
                    size: 3
                },
            ])
        );
        let e = |m: &str| parse_id_mapping_list(m).err().map(|e| e.to_string());
        assert_eq!(
            e("0:1"),
            Some("user namespace mappings require the format `container-id:host-id:size`".into())
        );
        assert_eq!(
            e("a:1:2"),
            Some(
                "invalid container id for user namespace remapping, strconv.Atoi: parsing \"a\": invalid syntax"
                    .into()
            )
        );
        assert_eq!(
            e("0:-1:2"),
            Some("invalid mapping 0:-1:2, all IDs and size must be positive integers".into())
        );
        assert_eq!(
            e("0:1:99999999999999999999"),
            Some(
                "invalid size for user namespace remapping, strconv.Atoi: parsing \"99999999999999999999\": value out of range"
                    .into()
            )
        );
        assert!(e("").is_some());
    }
}
