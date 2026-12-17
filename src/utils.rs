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

/// Parse a whole model response without extracting examples from prose.
/// Keep provider checks and stage validation on the same JSON syntax.
pub(crate) fn parse_json_response<T: serde::de::DeserializeOwned>(
    text: &str,
) -> serde_json::Result<T> {
    let unfenced = strip_leading_json_fence(text);
    let cleaned = clean_json_string(unfenced);
    match serde_json::from_str(&cleaned) {
        Err(err) if cleaned != unfenced => serde_json::from_str(unfenced).map_err(|_| err),
        result => result,
    }
}

/// Unwrap a single leading Markdown fence around a JSON response. Leave
/// unfenced text and incomplete blocks for the caller's normal validation.
fn strip_leading_json_fence(text: &str) -> &str {
    let Some(body) = text
        .trim_start()
        .strip_prefix("```")
        .and_then(|rest| rest.split_once('\n').map(|(_, body)| body))
    else {
        return text;
    };
    match body.trim_end().strip_suffix("```") {
        Some(inner) => inner.trim_end(),
        None => text,
    }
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
