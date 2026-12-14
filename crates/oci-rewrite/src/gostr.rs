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

//! Ports of the Go standard library string and path helpers whose exact
//! behavior the shim depends on: `path/filepath` (`Clean`, `Join`, `Dir`,
//! `Base`, `Split`, `Match`), `strconv.Quote` (`%q`), `strconv.ParseBool`,
//! and Go's treatment of invalid UTF-8.
//!
//! Everything works on bytes, as Go strings are byte strings.

/// `path/filepath.ErrBadPattern`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadPattern;

impl BadPattern {
    pub(crate) const TEXT: &'static str = "syntax error in pattern";
}

/// `filepath.Clean` (Unix).
pub(crate) fn clean(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path.first() == Some(&b'/');
    let n = path.len();
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let (mut r, mut dotdot) = (0usize, 0usize);
    if rooted {
        out.push(b'/');
        r = 1;
        dotdot = 1;
    }
    let at = |i: usize| path.get(i).copied();
    while r < n {
        let c = at(r);
        let next = at(r + 1);
        if c == Some(b'/') || (c == Some(b'.') && (next.is_none() || next == Some(b'/'))) {
            // Empty path element, or a "." element.
            r += 1;
        } else if c == Some(b'.')
            && next == Some(b'.')
            && (at(r + 2).is_none() || at(r + 2) == Some(b'/'))
        {
            r += 2;
            if out.len() > dotdot {
                // Go: w--; for w > dotdot && buf[w] != '/' { w-- }
                let mut w = out.len() - 1;
                while w > dotdot && out.get(w) != Some(&b'/') {
                    w -= 1;
                }
                out.truncate(w);
            } else if !rooted {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(b"..");
                dotdot = out.len();
            }
        } else {
            if (rooted && out.len() != 1) || (!rooted && !out.is_empty()) {
                out.push(b'/');
            }
            while let Some(ch) = at(r) {
                if ch == b'/' {
                    break;
                }
                out.push(ch);
                r += 1;
            }
        }
    }
    if out.is_empty() {
        return b".".to_vec();
    }
    out
}

/// `filepath.Join`: joins the non-empty elements with `/` and cleans the
/// result; returns an empty string if all elements are empty.
pub(crate) fn join(elems: &[&[u8]]) -> Vec<u8> {
    let parts: Vec<&[u8]> = elems.iter().copied().filter(|e| !e.is_empty()).collect();
    if parts.is_empty() {
        return Vec::new();
    }
    clean(&parts.join(&b'/'))
}

/// `filepath.Split`: splits after the last `/`.
pub(crate) fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&c| c == b'/') {
        Some(i) => path.split_at(i + 1),
        None => (&path[..0], path),
    }
}

/// `filepath.Dir`.
pub(crate) fn dir(path: &[u8]) -> Vec<u8> {
    clean(split(path).0)
}

/// `filepath.Base`.
pub(crate) fn base(path: &[u8]) -> &[u8] {
    if path.is_empty() {
        return b".";
    }
    let mut p = path;
    while p.len() > 1 && p.last() == Some(&b'/') {
        p = &p[..p.len() - 1];
    }
    if p == b"/" {
        return p;
    }
    split(p).1
}

/// `filepath.IsAbs` (Unix).
pub(crate) fn is_abs(path: &[u8]) -> bool {
    path.first() == Some(&b'/')
}

/// `utf8.DecodeRune`: returns the rune and its width; an invalid encoding
/// yields `(U+FFFD, 1)` and an empty input `(U+FFFD, 0)`.
pub(crate) fn decode_rune(s: &[u8]) -> (u32, usize) {
    if s.is_empty() {
        return (0xFFFD, 0);
    }
    // UTF-8 is prefix-free, so the shortest valid prefix is exactly one rune.
    for l in 1..=4.min(s.len()) {
        if let Ok(st) = std::str::from_utf8(&s[..l])
            && let Some(c) = st.chars().next()
        {
            return (u32::from(c), l);
        }
    }
    (0xFFFD, 1)
}

/// Converts bytes to a `String` the way Go's JSON encoder treats invalid
/// UTF-8: each byte that does not start a valid encoding becomes U+FFFD.
pub(crate) fn lossy(s: &[u8]) -> String {
    if let Ok(st) = std::str::from_utf8(s) {
        return st.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        let (r, n) = decode_rune(rest);
        out.push(char::from_u32(r).unwrap_or('\u{FFFD}'));
        rest = &rest[n.max(1)..];
    }
    out
}

/// `hasMeta` from `path/filepath` (Unix).
pub(crate) fn has_meta(path: &[u8]) -> bool {
    path.iter().any(|c| matches!(c, b'*' | b'?' | b'[' | b'\\'))
}

/// `filepath.Match` (Unix), ported line by line from Go 1.27.
pub(crate) fn go_match(pattern: &[u8], name: &[u8]) -> Result<bool, BadPattern> {
    let mut pattern = pattern;
    let mut name = name;
    'outer: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            // Trailing * matches rest of string unless it has a /.
            return Ok(!name.contains(&b'/'));
        }
        // Look for match at current position.
        match match_chunk(chunk, name) {
            Ok(Some(t)) if t.is_empty() || !pattern.is_empty() => {
                name = t;
                continue;
            }
            Err(e) => return Err(e),
            _ => {}
        }
        if star {
            // Look for match skipping i+1 bytes. Cannot skip /.
            let mut i = 0;
            while i < name.len() && name.get(i) != Some(&b'/') {
                match match_chunk(chunk, &name[i + 1..]) {
                    Ok(Some(t)) => {
                        // If we're the last chunk, make sure we exhausted the name.
                        if pattern.is_empty() && !t.is_empty() {
                            i += 1;
                            continue;
                        }
                        name = t;
                        continue 'outer;
                    }
                    Err(e) => return Err(e),
                    Ok(None) => {}
                }
                i += 1;
            }
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

fn scan_chunk(pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut p = pattern;
    let mut star = false;
    while p.first() == Some(&b'*') {
        p = &p[1..];
        star = true;
    }
    let mut inrange = false;
    let mut i = 0;
    while i < p.len() {
        match p.get(i) {
            Some(b'\\') => {
                if i + 1 < p.len() {
                    i += 1;
                }
            }
            Some(b'[') => inrange = true,
            Some(b']') => inrange = false,
            Some(b'*') if !inrange => return (star, &p[..i], &p[i..]),
            _ => {}
        }
        i += 1;
    }
    (star, p, &p[p.len()..])
}

/// `matchChunk`: `Ok(Some(rest))` on a match, `Ok(None)` on no match.
fn match_chunk<'a>(chunk: &[u8], s: &'a [u8]) -> Result<Option<&'a [u8]>, BadPattern> {
    let mut chunk = chunk;
    let mut s = s;
    let mut failed = false;
    while let Some(&c) = chunk.first() {
        failed = failed || s.is_empty();
        match c {
            b'[' => {
                let mut r: u32 = 0;
                if !failed {
                    let (rr, n) = decode_rune(s);
                    r = rr;
                    s = &s[n..];
                }
                chunk = &chunk[1..];
                let mut negated = false;
                if chunk.first() == Some(&b'^') {
                    negated = true;
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut nrange = 0;
                loop {
                    if chunk.first() == Some(&b']') && nrange > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = get_esc(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk.first() == Some(&b'-') {
                        let (h, rest) = get_esc(&chunk[1..])?;
                        hi = h;
                        chunk = rest;
                    }
                    matched = matched || (lo <= r && r <= hi);
                    nrange += 1;
                }
                failed = failed || matched == negated;
            }
            b'?' => {
                if !failed {
                    failed = s.first() == Some(&b'/');
                    let (_, n) = decode_rune(s);
                    s = &s[n..];
                }
                chunk = &chunk[1..];
            }
            _ => {
                if c == b'\\' {
                    chunk = &chunk[1..];
                    if chunk.is_empty() {
                        return Err(BadPattern);
                    }
                }
                if !failed {
                    failed = chunk.first() != s.first();
                    s = &s[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }
    if failed { Ok(None) } else { Ok(Some(s)) }
}

fn get_esc(chunk: &[u8]) -> Result<(u32, &[u8]), BadPattern> {
    match chunk.first() {
        None | Some(b'-') | Some(b']') => return Err(BadPattern),
        _ => {}
    }
    let mut c = chunk;
    if c.first() == Some(&b'\\') {
        c = &c[1..];
        if c.is_empty() {
            return Err(BadPattern);
        }
    }
    let (r, n) = decode_rune(c);
    if r == 0xFFFD && n == 1 {
        return Err(BadPattern);
    }
    let nchunk = &c[n..];
    if nchunk.is_empty() {
        return Err(BadPattern);
    }
    Ok((r, nchunk))
}

/// `strconv.ParseBool`. The error text is Go's.
pub(crate) fn parse_bool(s: &str) -> Result<bool, String> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(format!(
            "strconv.ParseBool: parsing {}: invalid syntax",
            quote(s.as_bytes())
        )),
    }
}

/// Approximates `unicode.IsPrint` for non-ASCII runes: Go treats letters,
/// marks, numbers, punctuation and symbols as printable. We reject control
/// characters, non-ASCII spaces, and the common format characters.
fn is_print(c: char) -> bool {
    if c.is_ascii() {
        return (' '..='~').contains(&c);
    }
    !(c.is_control()
        || c.is_whitespace()
        || matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}' | '\u{E000}'..='\u{F8FF}'))
}

/// `strconv.Quote`, as used by `%q`.
pub(crate) fn quote(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut rest = s;
    while !rest.is_empty() {
        let (r, n) = decode_rune(rest);
        let width = n.max(1);
        if r == 0xFFFD && width == 1 {
            out.push_str(&format!("\\x{:02x}", rest.first().copied().unwrap_or(0)));
            rest = &rest[width..];
            continue;
        }
        rest = &rest[width..];
        let c = char::from_u32(r).unwrap_or('\u{FFFD}');
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if is_print(c) => out.push(c),
            '\u{07}' => out.push_str("\\a"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0B}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: Vec<u8>) -> String {
        String::from_utf8(v).unwrap_or_default()
    }

    #[test]
    fn clean_dir_base_join() {
        for (p, c, d, b) in [
            ("a/b/../c", "a/c", "a", "c"),
            ("//a//b/", "/a/b", "/a/b", "b"),
            ("", ".", ".", "."),
            ("../..", "../..", "..", ".."),
            ("/..", "/", "/", ".."),
            ("a/./b/.", "a/b", "a/b", "."),
            ("/", "/", "/", "/"),
            ("abc", "abc", ".", "abc"),
        ] {
            assert_eq!(s(clean(p.as_bytes())), c, "clean {p:?}");
            assert_eq!(s(dir(p.as_bytes())), d, "dir {p:?}");
            assert_eq!(base(p.as_bytes()), b.as_bytes(), "base {p:?}");
        }
        assert_eq!(s(join(&[b"", b"pod1"])), "pod1");
        assert_eq!(s(join(&[b"a", b".."])), ".");
        assert_eq!(s(join(&[b"", b""])), "");
        assert_eq!(s(join(&[b"/x/", b"config.json"])), "/x/config.json");
    }

    #[test]
    fn quote_matches_go() {
        assert_eq!(
            quote("a\"b\\c\x01\u{2028}é\t".as_bytes()),
            "\"a\\\"b\\\\c\\x01\\u2028é\\t\""
        );
        assert_eq!(quote(b"\xff"), r#""\xff""#);
        assert_eq!(quote(b""), r#""""#);
    }

    #[test]
    fn parse_bool_matches_go() {
        assert_eq!(parse_bool("True"), Ok(true));
        assert_eq!(parse_bool("0"), Ok(false));
        assert_eq!(
            parse_bool("yes"),
            Err(r#"strconv.ParseBool: parsing "yes": invalid syntax"#.to_owned())
        );
    }

    // Cases from Go's path/filepath match_test.go.
    #[test]
    fn match_matches_go() {
        let bad = Err(BadPattern);
        let cases: &[(&str, &str, Result<bool, BadPattern>)] = &[
            ("abc", "abc", Ok(true)),
            ("*", "abc", Ok(true)),
            ("*c", "abc", Ok(true)),
            ("a*", "a", Ok(true)),
            ("a*", "abc", Ok(true)),
            ("a*", "ab/c", Ok(false)),
            ("a*/b", "abc/b", Ok(true)),
            ("a*/b", "a/c/b", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxe/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", Ok(false)),
            ("a*b?c*x", "abxbbxdbxebxczzx", Ok(true)),
            ("a*b?c*x", "abxbbxdbxebxczzy", Ok(false)),
            ("ab[c]", "abc", Ok(true)),
            ("ab[b-d]", "abc", Ok(true)),
            ("ab[e-g]", "abc", Ok(false)),
            ("ab[^c]", "abc", Ok(false)),
            ("ab[^b-d]", "abc", Ok(false)),
            ("ab[^e-g]", "abc", Ok(true)),
            ("a\\*b", "a*b", Ok(true)),
            ("a\\*b", "ab", Ok(false)),
            ("a?b", "a☺b", Ok(true)),
            ("a[^a]b", "a☺b", Ok(true)),
            ("a???b", "a☺b", Ok(false)),
            ("a[^a][^a][^a]b", "a☺b", Ok(false)),
            ("[a-ζ]*", "α", Ok(true)),
            ("*[a-ζ]", "A", Ok(false)),
            ("a?b", "a/b", Ok(false)),
            ("a*b", "a/b", Ok(false)),
            ("[\\]a]", "]", Ok(true)),
            ("[\\-]", "-", Ok(true)),
            ("[x\\-]", "x", Ok(true)),
            ("[x\\-]", "-", Ok(true)),
            ("[x\\-]", "z", Ok(false)),
            ("[\\-x]", "x", Ok(true)),
            ("[\\-x]", "-", Ok(true)),
            ("[\\-x]", "a", Ok(false)),
            ("[]a]", "]", bad),
            ("[-]", "-", bad),
            ("[x-]", "x", bad),
            ("[x-]", "-", bad),
            ("[x-]", "z", bad),
            ("[-x]", "x", bad),
            ("[-x]", "-", bad),
            ("[-x]", "a", bad),
            ("\\", "a", bad),
            ("[a-b-c]", "a", bad),
            ("[", "a", bad),
            ("[^", "a", bad),
            ("[^bc", "a", bad),
            ("a[", "a", bad),
            ("a[", "ab", bad),
            ("a[", "x", bad),
            ("a/b[", "x", bad),
            ("*x", "xxx", Ok(true)),
        ];
        for (p, n, want) in cases {
            assert_eq!(
                go_match(p.as_bytes(), n.as_bytes()),
                *want,
                "Match({p:?}, {n:?})"
            );
        }
    }

    #[test]
    fn lossy_replaces_each_invalid_byte() {
        assert_eq!(lossy(b"a\xff\xfeb"), "a\u{FFFD}\u{FFFD}b");
        assert_eq!(lossy("é".as_bytes()), "é");
    }
}
