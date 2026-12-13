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

-- Inverted index of file paths referenced by verification/candidate bug
-- enrichments ($.source_files and $.locations[*].file) so looking up open bugs
-- touching a patch's files uses a clustered primary-key lookup instead of
-- scanning bug_enrichments with json_each on every patch review.
--
-- Existing rows are backfilled in bounded row-count chunks by Database::migrate
-- after these schema objects and triggers commit.
CREATE TABLE IF NOT EXISTS bug_files (
    enrichment_id INTEGER NOT NULL,
    bug_id INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    PRIMARY KEY (file_path, bug_id, enrichment_id),
    FOREIGN KEY (enrichment_id) REFERENCES bug_enrichments(id) ON DELETE CASCADE,
    FOREIGN KEY (bug_id) REFERENCES bugs(id) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_bug_files_enrichment_id
    ON bug_files(enrichment_id);

CREATE INDEX IF NOT EXISTS idx_bug_files_bug_id
    ON bug_files(bug_id);

CREATE TRIGGER IF NOT EXISTS trg_bug_enrichments_ai_bug_files
AFTER INSERT ON bug_enrichments
FOR EACH ROW
WHEN NEW.kind IN ('verification', 'candidate', 'raw_candidate')
 AND json_valid(NEW.data_json) = 1
 AND json_type(NEW.data_json) = 'object'
BEGIN
    INSERT OR IGNORE INTO bug_files (enrichment_id, bug_id, file_path)
    SELECT NEW.id, NEW.bug_id, trim(sf.value, char(9, 10, 13, 32))
    FROM json_each(
        CASE
            WHEN json_type(NEW.data_json, '$.source_files') = 'array'
            THEN json_extract(NEW.data_json, '$.source_files')
            ELSE '[]'
        END
    ) sf
    WHERE sf.type = 'text'
      AND trim(sf.value, char(9, 10, 13, 32)) != '';

    INSERT OR IGNORE INTO bug_files (enrichment_id, bug_id, file_path)
    SELECT NEW.id, NEW.bug_id, trim(json_extract(loc.value, '$.file'), char(9, 10, 13, 32))
    FROM json_each(
        CASE
            WHEN json_type(NEW.data_json, '$.locations') = 'array'
            THEN json_extract(NEW.data_json, '$.locations')
            ELSE '[]'
        END
    ) loc
    WHERE loc.type = 'object'
      AND json_type(loc.value, '$.file') = 'text'
      AND trim(json_extract(loc.value, '$.file'), char(9, 10, 13, 32)) != '';
END;

CREATE TRIGGER IF NOT EXISTS trg_bug_enrichments_au_bug_files
AFTER UPDATE OF bug_id, kind, data_json ON bug_enrichments
FOR EACH ROW
WHEN (
    OLD.kind IN ('verification', 'candidate', 'raw_candidate')
    OR NEW.kind IN ('verification', 'candidate', 'raw_candidate')
)
AND (
    OLD.bug_id IS NOT NEW.bug_id
    OR OLD.kind IS NOT NEW.kind
    OR (
        CASE
            WHEN json_valid(OLD.data_json) = 1 AND json_type(OLD.data_json) = 'object'
            THEN json_extract(OLD.data_json, '$.source_files')
            ELSE NULL
        END
        IS NOT
        CASE
            WHEN json_valid(NEW.data_json) = 1 AND json_type(NEW.data_json) = 'object'
            THEN json_extract(NEW.data_json, '$.source_files')
            ELSE NULL
        END
    )
    OR (
        CASE
            WHEN json_valid(OLD.data_json) = 1 AND json_type(OLD.data_json) = 'object'
            THEN json_extract(OLD.data_json, '$.locations')
            ELSE NULL
        END
        IS NOT
        CASE
            WHEN json_valid(NEW.data_json) = 1 AND json_type(NEW.data_json) = 'object'
            THEN json_extract(NEW.data_json, '$.locations')
            ELSE NULL
        END
    )
)
BEGIN
    DELETE FROM bug_files WHERE enrichment_id = OLD.id;

    INSERT OR IGNORE INTO bug_files (enrichment_id, bug_id, file_path)
    SELECT NEW.id, NEW.bug_id, trim(sf.value, char(9, 10, 13, 32))
    FROM json_each(
        CASE
            WHEN NEW.kind IN ('verification', 'candidate', 'raw_candidate')
             AND json_valid(NEW.data_json) = 1
             AND json_type(NEW.data_json) = 'object'
             AND json_type(NEW.data_json, '$.source_files') = 'array'
            THEN json_extract(NEW.data_json, '$.source_files')
            ELSE '[]'
        END
    ) sf
    WHERE NEW.kind IN ('verification', 'candidate', 'raw_candidate')
      AND sf.type = 'text'
      AND trim(sf.value, char(9, 10, 13, 32)) != '';

    INSERT OR IGNORE INTO bug_files (enrichment_id, bug_id, file_path)
    SELECT NEW.id, NEW.bug_id, trim(json_extract(loc.value, '$.file'), char(9, 10, 13, 32))
    FROM json_each(
        CASE
            WHEN NEW.kind IN ('verification', 'candidate', 'raw_candidate')
             AND json_valid(NEW.data_json) = 1
             AND json_type(NEW.data_json) = 'object'
             AND json_type(NEW.data_json, '$.locations') = 'array'
            THEN json_extract(NEW.data_json, '$.locations')
            ELSE '[]'
        END
    ) loc
    WHERE NEW.kind IN ('verification', 'candidate', 'raw_candidate')
      AND loc.type = 'object'
      AND json_type(loc.value, '$.file') = 'text'
      AND trim(json_extract(loc.value, '$.file'), char(9, 10, 13, 32)) != '';
END;

CREATE TRIGGER IF NOT EXISTS trg_bug_enrichments_ad_bug_files
AFTER DELETE ON bug_enrichments
FOR EACH ROW
WHEN OLD.kind IN ('verification', 'candidate', 'raw_candidate')
BEGIN
    DELETE FROM bug_files WHERE enrichment_id = OLD.id;
END;
