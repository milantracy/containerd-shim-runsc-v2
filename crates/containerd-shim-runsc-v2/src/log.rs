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

//! A logger that writes logrus's text format, as configured by containerd's
//! `log.SetFormat(log.TextFormat)`:
//!
//! ```text
//! time="2026-11-28T02:03:04.123456789Z" level=info msg="..." key=value
//! ```
//!
//! Values are quoted with Go's `%q` when they contain anything outside
//! `[A-Za-z0-9-._/@^+]`, and fields are sorted by key. Timestamps are
//! RFC 3339 with nanoseconds in UTC. Logs go to stderr, which the daemon
//! points at the bundle's `log` FIFO, plus an optional `log_path` file.

use std::fmt;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// logrus levels, most severe first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// panic
    Panic = 0,
    /// fatal
    Fatal,
    /// error
    Error,
    /// warning
    Warn,
    /// info
    Info,
    /// debug
    Debug,
    /// trace
    Trace,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Panic => "panic",
            Level::Fatal => "fatal",
            Level::Error => "error",
            Level::Warn => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    /// `logrus.ParseLevel`.
    pub fn parse(s: &str) -> Result<Level, String> {
        match s.to_ascii_lowercase().as_str() {
            "panic" => Ok(Level::Panic),
            "fatal" => Ok(Level::Fatal),
            "error" => Ok(Level::Error),
            "warn" | "warning" => Ok(Level::Warn),
            "info" => Ok(Level::Info),
            "debug" => Ok(Level::Debug),
            "trace" => Ok(Level::Trace),
            _ => Err(format!("not a valid logrus Level: {s:?}")),
        }
    }
}

struct State {
    level: Level,
    extra: Option<std::fs::File>,
}

static STATE: Mutex<State> = Mutex::new(State {
    level: Level::Info,
    extra: None,
});

/// Sets the level.
pub fn set_level(l: Level) {
    if let Ok(mut s) = STATE.lock() {
        s.level = l;
    }
}

/// Whether messages at `l` are written.
pub fn enabled(l: Level) -> bool {
    STATE.lock().map(|s| l <= s.level).unwrap_or(false)
}

/// Also writes every line to `f` (logrus `SetOutput(io.MultiWriter(...))`).
pub fn add_output(f: std::fs::File) {
    if let Ok(mut s) = STATE.lock() {
        s.extra = Some(f);
    }
}

/// Writes one entry. Use the `debug!`/`info!`/... macros.
pub fn log(l: Level, fields: &[(&str, &dyn fmt::Display)], args: fmt::Arguments<'_>) {
    let Ok(mut s) = STATE.lock() else { return };
    if l > s.level {
        return;
    }
    let line = format_entry(SystemTime::now(), l, &args.to_string(), fields);
    // Writes go to the log FIFO. A write error (no reader while containerd
    // restarts; SIGPIPE is ignored) is dropped, as logrus drops it.
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
    if let Some(f) = s.extra.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

fn format_entry(
    t: SystemTime,
    l: Level,
    msg: &str,
    fields: &[(&str, &dyn fmt::Display)],
) -> String {
    let mut out = String::with_capacity(64 + msg.len());
    out.push_str("time=");
    append_value(&mut out, &rfc3339_nano(t));
    out.push_str(" level=");
    out.push_str(l.name());
    out.push_str(" msg=");
    append_value(&mut out, msg);
    let mut fields: Vec<(&str, String)> = fields.iter().map(|(k, v)| (*k, v.to_string())).collect();
    fields.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in fields {
        out.push(' ');
        out.push_str(k);
        out.push('=');
        append_value(&mut out, &v);
    }
    out.push('\n');
    out
}

fn append_value(out: &mut String, v: &str) {
    let plain = v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/' | '@' | '^' | '+'));
    if plain {
        out.push_str(v);
    } else {
        out.push_str(&go_quote(v));
    }
}

/// Go's `strconv.Quote`.
pub fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if c.is_control() => {
                if (c as u32) <= 0xffff {
                    out.push_str(&format!("\\u{:04x}", c as u32))
                } else {
                    out.push_str(&format!("\\U{:08x}", c as u32))
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// RFC 3339 with up to nine fractional digits, trailing zeros trimmed (Go's
/// `time.RFC3339Nano`), in UTC.
pub fn rfc3339_nano(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let nanos = d.subsec_nanos();
    let (y, mo, da) = civil_from_days(secs.div_euclid(86400));
    let sod = secs.rem_euclid(86400);
    let mut s = format!(
        "{y:04}-{mo:02}-{da:02}T{:02}:{:02}:{:02}",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60
    );
    if nanos != 0 {
        let frac = format!("{nanos:09}");
        s.push('.');
        s.push_str(frac.trim_end_matches('0'));
    }
    s.push('Z');
    s
}

/// Days since 1970-01-01 to (year, month, day), from Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A JSON string as Go's `encoding/json` writes it.
pub fn go_json_string(s: &str) -> String {
    go_escape(serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()))
}

/// A JSON value as Go's `json.Marshal` writes it (compact).
pub fn go_json_value(v: &serde_json::Value) -> String {
    go_escape(serde_json::to_string(v).unwrap_or_default())
}

/// serde's JSON with `<`, `>`, `&`, U+2028 and U+2029 escaped too, as Go
/// does. They only occur inside string literals, so this is exact.
fn go_escape(base: String) -> String {
    let mut out = String::with_capacity(base.len());
    for c in base.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

/// Logs at error level.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Error, &[], format_args!($($arg)*)) };
}
/// Logs at warning level.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Warn, &[], format_args!($($arg)*)) };
}
/// Logs at info level.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Info, &[], format_args!($($arg)*)) };
}
/// Logs at debug level.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Debug, &[], format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn logrus_text_format() {
        let t = UNIX_EPOCH + Duration::new(1_795_000_000, 120_000_000);
        let err = "boom";
        let line = format_entry(
            t,
            Level::Warn,
            "Failed to post event, topic: \"/tasks/exit\"",
            &[("error", &err), ("a", &"x y")],
        );
        assert_eq!(
            line,
            "time=\"2026-11-18T11:06:40.12Z\" level=warning msg=\"Failed to post event, topic: \\\"/tasks/exit\\\"\" a=\"x y\" error=boom\n"
        );
        assert_eq!(rfc3339_nano(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn parse_level() {
        assert_eq!(Level::parse("WARN"), Ok(Level::Warn));
        assert_eq!(Level::parse("debug"), Ok(Level::Debug));
        assert!(Level::parse("loud").is_err());
    }

    #[test]
    fn quote() {
        assert_eq!(go_quote("a\tb\u{1}é"), "\"a\\tb\\x01é\"");
    }
}
