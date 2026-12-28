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

-- Track whether a completed review ran with the optional TLA+ (TLC) stage
-- enabled (and not in cheap mode) so skip_unchanged_clean does not reuse a
-- pre-TLA clean review when a later run enables TLA or requests --stages tla.
-- Existing rows default to 0 (no TLA coverage).
ALTER TABLE reviews ADD COLUMN tla INTEGER NOT NULL DEFAULT 0;
