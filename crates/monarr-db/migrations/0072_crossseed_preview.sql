-- Manual and scheduled previews keep their own cooldown, never hiding targets from live search.
-- Keep the existing live cursor intact. Older entries don't reliably identify which mode ran.
CREATE TABLE IF NOT EXISTS crossseed_preview_state (
    subject_key TEXT PRIMARY KEY REFERENCES crossseed_search_state(subject_key) ON DELETE CASCADE,
    checked_at TEXT,
    last_status TEXT NOT NULL
);
