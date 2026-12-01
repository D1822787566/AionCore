CREATE TABLE IF NOT EXISTS prompt_template_personal (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    body TEXT NOT NULL,
    revision INTEGER NOT NULL,
    origin_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (user_id, id)
);
CREATE TABLE IF NOT EXISTS prompt_template_favorites (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    favorite_id TEXT NOT NULL,
    source_url TEXT NOT NULL,
    template_id TEXT NOT NULL,
    last_known_name TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_id, favorite_id),
    UNIQUE (user_id, source_url, template_id)
);
CREATE TABLE IF NOT EXISTS prompt_template_cache (
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    snapshot_source_url TEXT,
    catalog_revision INTEGER,
    etag TEXT,
    snapshot_json TEXT,
    snapshot_sha256 TEXT,
    last_success_at TEXT,
    last_attempt_source_url TEXT,
    last_attempt_at TEXT,
    last_error_code TEXT
);
