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

//! The `runsc` command wrapper (`pkg/shim/v1/runsccmd/runsc.go`).
//!
//! Error texts match Go's: a command that exits non-zero fails with
//! `"<cmd>" did not terminate successfully: <output>` when its output was
//! captured (`cmdOutput`), and `<cmd> did not terminate successfully` when its
//! stdio went to the container's IO.

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;

use serde::Deserialize;

use crate::cmd::{self, Spawn};
use crate::ctx::Ctx;
use crate::debug;
use crate::errdefs::{Result, ShimError};
use crate::log::go_quote;

/// `proc.InternalErrorCode`: the exit status used when the real one is
/// unknown.
pub const INTERNAL_ERROR_CODE: i32 = 128;

/// `runsccmd.DefaultCommand`.
pub const DEFAULT_COMMAND: &str = "runsc";

/// Child-side stdio for one `runsc` invocation (`runc.IO.Set`). Each fd is
/// used by one command and then closed, as `CloseAfterStart` does.
#[derive(Default)]
pub struct ChildIo {
    /// The container's stdin read end.
    pub stdin: Option<OwnedFd>,
    /// The container's stdout write end.
    pub stdout: Option<OwnedFd>,
    /// The container's stderr write end.
    pub stderr: Option<OwnedFd>,
}

impl ChildIo {
    fn has_output(&self) -> bool {
        self.stdout.is_some() || self.stderr.is_some()
    }
}

/// `runsccmd.Runsc`.
#[derive(Clone, Debug, Default)]
pub struct Runsc {
    /// The runsc binary (`binary_name`), default `runsc`.
    pub command: String,
    /// `--root`.
    pub root: String,
    /// `--log`.
    pub log: String,
    /// `--log-format`.
    pub log_format: String,
    /// `--panic-log`.
    pub panic_log: String,
    /// `runsc_config` flags. Sorted (Go iterates a map, in random order).
    pub config: BTreeMap<String, String>,
    /// `--debug`.
    pub debug: bool,
    /// `--debug-log`.
    pub debug_log: String,
}

/// `runc.Container`: the parts of `runsc state` the shim reads.
#[derive(Debug, Default, Deserialize)]
pub struct State {
    /// created, running, paused, stopped.
    #[serde(default)]
    pub status: String,
}

/// `runc.Stats`, as printed by `runsc events --stats`.
#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct Stats {
    #[serde(default)]
    pub cpu: Cpu,
    #[serde(default)]
    pub memory: Memory,
    #[serde(default)]
    pub pids: Pids,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct Cpu {
    #[serde(default)]
    pub usage: CpuUsage,
    #[serde(default)]
    pub throttling: Throttling,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct CpuUsage {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub kernel: u64,
    #[serde(default)]
    pub user: u64,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct Throttling {
    #[serde(default)]
    pub periods: u64,
    #[serde(default, rename = "throttledPeriods")]
    pub throttled_periods: u64,
    #[serde(default, rename = "throttledTime")]
    pub throttled_time: u64,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct MemoryEntry {
    #[serde(default)]
    pub limit: u64,
    #[serde(default)]
    pub usage: u64,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct Memory {
    #[serde(default)]
    pub cache: u64,
    #[serde(default)]
    pub usage: MemoryEntry,
    #[serde(default)]
    pub swap: MemoryEntry,
    #[serde(default)]
    pub kernel: MemoryEntry,
}

#[derive(Debug, Default, Deserialize)]
#[allow(missing_docs)]
pub struct Pids {
    #[serde(default)]
    pub current: u64,
    #[serde(default)]
    pub limit: u64,
}

#[derive(Deserialize)]
struct Event {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    data: Option<Stats>,
}

#[derive(Deserialize)]
struct WaitResult {
    #[serde(default, rename = "exitStatus")]
    exit_status: i64,
}

/// Options of `runsc create`.
#[derive(Default)]
pub struct CreateOpts {
    /// The container's stdio (sandbox only).
    pub io: Option<ChildIo>,
    /// `--console-socket`.
    pub console_socket: Option<String>,
    /// `--pid-file` (made absolute by the caller).
    pub pid_file: String,
    /// `--user-log`.
    pub user_log: String,
}

/// Options of `runsc exec`.
#[derive(Default)]
pub struct ExecOpts {
    /// The process's stdio.
    pub io: Option<ChildIo>,
    /// `--console-socket`.
    pub console_socket: Option<String>,
    /// `--pid-file`.
    pub pid_file: String,
    /// `--internal-pid-file`.
    pub internal_pid_file: String,
    /// `--detach`.
    pub detach: bool,
}

/// `json.Unmarshal` failures read like Go's for the cases that matter: the
/// message is the decoder's, which callers only log.
fn json_err(e: serde_json::Error) -> ShimError {
    ShimError::msg(e.to_string())
}

impl Runsc {
    /// The command name as Go's `cmd.Args[0]`.
    pub fn command_name(&self) -> &str {
        if self.command.is_empty() {
            DEFAULT_COMMAND
        } else {
            &self.command
        }
    }

    /// `(*Runsc).args`.
    fn global_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if !self.root.is_empty() {
            a.push(format!("--root={}", self.root));
        }
        if !self.log.is_empty() {
            a.push(format!("--log={}", self.log));
        }
        if !self.log_format.is_empty() {
            a.push(format!("--log-format={}", self.log_format));
        }
        if !self.panic_log.is_empty() {
            a.push(format!("--panic-log={}", self.panic_log));
        }
        for (k, v) in &self.config {
            a.push(format!("--{k}={v}"));
        }
        if self.debug {
            a.push("--debug".to_string());
        }
        if !self.debug_log.is_empty() {
            a.push(format!("--debug-log={}", self.debug_log));
        }
        a
    }

    /// `(*Runsc).command`: a command with `PR_SET_PDEATHSIG` = `SIGKILL`.
    fn spawn_spec(&self, args: &[&str]) -> Spawn {
        let mut all = self.global_args();
        all.extend(args.iter().map(|s| s.to_string()));
        let mut s = Spawn::new(self.command_name(), all);
        s.pdeathsig = true;
        s
    }

    fn log_exec(&self, s: &Spawn) {
        if crate::log::enabled(crate::log::Level::Debug) {
            let mut v = vec![s.program.clone()];
            v.extend(s.args.iter().cloned());
            debug!("Executing: [{}]", v.join(" "));
        }
    }

    /// The error `exec.Cmd.Start` returns.
    fn start_error(&self, e: &std::io::Error) -> ShimError {
        let name = self.command_name();
        if e.kind() == std::io::ErrorKind::NotFound && !name.contains('/') {
            return ShimError::msg(format!(
                "exec: {}: executable file not found in $PATH",
                go_quote(name)
            ));
        }
        ShimError::msg(format!(
            "fork/exec {name}: {}",
            crate::errdefs::go_errno_text(e)
        ))
    }

    /// `cmdOutput`: runs with output captured. Returns (stdout, stderr) and
    /// fails with `"<cmd>" did not terminate successfully` (no output
    /// appended; callers add it as Go's do).
    async fn cmd_output(
        &self,
        mut s: Spawn,
        stdin_data: Option<Vec<u8>>,
        combined: bool,
        ctx: &Ctx,
    ) -> std::result::Result<(Vec<u8>, Vec<u8>), (ShimError, Vec<u8>, Vec<u8>)> {
        self.log_exec(&s);
        s.stdout = None;
        s.stderr = None;
        let out = match cmd::output(s, stdin_data, combined, ctx).await {
            Ok(o) => o,
            Err(e) => return Err((self.start_error(&e), Vec::new(), Vec::new())),
        };
        debug!(
            "Command exit code: {}, err: {}",
            out.status,
            if out.status == 0 {
                "<nil>".to_string()
            } else {
                "exit status".to_string()
            }
        );
        if out.status != 0 {
            let e = ShimError::msg(format!(
                "{} did not terminate successfully",
                go_quote(self.command_name())
            ));
            return Err((e, out.stdout, out.stderr));
        }
        Ok((out.stdout, out.stderr))
    }

    /// Runs with stdio set to the container's IO and waits for the exit
    /// status (`Monitor.Start` + `Monitor.Wait`).
    async fn run_with_io(&self, mut s: Spawn, io: ChildIo, ctx: &Ctx) -> Result<()> {
        s.stdin = io.stdin;
        s.stdout = io.stdout;
        s.stderr = io.stderr;
        self.log_exec(&s);
        let (pid, rx) = cmd::spawn(s).map_err(|e| self.start_error(&e))?;
        // The child-side fds were moved into the command and are closed now
        // (`CloseAfterStart`).
        let (exit, _) = cmd::wait(pid, rx, ctx)
            .await
            .map_err(|e| ShimError::msg(e.to_string()))?;
        debug!("Command exit code: {}, err: <nil>", exit.status);
        if exit.status != 0 {
            return Err(ShimError::msg(format!(
                "{} did not terminate successfully",
                self.command_name()
            )));
        }
        Ok(())
    }

    /// `runOrError`: captured combined output, error `"<err>: <output>"`.
    async fn run_or_error(&self, s: Spawn, stdin_data: Option<Vec<u8>>, ctx: &Ctx) -> Result<()> {
        match self.cmd_output(s, stdin_data, true, ctx).await {
            Ok(_) => Ok(()),
            Err((e, out, _)) => Err(e.suffix(String::from_utf8_lossy(&out))),
        }
    }

    /// `runsc state <id>`.
    pub async fn state(&self, ctx: &Ctx, id: &str) -> Result<State> {
        let s = self.spawn_spec(&["state", id]);
        match self.cmd_output(s, None, false, ctx).await {
            Ok((out, _)) => serde_json::from_slice(&out).map_err(json_err),
            Err((e, _, err)) => Err(e.suffix(String::from_utf8_lossy(&err))),
        }
    }

    /// `runsc create`.
    pub async fn create(&self, ctx: &Ctx, id: &str, bundle: &str, opts: CreateOpts) -> Result<()> {
        let mut args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            bundle.to_string(),
        ];
        if !opts.pid_file.is_empty() {
            args.push("--pid-file".into());
            args.push(abs(&opts.pid_file));
        }
        if let Some(c) = &opts.console_socket {
            args.push("--console-socket".into());
            args.push(c.clone());
        }
        if !opts.user_log.is_empty() {
            args.push("--user-log".into());
            args.push(opts.user_log.clone());
        }
        args.push(id.to_string());
        let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let s = self.spawn_spec(&argv);
        self.start_like(s, opts.io, ctx).await
    }

    /// `runsc create --no-root-container`: the pod sandbox with no root
    /// container (shim-mode sandboxer). Output is captured in a file, not a
    /// pipe: the sandbox inherits the fds and keeps them open, so a pipe
    /// would hold every pod start for the 5 s `WAIT_DELAY`.
    pub async fn create_no_root(
        &self,
        ctx: &Ctx,
        id: &str,
        bundle: &str,
        pid_file: &str,
    ) -> Result<()> {
        let pf = abs(pid_file);
        let s = self.spawn_spec(&[
            "create",
            "--no-root-container",
            "--bundle",
            bundle,
            "--pid-file",
            &pf,
            id,
        ]);
        self.log_exec(&s);
        let out = cmd::output_to_file(s, ctx)
            .await
            .map_err(|e| self.start_error(&e))?;
        if out.status != 0 {
            return Err(ShimError::msg(format!(
                "{} did not terminate successfully",
                go_quote(self.command_name())
            ))
            .suffix(String::from_utf8_lossy(&out.stdout)));
        }
        Ok(())
    }

    /// Shared tail of create, start and exec: with IO that has output,
    /// run with it; otherwise capture combined output.
    async fn start_like(&self, mut s: Spawn, io: Option<ChildIo>, ctx: &Ctx) -> Result<()> {
        match io {
            Some(io) if io.has_output() => self.run_with_io(s, io, ctx).await,
            io => {
                // A stdin-only IO still sets the command's stdin.
                if let Some(io) = io {
                    s.stdin = io.stdin;
                }
                match self.cmd_output_keep_stdin(s, ctx).await {
                    Ok(_) => Ok(()),
                    Err((e, out, _)) => Err(e.suffix(String::from_utf8_lossy(&out))),
                }
            }
        }
    }

    async fn cmd_output_keep_stdin(
        &self,
        s: Spawn,
        ctx: &Ctx,
    ) -> std::result::Result<(Vec<u8>, Vec<u8>), (ShimError, Vec<u8>, Vec<u8>)> {
        if s.stdin.is_none() {
            return self.cmd_output(s, None, true, ctx).await;
        }
        // cmd::output replaces stdin only when given data; keep the fd.
        self.log_exec(&s);
        let out = match cmd::output(s, None, true, ctx).await {
            Ok(o) => o,
            Err(e) => return Err((self.start_error(&e), Vec::new(), Vec::new())),
        };
        if out.status != 0 {
            let e = ShimError::msg(format!(
                "{} did not terminate successfully",
                go_quote(self.command_name())
            ));
            return Err((e, out.stdout, out.stderr));
        }
        Ok((out.stdout, out.stderr))
    }

    /// `runsc start <id>`.
    pub async fn start(&self, ctx: &Ctx, id: &str, io: Option<ChildIo>) -> Result<()> {
        let s = self.spawn_spec(&["start", id]);
        self.start_like(s, io, ctx).await
    }

    /// `runsc pause <id>`.
    pub async fn pause(&self, ctx: &Ctx, id: &str) -> Result<()> {
        let s = self.spawn_spec(&["pause", id]);
        match self.cmd_output(s, None, true, ctx).await {
            Ok(_) => Ok(()),
            Err((e, out, _)) => Err(e
                .suffix(String::from_utf8_lossy(&out))
                .wrap("unable to pause")),
        }
    }

    /// `runsc resume <id>`.
    pub async fn resume(&self, ctx: &Ctx, id: &str) -> Result<()> {
        let s = self.spawn_spec(&["resume", id]);
        match self.cmd_output(s, None, true, ctx).await {
            Ok(_) => Ok(()),
            Err((e, out, _)) => Err(e
                .suffix(String::from_utf8_lossy(&out))
                .wrap("unable to resume")),
        }
    }

    /// `runsc update --resources=- <id>` with the resources JSON on stdin.
    pub async fn update(&self, ctx: &Ctx, id: &str, resources_json: Vec<u8>) -> Result<()> {
        let s = self.spawn_spec(&["update", "--resources=-", id]);
        self.run_or_error(s, Some(resources_json), ctx).await
    }

    /// `runsc wait <id>`: blocks until the container exits.
    pub async fn wait(&self, ctx: &Ctx, id: &str) -> Result<i32> {
        let s = self.spawn_spec(&["wait", id]);
        match self.cmd_output(s, None, false, ctx).await {
            Ok((out, _)) => {
                let r: WaitResult = serde_json::from_slice(&out).map_err(json_err)?;
                Ok(i32::try_from(r.exit_status).unwrap_or(INTERNAL_ERROR_CODE))
            }
            Err((e, _, err)) => Err(e.suffix(String::from_utf8_lossy(&err))),
        }
    }

    /// `runsc exec --process <file> ... <id>`. The process spec is written to
    /// a temp file in `$XDG_RUNTIME_DIR` (or the temp dir), as Go does.
    pub async fn exec(
        &self,
        ctx: &Ctx,
        id: &str,
        process_json: &[u8],
        opts: ExecOpts,
    ) -> Result<()> {
        let tmp = write_temp_process(process_json)?;
        let mut args = vec![
            "exec".to_string(),
            "--process".to_string(),
            tmp.path().to_string(),
        ];
        if let Some(c) = &opts.console_socket {
            args.push("--console-socket".into());
            args.push(c.clone());
        }
        if opts.detach {
            args.push("--detach".into());
        }
        if !opts.pid_file.is_empty() {
            args.push("--pid-file".into());
            args.push(abs(&opts.pid_file));
        }
        if !opts.internal_pid_file.is_empty() {
            args.push("--internal-pid-file".into());
            args.push(abs(&opts.internal_pid_file));
        }
        args.push(id.to_string());
        let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let s = self.spawn_spec(&argv);
        let r = self.start_like(s, opts.io, ctx).await;
        drop(tmp);
        r
    }

    /// `runsc delete [--force] <id>`.
    pub async fn delete(&self, ctx: &Ctx, id: &str, force: bool) -> Result<()> {
        let mut args = vec!["delete"];
        if force {
            args.push("--force");
        }
        args.push(id);
        let s = self.spawn_spec(&args);
        self.run_or_error(s, None, ctx).await
    }

    /// `runsc kill [--all] [--pid N] <id> <sig>`.
    pub async fn kill(&self, ctx: &Ctx, id: &str, sig: i32, all: bool, pid: i32) -> Result<()> {
        let mut args = vec!["kill".to_string()];
        if all {
            args.push("--all".into());
        }
        if pid != 0 {
            args.push("--pid".into());
            args.push(pid.to_string());
        }
        args.push(id.to_string());
        args.push(sig.to_string());
        let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let s = self.spawn_spec(&argv);
        self.run_or_error(s, None, ctx).await
    }

    /// `runsc events --stats <id>`.
    pub async fn stats(&self, ctx: &Ctx, id: &str) -> Result<Stats> {
        let s = self.spawn_spec(&["events", "--stats", id]);
        let out = match self.cmd_output(s, None, false, ctx).await {
            Ok((out, _)) => out,
            Err((e, _, err)) => return Err(e.suffix(String::from_utf8_lossy(&err))),
        };
        let e: Event = match serde_json::from_slice(&out) {
            Ok(e) => e,
            Err(e) => {
                debug!("Parsing events error: {e}");
                return Err(json_err(e));
            }
        };
        debug!("Stats returned, type: {}", e.kind);
        if e.kind != "stats" {
            return Err(ShimError::msg(format!(
                "unexpected event type {}, wanted \"stats\"",
                go_quote(&e.kind)
            )));
        }
        e.data.ok_or_else(|| {
            ShimError::msg("\"runsc events -stat\" succeeded but no stat was provided")
        })
    }

    /// `runsc ps --format json <id>`.
    pub async fn ps(&self, ctx: &Ctx, id: &str) -> Result<Vec<i64>> {
        let s = self.spawn_spec(&["ps", "--format", "json", id]);
        match self.cmd_output(s, None, false, ctx).await {
            Ok((out, _)) => serde_json::from_slice(&out).map_err(json_err),
            Err((e, _, err)) => Err(e.suffix(String::from_utf8_lossy(&err))),
        }
    }
}

/// `filepath.Abs`.
fn abs(p: &str) -> String {
    if p.starts_with('/') {
        return p.to_string();
    }
    match std::env::current_dir() {
        Ok(d) => d.join(p).to_string_lossy().into_owned(),
        Err(_) => p.to_string(),
    }
}

/// A temp file removed on drop (`os.CreateTemp(dir, "runsc-process")`).
struct TempFile(String);

impl TempFile {
    fn path(&self) -> &str {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_process(data: &[u8]) -> Result<TempFile> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.is_empty() => d,
        _ => std::env::temp_dir().to_string_lossy().into_owned(),
    };
    for _ in 0..100 {
        let name = format!("{dir}/runsc-process{}", random_suffix());
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&name);
        match f {
            Ok(mut f) => {
                let t = TempFile(name);
                f.write_all(data)
                    .map_err(|e| ShimError::from_io(&e, "write", t.path()))?;
                // Go's json.Encoder ends with a newline.
                f.write_all(b"\n")
                    .map_err(|e| ShimError::from_io(&e, "write", t.path()))?;
                return Ok(t);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ShimError::from_io(&e, "open", &name)),
        }
    }
    Err(ShimError::msg(format!(
        "pattern contains path separator or too many temp files in {dir}"
    )))
}

/// A decimal suffix like Go's `os.CreateTemp` uses.
pub fn random_suffix() -> String {
    let mut b = [0u8; 4];
    let _ = rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty());
    u32::from_le_bytes(b).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_args_order() {
        let mut r = Runsc {
            root: "/run/containerd/runsc/k8s.io".into(),
            log: "/b/log.json".into(),
            log_format: "json".into(),
            ..Default::default()
        };
        r.config.insert("platform".into(), "systrap".into());
        r.config.insert("debug-log".into(), "/x/".into());
        assert_eq!(
            r.global_args(),
            vec![
                "--root=/run/containerd/runsc/k8s.io",
                "--log=/b/log.json",
                "--log-format=json",
                "--debug-log=/x/",
                "--platform=systrap"
            ]
        );
    }

    #[test]
    fn parse_runsc_json() {
        let st: State = serde_json::from_str(r#"{"ociVersion":"1.0","id":"c","pid":42,"status":"running","bundle":"/b","created":"2026-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(st.status, "running");
        let e: Event = serde_json::from_str(r#"{"type":"stats","id":"c","data":{"cpu":{"usage":{"total":5,"kernel":1,"user":2},"throttling":{}},"memory":{"usage":{"limit":10,"usage":3,"failcnt":0},"swap":{"limit":0,"failcnt":0},"kernel":{"limit":0,"failcnt":0},"kernelTCP":{"limit":0,"failcnt":0}},"pids":{"current":2}}}"#).unwrap();
        let s = e.data.unwrap();
        assert_eq!(
            (s.cpu.usage.total, s.memory.usage.usage, s.pids.current),
            (5, 3, 2)
        );
    }
}
