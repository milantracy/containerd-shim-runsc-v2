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

//! Developer tasks. `cargo run -p xtask -- protos` regenerates
//! `crates/shim-protos/src/gen` from the vendored `.proto` files. It needs
//! `protoc` on PATH; normal builds do not.

use std::path::PathBuf;

const PROTOS: &[&str] = &[
    "github.com/containerd/containerd/api/runtime/task/v3/shim.proto",
    "github.com/containerd/containerd/api/runtime/sandbox/v1/sandbox.proto",
    "github.com/containerd/containerd/api/events/task.proto",
    "github.com/containerd/containerd/api/services/ttrpc/events/v1/events.proto",
    "github.com/containerd/containerd/api/types/introspection.proto",
    "github.com/containerd/containerd/api/types/runc/options/oci.proto",
    "github.com/containerd/cgroups/v3/cgroup2/stats/metrics.proto",
    "gvisor.dev/gvisor/pkg/shim/v1/runtimeoptions/runtimeoptions.proto",
];

fn main() {
    let task = std::env::args().nth(1).unwrap_or_default();
    match task.as_str() {
        "protos" => protos(),
        _ => {
            eprintln!("usage: cargo run -p xtask -- protos");
            std::process::exit(2);
        }
    }
}

fn protos() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let proto_dir = root.join("crates/shim-protos/proto");
    let out = root.join("crates/shim-protos/src/gen");
    std::fs::create_dir_all(&out).expect("create gen dir");
    let files: Vec<PathBuf> = PROTOS.iter().map(|p| proto_dir.join(p)).collect();
    let includes = [proto_dir.clone()];
    prost_build::Config::new()
        .out_dir(&out)
        .enable_type_names()
        .compile_protos(&files, &includes)
        .expect("compile protos");
    eprintln!("generated into {}", out.display());
}
