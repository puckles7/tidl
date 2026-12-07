-- Move completed markdown/note items into a dedicated "Done" file in a
-- connected markdown repository (backlog #170).
--
-- `done_scopes` already holds one row per (user, origin, scope). A non-NULL
-- `move_to_source_id` turns moving on for that scope; `move_to_file` is the
-- path of the Done file relative to that source's root (default `Done.md`).
-- Calendars are deliberately out of scope: their completed VTODOs do not
-- clutter a user file, so they keep the existing in-place behaviour.
ALTER TABLE done_scopes ADD COLUMN move_to_source_id INTEGER;
ALTER TABLE done_scopes ADD COLUMN move_to_file TEXT NOT NULL DEFAULT 'Done.md';

-- One row per item moved out of its origin. The origin record is gone by the
-- time the row exists, so this is the only way to re-open a moved item:
-- `origin_ref` stores the locator (JSON) needed to restore the tag/token, and
-- the Done-file coordinates let re-open remove the log line again.
--
-- Keyed by the Done-file origin key recorded at write time
-- (`md:{source}:{file}:{line}:{ordinal}`). `done_line` / `done_tag` are kept as
-- a fallback for a file edited externally (which shifts line numbers).
CREATE TABLE done_moves (
    username         TEXT    NOT NULL,
    done_key         TEXT    NOT NULL,   -- origin_key of the Done-file row
    origin           TEXT    NOT NULL CHECK (origin IN ('markdown','note')),
    origin_scope_id  TEXT    NOT NULL,   -- markdown source id / note collection id
    origin_note_id   INTEGER,            -- note origin only (for cleanup on note delete)
    origin_ref       TEXT    NOT NULL,   -- JSON locator for restoring the origin
    done_tag         TEXT    NOT NULL,   -- the exact rich `#done` tag written
    done_line        TEXT    NOT NULL,   -- the exact log line written
    target_source_id INTEGER NOT NULL,
    done_file        TEXT    NOT NULL,
    created_at       DATETIME NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (username, done_key)
);

CREATE INDEX idx_done_moves_target
    ON done_moves(username, target_source_id, done_file);

-- Lets a re-open find the move even when the Done file was edited above it and
-- the recorded line number no longer matches.
CREATE INDEX idx_done_moves_line
    ON done_moves(username, target_source_id, done_file, done_line);
