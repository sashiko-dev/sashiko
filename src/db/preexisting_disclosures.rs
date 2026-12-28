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

//! Records of pre-existing bugs that a review mentioned to the patch author.
//!
//! See designs/DESIGN_RELATED_PREEXISTING_BUGS.md. A review reserves a row
//! per bug before mailing it; the reservation checks the rows already present
//! in the same files inside one write transaction, so concurrent reviews can
//! never report the same bug twice. Rows are keyed by the Message-ID of the
//! reviewed patch, which survives patchset merges, reruns and embargo
//! re-queues that rewrite patch, review and outbox rows.

use super::{Database, DisclosureRelation, Severity};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// Bound on bound parameters per `IN (...)` lookup.
const FILE_CHUNK_SIZE: usize = 100;

/// How long an unmailed reservation holds its bug. A review can be dropped
/// between reserving and mailing in many ways (cancellation, a failed
/// sibling patch, a crash), so instead of releasing on every such path a
/// reservation simply stops counting, and stops being mailable, once it is
/// this old. It comfortably exceeds any embargo plus review time.
pub const RESERVATION_TTL_SECS: i64 = 14 * 24 * 3600;

/// SQL condition keeping rows that still hold their bug: mailed ones, and
/// reservations younger than `RESERVATION_TTL_SECS` (bound as `?`, the
/// oldest live `reserved_at`).
const LIVE_ROW: &str = "(d.disclosed_at IS NOT NULL OR d.reserved_at > ?)";

/// A related pre-existing bug a review wants to report.
#[derive(Debug, Clone)]
pub struct NewPreexistingDisclosure {
    pub fingerprint: String,
    pub problem: String,
    pub severity: Severity,
    pub relation: DisclosureRelation,
    pub locations_json: String,
    pub bug_key_json: String,
    pub report_text: String,
    pub bug_id: Option<i64>,
    pub bugid: Option<String>,
    /// Files the bug's locations point at; duplicate checks look here.
    pub files: Vec<String>,
}

/// A recorded disclosure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreexistingDisclosure {
    pub id: i64,
    pub patch_message_id: String,
    pub fingerprint: String,
    pub problem: String,
    pub severity: Severity,
    pub relation: DisclosureRelation,
    pub locations_json: String,
    pub bug_key_json: String,
    pub report_text: String,
    pub reserved_at: i64,
    /// When the review email carrying it was queued; `None` while reserved.
    pub disclosed_at: Option<i64>,
    pub bug_id: Option<i64>,
    pub bugid: Option<String>,
    pub files: Vec<String>,
}

const DISCLOSURE_COLUMNS: &str = "d.id, d.patch_message_id, d.fingerprint, d.problem, d.severity, \
     d.relation, d.locations_json, d.bug_key_json, d.report_text, d.reserved_at, d.disclosed_at, \
     d.bug_id, b.bugid";

fn disclosure_from_row(row: &libsql::Row) -> Result<PreexistingDisclosure> {
    let relation: String = row.get(5)?;
    Ok(PreexistingDisclosure {
        id: row.get(0)?,
        patch_message_id: row.get(1)?,
        fingerprint: row.get(2)?,
        problem: row.get(3)?,
        severity: Severity::from_i32(row.get(4)?),
        relation: DisclosureRelation::from_db_str(&relation)?,
        locations_json: row.get(6)?,
        bug_key_json: row.get(7)?,
        report_text: row.get(8)?,
        reserved_at: row.get(9)?,
        disclosed_at: row.get(10)?,
        bug_id: row.get(11)?,
        bugid: row.get(12)?,
        files: Vec::new(),
    })
}

fn bug_to_related_candidate(
    bug: &super::Bug,
    target_files: &BTreeSet<&str>,
) -> Option<serde_json::Value> {
    let severity = match bug.severity() {
        Severity::Unknown => bug
            .enrichments
            .iter()
            .rev()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "verification" | "candidate" | "raw_candidate"
                )
            })
            .find_map(|e| {
                let data = e.data_json.as_ref()?;
                data.get("severity")
                    .and_then(serde_json::Value::as_str)
                    .map(Severity::from_str)
                    .filter(|&s| s != Severity::Unknown)
            })
            .unwrap_or(Severity::Unknown),
        s => s,
    };
    if severity == Severity::Unknown {
        return None;
    }
    // Never feed already-classified security vulnerabilities into public
    // related-preexisting selection prompts or state.
    if bug.security_class() == Some(crate::security_eval::SecurityClass::Vulnerability)
        || bug.security_score_tenths().is_some_and(|score| score > 0)
    {
        return None;
    }
    let mut locations = bug
        .locations()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut seen_files: BTreeSet<String> = locations
        .iter()
        .filter_map(|l| {
            l.get("file")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect();
    if let Some(attr_files) = bug.attributable_files() {
        for f in attr_files {
            let trimmed = f.trim();
            if !trimmed.is_empty() && seen_files.insert(trimmed.to_string()) {
                locations.push(serde_json::json!({ "file": trimmed }));
            }
        }
    }
    if !seen_files.iter().any(|f| target_files.contains(f.as_str())) {
        return None;
    }
    // Omit the capability `bugid` slug from pre-disclosure candidates so it
    // never enters LLM prompts, logs, or dismissed state; canonical `bugid`
    // is resolved from `bug_id` only after passing disclosure checks and
    // winning reservation.
    let mut item = serde_json::json!({
        "bug_id": bug.id,
        "description": bug.title,
        "severity": severity.as_str(),
        "preexisting": true,
        "locations": locations,
    });
    let reasoning = bug
        .description()
        .or_else(|| bug.severity_explanation())
        .or_else(|| {
            bug.enrichments
                .iter()
                .rev()
                .filter(|e| {
                    matches!(
                        e.kind.as_str(),
                        "verification" | "candidate" | "raw_candidate"
                    )
                })
                .find_map(|e| {
                    let data = e.data_json.as_ref()?;
                    data.get("severity_explanation")
                        .or_else(|| data.get("reasoning"))
                        .or_else(|| data.get("description"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        });
    if let Some(reasoning) = reasoning {
        let trimmed = reasoning.trim();
        if !trimmed.is_empty() {
            item["reasoning"] = serde_json::json!(trimmed);
        }
    }
    Some(item)
}

/// Fills `files` for each disclosure in `found`.
async fn attach_files(
    conn: &libsql::Connection,
    found: &mut BTreeMap<i64, PreexistingDisclosure>,
) -> Result<()> {
    let ids: Vec<i64> = found.keys().copied().collect();
    for chunk in ids.chunks(FILE_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT disclosure_id, file FROM preexisting_disclosure_files
              WHERE disclosure_id IN ({placeholders}) ORDER BY disclosure_id, file"
        );
        let params: Vec<libsql::Value> =
            chunk.iter().map(|id| libsql::Value::Integer(*id)).collect();
        let mut rows = conn.query(&sql, params).await?;
        while let Some(row) = rows.next().await? {
            let id: i64 = row.get(0)?;
            if let Some(d) = found.get_mut(&id) {
                d.files.push(row.get(1)?);
            }
        }
    }
    Ok(())
}

/// Live disclosures pointing at any of `files`, ordered by id.
async fn disclosures_in_files_on(
    conn: &libsql::Connection,
    files: &[String],
    now: i64,
) -> Result<Vec<PreexistingDisclosure>> {
    let unique_files: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut found: BTreeMap<i64, PreexistingDisclosure> = BTreeMap::new();
    for chunk in unique_files.chunks(FILE_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT {DISCLOSURE_COLUMNS}
               FROM preexisting_disclosures d
               JOIN preexisting_disclosure_files f ON f.disclosure_id = d.id
               LEFT JOIN bugs b ON b.id = d.bug_id
              WHERE f.file IN ({placeholders}) AND {LIVE_ROW}"
        );
        let mut params: Vec<libsql::Value> = chunk
            .iter()
            .map(|f| libsql::Value::Text((*f).to_string()))
            .collect();
        params.push(libsql::Value::Integer(now - RESERVATION_TTL_SECS));
        let mut rows = conn.query(&sql, params).await?;
        while let Some(row) = rows.next().await? {
            let disclosure = disclosure_from_row(&row)?;
            found.insert(disclosure.id, disclosure);
        }
    }
    attach_files(conn, &mut found).await?;
    Ok(found.into_values().collect())
}

async fn resolve_canonical_open_bug_on(
    conn: &libsql::Connection,
    mut bug_id: i64,
) -> Result<Option<(i64, String)>> {
    let mut seen = BTreeSet::new();
    for _ in 0..8 {
        if !seen.insert(bug_id) {
            return Ok(None);
        }
        let mut rows = conn
            .query(
                "SELECT bugid, lifecycle_status, duplicate_of_id FROM bugs WHERE id = ?",
                libsql::params![bug_id],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        let bugid: String = row.get(0)?;
        let status: String = row.get(1)?;
        let dup_of: Option<i64> = row.get(2)?;
        if let Some(next_id) = dup_of {
            bug_id = next_id;
            continue;
        }
        return Ok((status == "open").then_some((bug_id, bugid)));
    }
    Ok(None)
}

async fn has_live_disclosure_for_bug_on(
    conn: &libsql::Connection,
    bug_id: i64,
    now: i64,
) -> Result<bool> {
    let sql = format!(
        "SELECT 1 FROM preexisting_disclosures d WHERE d.bug_id = ? AND {LIVE_ROW} LIMIT 1"
    );
    let mut rows = conn
        .query(&sql, libsql::params![bug_id, now - RESERVATION_TTL_SECS])
        .await?;
    Ok(rows.next().await?.is_some())
}

impl Database {
    /// Reserves the related pre-existing bugs the review of
    /// `patch_message_id` wants to report, returning the rows it won.
    ///
    /// The review's own earlier reservations (a rerun) are replaced first.
    /// Every other row in the candidate's files counts, including rows of
    /// other patches in the same series and rows this patch already mailed,
    /// so a bug is reported at most once. A worker whose patchset claim was
    /// superseded changes nothing. A candidate is skipped when
    /// `is_duplicate` matches any of them or an earlier candidate of this
    /// call. Everything runs in one IMMEDIATE transaction, which serializes
    /// concurrent reservations.
    pub async fn reserve_preexisting_disclosures<F>(
        &self,
        patch_message_id: &str,
        candidates: &[NewPreexistingDisclosure],
        is_duplicate: F,
    ) -> Result<Vec<PreexistingDisclosure>>
    where
        F: Fn(&NewPreexistingDisclosure, &PreexistingDisclosure) -> bool,
    {
        let now = chrono::Utc::now().timestamp();
        let tx = self.begin_immediate_transaction().await?;
        // A worker superseded by a rerun or cancellation must not replace the
        // reservations of the generation that took over.
        if !self
            .with_connection((*tx).clone())
            .is_patchset_claim_active_for_outbox(None)
            .await?
        {
            return Ok(Vec::new());
        }
        tx.execute(
            "DELETE FROM preexisting_disclosures
              WHERE patch_message_id = ? AND disclosed_at IS NULL",
            libsql::params![patch_message_id],
        )
        .await?;
        let mut won = Vec::new();
        for candidate in candidates {
            let conn: &libsql::Connection = &tx;
            let (resolved_bug_id, resolved_bugid) = match candidate.bug_id {
                Some(raw_bug_id) => {
                    let Some((canon_id, canon_bugid)) =
                        resolve_canonical_open_bug_on(conn, raw_bug_id).await?
                    else {
                        continue;
                    };
                    if has_live_disclosure_for_bug_on(conn, canon_id, now).await? {
                        continue;
                    }
                    (Some(canon_id), Some(canon_bugid))
                }
                None => (None, candidate.bugid.clone()),
            };
            let mut effective = candidate.clone();
            effective.bug_id = resolved_bug_id;
            effective.bugid = resolved_bugid;
            let existing = disclosures_in_files_on(conn, &effective.files, now).await?;
            if existing.iter().any(|e| is_duplicate(&effective, e)) {
                continue;
            }
            let id: i64 = {
                let mut rows = tx
                    .query(
                        "INSERT INTO preexisting_disclosures
                             (patch_message_id, fingerprint, problem, severity, relation,
                              locations_json, bug_key_json, report_text, reserved_at, bug_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                         ON CONFLICT(patch_message_id, fingerprint) DO NOTHING
                         RETURNING id",
                        libsql::params![
                            patch_message_id,
                            effective.fingerprint.as_str(),
                            effective.problem.as_str(),
                            effective.severity as i32,
                            effective.relation.as_db_str(),
                            effective.locations_json.as_str(),
                            effective.bug_key_json.as_str(),
                            effective.report_text.as_str(),
                            now,
                            effective.bug_id
                        ],
                    )
                    .await?;
                match rows.next().await? {
                    Some(row) => row.get(0)?,
                    // Already mailed by this patch under the same fingerprint.
                    None => continue,
                }
            };
            let files: BTreeSet<&str> = effective.files.iter().map(String::as_str).collect();
            for file in &files {
                tx.execute(
                    "INSERT INTO preexisting_disclosure_files (disclosure_id, file) VALUES (?, ?)",
                    libsql::params![id, *file],
                )
                .await?;
            }
            won.push(PreexistingDisclosure {
                id,
                patch_message_id: patch_message_id.to_string(),
                fingerprint: effective.fingerprint.clone(),
                problem: effective.problem.clone(),
                severity: effective.severity,
                relation: effective.relation,
                locations_json: effective.locations_json.clone(),
                bug_key_json: effective.bug_key_json.clone(),
                report_text: effective.report_text.clone(),
                reserved_at: now,
                disclosed_at: None,
                bug_id: effective.bug_id,
                bugid: effective.bugid,
                files: files.into_iter().map(str::to_string).collect(),
            });
        }
        tx.commit().await?;
        Ok(won)
    }

    /// Canonical `bug_id`s that already have a live disclosure (mailed, or
    /// reserved within `RESERVATION_TTL_SECS` by a patch not in
    /// `own_patch_message_ids`), regardless of which files the disclosure was
    /// originally indexed under.
    pub async fn live_disclosed_bug_ids_excluding(
        &self,
        own_patch_message_ids: &std::collections::HashSet<&str>,
    ) -> Result<std::collections::HashSet<i64>> {
        let oldest_live = chrono::Utc::now().timestamp() - RESERVATION_TTL_SECS;
        let sql = format!(
            "SELECT d.bug_id, d.patch_message_id, d.disclosed_at
               FROM preexisting_disclosures d
              WHERE d.bug_id IS NOT NULL AND {LIVE_ROW}"
        );
        let mut rows = self
            .read_conn()
            .query(&sql, libsql::params![oldest_live])
            .await?;
        let mut out = std::collections::HashSet::new();
        while let Some(row) = rows.next().await? {
            let bug_id: i64 = row.get(0)?;
            let patch_msg_id: String = row.get(1)?;
            let disclosed_at: Option<i64> = row.get(2)?;
            if disclosed_at.is_some() || !own_patch_message_ids.contains(patch_msg_id.as_str()) {
                out.insert(bug_id);
            }
        }
        Ok(out)
    }

    /// Open canonical bugs (`lifecycle_status = 'open' AND duplicate_of_id IS NULL`)
    /// whose verified or candidate locations touch any of `files`, formatted as
    /// candidate items for the related pre-existing bug selection stage.
    pub async fn open_bugs_in_files(&self, files: &[String]) -> Result<Vec<serde_json::Value>> {
        let unique_files: BTreeSet<String> = files
            .iter()
            .map(|f| f.trim())
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect();
        if unique_files.is_empty() {
            return Ok(Vec::new());
        }
        let file_list: Vec<String> = unique_files.iter().cloned().collect();
        self.run_blocking_read(move |conn| async move {
            let mut found: BTreeMap<i64, super::Bug> = BTreeMap::new();
            for chunk in file_list.chunks(FILE_CHUNK_SIZE) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                // Unary `+` on `lifecycle_status` and `duplicate_of_id` suppresses
                // secondary indexes on `bugs` so SQLite always drives from the
                // clustered `bug_files` primary key into `bugs` by rowid even for
                // 100-file chunks without ANALYZE statistics.
                let sql = format!(
                    "SELECT {cols}
                       FROM bugs
                      WHERE +lifecycle_status = 'open'
                        AND +duplicate_of_id IS NULL
                        AND id IN (
                            SELECT bf.bug_id
                              FROM bug_files bf
                             WHERE bf.file_path IN ({placeholders})
                        )
                      ORDER BY id ASC",
                    cols = super::BUG_ROW_COLUMNS,
                );
                let params: Vec<libsql::Value> = chunk
                    .iter()
                    .map(|f| libsql::Value::Text(f.clone()))
                    .collect();
                let mut rows = conn.query(&sql, params).await?;
                while let Some(row) = rows.next().await? {
                    let bug = Self::parse_bug_row_core(&row)?;
                    found.insert(bug.id, bug);
                }
            }
            let mut bugs: Vec<super::Bug> = found.into_values().collect();
            Self::hydrate_bugs_batch_on_conn(&conn, &mut bugs).await?;
            let target_files: BTreeSet<&str> = unique_files.iter().map(String::as_str).collect();
            Ok(bugs
                .iter()
                .filter_map(|bug| bug_to_related_candidate(bug, &target_files))
                .collect())
        })
        .await
    }

    /// Disclosures pointing at any of `files`, for showing a review which
    /// bugs were already reported near the code it touches.
    pub async fn preexisting_disclosures_in_files(
        &self,
        files: &[String],
    ) -> Result<Vec<PreexistingDisclosure>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let owned_files = files.to_vec();
        let now = chrono::Utc::now().timestamp();
        self.run_blocking_read(move |conn| async move {
            disclosures_in_files_on(&conn, &owned_files, now).await
        })
        .await
    }

    /// The live disclosures of the review of `patch_message_id` (mailed, or
    /// reserved within `RESERVATION_TTL_SECS`), ordered by id.
    pub async fn preexisting_disclosures_for_patch(
        &self,
        patch_message_id: &str,
    ) -> Result<Vec<PreexistingDisclosure>> {
        let sql = format!(
            "SELECT {DISCLOSURE_COLUMNS} FROM preexisting_disclosures d
               LEFT JOIN bugs b ON b.id = d.bug_id
              WHERE d.patch_message_id = ? AND {LIVE_ROW} ORDER BY d.id"
        );
        let oldest_live = chrono::Utc::now().timestamp() - RESERVATION_TTL_SECS;
        let mut rows = self
            .read_conn()
            .query(&sql, libsql::params![patch_message_id, oldest_live])
            .await?;
        let mut found = BTreeMap::new();
        while let Some(row) = rows.next().await? {
            let disclosure = disclosure_from_row(&row)?;
            found.insert(disclosure.id, disclosure);
        }
        drop(rows);
        attach_files(self.read_conn(), &mut found).await?;
        Ok(found.into_values().collect())
    }

    /// Stamps the live reservations of `patch_message_id` as mailed, keeping
    /// the time of an earlier stamp. Expired reservations are not stamped:
    /// their bug may already belong to another review. Returns how many rows
    /// were stamped now.
    pub async fn mark_preexisting_disclosed(&self, patch_message_id: &str) -> Result<u64> {
        let now = chrono::Utc::now().timestamp();
        Ok(self
            .execute(
                "UPDATE preexisting_disclosures SET disclosed_at = ?1
                  WHERE patch_message_id = ?2 AND disclosed_at IS NULL AND reserved_at > ?3",
                libsql::params![now, patch_message_id, now - RESERVATION_TTL_SECS],
            )
            .await?)
    }

    /// Drops the reservations of `patch_message_id` that were never mailed,
    /// so a review whose email is muted or skipped does not block a later
    /// review from reporting the same bugs. Preserves reservations shared with
    /// another live unsuppressed patchset (using this handle's claimed
    /// patchset, if any, as the caller's own patchset).
    pub async fn release_preexisting_reservations(&self, patch_message_id: &str) -> Result<u64> {
        self.release_preexisting_reservations_inner(
            self.patchset_claim
                .map(|c| c.patchset_id)
                .or_else(|| self.embargo_release_claim.map(|c| c.patchset_id)),
            patch_message_id,
        )
        .await
    }

    /// Drops the unmailed reservations of `patch_message_id` owned by
    /// `patchset_id`, preserving them when another live unsuppressed patchset
    /// also references `patch_message_id`.
    pub async fn release_preexisting_reservations_for_patchset(
        &self,
        patchset_id: i64,
        patch_message_id: &str,
    ) -> Result<u64> {
        self.release_preexisting_reservations_inner(Some(patchset_id), patch_message_id)
            .await
    }

    async fn release_preexisting_reservations_inner(
        &self,
        patchset_id: Option<i64>,
        patch_message_id: &str,
    ) -> Result<u64> {
        let tx = self.begin_immediate_transaction().await?;
        // Same fence as reserving: a superseded worker leaves the newer
        // generation's reservations alone.
        if !self
            .with_connection((*tx).clone())
            .is_outbox_write_authorized(patchset_id)
            .await?
        {
            return Ok(0);
        }
        let released = if let Some(pid) = patchset_id {
            tx.execute(
                "DELETE FROM preexisting_disclosures
                  WHERE patch_message_id = ?1
                    AND disclosed_at IS NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM patches p2
                        JOIN patchsets ps2 ON ps2.id = p2.patchset_id
                        WHERE p2.message_id = ?1
                          AND ps2.id != ?2
                          AND COALESCE(ps2.status, '') != 'Cancelled'
                          AND ps2.notifications_suppressed = 0
                    )",
                libsql::params![patch_message_id, pid],
            )
            .await?
        } else {
            tx.execute(
                "DELETE FROM preexisting_disclosures
                  WHERE patch_message_id = ?1 AND disclosed_at IS NULL",
                libsql::params![patch_message_id],
            )
            .await?
        };
        tx.commit().await?;
        Ok(released)
    }

    /// Links the disclosure of `fingerprint` made by the review `review_id`
    /// (matched through the Message-ID of the reviewed patch) to the tracked
    /// bug the bug pipeline settled on. Returns whether a still-unlinked
    /// disclosure was updated; an existing link is kept.
    pub async fn link_preexisting_disclosure_to_bug(
        &self,
        review_id: i64,
        fingerprint: &str,
        bug_id: i64,
    ) -> Result<bool> {
        let updated = self
            .execute(
                "UPDATE preexisting_disclosures SET bug_id = ?1
                  WHERE fingerprint = ?2 AND bug_id IS NULL
                    AND patch_message_id IN (
                        SELECT p.message_id FROM reviews r
                          JOIN patches p ON p.id = r.patch_id
                         WHERE r.id = ?3)",
                libsql::params![bug_id, fingerprint, review_id],
            )
            .await?;
        Ok(updated > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::DatabaseSettings;
    use std::sync::Arc;

    async fn setup_db() -> Database {
        let settings = DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Database::new(&settings).await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    fn candidate(fingerprint: &str, files: &[&str]) -> NewPreexistingDisclosure {
        NewPreexistingDisclosure {
            fingerprint: fingerprint.to_string(),
            problem: format!("problem {fingerprint}"),
            severity: Severity::High,
            relation: DisclosureRelation::SamePattern,
            locations_json: "[]".to_string(),
            bug_key_json: "{}".to_string(),
            report_text: format!("report {fingerprint}"),
            files: files.iter().map(|f| f.to_string()).collect(),
            bug_id: None,
            bugid: None,
        }
    }

    fn same_fingerprint(c: &NewPreexistingDisclosure, e: &PreexistingDisclosure) -> bool {
        c.fingerprint == e.fingerprint
    }

    fn fingerprints(rows: &[PreexistingDisclosure]) -> Vec<&str> {
        rows.iter().map(|d| d.fingerprint.as_str()).collect()
    }

    #[tokio::test]
    async fn test_reserve_skips_bugs_reserved_by_other_patches() {
        let db = setup_db().await;
        let won = db
            .reserve_preexisting_disclosures(
                "p1@x",
                &[candidate("a", &["mm/foo.c"]), candidate("b", &["mm/bar.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["a", "b"]);
        assert_eq!(won[0].files, vec!["mm/foo.c".to_string()]);
        assert_eq!(won[0].disclosed_at, None);

        // Another patch of the same series, or another series, loses "a".
        let won = db
            .reserve_preexisting_disclosures(
                "p2@x",
                &[candidate("a", &["mm/foo.c"]), candidate("c", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["c"]);

        // Duplicates within one call: the first candidate wins.
        let won = db
            .reserve_preexisting_disclosures(
                "p3@x",
                &[candidate("d", &["mm/baz.c"]), candidate("d", &["mm/baz.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["d"]);

        let in_foo = db
            .preexisting_disclosures_in_files(&["mm/foo.c".to_string()])
            .await
            .unwrap();
        assert_eq!(fingerprints(&in_foo), vec!["a", "c"]);
    }

    #[tokio::test]
    async fn test_rerun_replaces_reservations_but_never_remails() {
        let db = setup_db().await;
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("a", &["mm/foo.c"]), candidate("b", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();

        // A rerun before the email went out replaces the reservations.
        let won = db
            .reserve_preexisting_disclosures(
                "p1@x",
                &[candidate("a", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["a"]);
        assert_eq!(
            fingerprints(&db.preexisting_disclosures_for_patch("p1@x").await.unwrap()),
            vec!["a"]
        );

        assert_eq!(db.mark_preexisting_disclosed("p1@x").await.unwrap(), 1);
        let mailed = db.preexisting_disclosures_for_patch("p1@x").await.unwrap();
        let first_stamp = mailed[0].disclosed_at.expect("stamped");
        assert_eq!(db.mark_preexisting_disclosed("p1@x").await.unwrap(), 0);

        // A rerun after the email went out does not report the bug again,
        // and keeps the original record.
        let won = db
            .reserve_preexisting_disclosures(
                "p1@x",
                &[candidate("a", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert!(won.is_empty());
        let rows = db.preexisting_disclosures_for_patch("p1@x").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].disclosed_at, Some(first_stamp));
    }

    #[tokio::test]
    async fn test_release_drops_only_unmailed_reservations() {
        let db = setup_db().await;
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("a", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();
        db.mark_preexisting_disclosed("p1@x").await.unwrap();
        db.reserve_preexisting_disclosures(
            "p2@x",
            &[candidate("b", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();

        assert_eq!(
            db.release_preexisting_reservations("p1@x").await.unwrap(),
            0
        );
        assert_eq!(
            db.release_preexisting_reservations("p2@x").await.unwrap(),
            1
        );
        assert!(
            db.preexisting_disclosures_for_patch("p2@x")
                .await
                .unwrap()
                .is_empty()
        );
        // The released bug can now be reported by a later review.
        let won = db
            .reserve_preexisting_disclosures(
                "p3@x",
                &[candidate("b", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["b"]);
    }

    #[tokio::test]
    async fn test_expired_reservations_neither_block_nor_mail() {
        let db = setup_db().await;
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("a", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();
        // A review dropped between reserving and mailing leaves this behind.
        db.execute(
            "UPDATE preexisting_disclosures SET reserved_at = reserved_at - ?",
            libsql::params![RESERVATION_TTL_SECS + 1],
        )
        .await
        .unwrap();

        assert!(
            db.preexisting_disclosures_for_patch("p1@x")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.mark_preexisting_disclosed("p1@x").await.unwrap(), 0);
        let won = db
            .reserve_preexisting_disclosures(
                "p2@x",
                &[candidate("a", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["a"]);
    }

    #[tokio::test]
    async fn test_superseded_worker_leaves_reservations_alone() {
        let db = setup_db().await;
        let thread_id = db.create_thread("p1@x", "Subject", 1000).await.unwrap();
        db.create_message(
            "p1@x", thread_id, None, "A <a@x>", "Subject", 1000, "body", "", "", None, None,
        )
        .await
        .unwrap();
        let ps_id = db
            .create_patchset(
                thread_id, None, "p1@x", "Subject", "A", 1000, 1, 1, "", "", None, 1, None, false,
                None, None,
            )
            .await
            .unwrap()
            .unwrap();
        db.create_patch(ps_id, "p1@x", 1, "diff").await.unwrap();

        let gen1 = db
            .claim_patchset_for_review_with_gen(ps_id)
            .await
            .unwrap()
            .unwrap();
        let worker1 = db.with_patchset_claim(ps_id, gen1);
        db.rerun_patchset(ps_id).await.unwrap();
        let gen2 = db
            .claim_patchset_for_review_with_gen(ps_id)
            .await
            .unwrap()
            .unwrap();
        let worker2 = db.with_patchset_claim(ps_id, gen2);

        let won = worker2
            .reserve_preexisting_disclosures(
                "p1@x",
                &[candidate("a", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert_eq!(fingerprints(&won), vec!["a"]);

        // The superseded worker can neither replace nor release them.
        let won = worker1
            .reserve_preexisting_disclosures(
                "p1@x",
                &[candidate("b", &["mm/foo.c"])],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert!(won.is_empty());
        assert_eq!(
            worker1
                .release_preexisting_reservations("p1@x")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            fingerprints(&db.preexisting_disclosures_for_patch("p1@x").await.unwrap()),
            vec!["a"]
        );

        // A suppressed twin releasing reservations must preserve disclosures
        // shared with another live unsuppressed patchset.
        let twin_id = db
            .query_returning_i64(
                "INSERT INTO patchsets (subject, status, author, date, total_parts, received_parts)
                 VALUES ('[PATCH] twin', 'Pending', 'B <b@x>', 1001, 1, 1) RETURNING id",
                (),
            )
            .await
            .unwrap()
            .unwrap();
        db.execute(
            "INSERT INTO patches (patchset_id, message_id, part_index, diff) VALUES (?, 'p1@x', 1, 'diff')",
            libsql::params![twin_id],
        )
        .await
        .unwrap();
        db.execute(
            "UPDATE patchsets SET notifications_suppressed = 1 WHERE id = ?",
            libsql::params![ps_id],
        )
        .await
        .unwrap();
        assert_eq!(
            worker2
                .release_preexisting_reservations_for_patchset(ps_id, "p1@x")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            fingerprints(&db.preexisting_disclosures_for_patch("p1@x").await.unwrap()),
            vec!["a"]
        );
        // Once the twin is also cancelled, ps_id can release the reservation.
        db.execute(
            "UPDATE patchsets SET status = 'Cancelled' WHERE id = ?",
            libsql::params![twin_id],
        )
        .await
        .unwrap();
        assert_eq!(
            worker2
                .release_preexisting_reservations_for_patchset(ps_id, "p1@x")
                .await
                .unwrap(),
            1
        );

        // An unclaimed handle (patchset_id = None) calling the legacy
        // release_preexisting_reservations() still releases a patch's own
        // reservation when a single live unsuppressed patchset references it.
        db.execute(
            "UPDATE patchsets SET notifications_suppressed = 0 WHERE id = ?",
            libsql::params![ps_id],
        )
        .await
        .unwrap();
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("c", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();
        assert_eq!(
            db.release_preexisting_reservations("p1@x").await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn test_concurrent_reservations_report_a_bug_once() {
        let db = Arc::new(setup_db().await);
        let mut tasks = Vec::new();
        for i in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                db.reserve_preexisting_disclosures(
                    &format!("p{i}@x"),
                    &[candidate("a", &["mm/foo.c"])],
                    same_fingerprint,
                )
                .await
                .unwrap()
                .len()
            }));
        }
        let mut total = 0;
        for task in tasks {
            total += task.await.unwrap();
        }
        assert_eq!(total, 1);
    }

    #[tokio::test]
    async fn test_link_to_bug_only_once() {
        let db = setup_db().await;
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("a", &["mm/foo.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at)
             VALUES (7, 'linux-7', 't', 'open', 'succeeded', 'r', 0, 0, 0),
                    (8, 'linux-8', 't', 'open', 'succeeded', 'r', 0, 0, 0)",
            (),
        )
        .await
        .unwrap();

        let thread_id = db.create_thread("p1@x", "Subject", 1000).await.unwrap();
        db.create_message(
            "p1@x", thread_id, None, "A <a@x>", "Subject", 1000, "body", "", "", None, None,
        )
        .await
        .unwrap();
        let ps_id = db
            .create_patchset(
                thread_id, None, "p1@x", "Subject", "A", 1000, 1, 1, "", "", None, 1, None, false,
                None, None,
            )
            .await
            .unwrap()
            .unwrap();
        let patch_id = db.create_patch(ps_id, "p1@x", 1, "diff").await.unwrap();
        db.execute(
            "INSERT INTO reviews (id, patchset_id, patch_id, status) VALUES (5, ?, ?, 'Reviewed')",
            libsql::params![ps_id, patch_id],
        )
        .await
        .unwrap();

        assert!(
            db.link_preexisting_disclosure_to_bug(5, "a", 7)
                .await
                .unwrap()
        );
        assert!(
            !db.link_preexisting_disclosure_to_bug(5, "a", 8)
                .await
                .unwrap()
        );
        assert!(
            !db.link_preexisting_disclosure_to_bug(5, "zz", 8)
                .await
                .unwrap()
        );
        assert!(
            !db.link_preexisting_disclosure_to_bug(6, "a", 8)
                .await
                .unwrap()
        );
        let rows = db.preexisting_disclosures_for_patch("p1@x").await.unwrap();
        assert_eq!(rows[0].bug_id, Some(7));
        assert_eq!(rows[0].bugid.as_deref(), Some("linux-7"));

        // Folding the bug into another moves the disclosure along.
        db.migrate_review_bugs(7, 8).await.unwrap();
        let rows = db.preexisting_disclosures_for_patch("p1@x").await.unwrap();
        assert_eq!(rows[0].bug_id, Some(8));
        assert_eq!(rows[0].bugid.as_deref(), Some("linux-8"));

        // The bug pipeline links the review and the disclosure in one
        // claim-checked write: without the bug's lease, neither changes.
        db.mark_preexisting_disclosed("p1@x").await.unwrap();
        db.reserve_preexisting_disclosures(
            "p1@x",
            &[candidate("b", &["mm/bar.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();
        let stale = db.with_bug_claim(7, "expired-worker");
        assert!(
            stale
                .link_review_and_disclosure_to_bug(5, 7, true, "b")
                .await
                .is_err()
        );
        let unlinked = |rows: Vec<PreexistingDisclosure>| {
            rows.into_iter()
                .find(|d| d.fingerprint == "b")
                .unwrap()
                .bug_id
        };
        assert_eq!(
            unlinked(db.preexisting_disclosures_for_patch("p1@x").await.unwrap()),
            None
        );
        db.link_review_and_disclosure_to_bug(5, 7, true, "b")
            .await
            .unwrap();
        assert_eq!(
            unlinked(db.preexisting_disclosures_for_patch("p1@x").await.unwrap()),
            Some(7)
        );
    }

    #[tokio::test]
    async fn test_open_bugs_in_files_and_reservation_bugid() {
        let db = setup_db().await;
        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at, duplicate_of_id)
             VALUES (11, 'linux-open-11', 'Null deref in foo_init', 'open', 'succeeded', 'r', 0, 0, 0, NULL),
                    (12, 'linux-dup-12', 'Duplicate bug', 'duplicate', 'succeeded', 'r', 0, 0, 0, 11),
                    (13, 'linux-inv-13', 'Dismissed bug', 'dismissed', 'succeeded', 'r', 0, 0, 0, NULL),
                    (14, 'linux-other-14', 'Unrelated file bug', 'open', 'succeeded', 'r', 0, 0, 0, NULL),
                    (15, 'linux-sec-15', 'Security vuln in foo_init', 'open', 'succeeded', 'r', 0, 0, 0, NULL)",
            (),
        )
        .await
        .unwrap();
        db.execute(
            r#"INSERT INTO bug_enrichments (bug_id, kind, tool, created_at, data_json)
               VALUES (11, 'verification', 'verify', 0, '{"description":"Detailed foo_init null deref","severity":"High","severity_explanation":"Kernel oops on boot","locations":[{"file":"mm/foo.c","function":"foo_init","line_range":{"start":10,"end":18}}]}'),
                      (12, 'verification', 'verify', 0, '{"description":"dup","severity":"High","locations":[{"file":"mm/foo.c","function":"foo_init"}]}'),
                      (13, 'verification', 'verify', 0, '{"description":"inv","severity":"High","locations":[{"file":"mm/foo.c","function":"foo_init"}]}'),
                      (14, 'verification', 'verify', 0, '{"description":"other","severity":"High","locations":[{"file":"net/bar.c","function":"bar_init"}]}'),
                      (15, 'verification', 'verify', 0, '{"description":"sec vuln","severity":"High","locations":[{"file":"mm/foo.c","function":"foo_init"}]}'),
                      (15, 'security_evaluation', 'sec', 1, '{"security_class":"vulnerability","score_tenths":78}')"#,
            (),
        )
        .await
        .unwrap();

        let bugs = db
            .open_bugs_in_files(&["mm/foo.c".to_string()])
            .await
            .unwrap();
        assert_eq!(bugs.len(), 1);
        assert_eq!(bugs[0]["bug_id"], serde_json::json!(11));
        assert!(bugs[0].get("bugid").is_none());
        assert_eq!(
            bugs[0]["description"],
            serde_json::json!("Null deref in foo_init")
        );
        assert_eq!(bugs[0]["severity"], serde_json::json!("High"));
        assert_eq!(
            bugs[0]["reasoning"],
            serde_json::json!("Kernel oops on boot")
        );

        let mut cand = candidate("fp-11", &["mm/foo.c"]);
        cand.bug_id = Some(11);
        cand.bugid = Some("linux-open-11".to_string());
        let won = db
            .reserve_preexisting_disclosures("p1@x", &[cand], same_fingerprint)
            .await
            .unwrap();
        assert_eq!(won.len(), 1);
        assert_eq!(won[0].bug_id, Some(11));
        assert_eq!(won[0].bugid.as_deref(), Some("linux-open-11"));

        let loaded = db.preexisting_disclosures_for_patch("p1@x").await.unwrap();
        assert_eq!(loaded[0].bug_id, Some(11));
        assert_eq!(loaded[0].bugid.as_deref(), Some("linux-open-11"));

        // Reserving the same canonical bug_id (or a duplicate folded into it)
        // from another file is blocked even when preexisting_disclosure_files
        // has no overlap, and dismissed bugs cannot be reserved.
        let mut cross_file = candidate("fp-cross", &["net/bar.c"]);
        cross_file.bug_id = Some(12); // duplicate of 11
        cross_file.bugid = Some("linux-dup-12".to_string());
        let mut dismissed_cand = candidate("fp-dismissed", &["net/bar.c"]);
        dismissed_cand.bug_id = Some(13); // dismissed
        dismissed_cand.bugid = Some("linux-inv-13".to_string());
        let won_cross = db
            .reserve_preexisting_disclosures(
                "p2@x",
                &[cross_file, dismissed_cand],
                same_fingerprint,
            )
            .await
            .unwrap();
        assert!(won_cross.is_empty());
    }

    #[tokio::test]
    async fn test_bug_files_migration_triggers_and_query_plan() {
        let db = setup_db().await;

        // Simulate upgrading an existing schema v25 database by dropping
        // migration 26 objects, rewinding user_version, and populating edge-case
        // enrichments before re-running migrate().
        db.conn
            .execute_batch(
                "DROP TRIGGER IF EXISTS trg_bug_enrichments_ai_bug_files;
                 DROP TRIGGER IF EXISTS trg_bug_enrichments_au_bug_files;
                 DROP TRIGGER IF EXISTS trg_bug_enrichments_ad_bug_files;
                 DROP TABLE IF EXISTS bug_files;
                 PRAGMA user_version = 25;",
            )
            .await
            .unwrap();

        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at)
             VALUES (101, 'linux-bf-101', 'Backfilled bug', 'open', 'succeeded', 'r', 0, 0, 0),
                    (102, 'linux-bf-102', 'Dynamic bug', 'open', 'succeeded', 'r', 0, 0, 0)",
            (),
        )
        .await
        .unwrap();

        // Simulate a legacy orphaned bug_enrichments row (referencing a deleted
        // bug from before foreign keys were enforced) to verify migration 26
        // skips orphans instead of failing with SQLITE_CONSTRAINT_FOREIGNKEY.
        db.conn
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO bug_enrichments (id, bug_id, kind, tool, created_at, data_json)
                 VALUES (200, 999999, 'verification', 'verify', 0,
                         '{\"source_files\":[\"mm/orphan.c\"],\"locations\":[{\"file\":\"mm/orphan_loc.c\"}]}');
                 PRAGMA foreign_keys = ON;",
            )
            .await
            .unwrap();

        db.execute(
            r#"INSERT INTO bug_enrichments (id, bug_id, kind, tool, created_at, data_json)
               VALUES (201, 101, 'candidate', 'cand', 0, 'not-valid-json'),
                      (202, 101, 'verification', 'verify', 0, NULL),
                      (203, 101, 'candidate', 'cand', 0, '"scalar"'),
                      (204, 101, 'raw_candidate', 'raw', 0, '[]'),
                      (205, 101, 'verification', 'verify', 0, '{"source_files":"not-array","locations":123}'),
                      (206, 101, 'verification', 'verify', 0, '{"severity":"High","source_files":["mm/a.c"," mm/b.c ","",42,null],"locations":[{"file":"mm/c.c"},{"file":"mm/a.c"},{"file":["mm/array.c"]},{"file":{"nested":"mm/obj.c"}},{"file":null},"str"]}'),
                      (207, 101, 'audit', 'audit', 0, '{"source_files":["mm/ignored.c"]}'),
                      (25001, 101, 'candidate', 'cand', 0, '{"locations":[{"file":"mm/chunk2.c"}]}')"#,
            (),
        )
        .await
        .unwrap();

        db.migrate().await.unwrap();

        let version: u32 = db
            .conn
            .query("PRAGMA user_version", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(version, crate::db::LATEST_SCHEMA_VERSION);

        async fn fetch_bug_files(db: &Database) -> Vec<(i64, i64, String)> {
            let mut rows = db
                .conn
                .query(
                    "SELECT enrichment_id, bug_id, file_path
                       FROM bug_files
                      ORDER BY enrichment_id, file_path",
                    (),
                )
                .await
                .unwrap();
            let mut out = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                out.push((
                    row.get::<i64>(0).unwrap(),
                    row.get::<i64>(1).unwrap(),
                    row.get::<String>(2).unwrap(),
                ));
            }
            out
        }

        let expected_backfill = vec![
            (206, 101, "mm/a.c".to_string()),
            (206, 101, "mm/b.c".to_string()),
            (206, 101, "mm/c.c".to_string()),
            (25001, 101, "mm/chunk2.c".to_string()),
        ];
        assert_eq!(fetch_bug_files(&db).await, expected_backfill);
        let mut bf_fk_rows = db
            .conn
            .query("PRAGMA foreign_key_check(bug_files)", ())
            .await
            .unwrap();
        assert!(bf_fk_rows.next().await.unwrap().is_none());

        // Remove the synthetic orphaned enrichment before verifying full DB FK check later.
        db.execute("DELETE FROM bug_enrichments WHERE id = 200", ())
            .await
            .unwrap();

        // Rewinding user_version and exercising multi-chunk backfill with a
        // small chunk size proves cursor advancement across multiple transactions.
        db.execute("DELETE FROM bug_files", ()).await.unwrap();
        db.execute("PRAGMA user_version = 25", ()).await.unwrap();
        let chunks = db
            .backfill_bug_files_with_chunk_size(25001, 3)
            .await
            .unwrap();
        assert!(
            chunks >= 3,
            "expected multi-chunk cursor advancement, got {chunks} chunks"
        );
        assert_eq!(fetch_bug_files(&db).await, expected_backfill);

        // Re-running migration 26 from user_version = 25 must be idempotent,
        // and calling backfill once user_version >= 26 must exit early.
        db.migrate().await.unwrap();
        assert_eq!(fetch_bug_files(&db).await, expected_backfill);
        assert_eq!(
            db.backfill_bug_files_with_chunk_size(25001, 3)
                .await
                .unwrap(),
            0
        );

        // AFTER INSERT trigger indexes string file paths and ignores JSON array/object $.file values.
        db.execute(
            r#"INSERT INTO bug_enrichments (id, bug_id, kind, tool, created_at, data_json)
               VALUES (208, 102, 'candidate', 'cand', 0, '{"severity":"Medium","locations":[{"file":"net/core/dev.c"},{"file":["net/bad.c"]},{"file":{"a":"b"}}]}')"#,
            (),
        )
        .await
        .unwrap();
        let after_insert = fetch_bug_files(&db).await;
        assert!(after_insert.contains(&(208, 102, "net/core/dev.c".to_string())));
        assert!(
            after_insert
                .iter()
                .filter(|(enr_id, _, _)| *enr_id == 208)
                .count()
                == 1
        );
        assert_eq!(
            db.open_bugs_in_files(&["net/core/dev.c".to_string()])
                .await
                .unwrap()
                .len(),
            1
        );

        // Updating verified_on_sha only preserves existing bug_files entries.
        db.execute(
            "UPDATE bug_enrichments
                SET data_json = json_set(data_json, '$.verified_on_sha', 'deadbeef')
              WHERE id = 208",
            (),
        )
        .await
        .unwrap();
        assert!(
            fetch_bug_files(&db)
                .await
                .contains(&(208, 102, "net/core/dev.c".to_string()))
        );

        // Updating locations replaces old file_path rows with the new paths.
        db.execute(
            r#"UPDATE bug_enrichments
                  SET data_json = '{"severity":"Medium","source_files":["net/core/skbuff.c"]}'
                WHERE id = 208"#,
            (),
        )
        .await
        .unwrap();
        let after_update = fetch_bug_files(&db).await;
        assert!(!after_update.contains(&(208, 102, "net/core/dev.c".to_string())));
        assert!(after_update.contains(&(208, 102, "net/core/skbuff.c".to_string())));

        // Changing kind out of indexed kinds clears bug_files rows for that enrichment.
        db.execute(
            "UPDATE bug_enrichments SET kind = 'audit' WHERE id = 208",
            (),
        )
        .await
        .unwrap();
        assert!(
            fetch_bug_files(&db)
                .await
                .iter()
                .all(|(enr_id, _, _)| *enr_id != 208)
        );

        // Deleting a bug cascades and leaves zero foreign key violations.
        db.execute("DELETE FROM bugs WHERE id = 101", ())
            .await
            .unwrap();
        assert!(fetch_bug_files(&db).await.is_empty());
        let mut fk_rows = db.conn.query("PRAGMA foreign_key_check", ()).await.unwrap();
        assert!(fk_rows.next().await.unwrap().is_none());

        // EXPLAIN QUERY PLAN for open_bugs_in_files must drive from bug_files
        // primary key into bugs INTEGER PRIMARY KEY for both 1-file and 100-file
        // IN lists without falling back to secondary indexes or json_each.
        for file_count in [1usize, 100usize] {
            let in_list = (0..file_count)
                .map(|i| format!("'mm/file_{i}.c'"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut plan_rows = db
                .conn
                .query(
                    &format!(
                        "EXPLAIN QUERY PLAN
                         SELECT {cols}
                           FROM bugs
                          WHERE +lifecycle_status = 'open'
                            AND +duplicate_of_id IS NULL
                            AND id IN (
                                SELECT bf.bug_id
                                  FROM bug_files bf
                                 WHERE bf.file_path IN ({in_list})
                            )
                          ORDER BY id ASC",
                        cols = crate::db::BUG_ROW_COLUMNS,
                    ),
                    (),
                )
                .await
                .unwrap();
            let mut plan = Vec::new();
            while let Some(row) = plan_rows.next().await.unwrap() {
                plan.push(row.get::<String>(3).unwrap());
            }
            let joined_plan = plan.join("\n");
            assert!(
                joined_plan.contains("SEARCH bugs USING INTEGER PRIMARY KEY"),
                "expected bugs rowid probe for {file_count} files, got:\n{joined_plan}"
            );
            assert!(
                joined_plan.contains("bf USING PRIMARY KEY"),
                "expected primary-key lookup on bug_files for {file_count} files, got:\n{joined_plan}"
            );
            assert!(
                !joined_plan.contains("bug_enrichments")
                    && !joined_plan.contains("json_each")
                    && !joined_plan.contains("idx_bugs_"),
                "query plan for {file_count} files must not scan bug_enrichments, json_each, or secondary bugs indexes:\n{joined_plan}"
            );
        }

        // EXPLAIN QUERY PLAN for chunked backfill must scan bug_enrichments by
        // INTEGER PRIMARY KEY rather than idx_bug_enrichments_kind.
        let mut backfill_plan_rows = db
            .conn
            .query(
                "EXPLAIN QUERY PLAN
                 SELECT e.id, e.bug_id, trim(sf.value, char(9, 10, 13, 32))
                 FROM bug_enrichments e
                 JOIN bugs b ON b.id = e.bug_id,
                      json_each(
                          CASE
                              WHEN +e.kind IN ('verification', 'candidate', 'raw_candidate')
                               AND json_valid(e.data_json) = 1
                               AND json_type(e.data_json) = 'object'
                               AND json_type(e.data_json, '$.source_files') = 'array'
                              THEN json_extract(e.data_json, '$.source_files')
                              ELSE '[]'
                          END
                      ) sf
                 WHERE e.id > 0
                   AND e.id <= 10000
                   AND +e.kind IN ('verification', 'candidate', 'raw_candidate')
                   AND sf.type = 'text'
                   AND trim(sf.value, char(9, 10, 13, 32)) != ''",
                (),
            )
            .await
            .unwrap();
        let mut backfill_plan = Vec::new();
        while let Some(row) = backfill_plan_rows.next().await.unwrap() {
            backfill_plan.push(row.get::<String>(3).unwrap());
        }
        let joined_backfill_plan = backfill_plan.join("\n");
        assert!(
            joined_backfill_plan.contains("SEARCH e USING INTEGER PRIMARY KEY"),
            "expected chunked backfill to scan bug_enrichments by INTEGER PRIMARY KEY, got:\n{joined_backfill_plan}"
        );
        assert!(
            !joined_backfill_plan.contains("idx_bug_enrichments_kind"),
            "chunked backfill must not use idx_bug_enrichments_kind:\n{joined_backfill_plan}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_offloaded_bug_and_disclosure_reads_on_file_backed_pool() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("offloaded_reads.db");
        let settings = crate::settings::DatabaseSettings {
            url: db_path.to_string_lossy().into_owned(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&settings).await.unwrap());
        db.migrate().await.unwrap();

        let blocking_pool = db
            .blocking_read_pool
            .as_ref()
            .expect("file-backed db must initialize blocking_read_pool");
        assert_eq!(blocking_pool.size, crate::db::BLOCKING_READ_POOL_SIZE);

        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at)
             VALUES (301, 'linux-mt-301', 'Multithread bug', 'open', 'succeeded', 'r', 0, 0, 0)",
            (),
        )
        .await
        .unwrap();
        db.execute(
            r#"INSERT INTO bug_enrichments (bug_id, kind, tool, created_at, data_json)
               VALUES (301, 'verification', 'verify', 0, '{"severity":"High","locations":[{"file":"mm/page_alloc.c"}]}')"#,
            (),
        )
        .await
        .unwrap();
        db.reserve_preexisting_disclosures(
            "mt-p1@x",
            &[candidate("mt-fp", &["mm/page_alloc.c"])],
            same_fingerprint,
        )
        .await
        .unwrap();

        // Spawn more concurrent offloaded reads than BLOCKING_READ_POOL_SIZE
        // across all four offloaded read paths to exercise semaphore queueing,
        // exclusive query_only connection checkout, and RAII permit return.
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let db_open = db.clone();
            tasks.push(tokio::spawn(async move {
                let open = db_open
                    .open_bugs_in_files(&["mm/page_alloc.c".to_string()])
                    .await
                    .unwrap();
                assert_eq!(open.len(), 1);
                assert_eq!(open[0]["bug_id"], serde_json::json!(301));
            }));

            let db_disc = db.clone();
            tasks.push(tokio::spawn(async move {
                let disclosures = db_disc
                    .preexisting_disclosures_in_files(&["mm/page_alloc.c".to_string()])
                    .await
                    .unwrap();
                assert_eq!(disclosures.len(), 1);
                assert_eq!(disclosures[0].fingerprint, "mt-fp");
            }));

            let db_list = db.clone();
            tasks.push(tokio::spawn(async move {
                let (listed, total) = db_list
                    .list_bugs(crate::db::ListBugsParams {
                        visibility: crate::db::BugVisibility::Unrestricted,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(total, 1);
                assert_eq!(listed.len(), 1);
                assert_eq!(listed[0].id, 301);
                assert!(
                    listed[0]
                        .enrichments
                        .iter()
                        .any(|e| e.kind == "verification")
                );
            }));

            let db_vec = db.clone();
            tasks.push(tokio::spawn(async move {
                let corpus = db_vec.list_all_bugs_for_vector_search().await.unwrap();
                assert_eq!(corpus.len(), 1);
                assert_eq!(corpus[0].id, 301);
                assert!(
                    corpus[0]
                        .enrichments
                        .iter()
                        .any(|e| e.kind == "verification")
                );
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            blocking_pool.sem.available_permits(),
            crate::db::BLOCKING_READ_POOL_SIZE
        );
    }
}
