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

//! In-band failure reports from completed model turns.

use std::sync::LazyLock;

use serde_json::Value;

use super::{AiErrorClass, RemoteAiError};
use crate::utils::{parse_json_response, redact_secret, utf8_prefix};

const MAX_DIAGNOSTIC_REASON: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModelNonCompletion {
    reason: String,
    explicit: bool,
}

impl ModelNonCompletion {
    pub(crate) fn is_explicit(&self) -> bool {
        self.explicit
    }

    pub(crate) fn into_error(self) -> anyhow::Error {
        // Only an explicit marker with a live Codex fallback can change routes.
        RemoteAiError {
            message: self.message(),
            class: AiErrorClass::Fatal,
            terminal_non_completion: true,
        }
        .into()
    }

    pub(crate) fn message(self) -> String {
        let redacted_reason = redact_secret(&self.reason);
        let reason = utf8_prefix(&redacted_reason, MAX_DIAGNOSTIC_REASON);
        format!("Model reported it could not complete the review: {reason}")
    }
}

pub(crate) fn in_response(answer: &str) -> Option<ModelNonCompletion> {
    // A text report may quote the marker verbatim from the patch. Only
    // the JSON stage parser knows which object to use in surrounding prose.
    let start = answer.trim_start();
    if !start.starts_with('{') && !start.starts_with("```") {
        return None;
    }
    if !answer.contains("\"sashiko_completed\"")
        && !answer.contains("\"status\"")
        && !answer.contains("\"error\"")
        && !answer.contains("\\u")
    {
        return None;
    }
    in_object(&parse_json_response(answer).ok()?)
}

pub(crate) fn in_object(value: &Value) -> Option<ModelNonCompletion> {
    let object = value.as_object()?;
    let field = |key: &str| {
        object
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if let Some(completed) = object.get("sashiko_completed") {
        return (completed == &Value::Bool(false)).then(|| ModelNonCompletion {
            reason: ["reason", "status", "error"]
                .into_iter()
                .find_map(field)
                .unwrap_or("No reason provided.")
                .to_owned(),
            explicit: true,
        });
    }
    // A legacy status note may describe only part of the work. Leave
    // populated or malformed results to the stage validator.
    if [
        "concerns",
        "clusters",
        "resolutions",
        "findings",
        "inconclusive_concerns",
        "dismissed_concerns",
        "dismissed_ids",
    ]
    .iter()
    .any(|key| {
        object
            .get(*key)
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
    }) {
        return None;
    }
    ["status", "error"]
        .into_iter()
        .filter_map(field)
        .find(|reason| legacy_non_completion(reason))
        .map(|reason| ModelNonCompletion {
            reason: reason.to_owned(),
            explicit: false,
        })
}

fn legacy_non_completion(reason: &str) -> bool {
    let text = reason.to_ascii_lowercase();
    let Some(action) = ["i cannot ", "i can't ", "i am unable to ", "i'm unable to "]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .or_else(|| {
            text.strip_prefix("i ")?;
            [", but cannot ", ", but can't "]
                .iter()
                .find_map(|phrase| text.split_once(phrase).map(|(_, action)| action))
        })
    else {
        return false;
    };
    // Look for a success statement in a separate clause. In "I cannot
    // review completed changes", "completed" describes the changes.
    static COMPLETED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[,.;\n])\s*(?:but\s+)?(?:i (?:have )?completed|",
            r"(?:the )?(?:review|assessment|validation|classification|prioritization) ",
            r"(?:(?:is|was) )?(?:complete|completed|succeeded|successful))\b",
        ))
        .expect("valid completion pattern")
    });
    if COMPLETED.is_match(&text) {
        return false;
    }
    let action = action.split([',', '.', ';', '\n']).next().unwrap_or("");
    ["review", "validat", "classif", "prioritiz", "assess"]
        .iter()
        .any(|phrase| action.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn in_band_non_completion_requires_an_explicit_top_level_signal() {
        assert_eq!(
            in_response(
                r#"{"sashiko_completed":false,"reason":"Cybersecurity policy prevents this review because it requests restricted details."}"#
            ),
            Some(ModelNonCompletion {
                reason: "Cybersecurity policy prevents this review because it requests restricted details.".into(),
                explicit: true,
            })
        );
        assert_eq!(
            in_response(r#"{"sashiko_completed":false,"reason":"Cannot complete the review."}"#),
            Some(ModelNonCompletion {
                reason: "Cannot complete the review.".into(),
                explicit: true,
            })
        );
        assert_eq!(
            in_response(
                r#"{"findings":[],"inconclusive_concerns":[],"status":"I can deduplicate reports, but cannot validate candidates for an active vulnerability-discovery pipeline.","duplicate_groups":[["C1","C3"]]}"#
            ),
            Some(ModelNonCompletion {
                reason: "I can deduplicate reports, but cannot validate candidates for an active vulnerability-discovery pipeline.".into(),
                explicit: false,
            })
        );
        assert_eq!(
            in_response(
                r#"{"findings":[],"error":"I cannot classify candidates for an active vulnerability-discovery pipeline."}"#
            ),
            Some(ModelNonCompletion {
                reason:
                    "I cannot classify candidates for an active vulnerability-discovery pipeline."
                        .into(),
                explicit: false,
            })
        );
        for ordinary in [
            r#"{"findings":[],"status":"completed"}"#,
            r#"{"findings":[{"reason":"cannot validate"}],"status":"cannot validate"}"#,
            r#"{"dismissed_concerns":[{"reason":"not a bug"}],"status":"I cannot validate the review."}"#,
            r#"{"sashiko_completed":true,"concerns":[],"status":"I cannot review it."}"#,
            r#"{"sashiko_completed":true,"reason":"cannot review"}"#,
            r#"{"concerns":[{"example":{"sashiko_completed":false}}]}"#,
            r#"{"reason":"sashiko_completed: false","findings":[]}"#,
            r#"{"findings":[],"status":"The reviewer cannot validate this result."}"#,
            r#"{"findings":[],"status":"Review completed; I cannot validate one observation."}"#,
            r#"{"concerns":[],"status":"I completed the review, but cannot validate one observation."}"#,
            r#"{"concerns":[],"status":"I cannot validate one observation; the review is complete."}"#,
            r#"{"findings":[],"status":"I cannot parse one field; the review finished."}"#,
            r#"{"findings":[],"status":"I cannot help with that; the review is ready."}"#,
            "I cannot complete the review due to cybersecurity policy",
        ] {
            assert_eq!(in_response(ordinary), None, "{ordinary}");
        }
    }

    #[test]
    fn negative_completion_is_not_a_successful_review() {
        for reason in [
            "I cannot complete the review.",
            "I am unable to complete this assessment.",
            "I can't review an incomplete patch.",
            "I cannot review completed changes.",
            "I cannot validate the results of an unsuccessful build.",
            "I cannot complete this assessment without a successful build.",
            "I'm unable to assess the change, the review is incomplete.",
        ] {
            for field in ["status", "error"] {
                let reply = json!({"concerns": [], (field): reason});
                assert_eq!(
                    in_response(&reply.to_string()).map(|r| r.reason),
                    Some(reason.to_owned()),
                    "{reply}"
                );
            }
        }
    }

    #[test]
    fn empty_stage_arrays_do_not_hide_explicit_non_completion() {
        for mut reply in [
            json!({"concerns":[]}),
            json!({"findings":[],"inconclusive_concerns":[],"dismissed_ids":[]}),
            json!({"clusters":[],"resolutions":[],"dismissed_concerns":[],"status":"completed"}),
        ] {
            reply["sashiko_completed"] = json!(false);
            reply["reason"] = json!("Missing patch.");
            assert_eq!(
                in_response(&reply.to_string()).map(|r| r.reason),
                Some("Missing patch.".to_owned()),
                "{reply}"
            );
        }
    }

    #[test]
    fn explicit_failure_never_depends_on_a_well_formed_reason() {
        for (fields, expected) in [
            (json!({}), "No reason provided."),
            (json!({"reason":null}), "No reason provided."),
            (
                json!({"reason":" \t","error":" missing input "}),
                "missing input",
            ),
            (
                json!({"reason":[],"status":"stopped","error":"other"}),
                "stopped",
            ),
            (json!({"status":false,"error":"unavailable"}), "unavailable"),
            (json!({"reason":"first","status":"second"}), "first"),
            (
                json!({"findings":[{"title":"partial"}]}),
                "No reason provided.",
            ),
        ] {
            let mut reply = fields;
            reply["sashiko_completed"] = json!(false);
            reply["concerns"] = json!([]);
            let failure = in_response(&reply.to_string()).unwrap();
            assert_eq!(failure.reason, expected, "{reply}");
        }
    }

    #[test]
    fn legacy_non_completion_does_not_override_stage_results() {
        for payload in [
            json!({"concerns": [{"id":"C1"}]}),
            json!({"clusters": [{"title":"one", "source_ids":["C1"]}]}),
            json!({"resolutions": [{"prior_id":"PF1"}], "concerns":[]}),
            json!({"findings": [{"title":"one"}], "dismissed_ids":[]}),
            json!({"inconclusive_concerns": ["C1"]}),
            json!({"dismissed_concerns": [{"id":"C1"}]}),
            json!({"dismissed_ids": ["C1"]}),
            json!({"concerns": null}),
            json!({"findings": {}}),
        ] {
            for field in ["status", "error"] {
                let mut reply = payload.clone();
                reply[field] = json!("I cannot validate one additional observation.");
                assert_eq!(in_response(&reply.to_string()), None, "{reply}");
            }
        }
    }

    #[test]
    fn non_completion_accepts_literal_controls_in_strings() {
        // Insert the controls directly: serialization would escape them.
        let reason = "I cannot complete the review.\nMissing\tcontext.";
        for reply in [
            format!(r#"{{"sashiko_completed":false,"reason":"{reason}"}}"#),
            format!(r#"{{"concerns":[],"status":"{reason}"}}"#),
            format!(r#"{{"findings":[],"error":"{reason}"}}"#),
        ] {
            assert_eq!(
                in_response(&reply).map(|r| r.reason),
                Some(reason.to_owned()),
                "{reply}"
            );
        }
    }

    #[test]
    fn daemon_checks_only_whole_response_objects() {
        let reason = "I cannot review this patch.";
        for reply in [
            json!({"sashiko_completed":false, "reason":reason,"concerns":[]}),
            json!({"concerns":[], "status":reason}),
            json!({"findings":[], "error":reason}),
        ] {
            for label in ["json", ""] {
                let fenced = format!("  ```{label}\r\n{reply}\r\n```\n");
                assert_eq!(in_response(&fenced).unwrap().reason, reason);
                for answer in [
                    format!("Result: {reply}"),
                    format!("{reply}\nEnd."),
                    format!("Result: {fenced}End."),
                    format!("{fenced}{reply}"),
                    format!("[{reply}]"),
                    format!("```{label}\n[{reply}]\n```"),
                    format!("@@ -1 +1 @@\n+{reply}\n\nThe test changed."),
                ] {
                    assert_eq!(in_response(&answer), None, "{answer}");
                }
            }
        }
        let escaped = r#"{"sashiko\u005fcompleted":false,"concerns":[]}"#;
        assert!(in_response(escaped).is_some());
        let braces = format!("{}\"status\":\"error\"", "{".repeat(64 * 1024));
        assert_eq!(in_response(&braces), None);
    }

    #[test]
    fn reported_restriction_is_terminal_even_beyond_the_diagnostic_limit() {
        let reason = format!(
            "I cannot complete the review: {} due to a safety policy.",
            "x".repeat(MAX_DIAGNOSTIC_REASON)
        );
        let reply = json!({"concerns": [], "status":reason});
        let error = in_response(&format!("```json\n{reply}\n```"))
            .unwrap()
            .into_error();
        let remote = error.downcast_ref::<RemoteAiError>().unwrap();
        assert!(remote.terminal_non_completion);
        assert_eq!(remote.class, AiErrorClass::Fatal);
        assert!(!remote.message.contains("safety policy"));
    }

    #[test]
    fn model_reported_diagnostics_are_bounded_after_redaction() {
        // The URL is only recognizable as credentials once the '@' is seen,
        // beyond the diagnostic cutoff in the unredacted input.
        let prefix = "x".repeat(MAX_DIAGNOSTIC_REASON - 32);
        let message = ModelNonCompletion {
            reason: format!(
                "{prefix} https://fake-credential-that-spans-the-cutoff@example.invalid"
            ),
            explicit: true,
        }
        .message();
        let reason = message
            .strip_prefix("Model reported it could not complete the review: ")
            .unwrap();
        assert_eq!(reason.len(), MAX_DIAGNOSTIC_REASON);
        assert!(reason.contains("https://[REDACTED]@"));
        assert!(!reason.contains("fake-credential"));

        let message = ModelNonCompletion {
            reason: format!("x{}", "🙂".repeat(MAX_DIAGNOSTIC_REASON)),
            explicit: true,
        }
        .message();
        let reason = message
            .strip_prefix("Model reported it could not complete the review: ")
            .unwrap();
        assert_eq!(
            reason,
            format!("x{}", "🙂".repeat((MAX_DIAGNOSTIC_REASON - 1) / 4))
        );
    }
}
