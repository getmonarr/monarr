ALTER TABLE horizon_titles ADD COLUMN heat_score INTEGER NOT NULL DEFAULT 0;
ALTER TABLE horizon_titles ADD COLUMN heat_signals_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE horizon_titles ADD COLUMN show_type TEXT;
ALTER TABLE horizon_titles ADD COLUMN language TEXT;
ALTER TABLE horizon_titles ADD COLUMN rating REAL;
ALTER TABLE horizon_titles ADD COLUMN series_status TEXT;
ALTER TABLE horizon_titles ADD COLUMN is_streaming INTEGER NOT NULL DEFAULT 0;
ALTER TABLE horizon_events ADD COLUMN episode_flags_json TEXT NOT NULL DEFAULT '[]';
CREATE INDEX IF NOT EXISTS idx_horizon_titles_heat ON horizon_titles(heat_score DESC);
