use std::collections::HashSet;

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db::schema::CURATED_SOLUTIONS_SCHEMA;

pub const CURRENT_VERSION: i64 = 14;

fn table_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}

fn column_names(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}

pub fn apply_all(conn: &Connection, cfg: &Config) -> Result<()> {
    let tables = table_names(conn)?;

    if tables.contains("tags") {
        let cols = column_names(conn, "tags")?;
        if !cols.contains("manual") {
            conn.execute(
                "ALTER TABLE tags ADD COLUMN manual INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_tags_tag_session ON tags(tag, session_id)",
            [],
        )?;
    }

    if tables.contains("turns") {
        let cols = column_names(conn, "turns")?;
        if !cols.contains("thinking") {
            conn.execute("ALTER TABLE turns ADD COLUMN thinking TEXT", [])?;
        }
    }

    if tables.contains("code_blocks")
        && !column_names(conn, "code_blocks")?.contains("command_status")
    {
        conn.execute("ALTER TABLE code_blocks ADD COLUMN command_status TEXT", [])?;
    }

    if tables.contains("sessions") {
        let cols = column_names(conn, "sessions")?;
        if !cols.contains("hidden") {
            conn.execute(
                "ALTER TABLE sessions ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !cols.contains("source_adapter") {
            conn.execute("ALTER TABLE sessions ADD COLUMN source_adapter TEXT", [])?;
            let fixed = [
                ("vscode", "vscode"),
                ("cli", "copilot_cli"),
                ("copilot_memory", "copilot_memory"),
                ("cursor", "cursor"),
                ("claude-code", "claude_code"),
                ("cline", "cline"),
                ("zoocode", "cline"),
                ("roo", "cline"),
                ("kilocode", "cline"),
            ];
            for (source, adapter) in fixed {
                conn.execute(
                    "UPDATE sessions SET source_adapter = ? WHERE source_adapter IS NULL AND source = ?",
                    params![adapter, source],
                )?;
            }
            if cols.contains("source_path") {
                let mut stmt = conn.prepare(
                    "SELECT id, source_path FROM sessions WHERE source_adapter IS NULL AND source_path IS NOT NULL",
                )?;
                let legacy: Vec<(String, String)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .filter_map(Result::ok)
                    .collect();
                for (id, path) in legacy {
                    let normalized = path.replace('\\', "/");
                    if normalized.contains("/globalStorage/") && normalized.contains("/tasks/") {
                        conn.execute(
                            "UPDATE sessions SET source_adapter = 'cline' WHERE id = ?",
                            params![id],
                        )?;
                    }
                }
            }
        }
    }

    conn.execute(
        "CREATE TABLE IF NOT EXISTS tombstones (
            session_id TEXT PRIMARY KEY,
            source TEXT,
            content_hash TEXT,
            deleted_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
        )",
        [],
    )?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS source_file_stat (
            path TEXT PRIMARY KEY,
            signature TEXT NOT NULL
        )",
        [],
    )?;

    if tables.contains("documents") {
        let cols = column_names(conn, "documents")?;
        if !cols.contains("source_path") {
            conn.execute("ALTER TABLE documents ADD COLUMN source_path TEXT", [])?;
        }
        let mut added_provenance = false;
        for (name, sql_type) in [
            ("storage_kind", "TEXT"),
            ("sha256", "TEXT"),
            ("capture_version", "INTEGER"),
        ] {
            if !cols.contains(name) {
                conn.execute(
                    &format!("ALTER TABLE documents ADD COLUMN {name} {sql_type}"),
                    [],
                )?;
                added_provenance = true;
            }
        }
        if added_provenance {
            let mut stmt = conn.prepare(
                "SELECT d.id, d.content FROM documents d JOIN sessions s ON s.id = d.session_id \
                 WHERE d.kind = 'attachment' AND s.source = 'vscode' AND d.content IS NOT NULL",
            )?;
            let inline_rows: Vec<(i64, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(Result::ok)
                .collect();
            for (id, content) in inline_rows {
                let raw = content.as_bytes();
                if raw.len() <= cfg.max_attachment_bytes {
                    let digest = hex::encode(Sha256::digest(raw));
                    conn.execute(
                        "UPDATE documents SET stored_path = NULL, size_bytes = ?, \
                         storage_kind = 'inline', sha256 = ?, capture_version = 1 WHERE id = ?",
                        params![raw.len() as i64, digest, id],
                    )?;
                } else {
                    conn.execute(
                        "UPDATE documents SET stored_path = NULL, size_bytes = ?, \
                         content = NULL, storage_kind = 'metadata', sha256 = NULL, capture_version = 1 WHERE id = ?",
                        params![raw.len() as i64, id],
                    )?;
                }
            }
            conn.execute(
                "DELETE FROM documents WHERE kind = 'attachment' AND session_id IN \
                 (SELECT id FROM sessions WHERE source = 'cli')",
                [],
            )?;
            if tables.contains("source_file_stat") {
                conn.execute(
                    "DELETE FROM source_file_stat WHERE path = 'srcfp:copilot_cli' OR path LIKE 'cli:%'",
                    [],
                )?;
            }
        }
        conn.execute(
            "UPDATE documents SET storage_kind = 'upload', capture_version = 1 \
             WHERE kind = 'file' AND stored_path IS NOT NULL AND storage_kind IS NULL \
             AND session_id IN (SELECT id FROM sessions WHERE source = 'upload')",
            [],
        )?;
    }

    if tables.contains("meta") {
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('embed_generation', '0')",
            [],
        )?;
    }

    if tables.contains("embeddings") {
        let cols = column_names(conn, "embeddings")?;
        if !cols.contains("fingerprint") {
            conn.execute("ALTER TABLE embeddings ADD COLUMN fingerprint TEXT", [])?;
        }
    }

    conn.execute_batch(CURATED_SOLUTIONS_SCHEMA)?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_solutions_updated \
         ON curated_solutions(favorite DESC, updated_at DESC, id)",
        [],
    )?;

    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if user_version < CURRENT_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {CURRENT_VERSION};"))?;
    }

    Ok(())
}
