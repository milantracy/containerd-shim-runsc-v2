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

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ttrpc_lite::client::CallError;
use ttrpc_lite::{Client, Code, Server, Service, Status};

#[derive(Clone, PartialEq, prost::Message)]
struct Echo {
    #[prost(string, tag = "1")]
    msg: String,
}

fn server() -> Server {
    Server::new().require_same_user().register(
        Service::new("test.Echo")
            .unary("Echo", |_ctx, req: Echo| async move {
                Ok(Echo { msg: req.msg })
            })
            .unary("Fail", |_ctx, _req: Echo| async move {
                Err::<Echo, _>(Status::new(
                    Code::NotFound,
                    "container not created: not found",
                ))
            })
            .unary(
                "Deadline",
                |ctx: ttrpc_lite::Context, _req: Echo| async move {
                    Ok(Echo {
                        msg: ctx.deadline.is_some().to_string(),
                    })
                },
            )
            .unary("Slow", |_ctx, _req: Echo| async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(Echo::default())
            }),
    )
}

async fn start() -> (
    tempdir::Dir,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempdir::Dir::new();
    let l = tokio::net::UnixListener::bind(dir.path().join("s")).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv = Rc::new(server());
    let h = tokio::task::spawn_local(srv.serve(
        l,
        async move {
            let _ = rx.await;
        },
        Duration::from_millis(200),
    ));
    (dir, tx, h)
}

#[tokio::test(flavor = "current_thread")]
async fn unary_ok_error_unknown_and_timeout() {
    tokio::task::LocalSet::new()
        .run_until(async move {
            let (dir, stop, h) = start().await;
            let c = Client::connect(dir.path().join("s")).await.unwrap();

            let r: Echo = c
                .call("test.Echo", "Echo", &Echo { msg: "hi".into() }, None)
                .await
                .unwrap();
            assert_eq!(r.msg, "hi");

            match c
                .call::<_, Echo>("test.Echo", "Fail", &Echo::default(), None)
                .await
            {
                Err(CallError::Status(s)) => {
                    assert_eq!(s.code, Code::NotFound);
                    assert_eq!(s.message, "container not created: not found");
                }
                other => panic!("unexpected {other:?}"),
            }
            match c
                .call::<_, Echo>("nope.Svc", "X", &Echo::default(), None)
                .await
            {
                Err(CallError::Status(s)) => assert_eq!(
                    (s.code, s.message.as_str()),
                    (Code::Unimplemented, "service nope.Svc")
                ),
                other => panic!("unexpected {other:?}"),
            }
            match c
                .call::<_, Echo>("test.Echo", "X", &Echo::default(), None)
                .await
            {
                Err(CallError::Status(s)) => assert_eq!(
                    (s.code, s.message.as_str()),
                    (Code::Unimplemented, "method X")
                ),
                other => panic!("unexpected {other:?}"),
            }
            // A malformed payload fails like Go's protoUnmarshal.
            match c
                .call_raw("test.Echo", "Echo", vec![0xff, 0xff], None)
                .await
            {
                Err(CallError::Status(s)) => assert_eq!(s.code, Code::Internal),
                other => panic!("unexpected {other:?}"),
            }
            // timeout_nano reaches the handler as a deadline.
            let r: Echo = c
                .call(
                    "test.Echo",
                    "Deadline",
                    &Echo::default(),
                    Some(Duration::from_secs(5)),
                )
                .await
                .unwrap();
            assert_eq!(r.msg, "true");
            let r: Echo = c
                .call("test.Echo", "Deadline", &Echo::default(), None)
                .await
                .unwrap();
            assert_eq!(r.msg, "false");
            // The server does not abandon a slow handler; the client times out.
            match c
                .call::<_, Echo>(
                    "test.Echo",
                    "Slow",
                    &Echo::default(),
                    Some(Duration::from_millis(50)),
                )
                .await
            {
                Err(CallError::Timeout) => {}
                other => panic!("unexpected {other:?}"),
            }
            // The client reconnects after the timed-out call.
            let r: Echo = c
                .call(
                    "test.Echo",
                    "Echo",
                    &Echo {
                        msg: "again".into(),
                    },
                    None,
                )
                .await
                .unwrap();
            assert_eq!(r.msg, "again");

            stop.send(()).unwrap();
            h.await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_requests_on_one_connection() {
    tokio::task::LocalSet::new()
        .run_until(async move {
            let (dir, stop, h) = start().await;
            let c = Arc::new(Client::connect(dir.path().join("s")).await.unwrap());
            let mut tasks = Vec::new();
            for i in 0..16 {
                let c = c.clone();
                tasks.push(tokio::spawn(async move {
                    let r: Echo = c
                        .call("test.Echo", "Echo", &Echo { msg: i.to_string() }, None)
                        .await
                        .unwrap();
                    assert_eq!(r.msg, i.to_string());
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
            stop.send(()).unwrap();
            h.await.unwrap();
        })
        .await;
}

/// A tiny temp-dir helper, to avoid a dev-dependency.
mod tempdir {
    use std::path::{Path, PathBuf};
    pub struct Dir(PathBuf);
    impl Dir {
        pub fn new() -> Dir {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "ttrpc-lite-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Wire compatibility with Go's ttrpc v1.2.7. Runs when TTRPC_INTEROP_BIN
/// points at a build of tests/go-harness/ttrpc-interop.
#[tokio::test(flavor = "current_thread")]
async fn interop_with_go_ttrpc() {
    tokio::task::LocalSet::new()
        .run_until(async move {
            let Ok(bin) = std::env::var("TTRPC_INTEROP_BIN") else {
                eprintln!("TTRPC_INTEROP_BIN not set, skipping");
                return;
            };
            // Go client against our server.
            let (dir, stop, h) = start().await;
            let sock = dir.path().join("s");
            let out = tokio::task::spawn_blocking({
                let bin = bin.clone();
                move || {
                    std::process::Command::new(bin)
                        .arg("client")
                        .arg(sock)
                        .output()
                        .unwrap()
                }
            })
            .await
            .unwrap();
            assert!(
                out.status.success(),
                "go client: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            stop.send(()).unwrap();
            h.await.unwrap();

            // Our client against the Go server.
            let dir = tempdir::Dir::new();
            let sock = dir.path().join("g");
            let mut child = std::process::Command::new(&bin)
                .arg("server")
                .arg(&sock)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            for _ in 0..100 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let c = Client::connect(&sock).await.unwrap();
            let r: Echo = c
                .call(
                    "test.Echo",
                    "Echo",
                    &Echo { msg: "go".into() },
                    Some(Duration::from_secs(5)),
                )
                .await
                .unwrap();
            assert_eq!(r.msg, "go");
            match c
                .call::<_, Echo>("test.Echo", "Fail", &Echo::default(), None)
                .await
            {
                Err(CallError::Status(s)) => {
                    assert_eq!(s.code, Code::NotFound);
                    assert_eq!(s.message, "container not created: not found");
                }
                other => panic!("unexpected {other:?}"),
            }
            match c
                .call::<_, Echo>("nope.Svc", "X", &Echo::default(), None)
                .await
            {
                Err(CallError::Status(s)) => assert_eq!(
                    (s.code, s.message.as_str()),
                    (Code::Unimplemented, "service nope.Svc")
                ),
                other => panic!("unexpected {other:?}"),
            }
            let _ = child.kill();
            let _ = child.wait();
        })
        .await;
}
