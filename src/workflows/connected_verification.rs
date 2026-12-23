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

//! Connected-component grouping for verification shards and shared
//! post-verification stages.
//!
//! `deduplication` and `verification` can link distinct clusters via
//! `related_clusters` when they share a disputed factual premise, codebase
//! invariant, or contradictory dismissal (`D*`/`PD*`). This module keeps
//! linked clusters in the same verification shard and groups connected
//! `inconclusive_concerns` into one shared `post-verification` stage so
//! coupled verdicts are settled together instead of independently.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            self.parent[hi] = lo;
        }
    }
}

fn string_array_values(item: &Value, key: &str) -> Vec<String> {
    item.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Groups candidate clusters into verification shards while keeping clusters
/// connected via `related_clusters` together in the same shard.
///
/// When no cluster carries `related_clusters`, every cluster is a singleton
/// component and partitioning matches the existing balanced file-sorted
/// sharding identically.
pub fn batch_clusters_by_components<F>(
    clusters: &[Value],
    max_shard_size: usize,
    max_stages: usize,
    sort_key: F,
) -> Vec<Vec<Value>>
where
    F: Fn(&Value) -> String,
{
    if clusters.is_empty() {
        return Vec::new();
    }
    let max_shard_size = max_shard_size.max(1);
    if clusters.len() <= max_shard_size || max_stages <= 1 {
        return vec![clusters.to_vec()];
    }

    let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(clusters.len());
    for (idx, cluster) in clusters.iter().enumerate() {
        if let Some(cid) = cluster
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            id_to_idx.entry(cid.to_string()).or_insert(idx);
        }
    }

    let mut uf = UnionFind::new(clusters.len());
    let mut has_links = false;
    for (idx, cluster) in clusters.iter().enumerate() {
        for rel in string_array_values(cluster, "related_clusters") {
            if let Some(&target_idx) = id_to_idx.get(&rel)
                && target_idx != idx
            {
                uf.union(idx, target_idx);
                has_links = true;
            }
        }
    }

    if !has_links {
        let mut indexed: Vec<(usize, Value)> = clusters.iter().cloned().enumerate().collect();
        indexed.sort_by(|(idx_a, a), (idx_b, b)| {
            sort_key(a).cmp(&sort_key(b)).then_with(|| idx_a.cmp(idx_b))
        });
        let sorted: Vec<Value> = indexed.into_iter().map(|(_, v)| v).collect();
        return split_balanced_slices(&sorted, max_shard_size, max_stages);
    }

    let mut grouped: BTreeMap<usize, Vec<(String, usize, Value)>> = BTreeMap::new();
    for (idx, cluster) in clusters.iter().enumerate() {
        let root = uf.find(idx);
        grouped
            .entry(root)
            .or_default()
            .push((sort_key(cluster), idx, cluster.clone()));
    }

    let mut components: Vec<(String, usize, Vec<Value>)> = grouped
        .into_values()
        .map(|mut members| {
            members.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let lead_key = members.first().map(|m| m.0.clone()).unwrap_or_default();
            let lead_idx = members.first().map(|m| m.1).unwrap_or(0);
            let values = members.into_iter().map(|(_, _, v)| v).collect();
            (lead_key, lead_idx, values)
        })
        .collect();
    components.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let target_shards = clusters
        .len()
        .div_ceil(max_shard_size)
        .min(max_stages)
        .min(components.len())
        .max(1);
    if target_shards == 1 {
        let flat = components.into_iter().flat_map(|(_, _, v)| v).collect();
        return vec![flat];
    }

    pack_components_into_shards(components, target_shards)
}

fn split_balanced_slices(
    sorted: &[Value],
    max_shard_size: usize,
    max_stages: usize,
) -> Vec<Vec<Value>> {
    let total = sorted.len();
    let num_shards = total.div_ceil(max_shard_size).min(max_stages).max(1);
    let base_size = total / num_shards;
    let remainder = total % num_shards;

    let mut batches = Vec::with_capacity(num_shards);
    let mut offset = 0;
    for shard_idx in 0..num_shards {
        let extra = usize::from(shard_idx < remainder);
        let size = base_size + extra;
        batches.push(sorted[offset..offset + size].to_vec());
        offset += size;
    }
    batches
}

fn pack_components_into_shards(
    components: Vec<(String, usize, Vec<Value>)>,
    target_shards: usize,
) -> Vec<Vec<Value>> {
    let mut shards: Vec<Vec<Value>> = Vec::with_capacity(target_shards);
    let mut remaining_items: usize = components.iter().map(|(_, _, v)| v.len()).sum();
    let mut iter = components.into_iter().peekable();
    let mut remaining_components = iter.len();

    for shard_idx in 0..target_shards {
        let shards_left = target_shards - shard_idx;
        if shards_left == 1 {
            let mut last = Vec::new();
            for (_, _, vals) in iter.by_ref() {
                last.extend(vals);
            }
            if !last.is_empty() {
                shards.push(last);
            }
            break;
        }
        let target_size = remaining_items.div_ceil(shards_left);
        let mut current = Vec::new();
        while let Some((_, _, vals)) = iter.peek() {
            let next_len = vals.len();
            // Always take at least one component; stop once adding another
            // would overshoot the balanced target while leaving enough
            // components to keep remaining shards non-empty.
            if !current.is_empty()
                && (remaining_components < shards_left || current.len() + next_len > target_size)
            {
                break;
            }
            if let Some((_, _, taken)) = iter.next() {
                remaining_items = remaining_items.saturating_sub(taken.len());
                remaining_components = remaining_components.saturating_sub(1);
                current.extend(taken);
            }
        }
        if !current.is_empty() {
            shards.push(current);
        }
    }
    shards
}

/// Groups `inconclusive_concerns` into `post-verification` batches so items
/// linked directly (via `cluster_ids` / `related_cluster_ids` / shared
/// `source_ids`) or transitively (e.g., two concerns both referencing the same
/// dismissal cluster `G1`) share a single `post-verification` stage.
///
/// Unconnected items keep dedicated 1-item stages whenever the number of
/// connected components fits within `max_stages`. When component count exceeds
/// `max_stages`, highest-severity components receive dedicated stages and the
/// lowest-severity components are packed whole into the tail stages without
/// splitting any connected component.
pub fn batch_inconclusive_by_components<F>(
    inconclusive_concerns: &[Value],
    max_stages: usize,
    severity_rank: F,
) -> Vec<Vec<Value>>
where
    F: Fn(&Value) -> u8,
{
    if inconclusive_concerns.is_empty() {
        return Vec::new();
    }
    if max_stages <= 1 {
        return vec![inconclusive_concerns.to_vec()];
    }

    let mut uf = UnionFind::new(inconclusive_concerns.len());
    let mut first_owner_by_key: HashMap<String, usize> = HashMap::new();

    for (idx, item) in inconclusive_concerns.iter().enumerate() {
        let mut keys = BTreeSet::new();
        for cid in string_array_values(item, "cluster_ids") {
            keys.insert(format!("cluster:{cid}"));
        }
        for rel in string_array_values(item, "related_cluster_ids") {
            keys.insert(format!("cluster:{rel}"));
        }
        for sid in string_array_values(item, "source_ids") {
            keys.insert(format!("source:{sid}"));
        }
        for key in keys {
            if let Some(&first_idx) = first_owner_by_key.get(&key) {
                uf.union(first_idx, idx);
            } else {
                first_owner_by_key.insert(key, idx);
            }
        }
    }

    let mut grouped: BTreeMap<usize, Vec<(usize, Value)>> = BTreeMap::new();
    for (idx, item) in inconclusive_concerns.iter().enumerate() {
        let root = uf.find(idx);
        grouped.entry(root).or_default().push((idx, item.clone()));
    }

    let mut components: Vec<(u8, usize, Vec<Value>)> = grouped
        .into_values()
        .map(|mut members| {
            members.sort_by_key(|(idx, _)| *idx);
            let first_idx = members.first().map(|(idx, _)| *idx).unwrap_or(0);
            let max_sev = members
                .iter()
                .map(|(_, item)| severity_rank(item))
                .max()
                .unwrap_or(0);
            let items = members.into_iter().map(|(_, item)| item).collect();
            (max_sev, first_idx, items)
        })
        .collect();

    if components.len() <= max_stages {
        components.sort_by_key(|(_, first_idx, _)| *first_idx);
        return components.into_iter().map(|(_, _, items)| items).collect();
    }

    components.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let total = components.len();
    let extra = total - max_stages;
    let tail_stages = extra.min(max_stages);
    let solo_stages = max_stages - tail_stages;

    let mut batches = Vec::with_capacity(max_stages);
    for (_, _, items) in components.iter().take(solo_stages) {
        batches.push(items.clone());
    }

    let remaining = &components[solo_stages..];
    let rem_len = remaining.len();
    let base_size = rem_len / tail_stages;
    let remainder = rem_len % tail_stages;

    let mut offset = 0;
    for stage_idx in 0..tail_stages {
        let extra_one = usize::from(stage_idx >= tail_stages - remainder);
        let size = base_size + extra_one;
        let mut merged = Vec::new();
        for (_, _, items) in &remaining[offset..offset + size] {
            merged.extend(items.iter().cloned());
        }
        batches.push(merged);
        offset += size;
    }

    batches
}

/// Collects linked dismissal clusters referenced by `batch`'s
/// `related_cluster_ids` that are not already represented by `batch`'s own
/// `cluster_ids`, so shared `post-verification` can inspect counter-evidence
/// from dismissals kept in `dismissed_ids`.
pub fn collect_related_dismissal_clusters(batch: &[Value], all_clusters: &[Value]) -> Vec<Value> {
    let mut owned_clusters: BTreeSet<String> = BTreeSet::new();
    let mut related_clusters: BTreeSet<String> = BTreeSet::new();

    for item in batch {
        for cid in string_array_values(item, "cluster_ids") {
            owned_clusters.insert(cid);
        }
        for rel in string_array_values(item, "related_cluster_ids") {
            related_clusters.insert(rel);
        }
    }

    let mut out = Vec::new();
    for gid in related_clusters {
        if owned_clusters.contains(&gid) {
            continue;
        }
        let Some(cluster) = all_clusters
            .iter()
            .find(|c| c.get("id").and_then(Value::as_str).map(str::trim) == Some(gid.as_str()))
        else {
            continue;
        };
        let Some(dismissals) = cluster
            .get("dismissed_concerns")
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty())
        else {
            continue;
        };
        let title = cluster
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        out.push(json!({
            "cluster_id": gid,
            "title": title,
            "dismissed_concerns": dismissals,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sev_rank(v: &Value) -> u8 {
        match v
            .get("estimated_severity")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "critical" => 4,
            "high" => 3,
            "medium" => 2,
            "low" => 1,
            _ => 0,
        }
    }

    fn cluster_file(c: &Value) -> String {
        c.get("file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn clusters_connected_across_files_stay_in_same_verification_shard() {
        let clusters = vec![
            json!({"id": "G1", "file": "a.c", "related_clusters": ["G6"]}),
            json!({"id": "G2", "file": "b.c"}),
            json!({"id": "G3", "file": "c.c"}),
            json!({"id": "G4", "file": "d.c"}),
            json!({"id": "G5", "file": "e.c"}),
            json!({"id": "G6", "file": "z.c", "related_clusters": ["G1"]}),
        ];
        let shards = batch_clusters_by_components(&clusters, 5, 4, cluster_file);
        assert_eq!(shards.len(), 2);
        let shard_with_g1 = shards
            .iter()
            .find(|s| s.iter().any(|c| c["id"] == "G1"))
            .expect("G1 present");
        assert!(
            shard_with_g1.iter().any(|c| c["id"] == "G6"),
            "G6 linked to G1 must stay in the same shard: {shards:?}"
        );
    }

    #[test]
    fn inconclusive_concerns_linked_via_shared_dismissal_cluster_share_batch() {
        let items = vec![
            json!({
                "id": "I1",
                "estimated_severity": "High",
                "cluster_ids": ["G2"],
                "related_cluster_ids": ["G1"],
            }),
            json!({
                "id": "I2",
                "estimated_severity": "Medium",
                "cluster_ids": ["G4"],
            }),
            json!({
                "id": "I3",
                "estimated_severity": "High",
                "cluster_ids": ["G3"],
                "related_cluster_ids": ["G1"],
            }),
        ];
        let batches = batch_inconclusive_by_components(&items, 10, sev_rank);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[0][0]["id"], "I1");
        assert_eq!(batches[0][1]["id"], "I3");
        assert_eq!(batches[1].len(), 1);
        assert_eq!(batches[1][0]["id"], "I2");
    }

    #[test]
    fn component_is_never_split_when_exceeding_max_post_verification_stages() {
        let mut items = vec![
            json!({"id": "I1", "estimated_severity": "Low", "cluster_ids": ["G1"], "related_cluster_ids": ["G2"]}),
            json!({"id": "I2", "estimated_severity": "Low", "cluster_ids": ["G2"], "related_cluster_ids": ["G1"]}),
        ];
        for i in 3..=14 {
            items.push(json!({
                "id": format!("I{i}"),
                "estimated_severity": "High",
                "cluster_ids": [format!("G{i}")],
            }));
        }
        let batches = batch_inconclusive_by_components(&items, 10, sev_rank);
        assert_eq!(batches.len(), 10);
        let batch_with_i1 = batches
            .iter()
            .find(|b| b.iter().any(|v| v["id"] == "I1"))
            .expect("I1 present");
        assert!(batch_with_i1.iter().any(|v| v["id"] == "I2"));
    }

    #[test]
    fn collect_related_dismissal_clusters_skips_owned_and_concern_only_clusters() {
        let all_clusters = vec![
            json!({
                "id": "G1",
                "title": "nodeinfo preallocated",
                "concerns": [],
                "dismissed_concerns": [{"id": "D1", "description": "never NULL"}],
            }),
            json!({
                "id": "G2",
                "title": "stat leak",
                "concerns": [{"id": "C1"}],
                "dismissed_concerns": [],
            }),
            json!({
                "id": "G3",
                "title": "unrelated concern",
                "concerns": [{"id": "C2"}],
                "dismissed_concerns": [],
            }),
        ];
        let batch = vec![json!({
            "id": "I1",
            "cluster_ids": ["G2"],
            "related_cluster_ids": ["G1", "G2", "G3"],
        })];
        let ctx = collect_related_dismissal_clusters(&batch, &all_clusters);
        assert_eq!(ctx.len(), 1);
        assert_eq!(ctx[0]["cluster_id"], "G1");
    }

    #[test]
    fn batch_clusters_by_components_clamps_zero_max_shard_size() {
        let unconnected = vec![
            json!({"id": "G1", "file": "a.c"}),
            json!({"id": "G2", "file": "b.c"}),
            json!({"id": "G3", "file": "c.c"}),
        ];
        let shards = batch_clusters_by_components(&unconnected, 0, 4, cluster_file);
        assert_eq!(shards.len(), 3);

        let connected = vec![
            json!({"id": "G1", "file": "a.c", "related_clusters": ["G3"]}),
            json!({"id": "G2", "file": "b.c"}),
            json!({"id": "G3", "file": "c.c", "related_clusters": ["G1"]}),
        ];
        let shards = batch_clusters_by_components(&connected, 0, 4, cluster_file);
        assert_eq!(shards.len(), 2);
        let shard_with_g1 = shards
            .iter()
            .find(|s| s.iter().any(|c| c["id"] == "G1"))
            .expect("G1 present");
        assert!(shard_with_g1.iter().any(|c| c["id"] == "G3"));
    }
}
