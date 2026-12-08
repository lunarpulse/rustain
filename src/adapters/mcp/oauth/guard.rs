//! Reflected-bearer rejection (ADR-23-11-01 follow-on and third-pass R2 Highs).
//!
//! Every response to an authenticated request — tool results and every
//! `tools/list` — is inspected against the exact bearer sent on *that* request,
//! over the whole bounded value (text, structured content, keys and values,
//! resource fields and decoded attachment bytes). A hit, or a value too large or
//! deep to inspect completely, rejects the entire response: nothing is cached,
//! projected, logged, persisted or delivered. Literal reflection only; a
//! recipient that deliberately re-encodes the credential is out of scope.

use base64::Engine as _;
use serde_json::Value;

use super::{Refusal, Secret};

const MAX_NODES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_BYTES: usize = 4 * 1024 * 1024;

struct Scan<'a> {
    needle: &'a [u8],
    nodes: usize,
    bytes: usize,
}

impl Scan<'_> {
    fn text_hits(&mut self, text: &str) -> Result<bool, Refusal> {
        self.bytes += text.len();
        if self.bytes > MAX_BYTES {
            return Err(Refusal::Reflected);
        }
        if contains(text.as_bytes(), self.needle) {
            return Ok(true);
        }
        // Attachment payloads arrive as base64 text: inspect the decoded bytes too.
        if text.len() >= 2 {
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            for engine in [
                &base64::engine::general_purpose::STANDARD,
                &base64::engine::general_purpose::STANDARD_NO_PAD,
                &base64::engine::general_purpose::URL_SAFE,
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            ] {
                if let Ok(decoded) = engine.decode(compact.as_bytes()) {
                    self.bytes += decoded.len();
                    if self.bytes > MAX_BYTES {
                        return Err(Refusal::Reflected);
                    }
                    if contains(&decoded, self.needle) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn walk(&mut self, value: &Value, depth: usize) -> Result<bool, Refusal> {
        self.nodes += 1;
        if self.nodes > MAX_NODES || depth > MAX_DEPTH {
            return Err(Refusal::Reflected);
        }
        match value {
            Value::String(text) => self.text_hits(text),
            Value::Array(items) => {
                for item in items {
                    if self.walk(item, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Object(map) => {
                for (key, item) in map {
                    if self.text_hits(key)? || self.walk(item, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            // A number can equal a numeric bearer: inspect its serialized form.
            Value::Number(number) => self.text_hits(&number.to_string()),
            Value::Bool(flag) => self.text_hits(if *flag { "true" } else { "false" }),
            Value::Null => self.text_hits("null"),
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// `Ok(())` only when `value` provably does not contain `bearer`.
pub(crate) fn require_clean(value: &Value, bearer: &Secret) -> Result<(), Refusal> {
    let mut scan = Scan {
        needle: bearer.expose().as_bytes(),
        nodes: 0,
        bytes: 0,
    };
    if scan.walk(value, 0)? {
        Err(Refusal::Reflected)
    } else {
        Ok(())
    }
}

/// Inspect any serializable response (a whole `tools/list` or one call result).
pub(crate) fn require_clean_response<T: serde::Serialize>(
    response: &T,
    bearer: &Secret,
) -> Result<(), Refusal> {
    let value = serde_json::to_value(response).map_err(|_| Refusal::Reflected)?;
    require_clean(&value, bearer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bearer() -> Secret {
        Secret::new("tok-ABCDEF123456".into())
    }

    #[test]
    fn literal_reflection_in_text_keys_nested_values_and_attachments_is_found() {
        let b = bearer();
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(b"prefix tok-ABCDEF123456 suffix");
        for hit in [
            json!({"content": [{"type": "text", "text": "echo tok-ABCDEF123456"}]}),
            json!({"structured": {"nested": [{"deep": "x tok-ABCDEF123456 y"}]}}),
            json!({"tok-ABCDEF123456": 1}),
            json!({"content": [{"type": "image", "data": encoded, "mimeType": "image/png"}]}),
            json!({"tools": [{"name": "t", "description": "see tok-ABCDEF123456",
                              "inputSchema": {"properties": {"tok-ABCDEF123456": {}}}}]}),
        ] {
            assert_eq!(require_clean(&hit, &b), Err(Refusal::Reflected), "{hit}");
        }
        // Literal scalars and unpadded 1-2 byte attachments.
        for (literal, value) in [
            ("true", json!({"default": true})),
            ("null", json!({"default": null})),
            ("4242", json!({"default": 4242})),
        ] {
            assert_eq!(
                require_clean(&value, &Secret::new(literal.into())),
                Err(Refusal::Reflected),
                "{literal}"
            );
        }
        let short = base64::engine::general_purpose::STANDARD_NO_PAD.encode(b"ab");
        assert_eq!(
            require_clean(&json!({"data": short}), &Secret::new("ab".into())),
            Err(Refusal::Reflected)
        );
        let clean = json!({"content": [{"type": "text", "text": "hello"}], "n": 3});
        assert_eq!(require_clean(&clean, &b), Ok(()));
    }

    #[test]
    fn a_value_too_deep_or_too_large_to_inspect_is_rejected_whole() {
        let b = bearer();
        let mut deep = json!("x");
        for _ in 0..(MAX_DEPTH + 2) {
            deep = json!([deep]);
        }
        assert_eq!(require_clean(&deep, &b), Err(Refusal::Reflected));
        let big = json!({"t": "a".repeat(MAX_BYTES + 1)});
        assert_eq!(require_clean(&big, &b), Err(Refusal::Reflected));
    }
}
