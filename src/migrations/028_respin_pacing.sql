-- Copyright 2026 The Sashiko Authors
--
-- Licensed under the Apache License, Version 2.0 (the "License");
-- you may not use this file except in compliance with the License.
-- You may obtain a copy of the License at
--
--     https://www.apache.org/licenses/LICENSE-2.0
--
-- Unless required by applicable law or agreed to in writing, software
-- distributed under the License is distributed on an "AS IS" BASIS,
-- WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
-- See the License for the specific language governing permissions and
-- limitations under the License.

-- Additive columns supporting respin pacing, manual early-release tracking,
-- suppression of superseded embargoed patchset notifications, and keyed lookup
-- of multi-angle author headers. Database::migrate() runs the chunked
-- canonical_author_email backfill before bumping user_version and builds both
-- partial indexes (idx_email_outbox_legacy_null_patchset and
-- idx_patchsets_multi_angle_author_date) outside the write transaction.
ALTER TABLE patchsets ADD COLUMN visible_at INTEGER;
ALTER TABLE patchsets ADD COLUMN embargo_released_early INTEGER NOT NULL DEFAULT 0;
ALTER TABLE patchsets ADD COLUMN notifications_suppressed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE patchsets ADD COLUMN canonical_author_email TEXT;
