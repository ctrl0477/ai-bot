-- Initial SQLite WAL schema for ai-bot-daemon SessionEngine.

CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    is_home INTEGER NOT NULL DEFAULT 0,
    cwd TEXT,
    model_json TEXT,
    active_epoch INTEGER NOT NULL DEFAULT 1,
    latest_seq INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS milestones (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    epoch_id INTEGER NOT NULL,
    timestamp_ms INTEGER NOT NULL,
    kind_json TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_milestones_session_epoch
    ON milestones (session_id, epoch_id, seq);

CREATE TABLE IF NOT EXISTS command_idempotency (
    command_id TEXT PRIMARY KEY NOT NULL,
    ack_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ui_cards (
    card_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    surface_kind TEXT NOT NULL,
    panel_id TEXT,
    emitted_seq INTEGER NOT NULL,
    resolved INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_ui_cards_session_open
    ON ui_cards (session_id, resolved);

CREATE TABLE IF NOT EXISTS artifacts (
    id TEXT PRIMARY KEY NOT NULL,
    mime TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
