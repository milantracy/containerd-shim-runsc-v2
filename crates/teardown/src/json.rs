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

//! Just enough of `encoding/json` to reproduce
//! `json.Unmarshal(data, &struct{ GoferPid int `json:"goferPid"` }{})`:
//! full syntax validation (Go validates before decoding), case-insensitive
//! key matching, `null` as a no-op, and the type errors that make Go return
//! an error (non-integer or out-of-range numbers, non-numbers).

/// Go's `maxNestingDepth`.
const MAX_DEPTH: usize = 10000;

type R<T> = Result<T, String>;

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn err<T>(&self, what: &str) -> R<T> {
        Err(format!("invalid character or {what} at offset {}", self.i))
    }

    fn expect(&mut self, c: u8) -> R<()> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            self.err(&format!("missing {:?}", c as char))
        }
    }

    fn literal(&mut self, lit: &[u8]) -> R<()> {
        match self.b.get(self.i..self.i + lit.len()) {
            Some(s) if s == lit => {
                self.i += lit.len();
                Ok(())
            }
            _ => self.err("bad literal"),
        }
    }

    fn hex4(&mut self) -> R<u32> {
        let mut v = 0u32;
        for _ in 0..4 {
            let d = match self.peek() {
                Some(c @ b'0'..=b'9') => c - b'0',
                Some(c @ b'a'..=b'f') => c - b'a' + 10,
                Some(c @ b'A'..=b'F') => c - b'A' + 10,
                _ => return self.err("bad \\u escape"),
            };
            v = v * 16 + u32::from(d);
            self.i += 1;
        }
        Ok(v)
    }

    /// A string; decoded (escapes resolved, bad UTF-8 and lone surrogates as
    /// U+FFFD, like Go) when `out` is given.
    fn string(&mut self, mut out: Option<&mut String>) -> R<()> {
        self.expect(b'"')?;
        let mut raw: Vec<u8> = Vec::new();
        let flush = |raw: &mut Vec<u8>, out: &mut Option<&mut String>| {
            if let Some(o) = out.as_deref_mut() {
                o.push_str(&String::from_utf8_lossy(raw));
            }
            raw.clear();
        };
        loop {
            let Some(c) = self.peek() else {
                return self.err("unterminated string");
            };
            self.i += 1;
            match c {
                b'"' => {
                    flush(&mut raw, &mut out);
                    return Ok(());
                }
                0..=0x1f => return self.err("control character in string"),
                b'\\' => {
                    let Some(e) = self.peek() else {
                        return self.err("bad escape");
                    };
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xd800..0xdc00).contains(&hi)
                                && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                            {
                                let save = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xdc00..0xe000).contains(&lo) {
                                    char::from_u32(0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00))
                                        .unwrap_or('\u{fffd}')
                                } else {
                                    // Lone high surrogate; re-read the next escape.
                                    self.i = save;
                                    '\u{fffd}'
                                }
                            } else {
                                char::from_u32(hi).unwrap_or('\u{fffd}')
                            }
                        }
                        _ => return self.err("bad escape"),
                    };
                    let mut buf = [0u8; 4];
                    raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                _ => raw.push(c),
            }
        }
    }

    /// A number; returns its text.
    fn number(&mut self) -> R<&[u8]> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            _ => return self.err("bad number"),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.err("bad number");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.err("bad number");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        Ok(self.b.get(start..self.i).unwrap_or(&[]))
    }

    /// Validates one value at nesting `depth` (of its container), without
    /// recursion.
    fn skip_value(&mut self, depth: usize) -> R<()> {
        let mut stack: Vec<u8> = Vec::new();
        'value: loop {
            self.ws();
            match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    self.i += 1;
                    if depth + stack.len() + 1 > MAX_DEPTH {
                        return Err("exceeded max depth".into());
                    }
                    self.ws();
                    let close = if open == b'{' { b'}' } else { b']' };
                    if self.peek() == Some(close) {
                        self.i += 1;
                    } else {
                        stack.push(open);
                        if open == b'{' {
                            self.string(None)?;
                            self.ws();
                            self.expect(b':')?;
                        }
                        continue 'value;
                    }
                }
                Some(b'"') => self.string(None)?,
                Some(b't') => self.literal(b"true")?,
                Some(b'f') => self.literal(b"false")?,
                Some(b'n') => self.literal(b"null")?,
                _ => {
                    self.number()?;
                }
            }
            // After a value: close containers or move to the next element.
            loop {
                let Some(&top) = stack.last() else {
                    return Ok(());
                };
                self.ws();
                let close = if top == b'{' { b'}' } else { b']' };
                match self.peek() {
                    Some(b',') => {
                        self.i += 1;
                        if top == b'{' {
                            self.ws();
                            self.string(None)?;
                            self.ws();
                            self.expect(b':')?;
                        }
                        continue 'value;
                    }
                    Some(c) if c == close => {
                        self.i += 1;
                        stack.pop();
                    }
                    _ => return self.err("bad container"),
                }
            }
        }
    }
}

/// Go's `foldName` equality against `GOFERPID`: ASCII case folding, plus
/// the two non-ASCII runes whose `ToUpper(ToLower(r))` is ASCII here
/// (U+0130 and U+0131 both fold to `I`).
fn is_gofer_pid_key(key: &str) -> bool {
    let mut folded = key.chars().map(|c| match c {
        '\u{130}' | '\u{131}' => 'I',
        c => c.to_ascii_uppercase(),
    });
    "GOFERPID".chars().all(|c| folded.next() == Some(c)) && folded.next().is_none()
}

/// The `goferPid` value Go's `json.Unmarshal` would produce, or the reason
/// it would return an error.
pub(crate) fn gofer_pid(data: &[u8]) -> R<i64> {
    let mut p = P { b: data, i: 0 };
    let mut pid: i64 = 0;
    let mut type_err: Option<String> = None;
    p.ws();
    if p.peek() == Some(b'{') {
        p.i += 1;
        p.ws();
        if p.peek() == Some(b'}') {
            p.i += 1;
        } else {
            loop {
                p.ws();
                let mut key = String::new();
                p.string(Some(&mut key))?;
                p.ws();
                p.expect(b':')?;
                p.ws();
                if is_gofer_pid_key(&key) {
                    match p.peek() {
                        Some(b'n') => p.literal(b"null")?,
                        Some(b'-' | b'0'..=b'9') => {
                            let text = p.number()?;
                            match std::str::from_utf8(text)
                                .ok()
                                .and_then(|t| t.parse::<i64>().ok())
                            {
                                Some(v) => pid = v,
                                None => {
                                    type_err.get_or_insert_with(|| {
                                        format!(
                                            "json: cannot unmarshal number {} into Go struct field containerStateJSON.goferPid of type int",
                                            String::from_utf8_lossy(text)
                                        )
                                    });
                                }
                            }
                        }
                        _ => {
                            p.skip_value(1)?;
                            type_err.get_or_insert_with(|| {
                                "json: cannot unmarshal non-number into Go struct field containerStateJSON.goferPid of type int".into()
                            });
                        }
                    }
                } else {
                    p.skip_value(1)?;
                }
                p.ws();
                match p.peek() {
                    Some(b',') => p.i += 1,
                    Some(b'}') => {
                        p.i += 1;
                        break;
                    }
                    _ => return p.err("bad object"),
                }
            }
        }
    } else {
        let is_null = p.peek() == Some(b'n');
        p.skip_value(0)?;
        if !is_null {
            type_err = Some(
                "json: cannot unmarshal non-object into Go value of type utils.containerStateJSON"
                    .into(),
            );
        }
    }
    p.ws();
    if p.i != data.len() {
        return p.err("trailing data");
    }
    match type_err {
        Some(e) => Err(e),
        None => Ok(pid),
    }
}

#[cfg(test)]
mod tests {
    use super::gofer_pid;

    #[test]
    fn decodes_like_go() {
        let ok = |s: &str, want: i64| assert_eq!(gofer_pid(s.as_bytes()), Ok(want), "{s}");
        let bad = |s: &[u8]| assert!(gofer_pid(s).is_err(), "{}", String::from_utf8_lossy(s));
        ok(r#"{"goferPid": 42}"#, 42);
        ok(
            r#" {"id":"x","goferPid":7,"nested":{"a":[1,2,{"b":null}]}} "#,
            7,
        );
        ok(r#"{"GOFERPID": 5}"#, 5);
        // `U` stands for a backslash-u escape introducer.
        let esc = |s: &str| s.replace('U', concat!("\\", "u"));
        ok(&esc(r#"{"goferU0050id": 6}"#), 6);
        ok("{\"goferP\u{131}d\": 8}", 8);
        ok("{\"GOFERP\u{130}D\": 9}", 9);
        ok(r#"{"goferPid": 1, "goferpid": 2}"#, 2);
        ok(r#"{"goferPid": 3, "goferPid": null}"#, 3);
        ok(r#"{"goferPid": -0}"#, 0);
        ok(r#"{"goferPid": -4}"#, -4);
        ok(r#"{}"#, 0);
        ok("null", 0);
        ok(&esc(r#"{"other": "Ud800U0041 Udc00 Ud83dUde00"}"#), 0);
        assert!(gofer_pid(esc(r#"{"a": "U12"}"#).as_bytes()).is_err());
        assert_eq!(gofer_pid(b"{\"\xff\": \"\xfe\", \"goferPid\": 9}"), Ok(9));
        bad(br#"{"goferPid": 1.0}"#);
        bad(br#"{"goferPid": 1e3}"#);
        bad(br#"{"goferPid": "42"}"#);
        bad(br#"{"goferPid": true}"#);
        bad(br#"{"goferPid": [1]}"#);
        bad(br#"{"goferPid": 9223372036854775808}"#);
        bad(br#"{"goferPid": 1} x"#);
        bad(br#"{"goferPid": 01}"#);
        bad(br#"{"goferPid": 1,}"#);
        bad(b"{\"a\": \"\x01\"}");
        bad(br#"{"a": "\x"}"#);
        bad(b"[1]");
        bad(b"42");
        bad(b"");
        bad(b"{");
        bad(b"{\"a\":[1,2");
        bad(br#"{"goferPid": 1, "x": tru}"#);
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(9999), "]".repeat(9999));
        assert_eq!(gofer_pid(deep.as_bytes()), Ok(0));
        let deeper = format!("{{\"a\":{}{}}}", "[".repeat(10000), "]".repeat(10000));
        assert!(gofer_pid(deeper.as_bytes()).is_err());
    }
}
