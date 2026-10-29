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

//! Output formats, schema validation, and feedback formatting for workflow stages.

use serde::de::DeserializeOwned;
use serde_json::Value;

/// Validation function for strongly-typed JSON outputs against current workflow state.
pub type JsonValidator<S, T> = Box<dyn Fn(&T, &S) -> Result<(), String> + Send + Sync>;

/// Validation function for plaintext outputs against current workflow state.
pub type TextValidator<S> = Box<dyn Fn(&str, &S) -> Result<(), String> + Send + Sync>;

/// Formatter function for generating retry prompt feedback from raw invalid output.
pub type FeedbackFormatter = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Defines the expected output format of a stage, its parsing logic, and validation rules.
pub enum OutputFormat<S, T> {
    /// Strongly-typed JSON output.
    Json {
        schema: Option<Value>,
        validator: Option<JsonValidator<S, T>>,
        feedback_formatter: Option<FeedbackFormatter>,
    },
    /// Plaintext output validated by a custom function.
    Text {
        validator: TextValidator<S>,
        feedback_formatter: FeedbackFormatter,
    },
}

impl<S, T> OutputFormat<S, T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Creates a typed JSON output specification.
    pub fn json() -> Self {
        Self::Json {
            schema: None,
            validator: None,
            feedback_formatter: None,
        }
    }

    /// Creates a typed JSON output specification with a given JSON schema.
    pub fn json_with_schema(schema: Value) -> Self {
        Self::Json {
            schema: Some(schema),
            validator: None,
            feedback_formatter: None,
        }
    }

    /// Attaches a custom semantic validation predicate to the parsed JSON.
    pub fn with_validator<F>(mut self, validator_fn: F) -> Self
    where
        F: Fn(&T, &S) -> Result<(), String> + Send + Sync + 'static,
    {
        if let Self::Json {
            ref mut validator, ..
        } = self
        {
            *validator = Some(Box::new(validator_fn));
        }
        self
    }

    /// Attaches a custom feedback formatter when validation fails.
    pub fn with_feedback_formatter<F>(mut self, formatter: F) -> Self
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        if let Self::Json {
            ref mut feedback_formatter,
            ..
        } = self
        {
            *feedback_formatter = Some(Box::new(formatter));
        }
        self
    }
}

impl<S> OutputFormat<S, String> {
    /// Creates a plaintext output format with custom validation and feedback.
    pub fn text_with_validator<V, F>(validator: V, feedback_formatter: F) -> Self
    where
        V: Fn(&str, &S) -> Result<(), String> + Send + Sync + 'static,
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        Self::Text {
            validator: Box::new(validator),
            feedback_formatter: Box::new(feedback_formatter),
        }
    }

    /// Creates a plaintext output format that accepts any text.
    pub fn text() -> Self {
        Self::Text {
            validator: Box::new(|_, _| Ok(())),
            feedback_formatter: Box::new(|v| {
                format!(
                    "Previous attempt was rejected: {}. Please correct your output format.",
                    v
                )
            }),
        }
    }
}

impl<S, T> OutputFormat<S, T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Returns the optional JSON schema to provide to the model in `response_format`.
    pub fn schema(&self) -> Option<&Value> {
        match self {
            Self::Json { schema, .. } => schema.as_ref(),
            Self::Text { .. } => None,
        }
    }

    /// Formats feedback for the LLM when output fails validation.
    pub fn format_feedback(&self, violation: &str) -> String {
        match self {
            Self::Json {
                feedback_formatter: Some(f),
                ..
            } => f(violation),
            Self::Text {
                feedback_formatter, ..
            } => feedback_formatter(violation),
            _ => format!(
                "Previous attempt was rejected: {}. Please correct your output format.",
                violation
            ),
        }
    }

    /// Validates raw model output text and parses it into `T`.
    pub fn validate(&self, raw_text: &str, state: &S) -> Result<T, String> {
        self.validate_with_recitation_fallback(raw_text, state, false)
    }

    /// Validates raw model output text and parses it into `T`, bypassing custom
    /// text formatting validators (such as verbatim diff-quoting checks) when
    /// free-form recitation fallback is active.
    pub fn validate_with_recitation_fallback(
        &self,
        raw_text: &str,
        state: &S,
        recitation_fallback_active: bool,
    ) -> Result<T, String> {
        match self {
            Self::Json { validator, .. } => {
                let parsed = parse_json_from_text::<T>(raw_text)?;
                if let Some(v) = validator {
                    v(&parsed, state)?;
                }
                Ok(parsed)
            }
            Self::Text { validator, .. } => {
                if recitation_fallback_active {
                    if raw_text.trim().is_empty() {
                        return Err("The output must not be empty.".to_string());
                    }
                } else {
                    validator(raw_text, state)?;
                }
                // Safe cast since Self::Text is only constructed when T = String
                let boxed_any: Box<dyn std::any::Any> = Box::new(raw_text.to_string());
                match boxed_any.downcast::<T>() {
                    Ok(val) => Ok(*val),
                    Err(_) => Err("Failed to downcast text output".to_string()),
                }
            }
        }
    }
}

/// Parses JSON from text with fallback extraction of embedded JSON objects.
pub fn parse_json_from_text<T: DeserializeOwned>(raw_text: &str) -> Result<T, String> {
    let unfenced = strip_leading_json_fence(raw_text);
    let cleaned = crate::utils::clean_json_string(unfenced);
    let primary_err = match serde_json::from_str::<T>(&cleaned) {
        Ok(val) => return Ok(val),
        Err(e) => e,
    };
    if let Ok(val) = serde_json::from_str::<T>(unfenced) {
        return Ok(val);
    }

    // Last resort on the whole unfenced payload, before any brace scanning:
    // repair common LLM malformations (unescaped inner quotes, trailing
    // commas) and re-parse strictly. Running this before find_json_candidates
    // keeps an unfenced outer object from being skipped in favor of a nested
    // brace object that matches a permissive schema, and repairs fenced or
    // prose-wrapped payloads whose odd unescaped quotes hide the outer
    // object from the brace scanner. The repair runs on the raw unfenced
    // text and control-character escaping runs on the repaired output:
    // clean_json_string tracks string state by quote count, so an odd
    // unescaped quote would flip it and turn the structural newlines
    // between fields into literal \\n sequences outside strings, which no
    // repair recovers. A repaired candidate with duplicate object keys is
    // rejected, so a string-breakout repair cannot overwrite an earlier
    // field under last-key-wins when T itself is an untyped Value.
    let repaired = crate::utils::clean_json_string(&crate::utils::repair_json(unfenced));
    if repaired != cleaned
        && !crate::utils::json_has_duplicate_keys(&repaired)
        && let Ok(val) = serde_json::from_str::<T>(&repaired)
    {
        return Ok(val);
    }

    // Try finding JSON objects in text (e.g. within ```json ``` blocks or braces)
    let candidates = find_json_candidates(raw_text);
    for cand in candidates.into_iter().rev() {
        if let Ok(val) = serde_json::from_value::<T>(cand) {
            return Ok(val);
        }
    }

    Err(format!(
        "Failed to parse JSON from output ({primary_err}): {}",
        crate::utils::utf8_prefix(raw_text, 200)
    ))
}

/// Removes a leading ```json (or bare ```) fence and its closing marker.
/// Models sometimes wrap the whole payload in a code fence despite being
/// asked for raw JSON, and a fenced non-object payload is invisible to the
/// balanced-brace fallback below.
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

/// How many full-tail repairs find_json_candidates may run. A bounded
/// brace extraction is tried at every `{` first; only a failed scan falls
/// back to repairing the remaining tail, and this cap keeps prose with many
/// braces from triggering quadratic work on the async runtime.
const MAX_TAIL_REPAIRS: usize = 8;

fn find_json_candidates(text: &str) -> Vec<Value> {
    let mut candidates = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut tail_repairs = 0;

    while i < chars.len() {
        if chars[i] == '{' {
            // Bounded extraction first: scan for the matching brace on the
            // raw text and parse just that slice, repairing the slice only
            // when the strict parse fails.
            let end = find_matching_brace(&chars, i);
            if let Some((v, next)) = end.and_then(|e| brace_candidate_at(&chars, i, e)) {
                candidates.push(v);
                i = next;
                continue;
            }
            // Only a failed brace scan - an odd number of unescaped inner
            // quotes leaves the scanner's string state inverted at the
            // closing brace - enters the bounded tail repair. A matched
            // brace whose parse or duplicate-key check rejected it is prose
            // or a broken block, and must not burn the repair budget.
            if end.is_none() && tail_repairs < MAX_TAIL_REPAIRS {
                tail_repairs += 1;
                let tail: String = chars[i..].iter().collect();
                let (repaired, map) = crate::utils::repair_json_with_map(&tail);
                let rchars: Vec<char> = repaired.chars().collect();
                if let Some((v, end)) = parse_brace_object(&rchars, 0) {
                    candidates.push(v);
                    // map translates repaired indices back into the tail, so
                    // the cursor needs the tail base added; parse_brace_object
                    // returns one past the closing brace, so translate the
                    // brace itself and resume just after it.
                    i = map.get(end - 1).copied().map_or(i + 1, |raw| i + raw + 1);
                    continue;
                }
            }
        }
        i += 1;
    }
    candidates
}

/// Strictly parses the JSON object that starts at `chars[start]` without
/// repairing: the balanced-brace scan plus a strict parse of the cleaned
/// slice. Returns the value and the index just past the closing brace.
/// Duplicate object keys in either reading reject the candidate, so a
/// string-breakout repair fails closed instead of overwriting an earlier
/// field under last-key-wins.
fn parse_brace_object(chars: &[char], start: usize) -> Option<(Value, usize)> {
    let end = find_matching_brace(chars, start)?;
    let candidate: String = chars[start..=end].iter().collect();
    let clean_candidate = crate::utils::clean_json_string(&candidate);
    if crate::utils::json_has_duplicate_keys(&clean_candidate)
        || crate::utils::json_has_duplicate_keys(&candidate)
    {
        return None;
    }
    let v = serde_json::from_str::<Value>(&clean_candidate)
        .or_else(|_| serde_json::from_str::<Value>(&candidate))
        .ok()?;
    Some((v, end + 1))
}

/// Parses the JSON object spanning `chars[start..=end]`, repairing the
/// extracted slice when the strict parse fails. A repaired reading is
/// accepted only when it strictly parses and contains no duplicate object
/// keys, so a string-breakout repair fails closed instead of overwriting an
/// earlier field under last-key-wins.
fn brace_candidate_at(chars: &[char], start: usize, end: usize) -> Option<(Value, usize)> {
    if let Some((v, next)) = parse_brace_object(chars, start) {
        return Some((v, next));
    }
    let candidate: String = chars[start..=end].iter().collect();
    let repaired = crate::utils::clean_json_string(&crate::utils::repair_json(&candidate));
    if crate::utils::json_has_duplicate_keys(&repaired) {
        return None;
    }
    let v = serde_json::from_str::<Value>(&repaired).ok()?;
    Some((v, end + 1))
}

fn find_matching_brace(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut in_string = false;
    let mut escape = false;

    for (i, c) in chars.iter().enumerate().skip(start) {
        if in_string {
            if escape {
                escape = false;
            } else if *c == '\\' {
                escape = true;
            } else if *c == '"' {
                // Same lookahead as the repair pass: a quote closes the
                // string only when a structural token follows it, so an
                // unescaped inner quote followed by prose stays content
                // and an odd quote count cannot invert the string state at
                // the closing brace.
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let terminates = matches!(
                    chars.get(j),
                    None | Some('}') | Some(']') | Some(',') | Some(':')
                );
                if terminates {
                    in_string = false;
                }
            }
        } else if *c == '"' {
            in_string = true;
        } else if *c == '{' {
            depth += 1;
        } else if *c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize, Debug, PartialEq)]
    struct DummyOutput {
        name: String,
        count: u32,
    }

    #[test]
    fn test_parse_recovers_unescaped_inner_quotes() {
        let raw = r#"{"name": "the driver sets "on" mode", "count": 3}"#;
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(
            out,
            DummyOutput {
                name: "the driver sets \"on\" mode".to_string(),
                count: 3,
            }
        );
    }

    #[test]
    fn test_parse_recovers_trailing_commas() {
        let raw = "{\n  \"name\": \"x\",\n  \"count\": 3,\n}\n";
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(
            out,
            DummyOutput {
                name: "x".to_string(),
                count: 3,
            }
        );
    }

    #[test]
    fn test_parse_repairs_quotes_before_escaping_control_characters() {
        // One unescaped quote inside the value is an odd count: escaping
        // control characters first would flip the string state for the rest
        // of the payload and turn the structural newlines between fields
        // into literal \n sequences outside strings, which no repair
        // recovers. Repairing the quotes first keeps every field intact.
        let raw = "{\n  \"name\": \"a \"b c d\",\n  \"count\": 7\n}";
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(
            out,
            DummyOutput {
                name: "a \"b c d".to_string(),
                count: 7,
            }
        );
    }

    #[test]
    fn test_parse_repairs_candidate_embedded_in_prose() {
        let raw = r#"Verdict below.\n{"name": "handles "x" input", "count": 1}\nDone."#;
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(
            out,
            DummyOutput {
                name: "handles \"x\" input".to_string(),
                count: 1,
            }
        );
    }

    #[test]
    fn test_parse_repairs_fenced_output_with_odd_inner_quotes() {
        // The fence is stripped first and the whole-payload repair runs
        // before the brace scan, so the odd unescaped quote cannot hide the
        // object from every fallback.
        let raw = "```json\n{\"name\": \"a \"b c\", \"count\": 7}\n```";
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(out.name, "a \"b c");
        assert_eq!(out.count, 7);
    }

    #[test]
    fn test_parse_repairs_unfenced_object_before_nested_braces() {
        // The outer object carries the odd quote; repairing the whole
        // unfenced payload first keeps the nested object from matching the
        // schema before the outer object is repaired.
        let raw = r#"{"name": "a "b c", "extra": {"name": "nested", "count": 1}, "count": 5}"#;
        let out: DummyOutput = parse_json_from_text(raw).unwrap();
        assert_eq!(out.name, "a \"b c");
        assert_eq!(out.count, 5);
    }

    #[test]
    fn test_json_output_format_valid() {
        let fmt = OutputFormat::<(), DummyOutput>::json();
        let raw = r#"{"name": "test", "count": 10}"#;
        let res = fmt.validate(raw, &()).unwrap();
        assert_eq!(
            res,
            DummyOutput {
                name: "test".to_string(),
                count: 10
            }
        );
    }

    #[test]
    fn test_json_output_format_with_validator_rejection() {
        let fmt = OutputFormat::<(), DummyOutput>::json().with_validator(|out, _| {
            if out.count < 5 {
                Err("count must be >= 5".to_string())
            } else {
                Ok(())
            }
        });

        let raw = r#"{"name": "test", "count": 2}"#;
        let err = fmt.validate(raw, &()).unwrap_err();
        assert_eq!(err, "count must be >= 5");
    }

    #[test]
    fn test_json_output_format_markdown_wrapped() {
        let fmt = OutputFormat::<(), DummyOutput>::json();
        let raw = "Here is the result:\n```json\n{\"name\": \"wrapped\", \"count\": 7}\n```";
        let res = fmt.validate(raw, &()).unwrap();
        assert_eq!(
            res,
            DummyOutput {
                name: "wrapped".to_string(),
                count: 7
            }
        );
    }

    #[test]
    fn test_parse_json_from_text_strips_json_fence() {
        let raw = "```json\n{\"name\": \"fenced\", \"count\": 3}\n```\n";
        let res = parse_json_from_text::<DummyOutput>(raw).unwrap();
        assert_eq!(res.name, "fenced");
        assert_eq!(res.count, 3);
    }

    #[test]
    fn test_parse_json_from_text_strips_bare_fence() {
        let raw = "```\n{\"name\": \"bare\", \"count\": 4}\n```";
        let res = parse_json_from_text::<DummyOutput>(raw).unwrap();
        assert_eq!(res.name, "bare");
        assert_eq!(res.count, 4);
    }

    #[test]
    fn test_parse_json_from_text_strips_fenced_array() {
        // A fenced non-object payload is invisible to the balanced-brace
        // fallback; stripping the fence is the only way in.
        let raw =
            "```json\n[{\"name\": \"a\", \"count\": 1}, {\"name\": \"b\", \"count\": 2}]\n```";
        let res = parse_json_from_text::<Vec<DummyOutput>>(raw).unwrap();
        assert_eq!(
            res,
            vec![
                DummyOutput {
                    name: "a".to_string(),
                    count: 1
                },
                DummyOutput {
                    name: "b".to_string(),
                    count: 2
                }
            ]
        );
    }

    #[test]
    fn test_parse_json_from_text_keeps_unfenced_output_for_fallback() {
        // An unclosed fence falls through to the brace-scanning fallback.
        let raw = "```json\n{\"name\": \"unclosed\", \"count\": 5}";
        let res = parse_json_from_text::<DummyOutput>(raw).unwrap();
        assert_eq!(res.name, "unclosed");
        assert_eq!(res.count, 5);
    }
}
