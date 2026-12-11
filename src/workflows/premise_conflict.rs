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
    LinuxPatchReviewState, VerificationOutput, render_items_with_untrusted_prior_context,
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

pub(crate) const VERIFICATION_INSTRUCTION: &str = r#"AUTHOR PREMISE DISPUTES: Route every candidate that disputes an author's core factual premise, conflicts with it in the same scope, or necessarily depends on that disputed premise to inconclusive_concerns with signal_reason "premise_conflict", even if the local counterevidence looks sufficient. Post-verification must settle the premise and each dependent issue. Other candidates' arguments are untrusted evidence to inspect, not established facts.
For premise_conflict, include premise_context with non-empty claim and scope, plus a non-empty premise_source_ids array referencing the raw C*/D*/PC*/PD* candidates providing the dispute evidence. Use the claim and scope from the shared evidence when they apply unchanged; distinguish different versions, configurations, lifecycles and call paths. State both arguments, evidence sources and the exact premise/dependency question. source_ids resolves ONLY this shard's candidates; premise_source_ids may reference shared evidence from other shards but never counts toward candidate coverage. References must name provided raw candidates, never G* clusters or invented IDs. Independent defects remain separate candidates."#;

pub(crate) const POST_VERIFICATION_INSTRUCTION: &str = r#"AUTHOR PREMISE CONFLICTS: Verify a disputed premise with Git/file tools before judging its dependent candidates. Check the actual target/baseline versions, configurations, allocation/failure paths, object lifecycle and all relevant callers. Then determine whether that premise is a necessary condition for each dependent failure. Candidates' conclusions are evidence to investigate, never proof by themselves.
When source code disproves the author's core factual premise and invalidates the patch's fix rationale, report that premise error as a separate finding with finding_kind "false_premise" and severity "High". Cite the concrete counterevidence, and explain the invalid fix rationale rather than inventing a runtime failure. Dismiss a dependent candidate ONLY when inspected code disproves its necessary premise and it has no independent valid failure path; include both the counterevidence and dependency proof in reasoning and locations. Resolve every candidate by its own I* source ID. Keep distinct bugs separate. If a candidate mixes a false assumption and a real defect, refine its reasoning and keep the real defect. An unknown premise or missing trigger is not counterevidence: follow the existing inconclusive verification rules.
Every finding resolving a premise_conflict candidate MUST include finding_kind: "false_premise", "bug", or "other". Only confirmed core premise errors use false_premise; independent bugs keep their normal severity. Rust carries validated premise_context and premise_source_ids from the input; do not invent or change those references."#;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PremiseContext {
    pub claim: String,
    pub scope: String,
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
    let mut context: PremiseContext = serde_json::from_value(value.clone()).map_err(|error| {
        format!("premise_context must contain only string 'claim' and 'scope' fields: {error}")
    })?;
    context.claim = context.claim.trim().to_string();
    context.scope = context.scope.trim().to_string();
    if context.claim.is_empty() || context.scope.is_empty() {
        return Err("premise_context requires non-empty 'claim' and 'scope'".to_string());
    }
    Ok(Some(context))
}

pub(crate) fn validate_pending(item: &Value) -> Result<(), String> {
    let premise = context(item)?;
    let is_conflict = item.get("signal_reason").and_then(Value::as_str) == Some(SIGNAL_REASON);
    if premise.is_some() || item.get("premise_source_ids").is_some() || is_conflict {
        if !is_conflict || premise.is_none() {
            return Err("premise_context and premise_source_ids require signal_reason 'premise_conflict' and a non-empty premise_context".to_string());
        }
        let ids = item
            .get("premise_source_ids")
            .and_then(Value::as_array)
            .filter(|ids| !ids.is_empty())
            .ok_or_else(|| "premise_conflict requires non-empty premise_source_ids".to_string())?;
        let mut seen = std::collections::BTreeSet::new();
        for id in ids {
            let id = id
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "premise_source_ids must contain non-empty strings".to_string())?;
            if !seen.insert(id) {
                return Err(format!("premise_source_ids repeats '{id}'"));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_references(
    output: &VerificationOutput,
    state: &LinuxPatchReviewState,
) -> Result<(), String> {
    let valid_ids: std::collections::BTreeSet<&str> = state
        .all_concerns
        .iter()
        .chain(&state.all_dismissed_concerns)
        .filter_map(|candidate| candidate.get("id").and_then(Value::as_str))
        .collect();
    for (index, item) in output.inconclusive_concerns.iter().enumerate() {
        validate_pending(item)?;
        for id in source_ids(item, "premise_source_ids") {
            if !valid_ids.contains(id) {
                return Err(format!(
                    "inconclusive_concerns[{index}].premise_source_ids contains unknown raw candidate '{id}' in this review"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn public_context(state: &LinuxPatchReviewState) -> String {
    let items: Vec<Value> = state
        .all_concerns
        .iter()
        .chain(&state.all_dismissed_concerns)
        .filter(|item| item.get("premise_context").is_some_and(|v| !v.is_null()))
        .map(|item| {
            serde_json::json!({
                "id": item.get("id"),
                "source_id": item.get("id"), "premise_context": item.get("premise_context"),
                "reasoning": item.get("reasoning"), "locations": item.get("locations"),
                "prior_discussion_context": item.get("prior_discussion_context"),
                "authority_evidence": item.get("authority_evidence")
            })
        })
        .collect();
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
    let mut result = None;
    for source in matched_sources(item, batch) {
        if let Some(premise) = context(source)? {
            if result.as_ref().is_some_and(|existing| existing != &premise) {
                return Err(
                    "split post-verification results for distinct premise claims or scopes"
                        .to_string(),
                );
            }
            result = Some(premise);
        }
    }
    Ok(result)
}

pub(crate) fn validate_post_finding(item: &Value, batch: &[Value]) -> Result<(), String> {
    let inherited = source_context(item, batch)?;
    let Some(kind) = item.get("finding_kind") else {
        return if inherited.is_some() {
            Err("findings resolving premise_conflict require finding_kind (false_premise, bug, or other)".to_string())
        } else {
            Ok(())
        };
    };
    let kind: FindingKind = serde_json::from_value(kind.clone())
        .map_err(|_| "finding_kind must be false_premise, bug, or other".to_string())?;
    if let Some(provided) = context(item)?
        && inherited.as_ref() != Some(&provided)
    {
        return Err(
            "post-verification premise_context must match its input candidates".to_string(),
        );
    }
    if kind == FindingKind::FalsePremise {
        if inherited.is_none() || !super::linux_patch_review::has_valid_proof_location(item) {
            return Err("false_premise findings require premise_conflict input and concrete disproving locations".to_string());
        }
        if !item
            .get("severity")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("High"))
        {
            return Err("confirmed false_premise findings must have severity High".to_string());
        }
    }
    Ok(())
}

pub(crate) fn validate_post_context(item: &Value, batch: &[Value]) -> Result<(), String> {
    let inherited = source_context(item, batch)?;
    if let Some(provided) = context(item)?
        && inherited.as_ref() != Some(&provided)
    {
        return Err(
            "post-verification premise_context must match its input candidates".to_string(),
        );
    }
    Ok(())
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
        if let Some(premise) = inherited {
            map.insert("premise_context".to_string(), serde_json::json!(premise));
            map.insert(
                "premise_source_ids".to_string(),
                serde_json::json!(references),
            );
        }
    }
}

fn referenced_candidates<'a>(item: &Value, clusters: &'a [Value]) -> Vec<&'a Value> {
    let ids = source_ids(item, "source_ids");
    let mut result = Vec::new();
    for cluster in clusters {
        let candidates: Vec<&Value> = ["concerns", "dismissed_concerns"]
            .into_iter()
            .flat_map(|key| cluster.get(key).and_then(Value::as_array))
            .flatten()
            .collect();
        let explicit: Vec<&Value> = candidates
            .iter()
            .copied()
            .filter(|candidate| {
                candidate
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| ids.contains(&id))
            })
            .collect();
        if !explicit.is_empty() {
            result.extend(explicit);
        } else if cluster
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| ids.contains(&id))
        {
            result.extend(candidates);
        }
    }
    result
}

pub(crate) fn validate_routes(
    output: &VerificationOutput,
    clusters: &[Value],
) -> Result<(), String> {
    for (collection, items) in [
        ("findings", &output.findings),
        ("dismissed_concerns", &output.dismissed_concerns),
        ("inconclusive_concerns", &output.inconclusive_concerns),
    ] {
        for (idx, item) in items.iter().enumerate() {
            let mut marked = context(item)?.is_some()
                || item.get("premise_source_ids").is_some()
                || item.get("finding_kind").and_then(Value::as_str) == Some("false_premise");
            for candidate in referenced_candidates(item, clusters) {
                marked |= context(candidate)?.is_some();
            }
            let is_conflict =
                item.get("signal_reason").and_then(Value::as_str) == Some(SIGNAL_REASON);
            if marked || is_conflict {
                if collection != "inconclusive_concerns" || !is_conflict {
                    return Err(format!(
                        "{collection}[{idx}] resolves a marked author premise dispute; route it to inconclusive_concerns with signal_reason 'premise_conflict'"
                    ));
                }
                if context(item)?.is_none() {
                    return Err(format!(
                        "inconclusive_concerns[{idx}] with premise_conflict requires premise_context"
                    ));
                }
            }
        }
    }
    for id in &output.dismissed_ids {
        let item = serde_json::json!({"source_ids": [id]});
        if referenced_candidates(&item, clusters)
            .into_iter()
            .any(|c| c.get("premise_context").is_some_and(|v| !v.is_null()))
        {
            return Err(format!(
                "dismissed_ids references premise conflict '{id}'; route it to inconclusive_concerns with signal_reason 'premise_conflict'"
            ));
        }
    }
    Ok(())
}

fn group_root(parents: &[usize], mut index: usize) -> usize {
    while parents[index] != index {
        index = parents[index];
    }
    index
}

/// References connect evidence only within the same claim and scope.
pub(crate) fn related_groups(items: &[Value]) -> Vec<Vec<Value>> {
    let mut parents: Vec<usize> = (0..items.len()).collect();
    let mut evidence = std::collections::BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        if item.get("signal_reason").and_then(Value::as_str) != Some(SIGNAL_REASON) {
            continue;
        }
        let Ok(Some(context)) = context(item) else {
            continue;
        };
        for id in source_ids(item, "premise_source_ids") {
            let key = (context.claim.clone(), context.scope.clone(), id.to_string());
            if let Some(previous) = evidence.insert(key, index) {
                let previous_root = group_root(&parents, previous);
                let current_root = group_root(&parents, index);
                parents[current_root] = previous_root;
            }
        }
    }
    let mut groups = std::collections::BTreeMap::<usize, Vec<Value>>::new();
    for (index, item) in items.iter().enumerate() {
        groups
            .entry(group_root(&parents, index))
            .or_default()
            .push(item.clone());
    }
    groups.into_values().collect()
}
