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

//! Port of `volumes_test.go`, plus symlink and JSON-preservation tests.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;

use serde_json::{Map, Value, json};

use super::*;
use crate::kubelet::{EXT4_SUPER_MAGIC, FsStat};
use crate::spec::{CONTAINER_TYPE_ANNOTATION, CONTAINER_TYPE_CONTAINER, CONTAINER_TYPE_SANDBOX};
use crate::testutil::TempDir;

const SANDBOX: &str = CONTAINER_TYPE_SANDBOX;
const CONTAINER: &str = CONTAINER_TYPE_CONTAINER;

/// `fakeStatfs`: each path in `sizes` is on a tmpfs with that size limit,
/// every other path on ext4.
fn fake_statfs(
    sizes: HashMap<String, u64>,
) -> impl Fn(&StatfsTarget<'_>) -> std::io::Result<FsStat> {
    move |t| {
        const BLOCK_SIZE: u64 = 4096;
        let mut st = FsStat {
            f_type: EXT4_SUPER_MAGIC,
            bsize: BLOCK_SIZE as i64,
            frsize: BLOCK_SIZE as i64,
            blocks: 1 << 20,
        };
        if let Some(size) = sizes.get(&String::from_utf8_lossy(t.path).into_owned()) {
            st.f_type = TMPFS_MAGIC;
            st.blocks = size / BLOCK_SIZE;
        }
        Ok(st)
    }
}

fn ann(pairs: &[(&str, &str)]) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_owned(), Value::String((*v).to_owned()));
    }
    Value::Object(m)
}

fn mount(dst: &str, typ: &str, src: &str, opts: &[&str]) -> Value {
    let mut m = Map::new();
    m.insert("destination".into(), dst.into());
    if !typ.is_empty() {
        m.insert("type".into(), typ.into());
    }
    if !src.is_empty() {
        m.insert("source".into(), src.into());
    }
    if !opts.is_empty() {
        m.insert("options".into(), json!(opts));
    }
    Value::Object(m)
}

fn spec(annotations: Option<Value>, mounts: Vec<Value>) -> Value {
    let mut m = Map::new();
    if !mounts.is_empty() {
        m.insert("mounts".into(), Value::Array(mounts));
    }
    if let Some(a) = annotations {
        m.insert("annotations".into(), a);
    }
    Value::Object(m)
}

fn vk(volume: &str, field: &str) -> String {
    format!("{VOLUME_KEY_PREFIX}{volume}.{field}")
}

fn fsk(volume: &str) -> String {
    format!("{EMPTY_DIR_ANNOTATION_PREFIX}{volume}.{EMPTY_DIR_FORCE_SHARED_FIELD}")
}

struct Fixture {
    dir: TempDir,
    vol: String,
    nonempty: String,
    mem: String,
    nonempty_mem: String,
    shm: String,
}

const UID: &str = "testuid";
const VOL: &str = "testvolume";
const NONEMPTY: &str = "nonemptyvolume";
const MEM: &str = "memvolume";
const NONEMPTY_MEM: &str = "nonemptymemvolume";
const LOG_DIR: &str = "/var/log/pods/testns_testname_testuid";
const LEGACY_LOG_DIR: &str = "/var/log/pods/testuid";

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new();
        let d = dir.path().display().to_string();
        let p = |name: &str| format!("{d}/{UID}/volumes/{EMPTY_DIR_VOLUMES_DIR}/{name}");
        let (vol, nonempty, mem, nonempty_mem) = (p(VOL), p(NONEMPTY), p(MEM), p(NONEMPTY_MEM));
        for v in [&vol, &nonempty, &mem, &nonempty_mem] {
            std::fs::create_dir_all(v).unwrap();
        }
        std::fs::write(format!("{nonempty}/file"), "hello").unwrap();
        std::fs::write(format!("{nonempty_mem}/file"), "hello").unwrap();
        let shm = format!("{d}/shm");
        Self {
            dir,
            vol,
            nonempty,
            mem,
            nonempty_mem,
            shm,
        }
    }

    fn statfs(&self) -> impl Fn(&StatfsTarget<'_>) -> std::io::Result<FsStat> + use<> {
        fake_statfs(HashMap::from([
            (self.mem.clone(), 256 << 20),
            (self.nonempty_mem.clone(), 256 << 20),
            (self.shm.clone(), 64 << 20),
        ]))
    }

    fn run(&self, spec: &mut Value) -> Result<bool, Error> {
        let statfs = self.statfs();
        let env = Env {
            pods_dir: self.dir.path().as_os_str().as_bytes(),
            statfs: &statfs,
            log: &|_, _| {},
        };
        update_volume_annotations_env(spec, &env)
    }
}

struct Case {
    name: &'static str,
    spec: Value,
    /// `None`: the spec is expected to be unchanged.
    expected: Option<Value>,
    expect_err: bool,
}

fn case(name: &'static str, spec: Value, expected: Option<Value>) -> Case {
    Case {
        name,
        spec,
        expected,
        expect_err: false,
    }
}

#[test]
fn update_volume_annotations_cases() {
    let f = Fixture::new();
    let (vol, nonempty, mem, nonempty_mem, shm) =
        (&f.vol, &f.nonempty, &f.mem, &f.nonempty_mem, &f.shm);
    let ld = SANDBOX_LOG_DIR_ANNOTATION;
    let ct = CONTAINER_TYPE_ANNOTATION;
    let ro = &["ro"][..];

    let cases = vec![
        case(
            "volume annotations for sandbox",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                ])),
                vec![],
            )),
        ),
        case(
            "volume annotations for sandbox with legacy log path",
            spec(
                Some(ann(&[
                    (ld, LEGACY_LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LEGACY_LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                ])),
                vec![],
            )),
        ),
        case(
            "tmpfs: volume annotations for container",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![
                    mount("/test", "bind", vol, ro),
                    mount("/random", "bind", "/random", ro),
                ],
            ),
            Some(spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![
                    mount("/test", "tmpfs", vol, ro),
                    mount("/random", "bind", "/random", ro),
                ],
            )),
        ),
        case(
            "non-empty volume for sandbox",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(NONEMPTY, "share"), "pod"),
                    (&vk(NONEMPTY, "type"), "tmpfs"),
                    (&vk(NONEMPTY, "options"), "ro"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(NONEMPTY, "share"), "shared"),
                    (&vk(NONEMPTY, "type"), "bind"),
                    (&vk(NONEMPTY, "options"), "ro"),
                    (&vk(NONEMPTY, "source"), nonempty),
                ])),
                vec![],
            )),
        ),
        case(
            "non-empty volume for container",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(NONEMPTY, "share"), "pod"),
                    (&vk(NONEMPTY, "type"), "tmpfs"),
                    (&vk(NONEMPTY, "options"), "ro"),
                ])),
                vec![mount("/test", "bind", nonempty, ro)],
            ),
            None,
        ),
        case(
            "force-shared: volume annotations for sandbox",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&fsk(VOL), "true"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "shared"),
                    (&vk(VOL, "type"), "bind"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                    (&fsk(VOL), "true"),
                ])),
                vec![],
            )),
        ),
        case(
            "force-shared: volume annotations for container",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&fsk(VOL), "true"),
                ])),
                vec![mount("/test", "bind", vol, ro)],
            ),
            // The mount type is left as a bind mount, so the spec is unchanged.
            None,
        ),
        case(
            "force-shared with false value is a no-op",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&fsk(VOL), "false"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                    (&fsk(VOL), "false"),
                ])),
                vec![],
            )),
        ),
        case(
            "bind: volume annotations for sandbox",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "container"),
                    (&vk(VOL, "type"), "bind"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "container"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                ])),
                vec![],
            )),
        ),
        case(
            "bind: volume annotations for container",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "container"),
                    (&vk(VOL, "type"), "bind"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![mount("/test", "bind", vol, ro)],
            ),
            None,
        ),
        case(
            "should not return error without pod log directory",
            spec(
                Some(ann(&[
                    (ct, SANDBOX),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                ])),
                vec![],
            ),
            None,
        ),
        Case {
            name: "should return error if volume path does not exist",
            spec: spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk("notexist", "share"), "pod"),
                    (&vk("notexist", "type"), "tmpfs"),
                    (&vk("notexist", "options"), "ro"),
                ])),
                vec![],
            ),
            expected: None,
            expect_err: true,
        },
        case(
            "no volume annotations for sandbox",
            spec(Some(ann(&[(ld, LOG_DIR), (ct, SANDBOX)])), vec![]),
            None,
        ),
        case(
            "no volume annotations for container",
            spec(
                Some(ann(&[(ct, CONTAINER)])),
                vec![
                    mount("/test", "bind", "/test", ro),
                    mount("/random", "bind", "/random", ro),
                ],
            ),
            None,
        ),
        case(
            "bind options removed",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                ])),
                vec![mount("/dst", "bind", vol, &["ro", "bind", "rbind"])],
            ),
            Some(spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(VOL, "share"), "pod"),
                    (&vk(VOL, "type"), "tmpfs"),
                    (&vk(VOL, "options"), "ro"),
                    (&vk(VOL, "source"), vol),
                ])),
                vec![mount("/dst", "tmpfs", vol, ro)],
            )),
        ),
        case(
            "memory-backed volume for sandbox gets host tmpfs size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate,size=268435456"),
                    (&vk(MEM, "source"), mem),
                ])),
                vec![],
            )),
        ),
        case(
            "memory-backed volume for sandbox without options gets host tmpfs size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "pod"),
                    (&vk(MEM, "type"), "tmpfs"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "pod"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "size=268435456"),
                    (&vk(MEM, "source"), mem),
                ])),
                vec![],
            )),
        ),
        case(
            "memory-backed volume for sandbox keeps explicit size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "pod"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,size=1m"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "pod"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,size=1m"),
                    (&vk(MEM, "source"), mem),
                ])),
                vec![],
            )),
        ),
        // Only volumes that the admission controller marked as memory-backed
        // (type=tmpfs) get a size.
        case(
            "disk-backed volume for sandbox does not get host tmpfs size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "bind"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                    (&vk(MEM, "source"), mem),
                ])),
                vec![],
            )),
        ),
        // Non-empty EmptyDirs are bind mounted from the host tmpfs, which
        // enforces its size limit itself.
        case(
            "non-empty memory-backed volume for sandbox does not get host tmpfs size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(NONEMPTY_MEM, "share"), "container"),
                    (&vk(NONEMPTY_MEM, "type"), "tmpfs"),
                    (&vk(NONEMPTY_MEM, "options"), "rw,rprivate"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(NONEMPTY_MEM, "share"), "shared"),
                    (&vk(NONEMPTY_MEM, "type"), "bind"),
                    (&vk(NONEMPTY_MEM, "options"), "rw,rprivate"),
                    (&vk(NONEMPTY_MEM, "source"), nonempty_mem),
                ])),
                vec![],
            )),
        ),
        // Same as above, for EmptyDirs forced to be bind mounted.
        case(
            "force-shared memory-backed volume for sandbox does not get host tmpfs size",
            spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                    (&fsk(MEM), "true"),
                ])),
                vec![],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(MEM, "share"), "shared"),
                    (&vk(MEM, "type"), "bind"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                    (&vk(MEM, "source"), mem),
                    (&fsk(MEM), "true"),
                ])),
                vec![],
            )),
        ),
        // Mount annotations are only consumed from the sandbox spec, so
        // sub-container annotations are left unchanged.
        case(
            "memory-backed volume for container",
            spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                ])),
                vec![mount("/test", "bind", mem, &["rw"])],
            ),
            Some(spec(
                Some(ann(&[
                    (ct, CONTAINER),
                    (&vk(MEM, "share"), "container"),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(MEM, "options"), "rw,rprivate"),
                ])),
                vec![mount("/test", "tmpfs", mem, &["rw"])],
            )),
        ),
        case(
            "shm-sandbox",
            spec(
                Some(ann(&[(ld, LOG_DIR), (ct, SANDBOX)])),
                vec![mount("/dev/shm", "bind", vol, &["ro", "foo"])],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(DEVSHM_NAME, "share"), "pod"),
                    (&vk(DEVSHM_NAME, "type"), "tmpfs"),
                    (&vk(DEVSHM_NAME, "options"), "rw"),
                    (&vk(DEVSHM_NAME, "source"), vol),
                ])),
                vec![mount("/dev/shm", "tmpfs", vol, &["ro", "foo"])],
            )),
        ),
        // A spec without a container-type annotation is a sandbox, so the
        // map must be created before the /dev/shm hints are added.
        case(
            "shm-sandbox-nil-annotations",
            spec(None, vec![mount("/dev/shm", "bind", vol, &["ro", "foo"])]),
            Some(spec(
                Some(ann(&[
                    (&vk(DEVSHM_NAME, "share"), "pod"),
                    (&vk(DEVSHM_NAME, "type"), "tmpfs"),
                    (&vk(DEVSHM_NAME, "options"), "rw"),
                    (&vk(DEVSHM_NAME, "source"), vol),
                ])),
                vec![mount("/dev/shm", "tmpfs", vol, &["ro", "foo"])],
            )),
        ),
        case(
            "shm-sandbox-host-tmpfs",
            spec(
                Some(ann(&[(ld, LOG_DIR), (ct, SANDBOX)])),
                vec![mount(
                    "/dev/shm",
                    "bind",
                    shm,
                    &["rbind", "ro", "nosuid", "nodev", "noexec"],
                )],
            ),
            Some(spec(
                Some(ann(&[
                    (ld, LOG_DIR),
                    (ct, SANDBOX),
                    (&vk(DEVSHM_NAME, "share"), "pod"),
                    (&vk(DEVSHM_NAME, "type"), "tmpfs"),
                    (&vk(DEVSHM_NAME, "options"), "rw,size=67108864"),
                    (&vk(DEVSHM_NAME, "source"), shm),
                ])),
                vec![mount(
                    "/dev/shm",
                    "tmpfs",
                    shm,
                    &["ro", "nosuid", "nodev", "noexec"],
                )],
            )),
        ),
        // Without a pod UID the volumes are skipped, but /dev/shm is still
        // configured (Go returns early and skips it).
        case(
            "shm-sandbox-no-pod-uid",
            spec(
                Some(ann(&[(ct, SANDBOX), (&vk(MEM, "type"), "tmpfs")])),
                vec![mount("/dev/shm", "bind", vol, &["ro", "foo"])],
            ),
            Some(spec(
                Some(ann(&[
                    (ct, SANDBOX),
                    (&vk(MEM, "type"), "tmpfs"),
                    (&vk(DEVSHM_NAME, "share"), "pod"),
                    (&vk(DEVSHM_NAME, "type"), "tmpfs"),
                    (&vk(DEVSHM_NAME, "options"), "rw"),
                    (&vk(DEVSHM_NAME, "source"), vol),
                ])),
                vec![mount("/dev/shm", "tmpfs", vol, &["ro", "foo"])],
            )),
        ),
        case(
            "shm-container",
            spec(
                Some(ann(&[(ct, CONTAINER)])),
                vec![mount("/dev/shm", "bind", vol, &["ro", "foo"])],
            ),
            Some(spec(
                Some(ann(&[(ct, CONTAINER)])),
                vec![mount("/dev/shm", "tmpfs", vol, &["ro", "foo"])],
            )),
        ),
        case(
            "shm-duplicate",
            spec(
                Some(ann(&[(ct, CONTAINER)])),
                vec![
                    mount("/dev/shm", "bind", vol, &["ro", "foo"]),
                    mount("/dev/shm", "tmpfs", "", &[]),
                    mount("/home", "bind", "/another/mount", &["rw"]),
                ],
            ),
            Some(spec(
                Some(ann(&[(ct, CONTAINER)])),
                vec![
                    mount("/dev/shm", "tmpfs", vol, &["ro", "foo"]),
                    mount("/home", "bind", "/another/mount", &["rw"]),
                ],
            )),
        ),
    ];

    // The 27 Go test cases, plus "shm-sandbox-no-pod-uid".
    assert_eq!(cases.len(), 28, "every Go test case is ported");
    for c in cases {
        let mut s = c.spec.clone();
        let expect_update = c.expected.is_some();
        let expected = c.expected.unwrap_or_else(|| c.spec.clone());
        let res = f.run(&mut s);
        if c.expect_err {
            assert!(res.is_err(), "{}: got {res:?}, want error", c.name);
            continue;
        }
        let updated = res.unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(updated, expect_update, "{}: updated", c.name);
        assert_eq!(s, expected, "{}", c.name);
    }
}

#[test]
fn missing_volume_error_text() {
    let f = Fixture::new();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk("notexist", "type"), "tmpfs"),
        ])),
        vec![],
    );
    let err = f.run(&mut s).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"get volume path for "notexist": unexpected matched volume list []"#
    );
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk("a[", "type"), "tmpfs"),
        ])),
        vec![],
    );
    let err = f.run(&mut s).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"get volume path for "a[": syntax error in pattern"#
    );
}

#[test]
fn ambiguous_volume_error_text() {
    // The same volume name under two volume types.
    let f = Fixture::new();
    let other = format!(
        "{}/{UID}/volumes/kubernetes.io~secret/{VOL}",
        f.dir.path().display()
    );
    std::fs::create_dir_all(&other).unwrap();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(VOL, "type"), "tmpfs"),
        ])),
        vec![],
    );
    let err = f.run(&mut s).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            r#"get volume path for "{VOL}": unexpected matched volume list [{} {other}]"#,
            f.vol
        )
    );
}

#[test]
fn filestore_only_emptydir_is_empty() {
    let f = Fixture::new();
    std::fs::write(format!("{}/{SELF_FILESTORE_PREFIX}abc", f.vol), "").unwrap();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(VOL, "type"), "bind"),
        ])),
        vec![],
    );
    assert!(f.run(&mut s).unwrap());
    assert_eq!(json::annotation(&s, &vk(VOL, "type")), Some("tmpfs"));
}

#[test]
fn gcs_fuse_sidecar_sets_host_uds() {
    let f = Fixture::new();
    let gcs = format!(
        "{}/{UID}/volumes/{EMPTY_DIR_VOLUMES_DIR}/{GCS_FUSE_SIDECAR_TMP_VOLUME_NAME}",
        f.dir.path().display()
    );
    std::fs::create_dir_all(&gcs).unwrap();
    std::fs::write(format!("{gcs}/socket"), "").unwrap();
    let g = GCS_FUSE_SIDECAR_TMP_VOLUME_NAME;
    // Sandbox.
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(g, "type"), "bind"),
        ])),
        vec![],
    );
    assert!(f.run(&mut s).unwrap());
    assert_eq!(json::annotation(&s, UDS_FLAG_ANNOTATION), Some("open"));
    assert_eq!(json::annotation(&s, &vk(g, "share")), Some("shared"));
    // An explicit flag is kept.
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(g, "type"), "bind"),
            (UDS_FLAG_ANNOTATION, "all"),
        ])),
        vec![],
    );
    f.run(&mut s).unwrap();
    assert_eq!(json::annotation(&s, UDS_FLAG_ANNOTATION), Some("all"));
    // Sub-container: annotation added and reported as an update (Go does not
    // report it, so the flag is not saved), mount untouched.
    let mut s = spec(
        Some(ann(&[
            (CONTAINER_TYPE_ANNOTATION, CONTAINER),
            (&vk(g, "type"), "bind"),
        ])),
        vec![mount("/x", "bind", &gcs, &[])],
    );
    assert!(f.run(&mut s).unwrap());
    assert_eq!(json::annotation(&s, UDS_FLAG_ANNOTATION), Some("open"));
    assert_eq!(json::mounts(&s)[0]["type"], "bind");
}

#[test]
fn invalid_force_shared_is_logged_and_ignored() {
    let f = Fixture::new();
    let logs = RefCell::new(Vec::new());
    let statfs = f.statfs();
    let env = Env {
        pods_dir: f.dir.path().as_os_str().as_bytes(),
        statfs: &statfs,
        log: &|l, m| logs.borrow_mut().push((l, m.to_owned())),
    };
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(VOL, "type"), "tmpfs"),
            (&fsk(VOL), "yes"),
        ])),
        vec![],
    );
    assert!(update_volume_annotations_env(&mut s, &env).unwrap());
    assert_eq!(json::annotation(&s, &vk(VOL, "type")), Some("tmpfs"));
    assert!(logs.borrow().contains(&(
        LogLevel::Warn,
        format!(r#"Ignoring invalid value "yes" for annotation "{}": strconv.ParseBool: parsing "yes": invalid syntax"#, fsk(VOL))
    )));
}

// --- D8: symlinks below the kubelet pods directory are not followed. ---

#[test]
fn symlinked_volume_dir_is_not_found() {
    let f = Fixture::new();
    let d = f.dir.path().display().to_string();
    let target = format!("{d}/elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    let link = format!("{d}/{UID}/volumes/{EMPTY_DIR_VOLUMES_DIR}/linked");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk("linked", "type"), "tmpfs"),
        ])),
        vec![],
    );
    let err = f.run(&mut s).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"get volume path for "linked": unexpected matched volume list []"#
    );
}

#[test]
fn symlinked_volume_type_dir_is_not_found() {
    let f = Fixture::new();
    let d = f.dir.path().display().to_string();
    std::fs::create_dir_all(format!("{d}/elsewhere/v")).unwrap();
    std::os::unix::fs::symlink(
        format!("{d}/elsewhere"),
        format!("{d}/{UID}/volumes/linktype"),
    )
    .unwrap();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk("v", "type"), "tmpfs"),
        ])),
        vec![],
    );
    assert!(f.run(&mut s).is_err());
}

#[test]
fn symlinked_pod_dir_is_not_found() {
    let f = Fixture::new();
    let d = f.dir.path().display().to_string();
    std::os::unix::fs::symlink(format!("{d}/{UID}"), format!("{d}/otheruid")).unwrap();
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_UID_ANNOTATION, "otheruid"),
            (&vk(VOL, "type"), "tmpfs"),
        ])),
        vec![],
    );
    let err = f.run(&mut s).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(r#"get volume path for "{VOL}": unexpected matched volume list []"#)
    );
    // The real one works.
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_UID_ANNOTATION, UID),
            (&vk(VOL, "type"), "tmpfs"),
        ])),
        vec![],
    );
    assert!(f.run(&mut s).unwrap());
}

#[test]
fn pod_uid_dotdot_cannot_escape() {
    // Go would follow "..", here the walk stays beneath the pods directory.
    let f = Fixture::new();
    let mut s = spec(
        Some(ann(&[
            (
                SANDBOX_UID_ANNOTATION,
                &format!(
                    "../{}/{UID}",
                    f.dir.path().file_name().unwrap().to_string_lossy()
                ),
            ),
            (&vk(VOL, "type"), "tmpfs"),
        ])),
        vec![],
    );
    assert!(f.run(&mut s).is_err());
}

#[test]
fn pods_dir_symlink_is_followed() {
    let f = Fixture::new();
    let link_parent = TempDir::new();
    let link = link_parent.path().join("pods");
    std::os::unix::fs::symlink(f.dir.path(), &link).unwrap();
    let statfs = f.statfs();
    let env = Env {
        pods_dir: link.as_os_str().as_bytes(),
        statfs: &statfs,
        log: &|_, _| {},
    };
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(VOL, "type"), "tmpfs"),
        ])),
        vec![],
    );
    assert!(update_volume_annotations_env(&mut s, &env).unwrap());
    assert_eq!(
        json::annotation(&s, &vk(VOL, "source")).map(str::to_owned),
        Some(format!(
            "{}/{UID}/volumes/{EMPTY_DIR_VOLUMES_DIR}/{VOL}",
            link.display()
        ))
    );
}

#[test]
fn symlinked_nonempty_emptydir_for_container_is_treated_as_empty() {
    // Go's isEmptyDirEmpty would follow the link and see a non-empty
    // directory; here opening fails, which Go treats as empty.
    let f = Fixture::new();
    let d = f.dir.path().display().to_string();
    let link = format!("{d}/{UID}/volumes/{EMPTY_DIR_VOLUMES_DIR}/linked");
    std::os::unix::fs::symlink(&f.nonempty, &link).unwrap();
    let mut s = spec(
        Some(ann(&[
            (CONTAINER_TYPE_ANNOTATION, CONTAINER),
            (&vk("linked", "type"), "tmpfs"),
        ])),
        vec![mount("/x", "bind", &link, &[])],
    );
    assert!(f.run(&mut s).unwrap());
    assert_eq!(json::str_field(&json::mounts(&s)[0], "type"), "tmpfs");
}

#[test]
fn statfs_uses_walk_fd() {
    let f = Fixture::new();
    let seen = RefCell::new(Vec::new());
    let statfs = |t: &StatfsTarget<'_>| {
        seen.borrow_mut()
            .push((String::from_utf8_lossy(t.path).into_owned(), t.fd.is_some()));
        kubelet::real_statfs(t)
    };
    let env = Env {
        pods_dir: f.dir.path().as_os_str().as_bytes(),
        statfs: &statfs,
        log: &|_, _| {},
    };
    let mut s = spec(
        Some(ann(&[
            (SANDBOX_LOG_DIR_ANNOTATION, LOG_DIR),
            (&vk(MEM, "type"), "tmpfs"),
        ])),
        vec![mount("/dev/shm", "bind", &f.shm, &[])],
    );
    assert!(update_volume_annotations_env(&mut s, &env).unwrap());
    assert_eq!(
        seen.into_inner(),
        vec![(f.mem.clone(), true), (f.shm.clone(), false)]
    );
}

// --- D2: unknown fields and key order survive. ---

#[test]
fn unknown_fields_and_order_preserved() {
    let f = Fixture::new();
    let input = format!(
        r#"{{"ociVersion":"1.2.1","x-future":{{"z":1,"a":2}},"mounts":[{{"destination":"/test","type":"bind","source":"{}","options":["rbind","ro"],"uidMappings":[{{"containerID":0,"hostID":1000,"size":1}}]}}],"annotations":{{"zzz":"1","{}":"tmpfs","{}":"container","aaa":"2"}},"linux":{{"newThing":true}}}}"#,
        f.vol,
        vk(VOL, "type"),
        CONTAINER_TYPE_ANNOTATION
    );
    let mut s = json::decode_spec(input.as_bytes()).unwrap();
    assert!(f.run(&mut s).unwrap());
    let out = String::from_utf8(json::encode_go(&s).unwrap()).unwrap();
    let want = input
        .replace(r#""type":"bind""#, r#""type":"tmpfs""#)
        .replace(r#"["rbind","ro"]"#, r#"["ro"]"#);
    assert_eq!(out, want);
}

#[test]
fn malformed_values_do_not_panic() {
    let f = Fixture::new();
    for v in [
        json!(null),
        json!([]),
        json!({"annotations": 1, "mounts": {}}),
        json!({"annotations": {CONTAINER_TYPE_ANNOTATION: 1, "dev.gvisor.spec.mount.x.type": 1}, "mounts": [1, null, {"destination": 5}]}),
        json!({"annotations": {CONTAINER_TYPE_ANNOTATION: "container", "dev.gvisor.spec.mount.x.type": "tmpfs"}, "mounts": [1, {"source": []}, {"destination": "/dev/shm", "type": "bind", "options": "x"}]}),
        json!({"mounts": [{"destination": "/dev/shm", "type": "bind", "source": 3}]}),
        json!({"annotations": {"dev.gvisor.spec.mount..type": "tmpfs", SANDBOX_UID_ANNOTATION: "u"}}),
        json!({"annotations": {"dev.gvisor.spec.mount.a/b//c.type": "tmpfs", SANDBOX_UID_ANNOTATION: "*"}}),
        json!({"annotations": {"dev.gvisor.spec.mount.\\.type": "tmpfs", SANDBOX_UID_ANNOTATION: "u"}}),
    ] {
        let mut s = v.clone();
        let _ = f.run(&mut s);
        let _ = pod_uid(&v, Path::new("/x/y"));
    }
}

#[test]
fn pod_uid_cases() {
    let d = TempDir::new();
    let none = Path::new("");
    let e = "could not determine pod UID from spec";
    assert_eq!(pod_uid(&json!({}), none).unwrap_err().to_string(), e);
    assert_eq!(pod_uid(&json!({"annotations": {SANDBOX_UID_ANNOTATION: "u1", SANDBOX_LOG_DIR_ANNOTATION: LOG_DIR}}), none).unwrap(), "u1");
    assert_eq!(
        pod_uid(
            &json!({"annotations": {SANDBOX_LOG_DIR_ANNOTATION: LOG_DIR}}),
            none
        )
        .unwrap(),
        UID
    );
    assert_eq!(
        pod_uid(
            &json!({"annotations": {SANDBOX_LOG_DIR_ANNOTATION: LEGACY_LOG_DIR}}),
            none
        )
        .unwrap(),
        UID
    );
    assert_eq!(
        pod_uid(
            &json!({"annotations": {SANDBOX_LOG_DIR_ANNOTATION: "/a/x_y"}}),
            none
        )
        .unwrap_err()
        .to_string(),
        e
    );
    // Fallback to the sandbox bundle.
    let sb = d.path().join("sandboxid");
    std::fs::create_dir(&sb).unwrap();
    crate::write_spec(
        &sb,
        &json!({"annotations": {SANDBOX_UID_ANNOTATION: "from-sandbox"}}),
    )
    .unwrap();
    let child = json!({"annotations": {CONTAINERD_SANDBOX_ID_ANNOTATION: "sandboxid"}});
    assert_eq!(
        pod_uid(&child, &d.path().join("ctr")).unwrap(),
        "from-sandbox"
    );
    assert_eq!(pod_uid(&child, none).unwrap_err().to_string(), e);
    // The sandbox spec's own sandbox-id is not followed further.
    crate::write_spec(
        &sb,
        &json!({"annotations": {CONTAINERD_SANDBOX_ID_ANNOTATION: "sandboxid"}}),
    )
    .unwrap();
    assert_eq!(
        pod_uid(&child, &d.path().join("ctr"))
            .unwrap_err()
            .to_string(),
        e
    );
}

// TestHostTmpfsSize.
#[test]
fn host_tmpfs_size_cases() {
    let t = TMPFS_MAGIC;
    for (name, st, err, want) in [
        (
            "tmpfs",
            FsStat {
                f_type: t,
                bsize: 4096,
                frsize: 4096,
                blocks: 16384,
            },
            false,
            Some(64 << 20),
        ),
        (
            "tmpfs without frsize",
            FsStat {
                f_type: t,
                bsize: 4096,
                frsize: 0,
                blocks: 16384,
            },
            false,
            Some(64 << 20),
        ),
        (
            "tmpfs without size limit",
            FsStat {
                f_type: t,
                bsize: 4096,
                frsize: 4096,
                blocks: 0,
            },
            false,
            None,
        ),
        (
            "not tmpfs",
            FsStat {
                f_type: EXT4_SUPER_MAGIC,
                bsize: 4096,
                frsize: 4096,
                blocks: 16384,
            },
            false,
            None,
        ),
        (
            "size overflows",
            FsStat {
                f_type: t,
                bsize: 4096,
                frsize: 4096,
                blocks: u64::MAX / 2,
            },
            false,
            None,
        ),
        (
            "negative block size",
            FsStat {
                f_type: t,
                bsize: -1,
                frsize: -1,
                blocks: 16384,
            },
            false,
            None,
        ),
        ("statfs error", FsStat::default(), true, None),
    ] {
        let statfs = move |_: &StatfsTarget<'_>| {
            if err {
                Err(std::io::Error::from_raw_os_error(libc::ENOENT))
            } else {
                Ok(st)
            }
        };
        let env = Env {
            pods_dir: b"/x",
            statfs: &statfs,
            log: &|_, _| {},
        };
        let got = host_tmpfs_size(
            &env,
            &StatfsTarget {
                path: b"/some/path",
                fd: None,
            },
        );
        assert_eq!(got, want, "{name}");
    }
}

// TestSetSizeFromHostTmpfs.
#[test]
fn set_size_from_host_tmpfs_cases() {
    const VOLUME: &str = "mem";
    const HOST_PATH: &str = "/host/mem";
    for (name, opts, want_statfs, want) in [
        ("no options", "", true, "size=67108864"),
        ("options without size", "rw", true, "rw,size=67108864"),
        (
            "multiple options without size",
            "rw,rprivate",
            true,
            "rw,rprivate,size=67108864",
        ),
        ("explicit size", "rw,size=1m", false, "rw,size=1m"),
        ("explicit size first", "size=0,ro", false, "size=0,ro"),
    ] {
        let called = Cell::new(false);
        let fake = fake_statfs(HashMap::from([(HOST_PATH.to_owned(), 64 << 20)]));
        let statfs = |t: &StatfsTarget<'_>| {
            called.set(true);
            fake(t)
        };
        let env = Env {
            pods_dir: b"/x",
            statfs: &statfs,
            log: &|_, _| {},
        };
        let mut s = json!({"annotations": {}});
        if !opts.is_empty() {
            json::set_annotation(&mut s, &volume_options_key(VOLUME), opts.to_owned());
        }
        set_size_from_host_tmpfs(
            &env,
            &mut s,
            VOLUME,
            &StatfsTarget {
                path: HOST_PATH.as_bytes(),
                fd: None,
            },
        );
        assert_eq!(
            json::annotation_or_empty(&s, &volume_options_key(VOLUME)),
            want,
            "{name}"
        );
        assert_eq!(called.get(), want_statfs, "{name}");
    }
}

#[test]
fn change_mount_type_cases() {
    let mut m = json!({"destination": "/a", "type": "bind", "options": ["bind", "ro", "rbind"]});
    assert!(!change_mount_type(&mut m, "bind"));
    assert!(change_mount_type(&mut m, "tmpfs"));
    assert_eq!(
        m,
        json!({"destination": "/a", "type": "tmpfs", "options": ["ro"]})
    );
    assert!(!change_mount_type(&mut m, "tmpfs"));
    let mut m = json!({"destination": "/a"});
    assert!(change_mount_type(&mut m, "tmpfs"));
    assert_eq!(m, json!({"destination": "/a", "type": "tmpfs"}));
    let mut m = json!(5);
    assert!(!change_mount_type(&mut m, "tmpfs"));
}
