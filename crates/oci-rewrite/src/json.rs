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

//! JSON plumbing for editing an OCI spec as a `serde_json::Value`: Go-style
//! decoding checks and encoding, and accessors that read the same JSON keys
//! the Go `specs.Spec` fields map to.
//!
//! Accessors treat a value of the wrong JSON type as absent (Go's zero
//! value). `read_spec` rejects such values first, as Go's decoder does, so
//! this only matters for values built in memory.

use serde_json::{Map, Value};

use crate::gostr;

/// Go's name for a JSON value's kind in `*json.UnmarshalTypeError`.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `json: cannot unmarshal <kind> into Go struct field Spec.<path> of type <ty>`
/// (Go 1.27 text). When the path ends in an array index, Go leaves out
/// "Go struct field".
fn type_error(v: &Value, path: &str, ty: &str, struct_field: bool) -> String {
    if struct_field {
        format!(
            "json: cannot unmarshal {} into Go struct field Spec.{path} of type {ty}",
            kind(v)
        )
    } else {
        format!(
            "json: cannot unmarshal {} into Spec.{path} of type {ty}",
            kind(v)
        )
    }
}

fn check_string(v: &Value, path: &str, struct_field: bool) -> Result<(), String> {
    match v {
        Value::Null | Value::String(_) => Ok(()),
        _ => Err(type_error(v, path, "string", struct_field)),
    }
}

/// Decodes `config.json` bytes. Mirrors `json.Unmarshal` into `specs.Spec`
/// for the fields this crate reads: wrong JSON types there are errors with
/// Go's texts. A top-level `null` decodes to an empty spec, as in Go.
///
/// Differences from Go, all on malformed input: syntax error texts are
/// serde_json's (except end of input, which uses Go's text); type errors in
/// fields this crate does not read are not detected; keys are matched
/// case-sensitively (Go also accepts e.g. `"Annotations"`); nesting deeper
/// than 128 levels and lone UTF-16 surrogate escapes are rejected.
pub(crate) fn decode_spec(b: &[u8]) -> Result<Value, String> {
    let parsed = match std::str::from_utf8(b) {
        Ok(s) => serde_json::from_str::<Value>(s),
        // Go replaces invalid UTF-8 in strings with U+FFFD.
        Err(_) => serde_json::from_str::<Value>(&gostr::lossy(b)),
    };
    let v = parsed.map_err(|e| {
        if e.is_eof() {
            "unexpected end of JSON input".to_owned()
        } else {
            e.to_string()
        }
    })?;
    match &v {
        Value::Null => return Ok(Value::Object(Map::new())),
        Value::Object(_) => {}
        other => {
            return Err(format!(
                "json: cannot unmarshal {} into Go value of type specs.Spec",
                kind(other)
            ));
        }
    }
    validate(&v)?;
    Ok(v)
}

fn validate(spec: &Value) -> Result<(), String> {
    let Value::Object(m) = spec else {
        return Ok(());
    };
    for (k, val) in m {
        match k.as_str() {
            "annotations" => match val {
                Value::Null => {}
                Value::Object(a) => {
                    for (ak, av) in a {
                        check_string(av, &format!("annotations.{ak}"), true)?;
                    }
                }
                _ => return Err(type_error(val, "annotations", "map[string]string", true)),
            },
            "mounts" => match val {
                Value::Null => {}
                Value::Array(ms) => {
                    for (i, mv) in ms.iter().enumerate() {
                        validate_mount(i, mv)?;
                    }
                }
                _ => return Err(type_error(val, "mounts", "[]specs.Mount", true)),
            },
            "linux" => match val {
                Value::Null => {}
                Value::Object(l) => {
                    if let Some(cp) = l.get("cgroupsPath") {
                        check_string(cp, "linux.cgroupsPath", true)?;
                    }
                }
                _ => return Err(type_error(val, "linux", "specs.Linux", true)),
            },
            _ => {}
        }
    }
    Ok(())
}

fn validate_mount(i: usize, mv: &Value) -> Result<(), String> {
    match mv {
        Value::Null => Ok(()),
        Value::Object(mo) => {
            for (mk, fv) in mo {
                match mk.as_str() {
                    "destination" | "type" | "source" => {
                        check_string(fv, &format!("mounts.{i}.{mk}"), true)?;
                    }
                    "options" => match fv {
                        Value::Null => {}
                        Value::Array(os) => {
                            for (j, o) in os.iter().enumerate() {
                                check_string(o, &format!("mounts.{i}.options.{j}"), false)?;
                            }
                        }
                        _ => {
                            return Err(type_error(
                                fv,
                                &format!("mounts.{i}.options"),
                                "[]string",
                                true,
                            ));
                        }
                    },
                    _ => {}
                }
            }
            Ok(())
        }
        _ => Err(type_error(mv, &format!("mounts.{i}"), "specs.Mount", false)),
    }
}

/// Encodes like Go's `json.Marshal`: compact, with `<`, `>`, `&`, U+2028 and
/// U+2029 escaped as `<`, `>`, `&`, ` `, ` `.
/// serde_json already escapes control characters the way Go 1.27 does
/// (`\b \f \n \r \t`, otherwise `\u00XX` in lower-case hex).
pub(crate) fn encode_go(v: &Value) -> Result<Vec<u8>, String> {
    let s = serde_json::to_string(v).map_err(|e| e.to_string())?;
    // These characters only occur inside string literals in JSON output,
    // so replacing them in the whole text is exact.
    let mut out = String::with_capacity(s.len() + s.len() / 8);
    for c in s.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    Ok(out.into_bytes())
}

/// `spec.Annotations` if it is an object (Go: non-nil map).
pub(crate) fn annotations(spec: &Value) -> Option<&Map<String, Value>> {
    spec.get("annotations").and_then(Value::as_object)
}

/// `v, ok := spec.Annotations[key]`. A JSON `null` value is `("", true)`,
/// as Go decodes it.
pub(crate) fn annotation<'a>(spec: &'a Value, key: &str) -> Option<&'a str> {
    match annotations(spec)?.get(key)? {
        Value::String(s) => Some(s),
        Value::Null => Some(""),
        _ => None,
    }
}

/// `spec.Annotations[key]`, with `""` for a missing key.
pub(crate) fn annotation_or_empty<'a>(spec: &'a Value, key: &str) -> &'a str {
    annotation(spec, key).unwrap_or("")
}

/// `spec.Annotations[key] = value`, creating the map if needed. An existing
/// key keeps its position; a new one is appended.
pub(crate) fn set_annotation(spec: &mut Value, key: &str, value: String) {
    let Value::Object(top) = spec else {
        return;
    };
    let entry = top
        .entry("annotations")
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(a) = entry {
        a.insert(key.to_owned(), Value::String(value));
    }
}

/// A string field of an object, with `""` for missing, `null` or (in
/// memory) a wrong type.
pub(crate) fn str_field<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `spec.Mounts` as a mutable array, if present.
pub(crate) fn mounts_mut(spec: &mut Value) -> Option<&mut Vec<Value>> {
    spec.get_mut("mounts").and_then(Value::as_array_mut)
}

/// `spec.Mounts`, if present.
pub(crate) fn mounts(spec: &Value) -> &[Value] {
    spec.get("mounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// `spec.Linux` if it is an object (Go: non-nil pointer).
pub(crate) fn linux(spec: &Value) -> Option<&Value> {
    spec.get("linux").filter(|l| l.is_object())
}

#[cfg(test)]
mod tests {

    // Found by fuzzing: serde_json's default float parser can be one ulp
    // off, so a rewritten config.json changed the number (needs the
    // float_roundtrip feature).
    #[test]
    fn floats_survive_decode_encode() {
        for text in [
            "9.999999999e+36",
            "0.1",
            "1.7976931348623157e308",
            "5e-324",
            "123456789.123456789",
        ] {
            let doc = format!("{{\"ociVersion\":\"1.0.0\",\"x\":{text}}}");
            let v = decode_spec(doc.as_bytes()).unwrap();
            let again = decode_spec(&encode_go(&v).unwrap()).unwrap();
            assert_eq!(again, v, "{text}");
            let want: f64 = text.parse().unwrap();
            assert_eq!(v["x"].as_f64().unwrap().to_bits(), want.to_bits(), "{text}");
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn go_escaping() {
        let v = json!({"x": "<a>&\u{2028}\u{2029}\u{1}\u{7f}\"\\/\t\n\r\u{8}\u{c} é\u{1f}"});
        let got = String::from_utf8(encode_go(&v).unwrap_or_default()).unwrap_or_default();
        // Byte-for-byte what Go 1.27's json.Marshal produces.
        assert_eq!(
            got,
            "{\"x\":\"\\u003ca\\u003e\\u0026\\u2028\\u2029\\u0001\u{7f}\\\"\\\\/\\t\\n\\r\\b\\f é\\u001f\"}"
        );
    }

    #[test]
    fn decode_type_errors_match_go() {
        for (input, want) in [
            (
                r#"{"annotations":{"a":1}}"#,
                "json: cannot unmarshal number into Go struct field Spec.annotations.a of type string",
            ),
            (
                r#"{"annotations":[]}"#,
                "json: cannot unmarshal array into Go struct field Spec.annotations of type map[string]string",
            ),
            (
                r#"{"mounts":{}}"#,
                "json: cannot unmarshal object into Go struct field Spec.mounts of type []specs.Mount",
            ),
            (
                r#"{"mounts":[1]}"#,
                "json: cannot unmarshal number into Spec.mounts.0 of type specs.Mount",
            ),
            (
                r#"{"mounts":[{"destination":1}]}"#,
                "json: cannot unmarshal number into Go struct field Spec.mounts.0.destination of type string",
            ),
            (
                r#"{"mounts":[{"options":[1]}]}"#,
                "json: cannot unmarshal number into Spec.mounts.0.options.0 of type string",
            ),
            (
                r#"{"mounts":[{"options":"x"}]}"#,
                "json: cannot unmarshal string into Go struct field Spec.mounts.0.options of type []string",
            ),
            (
                r#"{"linux":1}"#,
                "json: cannot unmarshal number into Go struct field Spec.linux of type specs.Linux",
            ),
            (
                r#"{"linux":{"cgroupsPath":true}}"#,
                "json: cannot unmarshal bool into Go struct field Spec.linux.cgroupsPath of type string",
            ),
            (
                "[]",
                "json: cannot unmarshal array into Go value of type specs.Spec",
            ),
            (
                "1",
                "json: cannot unmarshal number into Go value of type specs.Spec",
            ),
            ("", "unexpected end of JSON input"),
            ("{", "unexpected end of JSON input"),
        ] {
            assert_eq!(
                decode_spec(input.as_bytes()),
                Err(want.to_owned()),
                "{input}"
            );
        }
    }

    #[test]
    fn decode_accepts_what_go_accepts() {
        assert_eq!(decode_spec(b"null"), Ok(json!({})));
        let v = decode_spec(br#"{"annotations":{"a":null},"mounts":[null]}"#).unwrap_or_default();
        assert_eq!(annotation(&v, "a"), Some(""));
        let v = decode_spec(b"{\"annotations\":{\"a\":\"\xff\"}}").unwrap_or_default();
        assert_eq!(annotation(&v, "a"), Some("\u{FFFD}"));
    }
}
