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

//! The ttrpc server reading one connection of arbitrary bytes, with a
//! method that decodes a real task request. Must not panic or hang.

#![no_main]

use std::rc::Rc;
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use shim_protos::task::{CreateTaskRequest, CreateTaskResponse};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ttrpc_lite::server::{Context, Server, Service};

fuzz_target!(|data: &[u8]| {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let server = Rc::new(Server::new().register(
            Service::new("containerd.task.v3.Task").unary(
                "Create",
                |_c: Context, r: CreateTaskRequest| async move {
                    Ok(CreateTaskResponse {
                        pid: r.rootfs.len() as u32,
                    })
                },
            ),
        ));
        let (a, mut b) = tokio::net::UnixStream::pair().unwrap();
        let conn = tokio::task::spawn_local(server.serve_conn(a));
        let io = async {
            let _ = b.write_all(data).await;
            let _ = b.shutdown().await;
            let mut out = Vec::new();
            let _ = b.read_to_end(&mut out).await;
        };
        // A frame header can promise up to 4 GiB; the server must stop at
        // EOF, not wait for it.
        tokio::time::timeout(Duration::from_secs(5), async {
            io.await;
            let _ = conn.await;
        })
        .await
        .expect("server did not finish after EOF");
    });
});
