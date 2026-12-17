-- Provider playlist occurrences keyed by account, provider, stable playlist
-- and provider occurrence ID. One video may occur many times. The empty
-- account means no account. A NULL position marks an occurrence that a
-- complete snapshot no longer contains. Rows are never deleted and nothing
-- references youtube_videos or downloads, so no removal can cascade.
CREATE TABLE playlist_occurrences (
    account TEXT NOT NULL,
    provider TEXT NOT NULL,
    source TEXT NOT NULL,
    occurrence_id TEXT NOT NULL,
    video_id TEXT NOT NULL,
    position INTEGER CHECK (position >= 0),
    PRIMARY KEY (account, provider, source, occurrence_id),
    UNIQUE (account, provider, source, position)
) WITHOUT ROWID;
