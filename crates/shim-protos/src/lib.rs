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

//! Protobuf types generated from the `.proto` files vendored under `proto/`
//! (containerd/api v1.10.0, containerd/cgroups v3.0.5, and gVisor's
//! runtimeoptions). The sandbox service and `types/sandbox.proto` are newer:
//! containerd `main` at 8a19275ea (2026-12-26), which becomes 2.5, for the
//! sandbox config and attachments. Regenerate with
//! `cargo run -p xtask -- protos`.

#![allow(clippy::all, missing_docs, rustdoc::all)]

pub use prost;
pub use prost_types;

/// Modules mirror the protobuf package names, which the generated code's
/// relative paths require.
pub mod containerd {
    pub mod types {
        include!("gen/containerd.types.rs");
    }
    pub mod v1 {
        pub mod types {
            include!("gen/containerd.v1.types.rs");
        }
    }
    pub mod runc {
        pub mod v1 {
            include!("gen/containerd.runc.v1.rs");
        }
    }
    pub mod events {
        include!("gen/containerd.events.rs");
    }
    pub mod task {
        pub mod v3 {
            include!("gen/containerd.task.v3.rs");
        }
    }
    pub mod runtime {
        pub mod sandbox {
            pub mod v1 {
                include!("gen/containerd.runtime.sandbox.v1.rs");
            }
        }
    }
    pub mod services {
        pub mod events {
            pub mod ttrpc {
                pub mod v1 {
                    include!("gen/containerd.services.events.ttrpc.v1.rs");
                }
            }
        }
    }
}

pub mod io {
    pub mod containerd {
        pub mod cgroups {
            pub mod v2 {
                include!("gen/io.containerd.cgroups.v2.rs");
            }
        }
    }
}

pub mod runtimeoptions {
    pub mod v1 {
        include!("gen/runtimeoptions.v1.rs");
    }
}

/// `containerd.events`.
pub use containerd::events;
/// `containerd.runc.v1`: `ProcessDetails`.
pub use containerd::runc::v1 as runc;
/// `containerd.runtime.sandbox.v1`: the shim sandbox service.
pub use containerd::runtime::sandbox::v1 as sandbox;
/// `containerd.services.events.ttrpc.v1`: event forwarding to containerd.
pub use containerd::services::events::ttrpc::v1 as events_ttrpc;
/// `containerd.task.v3`: the shim task service.
pub use containerd::task::v3 as task;
/// `containerd.types`: mounts, metrics, platform, runtime info, envelope.
pub use containerd::types;
/// `containerd.v1.types`: task status and process info.
pub use containerd::v1::types as task_types;
/// `io.containerd.cgroups.v2`: cgroup v2 metrics.
pub use io::containerd::cgroups::v2 as cgroups_v2;

/// The `shim start` bootstrap parameters, written by hand.
pub mod bootstrap;
/// `runtime.v1` (CRI) messages the sandbox controller reads, written by hand.
pub mod cri;

/// Wraps a message in an `Any` with containerd's type URL convention: the
/// message's full name with no prefix, which is what Go's `typeurl` produces
/// for unregistered proto messages.
pub fn to_any<M: prost::Message + prost::Name>(m: &M) -> prost_types::Any {
    prost_types::Any {
        type_url: M::full_name(),
        value: m.encode_to_vec(),
    }
}

/// Whether `any` holds an `M`. Accepts both containerd's bare full name and
/// the `type.googleapis.com/` form, as Go's protoregistry lookup does.
pub fn is_type<M: prost::Name>(any: &prost_types::Any) -> bool {
    let name = M::full_name();
    let url = any.type_url.as_str();
    url == name || url.rsplit_once('/').is_some_and(|(_, n)| n == name)
}
