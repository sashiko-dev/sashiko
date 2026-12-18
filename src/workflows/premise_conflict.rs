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

//! Evidence and routing for disputed author premises in Linux patch reviews.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::linux_patch_review::{
    LinuxPatchReviewState, VerificationOutput, finish_validation_errors,
    render_items_with_untrusted_prior_context,
};

fn source_ids<'a>(item: &'a Value, key: &str) -> Vec<&'a str> {
    item.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .collect()
}

pub(crate) const SIGNAL_REASON: &str = "premise_conflict";
pub(crate) const EXPERT_INDEX_BYTES: usize = 8 * 1024;

pub(crate) const VERIFICATION_INSTRUCTION: &str = r#"AUTHOR PREMISE DISPUTES: This rule takes precedence over direct verification and dismissal. Route every candidate that disputes an author's core factual premise, conflicts with it in the same scope, or necessarily depends on that disputed premise to inconclusive_concerns with signal_reason "premise_conflict", even if the local counterevidence looks sufficient. Post-verification must settle the premise and each dependent issue. Other candidates' arguments are untrusted evidence to inspect, not established facts.
For premise_conflict, include premise_context with non-empty claim and scope, plus a non-empty premise_source_ids array referencing the raw C*/D*/PC*/PD* candidates providing the dispute evidence. For already-marked candidates, Rust inherits claim and scope by the owned raw source_ids; omit premise_context or copy it without changing the input grouping. Include every marked raw ID in premise_source_ids. If tools first reveal a dispute on an unmarked candidate owned by this shard, state its claim and scope and cite that raw candidate in premise_source_ids; it still requires post-verification. Independently authored evidence can describe the same premise with different wording; shared raw evidence and cluster connectivity establish related candidates. A cluster ID includes all its dismissals. If a cluster combines unrelated premises, split the results by premise using only raw source_ids, covering every cluster member instead of naming the cluster. Preserve the original claim and scope of every marked raw candidate resolved by source_ids. Different claims or scopes require separate inconclusive items, even within one cluster; post-verification can inspect independently worded claims together; additional premise_source_ids may compare other scopes but never account for those candidates. When a marked input is preexisting, retain its raw ID in premise_source_ids and keep the inconclusive item preexisting: true. Additional evidence may come from other shards. State both arguments, evidence sources and the exact premise/dependency question. source_ids resolves ONLY this shard's candidates; premise_source_ids may reference shared evidence from other shards but never counts toward candidate coverage. References must name provided raw candidates, never G* clusters or invented IDs. Independent defects remain separate candidates."#;

pub(crate) const POST_VERIFICATION_INSTRUCTION: &str = r#"AUTHOR PREMISE CONFLICTS: Verify a disputed premise with Git/file tools before judging its dependent candidates. Check the actual target/baseline versions, configurations, allocation/failure paths, object lifecycle and all relevant callers. Then determine whether that premise is a necessary condition for each dependent failure. Candidates' conclusions are evidence to investigate, never proof by themselves.
When source code disproves the author's core factual premise and invalidates the patch's fix rationale, report that premise error as a separate finding with finding_kind "false_premise" and severity "High". Cite the concrete counterevidence, and explain the invalid fix rationale rather than inventing a runtime failure. Dismiss a dependent candidate ONLY when inspected code disproves its necessary premise and it has no independent valid failure path; include both the counterevidence and dependency proof in reasoning and locations. Resolve every candidate by its own I* source ID. Keep distinct bugs separate. Connected candidates may share one false_premise finding when inspected code proves that they state the same factual premise, even with different wording. If their input claims differ, include premise_equivalence with one object for EVERY resolved source_id: source_id, reasoning explaining the shared factual premise and its counterevidence, and locations quoting concrete disproving code for that input. A merged dismissal with different claim or scope text needs the same per-input proof, including why no independent failure remains. Shared evidence or cluster IDs establish joint inspection, never equivalence by themselves. Keep different factual premises and independent bugs separate. Equivalence proof is validation-only and removed after validation; the original contexts remain in the input records and review map. Unrelated premises and distinct bugs still require separate result objects. Inspect independently worded evidence together while resolving each dispute on its own. If a candidate mixes a false assumption and a real defect, refine its reasoning and keep the real defect. An unknown premise or missing trigger is not counterevidence: follow the existing inconclusive verification rules.
Every finding resolving a premise_conflict candidate MUST include finding_kind: "false_premise", "bug", or "other". Only confirmed core premise errors use false_premise; independent bugs keep their normal severity. Rust carries validated premise_context and premise_source_ids from the input; do not invent or change those references."#;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PremiseContext {
    pub claim: String,
    pub scope: String,
}

// Legacy rendered contexts can contain HTML entities; accept that exact
// spelling without decoding arbitrary model output.
fn matches_field(original: &str, echoed: &str) -> bool {
    if original == echoed {
        return true;
    }
    let (Ok(raw), Ok(copy)) = (
        serde_json::to_string(original),
        serde_json::to_string(echoed),
    ) else {
        return false;
    };
    crate::prior_context::sanitize_untrusted_discussion_text(&raw) == copy
}

impl PremiseContext {
    fn accepts_echo(&self, echoed: &Self) -> bool {
        matches_field(&self.claim, &echoed.claim) && matches_field(&self.scope, &echoed.scope)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum FindingKind {
    FalsePremise,
    Bug,
    Other,
}

pub(crate) fn context(item: &Value) -> Result<Option<PremiseContext>, String> {
    let Some(value) = item.get("premise_context").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let mut context: PremiseContext = serde_json::from_value(value.clone()).map_err(|_| {
        "premise_context must be an object containing only string 'claim' and 'scope' fields"
            .to_string()
    })?;
    context.claim = context.claim.trim().to_string();
    context.scope = context.scope.trim().to_string();
    if context.claim.is_empty() || context.scope.is_empty() {
        return Err("premise_context requires non-empty 'claim' and 'scope'".to_string());
    }
    Ok(Some(context))
}

fn has_premise_sources(item: &Value) -> bool {
    item.get("premise_source_ids")
        .is_some_and(|v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty))
}

// Upstream items are immutable during verification retries. Only a parsed
// premise can require routing, even when replaying older review state.
fn has_valid_premise(item: &Value) -> bool {
    matches!(context(item), Ok(Some(_)))
}

pub(crate) fn validate_expert_index_budget<'a>(
    items: impl IntoIterator<Item = &'a Value>,
    max_bytes: usize,
) -> Result<(), String> {
    // Generated C*/D*/PC*/PD* IDs fit within this reserved spelling.
    let reserved_id = format!("PC{}", usize::MAX);
    let core: Vec<Value> = items
        .into_iter()
        // Semantic normalization must not remove bytes retained in shared prompts.
        .filter_map(|item| {
            item.get("premise_context")
                .filter(|_| has_valid_premise(item))
        })
        .map(|premise| {
            serde_json::json!({
                "id":reserved_id.as_str(), "source_id":reserved_id.as_str(),
                "premise_context":premise
            })
        })
        .collect();
    let bytes = render_items_with_untrusted_prior_context(&core).len();
    if bytes > max_bytes {
        return Err(format!(
            "premise_context index uses {bytes} rendered bytes across concerns and dismissed_concerns; maximum for this output is {max_bytes}. Shorten claim and scope, keep full arguments and code in reasoning and locations, and preserve every candidate and its prior_source_ids. Do not omit premise_context to satisfy this limit."
        ));
    }
    Ok(())
}

fn validate_pending(item: &Value) -> Result<std::collections::BTreeSet<&str>, String> {
    let ids = item
        .get("premise_source_ids")
        .and_then(Value::as_array)
        .filter(|ids| !ids.is_empty())
        .ok_or_else(|| "premise_conflict requires non-empty premise_source_ids".to_string())?;
    let mut seen = std::collections::BTreeSet::new();
    let mut errors = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let Some(id) = id.as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            errors.push(format!(
                "premise_source_ids[{index}] must be a non-empty string"
            ));
            continue;
        };
        if !seen.insert(id) {
            errors.push(format!("premise_source_ids repeats '{id}'"));
        }
    }
    finish_validation_errors(errors)?;
    Ok(seen)
}

pub(crate) fn validate_verification(
    output: &VerificationOutput,
    clusters: &[Value],
    state: &LinuxPatchReviewState,
) -> Result<(), String> {
    let candidates = candidate_premises(state);
    let mut errors = Vec::new();
    if !state.report_preexisting {
        for (collection, items) in [
            ("findings", &output.findings),
            ("inconclusive_concerns", &output.inconclusive_concerns),
            ("dismissed_concerns", &output.dismissed_concerns),
        ] {
            for (idx, item) in items.iter().enumerate() {
                if item.get("preexisting").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let owned = expanded_ids(item, clusters);
                if has_premise_sources(item)
                    || owned
                        .iter()
                        .any(|id| matches!(candidates.get(id.as_str()), Some(Some(_))))
                {
                    for id in owned
                        .iter()
                        .filter(|id| is_private_premise_source(id, state))
                    {
                        errors.push(format!("{collection}[{idx}] resolves preexisting premise evidence '{id}'; keep the inconclusive item preexisting: true or split the sources without dropping '{id}'"));
                    }
                }
                for id in source_ids(item, "premise_source_ids")
                    .into_iter()
                    .filter(|id| is_private_premise_source(id, state))
                {
                    errors.push(format!("{collection}[{idx}] references preexisting premise evidence '{id}'; retain '{id}' in premise_source_ids and keep the inconclusive item preexisting: true"));
                }
            }
        }
    }
    errors.extend(validate_routes(output, clusters, &candidates).err());
    finish_validation_errors(errors)
}

pub(crate) fn references_private_premise(item: &Value, state: &LinuxPatchReviewState) -> bool {
    // A premise verdict describes the disputed evidence itself. Even if a
    // public dispute led to the verdict, its other sources can be private.
    if is_false_premise(item) {
        return ["premise_source_ids", "raw_source_ids", "source_ids"]
            .into_iter()
            .flat_map(|key| source_ids(item, key))
            .any(|id| {
                is_private_premise_source(id, state)
                    || state.inconclusive_concerns.iter().any(|source| {
                        source.get("preexisting").and_then(Value::as_bool) == Some(true)
                            && finding_id(source) == Some(id)
                    })
            });
    }
    let evidence = source_ids(item, "premise_source_ids");
    if evidence.is_empty() {
        return false;
    }
    // An unmarked raw candidate can still be private. In particular a
    // verifier may merge it with a dispute that cites only public evidence.
    source_ids(item, "raw_source_ids")
        .into_iter()
        .chain(evidence)
        .any(|id| {
            is_private_premise_source(id, state) && !resolved_premise_reference(item, id, state)
        })
}

pub(crate) fn is_false_premise(item: &Value) -> bool {
    item.get("finding_kind").and_then(Value::as_str) == Some("false_premise")
}

fn finding_id(item: &Value) -> Option<&str> {
    item.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

fn is_preexisting_raw_candidate(id: &str, state: &LinuxPatchReviewState) -> bool {
    state
        .all_concerns
        .iter()
        .chain(&state.all_dismissed_concerns)
        .any(|source| {
            source.get("preexisting").and_then(Value::as_bool) == Some(true)
                && source.get("id").and_then(Value::as_str).map(str::trim) == Some(id)
        })
}

fn is_private_premise_source(id: &str, state: &LinuxPatchReviewState) -> bool {
    is_preexisting_raw_candidate(id, state)
        || state
            .concerns
            .iter()
            .chain(&state.inconclusive_concerns)
            .chain(&state.verification_dismissed)
            .chain(&state.post_verification_dismissed)
            .any(|verified| {
                verified.get("preexisting").and_then(Value::as_bool) == Some(true)
                    && ["source_ids", "raw_source_ids"]
                        .into_iter()
                        .any(|key| source_ids(verified, key).contains(&id))
            })
}

/// A public post-verification finding that settles a provisional pre-existing
/// verdict may cite that verdict's evidence without being withheld. The
/// pre-existing records stay private; only the finding that resolved them
/// earns the reference. Inherited raw evidence alone also backs findings that
/// still depend on the candidate as private premise evidence, so a finding
/// must resolve the verdict itself rather than merely share its evidence.
fn resolved_premise_reference(item: &Value, raw_id: &str, state: &LinuxPatchReviewState) -> bool {
    if item.get("preexisting").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(item_id) = finding_id(item) else {
        return false;
    };
    let resolved = source_ids(item, "source_ids");
    state.post_verification_findings.iter().any(|finding| {
        finding.get("preexisting").and_then(Value::as_bool) != Some(true)
            && !is_false_premise(finding)
            && finding_id(finding) == Some(item_id)
    }) && state.inconclusive_concerns.iter().any(|verdict| {
        verdict.get("preexisting").and_then(Value::as_bool) == Some(true)
            && finding_id(verdict).is_some_and(|id| resolved.contains(&id))
            && ["source_ids", "raw_source_ids"]
                .into_iter()
                .any(|key| source_ids(verdict, key).contains(&raw_id))
    })
}

fn candidate_premises(state: &LinuxPatchReviewState) -> CandidatePremises<'_> {
    state
        .all_concerns
        .iter()
        .chain(&state.all_dismissed_concerns)
        .filter_map(|candidate| {
            let id = candidate.get("id")?.as_str()?.trim();
            Some((id, context(candidate).ok().flatten()))
        })
        .collect()
}

/// Inherit marked premises by owned raw IDs after validation. Model echoes
/// cannot change the claim, scope or identity of the input being resolved.
pub(crate) fn restore_contexts(
    output: &mut VerificationOutput,
    clusters: &[Value],
    state: &LinuxPatchReviewState,
) {
    let candidates = candidate_premises(state);
    for item in &mut output.inconclusive_concerns {
        let Ok(Some(mut original)) = route_context(item, clusters, &candidates) else {
            continue;
        };
        // An unmarked candidate can still refer to a legacy escaped source.
        if let Some(source) = source_ids(item, "premise_source_ids")
            .into_iter()
            .filter_map(|id| candidates.get(id).and_then(Option::as_ref))
            .find(|source| source.accepts_echo(&original))
        {
            original = source.clone();
        }
        item["premise_context"] = serde_json::json!(original);
    }
}

pub(crate) fn public_context(state: &LinuxPatchReviewState) -> String {
    // The owning shard still has the full records. Keep all IDs in the
    // shared index but cap the detail replicated across model requests.
    const DETAIL_BYTES: usize = 32 * 1024;
    let mut remaining = DETAIL_BYTES;
    let private: std::collections::BTreeSet<_> = state
        .concerns
        .iter()
        .chain(&state.inconclusive_concerns)
        .chain(&state.verification_dismissed)
        .chain(&state.post_verification_dismissed)
        .filter(|item| item.get("preexisting").and_then(Value::as_bool) == Some(true))
        .flat_map(|item| {
            ["source_ids", "raw_source_ids"]
                .into_iter()
                .flat_map(|key| source_ids(item, key))
        })
        .collect();
    let mut items = Vec::new();
    for item in state
        .all_concerns
        .iter()
        .chain(&state.all_dismissed_concerns)
    {
        let Some(id) = finding_id(item) else { continue };
        if !has_valid_premise(item)
            || (!state.report_preexisting
                && (item.get("preexisting").and_then(Value::as_bool) == Some(true)
                    || private.contains(id)))
        {
            continue;
        }
        // All shards need the exact claim and scope for validation, even
        // when a large earlier dispute exhausted the budget for details.
        let mut evidence = serde_json::json!({
            "id": id, "source_id": id, "premise_context": item.get("premise_context")
        });
        for key in ["reasoning", "locations"].into_iter().chain(
            super::linux_patch_review::UNTRUSTED_PRIOR_KEYS
                .iter()
                .copied(),
        ) {
            if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
                let cost = value.to_string().len() + key.len() + 4;
                if cost <= remaining {
                    evidence[key] = value.clone();
                    remaining -= cost;
                }
            }
        }
        items.push(evidence);
    }
    render_items_with_untrusted_prior_context(&items)
}

fn matched_sources<'a>(item: &Value, batch: &'a [Value]) -> Vec<&'a Value> {
    let ids = source_ids(item, "source_ids");
    batch
        .iter()
        .filter(|source| {
            source
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| ids.contains(&id))
        })
        .collect()
}

fn source_context(item: &Value, batch: &[Value]) -> Result<Option<PremiseContext>, String> {
    let mut marked = Vec::new();
    let mut errors = Vec::new();
    for source in matched_sources(item, batch) {
        match context(source) {
            Ok(Some(_)) => marked.push(source.clone()),
            Ok(None) => {}
            Err(error) => errors.push(error),
        }
    }
    finish_validation_errors(errors)?;
    if related_groups(&marked).len() > 1 {
        return Err(
            "split post-verification results for unrelated premise claims or scopes".to_string(),
        );
    }
    // A valid echo can select an original input. Drift never replaces it.
    let echoed = context(item).ok().flatten();
    let selected = echoed
        .as_ref()
        .and_then(|echo| {
            marked.iter().find(|source| {
                context(source)
                    .ok()
                    .flatten()
                    .is_some_and(|p| p.accepts_echo(echo))
            })
        })
        .or_else(|| marked.first());
    selected.map(context).transpose().map(Option::flatten)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PremiseEquivalenceProof {
    source_id: String,
    reasoning: String,
    locations: Vec<Value>,
}

// Connectivity schedules inspection. A separate code proof for every input
// establishes equivalence without discarding independently authored claims.
fn validate_equivalence(item: &Value, batch: &[Value]) -> Result<(), String> {
    let expected: std::collections::BTreeSet<&str> = matched_sources(item, batch)
        .into_iter()
        .filter_map(finding_id)
        .collect();
    let Some(proofs) = item.get("premise_equivalence").and_then(Value::as_array) else {
        return Err("different premise claims or scopes require premise_equivalence: one object per source_id, with non-empty reasoning proving the same factual premise and concrete disproving locations; otherwise split the results".to_string());
    };
    let mut errors = Vec::new();
    let mut covered = std::collections::BTreeSet::new();
    for (index, proof) in proofs.iter().enumerate() {
        let proof: PremiseEquivalenceProof = match serde_json::from_value(proof.clone()) {
            Ok(proof) => proof,
            Err(_) => {
                errors.push(format!("premise_equivalence[{index}] must contain only string source_id, string reasoning and array locations"));
                continue;
            }
        };
        let id = proof.source_id.trim();
        if !expected.contains(id) {
            errors.push(format!(
                "premise_equivalence[{index}] names unknown source_id '{id}'"
            ));
        }
        if !covered.insert(id.to_string()) {
            errors.push(format!("premise_equivalence repeats source_id '{id}'"));
        }
        if proof.reasoning.trim().is_empty() {
            errors.push(format!(
                "premise_equivalence[{index}] requires non-empty equivalence reasoning"
            ));
        }
        errors.extend(
            super::linux_patch_review::validate_locations_side(
                &proof.locations,
                "premise_equivalence",
                index,
            )
            .err(),
        );
        if !super::linux_patch_review::has_valid_proof_location(
            &serde_json::json!({"locations":proof.locations}),
        ) {
            errors.push(format!(
                "premise_equivalence[{index}] requires concrete disproving code locations"
            ));
        }
    }
    for id in expected {
        if !covered.contains(id) {
            errors.push(format!("premise_equivalence must prove source_id '{id}'"));
        }
    }
    finish_validation_errors(errors)
}

pub(crate) fn validate_post_item(
    item: &Value,
    batch: &[Value],
    is_finding: bool,
) -> Result<(), String> {
    let mut errors = Vec::new();
    let inherited = match source_context(item, batch) {
        Ok(context) => context,
        Err(error) => {
            errors.push(error);
            None
        }
    };
    if inherited.is_none() {
        match context(item) {
            Ok(Some(_)) => errors.push(
                "post-verification premise_context must match its input candidates".to_string(),
            ),
            Err(error) => errors.push(error),
            Ok(None) => {}
        }
    }
    if !is_finding {
        if let Some(first) = inherited.as_ref()
            && matched_sources(item, batch).into_iter().any(|source| {
                context(source)
                    .ok()
                    .flatten()
                    .is_some_and(|other| other != *first)
            })
        {
            errors.extend(validate_equivalence(item, batch).err().map(|error| {
                format!("split dismissals by premise claim and scope or prove every input: {error}")
            }));
        }
        return finish_validation_errors(errors);
    }
    let kind = item.get("finding_kind").filter(|v| !v.is_null());
    let kind: Option<FindingKind> = match kind.map(|kind| serde_json::from_value(kind.clone())) {
        Some(Ok(kind)) => Some(kind),
        Some(Err(_)) => {
            errors.push("finding_kind must be false_premise, bug, or other".to_string());
            None
        }
        None => {
            if inherited.is_some() {
                errors.push("findings resolving premise_conflict require finding_kind (false_premise, bug, or other)".to_string());
            }
            None
        }
    };
    if kind == Some(FindingKind::FalsePremise) {
        if let Some(first) = inherited.as_ref()
            && matched_sources(item, batch).into_iter().any(|source| {
                context(source)
                    .ok()
                    .flatten()
                    .is_some_and(|other| other.claim != first.claim)
            })
        {
            errors.extend(validate_equivalence(item, batch).err().map(|error| {
                format!(
                    "split false_premise findings by premise claim or prove every input: {error}"
                )
            }));
        }
        if item.get("preexisting").and_then(Value::as_bool) == Some(true) {
            errors.push("false_premise findings cannot be preexisting".to_string());
        }
        if inherited.is_none() || !super::linux_patch_review::has_valid_proof_location(item) {
            errors.push("false_premise findings require premise_conflict input and concrete disproving locations".to_string());
        }
        if !item
            .get("severity")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("High"))
        {
            errors.push("confirmed false_premise findings must have severity High".to_string());
        }
    }
    finish_validation_errors(errors)
}

pub(crate) fn inherit_post_context(item: &mut Value, batch: &[Value]) {
    let inherited = source_context(item, batch).ok().flatten();
    let references: std::collections::BTreeSet<String> = matched_sources(item, batch)
        .into_iter()
        .flat_map(|source| source_ids(source, "premise_source_ids"))
        .map(str::to_string)
        .collect();
    if let Some(map) = item.as_object_mut() {
        map.remove("premise_context");
        map.remove("premise_source_ids");
        // Equivalence proof is validation-only; full model output stays in private logs.
        map.remove("premise_equivalence");
        if let Some(premise) = inherited {
            map.insert("premise_context".to_string(), serde_json::json!(premise));
            map.insert(
                "premise_source_ids".to_string(),
                serde_json::json!(references),
            );
        }
    }
}

/// Keep the complete verdict in the review map. The public copy may
/// reference resolved evidence by ID but cannot inherit private text.
pub(crate) fn strip_private_context(item: &mut Value, batch: &[Value]) {
    if item.get("premise_context").is_some()
        && matched_sources(item, batch)
            .iter()
            .any(|source| source.get("preexisting").and_then(Value::as_bool) == Some(true))
        && let Some(map) = item.as_object_mut()
    {
        map.remove("premise_context");
    }
}

fn expanded_ids(item: &Value, clusters: &[Value]) -> Vec<String> {
    let mut expanded = item.clone();
    super::linux_patch_review::expand_item_source_ids(&mut expanded, &|id| {
        clusters
            .iter()
            .find(|cluster| cluster.get("id").and_then(Value::as_str).map(str::trim) == Some(id))
    });
    source_ids(&expanded, "source_ids")
        .into_iter()
        .map(str::to_owned)
        .collect()
}

type CandidatePremises<'a> = std::collections::BTreeMap<&'a str, Option<PremiseContext>>;

fn route_context(
    item: &Value,
    clusters: &[Value],
    candidates: &CandidatePremises<'_>,
) -> Result<Option<PremiseContext>, String> {
    let ids = expanded_ids(item, clusters);
    let marked: Vec<(&str, &PremiseContext)> = ids
        .iter()
        .filter_map(|id| {
            candidates
                .get(id.as_str())
                .and_then(Option::as_ref)
                .map(|p| (id.as_str(), p))
        })
        .collect();
    let Some((_, first)) = marked.first() else {
        return context(item);
    };
    let mut errors = Vec::new();
    for (id, premise) in &marked {
        if premise.scope != first.scope {
            errors.push(format!("split verification results for different premise scopes; raw candidate '{id}' must retain its own scope"));
        }
        if premise.claim != first.claim {
            errors.push(format!("split verification results for different premise claims; raw candidate '{id}' must retain its own claim"));
        }
    }
    finish_validation_errors(errors)?;
    Ok(Some((*first).clone()))
}

fn validate_route(
    item: &Value,
    pending: bool,
    clusters: &[Value],
    candidates: &CandidatePremises<'_>,
) -> Result<(), String> {
    let ids = expanded_ids(item, clusters);
    let marked: Vec<&String> = ids
        .iter()
        .filter(|id| matches!(candidates.get(id.as_str()), Some(Some(_))))
        .collect();
    let mut errors = Vec::new();
    let premise = match route_context(item, clusters, candidates) {
        Ok(p) => p,
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let is_conflict = item.get("signal_reason").and_then(Value::as_str) == Some(SIGNAL_REASON);
    if !pending || !is_conflict {
        if is_conflict
            || premise.is_some()
            || has_premise_sources(item)
            || item.get("finding_kind").and_then(Value::as_str) == Some("false_premise")
            || !marked.is_empty()
        {
            errors.push("route marked author premise disputes to inconclusive_concerns with signal_reason 'premise_conflict'".to_string());
        }
        return finish_validation_errors(errors);
    }
    if premise.is_none() && errors.is_empty() {
        errors.push("premise_conflict requires a non-empty premise_context".to_string());
    }
    let evidence = match validate_pending(item) {
        Ok(ids) => ids,
        Err(e) => {
            errors.push(e);
            Default::default()
        }
    };
    for id in marked {
        if !evidence.contains(id.as_str()) {
            errors.push(format!(
                "premise_source_ids must include marked input '{id}' after cluster expansion"
            ));
        }
    }
    let mut echoes_marked_evidence = false;
    let mut discovers_owned_premise = false;
    for id in evidence {
        match candidates.get(id) {
            None => errors.push(format!(
                "premise_source_ids contains unknown raw candidate '{id}' in this review"
            )),
            Some(Some(original)) => {
                echoes_marked_evidence |= premise.as_ref().is_some_and(|p| original.accepts_echo(p))
            }
            Some(None) => discovers_owned_premise |= ids.iter().any(|owned| owned == id),
        }
    }
    if premise.is_some() && !echoes_marked_evidence && !discovers_owned_premise {
        errors.push("premise_context must match a referenced marked claim and scope or cite an unmarked candidate owned by this shard".to_string());
    }
    finish_validation_errors(errors)
}

fn validate_routes(
    output: &VerificationOutput,
    clusters: &[Value],
    candidates: &CandidatePremises<'_>,
) -> Result<(), String> {
    let mut errors = Vec::new();
    for (collection, items) in [
        ("findings", &output.findings),
        ("dismissed_concerns", &output.dismissed_concerns),
        ("inconclusive_concerns", &output.inconclusive_concerns),
    ] {
        for (idx, item) in items.iter().enumerate() {
            errors.extend(
                validate_route(
                    item,
                    collection == "inconclusive_concerns",
                    clusters,
                    candidates,
                )
                .err()
                .map(|e| format!("{collection}[{idx}]: {e}")),
            );
        }
    }
    for id in &output.dismissed_ids {
        let item = serde_json::json!({"source_ids": [id]});
        errors.extend(
            validate_route(&item, false, clusters, candidates)
                .err()
                .map(|e| format!("dismissed_ids '{id}': {e}")),
        );
    }
    finish_validation_errors(errors)
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum PremiseGroupKey {
    Context(String, String),
    Raw(String),
    Cluster(String),
}

fn premise_group_keys(item: &Value) -> Vec<PremiseGroupKey> {
    if item.get("signal_reason").and_then(Value::as_str) != Some(SIGNAL_REASON) {
        return Vec::new();
    }
    let Ok(Some(premise)) = context(item) else {
        return Vec::new();
    };
    let mut keys = vec![PremiseGroupKey::Context(premise.claim, premise.scope)];
    for key in ["premise_source_ids", "source_ids"] {
        keys.extend(
            source_ids(item, key)
                .into_iter()
                .map(|id| PremiseGroupKey::Raw(id.to_string())),
        );
    }
    keys.extend(
        source_ids(item, "cluster_ids")
            .into_iter()
            .map(|id| PremiseGroupKey::Cluster(id.to_string())),
    );
    keys
}

fn group_root(parents: &mut [usize], index: usize) -> usize {
    let mut root = index;
    while parents[root] != root {
        root = parents[root];
    }
    let mut current = index;
    while parents[current] != root {
        let next = parents[current];
        parents[current] = root;
        current = next;
    }
    root
}

/// Evidence and cluster edges connect independently worded premise disputes.
pub(crate) fn related_groups(items: &[Value]) -> Vec<Vec<Value>> {
    let mut parents: Vec<usize> = (0..items.len()).collect();
    let mut by_key = std::collections::BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        for key in premise_group_keys(item) {
            if let Some(previous) = by_key.insert(key, index) {
                let a = group_root(&mut parents, previous);
                let b = group_root(&mut parents, index);
                parents[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups: std::collections::BTreeMap<usize, Vec<Value>> =
        std::collections::BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        groups
            .entry(group_root(&mut parents, index))
            .or_default()
            .push(item.clone());
    }
    groups.into_values().collect()
}
