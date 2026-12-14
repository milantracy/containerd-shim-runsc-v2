// Copyright 2026 The gVisor Authors.
// Copyright 2018 The containerd Authors.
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

//! `containerd-shim-runsc-v2`: the containerd shim for gVisor's `runsc`.
//! This is the entry point of containerd's shim framework
//! (`pkg/shim/shim.go` `Run`), with gVisor's manager plugged in.

#![deny(unsafe_op_in_unsafe_fn)]

mod cmd;
mod ctx;
mod errdefs;
mod events;
mod fdio;
mod flags;
mod fsutil;
mod log;
mod manager;
mod oom;
mod proc;
mod reaper;
mod runsc;
mod sandbox;
mod service;
mod shim;
mod time;

use std::io::Write;

/// The runtime name, `manager.Name()`.
pub const RUNTIME_NAME: &str = "io.containerd.runsc.v2";

fn main() {
    let prog = std::env::args()
        .next()
        .unwrap_or_else(|| "containerd-shim-runsc-v2".into());
    let flags = match flags::parse(std::env::args_os().skip(1)) {
        Ok(f) => f,
        Err(flags::ParseError::Help) => {
            eprint!("{}", flags::usage(&prog));
            std::process::exit(0);
        }
        Err(flags::ParseError::Invalid(msg)) => {
            eprintln!("{msg}");
            eprint!("{}", flags::usage(&prog));
            std::process::exit(2);
        }
    };
    if let Err(e) = run(&prog, flags) {
        // shim.Run: fmt.Fprintf(os.Stderr, "%s: %s", manager.Name(), err)
        eprint!("{RUNTIME_NAME}: {e}");
        std::process::exit(1);
    }
}

fn run(prog: &str, flags: flags::Flags) -> errdefs::Result<()> {
    if flags.version {
        let base = std::path::Path::new(prog)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{base}:");
        let _ = writeln!(out, "  Version:  {}", env!("CARGO_PKG_VERSION"));
        let _ = writeln!(
            out,
            "  Revision: {}",
            option_env!("SHIM_GIT_REVISION").unwrap_or("unknown")
        );
        let _ = writeln!(
            out,
            "  Rust version: {}",
            option_env!("SHIM_RUSTC_VERSION").unwrap_or("unknown")
        );
        let _ = writeln!(out);
        return Ok(());
    }
    if flags.info {
        return manager::info();
    }
    if flags.namespace.is_empty() {
        return Err(errdefs::ShimError::msg("shim namespace cannot be empty"));
    }
    manager::run(flags)
}
