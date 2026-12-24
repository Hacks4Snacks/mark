use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::attachments;
use crate::config::Config;
use crate::db::Db;
use crate::db::schema::SESSION_FTS_ROWS;
use crate::embeddings;
use crate::ingest::IngestService;
use crate::search::row_to_json_map;

const MANUAL_TAG_SCORE: f64 = 100.0;

pub fn norm_tag(tag: &str) -> String {
    tag.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(40)
        .collect()
}

pub fn exists(db: &Db, session_id: &str) -> Result<bool> {
    let conn = db.conn()?;
    Ok(conn
        .query_row(
            "SELECT 1 FROM sessions WHERE id = ?",
            params![session_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

pub fn turn_count(db: &Db, session_id: &str) -> Result<usize> {
    let conn = db.conn()?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM turns WHERE session_id = ?",
        params![session_id],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}

pub fn turn_offset(db: &Db, session_id: &str, turn_index: i64) -> Result<Option<usize>> {
    let conn = db.conn()?;
    let val: Option<i64> = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM turns earlier \
             WHERE earlier.session_id = t.session_id AND earlier.turn_index < t.turn_index) \
             FROM turns t WHERE t.session_id = ? AND t.turn_index = ?",
            params![session_id, turn_index],
            |r| r.get(0),
        )
        .optional()?;
    Ok(val.map(|v| v.max(0) as usize))
}

fn child_count(db: &Db, session_id: &str, table: &str, predicate: &str) -> Result<usize> {
    let conn = db.conn()?;
    let n: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?{predicate}"),
        params![session_id],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as usize)
}

pub fn file_count(db: &Db, session_id: &str) -> Result<usize> {
    child_count(db, session_id, "session_files", "")
}

pub fn ref_count(db: &Db, session_id: &str) -> Result<usize> {
    child_count(db, session_id, "session_refs", " AND ref_type = 'url'")
}

pub fn attachment_count(db: &Db, session_id: &str) -> Result<usize> {
    child_count(db, session_id, "documents", " AND kind = 'attachment'")
}

pub fn set_hidden(db: &Db, session_id: &str, hidden: bool) -> Result<bool> {
    let conn = db.conn()?;
    let changed = conn.execute(
        "UPDATE sessions SET hidden = ? WHERE id = ?",
        params![if hidden { 1i64 } else { 0i64 }, session_id],
    )?;
    Ok(changed > 0)
}

pub fn purge(cfg: &Config, db: &Db, ingest: &IngestService, session_id: &str) -> Result<bool> {
    let _gate = ingest.exclusive_guard()?;
    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT source, content_hash FROM sessions WHERE id = ?",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((source, content_hash)) = row else {
        return Ok(false);
    };
    tx.execute(
        "INSERT INTO tombstones(session_id, source, content_hash) VALUES (?,?,?) \
         ON CONFLICT(session_id) DO UPDATE SET source = excluded.source, \
         content_hash = excluded.content_hash, deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        params![session_id, source, content_hash],
    )?;
    tx.execute(
        &format!("DELETE FROM search_index WHERE {SESSION_FTS_ROWS}"),
        params![session_id],
    )?;
    let had_vectors = tx
        .query_row(
            "SELECT 1 FROM embeddings WHERE session_id = ? LIMIT 1",
            params![session_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    tx.execute("DELETE FROM sessions WHERE id = ?", params![session_id])?;
    if had_vectors {
        embeddings::bump_generation(&tx)?;
    }
    tx.commit()?;
    attachments::cleanup_unreferenced(&conn, cfg);
    Ok(true)
}

pub fn get_attachment(db: &Db, session_id: &str, doc_id: i64) -> Result<Option<Value>> {
    let conn = db.conn()?;
    let row = conn
        .query_row(
            "SELECT id, filename, stored_path, mime, size_bytes, content, \
             storage_kind, sha256, capture_version \
             FROM documents WHERE id = ? AND session_id = ? AND kind = 'attachment'",
            params![doc_id, session_id],
            |r| Ok(Value::Object(row_to_json_map(r)?)),
        )
        .optional()?;
    Ok(row)
}

pub fn get_document(db: &Db, session_id: &str) -> Result<Option<Value>> {
    let conn = db.conn()?;
    let row = conn
        .query_row(
            "SELECT kind, filename, mime, size_bytes, content \
             FROM documents WHERE session_id = ? AND kind != 'attachment'",
            params![session_id],
            |r| Ok(Value::Object(row_to_json_map(r)?)),
        )
        .optional()?;
    Ok(row)
}

fn sync_fts_tags(conn: &Connection, session_id: &str) -> Result<()> {
    let tags: Vec<String> = {
        let mut stmt = conn.prepare("SELECT tag FROM tags WHERE session_id = ?")?;
        stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect()
    };
    let tag_text = tags.join(" ");
    conn.execute(
        &format!("UPDATE search_index SET tags = ? WHERE {SESSION_FTS_ROWS}"),
        params![tag_text, session_id],
    )?;
    Ok(())
}

pub fn add_tag(db: &Db, session_id: &str, tag: &str) -> Result<()> {
    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO tags(session_id, tag, score, manual) VALUES (?,?,?,1) \
         ON CONFLICT(session_id, tag) DO UPDATE SET manual = 1",
        params![session_id, norm_tag(tag), MANUAL_TAG_SCORE],
    )?;
    sync_fts_tags(&tx, session_id)?;
    tx.commit()?;
    Ok(())
}

pub fn remove_tag(db: &Db, session_id: &str, tag: &str) -> Result<()> {
    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM tags WHERE session_id = ? AND tag = ?",
        params![session_id, norm_tag(tag)],
    )?;
    sync_fts_tags(&tx, session_id)?;
    tx.commit()?;
    Ok(())
}
