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

use crate::ai::ValidationError;

/// Validation function for strongly-typed JSON outputs against current workflow state.
pub type JsonValidator<S, T> = Box<dyn Fn(&T, &S) -> Result<(), String> + Send + Sync>;

/// Validation function for plaintext outputs against current workflow state.
pub type TextValidator<S> = Box<dyn Fn(&str, &S) -> Result<(), String> + Send + Sync>;

/// Formatter function for generating retry prompt feedback from raw invalid output.
pub type FeedbackFormatter = Box<dyn Fn(&str) -> String + Send + Sync>;

/// State-aware formatter for generating retry prompt feedback when allowed
/// values depend on the active workflow state.
pub type StateFeedbackFormatter<S> = Box<dyn Fn(&str, &S) -> String + Send + Sync>;

/// Defines the expected output format of a stage, its parsing logic, and validation rules.
pub enum OutputFormat<S, T> {
    /// Strongly-typed JSON output.
    Json {
        schema: Option<Value>,
        validator: Option<JsonValidator<S, T>>,
        feedback_formatter: Option<FeedbackFormatter>,
        state_feedback_formatter: Option<StateFeedbackFormatter<S>>,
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
            state_feedback_formatter: None,
        }
    }

    /// Creates a typed JSON output specification with a given JSON schema.
    pub fn json_with_schema(schema: Value) -> Self {
        Self::Json {
            schema: Some(schema),
            validator: None,
            feedback_formatter: None,
            state_feedback_formatter: None,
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

    /// Attaches a state-aware custom feedback formatter when validation fails.
    pub fn with_state_feedback_formatter<F>(mut self, formatter: F) -> Self
    where
        F: Fn(&str, &S) -> String + Send + Sync + 'static,
    {
        if let Self::Json {
            ref mut state_feedback_formatter,
            ..
        } = self
        {
            *state_feedback_formatter = Some(Box::new(formatter));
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

    /// Formats feedback using workflow `state` when a state-aware formatter is configured.
    pub fn format_feedback_with_state(&self, violation: &str, state: &S) -> String {
        if let Self::Json {
            state_feedback_formatter: Some(f),
            ..
        } = self
        {
            return f(violation, state);
        }
        self.format_feedback(violation)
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
        self.validate_session(raw_text, state, recitation_fallback_active)
            .map_err(|e| e.to_string())
    }

    pub(crate) fn validate_session(
        &self,
        raw_text: &str,
        state: &S,
        recitation_fallback_active: bool,
    ) -> Result<T, ValidationError> {
        use ValidationError::FormatViolation;

        match self {
            Self::Json { validator, .. } => {
                let parsed = parse_session_json::<T>(raw_text)?;
                if let Some(v) = validator {
                    v(&parsed, state).map_err(FormatViolation)?;
                }
                Ok(parsed)
            }
            Self::Text { validator, .. } => {
                check_completion(raw_text)?;
                if recitation_fallback_active {
                    if raw_text.trim().is_empty() {
                        return Err(FormatViolation("The output must not be empty.".into()));
                    }
                } else {
                    validator(raw_text, state).map_err(FormatViolation)?;
                }
                // Safe cast since Self::Text is only constructed when T = String
                let boxed_any: Box<dyn std::any::Any> = Box::new(raw_text.to_string());
                match boxed_any.downcast::<T>() {
                    Ok(val) => Ok(*val),
                    Err(_) => Err(FormatViolation("Failed to downcast text output".into())),
                }
            }
        }
    }
}

/// Parses JSON from text with fallback extraction of embedded JSON objects.
pub fn parse_json_from_text<T: DeserializeOwned>(raw_text: &str) -> Result<T, String> {
    parse_session_json(raw_text).map_err(|e| e.to_string())
}

/// Cached replies and other providers can skip the Codex turn check.
/// Only inspect whole replies so reports can quote a marker in a diff.
pub(crate) fn check_completion(raw_text: &str) -> Result<(), ValidationError> {
    if let Some(err) = crate::ai::non_completion::in_response(raw_text) {
        return Err(ValidationError::NonCompletion(err.into_error()));
    }
    Ok(())
}

/// Preserve a terminal failure separately from a retryable format violation.
pub(crate) fn parse_session_json<T: DeserializeOwned>(
    raw_text: &str,
) -> Result<T, ValidationError> {
    // Check before deserialization discards unknown fields.
    check_completion(raw_text)?;
    let primary_err = match crate::utils::parse_json_response(raw_text) {
        Ok(val) => return Ok(val),
        Err(e) => e,
    };

    // Try finding JSON objects in text (e.g. within ```json ``` blocks or braces)
    let candidates = find_json_candidates(raw_text);
    for cand in candidates.objects.iter().rev() {
        if let Ok(val) = T::deserialize(cand) {
            // Only inspect the object this stage accepts. A different
            // snippet in the same reply may just quote the input patch.
            if let Some(err) = crate::ai::non_completion::in_object(cand) {
                return Err(ValidationError::NonCompletion(err.into_error()));
            }
            return Ok(val);
        }
    }

    // No candidate matched T's schema; still detect a clean embedded
    // non-completion object that omits stage-specific required fields, unless
    // a malformed or truncated JSON object was present (whose quoted inner
    // snippets must remain retryable FormatViolations).
    if !candidates.has_malformed_json
        && let Some(err) = candidates
            .objects
            .iter()
            .rev()
            .find_map(crate::ai::non_completion::in_object)
    {
        return Err(ValidationError::NonCompletion(err.into_error()));
    }

    Err(ValidationError::FormatViolation(format!(
        "Failed to parse JSON from output ({primary_err}): {}",
        crate::utils::utf8_prefix(raw_text, 200)
    )))
}

struct JsonCandidates {
    objects: Vec<Value>,
    has_malformed_json: bool,
}

/// Find top-level JSON objects in surrounding text, skipping past each outer
/// brace span (valid or malformed) so nested or quoted snippets cannot be
/// extracted from inside a broken JSON object.
fn find_json_candidates(text: &str) -> JsonCandidates {
    let mut objects = Vec::new();
    let mut has_malformed_json = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '{' {
            let Some(end) = find_matching_brace(&chars, i) else {
                has_malformed_json = true;
                break;
            };
            let candidate: String = chars[i..=end].iter().collect();
            if let Ok(v) = crate::utils::parse_json_response(&candidate) {
                objects.push(v);
            } else if candidate.contains('"') {
                has_malformed_json = true;
            }
            i = end + 1;
            continue;
        }
        i += 1;
    }
    JsonCandidates {
        objects,
        has_malformed_json,
    }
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
                in_string = false;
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
    fn only_the_selected_json_object_can_stop_a_stage() {
        let fmt = OutputFormat::<(), DummyOutput>::json();
        let result = r#"{"name":"result","count":1}"#;
        let quoted = r#"{"name":"example","count":0,"sashiko_completed":false}"#;
        let other = r#"{"sashiko_completed":false}"#;
        for text in [
            format!("Quoted: {quoted}\nResult: {result}"),
            format!("Result: {result}\nUnrelated: {other}"),
        ] {
            assert_eq!(fmt.validate(&text, &()).unwrap().name, "result");
        }
        let array = format!("```json\n[{quoted}]\n```");
        let items = OutputFormat::<(), Vec<DummyOutput>>::json()
            .validate(&array, &())
            .unwrap();
        assert_eq!(items[0].name, "example");
        let diff = format!("@@ -1 +1 @@\n+{quoted}\n");
        assert_eq!(OutputFormat::text().validate(&diff, &()).unwrap(), diff);
    }

    #[test]
    fn text_stages_stop_only_on_whole_non_completion_replies() {
        let object = r#"{"sashiko_completed":false,"reason":"No result"}"#;
        let fenced = format!("```json\n{object}\n```");
        let quoted = format!("The patch includes {object} as an example.");
        let fmt = OutputFormat::<(), String>::text();
        for fallback in [false, true] {
            for text in [object, &fenced] {
                assert!(matches!(
                    fmt.validate_session(text, &(), fallback),
                    Err(ValidationError::NonCompletion(_))
                ));
            }
            assert_eq!(
                fmt.validate_session(&quoted, &(), fallback).unwrap(),
                quoted
            );
        }
    }

    #[test]
    fn selected_failure_survives_typed_deserialization() {
        #[derive(Deserialize)]
        struct Output {
            #[serde(rename = "findings")]
            _findings: Vec<String>,
        }
        let fmt = OutputFormat::<(), Output>::json();
        for field in [
            r#""sashiko\u005fcompleted":false"#,
            r#""status":"I cannot review this patch.""#,
            r#""error":"I cannot complete the review.""#,
        ] {
            let object = format!(r#"{{"findings":[],{field}}}"#);
            let fenced = format!("```json\n{object}\n```");
            let embedded = format!("Example: {{\"findings\":[\"example\"]}}\nResult:\n{fenced}");
            for text in [object, fenced, embedded] {
                assert!(
                    matches!(
                        fmt.validate_session(&text, &(), false),
                        Err(ValidationError::NonCompletion(_))
                    ),
                    "{text}"
                );
            }
        }
        assert!(matches!(
            fmt.validate_session(r#"{"sashiko_completed":false}"#, &(), false),
            Err(ValidationError::NonCompletion(_))
        ));
        for prose_wrapped in [
            "Unable to finish the audit:\n```json\n{\"sashiko_completed\":false,\"reason\":\"missing context\"}\n```",
            "Could not complete review: {\"sashiko_completed\":false,\"reason\":\"blocked\"}",
            "Note: {\"status\":\"I cannot review this patch.\"}",
        ] {
            assert!(
                matches!(
                    fmt.validate_session(prose_wrapped, &(), false),
                    Err(ValidationError::NonCompletion(_))
                ),
                "{prose_wrapped}"
            );
        }

        // Malformed or truncated outer JSON quoting a non-completion snippet
        // must remain a retryable FormatViolation rather than NonCompletion.
        for malformed in [
            r#"{"findings":[{"cited_code":"foo " {"sashiko_completed":false} " bar"}]}"#,
            r#"{"findings":[{"cited_code":"foo "bar {\"sashiko_completed\":false}"}]}"#,
            r#"{"findings":[{"cited_code":"bad " } }","other":{"sashiko_completed":false}}]}"#,
            r#"{"findings":[{"example":{"sashiko_completed":false},"title":"truncated"#,
            "Here is my review:\n{\"findings\": [, {\"sashiko_completed\": false}]}",
            "The patch tests {\"sashiko_completed\":false}.\nResult:\n{\"findings\": [truncated",
        ] {
            assert!(
                matches!(
                    fmt.validate_session(malformed, &(), false),
                    Err(ValidationError::FormatViolation(_))
                ),
                "{malformed}"
            );
        }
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
