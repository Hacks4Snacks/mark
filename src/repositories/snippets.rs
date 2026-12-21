use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::config::{Config, MAX_SOLUTION_CONTENT_CHARS};
use crate::db::Db;
use crate::search::row_to_json_map;
use crate::visibility;

const SHELL_LANGS: &[&str] = &[
    "bash",
    "sh",
    "shell",
    "shellscript",
    "zsh",
    "console",
    "shell-session",
    "sh-session",
    "shellsession",
    "powershell",
    "ps1",
];

#[derive(Debug, Error)]
pub enum SolutionError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<rusqlite::Error> for SolutionError {
    fn from(e: rusqlite::Error) -> Self {
        SolutionError::Internal(e.into())
    }
}

#[derive(Debug, Clone)]
pub struct SolutionSourceRef {
    pub kind: String, // "answer" | "snippet"
    pub session_id: String,
    pub turn_index: Option<i64>,
    pub snippet_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SolutionMetadata {
    pub title: String,
    pub notes: String,
    pub tags: Vec<String>,
    pub favorite: bool,
    pub status: String,
    pub prerequisites: String,
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn snippet_where(
    cfg: &Config,
    q: &str,
    language: &str,
    commands: bool,
    repo: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut where_parts = vec![
        "cb.content IS NOT NULL".to_string(),
        "LENGTH(TRIM(cb.content)) > 1".to_string(),
    ];
    let (visible, visible_params) = visibility::sql_where(cfg, "s", false);
    where_parts.push(visible);
    let mut params_vec: Vec<rusqlite::types::Value> = visible_params
        .into_iter()
        .map(rusqlite::types::Value::Text)
        .collect();

    if commands {
        let ph = vec!["?"; SHELL_LANGS.len()].join(",");
        where_parts.push(format!("LOWER(cb.language) IN ({ph})"));
        for l in SHELL_LANGS {
            params_vec.push(rusqlite::types::Value::Text((*l).to_string()));
        }
    } else if !language.is_empty() {
        where_parts.push("cb.language = ?".into());
        params_vec.push(rusqlite::types::Value::Text(language.to_string()));
    }
    if !q.is_empty() {
        where_parts.push("cb.content LIKE ? ESCAPE '\\'".into());
        params_vec.push(rusqlite::types::Value::Text(format!(
            "%{}%",
            escape_like(q)
        )));
    }
    if let Some(r) = repo.filter(|s| !s.is_empty()) {
        where_parts.push(crate::search::repository_filter(
            "s.repository",
            r,
            &mut params_vec,
        ));
    }
    let ts_expr = "julianday(COALESCE(s.updated_at, s.created_at))";
    if let Some(df) = date_from.filter(|s| !s.is_empty()) {
        where_parts.push(format!("{ts_expr} >= julianday(?)"));
        params_vec.push(rusqlite::types::Value::Text(df.to_string()));
    }
    if let Some(dt) = date_to.filter(|s| !s.is_empty()) {
        where_parts.push(format!("{ts_expr} < julianday(?) + 1"));
        params_vec.push(rusqlite::types::Value::Text(dt.to_string()));
    }
    (where_parts.join(" AND "), params_vec)
}

pub fn languages(cfg: &Config, db: &Db) -> Result<Vec<Value>> {
    let (where_sql, params_vec) = snippet_where(cfg, "", "", false, None, None, None);
    let conn = db.conn()?;
    let mut stmt = conn.prepare(&format!(
        "SELECT cb.language AS language, COUNT(*) AS count \
         FROM code_blocks cb JOIN sessions s ON s.id = cb.session_id \
         WHERE cb.language IS NOT NULL AND cb.language != '' AND {where_sql} \
         GROUP BY cb.language ORDER BY count DESC, language"
    ))?;
    let refs: Vec<&dyn rusqlite::ToSql> = params_vec
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt
        .query_map(refs.as_slice(), |r| Ok(Value::Object(row_to_json_map(r)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn repositories(cfg: &Config, db: &Db) -> Result<Vec<Value>> {
    let (where_sql, params_vec) = snippet_where(cfg, "", "", false, None, None, None);
    let conn = db.conn()?;
    let mut stmt = conn.prepare(&format!(
        "SELECT s.repository, COUNT(*) AS count \
         FROM code_blocks cb JOIN sessions s ON s.id = cb.session_id \
         WHERE s.repository IS NOT NULL AND s.repository != '' AND {where_sql} \
         GROUP BY s.repository ORDER BY s.repository COLLATE NOCASE, s.repository"
    ))?;
    let refs: Vec<&dyn rusqlite::ToSql> = params_vec
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt
        .query_map(refs.as_slice(), |r| Ok(Value::Object(row_to_json_map(r)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub fn list_snippets(
    cfg: &Config,
    db: &Db,
    q: &str,
    language: &str,
    commands: bool,
    repo: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let (where_sql, params_vec) =
        snippet_where(cfg, q, language, commands, repo, date_from, date_to);
    let lim = limit.clamp(1, 1000);
    let scope =
        format!("FROM code_blocks cb JOIN sessions s ON s.id = cb.session_id WHERE {where_sql}");

    let conn = db.conn()?;
    let refs: Vec<&dyn rusqlite::ToSql> = params_vec
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let total: usize =
        conn.query_row(&format!("SELECT COUNT(*) {scope}"), refs.as_slice(), |r| {
            r.get::<_, i64>(0)
        })? as usize;

    let mut page_params = params_vec;
    page_params.push(rusqlite::types::Value::Integer(lim as i64));
    page_params.push(rusqlite::types::Value::Integer(offset as i64));
    let page_refs: Vec<&dyn rusqlite::ToSql> = page_params
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let mut stmt = conn.prepare(&format!(
        "SELECT cb.id, cb.session_id, cb.turn_index, cb.language, cb.content, cb.command_status, \
         s.title AS session_title, s.source, s.repository, s.updated_at, s.created_at \
         {scope} ORDER BY julianday(COALESCE(s.updated_at, s.created_at)) DESC, cb.id DESC \
         LIMIT ? OFFSET ?"
    ))?;
    let snippets: Vec<Value> = stmt
        .query_map(page_refs.as_slice(), |row| {
            let mut snippet = row_to_json_map(row)?;
            if snippet["command_status"].is_null()
                && snippet["language"].as_str().is_some_and(|lang| {
                    SHELL_LANGS
                        .iter()
                        .any(|shell| lang.eq_ignore_ascii_case(shell))
                })
            {
                snippet.insert("command_status".into(), json!("suggested"));
            }
            Ok(Value::Object(snippet))
        })?
        .filter_map(Result::ok)
        .collect();
    let has_more = offset + snippets.len() < total;
    Ok(json!({
        "snippets": snippets,
        "total": total,
        "offset": offset,
        "limit": lim,
        "has_more": has_more,
    }))
}

fn read_solution_source(
    conn: &Connection,
    reference: &SolutionSourceRef,
) -> std::result::Result<Map<String, Value>, SolutionError> {
    let (table, body, selector, key, language, timestamp) = if reference.kind == "answer" {
        (
            "turns",
            "x.assistant_response",
            "x.turn_index",
            reference.turn_index.unwrap_or(-1),
            "NULL",
            "x.timestamp",
        )
    } else {
        (
            "code_blocks",
            "x.content",
            "x.id",
            reference.snippet_id.unwrap_or(-1),
            "x.language",
            "s.updated_at",
        )
    };
    let sql = format!(
        "SELECT s.id AS source_session_id, s.title AS source_title, s.source, s.repository, \
         x.turn_index AS source_turn_index, {language} AS language, {timestamp} AS source_timestamp, \
         CASE WHEN length(CAST({body} AS BLOB)) <= ? THEN {body} END AS content, \
         length(CAST({body} AS BLOB)) AS source_bytes \
         FROM {table} x JOIN sessions s ON s.id = x.session_id \
         WHERE x.session_id = ? AND {selector} = ?"
    );
    let mut data = conn
        .query_row(
            &sql,
            params![
                (MAX_SOLUTION_CONTENT_CHARS * 4) as i64,
                reference.session_id,
                key
            ],
            row_to_json_map,
        )
        .optional()?
        .ok_or_else(|| {
            SolutionError::NotFound(
                "Source no longer available. Refresh the conversation or Library.".into(),
            )
        })?;

    let source_bytes = data
        .get("source_bytes")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let content_opt = data
        .get("content")
        .and_then(|v| v.as_str())
        .map(String::from);
    if (content_opt.is_none() && source_bytes > 0)
        || content_opt
            .as_ref()
            .is_some_and(|c| c.chars().count() > MAX_SOLUTION_CONTENT_CHARS)
    {
        return Err(SolutionError::TooLarge(format!(
            "Source exceeds {MAX_SOLUTION_CONTENT_CHARS} characters. Save a smaller snippet instead; no partial copy was saved."
        )));
    }
    let content = content_opt
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| {
            SolutionError::NotFound("This source has no answer or snippet to save.".into())
        })?;

    data.remove("source_bytes");
    let title = data
        .get("source_title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled conversation")
        .to_string();
    data.insert("source_title".into(), Value::String(title));
    data.insert("source_kind".into(), Value::String(reference.kind.clone()));

    let identity = json!([
        reference.kind,
        data.get("source_session_id")
            .cloned()
            .unwrap_or(Value::Null),
        data.get("source_turn_index")
            .cloned()
            .unwrap_or(Value::Null),
        data.get("language").cloned().unwrap_or(Value::Null),
        content,
    ]);
    // Python json.dumps default separators are (", ", ": ")! Let's format matching Python's default or accept both cleanly.
    let sha = hex::encode(Sha256::digest(identity.to_string().as_bytes()));
    data.insert("source_sha256".into(), Value::String(sha));
    Ok(data)
}

pub fn solution_preview(
    db: &Db,
    reference: &SolutionSourceRef,
) -> std::result::Result<Value, SolutionError> {
    let conn = db.conn().map_err(SolutionError::Internal)?;
    Ok(Value::Object(read_solution_source(&conn, reference)?))
}

fn source_for_save(
    conn: &Connection,
    reference: &SolutionSourceRef,
    source_sha256: &str,
) -> std::result::Result<Map<String, Value>, SolutionError> {
    match read_solution_source(conn, reference) {
        Ok(src) => Ok(src),
        Err(SolutionError::NotFound(msg)) => {
            if reference.kind != "snippet" {
                return Err(SolutionError::NotFound(msg));
            }
            let ids: Vec<i64> = {
                let mut stmt = conn.prepare(
                    "SELECT id FROM code_blocks WHERE session_id = ? \
                     AND length(CAST(content AS BLOB)) <= ? ORDER BY id",
                )?;
                stmt.query_map(
                    params![
                        reference.session_id,
                        (MAX_SOLUTION_CONTENT_CHARS * 4) as i64
                    ],
                    |r| r.get(0),
                )?
                .filter_map(Result::ok)
                .collect()
            };
            for id in ids {
                let cand_ref = SolutionSourceRef {
                    kind: reference.kind.clone(),
                    session_id: reference.session_id.clone(),
                    turn_index: None,
                    snippet_id: Some(id),
                };
                if let Ok(cand) = read_solution_source(conn, &cand_ref)
                    && cand.get("source_sha256").and_then(|v| v.as_str()) == Some(source_sha256)
                {
                    return Ok(cand);
                }
            }
            Err(SolutionError::NotFound(msg))
        }
        Err(other) => Err(other),
    }
}

fn solution_select(cfg: &Config, with_content: bool) -> (String, Vec<String>) {
    let (visible, params) = visibility::sql_where(cfg, "s", false);
    let body = if with_content {
        "c.content"
    } else {
        "substr(c.content, 1, 240) AS content_preview"
    };
    let sql = format!(
        "SELECT c.id, c.title, c.notes, c.tags, c.favorite, c.status, c.prerequisites, \
         c.language, c.source_kind, c.source_session_id, c.source_turn_index, c.source_title, \
         c.source, c.repository, c.source_timestamp, c.source_sha256, c.revision, \
         c.created_at, c.updated_at, {body}, length(c.content) AS content_chars, \
         CASE WHEN s.id IS NOT NULL AND NOT ({visible}) THEN 1 ELSE 0 END AS source_hidden, \
         CASE WHEN s.id IS NULL THEN 'missing' \
         WHEN c.source_turn_index IS NOT NULL AND t.id IS NULL THEN 'missing' \
         WHEN c.source_kind = 'answer' THEN \
           CASE WHEN t.assistant_response = c.content THEN 'available' ELSE 'changed' END \
         WHEN EXISTS (SELECT 1 FROM code_blocks cb \
           WHERE cb.session_id = c.source_session_id \
           AND cb.turn_index IS c.source_turn_index AND cb.content = c.content \
           AND cb.language IS c.language) THEN 'available' ELSE 'changed' \
         END AS source_status \
         FROM curated_solutions c LEFT JOIN sessions s ON s.id = c.source_session_id \
         LEFT JOIN turns t ON t.session_id = c.source_session_id AND t.turn_index = c.source_turn_index"
    );
    (sql, params)
}

fn shape_solution_row(mut map: Map<String, Value>) -> Value {
    let tags = map
        .get("tags")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let fav = map.get("favorite").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    let hidden = map
        .get("source_hidden")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        != 0;
    map.insert("tags".into(), tags);
    map.insert("favorite".into(), Value::Bool(fav));
    map.insert("source_hidden".into(), Value::Bool(hidden));
    Value::Object(map)
}

pub fn get_solution(cfg: &Config, db: &Db, solution_id: &str) -> Result<Option<Value>> {
    let (sql, mut vis_params) = solution_select(cfg, true);
    vis_params.push(solution_id.to_string());
    let conn = db.conn()?;
    let refs: Vec<&dyn rusqlite::ToSql> = vis_params
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();
    let row = conn
        .query_row(
            &format!("{sql} WHERE c.id = ?"),
            refs.as_slice(),
            row_to_json_map,
        )
        .optional()?;
    Ok(row.map(shape_solution_row))
}

#[allow(clippy::too_many_arguments)]
pub fn list_solutions(
    cfg: &Config,
    db: &Db,
    q: &str,
    tag: &str,
    status: &str,
    favorite: bool,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let mut where_parts = vec!["1 = 1".to_string()];
    let mut filter_params: Vec<rusqlite::types::Value> = Vec::new();
    if !q.is_empty() {
        where_parts.push(
            "(c.title || char(10) || c.notes || char(10) || c.prerequisites || \
             char(10) || c.tags || char(10) || c.content) LIKE ? ESCAPE '\\'"
                .into(),
        );
        filter_params.push(rusqlite::types::Value::Text(format!(
            "%{}%",
            escape_like(q)
        )));
    }
    if !tag.trim().is_empty() {
        where_parts.push("EXISTS (SELECT 1 FROM json_each(c.tags) WHERE value = ?)".into());
        let norm = tag
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        filter_params.push(rusqlite::types::Value::Text(norm));
    }
    if !status.is_empty() {
        where_parts.push("c.status = ?".into());
        filter_params.push(rusqlite::types::Value::Text(status.to_string()));
    }
    if favorite {
        where_parts.push("c.favorite = 1".into());
    }
    let predicate = format!(" WHERE {}", where_parts.join(" AND "));
    let (sql, vis_params) = solution_select(cfg, false);

    let conn = db.conn()?;
    let count_refs: Vec<&dyn rusqlite::ToSql> = filter_params
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let total: usize = conn.query_row(
        &format!("SELECT COUNT(*) FROM curated_solutions c{predicate}"),
        count_refs.as_slice(),
        |r| r.get::<_, i64>(0),
    )? as usize;

    let mut all_params: Vec<rusqlite::types::Value> = vis_params
        .into_iter()
        .map(rusqlite::types::Value::Text)
        .collect();
    all_params.extend(filter_params);
    all_params.push(rusqlite::types::Value::Integer(limit as i64));
    all_params.push(rusqlite::types::Value::Integer(offset as i64));
    let refs: Vec<&dyn rusqlite::ToSql> = all_params
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let mut stmt = conn.prepare(&format!(
        "{sql}{predicate} ORDER BY c.favorite DESC, c.updated_at DESC, c.id LIMIT ? OFFSET ?"
    ))?;
    let solutions: Vec<Value> = stmt
        .query_map(refs.as_slice(), |r| {
            Ok(shape_solution_row(row_to_json_map(r)?))
        })?
        .filter_map(Result::ok)
        .collect();
    let has_more = offset + solutions.len() < total;
    Ok(json!({
        "solutions": solutions,
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
    }))
}

pub fn create_solution(
    db: &Db,
    reference: &SolutionSourceRef,
    source_sha256: &str,
    fields: &SolutionMetadata,
) -> std::result::Result<(String, bool), SolutionError> {
    let mut conn = db.conn().map_err(SolutionError::Internal)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let src = source_for_save(&tx, reference, source_sha256)?;
    if src.get("source_sha256").and_then(|v| v.as_str()) != Some(source_sha256) {
        return Err(SolutionError::Conflict(
            "Source changed since preview. Close and reopen Save solution.".into(),
        ));
    }
    if let Some(existing_id) = tx
        .query_row(
            "SELECT id FROM curated_solutions WHERE source_sha256 = ?",
            params![source_sha256],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok((existing_id, false));
    }
    let solution_id = Uuid::new_v4().simple().to_string();
    let tags_json = serde_json::to_string(&fields.tags).unwrap_or_else(|_| "[]".into());
    tx.execute(
        "INSERT INTO curated_solutions \
         (id, title, notes, tags, favorite, status, prerequisites, content, language, \
          source_kind, source_session_id, source_turn_index, source_title, source, \
          repository, source_timestamp, source_sha256) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            solution_id,
            fields.title,
            fields.notes,
            tags_json,
            if fields.favorite { 1i64 } else { 0i64 },
            fields.status,
            fields.prerequisites,
            src.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            src.get("language").and_then(|v| v.as_str()),
            src.get("source_kind")
                .and_then(|v| v.as_str())
                .unwrap_or("snippet"),
            src.get("source_session_id")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            src.get("source_turn_index").and_then(|v| v.as_i64()),
            src.get("source_title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled conversation"),
            src.get("source").and_then(|v| v.as_str()).unwrap_or(""),
            src.get("repository").and_then(|v| v.as_str()),
            src.get("source_timestamp").and_then(|v| v.as_str()),
            source_sha256,
        ],
    )?;
    tx.commit()?;
    Ok((solution_id, true))
}

pub fn update_solution(
    db: &Db,
    solution_id: &str,
    revision: i64,
    fields: &SolutionMetadata,
) -> std::result::Result<bool, SolutionError> {
    let mut conn = db.conn().map_err(SolutionError::Internal)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: Option<i64> = tx
        .query_row(
            "SELECT revision FROM curated_solutions WHERE id = ?",
            params![solution_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(cur_rev) = current else {
        return Ok(false);
    };
    if cur_rev != revision {
        return Err(SolutionError::Conflict(
            "Solution changed in another window. Reopen it before editing.".into(),
        ));
    }
    let tags_json = serde_json::to_string(&fields.tags).unwrap_or_else(|_| "[]".into());
    tx.execute(
        "UPDATE curated_solutions \
         SET title = ?, notes = ?, tags = ?, favorite = ?, status = ?, prerequisites = ?, \
             revision = revision + 1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE id = ?",
        params![
            fields.title,
            fields.notes,
            tags_json,
            if fields.favorite { 1i64 } else { 0i64 },
            fields.status,
            fields.prerequisites,
            solution_id,
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

pub fn delete_solution(
    db: &Db,
    solution_id: &str,
    revision: i64,
) -> std::result::Result<bool, SolutionError> {
    let mut conn = db.conn().map_err(SolutionError::Internal)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: Option<i64> = tx
        .query_row(
            "SELECT revision FROM curated_solutions WHERE id = ?",
            params![solution_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(cur_rev) = current else {
        return Ok(false);
    };
    if cur_rev != revision {
        return Err(SolutionError::Conflict(
            "Solution changed in another window. Reopen it before deleting.".into(),
        ));
    }
    tx.execute(
        "DELETE FROM curated_solutions WHERE id = ?",
        params![solution_id],
    )?;
    tx.commit()?;
    Ok(true)
}
