-- P16-A: Verified local playback stops explicitly tagged by trusted mediaserver.
-- Only watch_events with a corresponding row in local_playback_stops are counted as local stops.
CREATE TABLE IF NOT EXISTS local_playback_stops (
    event_id TEXT PRIMARY KEY NOT NULL REFERENCES watch_events(id) ON DELETE CASCADE
);
