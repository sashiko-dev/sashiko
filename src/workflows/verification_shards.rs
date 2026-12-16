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

//! Sharded tool-enabled `verification` stages shared by the Linux, Sashiko,
//! and GCC review workflows. Each project supplies only its prompt wording,
//! system prompt, and stage table through a [`VerificationShardProfile`].

use serde_json::Value;

use crate::workflow::output::OutputFormat;
use crate::workflow::policy::{StagePolicy, ToolScope};
use crate::workflow::prompt::PromptTemplate;
use crate::workflow::stage::{ExecutableStage, Stage};
use crate::workflows::linux_patch_review::{
    AnalysisStage, COMMIT_LOG_AND_FIXES_PLACEHOLDER, KERNEL_THREAT_MODEL_PLACEHOLDER,
    LinuxPatchReviewState, SERIES_CONTEXT_PLACEHOLDER, VERIFICATION_STAGE_NAMES,
    VerificationOutput, apply_verification_shard_output, batch_clusters_for_verification,
    effective_clusters, extra_prompt_paths_for_clusters, format_verification_shard_feedback,
    format_verification_shard_feedback_for_mode, kernel_threat_model_severity_section,
    render_clusters_with_untrusted_prior_context,
    validate_verification_shard_output_with_direct_dismissal,
};

/// Project-specific inputs of a verification shard stage.
#[derive(Clone, Copy)]
pub struct VerificationShardProfile {
    /// Single-shard stage name (`"verification"`).
    pub stage_name: &'static str,
    /// Classification rules shared with the legacy single verification stage.
    pub instruction: &'static str,
    /// Description of the `"problem"` key of a finding (naming conventions).
    pub problem_rule: &'static str,
    /// Optional example output appended to the schema (may be empty).
    pub example_output: &'static str,
    /// Linux author-premise conflicts require shared evidence and deep verification.
    pub premise_conflicts: bool,
    pub wants_series_context: bool,
    /// Whether commit message and `<fixes_context>` belong in the user prompt
    /// (true for workflows whose system prompt is unified across stages).
    pub commit_log_in_user_prompt: bool,
    /// Whether this project uses unified snippet-first verification allowing
    /// verified false-positive uncontested `C*` clusters to be dismissed
    /// directly in `dismissed_concerns` with concrete disproving `locations`.
    pub allow_direct_concern_dismissal: bool,
    pub system_prompt: fn(bool) -> PromptTemplate<LinuxPatchReviewState>,
    pub stage_lookup: fn(&str) -> Option<&'static AnalysisStage>,
}

const CLUSTER_DIRECTIVE: &str = r#"CRITICAL REVIEW DIRECTIVE: Evaluate each pre-grouped candidate cluster ("G*") below (using Git and file tools when helpful). Never dismiss a cluster that contains any raised concern ("concerns" non-empty) in this stage: every cluster containing a raised concern must be placed either in 'findings' (ONLY if uncontested with zero 'dismissed_concerns' in the cluster and backed by concrete code proof) or in 'inconclusive_concerns' (if contested, speculative, involving prior discussion, or requiring deeper verification). Inspect standalone dismissal clusters ('concerns' empty, 'dismissed_concerns' non-empty) critically: if a dismissal relies on an unverified assumption, single-caller proof, or asymmetry rationalization, promote the cluster into 'inconclusive_concerns' with '"signal_reason": "speculative_dismissal"'; otherwise record its cluster ID in 'dismissed_ids'."#;

const UNIFIED_CLUSTER_DIRECTIVE: &str = r#"CRITICAL REVIEW DIRECTIVE (SNIPPET-FIRST UNIFIED VERIFICATION):
1. **Single-owner clusters are normal:** Under swarm claiming, a cluster with 1 raised concern (`concerns.len() == 1`) is the normal expected case — NEVER treat a single-concern cluster as weak or speculative and do NOT escalate it to 'inconclusive_concerns' just because only one stage raised it.
2. **Snippet-first fast bailout:** Inspect the diff, `<pre_fetched_context>`, `<discovered_code_references>`, and cited `locations[].code_snippet` FIRST. If every cluster in this shard is already unambiguously proven (or a standalone dismissal is unambiguously justified) by the provided snippets without relying on unseen callers, locks, or external code—and no candidate has its primary bug location outside the modified files/hunks of the target diff requiring a `Baseline SHA` check—emit your final JSON directly on Turn 1 without calling any tools.
3. **In-place tool verification for uncontested `C*` clusters:** If confirming or disproving an uncontested `C*` cluster depends on unseen callers, callees, lock contexts, `Baseline SHA` pre-existence for an out-of-diff location, or caller-argument preconditions, inspect the code directly in-place using Git tools (`git_read_files`, `git_grep`, etc.) and emit its final verdict in 'findings' (if proven) OR 'dismissed_concerns' (ONLY if concrete disproving code across ALL callers/paths proves the failure mode cannot occur, or if the explicit Trailer & Editorial Rules above require dismissal, citing verbatim disproving `locations`). Never silently drop a concern or put a raised concern into 'dismissed_ids'.
4. **Reserve 'inconclusive_concerns' (post-verification) strictly for genuinely contested or complex clusters:**
   - 'mixed_signals' (explicit conflict between raised `C*`/`PC*` and `D*`/`PD*` in the same cluster),
   - prior-version discussion conflicts (`PC*`/`PD*` needing authority/code audit),
   - unresolved 'series_interaction' with follow-up patches, or
   - 'speculative_dismissal' (standalone `D*` cluster whose dismissal relies on an unverified assumption, single-caller proof, or asymmetry rationalization)."#;

const LINEAGE_RULES: &str = r#"Return ONLY a JSON object with 'findings', 'inconclusive_concerns', and 'dismissed_ids' arrays.
- LINEAGE REQUIREMENT: Every cluster in Candidate Clusters has an "id" (e.g. "G1"). Every cluster ID in this shard MUST be accounted for in 'findings[].source_ids', 'inconclusive_concerns[].source_ids', or 'dismissed_ids'.
  - When a cluster contains more than one raised concern ("concerns" has 2 or more items), ALSO list each of its raw concern IDs ("C*"/"PC*") in the 'source_ids' of the finding or inconclusive concern that covers it, using a separate item for each distinct bug, so no merged bug is lost.
  - Category 1a 'findings[].source_ids' may ONLY reference uncontested concern clusters (clusters with non-empty "concerns" and empty "dismissed_concerns").
  - Category 2 'inconclusive_concerns[].source_ids' may reference any contested, speculative, or promoted cluster.
  - Category 1b 'dismissed_ids' is an array of cluster ID strings (e.g. ["G2", "G4"]) for well-justified standalone dismissal clusters ONLY (clusters with empty "concerns" and concrete local proof in "dismissed_concerns"). Do NOT re-serialize dismissed_concerns objects—Rust preserves the full original dismissal records automatically from 'dismissed_ids'."#;

const UNIFIED_LINEAGE_RULES: &str = r#"Return ONLY a JSON object with 'findings', 'dismissed_concerns', 'inconclusive_concerns', and 'dismissed_ids' arrays.
- LINEAGE REQUIREMENT: Every cluster in Candidate Clusters has an "id" (e.g. "G1"). Every cluster ID in this shard MUST be accounted for in 'findings[].source_ids', 'dismissed_concerns[].source_ids', 'inconclusive_concerns[].source_ids', or 'dismissed_ids'.
  - When a cluster contains more than one raised concern ("concerns" has 2 or more items), ALSO list each of its raw concern IDs ("C*"/"PC*") in the 'source_ids' of the finding, dismissed concern, or inconclusive concern that covers it, using a separate item for each distinct bug, so no merged bug is lost.
  - Category 1a 'findings[].source_ids' may ONLY reference uncontested concern clusters (clusters with non-empty "concerns" and empty "dismissed_concerns").
  - Verified false-positive 'dismissed_concerns[]' is ONLY for uncontested `C*`-only clusters (empty "dismissed_concerns", no `PC*` prior-version concerns) disproved with concrete code proof across ALL callers/paths or dismissed under the explicit Trailer & Editorial Rules. Each object MUST use: "source_ids" (non-empty array of cluster G* IDs, plus raw C* IDs if multi-concern), "description" (plain text, never use backticks), "reasoning" (step-by-step plain-text proof of how inspected code or commit-message/diff evidence disproves the concern, never use backticks), and "locations" (non-empty array with file, function_or_symbol, line, verbatim disproving code_snippet or commit-message/diff quote, side "PARENT" or "REVISION", and why_this_location_matters). Never put contested `C+D` or `PC*` clusters here.
  - Category 2 'inconclusive_concerns[].source_ids' is reserved for contested (`mixed_signals`), prior-discussion (`PC*`/`PD*`), `series_interaction`, or promoted `speculative_dismissal` clusters.
  - Category 1b 'dismissed_ids' is an array of cluster ID strings (e.g. ["G2", "G4"]) strictly for well-justified standalone dismissal clusters ONLY (clusters with empty "concerns" and concrete local proof in "dismissed_concerns"). Never put any cluster with raised concerns into 'dismissed_ids'."#;

const INCONCLUSIVE_RULE: &str = r#"- Each object in 'inconclusive_concerns' MUST use the keys: "source_ids" (non-empty array of cluster G* IDs), "type", "description" (plain text, never use markdown backticks), "estimated_severity" ("Low", "Medium", "High", "Critical", or "Unknown"), "signal_reason" ("mixed_signals", "speculative_concern", "speculative_dismissal", "series_interaction", or "other"), "concern_arguments" (plain text, never use markdown backticks), "dismissal_arguments" (plain text, never use markdown backticks), "verification_question" (plain text, never use markdown backticks), "preexisting" (boolean), and "locations" (array of location objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be "PARENT" or "REVISION")."#;

fn shard_user_template(profile: &VerificationShardProfile) -> String {
    let series_context = if profile.wants_series_context {
        SERIES_CONTEXT_PLACEHOLDER
    } else {
        ""
    };
    let commit_log_section = if profile.commit_log_in_user_prompt {
        COMMIT_LOG_AND_FIXES_PLACEHOLDER
    } else {
        ""
    };
    let example = if profile.example_output.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", profile.example_output)
    };
    let cluster_directive = if profile.allow_direct_concern_dismissal {
        UNIFIED_CLUSTER_DIRECTIVE
    } else {
        CLUSTER_DIRECTIVE
    };
    let lineage_rules = if profile.allow_direct_concern_dismissal {
        UNIFIED_LINEAGE_RULES
    } else {
        LINEAGE_RULES
    };
    let premise_section = if profile.premise_conflicts {
        format!(
            "\n\n{}\n<author_premise_disputes>\n{{{{author_premise_disputes}}}}\n</author_premise_disputes>",
            super::premise_conflict::VERIFICATION_INSTRUCTION
        )
    } else {
        String::new()
    };
    let inconclusive_rule = if profile.premise_conflicts {
        INCONCLUSIVE_RULE.replace(
            "\"series_interaction\", or \"other\"",
            "\"series_interaction\", \"premise_conflict\", or \"other\"",
        )
    } else {
        INCONCLUSIVE_RULE.to_string()
    };
    format!(
        "{instruction}\n\n\
         <false_positive_guide>\n@include(\"false-positive-guide.md\")\n</false_positive_guide>\n\n\
         <severity_guidelines>\n@include(\"severity.md\")\n</severity_guidelines>@includes{KERNEL_THREAT_MODEL_PLACEHOLDER}{commit_log_section}\n\n\
         {cluster_directive}{series_context}{{{{discovered_code_refs_block}}}}\n\n\
         Candidate Clusters to Verify:\n{{{{candidate_clusters}}}}\n\n\
         {lineage_rules}\n\
         - Each object in 'findings' MUST use the keys: \"source_ids\" (non-empty array of cluster G* IDs), {problem_rule}, \"severity\" (\"Low\", \"Medium\", \"High\", \"Critical\", or \"Unknown\"), \"severity_explanation\" (plain-text detailed reasoning and proof, NEVER using backquotes), \"preexisting\" (boolean), and \"locations\" (array of location objects with file, function_or_symbol, line, code_snippet, side, and why_this_location_matters; side MUST be \"PARENT\" for deleted/pre-patch code or \"REVISION\" for added/modified/context code).\n\
         {inconclusive_rule}{example}{premise_section}",
        instruction = profile.instruction,
        problem_rule = profile.problem_rule,
    )
}

/// Builds one verification shard stage over `shard_clusters`.
pub fn verification_shard_stage(
    profile: &VerificationShardProfile,
    stage_name: &'static str,
    shard_clusters: Vec<Value>,
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
) -> Stage<LinuxPatchReviewState, VerificationOutput> {
    build_shard(
        profile,
        stage_name,
        shard_clusters,
        max_turns,
        temperature,
        effort,
        None,
    )
}

fn build_shard(
    profile: &VerificationShardProfile,
    stage_name: &'static str,
    shard_clusters: Vec<Value>,
    max_turns: usize,
    temperature: f32,
    effort: Option<crate::ai::EffortMode>,
    shared: Option<std::sync::Arc<str>>,
) -> Stage<LinuxPatchReviewState, VerificationOutput> {
    let premise_conflicts = profile.premise_conflicts;
    let clusters_block = render_clusters_with_untrusted_prior_context(&shard_clusters);
    let clusters_for_prompts = shard_clusters.clone();
    let clusters_for_validate = shard_clusters.clone();
    let clusters_for_reduce = shard_clusters;
    let stage_lookup = profile.stage_lookup;

    let mut user_template =
        PromptTemplate::<LinuxPatchReviewState>::new(shard_user_template(profile))
            .include_file("false-positive-guide.md")
            .include_file("severity.md")
            .include_files_from_state(move |s: &LinuxPatchReviewState| {
                extra_prompt_paths_for_clusters(
                    &s.selected_guides,
                    &clusters_for_prompts,
                    stage_lookup,
                )
            })
            .with_var("candidate_clusters", move |_: &LinuxPatchReviewState| {
                clusters_block.clone()
            })
            .with_var(
                "kernel_threat_model_section",
                kernel_threat_model_severity_section,
            )
            .with_var(
                "discovered_code_refs_block",
                LinuxPatchReviewState::discovered_code_refs_block,
            );
    if premise_conflicts {
        user_template =
            user_template.with_var("author_premise_disputes", move |state| match &shared {
                Some(context) => context.to_string(),
                None => super::premise_conflict::public_context(state),
            });
    }
    if profile.commit_log_in_user_prompt {
        user_template = user_template.with_var(
            "commit_log_and_fixes_block",
            LinuxPatchReviewState::commit_log_and_fixes_block,
        );
    }
    if profile.wants_series_context {
        user_template =
            user_template.with_var("follow_up_series_section", |s: &LinuxPatchReviewState| {
                s.follow_up_series_context
                    .as_ref()
                    .map(|ctx| format!("\n\n{ctx}"))
                    .unwrap_or_default()
            });
    }

    let allow_direct_dismissal = profile.allow_direct_concern_dismissal;
    Stage::builder(stage_name)
        .system_prompt((profile.system_prompt)(true))
        .user_prompt(user_template)
        .output_format(
            OutputFormat::json()
                .with_validator(
                    move |out: &VerificationOutput, state: &LinuxPatchReviewState| {
                        let mut errors = Vec::new();
                        errors.extend(
                            validate_verification_shard_output_with_direct_dismissal(
                                out,
                                &clusters_for_validate,
                                allow_direct_dismissal,
                            )
                            .err(),
                        );
                        if premise_conflicts {
                            errors.extend(
                                super::premise_conflict::validate_verification(
                                    out,
                                    &clusters_for_validate,
                                    state,
                                )
                                .err(),
                            );
                        }
                        super::linux_patch_review::finish_validation_errors(errors)
                    },
                )
                .with_feedback_formatter(move |violation: &str| {
                    if allow_direct_dismissal {
                        format_verification_shard_feedback_for_mode(violation, true)
                    } else {
                        format_verification_shard_feedback(violation)
                    }
                }),
        )
        .policy(StagePolicy {
            tools: ToolScope::All,
            max_turns,
            temperature,
            reasoning_effort: effort.map(crate::ai::EffortMode::verification_stage_effort),
            ..Default::default()
        })
        .skip_if(|s| s.all_concerns.is_empty() && s.all_dismissed_concerns.is_empty())
        .reduce(move |state, mut out: VerificationOutput| {
            if premise_conflicts {
                super::premise_conflict::restore_contexts(&mut out, &clusters_for_reduce, state);
            }
            apply_verification_shard_output(
                state,
                stage_name,
                &clusters_for_reduce,
                out,
                stage_lookup,
            );
        })
        .build()
}

/// Resolves one verification stage, or `verification-1..M` shards when
/// the candidate clusters exceed a single shard.
pub fn resolve_verification_stages(
    profile: &VerificationShardProfile,
    state: &LinuxPatchReviewState,
    max_turns: usize,
    temperature: f32,
) -> Vec<Box<dyn ExecutableStage<LinuxPatchReviewState>>> {
    let effort = state.effort;
    let mut shards = batch_clusters_for_verification(&effective_clusters(state));
    if shards.len() <= 1 {
        let single = shards.pop().unwrap_or_default();
        return vec![Box::new(verification_shard_stage(
            profile,
            profile.stage_name,
            single,
            max_turns,
            temperature,
            effort,
        ))];
    }
    let shared = profile
        .premise_conflicts
        .then(|| std::sync::Arc::<str>::from(super::premise_conflict::public_context(state)));
    shards
        .into_iter()
        .zip(VERIFICATION_STAGE_NAMES.iter())
        .map(|(shard, &stage_name)| {
            Box::new(build_shard(
                profile,
                stage_name,
                shard,
                max_turns,
                temperature,
                effort,
                shared.clone(),
            )) as Box<dyn ExecutableStage<LinuxPatchReviewState>>
        })
        .collect()
}
