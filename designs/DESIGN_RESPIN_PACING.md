# Design: Respin Pacing (`respin_pacing_hours`)

## 1. Problem

When a contributor sends rapid follow-up revisions (`v1`, `v2`, `v3`, ...) of a
mailing-list patch series without waiting for maintainer feedback, automated
AI reviews published immediately on every revision create two problems:

1. **List noise and "LLM-as-CI" loops:** Authors can use Sashiko's public
   mailing-list replies to iterate every few minutes or hours, cluttering
   public threads and consuming maintainer attention before the series settles.
2. **Stale embargoed emails:** When a subsystem already embargoes `v(n)` (or
   `v(n)` is under a pacing embargo) and `v(n+1)` arrives after `v(n)` has
   finished reviewing, `v(n)`'s held-back review notifications would still be
   queued and mailed once `v(n)`'s embargo expires, even though `v(n+1)` has
   already superseded it.

Existing `embargo_hours` delays every revision statically from arrival time; it
cannot distinguish a first posting (`v1`) or a patient follow-up after maintainer
review from a rapid self-driven respin.

## 2. Design Goals

- Keep `v1` unpaced by default (subject only to any static `embargo_hours`).
- Apply a simple, predictable **flat `H`-hour pacing window** (default `24`,
  `0` = disabled) on every fast mailing-list revision from non-maintainers,
  configurable in `projects/<project>/mailing_lists.toml` at `[defaults]` and
  per-list scope with the same cross-posting precedence as `embargo_hours`.
- Never weaken an existing static `embargo_hours` embargo; combine via `MAX`.
- Release clean reviews immediately through the existing
  `CLEAN_PATCHSET_PREDICATE` + `release_patchset_results` path (authorized
  maintainers can also still inspect and release embargoed results early).
- Never pace maintainers or reviewers (`M:`/`R:` in `MAINTAINERS`, catch-all
  maintainers, `bugs_access.toml` `read_write` grants, or `server.acl.admins`,
  minus `server.acl.blocklist`), and reset pacing when the prior revision was
  manually released early or received a non-author maintainer reply.
- Leave forge pull requests, local git imports, and API submissions unaffected.
- Suppress unsent notifications for a superseded terminal `v(n)` (both
  embargoed and unembargoed) **without** clearing `v(n)`'s `embargo_until` (so
  an author cannot unhide `v(n)`'s findings on the Web UI early by sending a
  dummy `v(n+1)`), while releasing unstamped pre-existing bug reservations and
  clearing stamps on cancelled `Pending` review emails so `v(n+1)` is not
  blocked from reporting them.
- Keep the schema migration strictly additive (rollback-safe) and eliminate
  ingestion/reviewer races around `embargo_until`, deferred `Pending`
  promotion, `notifications_suppressed`, and `rerun_patchset`.

## 3. Configuration

Add `respin_pacing_hours` to `src/email_policy.rs`:

- `DEFAULT_RESPIN_PACING_HOURS: u32 = 24`.
- `DefaultListPolicy::respin_pacing_hours: u32` with
  `#[serde(default = "default_respin_pacing_hours")]` and `24` in
  `DefaultListPolicy::default()`. Setting `0` disables pacing.
- `MailingListPolicy::respin_pacing_hours: Option<u32>`.

Both structs remain `#[serde(deny_unknown_fields)]`. Existing
`DefaultListPolicy { ... }` struct literals use `..Default::default()`.

### 3.1 Cross-Posting Resolution

Extract a shared `resolve_list_delay_hours` helper in `src/main.rs` used by
both `calculate_embargo_hours` and `calculate_respin_pacing_hours`:

1. Match the article's resolved `subsystems` addresses against `policy.lists`
   using exact lowercased `patch::extract_canonical_mailbox` equality (with
   `identify_subsystems` also matching custom rules and known lists against the
   canonical mailbox rather than raw display names, and with no raw substring
   fallback, so a `Cc:` display name or lookalike address cannot trigger a
   list's `0`-hour override).
2. Extract bracketed tags via `extract_subject_prefixes` (ignoring `patch`,
   `rfc`, `vN`, and `n/m`).
3. Among matched lists that explicitly set the selected field (`Some(hours)`),
   collect `explicit_delays` and, when the list's `subject_prefixes` intersect
   the subject tags, `prefix_matched_delays`.
4. Return `min` of `prefix_matched_delays` if non-empty, else `min` of
   `explicit_delays` if non-empty, else the corresponding `[defaults]` value.

Thus an explicit `respin_pacing_hours = 0` on a list overrides a non-zero
default and disables pacing on cross-posted series (matching `embargo_hours`).
`EmailPolicyConfig` is already hot-reloaded once per DB-worker batch.

### 3.2 Per-Project TOML Files

- `projects/linux/mailing_lists.toml`: set `respin_pacing_hours = 24` in
  `[defaults]` with documentation.
- `projects/sashiko/mailing_lists.toml`: set `respin_pacing_hours = 0` in
  `[defaults]` (GitHub webhook profile, `track = false`).
- Dual-mode repositories such as `projects/e2fsprogs/mailing_lists.toml` serve
  both NNTP mailing lists and GitHub PRs; PRs are excluded in code (Section 4)
  so mailing-list traffic can still inherit `[defaults]`.
- `projects/{gcc,qemu,e2fsprogs}/mailing_lists.toml` set `track = true` and
  omit `respin_pacing_hours`, inheriting `24` for NNTP submissions. Because
  `ProjectId::uses_maintainers()` is `false` for non-Linux projects and only
  `projects/linux/bugs_access.toml` currently exists, non-admin maintainers on
  those lists are paced and their replies do not reset pacing unless
  `bugs_access.toml` `read_write` grants are added or those lists explicitly
  set `respin_pacing_hours = 0`.

## 4. Scope (`MessageSource`)

Respin pacing applies **only** to mailing-list submissions:

```text
source == MessageSource::Nntp && mr_url.is_none() && mr_number.is_none()
```

| `MessageSource` | Paced? | Rationale |
|-----------------|--------|-----------|
| `Nntp` | Yes (unless `mr_url`/`mr_number` set) | Live/polled public mailing-list traffic (matches `ingest_filter` and strict author matching). |
| `GitFetch` | No | Forge PRs and local git range fetches; PRs have empty `To:/Cc:` and would otherwise inherit `[defaults]`. |
| `GitImport` | No | Bulk local git imports. |
| `GitArchive` | No | Offline Lore `--download` archive imports (`receipt: None`); still subject to `ingest_filter` and `is_strict_author`, matching `Nntp`. |
| `ApiInject` | No | Explicit authenticated API mbox submissions. |
| `ApiFetchThread` | No | Explicit authenticated on-demand Lore thread fetches. |

## 5. Maintainer Exemption & Spoof-Safe Parsing

Make `patch::extract_canonical_mailbox` (`src/patch.rs`) `pub` and use it
instead of `extract_email` or `email_policy::extract_bare_email` (both of which
take the first `<...>` and can be spoofed via display names such as
`"<maint@kernel.org>" <attacker@evil.com>`). `extract_canonical_mailbox`
tracks RFC 5322 quoted display names and escapes, requires a trailing `>`, and
rejects multiple angle brackets, separators, whitespace, and control characters
(failing closed to `None` on malformed headers or trailing comments).

To keep upstream ingestion and lineage consistent with this guarantee:

- `parse_email` (`src/patch.rs`) validates `X-Original-From` (`is_b4_alias`)
  against the parsed `From` address returned by `mail_parser` rather than
  `extract_email` on the formatted author string.
- `authors_match`, `same_author_email`, and `author_email_candidates` extract
  the trailing canonical mailbox via `extract_canonical_mailbox` (requiring a
  single `@` with non-empty local and domain parts). A nullable column
  `patchsets.canonical_author_email` (populated in `create_patchset_in_tx` and
  backfilled in the `v28` migration only when `MULTI_ANGLE_AUTHOR_PREDICATE`
  holds, remaining `NULL` for normal rows) and its keyed partial index
  `idx_patchsets_multi_angle_author_date` on
  `patchsets(canonical_author_email, date DESC) WHERE canonical_author_email IS NOT NULL AND mr_number IS NULL`
  are unioned into `subject_author_candidates` alongside
  `idx_patchsets_author_email_date` (excluding `MULTI_ANGLE_AUTHOR_PREDICATE`
  from the first branch, dropping the shared outer `LIMIT 100`, and verifying
  with `same_author_email` in Rust) so a `v(n)` carrying angle brackets inside
  a quoted display name links in `O(log N)` without scanning unrelated rows or
  being evicted by spoofed multi-angle rows.
- `Database::message_is_cover_letter_for` rejects reply subjects via
  `is_reply_subject`, ping subjects via `is_ping_subject`, and git
  request-pull subjects via `is_git_pull_subject`, requires `total_parts > 0`,
  requires an owning cover-letter row in `patchsets`
  (`cover_letter_message_id = m.message_id` and `COALESCE(subject_index, 0) = 0`)
  so unowned `messages` rows (diff-less pings, git request-pull emails, and
  `ingest_filter`-rejected cover letters) cannot be adopted as `v(n)`'s cover
  letter, and compares authors using `same_author_email`.

Add `MaintainersIndex::has_read_write_access_for_address` (`src/maintainers.rs`):

- Returns `true` when `is_global_maintainer(address)` (catch-all `F: *`/`*/`
  sections such as `THE REST`) or `section_access_for_address(address)` holds
  at least one `AccessLevel::ReadWrite` entry.
- Includes `M:` and `R:` entries from `MAINTAINERS` (unless removed or replaced
  by `bugs_access.toml`) and explicit `bugs_access.toml` `read_write` grants
  (including on non-Linux projects).
- Excludes `bugs_access.toml` `read`-only observer grants so pacing stays
  faithful to `M:`/`R:` maintainer/reviewer authority.

Add `access::is_maintainer_or_admin(raw_from, acl, maintainers)`
(`src/access.rs`):

1. Extract the unstripped mailbox via `extract_canonical_mailbox` (preserving
   `+tag` so blocklist checks match the raw mailbox, consistent with caller
   auth). Require a single `@` with non-empty local/domain parts.
2. Return `false` if `acl.is_blocklisted(mailbox)`.
3. Return `acl.is_admin(mailbox) || maintainers.is_some_and(|m| m.has_read_write_access_for_address(mailbox))`.
   This deliberately avoids `acl.is_known_identity`, which also includes
   `bug_reporters` and `ingest` identities.

`GLOBAL_MAINTAINERS` is already initialized before both the DB worker and
`Reviewer` start and hot-reloaded by `GitSyncWorker`. `AclSettings`
(`settings.server.acl`) is cloned and passed into `process_parsed_article`
alongside `ReviewSettings`.

## 6. Flat `H`-Hour Pacing Schedule

Given patchset `v(n+1)` with resolved `H = respin_pacing_hours > 0`,
`window_secs = H * 3600` (saturating), arrival timestamp
`base_time = metadata.received_date.unwrap_or(now)`, and server wall clock
`now`:

1. Let `effective_base = base_time.min(now)` so a forged future `Received:` or
   `Date:` cannot bypass or inflate pacing, while historical backfill preserves
   its past timestamp.
2. If `effective_base + window_secs <= now`, return `None` (historical backfill
   or already older than `H` hours).
3. Read `v(n+1)`'s fresh row from `tx_conn`. Skip if missing, a forge PR,
   `embargo_released_early != 0`, already closed to new parts
   (`CLOSED_TO_NEW_PARTS_SQL`), authored by a maintainer/admin, or
   `previous_patchset_id IS NULL` (`v1`).
4. Walk `previous_patchset_id` up to **32 hops** (with a visited-set cycle
   guard initialized with `v(n+1).id`), skipping ancestors whose status is
   `Failed`, `Failed To Apply`, or `FailedToApply` so a broken submission
   cannot reset or bypass pacing. If only failed ancestors exist (or a cycle or
   the hop limit is reached), return `None`.
5. **Early-release reset:** If `ancestor.embargo_released_early != 0`, return
   `None`.
6. **Window computation:**
   - **Reviewed & unembargoed** (`status == 'Reviewed'` and
     `embargo_until IS NULL` or `embargo_until <= now`):
     - `anchor = COALESCE(visible_at, embargo_until, date).min(now)` (clamped
       to `now` so a legacy row with a future `Date:` cannot produce a
       far-future embargo).
     - If `now - anchor < window_secs`, candidate is `anchor + window_secs`
       (smooth `H`-hour spacing from visibility with no cliff at `H - 1m` vs
       `H + 1m`). Otherwise return `None`.
   - **In-flight, cancelled, skipped, or actively embargoed** (all other
     non-failed statuses, or `Reviewed` with `embargo_until > now`):
     - If `embargo_until > now` or `now - ancestor.date < window_secs`,
       candidate is `effective_base + window_secs` (returning `None` if
       `<= now`). Otherwise return `None`.
7. **Maintainer-reply reset:** Only when step 6 produced a candidate (avoiding
   extra DB queries on the fast path), run a bounded BFS
   (`Database::patchset_has_maintainer_reply`, max **256** unseen
   non-submission rows read) over `messages.in_reply_to` starting from
   `ancestor`'s `cover_letter_message_id` and up to 256 rows of
   `patches.message_id` (`ORDER BY part_index ASC, id ASC`):
   - Exclude patch and cover-letter `Message-ID`s (`patches.message_id`,
     `patchsets.cover_letter_message_id` via indexed `NOT EXISTS` checks on
     bare and angle-bracketed forms) as well as `v(n+1)`'s
     `cover_letter_message_id` and the incoming `metadata.message_id`
     (`extra_skip_msg_ids`) **in SQL before `LIMIT`**
     (`query_non_submission_replies_to`), so a 256+-patch series's own
     earlier-dated patches never consume the read budget ahead of discussion
     replies. Keep `submission_message_norms` as defense-in-depth and charge
     only unseen, non-submission rows against the 256-row cap. This blocks
     walking into `v(n+1)` when threaded under `v(n)` and into sibling patches.
   - Skip Sashiko's own messages (`is_sashiko_review_message`) as candidates,
     while continuing to walk replies underneath them.
   - Ignore author self-replies (comparing `canonicalize_email` against both
     `v(n+1).author` and `ancestor.author`), while still walking underneath
     them so a maintainer replying to the author's follow-up note is found.
   - If a remaining reply satisfies `is_maintainer_or_admin`, return `true`
     (reset -> no pacing).
   - If the 256-row bound is hit without seeing a maintainer reply, return
     `false` (fail-closed, preventing an author from bypassing pacing by
     flooding 256 non-maintainer replies).
   - Note: `messages.date` is not trusted to gate the reply; membership in
     `ancestor`'s reply subtree (excluding later submissions) is sufficient.
8. **Apply monotonically:** Write `candidate` via
   `set_patchset_embargo_until_if_non_terminal`, which updates:
   - `embargo_until = MAX(embargo_until, candidate)` (handling `NULL`),
   - only when `NOT CLOSED_TO_NEW_PARTS_SQL` and `embargo_released_early = 0`.
   Static `embargo_hours` is therefore never weakened, and a duplicate part of
   a manually released patchset never re-embargoes it.
9. **Clean `v(n+1)` release:** Gate `CLEAN_PATCHSET_PREDICATE` on
   `COALESCE(p.notifications_suppressed, 0) = 0` so an unsuppressed clean
   `v(n+1)` still releases immediately through `release_patchset_results`
   (stamping `visible_at = now`), while releasing unstamped pre-existing bug
   reservations on a superseded `v(n)` (Section 7) never unhides `v(n)` early
   before its `embargo_until` expires.

## 7. Superseding `v(n)`'s Unsent Embargoed Notifications

- **In-flight `v(n)` (`Pending`, `In Review`, `Fetching`, `Incomplete`,
  `Awaiting Review`):** `apply_previous_version` already calls
  `cancel_patchset(pred.id, true)`, which transitions `v(n)` to `Cancelled` and
  calls `cancel_outbox_for_patchset`.
- **Terminal `v(n)` (`Reviewed`, `Failed`, `Failed To Apply`):** When
  `cancel_patchset` returns `false` inside `apply_previous_version` (under the
  same `BEGIN IMMEDIATE` transaction), call
  `suppress_superseded_patchset_notifications(pred.id)`:
  - When `status IN ('Reviewed', 'Failed', 'Failed To Apply')` (whether
    embargoed or unembargoed), set `notifications_suppressed = 1` while leaving
    `embargo_until` intact. Covering unembargoed terminal rows too closes the
    window where a racing worker committed terminal status before calling
    `queue_patchset_summary_email`/`queue_patchset_failure_email`, and lets
    `sweep_ghost_*` cancel stale `Sending` rows instead of re-queueing them.
  - Gated on the same `UPDATE` matching (`updated > 0`), call
    `cancel_outbox_for_patchset(pred.id, "Cancelled: superseded by newer series version")`
    so any unsent `Pending`/`Embargoed` rows become `Cancelled`, without
    touching `Sent`, `Sending`, or `Failed` rows (safe for `EmailWorker`'s
    in-memory SMTP retries while holding `Sending`).
  - Inside the same transaction, delete unstamped `preexisting_disclosures`
    rows (`disclosed_at IS NULL`) for `pred`'s patches not referenced by
    another live unsuppressed patchset (so they are not locked for 14 days
    under `RESERVATION_TTL_SECS`), and for any patch whose `Pending`
    `review_notification` email was just cancelled, delete stamped
    `preexisting_disclosures` rows (`disclosed_at IS NOT NULL`) when no other
    `Sent`, `Sending`, `Locked`, `Pending`, or `Embargoed` review email exists
    for that `patch_message_id` (so an unsent email never permanently locks a
    disclosure, while already-sent/in-flight emails remain stamped). Because
    `CLEAN_PATCHSET_PREDICATE` requires
    `COALESCE(p.notifications_suppressed, 0) = 0`, releasing unstamped
    reservations does not cause an embargoed suppressed `v(n)` to be unhidden
    early on the Web UI before `embargo_until` expires.
- **Release worker handling:** Add `EmbargoReleaseMode` (`Release | Suppressed`)
  and `EmbargoReleaseToken` (`started_at`, `target_review_count`, and monotonic
  `generation` allocated via `meta('embargo_release_seq')` and stored at
  `meta('embargo_release_gen:<id>')`) returned by
  `claim_patchset_embargo_release_with_token(id, now)` (checked against the
  active worker claim generation when claimed, alongside
  `EmbargoReleaseClaim` for callers that only need the mode). When `Suppressed`,
  `release_patchset_results` skips `queue_patchset_notifications` and calls
  `clear_suppressed_embargo_for_claim(id, token)`, which atomically verifies
  the token, terminal status, active worker claim generation, and
  `notifications_suppressed != 0`, cancels any straggler outbox rows and
  releases their disclosures, and clears `embargo_until` once expired. When
  `Release`, `queue_patchset_notifications` re-checks the token before each
  step, stops without touching outbox if the token was lost (e.g. to
  `rerun_patchset`), switches to `clear_suppressed_embargo_for_claim` if
  concurrently suppressed, and clears `embargo_until` via
  `clear_patchset_embargo_for_claim(id, token)` (falling back to
  `clear_suppressed_embargo_for_claim` if concurrently suppressed). Errors
  release `embargo_release_started_at` via the fenced
  `clear_patchset_embargo_release_claim_for(id, token)`.
- **Outbox & worker guards:**
  - `queue_patchset_notifications` re-checks `is_patchset_notifications_suppressed`
    before each patch, before each inherited Patchwork check inside the
    `get_inherited_clean_patches` loop, and before
    `queue_patchset_summary_email` / `release_embargoed_forge_outbox`.
  - `insert_review_email_outbox` and `insert_patchset_email_outbox` return
    `Ok(false)` (without inserting, refreshing, or stamping
    `preexisting_disclosures`) when `ps.notifications_suppressed != 0`.
  - `lock_pending_email` cancels `Pending`/`Embargoed` rows whose parent
    patchset has `status = 'Cancelled' OR notifications_suppressed != 0`.
  - `sweep_ghost_emails` cancels stale `Sending` rows (`locked_at < now - 600`)
    for `Cancelled` or `notifications_suppressed != 0` patchsets instead of
    returning them to `Pending`.
  - `cancel_outbox_for_patchset`, `lock_pending_patchwork`, and
    `sweep_ghost_patchwork` guard `patchwork_outbox` with a `NOT EXISTS` check
    for any other live unsuppressed patchset referencing the same `message_id`
    so suppressing or cancelling one twin never cancels a live twin's check.
    `insert_patchwork_outbox` takes `patchset_id` and checks that specific
    row's active claim, `status != 'Cancelled'`, and
    `notifications_suppressed = 0` (preventing a suppressed twin from
    enqueueing or reviving a check via a live twin).
    `release_preexisting_reservations_for_patchset` similarly preserves
    unstamped reservations shared with another live unsuppressed patchset.
  - Email-mode Patchwork (`insert_patchwork_notification`) stores `patchset_id`
    on `email_outbox` (while keeping `patch_id = NULL` and preserving distinct
    `(in_reply_to, to_addresses)` rows across merges), deduplicates via an
    indexed `UNION ALL` checking `patchset_id = ?`
    (`idx_email_outbox_patchset_id`) and legacy pre-v28 rows with
    `patch_id IS NULL AND patchset_id IS NULL AND in_reply_to = ?`
    (`idx_email_outbox_legacy_null_patchset`) while excluding
    `status = 'Cancelled'` (so reruns, live twins, and legacy pre-upgrade rows
    are all handled without scanning historical rows under `tx_lock`), and
    checks the active claim plus `status = 'Cancelled' OR
    notifications_suppressed != 0` inside `begin_immediate_transaction`, so
    `cancel_outbox_for_patchset` and `lock_pending_email` cover it too.
  - `release_embargoed_forge_outbox` requires the parent patchset to be
    non-`Cancelled` with `notifications_suppressed = 0`.
  - `reset_patchset_review_state` (called by `rerun_patchset`, late
    cover-letter requeue, `complete_failed_to_apply_or_requeue`, and
    `create_fetching_patchset_with_submitter`) plus the partial-failure reopen
    paths in `create_patchset_in_tx` and `fail_interrupted_fetching_patchsets`
    reset `notifications_suppressed = 0`, `embargo_release_started_at = NULL`,
    and delete `meta('embargo_release_gen:<id>')` so requeued patchsets can
    deliver notifications and fence out any stale `EmbargoReleaseToken`.
    `reset_patchset_review_state` also preserves non-`Cancelled` email-mode
    Patchwork `review_notification` rows for patches that already have a
    `Reviewed` or inherited-clean review on partial-failure reruns.
- **Note on `queue_patchset_failure_email`:** Opt-in failure notifications
  (`Failed` / `Failed To Apply`) continue to queue immediately because
  `queue_patchset_notifications` only queues for `Reviewed` patchsets and the
  structured failure notice is not persisted. Any queued `Pending` failure
  email is cancelled by `cancel_outbox_for_patchset` if `v(n+1)` supersedes it
  before `EmailWorker` claims it.

## 8. Database Schema & Migration (`v28`)

Bump `LATEST_SCHEMA_VERSION` to `28` and add
`src/migrations/028_respin_pacing.sql` (strictly additive, rollback-safe):

```sql
ALTER TABLE patchsets ADD COLUMN visible_at INTEGER;
ALTER TABLE patchsets ADD COLUMN embargo_released_early INTEGER NOT NULL DEFAULT 0;
ALTER TABLE patchsets ADD COLUMN notifications_suppressed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE patchsets ADD COLUMN canonical_author_email TEXT;
```

In `Database::migrate`, apply v28 using the same chunked pattern as migration
26 (`backfill_bug_files_chunked`):

1. Add any missing columns in a short `BEGIN IMMEDIATE` transaction (with
   double-checked `PRAGMA user_version < 28` and per-column `PRAGMA table_info`
   checks) and capture `COALESCE(MAX(id), 0)` without bumping `user_version` or
   building indexes yet.
2. Backfill `canonical_author_email` in bounded per-chunk `BEGIN IMMEDIATE`
   transactions (500 `patchsets` rowids per chunk, `id > last_id AND id <= upper_id`)
   so concurrent writers are never blocked across a full-table scan and an
   interrupted migration resumes idempotently.
3. Bump `PRAGMA user_version = 28` in a short `BEGIN IMMEDIATE` transaction
   after all chunks finish.
4. Create both partial indexes (`idx_email_outbox_legacy_null_patchset`,
   guarded on `has_email_outbox`, and
   `idx_patchsets_multi_angle_author_date`) outside the write transaction in
   the post-migration step.

Column lifecycle:

- `visible_at`: set to `now` in `complete_patchset_review` when transitioning
  to `Reviewed` with `visible_at IS NULL AND (embargo_until IS NULL OR embargo_until <= now)`;
  set in `clear_patchset_embargo` when `status = 'Reviewed' AND visible_at IS NULL`
  to `MIN(embargo_until, now)` (so clean early releases stamp `now`, while
  delayed natural expiries stamp `embargo_until`).
- `embargo_released_early`: set to `1` in `release_patchset_embargo` alongside
  `embargo_until = now` when `embargo_until > now`.
- `notifications_suppressed`: set to `1` in
  `suppress_superseded_patchset_notifications`; reset to `0` (alongside
  `embargo_release_started_at = NULL` and `meta('embargo_release_gen:<id>')`)
  in `reset_patchset_review_state` and the partial-failure reopen paths.
- `canonical_author_email`: set to the lowercased `extract_canonical_mailbox`
  only when `MULTI_ANGLE_AUTHOR_PREDICATE` holds (`NULL` for all normal rows),
  kept in sync across the three `patchsets.author` writes in
  `create_patchset_in_tx`, and backfilled in bounded `id`-ordered chunks during
  the `v28` migration.
- `create_patchset_in_tx` merge: read the merged-away row's `embargo_until`,
  `visible_at`, `embargo_released_early`, and `notifications_suppressed` and
  fold them into `target_id`. When neither half has
  `embargo_released_early = 1`, take `MAX` (ignoring `NULL`) for
  `embargo_until`; when exactly one half was released early, keep the released
  half's `embargo_until` so an orphan part cannot re-impose a later embargo;
  when both were released early, take `MIN` (ignoring `NULL`). Take `MIN`
  (ignoring `NULL`) for `visible_at` and `MAX` (logical OR) for the two
  `0`/`1` flags.

## 9. Concurrency & Locking Invariants

- `Database` serializes writes on non-reentrant `tx_lock`/`tx_conn` and routes
  non-transaction reads to `read_pool` (WAL).
- `apply_respin_pacing_at` never holds `tx_lock` across the reply BFS or
  `spawn_blocking`/I/O. It reads `v(n+1)`'s row on `tx_conn` (under `tx_lock`
  when `!in_transaction`) so a just-committed `previous_patchset_id` is never
  missed behind a stale WAL snapshot, and writes `embargo_until` via
  `set_patchset_embargo_until_if_non_terminal` (checking `NOT CLOSED_TO_NEW_PARTS_SQL`
  and `embargo_released_early = 0`).
- For all `pacing_eligible` NNTP articles
  (`is_respin_pacing_eligible(source, mr_url, mr_number)`),
  `process_parsed_article` enables `worker_db.with_deferred_completion(true)`
  for both `create_patchset_with_default_priority_and_submitter` and
  `create_patch_with_git_patch_id` so `patchsets.status` stays in
  `Incomplete`/`Fetching` (including when the final patch, cover letter, merge,
  or late cover-letter `Failed To Apply` requeue brings
  `received_parts >= total_parts`; when `defer_completion` is `false`, the late
  cover-letter requeue uses `completion_status()` instead of hardcoded
  `Pending`) until routing resolution, lineage reconciliation, and respin
  pacing complete — even when `effective_pacing_hours` resolves to `0`. After
  linking the article's subsystems, `process_parsed_article` loads stored
  routing metadata (`get_patchset_routing_metadata`) and resolves
  `effective_pacing_hours` from the patchset's stored subject and unioned
  subsystems (via `resolve_patchset_delay_policy`, shared with
  `recover_interrupted_patchsets`). If `set_patchset_change_id_if_unset` fails
  and `effective_pacing_hours > 0` (or the routing lookup failed),
  `process_parsed_article` returns `ProcessStatus::Error` before calling
  `create_patch_with_git_patch_id` so neither the patch row nor
  `received_parts` is written with a lost `change-id`. `Event::ArticleFetched`
  carries `source: MessageSource` so `Ingestor::ingest_git_objects`
  (`--download` bootstrap with `receipt: None`) is tagged
  `MessageSource::GitArchive` rather than `MessageSource::Nntp` and cannot be
  stranded without a receipt on transient pacing errors. When
  `effective_pacing_hours > 0`, `process_parsed_article` evaluates respin
  pacing **before** `create_patch_with_git_patch_id` (clearing
  `pre_patch_prev_id` to `None` on transient DB error so the post-patch pass
  retries it) and re-evaluates pacing **immediately after**
  `create_patch_with_git_patch_id` if post-commit
  `reconcile_version_lineage_inner` newly populated or changed
  `previous_patchset_id` (or the pre-patch pass failed). It then gates
  `finalize_patchset_completion` on `pacing_eligible` (for both
  `effective_pacing_hours > 0` and `0`) to flip `Incomplete`/`Fetching` rows
  with `COALESCE(total_parts, 0) > 0 AND received_parts >= total_parts` to
  `completion_status()` (leaving `Cancelled`, merged/deleted, terminal, and
  still-incomplete rows untouched). If routing lookup, pacing, or finalization
  fails with a DB error, `process_parsed_article` returns
  `ProcessStatus::Error` without promoting so NNTP keeps the receipt unsettled
  and retries. On startup, `run_daemon` invokes `recover_interrupted_patchsets`
  through `db.with_auto_review(settings.review.auto_review)` (after
  initializing `GLOBAL_MAINTAINERS` and loading `EmailPolicyConfig`): it
  queries stranded complete `Incomplete`/`Fetching` NNTP-ingested rows via
  `get_stranded_complete_nntp_patchsets`, computes static `embargo_hours` and
  `pacing_hours` via `resolve_patchset_delay_policy`, persists static
  `embargo_hours` (anchored on `ps.date`), reconciles lineage, and evaluates
  `apply_respin_pacing_at` before promoting each row via
  `finalize_patchset_completion` (skipping any row whose static-embargo,
  lineage, pacing, or promote call errors so it is never promoted unembargoed
  or unpaced), and then runs
  `fail_interrupted_fetching_patchsets_excluding_promotion` on the same
  `auto_review`-scoped handle so `review.auto_review = false` promotes to
  `Awaiting Review` rather than `Pending`.
- `Reviewer` refreshes `embargo_until` via `Database::get_patchset_embargo_until`
  (reading on `tx_conn` under `tx_lock`):
  - immediately after `claim_patchset_for_review_with_gen` succeeds (failing
    closed by marking the claimed patchset failed and releasing the claim on DB
    error);
  - before queueing per-patch review emails or inherited Patchwork checks
    whenever the cached `embargo_until` is `None` (propagating errors via `?`);
  - at patchset review and apply-failure completion (failing closed by skipping
    post-review notifications and release rollups on DB error instead of
    retaining stale `None`).
  A `None -> Some` transition that lands while a worker is claiming or
  reviewing therefore defers notifications instead of leaking them immediately.
- **Known pre-existing assumptions:**
  - `extract_received_date` reads the topmost case-sensitive `Received:` header
    before `\r\n\r\n`. If an NNTP feed lacks a parseable `Received:` header,
    `patchsets.date` falls back to the untrusted `Date:` header, so a forged
    past `Date:` on an unembargoed non-`Reviewed` (e.g. `Cancelled`) ancestor
    can skip pacing (Lore stamps `Received:`).
- Suppression vs. in-flight release and `rerun_patchset` is fenced atomically:
  `apply_previous_version` writes `notifications_suppressed = 1`, cancels
  already-`Pending` outbox rows, and releases eligible `preexisting_disclosures`
  inside one immediate transaction; any concurrent `insert_review_email_outbox`
  or `insert_patchset_email_outbox` checks `notifications_suppressed` inside
  its own immediate transaction and returns `Ok(false)` (releasing any
  unstamped `preexisting_disclosures`). In-flight `release_patchset_results`
  carries `EmbargoReleaseToken` (`started_at`, `target_review_count`,
  `generation`), and `reset_patchset_review_state` (plus the partial-failure
  reopen paths) clears `embargo_release_started_at = NULL`,
  `notifications_suppressed = 0`, and `meta('embargo_release_gen:<id>')`,
  preventing a stale release worker from cancelling a rerun's outbox rows or
  clearing `embargo_until` mid-review.

## 10. Verification Plan

1. **Unit tests (`email_policy`, `main`):** default `24` vs explicit `0` vs
   override, shared `resolve_list_delay_hours` parity (fallback, single match,
   `min`, `subject_prefixes` disambiguation, explicit `0` disabling pacing).
2. **Unit tests (`patch`, `maintainers`, `access`):** `extract_canonical_mailbox`
   spoof rejection (`"<maint@k.org>" <evil@x>`, multiple brackets, separators,
   unclosed quotes, trailing comments); `has_read_write_access_for_address`
   (`M:`, `R:`, global maintainer, `bugs_access.toml` `read_write` vs `read`
   exclusion, revocation); `is_maintainer_or_admin` (admin, blocklist,
   non-admin `bug_reporters`/`ingest` excluded).
3. **Unit tests (`db`):** migration v28 idempotency and column defaults;
   `set_patchset_embargo_until_if_non_terminal` `MAX` semantics and
   `embargo_released_early = 0` guard; `create_patchset_in_tx` merge preserving
   `embargo_until` + new columns; `visible_at` on unembargoed completion, clean
   early clear, and expired clear; `embargo_released_early` on manual release;
   `apply_respin_pacing_at` (`v1`, fast `Reviewed` `v(n)` using `visible_at`,
   expired window, `Pending`/`In Review`/`Cancelled`/embargoed `v(n)`, walking
   past `Failed`/`Failed To Apply` + all-failed chain, early-release reset,
   maintainer-reply reset including nested replies under Sashiko and author
   comments, self-reply ignored, spoofed `From:` ignored, `v(n+1)` threaded
   under `v(n)` ignored, 256-row fail-closed bound, future `base_time` clamp,
   historical backfill skip, `MAX` with static embargo, maintainer author
   exemption); suppression of superseded embargoed `Reviewed` `v(n)` keeping
   `embargo_until` intact, `cancel_outbox_for_patchset` preserving `Sent`/
   `Sending`, `insert_*_email_outbox` / `lock_pending_email` /
   `sweep_ghost_emails` guards, and `rerun_patchset` reset.
4. **Integration/unit tests (`main`, `reviewer`):** `process_parsed_article`
   pacing on NNTP vs skipped on `ApiInject`/forge PRs, including
   patch-1-arriving-last linking; `Reviewer::release_patchset_results`
   releasing clean paced `v(n+1)` immediately and clearing expired suppressed
   `v(n)` without queueing email or Patchwork checks; stale-`embargo_until`
   refresh preventing leaks.
5. **Checks:** `make check-pr RANGE=origin/main..HEAD` plus
   `cargo test --no-default-features --lib patch:: maintainers::` and
   `cargo fmt --all -- --check`.
