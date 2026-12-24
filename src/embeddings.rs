use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use anyhow::{Result, bail};
use blake2::digest::consts::U8;
use blake2::{Blake2b, Digest};
use fs2::FileExt;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::set_meta_conn;

pub const INDEX_SCHEMA_VERSION: i64 = 1;
pub const HASH_ALGORITHM_VERSION: i64 = 1;
pub const TRANSFORMER_ALGORITHM_VERSION: i64 = 1;
pub const FINGERPRINT_META_KEY: &str = "embed_fingerprint";
pub const TARGET_FINGERPRINT_META_KEY: &str = "embed_target_fingerprint";
pub const GENERATION_META_KEY: &str = "embed_generation";

static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9_]+").unwrap());

static STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the", "a", "an", "and", "or", "but", "if", "then", "this", "that", "these", "those", "is",
        "are", "was", "were", "be", "been", "to", "of", "in", "on", "for", "with", "as", "at",
        "by", "it", "its", "i", "you", "we", "they", "can", "will", "would", "should", "could",
        "do", "does", "did", "not", "from", "so", "my", "your", "me", "he", "she", "them",
    ]
    .into_iter()
    .collect()
});

#[derive(Debug, Clone)]
pub struct EmbedderMeta {
    pub name: String,
    pub dim: usize,
    pub kind: &'static str, // "transformer" | "builtin"
    pub backend: &'static str,
}

impl EmbedderMeta {
    pub fn algorithm_version(&self) -> i64 {
        if self.kind == "builtin" {
            HASH_ALGORITHM_VERSION
        } else {
            TRANSFORMER_ALGORITHM_VERSION
        }
    }

    /// Stable compact sorted-key JSON identity matching Python's `Embedder.fingerprint`.
    pub fn fingerprint(&self) -> String {
        // Keys strictly in alphabetical order matching Python json.dumps(..., sort_keys=True, separators=(",", ":"))
        format!(
            "{{\"algorithm\":{},\"backend\":{},\"dim\":{},\"kind\":{},\"model\":{},\"schema\":{}}}",
            self.algorithm_version(),
            serde_json::to_string(self.backend).unwrap(),
            self.dim,
            serde_json::to_string(self.kind).unwrap(),
            serde_json::to_string(&self.name).unwrap(),
            INDEX_SCHEMA_VERSION,
        )
    }
}

pub trait Embedder: Send + Sync {
    fn meta(&self) -> &EmbedderMeta;
    /// Embed a batch of texts into L2-normalized vectors of length `meta().dim`.
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
}

/// Stateless feature-hashing vectorizer (word + bigrams + character 3/4/5-grams + blake2b).
/// Produces the exact same vector space and fingerprint as Python's `_HashEmbed`,
/// parallelized across cores with Rayon.
pub struct HashEmbedder {
    meta: EmbedderMeta,
}

impl HashEmbedder {
    pub fn new(dim: usize) -> Self {
        Self {
            meta: EmbedderMeta {
                name: "builtin-hash".into(),
                dim,
                kind: "builtin",
                backend: "builtin-hash",
            },
        }
    }

    fn tokens(text: &str) -> Vec<String> {
        let lower = text.to_lowercase();
        let words: Vec<&str> = WORD_RE
            .find_iter(&lower)
            .map(|m| m.as_str())
            .filter(|w| w.len() > 1 && !STOP_WORDS.contains(*w))
            .collect();

        let mut toks: Vec<String> = Vec::with_capacity(words.len() * 4);
        for w in &words {
            toks.push((*w).to_string());
        }
        for pair in words.windows(2) {
            toks.push(format!("{}_{}", pair[0], pair[1]));
        }
        let joined = words.join(" ");
        let chars: Vec<char> = joined.chars().collect();
        for n in [3usize, 4, 5] {
            if chars.len() >= n {
                let mut i = 0;
                while i + n <= chars.len() {
                    let mut s = String::with_capacity(1 + n * 2);
                    s.push('#');
                    for &c in &chars[i..i + n] {
                        s.push(c);
                    }
                    toks.push(s);
                    i += 2;
                }
            }
        }
        toks
    }

    fn embed_one(&self, text: &str) -> Vec<f32> {
        let dim = self.meta.dim;
        let mut counts: HashMap<usize, (f32, f32)> = HashMap::new();
        for tok in Self::tokens(text) {
            let hash = Blake2b::<U8>::digest(tok.as_bytes());
            let idx = (u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]) as usize) % dim;
            let sign = if (hash[4] & 1) != 0 { 1.0f32 } else { -1.0f32 };
            let entry = counts.entry(idx).or_insert((0.0, sign));
            entry.0 += 1.0;
            entry.1 = sign;
        }
        let mut vec = vec![0.0f32; dim];
        let mut norm_sq = 0.0f64;
        for (idx, (c, sign)) in counts {
            let val = sign * (1.0 + c.ln());
            vec[idx] = val;
            norm_sq += (val as f64) * (val as f64);
        }
        let norm = norm_sq.sqrt() as f32;
        if norm > 0.0 {
            for v in &mut vec {
                *v /= norm;
            }
        }
        vec
    }
}

impl Embedder for HashEmbedder {
    fn meta(&self) -> &EmbedderMeta {
        &self.meta
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if texts.len() <= 2 {
            return Ok(texts.iter().map(|t| self.embed_one(t)).collect());
        }
        Ok(texts.par_iter().map(|t| self.embed_one(t)).collect())
    }
}

#[cfg(feature = "semantic")]
mod onnx {
    use super::*;
    use fastembed::{
        EmbeddingModel, InitOptions, RerankInitOptions, RerankerModel, TextEmbedding, TextRerank,
    };

    static ORT_ENV_THREADS: OnceLock<usize> = OnceLock::new();

    /// Configure ONNX Runtime's global thread pool before `fastembed` builds any
    /// session. `ort` automatically calls `DisablePerSessionThreads` when a global
    /// pool is registered, overriding `fastembed-rs`'s hardcoded
    /// `available_parallelism()` and disabling CPU-burning spin-waits.
    fn init_ort_thread_pool(cfg: &Config) -> usize {
        *ORT_ENV_THREADS.get_or_init(|| {
            let threads = if cfg.embed_threads == 0 {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
            } else {
                cfg.embed_threads
            };
            let result = ort::environment::GlobalThreadPoolOptions::default()
                .with_intra_threads(threads)
                .and_then(|o| o.with_inter_threads(1))
                .and_then(|o| o.with_spin_control(false))
                .and_then(|opts| {
                    ort::init()
                        .with_name("mark")
                        .with_telemetry(false)
                        .with_global_thread_pool(opts)
                        .commit()
                });
            if let Err(err) = result {
                tracing::warn!(
                    error = %err,
                    threads,
                    "failed to configure ONNX Runtime global thread pool"
                );
            }
            threads
        })
    }

    fn resolve_cache_dir(cfg: &Config) -> PathBuf {
        for var in ["FASTEMBED_CACHE_PATH", "FASTEMBED_CACHE_DIR"] {
            if let Ok(val) = std::env::var(var)
                && !val.trim().is_empty()
            {
                return PathBuf::from(val);
            }
        }
        let dir = cfg.data_dir.join("models");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn map_embedding_model(name: &str) -> Option<EmbeddingModel> {
        match name {
            "BAAI/bge-small-en-v1.5" => Some(EmbeddingModel::BGESmallENV15),
            "BAAI/bge-base-en-v1.5" => Some(EmbeddingModel::BGEBaseENV15),
            "BAAI/bge-large-en-v1.5" => Some(EmbeddingModel::BGELargeENV15),
            "sentence-transformers/all-MiniLM-L6-v2" => Some(EmbeddingModel::AllMiniLML6V2),
            "sentence-transformers/all-MiniLM-L12-v2" => Some(EmbeddingModel::AllMiniLML12V2),
            "nomic-ai/nomic-embed-text-v1.5" => Some(EmbeddingModel::NomicEmbedTextV15),
            _ => None,
        }
    }

    pub struct FastEmbedder {
        meta: EmbedderMeta,
        model: Mutex<TextEmbedding>,
        batch_size: usize,
        threads: usize,
    }

    impl FastEmbedder {
        pub fn try_new(cfg: &Config) -> Result<Self> {
            let threads = init_ort_thread_pool(cfg);
            let model_enum =
                map_embedding_model(&cfg.embed_model).unwrap_or(EmbeddingModel::BGESmallENV15);
            let opts = InitOptions::new(model_enum)
                .with_cache_dir(resolve_cache_dir(cfg))
                .with_show_download_progress(false);
            let model = TextEmbedding::try_new(opts)?;
            let probe = model.embed(vec!["dimension probe"], Some(1))?;
            let dim = probe.first().map(|v| v.len()).unwrap_or(384);
            Ok(Self {
                meta: EmbedderMeta {
                    name: cfg.embed_model.clone(),
                    dim,
                    kind: "transformer",
                    backend: "fastembed",
                },
                model: Mutex::new(model),
                batch_size: cfg.embed_batch_size.max(1),
                threads,
            })
        }

        pub fn threads(&self) -> usize {
            self.threads
        }
    }

    impl Embedder for FastEmbedder {
        fn meta(&self) -> &EmbedderMeta {
            &self.meta
        }

        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let guard = self
                .model
                .lock()
                .map_err(|_| anyhow::anyhow!("model lock poisoned"))?;
            let mut out = Vec::with_capacity(texts.len());
            for chunk in texts.chunks(self.batch_size) {
                let owned: Vec<String> = chunk.iter().map(|s| (*s).to_string()).collect();
                // Pass exact chunk len so fastembed's par_chunks runs 1 sequential batch
                // instead of fanning out concurrent ONNX sessions across Rayon.
                let mut vecs = guard.embed(owned, Some(chunk.len()))?;
                for v in &mut vecs {
                    let norm = v
                        .iter()
                        .map(|x| (*x as f64) * (*x as f64))
                        .sum::<f64>()
                        .sqrt() as f32;
                    if norm > 0.0 {
                        for x in v.iter_mut() {
                            *x /= norm;
                        }
                    }
                }
                out.extend(vecs);
            }
            Ok(out)
        }
    }

    pub struct OnnxReranker {
        model: Mutex<TextRerank>,
    }

    impl OnnxReranker {
        pub fn try_new(cfg: &Config) -> Result<Self> {
            let _ = init_ort_thread_pool(cfg);
            let model_enum = match cfg.rerank_model.as_str() {
                "BAAI/bge-reranker-base" => RerankerModel::BGERerankerBase,
                _ => RerankerModel::JINARerankerV1TurboEn,
            };
            let opts = RerankInitOptions::new(model_enum)
                .with_cache_dir(resolve_cache_dir(cfg))
                .with_show_download_progress(false);
            let model = TextRerank::try_new(opts)?;
            Ok(Self {
                model: Mutex::new(model),
            })
        }

        pub fn scores(&self, query: &str, documents: &[&str]) -> Result<Vec<f64>> {
            if documents.is_empty() {
                return Ok(Vec::new());
            }
            let guard = self
                .model
                .lock()
                .map_err(|_| anyhow::anyhow!("reranker lock poisoned"))?;
            let mut ordered = vec![f64::NEG_INFINITY; documents.len()];
            for (chunk_idx, chunk) in documents.chunks(32).enumerate() {
                let offset = chunk_idx * 32;
                let docs: Vec<&str> = chunk.to_vec();
                let results = guard.rerank(query, docs, false, Some(chunk.len()))?;
                for r in results {
                    if offset + r.index < ordered.len() {
                        ordered[offset + r.index] = r.score as f64;
                    }
                }
            }
            Ok(ordered)
        }
    }
}

pub struct EmbeddingEngine {
    cfg: Config,
    embedder: OnceLock<(Arc<dyn Embedder>, Option<String>)>,
    #[cfg(feature = "semantic")]
    reranker: OnceLock<Option<onnx::OnnxReranker>>,
    writer_mutex: Mutex<()>,
}

impl EmbeddingEngine {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            embedder: OnceLock::new(),
            #[cfg(feature = "semantic")]
            reranker: OnceLock::new(),
            writer_mutex: Mutex::new(()),
        }
    }

    fn init_embedder(&self) -> &(Arc<dyn Embedder>, Option<String>) {
        self.embedder.get_or_init(|| {
            let model_req = self.cfg.embed_model.trim();
            if model_req.eq_ignore_ascii_case("builtin-hash")
                || model_req.eq_ignore_ascii_case("builtin")
            {
                return (Arc::new(HashEmbedder::new(self.cfg.hash_embed_dim)), None);
            }
            #[cfg(feature = "semantic")]
            {
                match onnx::FastEmbedder::try_new(&self.cfg) {
                    Ok(fe) => {
                        tracing::info!(
                            model = %fe.meta().name,
                            dim = fe.meta().dim,
                            threads = fe.threads(),
                            "initialized fastembed ONNX embedder"
                        );
                        (Arc::new(fe), None)
                    }
                    Err(err) => {
                        tracing::warn!(
                            model = %self.cfg.embed_model,
                            error = %err,
                            "fastembed ONNX backend unavailable; falling back to builtin-hash vectorizer"
                        );
                        (
                            Arc::new(HashEmbedder::new(self.cfg.hash_embed_dim)),
                            Some(format!(
                                "Failed to load transformer model {}: {err}",
                                self.cfg.embed_model
                            )),
                        )
                    }
                }
            }
            #[cfg(not(feature = "semantic"))]
            {
                (
                    Arc::new(HashEmbedder::new(self.cfg.hash_embed_dim)),
                    Some(
                        "Built without the 'semantic' feature; using builtin-hash vectorizer"
                            .into(),
                    ),
                )
            }
        })
    }

    pub fn embedder(&self) -> Arc<dyn Embedder> {
        self.init_embedder().0.clone()
    }

    pub fn init_error(&self) -> Option<&str> {
        self.embedder.get().and_then(|(_, e)| e.as_deref())
    }

    pub fn loaded_fingerprint(&self) -> Option<String> {
        self.embedder.get().map(|(e, _)| e.meta().fingerprint())
    }

    pub fn embed_texts(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embedder().embed(texts)
    }

    pub fn rerank(&self, query: &str, documents: &[&str]) -> Option<Vec<f64>> {
        if !self.cfg.ask_rerank || documents.is_empty() {
            return None;
        }
        #[cfg(feature = "semantic")]
        {
            let opt = self
                .reranker
                .get_or_init(|| match onnx::OnnxReranker::try_new(&self.cfg) {
                    Ok(r) => Some(r),
                    Err(err) => {
                        tracing::warn!(
                            model = %self.cfg.rerank_model,
                            error = %err,
                            "fastembed ONNX reranker unavailable"
                        );
                        None
                    }
                });
            opt.as_ref().and_then(|r| r.scores(query, documents).ok())
        }
        #[cfg(not(feature = "semantic"))]
        {
            let _ = (query, documents);
            None
        }
    }

    pub fn lock_writer(&self) -> Result<WriterLockGuard<'_>> {
        let mem_guard = self
            .writer_mutex
            .lock()
            .map_err(|_| anyhow::anyhow!("writer lock poisoned"))?;
        let lock_path = PathBuf::from(format!("{}.semantic.lock", self.cfg.db_path.display()));
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock_exclusive()?;
        Ok(WriterLockGuard {
            _mem_guard: mem_guard,
            file,
        })
    }
}

pub struct WriterLockGuard<'a> {
    _mem_guard: std::sync::MutexGuard<'a, ()>,
    file: File,
}

impl Drop for WriterLockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn to_blob(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &f in vec {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

pub fn from_blob(blob: &[u8]) -> Vec<f32> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub fn index_state(conn: &Connection) -> Result<(Option<String>, i64)> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta WHERE key IN (?, ?)")?;
    let mut fp: Option<String> = None;
    let mut generation: i64 = 0;
    let rows = stmt.query_map(params![FINGERPRINT_META_KEY, GENERATION_META_KEY], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows.flatten() {
        if row.0 == FINGERPRINT_META_KEY {
            fp = Some(row.1);
        } else if row.0 == GENERATION_META_KEY {
            generation = row.1.parse().unwrap_or(0);
        }
    }
    Ok((fp, generation))
}

pub fn bump_generation(conn: &Connection) -> Result<i64> {
    let (_fp, current) = index_state(conn)?;
    let next = current + 1;
    set_meta_conn(conn, GENERATION_META_KEY, &next.to_string())?;
    Ok(next)
}

pub fn target_fingerprint(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?",
            params![TARGET_FINGERPRINT_META_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
}

pub fn set_index_fingerprint(conn: &Connection, meta: &EmbedderMeta) -> Result<()> {
    set_meta_conn(conn, FINGERPRINT_META_KEY, &meta.fingerprint())?;
    set_meta_conn(conn, "embed_model", &meta.name)?;
    Ok(())
}

pub fn index_is_active(conn: &Connection, meta: &EmbedderMeta) -> Result<bool> {
    let (current, _) = index_state(conn)?;
    Ok(current.as_deref() == Some(meta.fingerprint().as_str()))
}

pub fn mark_index_dirty(conn: &Connection) -> Result<()> {
    let (current, _) = index_state(conn)?;
    let target = target_fingerprint(conn)?;
    if let Some(cur_fp) = current {
        if target.is_none() {
            set_meta_conn(conn, TARGET_FINGERPRINT_META_KEY, &cur_fp)?;
        }
        conn.execute(
            "DELETE FROM meta WHERE key = ?",
            params![FINGERPRINT_META_KEY],
        )?;
        set_meta_conn(conn, "embed_model", "")?;
        bump_generation(conn)?;
    }
    set_meta_conn(conn, "embed_pending", "1")?;
    Ok(())
}

pub fn prepare_index(conn: &Connection, meta: &EmbedderMeta) -> Result<bool> {
    let fp = meta.fingerprint();
    let (current, _) = index_state(conn)?;
    if current.as_deref() == Some(fp.as_str()) {
        conn.execute(
            "DELETE FROM meta WHERE key = ?",
            params![TARGET_FINGERPRINT_META_KEY],
        )?;
        set_index_fingerprint(conn, meta)?;
        return Ok(false);
    }
    if target_fingerprint(conn)?.as_deref() == Some(fp.as_str()) {
        let stale: i64 = conn.query_row(
            "SELECT COUNT(*) FROM embeddings WHERE fingerprint IS NOT ?",
            params![fp],
            |r| r.get(0),
        )?;
        if stale > 0 {
            conn.execute(
                "DELETE FROM embeddings WHERE fingerprint IS NOT ?",
                params![fp],
            )?;
            bump_generation(conn)?;
        }
        return Ok(false);
    }
    conn.execute("DELETE FROM embeddings", [])?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?",
        params![FINGERPRINT_META_KEY],
    )?;
    set_meta_conn(conn, TARGET_FINGERPRINT_META_KEY, &fp)?;
    set_meta_conn(conn, "embed_pending", "1")?;
    set_meta_conn(conn, "embed_model", "")?;
    bump_generation(conn)?;
    Ok(true)
}

pub fn activate_index(conn: &Connection, meta: &EmbedderMeta) -> Result<i64> {
    let fp = meta.fingerprint();
    let target = target_fingerprint(conn)?;
    if target.as_deref() != Some(fp.as_str()) {
        bail!("semantic target changed during rebuild");
    }
    let incompatible: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM embeddings WHERE fingerprint IS NOT ? OR model != ? \
             OR dim != ? OR length(vector) != ? LIMIT 1",
            params![fp, meta.name, meta.dim as i64, (meta.dim * 4) as i64],
            |r| r.get(0),
        )
        .optional()?;
    if incompatible.is_some() {
        bail!("incompatible embeddings present during activation");
    }
    set_index_fingerprint(conn, meta)?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?",
        params![TARGET_FINGERPRINT_META_KEY],
    )?;
    set_meta_conn(conn, "embed_pending", "0")?;
    bump_generation(conn)
}

/// Picks every chunk of a session within the cap, otherwise one per equal slice of the session.
/// A slice keeps a chunk that already has a vector, so a growing chat does not re-embed its sample.
/// `scope` is a SQL condition on `chunks` limiting which sessions are planned (`"1"` for all).
pub fn embedding_candidates_cte(scope: &str) -> String {
    format!(
        "WITH embed_policy(max_chunks) AS (VALUES (?)), \
     ranked_chunks AS ( \
       SELECT c.id, c.session_id, \
              ROW_NUMBER() OVER (PARTITION BY c.session_id ORDER BY c.id) AS chunk_rank, \
              COUNT(*) OVER (PARTITION BY c.session_id) AS chunk_count \
       FROM chunks c WHERE {scope} \
     ), sliced_chunks AS ( \
       SELECT id, session_id, chunk_rank, \
              (chunk_rank - 1) * (max_chunks - 1) / (chunk_count - 1) AS slice, \
              ABS(2 * ((chunk_rank - 1) * (max_chunks - 1) % (chunk_count - 1)) \
                  - (chunk_count - 1)) AS off_center \
       FROM ranked_chunks CROSS JOIN embed_policy \
       WHERE max_chunks > 0 AND chunk_count > max_chunks \
     ), embedding_candidates AS ( \
       SELECT id FROM ranked_chunks CROSS JOIN embed_policy \
       WHERE max_chunks <= 0 OR chunk_count <= max_chunks \
       UNION ALL \
       SELECT id FROM ( \
         SELECT s.id, ROW_NUMBER() OVER ( \
           PARTITION BY s.session_id, s.slice \
           ORDER BY s.chunk_rank > 1, e.chunk_id IS NULL, s.off_center, s.id \
         ) AS preference \
         FROM sliced_chunks s LEFT JOIN embeddings e ON e.chunk_id = s.id \
       ) WHERE preference = 1 \
     ) "
    )
}

pub fn index_coverage(conn: &Connection, cfg: &Config, fingerprint: Option<&str>) -> Result<Value> {
    let parsed: Option<Value> = fingerprint.and_then(|s| serde_json::from_str(s).ok());
    let valid_identity = parsed.as_ref().and_then(|v| {
        let obj = v.as_object()?;
        let model = obj.get("model")?.as_str()?;
        let backend = obj.get("backend")?.as_str()?;
        let dim = obj.get("dim")?.as_i64()?;
        if dim > 0 && dim <= 65_536 {
            Some((
                backend.to_string(),
                obj.get("kind").and_then(|k| k.as_str()).map(String::from),
                model.to_string(),
                dim,
            ))
        } else {
            None
        }
    });

    let (model, dim) = match &valid_identity {
        Some((_, _, m, d)) => (m.as_str(), *d),
        None => ("", 0),
    };

    let sql = format!(
        "{}SELECT COUNT(*) AS eligible_chunks, COUNT(e.chunk_id) AS embedded_chunks, \
         (SELECT COUNT(*) FROM chunks) AS total_chunks, \
         (SELECT COUNT(DISTINCT c.id) FROM chunks c JOIN search_index f \
          ON f.chunk_id = c.id AND f.session_id = c.session_id) AS keyword_chunks, \
         (SELECT COUNT(*) FROM embeddings) AS stored_vectors \
         FROM embedding_candidates candidate LEFT JOIN embeddings e \
         ON e.chunk_id = candidate.id AND e.fingerprint = ? AND e.model = ? \
         AND e.dim = ? AND length(e.vector) = ?",
        embedding_candidates_cte("1")
    );

    let (eligible, embedded, total, keyword, stored): (i64, i64, i64, i64, i64) = conn.query_row(
        &sql,
        params![
            cfg.max_embed_chunks_per_session as i64,
            fingerprint,
            model,
            dim,
            dim * 4
        ],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;

    let (identity_json, embedded_json, pending_json) = match valid_identity {
        Some((backend, kind, model, dim)) => (
            json!({"backend": backend, "kind": kind, "model": model, "dim": dim}),
            json!(embedded),
            json!(eligible - embedded),
        ),
        None => (Value::Null, Value::Null, Value::Null),
    };

    Ok(json!({
        "eligible_chunks": eligible,
        "embedded_chunks": embedded_json,
        "pending_chunks": pending_json,
        "total_chunks": total,
        "keyword_chunks": keyword,
        "stored_vectors": stored,
        "excluded_by_cap": total - eligible,
        "identity": identity_json,
    }))
}

/// Helper for checking path existence in tests / status
pub fn semantic_lock_path(db_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.semantic.lock", db_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_embedder_produces_unit_vectors_and_python_fingerprint() {
        let emb = HashEmbedder::new(1024);
        assert_eq!(
            emb.meta().fingerprint(),
            r#"{"algorithm":1,"backend":"builtin-hash","dim":1024,"kind":"builtin","model":"builtin-hash","schema":1}"#
        );
        let vecs = emb
            .embed(&[
                "authentication timeout token expiry",
                "auth token timeout bug",
                "banana recipe",
            ])
            .unwrap();
        assert_eq!(vecs.len(), 3);
        let dot = |a: &[f32], b: &[f32]| -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() };
        assert!((dot(&vecs[0], &vecs[0]) - 1.0).abs() < 1e-5);
        assert!(dot(&vecs[0], &vecs[1]) > dot(&vecs[0], &vecs[2]));
    }

    #[test]
    fn embedding_candidates_cte_supports_uncapped_zero_and_sampling() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE TABLE embeddings(chunk_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        for i in 1..=25 {
            conn.execute("INSERT INTO chunks VALUES (?, 's1')", params![i])
                .unwrap();
        }
        let sql = format!(
            "{}SELECT COUNT(*) FROM embedding_candidates",
            embedding_candidates_cte("1")
        );
        let uncapped: i64 = conn.query_row(&sql, params![0i64], |r| r.get(0)).unwrap();
        assert_eq!(uncapped, 25);

        let capped: i64 = conn.query_row(&sql, params![5i64], |r| r.get(0)).unwrap();
        assert_eq!(capped, 5);
    }

    #[test]
    fn growing_session_keeps_most_of_its_sampled_vectors() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE TABLE embeddings(chunk_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        let sample = |cap: i64| -> Vec<i64> {
            conn.prepare(&format!(
                "{}SELECT id FROM embedding_candidates ORDER BY id",
                embedding_candidates_cte("1")
            ))
            .unwrap()
            .query_map(params![cap], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let mut added = 0;
        for last in 1..=400i64 {
            conn.execute("INSERT INTO chunks VALUES (?, 's1')", params![last])
                .unwrap();
            if last < 300 {
                continue;
            }
            let picks = sample(20);
            assert_eq!(picks.len(), 20);
            assert_eq!((picks[0], picks[19]), (1, last));
            let widest = picks.windows(2).map(|w| w[1] - w[0]).max().unwrap();
            assert!(widest <= 2 * (last / 19 + 1), "gap {widest} at {last}");
            if last > 300 {
                added += picks
                    .iter()
                    .filter(|id| {
                        conn.query_row(
                            "SELECT NOT EXISTS (SELECT 1 FROM embeddings WHERE chunk_id = ?)",
                            [id],
                            |r| r.get::<_, bool>(0),
                        )
                        .unwrap()
                    })
                    .count();
            }
            conn.execute("DELETE FROM embeddings", []).unwrap();
            for id in &picks {
                conn.execute("INSERT INTO embeddings VALUES (?)", params![id])
                    .unwrap();
            }
            assert_eq!(sample(20), picks);
        }
        assert!(
            added <= 200,
            "{added} vectors recomputed for 100 new chunks"
        );
        assert_eq!(sample(1), [1]);
    }
}
