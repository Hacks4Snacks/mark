/// Finds a session's `search_index` rows by index; FTS5 can only scan for `session_id` (stored as `c4`).
pub const SESSION_FTS_ROWS: &str = "rowid IN (SELECT id FROM search_index_content WHERE c4 = ?)";

pub const CURATED_SOLUTIONS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS curated_solutions (
    id                TEXT PRIMARY KEY,
    title             TEXT NOT NULL,
    notes             TEXT NOT NULL DEFAULT '',
    tags              TEXT NOT NULL DEFAULT '[]',
    favorite          INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    status            TEXT NOT NULL DEFAULT 'needs_review'
                      CHECK (status IN ('needs_review', 'verified', 'outdated')),
    prerequisites     TEXT NOT NULL DEFAULT '',
    content           TEXT NOT NULL,
    language          TEXT,
    source_kind       TEXT NOT NULL CHECK (source_kind IN ('answer', 'snippet')),
    source_session_id TEXT NOT NULL,
    source_turn_index INTEGER,
    source_title      TEXT NOT NULL,
    source            TEXT NOT NULL,
    repository        TEXT,
    source_timestamp  TEXT,
    source_sha256     TEXT NOT NULL UNIQUE,
    revision          INTEGER NOT NULL DEFAULT 1,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX IF NOT EXISTS idx_solutions_updated
    ON curated_solutions(favorite DESC, updated_at DESC, id);
"#;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id            TEXT PRIMARY KEY,
    source        TEXT NOT NULL DEFAULT 'copilot',
    source_adapter TEXT,
    title         TEXT,
    summary       TEXT,
    workspace_id  TEXT,
    repository    TEXT,
    repo_path     TEXT,
    requester     TEXT,
    responder     TEXT,
    created_at    TEXT,
    updated_at    TEXT,
    turn_count    INTEGER DEFAULT 0,
    duration_seconds  REAL,
    model         TEXT,
    input_tokens  INTEGER,
    output_tokens INTEGER,
    premium_requests INTEGER,
    aiu           REAL,
    est_cost_usd  REAL,
    tokens_estimated INTEGER DEFAULT 0,
    source_path   TEXT,
    content_hash  TEXT,
    indexed_at    TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    hidden        INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS session_usage (
    session_id       TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    part_index       INTEGER NOT NULL,
    model            TEXT,
    requested_only   INTEGER NOT NULL,
    input_tokens     INTEGER NOT NULL,
    output_tokens    INTEGER NOT NULL,
    input_estimated  INTEGER NOT NULL,
    output_estimated INTEGER NOT NULL,
    cost_usd         REAL NOT NULL,
    cost_reported    INTEGER NOT NULL,
    premium_requests REAL,
    PRIMARY KEY (session_id, part_index)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS turns (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id          TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn_index          INTEGER NOT NULL,
    user_message        TEXT,
    assistant_response  TEXT,
    thinking            TEXT,
    tools               TEXT,
    timestamp           TEXT,
    UNIQUE(session_id, turn_index)
);

CREATE TABLE IF NOT EXISTS documents (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id   TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    kind         TEXT NOT NULL DEFAULT 'note',
    filename     TEXT,
    source_path  TEXT,
    stored_path  TEXT,
    mime         TEXT,
    size_bytes   INTEGER,
    content      TEXT,
    storage_kind TEXT,
    sha256       TEXT,
    capture_version INTEGER
);

CREATE TABLE IF NOT EXISTS session_files (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    file_path   TEXT NOT NULL,
    tool_name   TEXT,
    turn_index  INTEGER,
    UNIQUE(session_id, file_path)
);

CREATE TABLE IF NOT EXISTS session_refs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    ref_type    TEXT NOT NULL,
    ref_value   TEXT NOT NULL,
    turn_index  INTEGER,
    UNIQUE(session_id, ref_type, ref_value)
);

CREATE TABLE IF NOT EXISTS code_blocks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn_index  INTEGER,
    language    TEXT,
    content     TEXT,
    command_status TEXT
);

CREATE TABLE IF NOT EXISTS tags (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tag         TEXT NOT NULL,
    score       REAL DEFAULT 0,
    manual      INTEGER NOT NULL DEFAULT 0,
    UNIQUE(session_id, tag)
);

CREATE TABLE IF NOT EXISTS chunks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    source_type TEXT NOT NULL,
    turn_index  INTEGER,
    heading     TEXT,
    content     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS embeddings (
    chunk_id    INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL,
    model       TEXT NOT NULL,
    dim         INTEGER NOT NULL,
    fingerprint TEXT,
    vector      BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);

CREATE TABLE IF NOT EXISTS collections (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    description  TEXT,
    icon         TEXT,
    color        TEXT,
    rule         TEXT,
    pinned       INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at   TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE TABLE IF NOT EXISTS collection_members (
    collection_id TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    state         TEXT NOT NULL DEFAULT 'include',
    added_at      TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (collection_id, session_id)
);

CREATE TABLE IF NOT EXISTS tombstones (
    session_id   TEXT PRIMARY KEY,
    source       TEXT,
    content_hash TEXT,
    deleted_at   TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE TABLE IF NOT EXISTS source_file_stat (
    path       TEXT PRIMARY KEY,
    signature  TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id);
CREATE INDEX IF NOT EXISTS idx_chunks_session ON chunks(session_id);
CREATE INDEX IF NOT EXISTS idx_files_session ON session_files(session_id);
CREATE INDEX IF NOT EXISTS idx_code_blocks_session ON code_blocks(session_id);
CREATE INDEX IF NOT EXISTS idx_documents_session ON documents(session_id);
CREATE INDEX IF NOT EXISTS idx_tags_session ON tags(session_id);
CREATE INDEX IF NOT EXISTS idx_tags_tag_session ON tags(tag, session_id);
CREATE INDEX IF NOT EXISTS idx_sessions_repo ON sessions(repository);
CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at);
CREATE INDEX IF NOT EXISTS idx_collection_members_session ON collection_members(session_id);

CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(
    content,
    title,
    tags,
    chunk_id    UNINDEXED,
    session_id  UNINDEXED,
    source_type UNINDEXED,
    turn_index  UNINDEXED,
    tokenize = 'porter unicode61'
);
CREATE INDEX IF NOT EXISTS idx_search_session ON search_index_content(c4);

CREATE TABLE IF NOT EXISTS curated_solutions (
    id                TEXT PRIMARY KEY,
    title             TEXT NOT NULL,
    notes             TEXT NOT NULL DEFAULT '',
    tags              TEXT NOT NULL DEFAULT '[]',
    favorite          INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    status            TEXT NOT NULL DEFAULT 'needs_review'
                      CHECK (status IN ('needs_review', 'verified', 'outdated')),
    prerequisites     TEXT NOT NULL DEFAULT '',
    content           TEXT NOT NULL,
    language          TEXT,
    source_kind       TEXT NOT NULL CHECK (source_kind IN ('answer', 'snippet')),
    source_session_id TEXT NOT NULL,
    source_turn_index INTEGER,
    source_title      TEXT NOT NULL,
    source            TEXT NOT NULL,
    repository        TEXT,
    source_timestamp  TEXT,
    source_sha256     TEXT NOT NULL UNIQUE,
    revision          INTEGER NOT NULL DEFAULT 1,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
"#;
