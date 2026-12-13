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

//! Fast, localized vector-space comparison and deduplication for pre-existing bugs.
//!
//! Extracts weighted sparse feature vectors from bug descriptions, affected source
//! files, directory hierarchies, subsystem identifiers, and code symbols to perform
//! sub-millisecond candidate retrieval before LLM verification.

use crate::db::{Bug, BugVectorEntry};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Minimum similarity threshold for candidate match consideration.
pub const DEFAULT_SIMILARITY_THRESHOLD: f32 = 0.15;

/// Default top N candidates to retrieve for LLM deduplication.
pub const DEFAULT_TOP_CANDIDATES: usize = 20;

/// Normalized sparse vector representation of a bug's semantic and localized features.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BugVector {
    /// Normalized feature weights mapped by token.
    pub features: HashMap<String, f32>,
}

impl BugVector {
    /// Creates a new empty bug vector.
    pub fn new() -> Self {
        Self {
            features: HashMap::new(),
        }
    }

    /// Serializes the vector to a JSON string for database persistence.
    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.features).unwrap_or_else(|_| "{}".to_string())
    }

    /// Deserializes the vector from a JSON string.
    pub fn from_json(json_str: &str) -> Option<Self> {
        let features: HashMap<String, f32> = serde_json::from_str(json_str).ok()?;
        Some(Self { features })
    }

    /// Computes the cosine similarity between two normalized bug vectors.
    ///
    /// Since the vectors are pre-normalized to unit length (L2 norm = 1),
    /// cosine similarity is simply the dot product of common features.
    pub fn cosine_similarity(&self, other: &BugVector) -> f32 {
        let (smaller, larger) = if self.features.len() < other.features.len() {
            (&self.features, &other.features)
        } else {
            (&other.features, &self.features)
        };

        let mut dot_product = 0.0f32;
        for (term, weight) in smaller {
            if let Some(other_weight) = larger.get(term) {
                dot_product += weight * other_weight;
            }
        }

        dot_product.clamp(0.0, 1.0)
    }
}

impl Default for BugVector {
    fn default() -> Self {
        Self::new()
    }
}

/// A ranked candidate match from vector similarity search.
#[derive(Debug, Clone)]
pub struct CandidateMatch {
    /// The matched known pre-existing bug.
    pub bug: Bug,
    /// The computed similarity score (0.0 to 1.0).
    pub similarity: f32,
}

/// A scored candidate bug ID from sparse vector similarity search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CandidateScore {
    /// Database row ID of the matched bug.
    pub bug_id: i64,
    /// Computed cosine similarity score (0.0 to 1.0).
    pub similarity: f32,
}

/// Result of scoring lightweight stored bug vectors before hydrating candidates.
#[derive(Debug, Clone, Default)]
pub struct ScoredVectorEntries {
    /// Stored vectors whose similarity met the threshold.
    pub matches: Vec<CandidateScore>,
    /// Bug IDs whose stored vector was absent or unparseable and require
    /// hydration to extract a fallback vector from bug fields.
    pub fallback_ids: Vec<i64>,
}

/// Generates a normalized sparse feature vector for a bug given its problem description,
/// locations, affected source files, and subsystems.
pub fn extract_bug_vector(
    problem: &str,
    subsystems: &[String],
    source_files: &[String],
    locations: Option<&serde_json::Value>,
) -> BugVector {
    let mut raw_weights: HashMap<String, f32> = HashMap::new();

    // 1. Problem description tokens and error keywords (Weight: 1.0 - 2.5)
    for token in tokenize_text(problem) {
        let weight = get_keyword_weight(&token);
        *raw_weights.entry(format!("tok:{}", token)).or_insert(0.0) += weight;
    }

    // 2. Subsystems features (Weight: 4.0 for exact, 1.5 for tokenized components)
    for sub in subsystems {
        let cleaned = sub.trim().to_lowercase();
        if !cleaned.is_empty() {
            *raw_weights.entry(format!("sub:{}", cleaned)).or_insert(0.0) += 4.0;
            for part in tokenize_text(&cleaned) {
                *raw_weights
                    .entry(format!("sub_part:{}", part))
                    .or_insert(0.0) += 1.5;
            }
        }
    }

    // 3. Source files and directory hierarchies (Weight: 2.0 - 6.0)
    for file_path in source_files {
        add_file_path_features(&mut raw_weights, file_path);
    }

    // 4. Locations JSON (functions, symbols, files) (Weight: 3.0 - 5.0)
    if let Some(locs) = locations
        && let Some(arr) = locs.as_array()
    {
        for loc in arr {
            if let Some(file) = loc.get("file").and_then(|v| v.as_str()) {
                add_file_path_features(&mut raw_weights, file);
            }
            if let Some(symbol) = loc.get("function_or_symbol").and_then(|v| v.as_str()) {
                let sym_clean = symbol.trim().to_lowercase();
                if !sym_clean.is_empty() {
                    *raw_weights
                        .entry(format!("sym:{}", sym_clean))
                        .or_insert(0.0) += 5.0;
                    for part in tokenize_identifier(&sym_clean) {
                        *raw_weights
                            .entry(format!("sym_part:{}", part))
                            .or_insert(0.0) += 2.0;
                    }
                }
            }
        }
    }

    // L2 Normalize the vector
    let l2_norm: f32 = raw_weights.values().map(|w| w * w).sum::<f32>().sqrt();

    let mut normalized_features = HashMap::new();
    if l2_norm > 0.0 {
        for (term, weight) in raw_weights {
            normalized_features.insert(term, weight / l2_norm);
        }
    }

    BugVector {
        features: normalized_features,
    }
}

/// Adds hierarchical path components to feature weights.
fn add_file_path_features(weights: &mut HashMap<String, f32>, file_path: &str) {
    let clean_path = file_path.trim().trim_start_matches("./").to_lowercase();
    if clean_path.is_empty() {
        return;
    }

    // Full exact path (highest localization weight)
    *weights.entry(format!("file:{}", clean_path)).or_insert(0.0) += 6.0;

    let parts: Vec<&str> = clean_path.split('/').collect();
    if let Some(&filename) = parts.last() {
        *weights.entry(format!("fname:{}", filename)).or_insert(0.0) += 4.0;
    }

    // Hierarchical directory prefixes (e.g. drivers/net/ethernet/intel/)
    let mut current_dir = String::new();
    for (i, &part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            break; // Skip file name itself
        }
        if !current_dir.is_empty() {
            current_dir.push('/');
        }
        current_dir.push_str(part);
        *weights.entry(format!("dir:{}", current_dir)).or_insert(0.0) += 2.5;
    }
}

/// Tokenizes free-form text into normalized words and identifiers.
fn tokenize_text(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let trimmed = raw.trim().to_lowercase();
        if trimmed.len() >= 2 && !is_stop_word(&trimmed) {
            tokens.push(trimmed.clone());
            tokens.extend(tokenize_identifier(&trimmed));
        }
    }
    tokens
}

/// Splits snake_case or compound identifiers into sub-tokens.
fn tokenize_identifier(ident: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for part in ident.split('_') {
        let part_clean = part.trim().to_lowercase();
        if part_clean.len() >= 2 && !is_stop_word(&part_clean) && part_clean != ident {
            parts.push(part_clean);
        }
    }
    parts
}

/// Returns higher weights for critical vulnerability and error domain terms.
fn get_keyword_weight(word: &str) -> f32 {
    match word {
        "deadlock" | "uaf" | "overflow" | "underflow" | "dereference" | "leak" | "corruption"
        | "race" | "uninitialized" | "double_free" | "out-of-bounds" | "bounds" | "oob"
        | "spinlock" | "mutex" | "rcu" | "refcount" | "atomic" => 3.0,
        "null" | "pointer" | "free" | "alloc" | "kfree" | "kmalloc" | "kzalloc" | "lock"
        | "unlock" | "error" | "panic" | "hang" | "fault" | "crash" => 2.0,
        _ => 1.0,
    }
}

/// Common English stop words to exclude from feature vectors.
fn is_stop_word(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "a"
            | "an"
            | "and"
            | "or"
            | "but"
            | "is"
            | "are"
            | "was"
            | "were"
            | "in"
            | "on"
            | "at"
            | "by"
            | "for"
            | "with"
            | "about"
            | "against"
            | "between"
            | "into"
            | "through"
            | "during"
            | "before"
            | "after"
            | "above"
            | "below"
            | "to"
            | "from"
            | "up"
            | "down"
            | "of"
            | "off"
            | "over"
            | "under"
            | "this"
            | "that"
            | "these"
            | "those"
            | "it"
            | "its"
            | "as"
            | "if"
            | "when"
            | "where"
            | "why"
            | "how"
            | "all"
            | "any"
            | "both"
            | "each"
            | "few"
            | "more"
            | "most"
            | "other"
            | "some"
            | "such"
            | "no"
            | "nor"
            | "not"
            | "only"
            | "own"
            | "same"
            | "so"
            | "than"
            | "too"
            | "very"
            | "can"
            | "will"
            | "just"
            | "should"
            | "now"
    )
}

/// Scores lightweight stored bug vectors without hydrating full `Bug` rows.
///
/// Entries with a missing or unparseable `vector_json` are returned in
/// `fallback_ids` so callers can hydrate only those legacy rows and score them
/// via [`score_fallback_bugs`].
pub fn score_vector_entries(
    query_vector: &BugVector,
    entries: &[BugVectorEntry],
    threshold: f32,
) -> ScoredVectorEntries {
    let mut result = ScoredVectorEntries::default();

    for entry in entries {
        if let Some(ref v_json) = entry.vector_json
            && let Some(bug_vec) = BugVector::from_json(v_json)
        {
            let sim = query_vector.cosine_similarity(&bug_vec);
            if sim >= threshold {
                result.matches.push(CandidateScore {
                    bug_id: entry.id,
                    similarity: sim,
                });
            }
        } else {
            result.fallback_ids.push(entry.id);
        }
    }

    result
}

/// Scores hydrated fallback bugs whose stored vector was missing or corrupt by
/// extracting their sparse feature vector from bug fields.
pub fn score_fallback_bugs(
    query_vector: &BugVector,
    fallback_bugs: &[Bug],
    threshold: f32,
) -> Vec<CandidateScore> {
    let mut matches = Vec::new();
    for bug in fallback_bugs {
        let files = bug.source_files().unwrap_or_default();
        let locs = bug.locations();
        let bug_vec = extract_bug_vector(bug.problem(), &bug.subsystems, &files, locs.as_ref());
        let sim = query_vector.cosine_similarity(&bug_vec);
        if sim >= threshold {
            matches.push(CandidateScore {
                bug_id: bug.id,
                similarity: sim,
            });
        }
    }
    matches
}

/// Sorts candidate scores descending by similarity (with deterministic `bug_id`
/// tie-breaking) and retains at most `top_n` entries.
pub fn rank_candidate_scores(scores: &mut Vec<CandidateScore>, top_n: usize) {
    scores.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then_with(|| a.bug_id.cmp(&b.bug_id))
    });
    if scores.len() > top_n {
        scores.truncate(top_n);
    }
}

/// Searches a collection of known pre-existing bugs and returns the top matching candidates.
pub fn find_top_candidates(
    query_vector: &BugVector,
    known_bugs: &[Bug],
    top_n: usize,
    threshold: f32,
) -> Vec<CandidateMatch> {
    let mut matches = Vec::new();

    for bug in known_bugs {
        let bug_vec = if let Some(ref v_json) = bug.vector_json
            && let Some(v) = BugVector::from_json(v_json)
        {
            v
        } else {
            let files = bug.source_files().unwrap_or_default();
            let locs = bug.locations();
            extract_bug_vector(bug.problem(), &bug.subsystems, &files, locs.as_ref())
        };

        let sim = query_vector.cosine_similarity(&bug_vec);
        if sim >= threshold {
            matches.push(CandidateMatch {
                bug: bug.clone(),
                similarity: sim,
            });
        }
    }

    // Sort descending by similarity score
    matches.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    if matches.len() > top_n {
        matches.truncate(top_n);
    }

    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_extract_vector_and_similarity() {
        let vec1 = extract_bug_vector(
            "Null pointer dereference in e1000_clean_rx_irq",
            &["net".to_string()],
            &["drivers/net/ethernet/intel/e1000/e1000_main.c".to_string()],
            Some(&json!([{
                "file": "drivers/net/ethernet/intel/e1000/e1000_main.c",
                "function_or_symbol": "e1000_clean_rx_irq"
            }])),
        );

        // Identical vector should have similarity 1.0
        let self_sim = vec1.cosine_similarity(&vec1);
        assert!((self_sim - 1.0).abs() < 1e-4);

        // Highly related bug (same file and function, slightly different description)
        let vec2 = extract_bug_vector(
            "Possible NULL dereference when rx ring buffer is empty in e1000_clean_rx_irq",
            &["net".to_string()],
            &["drivers/net/ethernet/intel/e1000/e1000_main.c".to_string()],
            Some(&json!([{
                "file": "drivers/net/ethernet/intel/e1000/e1000_main.c",
                "function_or_symbol": "e1000_clean_rx_irq"
            }])),
        );

        let sim_related = vec1.cosine_similarity(&vec2);
        assert!(
            sim_related > 0.6,
            "Related bugs should have high similarity, got {}",
            sim_related
        );

        // Completely unrelated bug (different subsystem, file, problem)
        let vec3 = extract_bug_vector(
            "Deadlock in ext4_evict_inode during journaling commit",
            &["fs".to_string()],
            &["fs/ext4/inode.c".to_string()],
            Some(&json!([{
                "file": "fs/ext4/inode.c",
                "function_or_symbol": "ext4_evict_inode"
            }])),
        );

        let sim_unrelated = vec1.cosine_similarity(&vec3);
        assert!(
            sim_unrelated < 0.1,
            "Unrelated bugs should have very low similarity, got {}",
            sim_unrelated
        );
    }

    #[test]
    fn test_vector_json_roundtrip() {
        let vec = extract_bug_vector(
            "Memory leak in foo_init",
            &["kernel".to_string()],
            &["kernel/foo.c".to_string()],
            None,
        );

        let json_str = vec.to_json();
        let deserialized = BugVector::from_json(&json_str).expect("Should deserialize");
        assert_eq!(vec, deserialized);
    }

    #[test]
    fn test_find_top_candidates_ranking() {
        let known_bug_1 = Bug {
            id: 1,
            bugid: "linux-1".to_string(),
            title: "Null pointer dereference in e1000_clean_rx_irq".to_string(),
            lifecycle_status: crate::db::BugLifecycleStatus::Open,
            pipeline_state: crate::db::BugPipelineState::Succeeded,
            assignee: None,
            assigned_at: None,
            reporter: "sashiko".to_string(),
            reported_at: 100,
            discovered_in_patchset_id: None,
            discovered_in_patch_id: None,
            discovered_in_commit: None,
            source_ref: None,
            vector_json: None,
            duplicate_of_id: None,
            created_at: 100,
            updated_at: 100,
            subsystems: vec!["net".to_string()],
            enrichments: vec![crate::db::BugEnrichment {
                id: 1,
                bug_id: 1,
                kind: "verification".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 100,
                content: None,
                data_json: Some(json!({
                    "is_valid": true,
                    "locations": [{ "file": "drivers/net/ethernet/intel/e1000/e1000_main.c", "function_or_symbol": "e1000_clean_rx_irq" }],
                    "source_files": ["drivers/net/ethernet/intel/e1000/e1000_main.c"],
                })),
                tokens_in: None,
                tokens_out: None,
                tokens_cached: None,
                logs: None,
            }],
        };

        let known_bug_2 = Bug {
            id: 2,
            bugid: "linux-2".to_string(),
            title: "Memory leak in e1000_probe".to_string(),
            lifecycle_status: crate::db::BugLifecycleStatus::Open,
            pipeline_state: crate::db::BugPipelineState::Succeeded,
            assignee: None,
            assigned_at: None,
            reporter: "sashiko".to_string(),
            reported_at: 200,
            discovered_in_patchset_id: None,
            discovered_in_patch_id: None,
            discovered_in_commit: None,
            source_ref: None,
            vector_json: None,
            duplicate_of_id: None,
            created_at: 200,
            updated_at: 200,
            subsystems: vec!["net".to_string()],
            enrichments: vec![crate::db::BugEnrichment {
                id: 2,
                bug_id: 2,
                kind: "verification".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 200,
                content: None,
                data_json: Some(json!({
                    "is_valid": true,
                    "locations": [{ "file": "drivers/net/ethernet/intel/e1000/e1000_main.c", "function_or_symbol": "e1000_probe" }],
                    "source_files": ["drivers/net/ethernet/intel/e1000/e1000_main.c"],
                })),
                tokens_in: None,
                tokens_out: None,
                tokens_cached: None,
                logs: None,
            }],
        };

        let known_bug_3 = Bug {
            id: 3,
            bugid: "linux-3".to_string(),
            title: "Unrelated deadlock in fs/btrfs/super.c".to_string(),
            lifecycle_status: crate::db::BugLifecycleStatus::Open,
            pipeline_state: crate::db::BugPipelineState::Succeeded,
            assignee: None,
            assigned_at: None,
            reporter: "sashiko".to_string(),
            reported_at: 300,
            discovered_in_patchset_id: None,
            discovered_in_patch_id: None,
            discovered_in_commit: None,
            source_ref: None,
            vector_json: None,
            duplicate_of_id: None,
            created_at: 300,
            updated_at: 300,
            subsystems: vec!["fs".to_string()],
            enrichments: vec![crate::db::BugEnrichment {
                id: 3,
                bug_id: 3,
                kind: "verification".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 300,
                content: None,
                data_json: Some(json!({
                    "is_valid": true,
                    "locations": [{ "file": "fs/btrfs/super.c" }],
                    "source_files": ["fs/btrfs/super.c"],
                })),
                tokens_in: None,
                tokens_out: None,
                tokens_cached: None,
                logs: None,
            }],
        };

        let query = extract_bug_vector(
            "e1000_clean_rx_irq causes null pointer exception",
            &["net".to_string()],
            &["drivers/net/ethernet/intel/e1000/e1000_main.c".to_string()],
            Some(
                &json!([{ "file": "drivers/net/ethernet/intel/e1000/e1000_main.c", "function_or_symbol": "e1000_clean_rx_irq" }]),
            ),
        );

        let candidates = vec![
            known_bug_1.clone(),
            known_bug_2.clone(),
            known_bug_3.clone(),
        ];
        let matches = find_top_candidates(&query, &candidates, 20, 0.15);

        assert!(!matches.is_empty());
        assert_eq!(
            matches[0].bug.id, 1,
            "Top match should be bug 1 (exact function and file match)"
        );
        assert!(
            matches.iter().all(|m| m.bug.id != 3),
            "Unrelated bug 3 should not match"
        );
    }

    #[test]
    fn test_score_vector_entries_and_fallback_ranking() {
        let vec_exact = extract_bug_vector(
            "Null pointer dereference in e1000_clean_rx_irq",
            &["net".to_string()],
            &["drivers/net/ethernet/intel/e1000/e1000_main.c".to_string()],
            Some(&json!([{
                "file": "drivers/net/ethernet/intel/e1000/e1000_main.c",
                "function_or_symbol": "e1000_clean_rx_irq"
            }])),
        );
        // Use a single shared feature so both stored entries produce a
        // bit-identical f32 dot product independent of HashMap iteration order,
        // strictly below the full-match fallback bug (id 30).
        let partial_json = r#"{"file:drivers/net/ethernet/intel/e1000/e1000_main.c":1.0}"#;
        let vec_unrelated = extract_bug_vector(
            "Deadlock in btrfs_mount",
            &["btrfs".to_string()],
            &["fs/btrfs/super.c".to_string()],
            None,
        );

        let entries = vec![
            BugVectorEntry {
                id: 10,
                vector_json: Some(partial_json.to_string()),
            },
            BugVectorEntry {
                id: 5,
                vector_json: Some(partial_json.to_string()),
            },
            BugVectorEntry {
                id: 20,
                vector_json: Some(vec_unrelated.to_json()),
            },
            BugVectorEntry {
                id: 30,
                vector_json: None,
            },
            BugVectorEntry {
                id: 40,
                vector_json: Some("not-valid-json".to_string()),
            },
        ];

        let mut scored = score_vector_entries(&vec_exact, &entries, DEFAULT_SIMILARITY_THRESHOLD);
        assert_eq!(scored.fallback_ids, vec![30, 40]);

        let fallback_bug = Bug {
            id: 30,
            bugid: "linux-fallback-30".to_string(),
            title: "e1000_clean_rx_irq null pointer dereference".to_string(),
            lifecycle_status: crate::db::BugLifecycleStatus::Open,
            pipeline_state: crate::db::BugPipelineState::Succeeded,
            assignee: None,
            assigned_at: None,
            reporter: "sashiko".to_string(),
            reported_at: 0,
            discovered_in_patchset_id: None,
            discovered_in_patch_id: None,
            discovered_in_commit: None,
            source_ref: None,
            vector_json: None,
            duplicate_of_id: None,
            created_at: 0,
            updated_at: 0,
            subsystems: vec!["net".to_string()],
            enrichments: vec![crate::db::BugEnrichment {
                id: 1,
                bug_id: 30,
                kind: "verification".to_string(),
                tool: "verify".to_string(),
                model: None,
                author: Some("sashiko".to_string()),
                created_at: 0,
                content: None,
                data_json: Some(json!({
                    "is_valid": true,
                    "locations": [{
                        "file": "drivers/net/ethernet/intel/e1000/e1000_main.c",
                        "function_or_symbol": "e1000_clean_rx_irq"
                    }],
                    "source_files": ["drivers/net/ethernet/intel/e1000/e1000_main.c"],
                })),
                tokens_in: None,
                tokens_out: None,
                tokens_cached: None,
                logs: None,
            }],
        };

        scored.matches.extend(score_fallback_bugs(
            &vec_exact,
            &[fallback_bug],
            DEFAULT_SIMILARITY_THRESHOLD,
        ));
        rank_candidate_scores(&mut scored.matches, 2);

        // Fallback bug (30) ranks first; tied stored entries (5 vs 10) break
        // deterministically by ascending bug_id; top_n truncates the rest.
        assert_eq!(scored.matches.len(), 2);
        assert_eq!(scored.matches[0].bug_id, 30);
        assert_eq!(scored.matches[1].bug_id, 5);
    }
}
