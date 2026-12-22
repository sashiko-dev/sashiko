// Copyright 2026 The Sashiko Authors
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

use anyhow::Result;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The XDG data directory, where anything Sashiko keeps between runs lives:
/// the installed prompt bundle, and the response cache for a review with no
/// database beside it.
pub fn data_home() -> Result<PathBuf> {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(data_home));
    }

    if let Some(home) = std::env::var_os("HOME") {
        return Ok(Path::new(&home).join(".local/share"));
    }

    Ok(std::env::current_dir()?.join(".local/share"))
}

static KEY_REGEX: OnceLock<Regex> = OnceLock::new();
static URL_CRED_REGEX: OnceLock<Regex> = OnceLock::new();
static URL_USER_CRED_REGEX: OnceLock<Regex> = OnceLock::new();

/// Returns the longest prefix of `input` that is valid UTF-8 and no longer
/// than `max_bytes` bytes.
///
/// This is useful when text must fit a byte-limited preview. Direct string
/// slicing can panic when the byte limit falls inside a multi-byte character.
pub fn utf8_prefix(input: &str, max_bytes: usize) -> &str {
    let mut end = input.len().min(max_bytes);
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Redacts sensitive information from a string.
///
/// Specifically targets:
/// - API keys in query parameters (e.g., `key=AIza...`)
/// - Credentials in URLs (e.g., `https://user:pass@host` or `https://token@host`)
pub fn redact_secret(s: &str) -> String {
    let key_re =
        KEY_REGEX.get_or_init(|| Regex::new(r"(?i)(key|token|secret)=([a-zA-Z0-9_\-]+)").unwrap());

    let url_cred_re =
        URL_CRED_REGEX.get_or_init(|| Regex::new(r"://([^/:\s@]*):([^/\s@]*)@").unwrap());
    let url_user_cred_re =
        URL_USER_CRED_REGEX.get_or_init(|| Regex::new(r"(?i)(https?://)([^/:\s@]+)@").unwrap());

    let redacted_params = key_re.replace_all(s, "$1=[REDACTED]");
    let redacted_url = url_cred_re.replace_all(&redacted_params, "://[REDACTED]:[REDACTED]@");
    let redacted_user_url = url_user_cred_re.replace_all(&redacted_url, "${1}[REDACTED]@");

    redacted_user_url.to_string()
}

/// Cleans a JSON string by escaping unescaped control characters inside string literals.
///
/// This is particularly useful for parsing LLM-generated JSON, which sometimes
/// contains literal newlines or tabs inside string values instead of the
/// correct escape sequences (`\n`, `\t`, etc.).
pub fn clean_json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escape = false;

    for c in input.chars() {
        if in_string {
            if escape {
                out.push('\\');
                out.push(c);
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                out.push(c);
                in_string = false;
            } else if c == '\n' {
                out.push_str("\\n");
            } else if c == '\r' {
                out.push_str("\\r");
            } else if c == '\t' {
                out.push_str("\\t");
            } else if c < '\x20' {
                use std::fmt::Write;
                write!(&mut out, "\\u{:04x}", c as u32).unwrap();
            } else {
                out.push(c);
            }
        } else {
            if c == '"' {
                in_string = true;
            }
            out.push(c);
        }
    }

    // If the string ended while still in an escape sequence
    if escape {
        out.push('\\');
    }

    out
}

/// Best-effort single-pass repair for common LLM JSON malformations that
/// strict parsing rejects: unescaped double quotes inside string values and
/// trailing commas before `}` or `]`.
///
/// A quote inside a string terminates it only when the next non-whitespace
/// character is structurally valid at that position. In JSON a colon can only
/// follow an object key, so in a value string a colon-preceded quote is content
/// (prose embedding key-colon pairs), while a comma or a closing brace or
/// bracket ends the string. Tracking a small Object/Array stack with an
/// expecting-key flag makes the rule local to each string, so several derailed
/// strings in one document all repair, and a trailing comma before a
/// derailed value string does not derail the scan. Callers re-parse the
/// repaired text with a strict parser, so an unrepaired or still-broken output
/// surfaces the original error instead of being silently misread.
pub fn repair_json(input: &str) -> String {
    repair_json_with_map(input).0
}

/// One repair pass over `input`, returning the repaired text and a map from
/// each repaired char back to its index in `input` (inserted escape
/// backslashes map to the quote they escape), so callers can translate a
/// position in the repaired text back onto the original.
pub(crate) fn repair_json_with_map(input: &str) -> (String, Vec<usize>) {
    enum Ctx {
        Object { expecting_key: bool },
        Array,
    }

    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut map = Vec::with_capacity(chars.len());
    let mut stack: Vec<Ctx> = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    // Whether the currently open string sits in object-key position.
    let mut string_is_key = false;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if escape {
                out.push('\\');
                out.push(c);
                map.push(i);
                map.push(i);
                escape = false;
            } else if c == '\\' {
                // The backslash is emitted together with the char it escapes.
                escape = true;
            } else if c == '"' {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let terminates = match (string_is_key, chars.get(j)) {
                    (_, None) => true,
                    (true, Some(':')) => true,
                    (false, Some(',') | Some('}') | Some(']')) => true,
                    (true, Some(',') | Some('}') | Some(']')) => true,
                    // A colon can only follow an object key, so in a value
                    // string a colon-preceded quote is content.
                    (false, Some(':')) => false,
                    _ => false,
                };
                if terminates {
                    in_string = false;
                    out.push(c);
                    map.push(i);
                } else {
                    out.push_str("\\\"");
                    map.push(i);
                    map.push(i);
                }
            } else {
                out.push(c);
                map.push(i);
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    string_is_key = matches!(
                        stack.last(),
                        Some(Ctx::Object {
                            expecting_key: true
                        })
                    );
                    out.push(c);
                    map.push(i);
                }
                '{' => {
                    stack.push(Ctx::Object {
                        expecting_key: true,
                    });
                    out.push(c);
                    map.push(i);
                }
                '[' => {
                    stack.push(Ctx::Array);
                    out.push(c);
                    map.push(i);
                }
                '}' | ']' => {
                    stack.pop();
                    if let Some(Ctx::Object { expecting_key }) = stack.last_mut() {
                        *expecting_key = false;
                    }
                    out.push(c);
                    map.push(i);
                }
                ':' => {
                    if let Some(Ctx::Object { expecting_key }) = stack.last_mut() {
                        *expecting_key = false;
                    }
                    out.push(c);
                    map.push(i);
                }
                ',' => {
                    let mut j = i + 1;
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    // Strict JSON forbids a comma directly before } or ].
                    if matches!(chars.get(j), Some('}') | Some(']')) {
                        // Drop the comma: nothing is emitted or mapped.
                    } else {
                        out.push(c);
                        map.push(i);
                        if let Some(Ctx::Object { expecting_key }) = stack.last_mut() {
                            *expecting_key = true;
                        }
                    }
                }
                _ => {
                    out.push(c);
                    map.push(i);
                }
            }
        }
        i += 1;
    }
    if escape {
        out.push('\\');
        map.push(chars.len());
    }
    (out, map)
}

/// Returns true when any object in `input` repeats a key. `input` is expected
/// to parse; the check fails repaired candidates closed, because parsing
/// through serde_json::Value would otherwise collapse the duplicate under
/// last-key-wins and a string-breakout repair could overwrite an earlier
/// field (security_sensitivity, say) with a quoted snippet. Keys are compared
/// decoded, so equivalent escape spellings (`\u0070` vs `p`, `a\/b` vs `a/b`)
/// collide, and an undecodable key fails closed.
pub fn json_has_duplicate_keys(input: &str) -> bool {
    struct Frame {
        is_object: bool,
        expecting_key: bool,
        keys: std::collections::HashSet<String>,
    }

    let chars: Vec<char> = input.chars().collect();
    let mut stack: Vec<Frame> = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    let mut buf = String::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if escape {
                buf.push('\\');
                buf.push(c);
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
                if let Some(f) = stack.last_mut()
                    && f.is_object
                    && f.expecting_key
                {
                    // Decode the raw escaped slice so equivalent spellings
                    // collide; an invalid escape fails closed.
                    match serde_json::from_str::<String>(&format!("\"{buf}\"")) {
                        Ok(key) => {
                            if !f.keys.insert(key) {
                                return true;
                            }
                        }
                        Err(_) => return true,
                    }
                }
                buf.clear();
            } else {
                buf.push(c);
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    buf.clear();
                }
                '{' => stack.push(Frame {
                    is_object: true,
                    expecting_key: true,
                    keys: std::collections::HashSet::new(),
                }),
                '[' => stack.push(Frame {
                    is_object: false,
                    expecting_key: false,
                    keys: std::collections::HashSet::new(),
                }),
                '}' | ']' => {
                    stack.pop();
                    if let Some(f) = stack.last_mut() {
                        f.expecting_key = false;
                    }
                }
                ':' => {
                    if let Some(f) = stack.last_mut() {
                        f.expecting_key = false;
                    }
                }
                ',' => {
                    if let Some(f) = stack.last_mut()
                        && f.is_object
                    {
                        f.expecting_key = true;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_utf8_prefix_preserves_character_boundaries() {
        assert_eq!(utf8_prefix("plain text", 5), "plain");
        assert_eq!(utf8_prefix("abc🙂def", 7), "abc🙂");
        assert_eq!(utf8_prefix("abc🙂def", 6), "abc");
        assert_eq!(utf8_prefix("🙂", 0), "");
        assert_eq!(utf8_prefix("short", 100), "short");
    }

    #[test]
    fn test_repair_json_is_identity_on_valid_json() {
        let valid = r#"{"a": "x \"y\" z", "b": [1, 2], "c": {"d": true}}"#;
        assert_eq!(repair_json(valid), valid);
    }

    #[test]
    fn test_repair_json_escapes_unescaped_inner_quotes() {
        let broken = r#"{"description": "the flag turns "on" by default", "n": 3}"#;
        let repaired = repair_json(broken);
        let parsed: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["description"], "the flag turns \"on\" by default");
        assert_eq!(parsed["n"], 3);
    }

    #[test]
    fn test_repair_json_keeps_fields_after_an_embedded_key_colon() {
        // The colon-preceded quote after "b" is content, but the
        // comma-preceded quote after 1 terminates the derailed value, so the
        // later field survives instead of being swallowed into it.
        let broken = r#"{"a": "flag "b": 1", "n": 3}"#;
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["a"], "flag \"b\": 1");
        assert_eq!(parsed["n"], 3);
    }

    #[test]
    fn test_repair_json_keeps_later_keys_after_a_derailed_string() {
        // The derailed string closes at the inner }, and the outer "c" key
        // must terminate normally instead of being escaped as content.
        let broken = r#"{"o": {"a": "flag "b": 1"}, "c": 2}"#;
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["o"]["a"], "flag \"b\": 1");
        assert_eq!(parsed["c"], 2);
    }

    #[test]
    fn test_repair_json_handles_several_derailed_strings() {
        // The expecting-key rule is local to each string, so a second value
        // string with an embedded key-colon pair repairs too.
        let broken = r#"{"a": "x "y": 1", "b": "p "q": 2"}"#;
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["a"], "x \"y\": 1");
        assert_eq!(parsed["b"], "p \"q\": 2");
    }

    #[test]
    fn test_repair_json_handles_trailing_comma_before_a_derailed_string() {
        let broken = "{\"a\": [1,], \"b\": \"x \"y\": 1\"}";
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["a"], serde_json::json!([1]));
        assert_eq!(parsed["b"], "x \"y\": 1");
    }

    #[test]
    fn test_repair_json_drops_trailing_commas() {
        let broken = "{\n  \"a\": [1, 2,],\n  \"b\": \"x\",\n}\n";
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["a"], serde_json::json!([1, 2]));
        assert_eq!(parsed["b"], "x");
    }

    #[test]
    fn test_repair_json_terminates_list_elements() {
        let broken = r#"{"a": ["one", "two"], "c": [3,]}"#;
        let parsed: serde_json::Value = serde_json::from_str(&repair_json(broken)).unwrap();
        assert_eq!(parsed["a"], serde_json::json!(["one", "two"]));
        assert_eq!(parsed["c"], serde_json::json!([3]));
    }

    #[test]
    fn test_repair_json_keeps_raw_control_characters_for_the_cleaner() {
        // An earlier string carries a raw newline and a later one an
        // embedded colon-preceded quote: the repair must escape the quote
        // and leave the control character raw, so clean_json_string (whose
        // string tracking the repair just normalized) escapes it afterwards.
        let broken = "{\"note\": \"line1\nline2\", \"a\": \"flag \"b\": 1\"}";
        let repaired = repair_json(broken);
        assert!(
            repaired.contains('\n'),
            "raw newline must survive: {repaired:?}"
        );
        let cleaned = clean_json_string(&repaired);
        let parsed: serde_json::Value = serde_json::from_str(&cleaned).unwrap();
        assert_eq!(parsed["note"], "line1\nline2");
        assert_eq!(parsed["a"], "flag \"b\": 1");
    }

    #[test]
    fn test_json_has_duplicate_keys() {
        assert!(json_has_duplicate_keys(
            r#"{"a": 1, "b": {"a": 2, "a": 3}}"#
        ));
        assert!(json_has_duplicate_keys(r#"{"a": 1, "a": 2}"#));
        assert!(!json_has_duplicate_keys(
            r#"{"a": 1, "b": {"a": 2}, "c": ["a", {"a": 1, "b": 2}]}"#
        ));
    }

    #[test]
    fn test_redact_gemini_key() {
        let url = "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5-pro:generateContent?key=AIzaSyD-12345";
        let redacted = redact_secret(url);
        assert_eq!(
            redacted,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5-pro:generateContent?key=[REDACTED]"
        );
    }

    #[test]
    fn test_redact_git_credentials() {
        let url = "https://user:password123@github.com/torvalds/linux.git";
        let redacted = redact_secret(url);
        assert_eq!(
            redacted,
            "https://[REDACTED]:[REDACTED]@github.com/torvalds/linux.git"
        );

        let token_url = "https://ghp_secretToken123@github.com/sashiko-dev/sashiko.git";
        assert_eq!(
            redact_secret(token_url),
            "https://[REDACTED]@github.com/sashiko-dev/sashiko.git"
        );

        let empty_pass_url = "https://token_only:@github.com/sashiko-dev/sashiko.git";
        assert_eq!(
            redact_secret(empty_pass_url),
            "https://[REDACTED]:[REDACTED]@github.com/sashiko-dev/sashiko.git"
        );

        let ssh_url = "ssh://git@github.com/torvalds/linux.git";
        assert_eq!(redact_secret(ssh_url), ssh_url);
    }

    #[test]
    fn test_redact_mixed() {
        let s = "Error connecting to https://user:pass@host/api?key=secret_value";
        let redacted = redact_secret(s);
        assert_eq!(
            redacted,
            "Error connecting to https://[REDACTED]:[REDACTED]@host/api?key=[REDACTED]"
        );
    }

    #[test]
    fn test_no_secrets() {
        let s = "https://github.com/torvalds/linux.git";
        let redacted = redact_secret(s);
        assert_eq!(redacted, s);
    }

    #[test]
    fn test_clean_json_string() {
        let valid = r#"{"name": "test", "value": "a\nb"}"#;
        assert_eq!(clean_json_string(valid), valid);

        let invalid = "{\"name\": \"test\", \"value\": \"a\nb\"}";
        let fixed = r#"{"name": "test", "value": "a\nb"}"#;
        assert_eq!(clean_json_string(invalid), fixed);

        let invalid_tab = "{\"key\": \"val\tue\"}";
        let fixed_tab = r#"{"key": "val\tue"}"#;
        assert_eq!(clean_json_string(invalid_tab), fixed_tab);

        let structural = "{\n  \"key\": \"value\"\n}";
        assert_eq!(clean_json_string(structural), structural);
    }
}
