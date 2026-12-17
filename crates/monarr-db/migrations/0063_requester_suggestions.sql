-- P16: Local opt-in requester suggestions consent and private state.
-- Row existence in requester_suggestion_prefs represents opt-in consent.
CREATE TABLE IF NOT EXISTS requester_suggestion_prefs (
    user_id TEXT PRIMARY KEY NOT NULL REFERENCES users(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS requester_watched_requests (
    user_id TEXT NOT NULL REFERENCES requester_suggestion_prefs(user_id) ON DELETE CASCADE,
    request_id TEXT NOT NULL REFERENCES media_requests(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, request_id)
);

CREATE INDEX IF NOT EXISTS idx_requester_watched_requests_request_id
    ON requester_watched_requests(request_id);

CREATE TABLE IF NOT EXISTS requester_dismissed_titles (
    user_id TEXT NOT NULL REFERENCES requester_suggestion_prefs(user_id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('tv', 'movie')),
    provider_id INTEGER NOT NULL CHECK (typeof(provider_id) = 'integer' AND provider_id > 0),
    PRIMARY KEY (user_id, kind, provider_id)
);
