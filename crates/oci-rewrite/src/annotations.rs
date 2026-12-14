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

//! Port of `pkg/shim/v1/utils/annotations.go`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde_json::Value;

use crate::spec::{CONTAINERD_SANDBOX_ID_ANNOTATION, read_spec};
use crate::{gostr, json};

/// `FuseAbortOnTeardownAnnotation`: the per-pod opt-in annotation to enable
/// reactive FUSE connection abort during container/sandbox teardown.
pub const FUSE_ABORT_ON_TEARDOWN_ANNOTATION: &str = "dev.gvisor.fuse.abort-on-teardown";

/// `utils.FuseAbortOnTeardown`: whether the opt-in annotation is `"true"` on
/// the spec, or else (for a non-empty `bundle`) on the pod sandbox's spec at
/// `<dir(bundle)>/<io.kubernetes.cri.sandbox-id>`. Errors reading the
/// sandbox spec count as false, as in Go.
pub fn fuse_abort_on_teardown(spec: &Value, bundle: &Path) -> bool {
    if json::annotations(spec).is_none() {
        return false;
    }
    // Check the annotation on the spec itself.
    if json::annotation_or_empty(spec, FUSE_ABORT_ON_TEARDOWN_ANNOTATION) == "true" {
        return true;
    }
    // Check the annotation on the pod sandbox spec.
    let bundle = bundle.as_os_str().as_bytes();
    if !bundle.is_empty() {
        let sandbox_id = json::annotation_or_empty(spec, CONTAINERD_SANDBOX_ID_ANNOTATION);
        if !sandbox_id.is_empty() {
            let sandbox_bundle = gostr::join(&[&gostr::dir(bundle), sandbox_id.as_bytes()]);
            if let Ok(sandbox_spec) = read_spec(Path::new(OsStr::from_bytes(&sandbox_bundle)))
                && json::annotations(&sandbox_spec).is_some()
            {
                return json::annotation_or_empty(&sandbox_spec, FUSE_ABORT_ON_TEARDOWN_ANNOTATION)
                    == "true";
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::write_spec;
    use crate::testutil::TempDir;
    use serde_json::json;

    #[test]
    fn fuse_abort() {
        let d = TempDir::new();
        let sandbox = d.path().join("sb");
        let ctr = d.path().join("ctr");
        std::fs::create_dir(&sandbox).unwrap();
        std::fs::create_dir(&ctr).unwrap();

        assert!(!fuse_abort_on_teardown(&json!({}), &ctr));
        assert!(fuse_abort_on_teardown(
            &json!({"annotations": {FUSE_ABORT_ON_TEARDOWN_ANNOTATION: "true"}}),
            Path::new("")
        ));
        assert!(!fuse_abort_on_teardown(
            &json!({"annotations": {FUSE_ABORT_ON_TEARDOWN_ANNOTATION: "True"}}),
            Path::new("")
        ));

        let child = json!({"annotations": {CONTAINERD_SANDBOX_ID_ANNOTATION: "sb"}});
        // No sandbox spec yet.
        assert!(!fuse_abort_on_teardown(&child, &ctr));
        write_spec(
            &sandbox,
            &json!({"annotations": {FUSE_ABORT_ON_TEARDOWN_ANNOTATION: "true"}}),
        )
        .unwrap();
        assert!(fuse_abort_on_teardown(&child, &ctr));
        // Empty bundle: no sandbox lookup.
        assert!(!fuse_abort_on_teardown(&child, Path::new("")));
        write_spec(
            &sandbox,
            &json!({"annotations": {FUSE_ABORT_ON_TEARDOWN_ANNOTATION: "false"}}),
        )
        .unwrap();
        assert!(!fuse_abort_on_teardown(&child, &ctr));
        // Symlinked sandbox config.json is not read (D8).
        std::fs::remove_file(sandbox.join("config.json")).unwrap();
        let real = d.path().join("real.json");
        std::fs::write(
            &real,
            format!(r#"{{"annotations":{{"{FUSE_ABORT_ON_TEARDOWN_ANNOTATION}":"true"}}}}"#),
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, sandbox.join("config.json")).unwrap();
        assert!(!fuse_abort_on_teardown(&child, &ctr));
    }
}
