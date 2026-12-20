use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Result;
use chrono::{Duration, NaiveDate};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::db::{Db, TempIdTable};
use crate::embeddings::{self, EmbeddingEngine};
use crate::ingest::IngestService;
use crate::render::html_escape;
use crate::sources::parse_iso;
use crate::visibility;

const RRF_K: f64 = 60.0;

static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9_]+").unwrap());
static QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)""#).unwrap());
static ROLE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:User|Assistant):\s*").unwrap());

#[derive(Debug, Clone, Default)]
pub struct SessionScope {
    pub repo: Option<String>,
    pub source: Option<String>,
    pub tags: Vec<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub only_ids: Option<HashSet<String>>,
    pub only_hidden: bool,
}

impl SessionScope {
    pub fn normalized_tags(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for t in &self.tags {
            let trimmed = t.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        out
    }
}

struct VectorCache {
    key: String,
    dim: usize,
    ids: Vec<i64>,
    sessions: Vec<String>,
    by_session: HashMap<String, Vec<usize>>,
    /// Contiguous row-major float32 matrix of shape (ids.len(), dim).
    matrix: Vec<f32>,
}

impl VectorCache {
    fn empty() -> Self {
        Self {
            key: String::new(),
            dim: 0,
            ids: Vec::new(),
            sessions: Vec::new(),
            by_session: HashMap::new(),
            matrix: Vec::new(),
        }
    }
}

pub struct SearchService {
    cfg: Config,
    db: Db,
    embeddings: Arc<EmbeddingEngine>,
    ingest: Arc<IngestService>,
    vec_cache: Mutex<VectorCache>,
}

pub fn row_to_json_map(row: &Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let mut map = Map::new();
    let count = row.as_ref().column_count();
    for i in 0..count {
        let name = row.as_ref().column_name(i)?.to_string();
        let val = match row.get_ref(i)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => Value::Number(n.into()),
            ValueRef::Real(f) => serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            ValueRef::Text(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
            ValueRef::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        };
        map.insert(name, val);
    }
    Ok(map)
}

pub(crate) fn repository_filter(
    column: &str,
    repo: &str,
    params: &mut Vec<rusqlite::types::Value>,
) -> String {
    params.push(repo.to_string().into());
    if repo.contains('/') {
        return format!("{column} = ?");
    }
    let suffix = format!("/{repo}");
    params.push((suffix.chars().count() as i64).into());
    params.push(suffix.into());
    params.push(repo.to_string().into());
    format!(
        "{column} = COALESCE((SELECT MIN(repository) FROM sessions \
        WHERE repository = ? OR substr(repository, -?) = ? \
        HAVING COUNT(DISTINCT repository) = 1), ?)"
    )
}

static RETRIEVAL_STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "a", "about", "an", "and", "are", "did", "do", "for", "from", "how", "i", "in", "is", "me",
        "my", "of", "on", "our", "please", "session", "sessions", "show", "tell", "the", "this",
        "took", "to", "us", "was", "we", "were", "what", "when", "where", "which", "who", "why",
        "you", "your", "he", "her", "hers", "him", "his", "it", "its", "she", "their", "theirs",
        "them", "they",
    ]
    .into_iter()
    .collect()
});

pub(crate) fn retrieval_token(token: &str) -> Option<String> {
    let lower = token.to_lowercase();
    (!RETRIEVAL_STOP_WORDS.contains(lower.as_str()) || matches!(token, "IT" | "US"))
        .then_some(lower)
}

fn lexical_input<'a>(query: &'a str, mode: &str) -> Cow<'a, str> {
    if mode != "hybrid" || query.contains('"') || query.split_whitespace().nth(1).is_none() {
        return Cow::Borrowed(query);
    }
    Cow::Owned(
        TOKEN_RE
            .find_iter(query)
            .filter_map(|term| retrieval_token(term.as_str()))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn query_terms(q: &str) -> (Vec<Vec<String>>, Vec<String>) {
    let lower = q.to_lowercase();
    let quoted: Vec<Vec<String>> = QUOTED_RE
        .captures_iter(&lower)
        .filter_map(|cap| {
            let toks: Vec<String> = TOKEN_RE
                .find_iter(&cap[1])
                .map(|m| m.as_str().to_string())
                .collect();
            if toks.is_empty() { None } else { Some(toks) }
        })
        .collect();
    let unquoted = QUOTED_RE.replace_all(&lower, " ");
    let tokens: Vec<String> = TOKEN_RE
        .find_iter(&unquoted)
        .map(|m| m.as_str().to_string())
        .filter(|t| t.len() > 1)
        .collect();
    (quoted, tokens)
}

pub fn has_quoted_phrase(q: &str) -> bool {
    let (quoted, _) = query_terms(q);
    !quoted.is_empty()
}

pub fn fts_query(q: &str, column: Option<&str>) -> Option<String> {
    let (quoted, tokens) = query_terms(q);
    let mut clauses: Vec<String> = quoted
        .into_iter()
        .map(|phrase| format!("\"{}\"", phrase.join(" ")))
        .collect();
    if !tokens.is_empty() {
        let joined = tokens
            .into_iter()
            .map(|t| format!("\"{t}\"*"))
            .collect::<Vec<_>>()
            .join(" OR ");
        clauses.push(format!("({joined})"));
    }
    if clauses.is_empty() {
        return None;
    }
    let expr = clauses.join(" AND ");
    Some(match column {
        Some(col) => format!("{col} : ({expr})"),
        None => expr,
    })
}

fn render_fts_snippet(raw: &str) -> String {
    html_escape(raw)
        .replace('\x02', "<mark>")
        .replace('\x03', "</mark>")
}

fn make_snippet(content: &str, query: &str, width: usize) -> String {
    let lower_q = query.to_lowercase();
    let tokens: Vec<String> = TOKEN_RE
        .find_iter(&lower_q)
        .map(|m| m.as_str().to_string())
        .filter(|t| t.len() > 1)
        .collect();
    let lower_c = content.to_lowercase();
    let pos = tokens.iter().find_map(|t| lower_c.find(t.as_str()));

    let chars: Vec<char> = content.chars().collect();
    let snippet = match pos {
        None => chars.iter().take(width).collect::<String>(),
        Some(byte_pos) => {
            let char_pos = content[..byte_pos].chars().count();
            let start = char_pos.saturating_sub(width / 3);
            let slice: String = chars.iter().skip(start).take(width).collect();
            if start > 0 {
                format!("...{slice}")
            } else {
                slice
            }
        }
    };

    let mut out = html_escape(&snippet);
    let mut uniq_tokens: Vec<String> = {
        let mut s = HashSet::new();
        tokens.into_iter().filter(|t| s.insert(t.clone())).collect()
    };
    uniq_tokens.sort_by_key(|t| std::cmp::Reverse(t.len()));
    for t in uniq_tokens {
        let escaped = regex::escape(&html_escape(&t));
        if let Ok(re) = Regex::new(&format!("(?i)({escaped})")) {
            out = re.replace_all(&out, "<mark>$1</mark>").into_owned();
        }
    }
    if chars.len() > width {
        out.push_str("...");
    }
    out
}

#[derive(Debug, Clone)]
struct ChunkHit {
    chunk_id: i64,
    session_id: String,
    snippet: Option<String>,
    bm25: Option<f64>,
    similarity: Option<f32>,
}

fn fuse_lists(lists: &[Vec<ChunkHit>]) -> (HashMap<i64, f64>, HashMap<i64, ChunkHit>) {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    let mut meta: HashMap<i64, ChunkHit> = HashMap::new();
    for ranked in lists {
        for (rank, item) in ranked.iter().enumerate() {
            *scores.entry(item.chunk_id).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
            let hit = meta.entry(item.chunk_id).or_insert_with(|| item.clone());
            hit.bm25 = hit.bm25.or(item.bm25);
            hit.similarity = hit.similarity.or(item.similarity);
        }
    }
    (scores, meta)
}

fn timestamp_value(v: Option<&str>) -> f64 {
    parse_iso(v)
        .map(|dt| dt.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(f64::NEG_INFINITY)
}

fn sort_results(mut results: Vec<Value>, sort: &str) -> Vec<Value> {
    match sort {
        "oldest" => {
            results.sort_by(|a, b| {
                let ka = a
                    .get("updated_at")
                    .or_else(|| a.get("created_at"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("~");
                let kb = b
                    .get("updated_at")
                    .or_else(|| b.get("created_at"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("~");
                ka.cmp(kb)
            });
        }
        "turns" => {
            results.sort_by(|a, b| {
                let ta = a.get("turn_count").and_then(|v| v.as_i64()).unwrap_or(0);
                let tb = b.get("turn_count").and_then(|v| v.as_i64()).unwrap_or(0);
                tb.cmp(&ta)
            });
        }
        "duration" => {
            results.sort_by(|a, b| {
                let da_raw = a.get("duration_seconds").and_then(|v| v.as_f64());
                let db_raw = b.get("duration_seconds").and_then(|v| v.as_f64());
                let key = |r: &Value, raw: Option<f64>| {
                    let is_none = raw.is_none();
                    let neg_dur = -raw.unwrap_or(0.0);
                    let neg_turns = -r.get("turn_count").and_then(|v| v.as_i64()).unwrap_or(0);
                    let ts = r
                        .get("updated_at")
                        .or_else(|| r.get("created_at"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("~")
                        .to_string();
                    let id = r
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    (is_none, neg_dur, neg_turns, ts, id)
                };
                let ka = key(a, da_raw);
                let kb = key(b, db_raw);
                ka.0.cmp(&kb.0)
                    .then_with(|| ka.1.total_cmp(&kb.1))
                    .then_with(|| ka.2.cmp(&kb.2))
                    .then_with(|| ka.3.cmp(&kb.3))
                    .then_with(|| ka.4.cmp(&kb.4))
            });
        }
        "title" => {
            results.sort_by(|a, b| {
                let ta = a
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let tb = b
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                ta.cmp(&tb)
            });
        }
        _ => {}
    }
    results
}

#[inline]
fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

fn retain_relevant<Key>(hits: &mut Vec<(Key, f32)>, meta: &embeddings::EmbedderMeta, query: &str) {
    let floor = if meta.kind == "builtin" {
        (4.0 / (meta.dim as f32).sqrt()).clamp(0.15, 0.95)
    } else if meta.name.starts_with("BAAI/bge-") {
        let mut floor = 0.65_f32;
        if query.split_whitespace().count() == 1 {
            let best = hits
                .iter()
                .map(|hit| hit.1)
                .filter(|score| score.is_finite())
                .fold(0.0, f32::max);
            floor = floor.max(best - 0.03);
        }
        floor
    } else {
        0.30
    };
    hits.retain(|(_, similarity)| similarity.is_finite() && *similarity >= floor);
}

impl SearchService {
    pub fn new(
        cfg: Config,
        db: Db,
        embeddings: Arc<EmbeddingEngine>,
        ingest: Arc<IngestService>,
    ) -> Self {
        Self {
            cfg,
            db,
            embeddings,
            ingest,
            vec_cache: Mutex::new(VectorCache::empty()),
        }
    }

    fn scope_where(
        &self,
        scope: &SessionScope,
        alias: &str,
        id_table: Option<&str>,
    ) -> Result<(String, Vec<rusqlite::types::Value>)> {
        let prefix = if alias.is_empty() {
            String::new()
        } else {
            format!("{alias}.")
        };
        let mut clauses: Vec<String> = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();

        let (vclause, vparams) = visibility::sql_where(&self.cfg, alias, scope.only_hidden);
        clauses.push(vclause);
        params.extend(vparams.into_iter().map(rusqlite::types::Value::Text));

        if let Some(repo) = scope.repo.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(repository_filter(
                &format!("{prefix}repository"),
                repo,
                &mut params,
            ));
        }
        if let Some(src) = scope.source.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(format!("{prefix}source = ?"));
            params.push(rusqlite::types::Value::Text(src.to_string()));
        }
        if let Some(df) = scope.date_from.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(format!(
                "julianday(COALESCE({prefix}updated_at, {prefix}created_at)) >= julianday(?)"
            ));
            params.push(rusqlite::types::Value::Text(df.to_string()));
        }
        if let Some(dt) = scope.date_to.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(parsed) = NaiveDate::parse_from_str(dt, "%Y-%m-%d") {
                if let Some(next_day) = parsed.checked_add_signed(Duration::days(1)) {
                    clauses.push(format!(
                        "julianday(COALESCE({prefix}updated_at, {prefix}created_at)) < julianday(?)"
                    ));
                    params.push(rusqlite::types::Value::Text(
                        next_day.format("%Y-%m-%d").to_string(),
                    ));
                }
            } else {
                clauses.push(format!(
                    "julianday(COALESCE({prefix}updated_at, {prefix}created_at)) < julianday(?) + 1"
                ));
                params.push(rusqlite::types::Value::Text(dt.to_string()));
            }
        }
        let norm_tags = scope.normalized_tags();
        if !norm_tags.is_empty() {
            let ph = vec!["?"; norm_tags.len()].join(",");
            clauses.push(format!(
                "{prefix}id IN (\
                 SELECT scoped_tags.session_id FROM tags scoped_tags \
                 WHERE scoped_tags.tag IN ({ph}) \
                 GROUP BY scoped_tags.session_id \
                 HAVING COUNT(DISTINCT scoped_tags.tag) = ?\
                )"
            ));
            for t in &norm_tags {
                params.push(rusqlite::types::Value::Text(t.clone()));
            }
            params.push(rusqlite::types::Value::Integer(norm_tags.len() as i64));
        }
        if scope.only_ids.is_some() {
            let tbl = id_table.ok_or_else(|| anyhow::anyhow!("ID scope requires a temp table"))?;
            clauses.push(format!("{prefix}id IN (SELECT id FROM {tbl})"));
        }
        Ok((clauses.join(" AND "), params))
    }

    pub fn scoped_session_ids(&self, scope: &SessionScope) -> Result<HashSet<String>> {
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        let mut stmt = conn.prepare(&format!("SELECT s.id FROM sessions s WHERE {where_sql}"))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(rows)
    }

    fn recent_session_ids(&self, scope: &SessionScope, limit: usize) -> Result<HashSet<String>> {
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, mut params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        params.push(rusqlite::types::Value::Integer(limit as i64));
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id FROM sessions s WHERE {where_sql} \
             ORDER BY julianday(COALESCE(s.updated_at, s.created_at)) DESC LIMIT ?"
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(rows)
    }

    pub fn keyword_session_ids(
        &self,
        query: &str,
        scope: &SessionScope,
    ) -> Result<HashSet<String>> {
        let Some(match_expr) = fts_query(query, None) else {
            return Ok(HashSet::new());
        };
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, scope_params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        let mut params = vec![rusqlite::types::Value::Text(match_expr)];
        params.extend(scope_params);
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT search_index.session_id FROM search_index \
             JOIN sessions s ON s.id = search_index.session_id \
             WHERE search_index MATCH ? AND {where_sql}"
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(refs.as_slice(), |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(rows)
    }

    fn keyword_search(
        &self,
        query: &str,
        limit: usize,
        scope: &SessionScope,
        content_only: bool,
        one_per_session: bool,
    ) -> Result<Vec<ChunkHit>> {
        let Some(match_expr) = fts_query(query, if content_only { Some("content") } else { None })
        else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, scope_params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        let mut sql = format!(
            "SELECT search_index.chunk_id, search_index.session_id, \
             snippet(search_index, 0, '\x02', '\x03', '...', 14) AS snip, \
             bm25(search_index) AS score \
             FROM search_index JOIN sessions s ON s.id = search_index.session_id \
             WHERE search_index MATCH ? AND {where_sql} ORDER BY score"
        );
        let mut params = vec![rusqlite::types::Value::Text(match_expr)];
        params.extend(scope_params);
        if !one_per_session {
            sql.push_str(" LIMIT ?");
            params.push(rusqlite::types::Value::Integer(limit as i64));
        }

        let mut stmt = conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt.query(refs.as_slice())?;
        let mut results = Vec::new();
        let mut seen_sessions: HashSet<String> = HashSet::new();
        while let Some(row) = rows.next()? {
            let sid: String = row.get(1)?;
            if one_per_session && !seen_sessions.insert(sid.clone()) {
                continue;
            }
            results.push(ChunkHit {
                chunk_id: row.get(0)?,
                session_id: sid,
                snippet: row.get(2)?,
                bm25: row.get(3)?,
                similarity: None,
            });
            if results.len() >= limit {
                break;
            }
        }
        Ok(results)
    }

    fn refresh_vector_cache(&self, guard: &mut VectorCache) -> Result<bool> {
        let conn = self.db.conn()?;
        let (fp_opt, generation) = embeddings::index_state(&conn)?;
        if fp_opt.is_none() || !self.ingest.semantic_verified() {
            let key = format!("inactive:{generation}");
            if guard.key != key {
                *guard = VectorCache::empty();
                guard.key = key;
            }
            return Ok(false);
        }
        let fp = fp_opt.unwrap();
        let embedder = self.embeddings.embedder();
        let meta = embedder.meta();
        let expected_fp = meta.fingerprint();
        let key = format!("{expected_fp}:{generation}");
        if guard.key == key {
            return Ok(!guard.ids.is_empty());
        }

        let mut ids: Vec<i64> = Vec::new();
        let mut sessions: Vec<String> = Vec::new();
        let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
        let mut matrix: Vec<f32> = Vec::new();

        if fp == expected_fp {
            let mut stmt = conn.prepare(
                "SELECT chunk_id, session_id, vector FROM embeddings \
                 WHERE fingerprint = ? AND model = ? AND dim = ? AND length(vector) = ?",
            )?;
            let mut rows = stmt.query(params![
                expected_fp,
                meta.name,
                meta.dim as i64,
                (meta.dim * 4) as i64
            ])?;
            while let Some(row) = rows.next()? {
                let cid: i64 = row.get(0)?;
                let sid: String = row.get(1)?;
                let blob: Vec<u8> = row.get(2)?;
                let idx = ids.len();
                ids.push(cid);
                by_session.entry(sid.clone()).or_default().push(idx);
                sessions.push(sid);
                for chunk in blob.as_chunks::<4>().0 {
                    matrix.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }
        guard.key = key;
        guard.dim = meta.dim;
        guard.ids = ids;
        guard.sessions = sessions;
        guard.by_session = by_session;
        guard.matrix = matrix;
        Ok(!guard.ids.is_empty())
    }

    fn semantic_search(
        &self,
        query: &str,
        limit: usize,
        allowed_sessions: &HashSet<String>,
    ) -> Result<Vec<ChunkHit>> {
        if allowed_sessions.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let qvecs = self.embeddings.embed_texts(&[query])?;
        let Some(qvec) = qvecs.first() else {
            return Ok(Vec::new());
        };

        let mut guard = self
            .vec_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache lock poisoned"))?;
        if !self.refresh_vector_cache(&mut guard)? || guard.dim != qvec.len() {
            return Ok(Vec::new());
        }

        // Gather eligible row indices via O(allowed) session map instead of scanning all N chunks.
        let mut eligible: Vec<usize> = Vec::new();
        for sid in allowed_sessions {
            if let Some(idxs) = guard.by_session.get(sid) {
                eligible.extend_from_slice(idxs);
            }
        }
        if eligible.is_empty() {
            return Ok(Vec::new());
        }

        let dim = guard.dim;
        let matrix = &guard.matrix;
        let mut scored: Vec<(usize, f32)> = if eligible.len() >= 2048 {
            eligible
                .par_iter()
                .map(|&idx| {
                    let row = &matrix[idx * dim..(idx + 1) * dim];
                    (idx, dot_product(row, qvec))
                })
                .collect()
        } else {
            eligible
                .iter()
                .map(|&idx| {
                    let row = &matrix[idx * dim..(idx + 1) * dim];
                    (idx, dot_product(row, qvec))
                })
                .collect()
        };

        retain_relevant(&mut scored, self.embeddings.embedder().meta(), query);
        let k = limit.min(scored.len());
        let compare = |left: &(usize, f32), right: &(usize, f32)| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| guard.ids[left.0].cmp(&guard.ids[right.0]))
        };
        if k < scored.len() {
            scored.select_nth_unstable_by(k - 1, compare);
            scored.truncate(k);
        }
        scored.sort_by(compare);

        Ok(scored
            .into_iter()
            .map(|(idx, similarity)| ChunkHit {
                chunk_id: guard.ids[idx],
                session_id: guard.sessions[idx].clone(),
                snippet: None,
                bm25: None,
                similarity: Some(similarity),
            })
            .collect())
    }

    pub fn ranked_session_ids(
        &self,
        query: &str,
        mode: &str,
        limit: usize,
        scope: &SessionScope,
    ) -> Result<(Vec<String>, bool)> {
        let exact_phrase = has_quoted_phrase(query);
        let kw_ranked: Vec<String> = if exact_phrase || matches!(mode, "hybrid" | "keyword") {
            self.keyword_session_ranking(&lexical_input(query, mode), scope)?
        } else {
            Vec::new()
        };
        let sem_ranked: Vec<String> = if !exact_phrase && matches!(mode, "hybrid" | "semantic") {
            let allowed = self.scoped_session_ids(scope)?;
            self.semantic_session_ranking(query, &allowed)?
        } else {
            Vec::new()
        };

        let mut scores: HashMap<String, f64> = HashMap::new();
        for list in [kw_ranked, sem_ranked] {
            for (rank, sid) in list.into_iter().enumerate() {
                *scores.entry(sid).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
            }
        }
        let mut ordered: Vec<(String, f64)> = scores.into_iter().collect();
        ordered.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let truncated = ordered.len() > limit;
        let ids = ordered.into_iter().take(limit).map(|(id, _)| id).collect();
        Ok((ids, truncated))
    }

    fn keyword_session_ranking(&self, query: &str, scope: &SessionScope) -> Result<Vec<String>> {
        let Some(match_expr) = fts_query(query, None) else {
            return Ok(Vec::new());
        };
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, scope_params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        let mut params = vec![rusqlite::types::Value::Text(match_expr)];
        params.extend(scope_params);
        let mut stmt = conn.prepare(&format!(
            "SELECT search_index.session_id, bm25(search_index) score \
             FROM search_index JOIN sessions s ON s.id = search_index.session_id \
             WHERE search_index MATCH ? AND {where_sql} ORDER BY score"
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt.query(refs.as_slice())?;
        let mut ranked = Vec::new();
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let sid: String = row.get(0)?;
            if seen.insert(sid.clone()) {
                ranked.push(sid);
            }
        }
        Ok(ranked)
    }

    fn semantic_session_ranking(
        &self,
        query: &str,
        allowed_sessions: &HashSet<String>,
    ) -> Result<Vec<String>> {
        if allowed_sessions.is_empty() {
            return Ok(Vec::new());
        }
        let qvecs = self.embeddings.embed_texts(&[query])?;
        let Some(qvec) = qvecs.first() else {
            return Ok(Vec::new());
        };
        let mut guard = self
            .vec_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache lock poisoned"))?;
        if !self.refresh_vector_cache(&mut guard)? || guard.dim != qvec.len() {
            return Ok(Vec::new());
        }
        let dim = guard.dim;
        let matrix = &guard.matrix;
        let mut best: Vec<(String, f32)> = Vec::new();
        for sid in allowed_sessions {
            if let Some(idxs) = guard.by_session.get(sid) {
                let mut max_sim = f32::NEG_INFINITY;
                for &idx in idxs {
                    let row = &matrix[idx * dim..(idx + 1) * dim];
                    let sim = dot_product(row, qvec);
                    if sim.is_finite() && sim > max_sim {
                        max_sim = sim;
                    }
                }
                best.push((sid.clone(), max_sim));
            }
        }
        retain_relevant(&mut best, self.embeddings.embedder().meta(), query);
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(best.into_iter().map(|(sid, _)| sid).collect())
    }

    pub fn attach_tags(&self, conn: &Connection, rows: &mut [Value]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = rows
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_str()))
            .collect();
        let tbl = TempIdTable::text(conn, ids)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT t.session_id, t.tag FROM tags t JOIN {} scope ON scope.id = t.session_id \
             ORDER BY t.score DESC",
            tbl.name
        ))?;
        let mut by_sid: HashMap<String, Vec<Value>> = HashMap::new();
        let tag_rows =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in tag_rows.flatten() {
            by_sid.entry(row.0).or_default().push(Value::String(row.1));
        }
        for r in rows.iter_mut() {
            if let Some(obj) = r.as_object_mut() {
                let sid = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let tags = by_sid.remove(sid).unwrap_or_default();
                obj.insert("tags".into(), Value::Array(tags));
            }
        }
        Ok(())
    }

    fn load_sessions(&self, ids: &[String], only_hidden: bool) -> Result<HashMap<String, Value>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.db.conn()?;
        let (vclause, vparams) = visibility::sql_where(&self.cfg, "s", only_hidden);
        let tbl = TempIdTable::text(&conn, ids.iter().map(String::as_str))?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.* FROM sessions s JOIN {} scope ON scope.id = s.id WHERE {vclause}",
            tbl.name
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            vparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let mut rows: Vec<Value> = stmt
            .query_map(refs.as_slice(), |r| Ok(Value::Object(row_to_json_map(r)?)))?
            .filter_map(Result::ok)
            .collect();
        self.attach_tags(&conn, &mut rows)?;
        let mut out = HashMap::with_capacity(rows.len());
        for r in rows {
            if let Some(id) = r.get("id").and_then(|v| v.as_str()).map(String::from) {
                out.insert(id, r);
            }
        }
        Ok(out)
    }

    fn load_chunks(&self, ids: &[i64]) -> Result<HashMap<i64, Value>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.db.conn()?;
        let tbl = TempIdTable::integers(&conn, ids.iter().copied())?;
        let mut stmt = conn.prepare(&format!(
            "SELECT c.id, c.session_id, c.turn_index, c.source_type, c.content, t.timestamp \
             FROM chunks c JOIN {} scope ON scope.id = c.id \
             LEFT JOIN turns t ON t.session_id = c.session_id AND t.turn_index = c.turn_index",
            tbl.name
        ))?;
        let mut out = HashMap::new();
        let rows = stmt.query_map([], |r| {
            let id: i64 = r.get(0)?;
            Ok((id, Value::Object(row_to_json_map(r)?)))
        })?;
        for row in rows.flatten() {
            out.insert(row.0, row.1);
        }
        Ok(out)
    }

    pub fn browse(&self, scope: &SessionScope, sort: &str, limit: usize) -> Result<Vec<Value>> {
        let order = match sort {
            "oldest" => {
                "COALESCE(s.updated_at, s.created_at) IS NULL, COALESCE(s.updated_at, s.created_at) ASC"
            }
            "turns" => "s.turn_count DESC",
            "duration" => {
                "s.duration_seconds IS NULL ASC, s.duration_seconds DESC, s.turn_count DESC, \
                 COALESCE(s.updated_at, s.created_at) ASC, s.id ASC"
            }
            "title" => "s.title COLLATE NOCASE ASC",
            _ => "COALESCE(s.updated_at, s.created_at) DESC",
        };
        let conn = self.db.conn()?;
        let id_tbl = match &scope.only_ids {
            Some(ids) => Some(TempIdTable::text(&conn, ids.iter().map(String::as_str))?),
            None => None,
        };
        let (where_sql, mut params) =
            self.scope_where(scope, "s", id_tbl.as_ref().map(|t| t.name.as_str()))?;
        params.push(rusqlite::types::Value::Integer(limit as i64));
        let mut stmt = conn.prepare(&format!(
            "SELECT s.* FROM sessions s WHERE {where_sql} ORDER BY {order} LIMIT ?"
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let mut rows: Vec<Value> = stmt
            .query_map(refs.as_slice(), |r| Ok(Value::Object(row_to_json_map(r)?)))?
            .filter_map(Result::ok)
            .collect();
        self.attach_tags(&conn, &mut rows)?;
        for r in &mut rows {
            if let Some(obj) = r.as_object_mut() {
                obj.insert("score".into(), Value::Null);
                let summary: String = obj
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(240)
                    .collect();
                obj.insert("snippet".into(), Value::String(html_escape(&summary)));
            }
        }
        Ok(rows)
    }

    pub fn search(
        &self,
        query: &str,
        mode: &str,
        scope: &SessionScope,
        sort: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let q = query.trim();
        if q.is_empty() {
            return self.browse(scope, sort, limit);
        }
        let exact_phrase = has_quoted_phrase(q);
        let kw = if exact_phrase || matches!(mode, "hybrid" | "keyword") {
            self.keyword_search(
                &lexical_input(q, mode),
                if exact_phrase { limit } else { limit * 6 },
                scope,
                false,
                exact_phrase,
            )?
        } else {
            Vec::new()
        };
        let sem = if !exact_phrase && matches!(mode, "hybrid" | "semantic") {
            let allowed = self.scoped_session_ids(scope)?;
            self.semantic_search(q, limit * 6, &allowed)?
        } else {
            Vec::new()
        };

        let (fused, meta) = fuse_lists(&[kw, sem]);
        let mut by_session: HashMap<String, (f64, i64)> = HashMap::new();
        for (cid, score) in fused {
            let sid = &meta[&cid].session_id;
            let replace = by_session
                .get(sid)
                .is_none_or(|(prev_score, _)| score > *prev_score);
            if replace {
                by_session.insert(sid.clone(), (score, cid));
            }
        }
        let mut ordered: Vec<(String, f64, i64)> = by_session
            .into_iter()
            .map(|(sid, (sc, cid))| (sid, sc, cid))
            .collect();
        ordered.sort_by(|a, b| b.1.total_cmp(&a.1));
        ordered.truncate(limit);
        if ordered.is_empty() {
            return Ok(Vec::new());
        }

        let sids: Vec<String> = ordered.iter().map(|(sid, _, _)| sid.clone()).collect();
        let cids: Vec<i64> = ordered.iter().map(|(_, _, cid)| *cid).collect();
        let sessions = self.load_sessions(&sids, scope.only_hidden)?;
        let chunks = self.load_chunks(&cids)?;

        let max_score = ordered[0].1.max(1e-9);
        let mut results = Vec::with_capacity(ordered.len());
        for (sid, score, cid) in ordered {
            let Some(mut s_val) = sessions.get(&sid).cloned() else {
                continue;
            };
            let chunk = chunks.get(&cid);
            let snippet = match meta.get(&cid).and_then(|h| h.snippet.as_deref()) {
                Some(raw) => render_fts_snippet(raw),
                None => {
                    let content = chunk
                        .and_then(|c| c.get("content"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    make_snippet(content, q, 240)
                }
            };
            let source_type = chunk
                .and_then(|c| c.get("source_type"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let turn_index = if source_type.as_deref() == Some("turn") {
                chunk
                    .and_then(|c| c.get("turn_index"))
                    .and_then(|v| v.as_i64())
            } else {
                None
            };
            let norm_score = ((score / max_score) * 10_000.0).round() / 10_000.0;
            if let Some(obj) = s_val.as_object_mut() {
                obj.insert("score".into(), json!(norm_score));
                obj.insert("score_kind".into(), json!("relative_rank"));
                obj.insert("keyword_bm25".into(), json!(meta[&cid].bm25));
                obj.insert("semantic_similarity".into(), json!(meta[&cid].similarity));
                obj.insert("snippet".into(), Value::String(snippet));
                obj.insert(
                    "match".into(),
                    json!({
                        "turn_index": turn_index,
                        "source_type": source_type,
                        "query": q,
                    }),
                );
            }
            results.push(s_val);
        }
        Ok(sort_results(results, sort))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_passages(
        &self,
        query: &str,
        limit: usize,
        per_session_cap: usize,
        scope: &SessionScope,
        recency: &str,
        recent_session_limit: usize,
        mode: &str,
    ) -> Result<Vec<Value>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let candidate_limit = limit * 6;
        let exact_phrase = has_quoted_phrase(q);
        let lexical = lexical_input(q, mode);
        let kw = if exact_phrase || matches!(mode, "hybrid" | "keyword") {
            self.keyword_search(&lexical, candidate_limit, scope, true, false)?
        } else {
            Vec::new()
        };
        let sem = if !exact_phrase && matches!(mode, "hybrid" | "semantic") {
            let allowed = self.scoped_session_ids(scope)?;
            self.semantic_search(q, candidate_limit, &allowed)?
        } else {
            Vec::new()
        };

        let mut recent: Vec<ChunkHit> = Vec::new();
        if matches!(recency, "boost" | "latest") {
            let recent_ids = self.recent_session_ids(scope, recent_session_limit)?;
            let mut recent_scope = scope.clone();
            recent_scope.only_ids = Some(recent_ids);
            let rkw = if exact_phrase || matches!(mode, "hybrid" | "keyword") {
                self.keyword_search(&lexical, candidate_limit, &recent_scope, true, false)?
            } else {
                Vec::new()
            };
            let rsem = if !exact_phrase && matches!(mode, "hybrid" | "semantic") {
                let allowed = self.scoped_session_ids(&recent_scope)?;
                self.semantic_search(q, candidate_limit, &allowed)?
            } else {
                Vec::new()
            };
            let (rscores, rmeta) = fuse_lists(&[rkw, rsem]);
            let mut rord: Vec<(i64, f64)> = rscores.into_iter().collect();
            rord.sort_by(|a, b| b.1.total_cmp(&a.1));
            recent = rord
                .into_iter()
                .filter_map(|(cid, _)| rmeta.get(&cid).cloned())
                .collect();
        }

        let (fused, meta) = fuse_lists(&[kw, sem, recent]);
        if fused.is_empty() {
            return Ok(Vec::new());
        }
        let mut ordered: Vec<(i64, f64)> = fused.into_iter().collect();
        ordered.sort_by(|a, b| b.1.total_cmp(&a.1));

        let cids: Vec<i64> = ordered.iter().map(|(cid, _)| *cid).collect();
        let chunks = self.load_chunks(&cids)?;
        let sids: Vec<String> = {
            let set: HashSet<String> = chunks
                .values()
                .filter_map(|c| {
                    c.get("session_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .collect();
            set.into_iter().collect()
        };
        let sessions = self.load_sessions(&sids, false)?;

        if recency == "latest" {
            ordered.sort_by(|a, b| {
                let ts_for = |cid: i64| -> f64 {
                    let sid = chunks
                        .get(&cid)
                        .and_then(|c| c.get("session_id"))
                        .and_then(|v| v.as_str());
                    let s = sid.and_then(|id| sessions.get(id));
                    let ts = s.and_then(|sv| {
                        sv.get("updated_at")
                            .or_else(|| sv.get("created_at"))
                            .and_then(|v| v.as_str())
                    });
                    timestamp_value(ts)
                };
                ts_for(b.0)
                    .total_cmp(&ts_for(a.0))
                    .then_with(|| b.1.total_cmp(&a.1))
            });
        }

        let mut picked: Vec<(i64, f64)> = Vec::new();
        let mut per_session: HashMap<String, usize> = HashMap::new();
        for (cid, score) in ordered {
            let Some(cm) = chunks.get(&cid) else {
                continue;
            };
            let Some(sid) = cm.get("session_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if let Some(ref only) = scope.only_ids
                && !only.contains(sid)
            {
                continue;
            }
            let cnt = per_session.entry(sid.to_string()).or_insert(0);
            if *cnt >= per_session_cap {
                continue;
            }
            *cnt += 1;
            picked.push((cid, score));
            if picked.len() >= limit {
                break;
            }
        }
        if picked.is_empty() {
            return Ok(Vec::new());
        }

        let max_score = picked.iter().map(|item| item.1).fold(1e-9, f64::max);
        let mut passages = Vec::with_capacity(picked.len());
        for (cid, score) in picked {
            let cm = &chunks[&cid];
            let sid = cm.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let Some(s) = sessions.get(sid) else {
                continue;
            };
            let updated_at = s
                .get("updated_at")
                .or_else(|| s.get("created_at"))
                .cloned()
                .unwrap_or(Value::Null);
            let ts = cm
                .get("timestamp")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| updated_at.clone());
            passages.push(json!({
                "chunk_id": cid,
                "session_id": sid,
                "turn_index": cm.get("turn_index").cloned().unwrap_or(Value::Null),
                "source_type": cm.get("source_type").cloned().unwrap_or(Value::Null),
                "timestamp": ts,
                "content": cm.get("content").cloned().unwrap_or(Value::String(String::new())),
                "score": ((score / max_score) * 10_000.0).round() / 10_000.0,
                "score_kind": "relative_rank",
                "keyword_bm25": meta[&cid].bm25,
                "semantic_similarity": meta[&cid].similarity,
                "title": s.get("title").cloned().unwrap_or(Value::Null),
                "summary": s.get("summary").cloned().unwrap_or(Value::Null),
                "source": s.get("source").cloned().unwrap_or(Value::Null),
                "repository": s.get("repository").cloned().unwrap_or(Value::Null),
                "updated_at": updated_at,
            }));
        }
        Ok(passages)
    }

    pub fn facets(&self) -> Result<Value> {
        let (vclause, vparams) = visibility::sql_where(&self.cfg, "", false);
        let (sclause, sparams) = visibility::sql_where(&self.cfg, "s", false);
        let conn = self.db.conn()?;
        let vrefs: Vec<&dyn rusqlite::ToSql> =
            vparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let srefs: Vec<&dyn rusqlite::ToSql> =
            sparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

        let repos: Vec<Value> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT repository, COUNT(*) n FROM sessions \
                 WHERE repository IS NOT NULL AND {vclause} \
                 GROUP BY repository ORDER BY n DESC"
            ))?;
            stmt.query_map(vrefs.as_slice(), |r| {
                Ok(json!({"name": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?}))
            })?
            .filter_map(Result::ok)
            .collect()
        };
        let tags: Vec<Value> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT t.tag, COUNT(*) n FROM tags t \
                 JOIN sessions s ON s.id = t.session_id AND {sclause} \
                 GROUP BY t.tag ORDER BY n DESC LIMIT 40"
            ))?;
            stmt.query_map(srefs.as_slice(), |r| {
                Ok(json!({"tag": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?}))
            })?
            .filter_map(Result::ok)
            .collect()
        };
        let sources: Vec<Value> = {
            let mut stmt = conn.prepare(&format!(
                "SELECT source, COUNT(*) n FROM sessions WHERE {vclause} GROUP BY source"
            ))?;
            stmt.query_map(vrefs.as_slice(), |r| {
                Ok(json!({"source": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?}))
            })?
            .filter_map(Result::ok)
            .collect()
        };
        let (date_min, date_max): (Option<String>, Option<String>) = conn.query_row(
            &format!(
                "SELECT MIN(COALESCE(created_at, updated_at)), MAX(COALESCE(updated_at, created_at)) \
                 FROM sessions WHERE {vclause}"
            ),
            vrefs.as_slice(),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        Ok(json!({
            "repositories": repos,
            "tags": tags,
            "sources": sources,
            "date_min": date_min,
            "date_max": date_max,
        }))
    }

    fn session_turns_conn(
        conn: &Connection,
        session_id: &str,
        offset: usize,
        limit: Option<usize>,
        defer_above: Option<usize>,
    ) -> Result<Vec<Value>> {
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
        let fields = match defer_above {
            None => "user_message, assistant_response, thinking".to_string(),
            Some(cap) => {
                let len_expr = "length(CAST(COALESCE(user_message, '') AS BLOB)) + \
                                length(CAST(COALESCE(assistant_response, '') AS BLOB)) + \
                                length(CAST(COALESCE(thinking, '') AS BLOB))";
                params_vec.push(rusqlite::types::Value::Integer(cap as i64));
                params_vec.push(rusqlite::types::Value::Integer(cap as i64));
                params_vec.push(rusqlite::types::Value::Integer(cap as i64));
                format!(
                    "CASE WHEN {len_expr} <= ? THEN user_message END AS user_message, \
                     CASE WHEN {len_expr} <= ? THEN assistant_response END AS assistant_response, \
                     CASE WHEN {len_expr} <= ? THEN thinking END AS thinking, \
                     {len_expr} AS content_chars"
                )
            }
        };
        params_vec.push(rusqlite::types::Value::Text(session_id.to_string()));
        let mut sql = format!(
            "SELECT turn_index, {fields}, tools, timestamp FROM turns \
             WHERE session_id = ? ORDER BY turn_index"
        );
        if let Some(lim) = limit {
            sql.push_str(" LIMIT ? OFFSET ?");
            params_vec.push(rusqlite::types::Value::Integer(lim as i64));
            params_vec.push(rusqlite::types::Value::Integer(offset as i64));
        }
        let mut stmt = conn.prepare(&sql)?;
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

    pub fn get_session_turns(
        &self,
        session_id: &str,
        offset: usize,
        limit: Option<usize>,
        defer_above: Option<usize>,
    ) -> Result<Vec<Value>> {
        let conn = self.db.conn()?;
        Self::session_turns_conn(&conn, session_id, offset, limit, defer_above)
    }

    pub fn get_session_turn(&self, session_id: &str, turn_index: i64) -> Result<Option<Value>> {
        let conn = self.db.conn()?;
        let row = conn
            .query_row(
                "SELECT turn_index, user_message, assistant_response, thinking, tools, timestamp \
                 FROM turns WHERE session_id = ? AND turn_index = ?",
                params![session_id, turn_index],
                |r| Ok(Value::Object(row_to_json_map(r)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_session_turn_preview(
        &self,
        session_id: &str,
        turn_index: i64,
        query: &str,
    ) -> Result<Option<Value>> {
        let conn = self.db.conn()?;
        let mut hint = String::new();
        let mut match_offset: i64 = 0;
        if let Some(match_expr) = fts_query(query, Some("content")) {
            let chunk: Option<(String, String)> = conn
                .query_row(
                    "SELECT c.content, highlight(search_index, 0, '\x02', '\x03') AS highlighted \
                     FROM search_index \
                     JOIN chunks c ON c.id = search_index.chunk_id AND c.session_id = search_index.session_id \
                     WHERE search_index MATCH ? AND c.session_id = ? AND c.turn_index = ? \
                     AND c.source_type = 'turn' ORDER BY bm25(search_index) LIMIT 1",
                    params![match_expr, session_id, turn_index],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((content, highlighted)) = chunk {
                hint = ROLE_PREFIX_RE.replace(&content, "").into_owned();
                let prefix_len = content.chars().count().saturating_sub(hint.chars().count());
                if let Some(byte_pos) = highlighted.find('\x02') {
                    let char_pos = highlighted[..byte_pos].chars().count();
                    match_offset = char_pos.saturating_sub(prefix_len) as i64;
                }
            }
        }

        let fields = ["user_message", "assistant_response", "thinking"];
        let excerpts = fields
            .iter()
            .map(|f| {
                format!(
                    "CASE WHEN length({f}) <= 16000 THEN {f} ELSE \
                     substr({f}, max(1, instr({f}, ?) + CASE WHEN instr({f}, ?) > 0 THEN ? ELSE 0 END - 240), 16000) \
                     END AS {f}"
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let lengths = fields
            .iter()
            .map(|f| format!("length(CAST(COALESCE({f}, '') AS BLOB))"))
            .collect::<Vec<_>>()
            .join(" + ");
        let truncated = fields
            .iter()
            .map(|f| format!("length(COALESCE({f}, '')) > 16000"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!(
            "SELECT turn_index, tools, timestamp, {excerpts}, \
             {lengths} AS content_chars, ({truncated}) AS preview \
             FROM turns WHERE session_id = ? AND turn_index = ?"
        );
        let row = conn
            .query_row(
                &sql,
                params![
                    hint,
                    hint,
                    match_offset,
                    hint,
                    hint,
                    match_offset,
                    hint,
                    hint,
                    match_offset,
                    session_id,
                    turn_index
                ],
                |r| Ok(Value::Object(row_to_json_map(r)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn session_matches(
        &self,
        session_id: &str,
        query: &str,
        mut offset: usize,
        limit: usize,
        turn_index: Option<i64>,
    ) -> Result<Value> {
        let Some(match_expr) = fts_query(query, Some("content")) else {
            return Ok(json!({
                "query": query,
                "turn_indices": [],
                "total": 0,
                "offset": offset,
                "limit": limit,
                "has_more": false,
                "target_position": 0,
            }));
        };
        let where_clause = "FROM search_index JOIN chunks c ON c.id = search_index.chunk_id \
                            AND c.session_id = search_index.session_id \
                            WHERE search_index MATCH ? AND c.session_id = ? \
                            AND c.source_type = 'turn' AND c.turn_index IS NOT NULL";
        let conn = self.db.conn()?;
        let total: usize = conn.query_row(
            &format!("SELECT COUNT(DISTINCT c.turn_index) {where_clause}"),
            params![match_expr, session_id],
            |r| r.get::<_, i64>(0),
        )? as usize;

        let mut target_position = 0usize;
        if let Some(ti) = turn_index
            && total > 0
        {
            let before: usize = conn.query_row(
                &format!("SELECT COUNT(DISTINCT c.turn_index) {where_clause} AND c.turn_index < ?"),
                params![match_expr, session_id, ti],
                |r| r.get::<_, i64>(0),
            )? as usize;
            offset = (before.min(total - 1) / limit) * limit;
            target_position = before;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT c.turn_index {where_clause} ORDER BY c.turn_index LIMIT ? OFFSET ?"
        ))?;
        let indices: Vec<i64> = stmt
            .query_map(
                params![match_expr, session_id, limit as i64, offset as i64],
                |r| r.get(0),
            )?
            .filter_map(Result::ok)
            .collect();
        let has_more = offset + indices.len() < total;
        Ok(json!({
            "query": query,
            "turn_indices": indices,
            "total": total,
            "offset": offset,
            "limit": limit,
            "has_more": has_more,
            "target_position": target_position,
        }))
    }

    pub fn get_session_files(
        &self,
        session_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT file_path, tool_name, turn_index FROM session_files \
             WHERE session_id = ? ORDER BY turn_index, file_path LIMIT ? OFFSET ?",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64, offset as i64], |r| {
                Ok(Value::Object(row_to_json_map(r)?))
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn get_session_refs(
        &self,
        session_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT ref_type, ref_value, turn_index FROM session_refs \
             WHERE session_id = ? AND ref_type = 'url' ORDER BY turn_index, ref_value LIMIT ? OFFSET ?",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64, offset as i64], |r| {
                Ok(Value::Object(row_to_json_map(r)?))
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn get_session_attachments(
        &self,
        session_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, filename, stored_path, mime, size_bytes, NULL AS content, \
             storage_kind, sha256, capture_version FROM documents \
             WHERE session_id = ? AND kind = 'attachment' ORDER BY filename, id LIMIT ? OFFSET ?",
        )?;
        let rows = stmt
            .query_map(params![session_id, limit as i64, offset as i64], |r| {
                Ok(Value::Object(row_to_json_map(r)?))
            })?
            .filter_map(Result::ok)
            .collect();
        Ok(rows)
    }

    pub fn get_session(
        &self,
        session_id: &str,
        turns_offset: usize,
        turns_limit: Option<usize>,
        defer_turns_above: Option<usize>,
        defer_document_above: Option<usize>,
    ) -> Result<Option<Value>> {
        let conn = self.db.conn()?;
        let Some(mut session_map) = conn
            .query_row(
                "SELECT * FROM sessions WHERE id = ?",
                params![session_id],
                row_to_json_map,
            )
            .optional()?
        else {
            return Ok(None);
        };

        let turns = Self::session_turns_conn(
            &conn,
            session_id,
            turns_offset,
            turns_limit,
            defer_turns_above,
        )?;

        let files: Vec<Value> = {
            let mut stmt = conn.prepare(
                "SELECT file_path, tool_name, turn_index FROM session_files \
                 WHERE session_id = ? ORDER BY turn_index, file_path LIMIT ?",
            )?;
            stmt.query_map(
                params![session_id, self.cfg.detail_file_limit as i64],
                |r| Ok(Value::Object(row_to_json_map(r)?)),
            )?
            .filter_map(Result::ok)
            .collect()
        };
        let refs: Vec<Value> = {
            let mut stmt = conn.prepare(
                "SELECT ref_type, ref_value, turn_index FROM session_refs \
                 WHERE session_id = ? AND ref_type = 'url' ORDER BY turn_index, ref_value LIMIT ?",
            )?;
            stmt.query_map(
                params![session_id, self.cfg.detail_link_limit as i64],
                |r| Ok(Value::Object(row_to_json_map(r)?)),
            )?
            .filter_map(Result::ok)
            .collect()
        };
        let (tags, manual_tags) = {
            let mut stmt = conn.prepare(
                "SELECT tag, manual FROM tags WHERE session_id = ? ORDER BY manual DESC, score DESC",
            )?;
            let mut t = Vec::new();
            let mut mt = Vec::new();
            for row in stmt
                .query_map(params![session_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?
                .flatten()
            {
                t.push(Value::String(row.0.clone()));
                if row.1 != 0 {
                    mt.push(Value::String(row.0));
                }
            }
            (t, mt)
        };
        let doc: Option<Value> = match defer_document_above {
            None => conn
                .query_row(
                    "SELECT kind, filename, mime, size_bytes, content, \
                     length(CAST(COALESCE(content, '') AS BLOB)) AS content_chars \
                     FROM documents WHERE session_id = ? AND kind != 'attachment'",
                    params![session_id],
                    |r| Ok(Value::Object(row_to_json_map(r)?)),
                )
                .optional()?,
            Some(cap) => conn
                .query_row(
                    "SELECT kind, filename, mime, size_bytes, \
                     CASE WHEN length(CAST(COALESCE(content, '') AS BLOB)) <= ? THEN content END AS content, \
                     length(CAST(COALESCE(content, '') AS BLOB)) AS content_chars \
                     FROM documents WHERE session_id = ? AND kind != 'attachment'",
                    params![cap as i64, session_id],
                    |r| Ok(Value::Object(row_to_json_map(r)?)),
                )
                .optional()?,
        };
        let attachments: Vec<Value> = {
            let mut stmt = conn.prepare(
                "SELECT id, filename, stored_path, mime, size_bytes, NULL AS content, \
                 storage_kind, sha256, capture_version FROM documents \
                 WHERE session_id = ? AND kind = 'attachment' ORDER BY filename, id LIMIT ?",
            )?;
            stmt.query_map(
                params![session_id, self.cfg.detail_attachment_limit as i64],
                |r| Ok(Value::Object(row_to_json_map(r)?)),
            )?
            .filter_map(Result::ok)
            .collect()
        };
        let (files_total, refs_total, attachments_total): (i64, i64, i64) = conn.query_row(
            "SELECT \
             (SELECT COUNT(*) FROM session_files WHERE session_id = ?), \
             (SELECT COUNT(*) FROM session_refs WHERE session_id = ? AND ref_type = 'url'), \
             (SELECT COUNT(*) FROM documents WHERE session_id = ? AND kind = 'attachment')",
            params![session_id, session_id, session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;

        session_map.insert("turns".into(), Value::Array(turns));
        session_map.insert("files".into(), Value::Array(files));
        session_map.insert("refs".into(), Value::Array(refs));
        session_map.insert("tags".into(), Value::Array(tags));
        session_map.insert("manual_tags".into(), Value::Array(manual_tags));
        session_map.insert("document".into(), doc.unwrap_or(Value::Null));
        session_map.insert("attachments".into(), Value::Array(attachments));
        session_map.insert("files_total".into(), json!(files_total));
        session_map.insert("refs_total".into(), json!(refs_total));
        session_map.insert("attachments_total".into(), json!(attachments_total));

        Ok(Some(Value::Object(session_map)))
    }

    pub fn related_sessions(&self, session_id: &str, limit: usize) -> Result<Vec<Value>> {
        let mut guard = self
            .vec_cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache lock poisoned"))?;
        if !self.refresh_vector_cache(&mut guard)? {
            return Ok(Vec::new());
        }
        let Some(own_idxs) = guard.by_session.get(session_id) else {
            return Ok(Vec::new());
        };
        if own_idxs.is_empty() {
            return Ok(Vec::new());
        }
        let dim = guard.dim;
        let mut qvec = vec![0.0f32; dim];
        for &idx in own_idxs {
            let row = &guard.matrix[idx * dim..(idx + 1) * dim];
            for (q, &r) in qvec.iter_mut().zip(row.iter()) {
                *q += r;
            }
        }
        let norm = qvec
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt() as f32;
        if norm == 0.0 {
            return Ok(Vec::new());
        }
        for q in &mut qvec {
            *q /= norm;
        }

        let mut best: HashMap<String, f32> = HashMap::new();
        for (sid, idxs) in &guard.by_session {
            if sid == session_id {
                continue;
            }
            let mut max_sim = f32::NEG_INFINITY;
            for &idx in idxs {
                let row = &guard.matrix[idx * dim..(idx + 1) * dim];
                let sim = dot_product(row, &qvec);
                if sim > max_sim {
                    max_sim = sim;
                }
            }
            if max_sim > f32::NEG_INFINITY {
                best.insert(sid.clone(), max_sim);
            }
        }
        drop(guard);

        if best.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.db.conn()?;
        let visible_ids =
            visibility::filter_visible(&conn, &self.cfg, best.keys().map(String::as_str))?;
        let mut ranked: Vec<(String, f32)> = best
            .into_iter()
            .filter(|(sid, _)| visible_ids.contains(sid))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        ranked.truncate(limit);
        if ranked.is_empty() {
            return Ok(Vec::new());
        }

        let order_ids: Vec<&str> = ranked.iter().map(|(sid, _)| sid.as_str()).collect();
        let (vclause, vparams) = visibility::sql_where(&self.cfg, "", false);
        let tbl = TempIdTable::text(&conn, order_ids)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, title, source, repository, created_at, updated_at \
             FROM sessions WHERE id IN (SELECT id FROM {}) AND {vclause}",
            tbl.name
        ))?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            vparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let mut rows: HashMap<String, Value> = HashMap::new();
        for r in stmt
            .query_map(refs.as_slice(), |r| {
                let id: String = r.get(0)?;
                Ok((id, Value::Object(row_to_json_map(r)?)))
            })?
            .flatten()
        {
            rows.insert(r.0, r.1);
        }

        let mut out = Vec::new();
        for (sid, score) in ranked {
            let Some(r) = rows.get(&sid) else {
                continue;
            };
            let updated_at = r
                .get("updated_at")
                .filter(|v| !v.is_null())
                .or_else(|| r.get("created_at"))
                .cloned()
                .unwrap_or(Value::Null);
            out.push(json!({
                "id": sid,
                "title": r.get("title").cloned().unwrap_or(Value::Null),
                "source": r.get("source").cloned().unwrap_or(Value::Null),
                "repository": r.get("repository").cloned().unwrap_or(Value::Null),
                "updated_at": updated_at,
                "score": ((score as f64) * 1000.0).round() / 1000.0,
            }));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_filler_words_are_not_independent_matches() {
        assert_eq!(
            lexical_input("How, to refresh an expired login?", "hybrid"),
            "refresh expired login"
        );
        assert_eq!(lexical_input("show me IT US", "hybrid"), "it us");
        for query in ["the", "\"how to\" refresh"] {
            assert_eq!(lexical_input(query, "hybrid"), query);
        }
        assert_eq!(lexical_input("how to refresh", "keyword"), "how to refresh");
    }

    #[test]
    fn bge_rejects_weak_neighbors_without_losing_paraphrases() {
        let model = embeddings::EmbedderMeta {
            name: "BAAI/bge-small-en-v1.5".into(),
            dim: 384,
            kind: "transformer",
            backend: "fastembed",
        };
        let mut absent = vec![(1, 0.638), (2, f32::NAN), (3, f32::INFINITY)];
        retain_relevant(&mut absent, &model, "zymovoltquadrant");
        assert!(absent.is_empty());

        let mut identifier = vec![(1, 0.784), (2, 0.746), (3, 0.588)];
        retain_relevant(&mut identifier, &model, "clockskewguard");
        assert_eq!(identifier, [(1, 0.784)]);

        let mut question = vec![(1, 0.687), (2, 0.638)];
        retain_relevant(&mut question, &model, "how to refresh an expired login");
        assert_eq!(question, [(1, 0.687)]);
    }
}
