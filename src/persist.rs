use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use chrono::Utc;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{CHUNK_OVERLAP_CHARS, Config, MAX_TAG_CHARS, SourceConfig};
use crate::db::schema::SESSION_FTS_ROWS;
use crate::db::set_meta_conn;
use crate::{embeddings, enrich, model_pricing};

static BAD_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[\x00-\x08\x0b\x0c\x0e-\x1f\u{fffd}]").unwrap());

#[derive(Debug, Clone, Default)]
pub struct CodeBlockInput {
    pub language: Option<String>,
    pub content: String,
    pub command_status: Option<&'static str>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnInput {
    pub turn_index: i64,
    pub user_message: String,
    pub assistant_response: String,
    pub thinking: String,
    pub tools: Vec<String>,
    pub timestamp: Option<String>,
    pub files: Vec<String>,
    pub urls: Vec<String>,
    pub code_blocks: Vec<CodeBlockInput>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct UsagePart {
    pub model: Option<String>,
    pub requested_only: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub input_estimated: bool,
    pub output_estimated: bool,
    pub cost_usd: f64,
    pub cost_reported: bool,
    pub premium_requests: Option<f64>,
}

impl UsagePart {
    pub fn priced(
        mut self,
        cfg: &Config,
        read: i64,
        write: i64,
        inclusive: bool,
        write_1h: i64,
    ) -> Self {
        self.cost_usd = model_pricing::compute_cost(
            self.model.as_deref(),
            cfg.pricing_file.as_deref(),
            self.input_tokens,
            self.output_tokens,
            read,
            write,
            inclusive,
            write_1h,
            false,
        );
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionMetrics {
    pub duration_seconds: Option<f64>,
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub premium_requests: Option<f64>,
    pub aiu: Option<f64>,
    pub est_cost_usd: Option<f64>,
    pub tokens_estimated: i64,
    pub usage: Vec<UsagePart>,
}

impl SessionMetrics {
    pub fn from_usage(usage: Vec<UsagePart>, duration_seconds: Option<f64>) -> Self {
        let model = usage
            .iter()
            .rev()
            .filter(|part| !part.requested_only)
            .find_map(|part| part.model.clone())
            .or_else(|| usage.iter().rev().find_map(|part| part.model.clone()));
        let cost: f64 = usage.iter().map(|part| part.cost_usd).sum();
        let premium: f64 = usage.iter().filter_map(|part| part.premium_requests).sum();
        Self {
            duration_seconds,
            model,
            input_tokens: Some(usage.iter().map(|part| part.input_tokens).sum()),
            output_tokens: Some(usage.iter().map(|part| part.output_tokens).sum()),
            premium_requests: (premium > 0.0).then_some(premium),
            aiu: None,
            est_cost_usd: Some((cost * 10_000.0).round() / 10_000.0),
            tokens_estimated: i64::from(
                usage
                    .iter()
                    .any(|part| part.input_estimated || part.output_estimated),
            ),
            usage,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AttachmentInput {
    pub filename: Option<String>,
    pub source_path: Option<String>,
    pub stored_path: Option<String>,
    pub mime: Option<String>,
    pub size_bytes: Option<i64>,
    pub content: Option<String>,
    pub storage_kind: Option<String>,
    pub sha256: Option<String>,
    pub capture_version: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ExtraFile {
    pub path: String,
    pub tool_name: Option<String>,
    pub turn_index: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SessionInput {
    pub id: String,
    pub source: String,
    pub source_adapter: Option<String>,
    pub title: String,
    pub workspace_id: Option<String>,
    pub repository: Option<String>,
    pub repo_path: Option<String>,
    pub requester: Option<String>,
    pub responder: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub source_path: Option<String>,
    pub content_hash: String,
    pub turns: Vec<TurnInput>,
    pub metrics: SessionMetrics,
    pub extra_files: Vec<ExtraFile>,
    pub attachments: Vec<AttachmentInput>,
}

pub fn clean_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    BAD_CHARS_RE.replace_all(text, "").into_owned()
}

pub fn window_chunks(text: &str, cap: usize, overlap: usize) -> Result<Vec<String>> {
    if cap <= overlap {
        bail!("chunk limit must be greater than overlap");
    }
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= cap {
        return Ok(vec![text.to_string()]);
    }
    let mut chunks = Vec::new();
    let step = cap - overlap;
    let mut start = 0;
    while start < chars.len() {
        let end = (start + cap).min(chars.len());
        chunks.push(chars[start..end].iter().collect());
        start += step;
    }
    Ok(chunks)
}

pub fn load_file_signatures(conn: &Connection, prefix: &str) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT path, signature FROM source_file_stat")?;
    let mut out = HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows.flatten() {
        if prefix.is_empty() || row.0.starts_with(prefix) {
            out.insert(row.0, row.1);
        }
    }
    Ok(out)
}

pub fn record_file_signature(conn: &Connection, path: &str, signature: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO source_file_stat(path, signature) VALUES(?, ?) \
         ON CONFLICT(path) DO UPDATE SET signature = excluded.signature",
        params![path, signature],
    )?;
    Ok(())
}

pub fn source_config_fingerprint(cfg: &SourceConfig) -> String {
    let mut opts_sorted: Vec<(&String, &Value)> = cfg.options.iter().collect();
    opts_sorted.sort_by_key(|(k, _)| *k);
    let opts_map: serde_json::Map<String, Value> = opts_sorted
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let roots: Vec<String> = cfg
        .roots
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let payload = json!({
        "options": opts_map,
        "roots": roots,
    });
    hex::encode(Sha256::digest(payload.to_string().as_bytes()))
}

pub fn source_health_records(conn: &Connection) -> Result<HashMap<String, Value>> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta WHERE key LIKE 'source_health:%'")?;
    let mut records = HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows.flatten() {
        if let Ok(val) = serde_json::from_str::<Value>(&row.1)
            && val.is_object()
        {
            let key = row
                .0
                .strip_prefix("source_health:")
                .unwrap_or(&row.0)
                .to_string();
            records.insert(key, val);
        }
    }
    Ok(records)
}

pub fn record_source_health(
    conn: &Connection,
    key: &str,
    result: &Value,
    configuration: Option<&str>,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let meta_key = format!("source_health:{key}");
    let existing_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?",
            params![meta_key],
            |r| r.get(0),
        )
        .optional()?;
    let mut history: serde_json::Map<String, Value> = existing_raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    if let Some(conf) = configuration
        && history.get("configuration").and_then(|v| v.as_str()) != Some(conf)
    {
        history.clear();
        history.insert("configuration".into(), Value::String(conf.to_string()));
    }
    let outcome = result
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("error");
    history.insert("status".into(), Value::String(outcome.to_string()));
    if outcome != "disabled" {
        history.insert("last_checked_at".into(), Value::String(now.clone()));
    }
    if outcome == "ok" {
        history.insert("last_success_at".into(), Value::String(now.clone()));
    }
    let err_str: String = result
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(2000)
        .collect();
    if err_str.is_empty() {
        history.insert("current_error".into(), Value::Null);
    } else {
        history.insert("current_error".into(), Value::String(err_str.clone()));
        history.insert("last_error".into(), Value::String(err_str));
        history.insert("last_error_at".into(), Value::String(now));
    }
    let mut res_counts = serde_json::Map::new();
    for field in ["added", "updated", "skipped"] {
        if let Some(n) = result.get(field).and_then(|v| v.as_i64()) {
            res_counts.insert(field.into(), Value::Number(n.max(0).into()));
        }
    }
    history.insert("result".into(), Value::Object(res_counts));

    set_meta_conn(conn, &meta_key, &Value::Object(history).to_string())?;
    Ok(())
}

/// Write one session atomically inside the caller's active SQLite transaction.
pub fn write_session_tx(conn: &Connection, cfg: &Config, session: &SessionInput) -> Result<()> {
    let sid = &session.id;

    // Honor tombstones: permanently deleted sessions cannot be resurrected.
    let tombstoned: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tombstones WHERE session_id = ?",
            params![sid],
            |r| r.get(0),
        )
        .optional()?;
    if tombstoned.is_some() {
        return Ok(());
    }

    // Preserve manual tags across re-ingest.
    let manual_tags: Vec<(String, f64)> = {
        let mut stmt =
            conn.prepare("SELECT tag, score FROM tags WHERE session_id = ? AND manual = 1")?;
        stmt.query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(Result::ok)
            .collect()
    };

    let prior_exists = conn
        .query_row("SELECT 1 FROM sessions WHERE id = ?", params![sid], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
        .is_some();

    // Preserve existing chunk embeddings keyed by chunk content.
    let mut preserved_vectors: HashMap<String, (String, i64, Option<String>, Vec<u8>)> =
        HashMap::new();
    if prior_exists {
        let mut stmt = conn.prepare(
            "SELECT c.content, e.model, e.dim, e.fingerprint, e.vector \
             FROM chunks c JOIN embeddings e ON e.chunk_id = c.id WHERE c.session_id = ?",
        )?;
        let rows = stmt.query_map(params![sid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows.flatten() {
            preserved_vectors.insert(row.0, (row.1, row.2, row.3, row.4));
        }

        for table in [
            "turns",
            "session_usage",
            "documents",
            "session_files",
            "session_refs",
            "code_blocks",
            "tags",
            "chunks",
        ] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE session_id = ?"),
                params![sid],
            )?;
        }
    }
    conn.execute(
        &format!("DELETE FROM search_index WHERE {SESSION_FTS_ROWS}"),
        params![sid],
    )?;

    let m = &session.metrics;
    conn.execute(
        "INSERT INTO sessions
         (id, source, source_adapter, title, workspace_id, repository, repo_path, requester,
          responder, created_at, updated_at, turn_count,
          duration_seconds, model, input_tokens, output_tokens,
          premium_requests, aiu, est_cost_usd, tokens_estimated,
          source_path, content_hash)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(id) DO UPDATE SET
           source = excluded.source,
           source_adapter = COALESCE(excluded.source_adapter, sessions.source_adapter),
           title = excluded.title,
           summary = NULL,
           workspace_id = excluded.workspace_id,
           repository = excluded.repository,
           repo_path = excluded.repo_path,
           requester = excluded.requester,
           responder = excluded.responder,
           created_at = excluded.created_at,
           updated_at = excluded.updated_at,
           turn_count = excluded.turn_count,
           duration_seconds = excluded.duration_seconds,
           model = excluded.model,
           input_tokens = excluded.input_tokens,
           output_tokens = excluded.output_tokens,
           premium_requests = excluded.premium_requests,
           aiu = excluded.aiu,
           est_cost_usd = excluded.est_cost_usd,
           tokens_estimated = excluded.tokens_estimated,
           source_path = excluded.source_path,
           content_hash = excluded.content_hash,
           indexed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        params![
            sid,
            session.source,
            session.source_adapter,
            session.title,
            session.workspace_id,
            session.repository,
            session.repo_path,
            session.requester,
            session.responder,
            session.created_at,
            session.updated_at,
            session.turns.len() as i64,
            m.duration_seconds,
            m.model,
            m.input_tokens,
            m.output_tokens,
            m.premium_requests,
            m.aiu,
            m.est_cost_usd,
            m.tokens_estimated,
            session.source_path,
            session.content_hash,
        ],
    )?;

    if !m.usage.is_empty() {
        let mut insert = conn.prepare_cached(
            "INSERT INTO session_usage (session_id, part_index, model, requested_only, \
             input_tokens, output_tokens, input_estimated, output_estimated, cost_usd, \
             cost_reported, premium_requests) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for (index, part) in m.usage.iter().enumerate() {
            insert.execute(params![
                sid,
                index as i64,
                part.model,
                part.requested_only,
                part.input_tokens,
                part.output_tokens,
                part.input_estimated,
                part.output_estimated,
                part.cost_usd,
                part.cost_reported,
                part.premium_requests,
            ])?;
        }
    }

    let mut user_pieces: Vec<(i64, String)> = Vec::new();
    let mut asst_pieces: Vec<(i64, String)> = Vec::new();

    {
        let mut turn_stmt = conn.prepare_cached(
            "INSERT INTO turns (session_id, turn_index, user_message, assistant_response, thinking, tools, timestamp) \
             VALUES (?,?,?,?,?,?,?)",
        )?;
        let mut file_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO session_files(session_id, file_path, tool_name, turn_index) VALUES (?,?,?,?)",
        )?;
        let mut ref_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO session_refs(session_id, ref_type, ref_value, turn_index) VALUES (?,?,?,?)",
        )?;
        let mut cb_stmt = conn.prepare_cached(
            "INSERT INTO code_blocks(session_id, turn_index, language, content, command_status) VALUES (?,?,?,?,?)",
        )?;

        for t in &session.turns {
            let um = clean_text(&t.user_message);
            let ar = clean_text(&t.assistant_response);
            let th_clean = clean_text(&t.thinking);
            let thinking = if th_clean.is_empty() {
                None
            } else {
                Some(th_clean)
            };
            let tools_json = serde_json::to_string(&t.tools)?;
            turn_stmt.execute(params![
                sid,
                t.turn_index,
                um,
                ar,
                thinking,
                tools_json,
                t.timestamp,
            ])?;
            for f in &t.files {
                let tool_name = if f.is_empty() { None } else { Some("edit") };
                file_stmt.execute(params![sid, f, tool_name, t.turn_index])?;
            }
            for u in &t.urls {
                ref_stmt.execute(params![sid, "url", u, t.turn_index])?;
            }
            for cb in &t.code_blocks {
                cb_stmt.execute(params![
                    sid,
                    t.turn_index,
                    cb.language,
                    cb.content,
                    cb.command_status
                ])?;
            }
            if !um.trim().is_empty() {
                for p in window_chunks(
                    &format!("User: {}", um.trim()),
                    cfg.max_chunk_chars,
                    CHUNK_OVERLAP_CHARS,
                )? {
                    user_pieces.push((t.turn_index, p));
                }
            }
            if !ar.trim().is_empty() {
                for p in window_chunks(
                    &format!("Assistant: {}", ar.trim()),
                    cfg.max_chunk_chars,
                    CHUNK_OVERLAP_CHARS,
                )? {
                    asst_pieces.push((t.turn_index, p));
                }
            }
        }
    }

    let mut chunk_rows: Vec<(i64, String)> =
        Vec::with_capacity(user_pieces.len() + asst_pieces.len());
    {
        let mut chunk_stmt = conn.prepare_cached(
            "INSERT INTO chunks(session_id, source_type, turn_index, content) VALUES (?,?,?,?)",
        )?;
        let mut emb_stmt = conn.prepare_cached(
            "INSERT OR REPLACE INTO embeddings(chunk_id, session_id, model, dim, fingerprint, vector) \
             VALUES (?,?,?,?,?,?)",
        )?;
        for (turn_index, piece) in user_pieces.into_iter().chain(asst_pieces) {
            chunk_stmt.execute(params![sid, "turn", turn_index, piece])?;
            let chunk_id = conn.last_insert_rowid();
            if let Some((model, dim, fp, vec_blob)) = preserved_vectors.get(&piece) {
                emb_stmt.execute(params![chunk_id, sid, model, dim, fp, vec_blob])?;
            }
            chunk_rows.push((chunk_id, piece));
        }
    }
    if !chunk_rows.is_empty() {
        embeddings::mark_index_dirty(conn)?;
    }
    if !preserved_vectors.is_empty() {
        embeddings::bump_generation(conn)?;
    }

    if !session.extra_files.is_empty() {
        let mut file_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO session_files(session_id, file_path, tool_name, turn_index) VALUES (?,?,?,?)",
        )?;
        for ef in &session.extra_files {
            if !ef.path.is_empty() {
                let tool = ef.tool_name.as_deref().unwrap_or("file");
                file_stmt.execute(params![sid, ef.path, tool, ef.turn_index])?;
            }
        }
    }

    if !session.attachments.is_empty() {
        let mut att_stmt = conn.prepare_cached(
            "INSERT INTO documents \
             (session_id, kind, filename, source_path, stored_path, mime, size_bytes, content, \
              storage_kind, sha256, capture_version) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for att in &session.attachments {
            att_stmt.execute(params![
                sid,
                "attachment",
                att.filename,
                att.source_path,
                att.stored_path,
                att.mime,
                att.size_bytes,
                att.content,
                att.storage_kind,
                att.sha256,
                att.capture_version,
            ])?;
        }
    }

    let (summary, tags) = enrich::enrich_session(&session.title, &session.turns);
    if !summary.is_empty() {
        conn.execute(
            "UPDATE sessions SET summary = ? WHERE id = ?",
            params![summary, sid],
        )?;
    }

    let mut tag_parts: Vec<String> = Vec::new();
    {
        let mut manual_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO tags(session_id, tag, score, manual) VALUES (?,?,?,1)",
        )?;
        for (mt, score) in &manual_tags {
            manual_stmt.execute(params![sid, mt, score])?;
            tag_parts.push(mt.clone());
        }
        let mut tag_stmt = conn
            .prepare_cached("INSERT OR IGNORE INTO tags(session_id, tag, score) VALUES (?,?,?)")?;
        for (raw_tag, score) in &tags {
            let normalized: String = raw_tag
                .trim()
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(MAX_TAG_CHARS)
                .collect();
            if normalized.is_empty() {
                continue;
            }
            tag_stmt.execute(params![sid, normalized, score])?;
            tag_parts.push(normalized);
        }
    }

    let tag_text = tag_parts.join(" ");
    {
        let mut fts_stmt = conn.prepare_cached(
            "INSERT INTO search_index(content, title, tags, chunk_id, session_id, source_type, turn_index) \
             VALUES (?,?,?,?,?,?,?)",
        )?;
        for (chunk_id, content) in chunk_rows {
            fts_stmt.execute(params![
                content,
                session.title,
                tag_text,
                chunk_id,
                sid,
                "turn",
                Option::<i64>::None,
            ])?;
        }
    }

    Ok(())
}
