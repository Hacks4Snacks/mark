use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::attachments;
use crate::config::Config;
use crate::db::{Db, get_meta_conn, set_meta_conn};
use crate::embeddings::{self, EmbeddingEngine};
use crate::persist;
use crate::sources::{self, IngestCounts, ProgressCb};

const EMBED_ERROR_KEY: &str = "embed_error";
const WATCHED_IMPORT_VERSION: &str = "3";

#[derive(Debug, Clone)]
pub struct FingerprintSnapshot {
    pub value: String,
    pub errors: HashMap<String, String>,
}

pub struct IngestService {
    cfg: Config,
    db: Db,
    embeddings: Arc<EmbeddingEngine>,
    ingest_gate: Mutex<()>,
    semantic_verified: AtomicBool,
    /// Highest chunk id covered by the last complete embedding pass in this process.
    embedded_through: AtomicI64,
}

impl IngestService {
    pub fn new(cfg: Config, db: Db, embeddings: Arc<EmbeddingEngine>) -> Self {
        Self {
            cfg,
            db,
            embeddings,
            ingest_gate: Mutex::new(()),
            semantic_verified: AtomicBool::new(false),
            embedded_through: AtomicI64::new(0),
        }
    }

    pub fn mark_semantic_unverified(&self) {
        self.semantic_verified.store(false, Ordering::SeqCst);
    }

    pub fn semantic_verified(&self) -> bool {
        self.semantic_verified.load(Ordering::SeqCst)
    }

    pub fn exclusive_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.ingest_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("ingest gate lock poisoned"))
    }

    pub fn sources_fingerprint_snapshot(&self) -> FingerprintSnapshot {
        let mut parts: Vec<String> = Vec::new();
        let mut errors: HashMap<String, String> = HashMap::new();
        for s in sources::watched_sources() {
            let scfg = self.cfg.resolve_source_config(s.default_config(&self.cfg));
            if !scfg.enabled {
                continue;
            }
            match s.fingerprint(&self.cfg, &scfg) {
                Ok(fp) => parts.push(format!("{}={fp}", s.key())),
                Err(exc) => {
                    errors.insert(s.key().to_string(), exc.to_string());
                    parts.push(format!("{}=!error", s.key()));
                }
            }
        }
        FingerprintSnapshot {
            value: parts.join("|"),
            errors,
        }
    }

    pub fn semantic_repair_needed(&self) -> Result<bool> {
        let conn = self.db.conn()?;
        let has_chunk: Option<i64> = conn
            .query_row("SELECT 1 FROM chunks LIMIT 1", [], |r| r.get(0))
            .optional()?;
        Ok(has_chunk.is_some())
    }

    pub fn semantic_status(&self, include_coverage: bool) -> Result<Value> {
        let conn = self.db.conn()?;
        let (fingerprint, generation) = embeddings::index_state(&conn)?;
        let target = embeddings::target_fingerprint(&conn)?;
        let model_name = get_meta_conn(&conn, "embed_model")?.unwrap_or_default();
        let pending_flag = get_meta_conn(&conn, "embed_pending")?;
        let error = get_meta_conn(&conn, EMBED_ERROR_KEY)?
            .filter(|s| !s.is_empty())
            .or_else(|| self.embeddings.init_error().map(String::from));
        let has_chunks = conn
            .query_row("SELECT 1 FROM chunks LIMIT 1", [], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some();
        let coverage = if include_coverage {
            Some(embeddings::index_coverage(
                &conn,
                &self.cfg,
                target.as_deref().or(fingerprint.as_deref()),
            )?)
        } else {
            None
        };

        let local_identity = self.embeddings.loaded_fingerprint();
        let locally_compatible = self.semantic_verified() && local_identity == fingerprint;
        let active = locally_compatible
            && fingerprint.is_some()
            && !model_name.is_empty()
            && target.is_none();
        let pending = target.is_some()
            || pending_flag.as_deref() == Some("1")
            || (has_chunks && !locally_compatible);

        let mut status = json!({
            "active": active,
            "model": model_name,
            "fingerprint": fingerprint,
            "target_fingerprint": target,
            "generation": generation,
            "pending": pending,
            "error": error,
        });
        if let Some(cov) = coverage {
            let map = status.as_object_mut().unwrap();
            map.insert("coverage".into(), cov);
            map.insert("configured_model".into(), json!(self.cfg.embed_model));
            map.insert(
                "per_session_cap".into(),
                json!(self.cfg.max_embed_chunks_per_session),
            );
        }
        Ok(status)
    }

    fn embed_pending_locked(&self, progress: Option<ProgressCb<'_>>) -> Result<usize> {
        let embedder = self.embeddings.embedder();
        let meta = embedder.meta();
        let fp = meta.fingerprint();
        let batch_size = self.cfg.embed_batch_size;
        if batch_size < 1 {
            bail!("embedding batch size must be positive");
        }
        let _wlock = self.embeddings.lock_writer()?;
        let mut conn = self.db.conn()?;

        let reset = {
            let tx = conn.transaction()?;
            set_meta_conn(&tx, "embed_pending", "1")?;
            let reset = embeddings::prepare_index(&tx, meta)?;
            tx.commit()?;
            reset
        };

        // Rewriting a session gives its chunks new AUTOINCREMENT ids, so newer ids mark changed sessions.
        let since = if reset || !self.semantic_verified() {
            0
        } else {
            self.embedded_through.load(Ordering::SeqCst)
        };
        let scope = if since > 0 {
            format!("session_id IN (SELECT session_id FROM chunks WHERE id > {since})")
        } else {
            "1".into()
        };
        let through: i64 =
            conn.query_row("SELECT COALESCE(MAX(id), 0) FROM chunks", [], |r| r.get(0))?;

        conn.execute(
            "CREATE TEMP TABLE IF NOT EXISTS _mark_embed_candidates(id INTEGER PRIMARY KEY) WITHOUT ROWID",
            [],
        )?;
        conn.execute("DELETE FROM _mark_embed_candidates", [])?;
        conn.execute(
            &format!(
                "{}INSERT INTO _mark_embed_candidates(id) SELECT id FROM embedding_candidates",
                embeddings::embedding_candidates_cte(&scope)
            ),
            params![self.cfg.max_embed_chunks_per_session as i64],
        )?;

        let removed = conn.execute(
            &format!(
                "DELETE FROM embeddings WHERE {scope} \
                 AND chunk_id NOT IN (SELECT id FROM _mark_embed_candidates)"
            ),
            [],
        )?;
        if removed > 0 {
            embeddings::bump_generation(&conn)?;
        }

        let compatible_join = "LEFT JOIN embeddings e ON e.chunk_id = c.id AND e.fingerprint = ? \
                               AND e.model = ? AND e.dim = ? AND length(e.vector) = ? ";
        let total: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM _mark_embed_candidates candidate \
                 JOIN chunks c ON c.id = candidate.id {compatible_join} WHERE e.chunk_id IS NULL"
            ),
            params![fp, meta.name, meta.dim as i64, (meta.dim * 4) as i64],
            |r| r.get(0),
        )?;

        let mut completed = 0usize;
        let mut last_id = 0i64;
        loop {
            let rows: Vec<(i64, String, String)> = {
                let mut stmt = conn.prepare(&format!(
                    "SELECT c.id, c.session_id, c.content \
                     FROM _mark_embed_candidates candidate \
                     JOIN chunks c ON c.id = candidate.id {compatible_join} \
                     WHERE candidate.id > ? AND e.chunk_id IS NULL \
                     ORDER BY candidate.id LIMIT ?"
                ))?;
                stmt.query_map(
                    params![
                        fp,
                        meta.name,
                        meta.dim as i64,
                        (meta.dim * 4) as i64,
                        last_id,
                        batch_size as i64
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?
                .filter_map(Result::ok)
                .collect()
            };
            if rows.is_empty() {
                break;
            }
            let text_refs: Vec<&str> = rows.iter().map(|(_, _, c)| c.as_str()).collect();
            let vectors = embedder.embed(&text_refs)?;
            if vectors.len() != rows.len()
                || vectors
                    .iter()
                    .any(|v| v.len() != meta.dim || v.iter().any(|x| !x.is_finite()))
            {
                bail!("embedding backend returned invalid vectors");
            }
            {
                let tx = conn.transaction()?;
                {
                    let mut ins = tx.prepare_cached(
                        "INSERT OR REPLACE INTO embeddings(chunk_id, session_id, model, dim, fingerprint, vector) \
                         VALUES (?,?,?,?,?,?)",
                    )?;
                    for ((chunk_id, session_id, _), vec) in rows.iter().zip(vectors.iter()) {
                        let blob = embeddings::to_blob(vec);
                        ins.execute(params![
                            chunk_id,
                            session_id,
                            meta.name,
                            meta.dim as i64,
                            fp,
                            blob
                        ])?;
                    }
                }
                embeddings::bump_generation(&tx)?;
                tx.commit()?;
            }
            last_id = rows.last().unwrap().0;
            completed += rows.len();
            if let Some(cb) = progress {
                cb(&format!("Embedding {completed}/{total} chunks..."));
            }
        }

        let remaining: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM _mark_embed_candidates candidate \
                 JOIN chunks c ON c.id = candidate.id {compatible_join} WHERE e.chunk_id IS NULL"
            ),
            params![fp, meta.name, meta.dim as i64, (meta.dim * 4) as i64],
            |r| r.get(0),
        )?;
        let _ = conn.execute("DROP TABLE IF EXISTS _mark_embed_candidates", []);

        if remaining == 0 {
            let tx = conn.transaction()?;
            if !embeddings::index_is_active(&tx, meta)? {
                embeddings::activate_index(&tx, meta)?;
            } else {
                set_meta_conn(&tx, "embed_pending", "0")?;
            }
            tx.commit()?;
            self.embedded_through.store(through, Ordering::SeqCst);
            self.semantic_verified.store(true, Ordering::SeqCst);
        }

        Ok(total as usize)
    }

    pub fn try_embed_pending_locked(&self, progress: Option<ProgressCb<'_>>) -> bool {
        match self.embed_pending_locked(progress) {
            Ok(_) => {
                let _ = self.db.set_meta(EMBED_ERROR_KEY, "");
                true
            }
            Err(exc) => {
                self.semantic_verified.store(false, Ordering::SeqCst);
                let _ = self.db.set_meta("embed_pending", "1");
                let _ = self.db.set_meta(EMBED_ERROR_KEY, &exc.to_string());
                false
            }
        }
    }

    pub fn ensure_index_ready(&self, progress: Option<ProgressCb<'_>>) -> bool {
        let Ok(_gate) = self.exclusive_guard() else {
            return false;
        };
        let embedder = self.embeddings.embedder();
        let meta = embedder.meta();
        let fp = meta.fingerprint();

        let needs_work =
            (|| -> Result<bool> {
                let mut conn = self.db.conn()?;
                let tx = conn.transaction()?;
                embeddings::prepare_index(&tx, meta)?;
                let active = embeddings::index_is_active(&tx, meta)?;
                let pending = get_meta_conn(&tx, "embed_pending")?;
                let missing: Option<i64> = tx
                    .query_row(
                        &format!(
                            "{}SELECT 1 FROM embedding_candidates candidate \
                         LEFT JOIN embeddings e ON e.chunk_id = candidate.id \
                         AND e.fingerprint = ? AND e.model = ? AND e.dim = ? \
                         AND length(e.vector) = ? WHERE e.chunk_id IS NULL LIMIT 1",
                            embeddings::embedding_candidates_cte("1")
                        ),
                        params![
                            self.cfg.max_embed_chunks_per_session as i64,
                            fp,
                            meta.name,
                            meta.dim as i64,
                            (meta.dim * 4) as i64
                        ],
                        |r| r.get(0),
                    )
                    .optional()?;
                let extra: Option<i64> = tx
                    .query_row(
                        &format!(
                            "{}SELECT 1 FROM embeddings e \
                         LEFT JOIN embedding_candidates candidate ON candidate.id = e.chunk_id \
                         WHERE candidate.id IS NULL LIMIT 1",
                            embeddings::embedding_candidates_cte("1")
                        ),
                        params![self.cfg.max_embed_chunks_per_session as i64],
                        |r| r.get(0),
                    )
                    .optional()?;
                if missing.is_some() || extra.is_some() {
                    embeddings::mark_index_dirty(&tx)?;
                }
                tx.commit()?;
                Ok(!(active
                    && missing.is_none()
                    && extra.is_none()
                    && pending.as_deref() != Some("1")))
            })();

        match needs_work {
            Ok(false) => {
                self.semantic_verified.store(true, Ordering::SeqCst);
                true
            }
            Ok(true) => {
                let ready = self.try_embed_pending_locked(progress);
                self.semantic_verified.store(ready, Ordering::SeqCst);
                ready
            }
            Err(exc) => {
                let _ = self.db.set_meta("embed_pending", "1");
                let _ = self.db.set_meta(EMBED_ERROR_KEY, &exc.to_string());
                false
            }
        }
    }

    fn load_existing_with_tombstones(conn: &Connection) -> Result<HashMap<String, String>> {
        let mut existing = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT id, content_hash FROM sessions")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            for row in rows.flatten() {
                if let Some(h) = row.1 {
                    existing.insert(row.0, h);
                }
            }
        }
        {
            let mut stmt = conn.prepare("SELECT session_id, content_hash FROM tombstones")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            for row in rows.flatten() {
                if let Some(h) = row.1 {
                    existing.entry(row.0).or_insert(h);
                }
            }
        }
        Ok(existing)
    }

    pub fn ingest_all(
        &self,
        rebuild: bool,
        do_embed: bool,
        progress: Option<ProgressCb<'_>>,
    ) -> Result<Value> {
        let _gate = self.exclusive_guard()?;
        let _wlock = self.embeddings.lock_writer()?;

        let mut total_counts = IngestCounts::default();
        let mut source_results: serde_json::Map<String, Value> = serde_json::Map::new();
        let mut source_errors: serde_json::Map<String, Value> = serde_json::Map::new();
        let mut fingerprint_parts: Vec<String> = Vec::new();
        let mut fingerprint_complete = true;

        {
            let mut conn = self.db.conn()?;
            let existing = Self::load_existing_with_tombstones(&conn)?;
            let src_fps = persist::load_file_signatures(&conn, "srcfp:")?;
            let histories = persist::source_health_records(&conn)?;

            for source in sources::watched_sources() {
                let key = source.key();
                let fp_key = format!("srcfp:{key}");
                let version_key = format!("import_version:{key}");
                let scfg = self
                    .cfg
                    .resolve_source_config(source.default_config(&self.cfg));
                let configuration = persist::source_config_fingerprint(&scfg);

                if !scfg.enabled {
                    let res_val = json!({"status": "disabled"});
                    persist::record_source_health(&conn, key, &res_val, Some(&configuration))?;
                    source_results.insert(key.into(), res_val);
                    continue;
                }

                let mut fp_err: Option<String> = None;
                let fp = match source.fingerprint(&self.cfg, &scfg) {
                    Ok(v) => {
                        fingerprint_parts.push(format!("{key}={v}"));
                        v
                    }
                    Err(exc) => {
                        fp_err = Some(format!("fingerprint: {exc}"));
                        fingerprint_complete = false;
                        fingerprint_parts.push(format!("{key}=!error"));
                        String::new()
                    }
                };

                let prior_health = histories.get(key);
                let prior_conf = prior_health
                    .and_then(|h| h.get("configuration"))
                    .and_then(|v| v.as_str());
                let prior_status = prior_health
                    .and_then(|h| h.get("status"))
                    .and_then(|v| v.as_str());

                let refresh_format =
                    get_meta_conn(&conn, &version_key)?.as_deref() != Some(WATCHED_IMPORT_VERSION);
                if !rebuild
                    && !refresh_format
                    && !fp.is_empty()
                    && src_fps.get(&fp_key).map(String::as_str) == Some(fp.as_str())
                    && prior_conf == Some(configuration.as_str())
                    && matches!(prior_status, Some("ok" | "unchanged"))
                {
                    let res_val = json!({"status": "unchanged"});
                    persist::record_source_health(&conn, key, &res_val, Some(&configuration))?;
                    source_results.insert(key.into(), res_val);
                    continue;
                }

                if let Some(cb) = progress {
                    cb(&format!(
                        "Reading {}...",
                        scfg.label.as_deref().unwrap_or(key)
                    ));
                }

                let tx = conn.transaction()?;
                match source.ingest(
                    &tx,
                    &existing,
                    &self.cfg,
                    &scfg,
                    rebuild || refresh_format,
                    progress,
                ) {
                    Ok(counts) => {
                        set_meta_conn(&tx, &version_key, WATCHED_IMPORT_VERSION)?;
                        if !fp.is_empty() {
                            persist::record_file_signature(&tx, &fp_key, &fp)?;
                        }
                        total_counts.add_assign(counts);
                        let res_val = if let Some(err) = fp_err {
                            source_errors.insert(key.into(), Value::String(err.clone()));
                            json!({
                                "status": "degraded",
                                "error": err,
                                "added": counts.added,
                                "updated": counts.updated,
                                "skipped": counts.skipped,
                            })
                        } else {
                            json!({
                                "status": "ok",
                                "added": counts.added,
                                "updated": counts.updated,
                                "skipped": counts.skipped,
                            })
                        };
                        persist::record_source_health(&tx, key, &res_val, Some(&configuration))?;
                        tx.commit()?;
                        source_results.insert(key.into(), res_val);
                    }
                    Err(exc) => {
                        drop(tx);
                        let _ = conn.execute(
                            "DELETE FROM source_file_stat WHERE path = ?",
                            params![fp_key],
                        );
                        let err = exc.to_string();
                        source_errors.insert(key.into(), Value::String(err.clone()));
                        let res_val = json!({"status": "error", "error": err});
                        let _ = persist::record_source_health(
                            &conn,
                            key,
                            &res_val,
                            Some(&configuration),
                        );
                        source_results.insert(key.into(), res_val);
                        if let Some(cb) = progress {
                            cb(&format!("Error reading {key}: {exc}"));
                        }
                    }
                }
            }
            attachments::cleanup_unreferenced(&conn, &self.cfg);
        }

        let changed = total_counts.added > 0 || total_counts.updated > 0;
        if changed {
            self.db.set_meta("last_ingest", &Utc::now().to_rfc3339())?;
        }

        // Release writer lock before embed_pending re-acquires it cleanly.
        drop(_wlock);

        if do_embed
            && (changed || rebuild || self.db.get_meta("embed_pending")?.as_deref() == Some("1"))
            && !self.try_embed_pending_locked(progress)
        {
            let err = self
                .db
                .get_meta(EMBED_ERROR_KEY)?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "embedding failed".into());
            source_errors.insert("semantic_index".into(), Value::String(err));
        }

        if rebuild {
            let _ = self.db.vacuum();
        }

        Ok(json!({
            "added": total_counts.added,
            "updated": total_counts.updated,
            "skipped": total_counts.skipped,
            "sources": source_results,
            "errors": source_errors,
            "fingerprint": fingerprint_parts.join("|"),
            "fingerprint_complete": fingerprint_complete,
        }))
    }

    pub fn import_export(
        &self,
        filename: &str,
        data: &[u8],
        do_embed: bool,
        progress: Option<ProgressCb<'_>>,
    ) -> Result<Value> {
        let _gate = self.exclusive_guard()?;
        let importer = sources::import_sources()
            .into_iter()
            .find(|s| s.detect(filename, data));
        let Some(src) = importer else {
            return Ok(json!({
                "matched": Value::Null,
                "added": 0,
                "updated": 0,
                "skipped": 0,
                "imported": 0,
            }));
        };

        let key = src.key();
        let sessions = src.parse_export(&self.cfg, data);
        let mut counts = IngestCounts::default();

        {
            let _wlock = self.embeddings.lock_writer()?;
            let mut conn = self.db.conn()?;
            let existing = Self::load_existing_with_tombstones(&conn)?;
            let tx = conn.transaction()?;
            for session in sessions {
                if session.turns.is_empty() {
                    continue;
                }
                let prior = existing.get(&session.id);
                if prior.is_some_and(|h| h == &session.content_hash) {
                    counts.skipped += 1;
                    continue;
                }
                persist::write_session_tx(&tx, &self.cfg, &session)?;
                if prior.is_none() {
                    counts.added += 1;
                } else {
                    counts.updated += 1;
                }
            }
            let res_val = json!({
                "status": "ok",
                "added": counts.added,
                "updated": counts.updated,
                "skipped": counts.skipped,
            });
            persist::record_source_health(&tx, key, &res_val, None)?;
            tx.commit()?;
        }

        let imported = counts.added + counts.updated;
        if imported > 0 {
            self.db.set_meta("last_ingest", &Utc::now().to_rfc3339())?;
        }
        if do_embed && imported > 0 {
            self.try_embed_pending_locked(progress);
        }

        Ok(json!({
            "matched": key,
            "added": counts.added,
            "updated": counts.updated,
            "skipped": counts.skipped,
            "imported": imported,
        }))
    }
}
