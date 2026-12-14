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

//! A container spec, as the shim decodes it from config.json, then rewritten
//! and encoded again. Must not panic, and what it writes must decode.

#![no_main]

use libfuzzer_sys::fuzz_target;
use std::path::Path;

fuzz_target!(|data: &[u8]| {
    let Ok(mut spec) = oci_rewrite::fuzzing::decode_spec(data) else {
        return;
    };
    let _ = oci_rewrite::spec_container_type(&spec);
    let _ = oci_rewrite::is_sandbox(&spec);
    let _ = oci_rewrite::user_log_path(&spec);
    let _ = oci_rewrite::panic_log_path(&spec);
    let _ = oci_rewrite::update_volume_annotations_with(
        &mut spec,
        Path::new("/nonexistent/kubelet/pods"),
        &|_, _| {},
    );
    let _ = oci_rewrite::set_pod_cgroup(&mut spec);
    let out = oci_rewrite::fuzzing::encode_go(&spec).expect("encode a decoded spec");
    let again = oci_rewrite::fuzzing::decode_spec(&out).expect("decode what we wrote");
    assert_eq!(again, spec, "encode/decode round trip");
});
