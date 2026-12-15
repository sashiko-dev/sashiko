# Design: Assignee Bug Access and MAINTAINERS Reconciliation

## Problem

Two authorization gaps prevent maintainers and contributors from triaging
bugs explicitly assigned to them on `sashiko.dev`:

1. **Bug assignees hold no authority or sign-in standing.**
   A `Manage`-level maintainer can assign any bug to an email address via
   `BugAction::Assign`, and Sashiko emails the assignee a capability link
   asking them to investigate or triage it. However:
   - `is_sign_in_eligible` only admits `[server.acl]` identities and
     addresses present in `MAINTAINERS` / `bugs_access.toml`, so a
     subsystem developer not listed in `MAINTAINERS` cannot sign in.
   - `Principal::access_to_with_bugid`, `bug_access`, `readable_bug_ids`,
     and `BugVisibility` never consult `bugs.assignee`. An authenticated
     assignee visiting the emailed link receives only capability
     `BugAccess::Read` (`can_comment == false`, `can_manage == false`),
     leaving comment and status controls disabled, and `GET /api/bugs?assignee=me`
     hides assigned bugs whose sections do not match the caller.

2. **Stored `bug_subsystems` rows go stale when upstream `MAINTAINERS`
   changes, and `GLOBAL_MAINTAINERS` is never refreshed at runtime.**
   - `bug_subsystems` (`source = 'maintainers_section'`) is written when a
     bug is created or verified and never updated afterward. When upstream
     renames or reorganizes a `MAINTAINERS` section (for example,
     renaming `MEMORY MAPPING` into `MEMORY MANAGEMENT - VMA`), a
     maintainer's current `MAINTAINERS` section no longer matches older
     bugs' stored rows.
   - `reconcile_upstream_grant_sections` only reconciles
     `bug_upstream_sections` (from `bugs_access.toml`), not
     `bug_subsystems`.
   - `GLOBAL_MAINTAINERS` is initialized once at daemon startup via
     write-once `init_global_maintainers` and is never reloaded after
     `GitSyncWorker` fetches upstream git updates.

## Goals

- Allow any non-blocklisted user who is currently assigned at least one
  bug to request a magic sign-in link.
- Grant an authenticated assignee `BugAccess::Manage` (capped by any
  scoped API token `max_access`) and listing/duplicate visibility on bugs
  directly assigned to them, while keeping unrelated bugs and
  whole-subsystem stats facets strictly isolated.
- Automatically reconcile `bug_subsystems` (`source = 'maintainers_section'`)
  when `MAINTAINERS` file-matching rules change, both on daemon startup
  and after `GitSyncWorker` fetches a new `MAINTAINERS` blob.
- Hot-reload `GLOBAL_MAINTAINERS` in `GitSyncWorker` whenever the
  top-of-trunk `MAINTAINERS` blob changes so newly added `M:`/`R:`
  maintainers gain access without a daemon restart.

## Non-Goals

- Reconciling historical `patchset_maintainer_sections` on every
  `MAINTAINERS` change (patchsets are orders of magnitude larger and
  embargo windows are short).
- Granting assignees global visibility, raw LLM interaction transcripts
  (`has_global_bug_visibility`), or access to unassigned bugs in the same
  subsystem.

## Design

### Part 1: Assignee Sign-In, Visibility, and Triage Authority

#### 1.1 Sign-In Eligibility (`src/server.rs`, `src/db.rs`)
- Keep `is_sign_in_eligible(email, acl, maintainers)` for static ACL and
  `MAINTAINERS` / `bugs_access.toml` checks.
- In `request_link`, if an email is non-empty, not in
  `[server.acl].blocklist`, and not statically eligible, gate it through
  `is_notifiable_address` (must parse as a plain `lettre::Address`, must
  not be a known or `MAINTAINERS` `L:` mailing list, and must not match
  Sashiko's own SMTP sender address) before querying
  `db.has_assigned_bug(email)`:
  ```sql
  SELECT EXISTS(SELECT 1 FROM bugs WHERE assignee = ? COLLATE NOCASE)
  ```
- Add an idempotent covering index during startup migration:
  ```sql
  CREATE INDEX IF NOT EXISTS idx_bugs_assignee_nocase
      ON bugs(assignee COLLATE NOCASE, lifecycle_status)
  ```
  so both `has_assigned_bug` and `BugVisibility` assignee predicates use
  an O(log N) index lookup rather than a table scan.
- Matching any assigned bug (regardless of `lifecycle_status`) ensures an
  assignee who just dismissed or closed a bug is not locked out of adding
  a follow-up comment; clearing `assignee` immediately revokes both
  sign-in eligibility and per-bug access even before a JWT expires.
- A DB error in `has_assigned_bug` logs an error and fails closed
  (`false`), preserving constant-response non-enumeration (`200 OK`) and
  timing equalization.

#### 1.2 Per-Bug Authorization (`src/access.rs`, `src/server.rs`, `src/db.rs`)
- Add `Principal::is_assigned(&self, assignee: Option<&str>) -> bool`:
  true iff `self.authenticated && !self.email.is_empty()` and trimmed
  `assignee` matches `self.email` ASCII case-insensitively. Because
  blocklisted identities resolve to `Principal::anonymous()`
  (`authenticated: false`), blocklisted addresses never match.
- Add `Principal::access_to_bug(&self, attributed: &[SectionTitle], assignee: Option<&str>, has_bugid: bool) -> BugAccess`:
  - `self.operator || self.global_maintainer || self.is_assigned(assignee)`
    yields `BugAccess::Manage` (still capped by `self.max_access`).
  - `access_to` and `access_to_with_bugid` delegate to `access_to_bug`
    with `assignee = None`, preserving patchset embargo checks and
    existing callers.
- Assigning a bug is an explicit delegation by a `Manage`-level
  maintainer (who often asks the assignee to dismiss, close, or reassign
  it), so `Manage` is the appropriate level. `BugAction::MarkDuplicate`
  still independently checks `Manage` on the canonical target bug, so an
  assignee cannot read or mutate unrelated bugs.
- Thread `bug.assignee.as_deref()` into `bug_access` and
  `bug_access_for_query` (all callers already hold the loaded `Bug`,
  including `readable_canonical_target` once it loads `canonical` before
  checking access).
- Add `Database::assignees_for_bugs(&self, bug_ids: &[i64])` and consult
  it in `readable_bug_ids` alongside `authorizing_sections_for_bugs`, so
  embedded bug lists and duplicate links reflect assignee read rights.

#### 1.3 Scoped Bug Listing & Counts (`src/db.rs`, `src/db/stats_queries.rs`, `src/server.rs`)
- Replace `BugVisibility::Sections(&'a [String])` with:
  ```rust
  pub enum BugVisibility<'a> {
      Unrestricted,
      Scoped {
          sections: &'a [String],
          assignee: Option<&'a str>,
      },
  }
  ```
  with `Default` returning `Scoped { sections: &[], assignee: None }`
  (fail-closed).
- `Principal::visibility(&'a self, scope: &'a [String])` sets
  `assignee = (self.authenticated && !self.email.is_empty()).then_some(self.email.as_str())`
  when `max_access` permits reading.
- In `Database::list_bugs` and `Database::get_subsystems_bug_counts`:
  - If `sections` is empty and `assignee` is `None`, return empty.
  - Otherwise match `id IN (<authorized_bug_ids_subquery>)`,
    `assignee = ? COLLATE NOCASE`, or the disjunction
    `(id IN (...) OR assignee = ? COLLATE NOCASE)` when both are present.
- In `list_bug_subsystems`, include the lowercased `assignee` in the
  `bug_subsystems_cache` key so scoped caches remain isolated per user.
- In `Database::get_bug_subsystem_facets_o1` (O(1) stats dashboard):
  deliberately use only `sections` and **not** `assignee`. Aggregate
  rows in `stats_bug_subsystem_facets` count all bugs in a subsystem;
  matching them for an assignee of one bug would leak counts of
  unrelated bugs in that subsystem.

### Part 2: MAINTAINERS Hot-Reload and `bug_subsystems` Reconciliation

#### 2.1 Fingerprints & Blob Tracking (`src/maintainers.rs`)
- Record `source_blob_oid: Option<String>` on `MaintainersIndex` when
  loaded via `from_top_of_trunk` (using `git rev-parse <ref>` for the
  selected ref, or `None` for disk fallback). Add
  `MaintainersIndex::top_of_trunk_blob_oid_async(repo_path)` using
  `git_cmd::in_dir_async` with the same ref precedence so `GitSyncWorker`
  can detect changes cheaply without re-parsing the full file.
- Add `MaintainersIndex::maintainers_sections_fingerprint(&self) -> String`:
  a SHA-256 hex digest over all parsed sections' canonical `(name, files,
  excludes, regexes)` rules (sorted by section name).
  - Section renames, additions, removals, and `F:`/`X:`/`N:` edits change
    this fingerprint and trigger DB reconciliation.
  - Pure `M:`/`R:`/`S:`/comment edits leave this fingerprint unchanged,
    allowing instant in-memory hot-reload with zero DB walk.
- Add `FileMatcher::match_files` to reuse the indexed bucket matcher
  across all bugs during reconciliation.
- Add `replace_global_maintainers(index: Arc<MaintainersIndex>)` to
  atomically swap the `RwLock`-guarded `GLOBAL_MAINTAINERS`.

#### 2.2 Bug Subsystems Reconciliation (`src/db.rs`, `src/backfill.rs`)
- Store the last reconciled fingerprint in `meta` under
  `"maintainers_sections_fingerprint"`.
- `reconcile_bug_maintainer_sections(db: &Database)`:
  - Requires `index.is_ready_for_reconcile() && !index.sections().is_empty()`
    so non-`MAINTAINERS` projects (`without_maintainers()`) or failed git
    reads never wipe stored rows.
  - Returns immediately if the stored meta fingerprint matches.
  - Walks all bugs in pages (`bug_ids_after`), skipping bugs with no
    `attributable_files()` (preserving legacy unfileable bugs).
  - Computes current `MAINTAINERS` sections with `index.file_matcher()`.
  - Calls `db.reconcile_bug_maintainer_sections_batch(&rows)`, which runs
    one short `begin_immediate_transaction` per page:
    - Reads existing `bug_subsystems` rows with
      `source = 'maintainers_section'` for each bug.
    - Skips the bug completely (zero writes) when the set of titles is
      unchanged.
    - For changed bugs, stamps `audit_author = 'system'`,
      `audit_tool = 'maintainers_reconcile'`, `audit_model = NULL`
      **without modifying `bugs.updated_at`** (preserving listing sort
      order, `fix_check` cursors, and 60-day fixed metrics).
    - Deletes stale `source = 'maintainers_section'` rows not in the new
      set and upserts newly matched rows via `UPSERT_BUG_SUBSYSTEM_SQL`.
      Unrelated `path_prefix` / `caller_supplied` rows are preserved, and
      existing SQLite audit and `stats_bug_section_links` triggers keep
      audit history and O(1) stats rollups consistent automatically.
  - Writes `"maintainers_sections_fingerprint"` to `meta` only after the
    walk finishes, so interrupted walks resume cleanly.

#### 2.3 Startup & `GitSyncWorker` Integration (`src/main.rs`, `src/worker/sync.rs`)
- At daemon startup (`src/main.rs`), run
  `reconcile_bug_maintainer_sections(&db)` right alongside
  `reconcile_upstream_grant_sections(&db)`.
- Extend `GitSyncWorker` with `.with_maintainers_sync(project, db)`
  (optional so unit tests calling `GitSyncWorker::new(repo_path)` remain
  unchanged).
- At the end of `sync_all_remotes` when `project.uses_maintainers()`:
  1. When `fetched > 0`, check `top_of_trunk_blob_oid_async(&self.repo_path)`.
  2. If the blob OID differs from the currently installed
     `GLOBAL_MAINTAINERS` (or the installed index is not ready), reload
     `MaintainersIndex::load_for_project` inside
     `tokio::task::spawn_blocking`, swapping it with
     `replace_global_maintainers` only if `is_ready_for_reconcile()` and
     non-empty (never replacing a working index with an empty fallback on
     transient git errors).
  3. Always run the fingerprint-gated `reconcile_bug_maintainer_sections`
     and `reconcile_upstream_grant_sections` checks (even when the blob
     OID is unchanged or `fetched == 0`), so a failed startup or prior
     reconciliation self-heals on the next sync cycle while remaining an
     O(1) `meta` lookup when already converged.
