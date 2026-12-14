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

//! Command-line flags of containerd's shim framework (`pkg/shim/shim.go`
//! `parseFlags`), parsed with the rules of Go's `flag` package, since
//! containerd invokes the binary with Go-style flags.

use std::ffi::OsString;

/// Parsed flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    /// `-debug`: enable debug output in logs.
    pub debug: bool,
    /// `-v`: show the shim version and exit.
    pub version: bool,
    /// `-info`: print RuntimeInfo for the options on stdin and exit.
    pub info: bool,
    /// `-namespace`: namespace that owns the shim.
    pub namespace: String,
    /// `-id`: id of the task.
    pub id: String,
    /// `-socket`: socket path to serve.
    pub socket: String,
    /// `-debug-socket`: debug socket path to serve.
    pub debug_socket: String,
    /// `-bundle`: path to the bundle if not the working directory.
    pub bundle: String,
    /// `-address`: grpc address back to main containerd.
    pub address: String,
    /// `-publish-binary`: accepted and ignored, as in containerd 2.x.
    pub publish_binary: String,
    /// The first positional argument: `start`, `delete`, or empty.
    pub action: String,
}

/// The outcome of parsing that is not a set of flags.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    /// `-h` or `-help`: print usage and exit 0.
    Help,
    /// A bad flag: print the message and usage, and exit 2.
    Invalid(String),
}

enum Kind {
    Bool(fn(&mut Flags) -> &mut bool),
    Str(fn(&mut Flags) -> &mut String),
}

const DEFS: &[(&str, Kind, &str)] = &[
    (
        "debug",
        Kind::Bool(|f| &mut f.debug),
        "enable debug output in logs",
    ),
    (
        "v",
        Kind::Bool(|f| &mut f.version),
        "show the shim version and exit",
    ),
    (
        "info",
        Kind::Bool(|f| &mut f.info),
        "get the option protobuf from stdin, print the shim info protobuf to stdout, and exit",
    ),
    (
        "namespace",
        Kind::Str(|f| &mut f.namespace),
        "namespace that owns the shim",
    ),
    ("id", Kind::Str(|f| &mut f.id), "id of the task"),
    (
        "socket",
        Kind::Str(|f| &mut f.socket),
        "socket path to serve",
    ),
    (
        "debug-socket",
        Kind::Str(|f| &mut f.debug_socket),
        "debug socket path to serve",
    ),
    (
        "bundle",
        Kind::Str(|f| &mut f.bundle),
        "path to the bundle if not workdir",
    ),
    (
        "address",
        Kind::Str(|f| &mut f.address),
        "grpc address back to main containerd",
    ),
    (
        "publish-binary",
        Kind::Str(|f| &mut f.publish_binary),
        "path to publish binary (used for publishing events), but this shim will ignore this flag, please use the TTRPC_ADDRESS env",
    ),
];

/// Usage text in the layout of Go's `flag.PrintDefaults`.
pub fn usage(prog: &str) -> String {
    let mut out = format!("Usage of {prog}:\n");
    let mut defs: Vec<_> = DEFS.iter().collect();
    defs.sort_by_key(|d| d.0);
    for (name, kind, help) in defs {
        match kind {
            Kind::Bool(_) => out.push_str(&format!("  -{name}\n    \t{help}\n")),
            Kind::Str(_) => out.push_str(&format!("  -{name} string\n    \t{help}\n")),
        }
    }
    out
}

/// Parses `args` (without the program name) like Go's `flag.Parse`.
pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Flags, ParseError> {
    let args: Vec<String> = args
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut f = Flags::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        // A non-flag argument, or "-" alone, ends flag parsing.
        if a.len() < 2 || !a.starts_with('-') {
            break;
        }
        let mut name = &a[1..];
        if let Some(rest) = name.strip_prefix('-') {
            if rest.is_empty() {
                // "--" terminates the flags and is consumed.
                i += 1;
                break;
            }
            name = rest;
        }
        if name.starts_with('-') || name.starts_with('=') {
            return Err(ParseError::Invalid(format!("bad flag syntax: {a}")));
        }
        i += 1;
        let (name, value) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (name, None),
        };
        let Some((_, kind, _)) = DEFS.iter().find(|d| d.0 == name) else {
            if name == "help" || name == "h" {
                return Err(ParseError::Help);
            }
            return Err(ParseError::Invalid(format!(
                "flag provided but not defined: -{name}"
            )));
        };
        match kind {
            Kind::Bool(field) => {
                let v = match value {
                    None => true,
                    Some(v) => parse_go_bool(&v).ok_or_else(|| {
                        ParseError::Invalid(format!(
                            "invalid boolean value {v:?} for -{name}: parse error"
                        ))
                    })?,
                };
                *field(&mut f) = v;
            }
            Kind::Str(field) => {
                let v = match value {
                    Some(v) => v,
                    None => {
                        let Some(v) = args.get(i) else {
                            return Err(ParseError::Invalid(format!(
                                "flag needs an argument: -{name}"
                            )));
                        };
                        i += 1;
                        v.clone()
                    }
                };
                *field(&mut f) = v;
            }
        }
    }
    f.action = args.get(i).cloned().unwrap_or_default();
    Ok(f)
}

/// `strconv.ParseBool`.
fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Flags, ParseError> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn containerd_start_invocation() {
        let f = p(&[
            "-namespace",
            "k8s.io",
            "-address",
            "/run/containerd/containerd.sock",
            "-publish-binary",
            "/usr/bin/containerd",
            "-id",
            "abc",
            "-debug",
            "start",
        ])
        .unwrap();
        assert_eq!(f.namespace, "k8s.io");
        assert_eq!(f.address, "/run/containerd/containerd.sock");
        assert_eq!(f.id, "abc");
        assert!(f.debug);
        assert_eq!(f.action, "start");
    }

    #[test]
    fn go_syntax_variants() {
        let f = p(&[
            "--namespace=ns",
            "-debug=false",
            "--id",
            "x",
            "delete",
            "-ignored",
        ])
        .unwrap();
        assert_eq!(
            (
                f.namespace.as_str(),
                f.debug,
                f.id.as_str(),
                f.action.as_str()
            ),
            ("ns", false, "x", "delete")
        );
        let f = p(&["-id", "x", "--", "-notaflag"]).unwrap();
        assert_eq!(f.action, "-notaflag");
        let f = p(&["-info"]).unwrap();
        assert!(f.info);
        assert_eq!(f.action, "");
        let f = p(&["-id", "x", "-", "start"]).unwrap();
        assert_eq!(f.action, "-");
    }

    #[test]
    fn errors() {
        assert_eq!(
            p(&["-bogus"]),
            Err(ParseError::Invalid(
                "flag provided but not defined: -bogus".into()
            ))
        );
        assert_eq!(
            p(&["-id"]),
            Err(ParseError::Invalid("flag needs an argument: -id".into()))
        );
        assert_eq!(p(&["-h"]), Err(ParseError::Help));
        assert!(matches!(p(&["-debug=maybe"]), Err(ParseError::Invalid(_))));
        assert!(matches!(p(&["---x"]), Err(ParseError::Invalid(_))));
    }
}
