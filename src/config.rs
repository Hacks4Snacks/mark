use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use anyhow::{Result, bail};

pub const CHUNK_OVERLAP_CHARS: usize = 200;
pub const MAX_NOTE_TITLE_CHARS: usize = 200;
pub const MAX_NOTE_TEXT_CHARS: usize = 2_000_000;
pub const MAX_RENDER_TEXT_CHARS: usize = 2_000_000;
pub const MAX_ASK_QUESTION_CHARS: usize = 2_000;
pub const MAX_ASK_SESSION_LIMIT: usize = 1_000;
pub const MAX_COLLECTION_NAME_CHARS: usize = 80;
pub const MAX_COLLECTION_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_COLLECTION_QUERY_CHARS: usize = 2_000;
pub const MAX_COLLECTION_FILTER_CHARS: usize = 200;
pub const MAX_COLLECTION_TAGS: usize = 20;
pub const MAX_TAG_CHARS: usize = 40;
pub const COLLECTION_RANKED_LIMIT: usize = 2_000;
pub const DEFAULT_MAX_HIGHLIGHT_CHARS: usize = 64_000;
pub const MAX_SOLUTION_CONTENT_CHARS: usize = 100_000;
pub const MAX_SOLUTION_TITLE_CHARS: usize = 160;
pub const MAX_SOLUTION_NOTES_CHARS: usize = 10_000;
pub const MAX_SOLUTION_PREREQUISITES_CHARS: usize = 4_000;

pub static TEXT_EXTENSIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        ".txt",
        ".md",
        ".markdown",
        ".rst",
        ".log",
        ".py",
        ".js",
        ".ts",
        ".tsx",
        ".jsx",
        ".go",
        ".rs",
        ".java",
        ".c",
        ".h",
        ".cpp",
        ".cs",
        ".rb",
        ".php",
        ".sh",
        ".bash",
        ".zsh",
        ".sql",
        ".json",
        ".yaml",
        ".yml",
        ".toml",
        ".ini",
        ".cfg",
        ".env",
        ".csv",
        ".html",
        ".css",
        ".xml",
        ".kt",
        ".swift",
        ".scala",
        ".tf",
        ".bicep",
    ]
    .into_iter()
    .collect()
});

pub fn cline_family_sources() -> HashMap<String, String> {
    HashMap::from([
        ("saoudrizwan.claude-dev".into(), "cline".into()),
        ("zoocodeorganization.zoo-code".into(), "zoocode".into()),
        ("rooveterinaryinc.roo-cline".into(), "roo".into()),
        ("kilocode.kilo-code".into(), "kilocode".into()),
    ])
}

#[derive(Debug, Clone)]
pub struct SourceConfig {
    pub key: String,
    pub enabled: bool,
    pub roots: Vec<PathBuf>,
    pub label: Option<String>,
    pub options: HashMap<String, serde_json::Value>,
}

impl SourceConfig {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            enabled: true,
            roots: Vec::new(),
            label: None,
            options: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CopilotConfig {
    pub client_id: String,
    pub runtime: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub uploads_dir: PathBuf,
    pub web_dir: Option<PathBuf>,
    pub sources_file: PathBuf,
    pub pricing_file: Option<PathBuf>,
    pub host: String,
    pub port: u16,
    pub enable_ask: bool,
    pub copilot: Option<CopilotConfig>,
    pub ollama_url: String,
    pub ollama_model: String,
    pub ask_num_ctx_cap: usize,
    pub ask_default_num_ctx: usize,
    pub ask_reserve_output_tokens: usize,
    pub ask_max_candidate_passages: usize,
    pub ask_per_session_passages: usize,
    pub ask_neighbor_turns: usize,
    pub ask_max_turn_chars: usize,
    pub ask_neighbor_chars: usize,
    pub ask_source_excerpt_chars: usize,
    pub ask_recent_session_candidates: usize,
    pub ask_aggregate_session_limit: usize,
    pub ask_rerank: bool,
    pub rerank_model: String,
    pub ask_min_rerank_score: f64,
    pub copilot_store_path: PathBuf,
    pub session_state_dir: PathBuf,
    pub resume_command: String,
    pub auto_sync: bool,
    pub sync_interval: u64,
    pub sync_retry_base: f64,
    pub sync_retry_max: f64,
    pub embed_model: String,
    pub hash_embed_dim: usize,
    pub embed_threads: usize,
    pub embed_batch_size: usize,
    pub max_chunk_chars: usize,
    pub max_embed_chunks_per_session: usize,
    pub max_attachment_bytes: usize,
    pub max_upload_bytes: usize,
    pub detail_turn_page_size: usize,
    pub detail_inline_turn_chars: usize,
    pub detail_summary_chars: usize,
    pub detail_file_limit: usize,
    pub detail_link_limit: usize,
    pub detail_attachment_limit: usize,
    pub max_highlight_chars: usize,
    pub collection_ranked_limit: usize,
    pub max_extracted_text_chars: usize,
    pub max_pdf_pages: usize,
    /// Optional explicit per-source overrides (used primarily in tests to stay env-free).
    pub source_overrides: HashMap<String, SourceConfig>,
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn env_int(name: &str, default: i64, min: Option<i64>, max: Option<i64>) -> Result<i64> {
    let val = match env::var(name) {
        Ok(raw) => raw
            .parse::<i64>()
            .map_err(|_| anyhow::anyhow!("{name} must be an integer, got {raw:?}"))?,
        Err(_) => default,
    };
    if let Some(lo) = min
        && val < lo
    {
        bail!("{name} must be at least {lo}, got {val}");
    }
    if let Some(hi) = max
        && val > hi
    {
        bail!("{name} must be at most {hi}, got {val}");
    }
    Ok(val)
}

fn env_float(name: &str, default: f64, min: Option<f64>, max: Option<f64>) -> Result<f64> {
    let val = match env::var(name) {
        Ok(raw) => raw
            .parse::<f64>()
            .map_err(|_| anyhow::anyhow!("{name} must be a number, got {raw:?}"))?,
        Err(_) => default,
    };
    if !val.is_finite() {
        bail!("{name} must be finite, got {val}");
    }
    if let Some(lo) = min
        && val < lo
    {
        bail!("{name} must be at least {lo}, got {val}");
    }
    if let Some(hi) = max
        && val > hi
    {
        bail!("{name} must be at most {hi}, got {val}");
    }
    Ok(val)
}

fn env_flag(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => !matches!(
            v.trim().to_lowercase().as_str(),
            "0" | "" | "false" | "no" | "off"
        ),
        Err(_) => default,
    }
}

fn default_embed_threads() -> i64 {
    let host = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(2);
    (host / 4).clamp(1, 4)
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let home = home_dir();
        let data_dir = env::var("MARK_DATA_DIR")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|_| home.join(".mark"));
        let db_path = env::var("MARK_DB_PATH")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|_| data_dir.join("mark.db"));
        let uploads_dir = env::var("MARK_UPLOADS_DIR")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|_| data_dir.join("uploads"));
        let web_dir = env::var("MARK_WEB_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_tilde(&s));
        let sources_file = env::var("MARK_SOURCES_FILE")
            .map(|s| expand_tilde(&s))
            .unwrap_or_else(|_| data_dir.join("sources.toml"));
        let pricing_file = env::var("MARK_PRICING_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_tilde(&s));

        let cfg = Self {
            data_dir,
            db_path,
            uploads_dir,
            web_dir,
            sources_file,
            pricing_file,
            host: env::var("MARK_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: env_int("MARK_PORT", 8765, Some(1), Some(65535))? as u16,
            enable_ask: env_flag("MARK_ENABLE_ASK", false),
            copilot: env_flag("MARK_ENABLE_COPILOT", false).then(|| CopilotConfig {
                client_id: env::var("MARK_COPILOT_CLIENT_ID")
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                runtime: expand_tilde(&env::var("MARK_COPILOT_RUNTIME").unwrap_or_default()),
            }),
            ollama_url: env::var("MARK_OLLAMA_URL")
                .unwrap_or_else(|_| "http://localhost:11434".into())
                .trim_end_matches('/')
                .to_string(),
            ollama_model: env::var("MARK_OLLAMA_MODEL")
                .unwrap_or_default()
                .trim()
                .to_string(),
            ask_num_ctx_cap: env_int("MARK_ASK_NUM_CTX_CAP", 16384, Some(2048), Some(1_048_576))?
                as usize,
            ask_default_num_ctx: env_int(
                "MARK_ASK_DEFAULT_NUM_CTX",
                8192,
                Some(2048),
                Some(1_048_576),
            )? as usize,
            ask_reserve_output_tokens: env_int(
                "MARK_ASK_RESERVE_OUTPUT_TOKENS",
                1024,
                Some(128),
                Some(262_144),
            )? as usize,
            ask_max_candidate_passages: env_int(
                "MARK_ASK_MAX_CANDIDATE_PASSAGES",
                80,
                Some(1),
                Some(10_000),
            )? as usize,
            ask_per_session_passages: env_int(
                "MARK_ASK_PER_SESSION_PASSAGES",
                2,
                Some(1),
                Some(100),
            )? as usize,
            ask_neighbor_turns: env_int("MARK_ASK_NEIGHBOR_TURNS", 1, Some(0), Some(20))? as usize,
            ask_max_turn_chars: env_int(
                "MARK_ASK_MAX_TURN_CHARS",
                4000,
                Some(100),
                Some(1_000_000),
            )? as usize,
            ask_neighbor_chars: env_int("MARK_ASK_NEIGHBOR_CHARS", 800, Some(50), Some(100_000))?
                as usize,
            ask_source_excerpt_chars: env_int(
                "MARK_ASK_SOURCE_EXCERPT_CHARS",
                320,
                Some(80),
                Some(2_000),
            )? as usize,
            ask_recent_session_candidates: env_int(
                "MARK_ASK_RECENT_SESSION_CANDIDATES",
                20,
                Some(1),
                Some(500),
            )? as usize,
            ask_aggregate_session_limit: env_int(
                "MARK_ASK_AGGREGATE_SESSION_LIMIT",
                12,
                Some(1),
                Some(1_000),
            )? as usize,
            ask_rerank: env_flag("MARK_ASK_RERANK", true),
            rerank_model: env::var("MARK_RERANK_MODEL")
                .unwrap_or_else(|_| "Xenova/ms-marco-MiniLM-L-6-v2".into()),
            ask_min_rerank_score: env_float(
                "MARK_ASK_MIN_RERANK_SCORE",
                -8.0,
                Some(-100.0),
                Some(100.0),
            )?,
            copilot_store_path: home.join(".copilot").join("session-store.db"),
            session_state_dir: home.join(".copilot").join("session-state"),
            resume_command: env::var("MARK_RESUME_CMD")
                .unwrap_or_else(|_| "copilot --resume {id}".into()),
            auto_sync: env_flag("MARK_AUTO_SYNC", true),
            sync_interval: env_int("MARK_SYNC_INTERVAL", 20, Some(1), Some(86_400))? as u64,
            sync_retry_base: env_float("MARK_SYNC_RETRY_BASE", 5.0, Some(0.1), Some(86_400.0))?,
            sync_retry_max: env_float("MARK_SYNC_RETRY_MAX", 300.0, Some(0.1), Some(604_800.0))?,
            embed_model: env::var("MARK_EMBED_MODEL")
                .unwrap_or_else(|_| "BAAI/bge-small-en-v1.5".into()),
            hash_embed_dim: env_int("MARK_HASH_DIM", 1024, Some(8), Some(65_536))? as usize,
            embed_threads: env_int(
                "MARK_EMBED_THREADS",
                default_embed_threads(),
                Some(0),
                Some(1024),
            )? as usize,
            embed_batch_size: env_int("MARK_EMBED_BATCH_SIZE", 32, Some(1), Some(1_024))? as usize,
            max_chunk_chars: env_int("MARK_MAX_CHUNK_CHARS", 2000, Some(1), Some(10_000_000))?
                as usize,
            max_embed_chunks_per_session: env_int(
                "MARK_MAX_EMBED_CHUNKS_PER_SESSION",
                200,
                Some(0),
                Some(100_000),
            )? as usize,
            max_attachment_bytes: env_int(
                "MARK_MAX_ATTACHMENT_BYTES",
                2 * 1024 * 1024,
                Some(1),
                Some(1024 * 1024 * 1024),
            )? as usize,
            max_upload_bytes: env_int(
                "MARK_MAX_UPLOAD_BYTES",
                100 * 1024 * 1024,
                Some(1),
                Some(4 * 1024 * 1024 * 1024),
            )? as usize,
            detail_turn_page_size: env_int("MARK_DETAIL_TURN_PAGE_SIZE", 50, Some(1), Some(500))?
                as usize,
            detail_inline_turn_chars: env_int(
                "MARK_DETAIL_INLINE_TURN_CHARS",
                1_000_000,
                Some(1_000),
                Some(10_000_000),
            )? as usize,
            detail_summary_chars: env_int(
                "MARK_DETAIL_SUMMARY_CHARS",
                2_000,
                Some(100),
                Some(100_000),
            )? as usize,
            detail_file_limit: env_int("MARK_DETAIL_FILE_LIMIT", 200, Some(1), Some(5_000))?
                as usize,
            detail_link_limit: env_int("MARK_DETAIL_LINK_LIMIT", 100, Some(1), Some(5_000))?
                as usize,
            detail_attachment_limit: env_int(
                "MARK_DETAIL_ATTACHMENT_LIMIT",
                200,
                Some(1),
                Some(5_000),
            )? as usize,
            max_highlight_chars: env_int(
                "MARK_MAX_HIGHLIGHT_CHARS",
                DEFAULT_MAX_HIGHLIGHT_CHARS as i64,
                Some(0),
                Some(10_000_000),
            )? as usize,
            collection_ranked_limit: env_int(
                "MARK_COLLECTION_RANKED_LIMIT",
                COLLECTION_RANKED_LIMIT as i64,
                Some(1),
                Some(100_000),
            )? as usize,
            max_extracted_text_chars: env_int(
                "MARK_MAX_EXTRACTED_TEXT_CHARS",
                5_000_000,
                Some(1_000),
                Some(100_000_000),
            )? as usize,
            max_pdf_pages: env_int("MARK_MAX_PDF_PAGES", 1_000, Some(1), Some(100_000))? as usize,
            source_overrides: HashMap::new(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn for_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            db_path: data_dir.join("mark.db"),
            uploads_dir: data_dir.join("uploads"),
            sources_file: data_dir.join("sources.toml"),
            data_dir,
            web_dir: None,
            pricing_file: None,
            host: "127.0.0.1".into(),
            port: 8765,
            enable_ask: false,
            copilot: None,
            ollama_url: "http://localhost:11434".into(),
            ollama_model: String::new(),
            ask_num_ctx_cap: 16384,
            ask_default_num_ctx: 8192,
            ask_reserve_output_tokens: 1024,
            ask_max_candidate_passages: 80,
            ask_per_session_passages: 2,
            ask_neighbor_turns: 1,
            ask_max_turn_chars: 4000,
            ask_neighbor_chars: 800,
            ask_source_excerpt_chars: 320,
            ask_recent_session_candidates: 20,
            ask_aggregate_session_limit: 12,
            ask_rerank: false,
            rerank_model: "Xenova/ms-marco-MiniLM-L-6-v2".into(),
            ask_min_rerank_score: -8.0,
            copilot_store_path: PathBuf::from("/nonexistent/session-store.db"),
            session_state_dir: PathBuf::from("/nonexistent/session-state"),
            resume_command: "copilot --resume {id}".into(),
            auto_sync: false,
            sync_interval: 20,
            sync_retry_base: 5.0,
            sync_retry_max: 300.0,
            embed_model: "builtin-hash".into(),
            hash_embed_dim: 256,
            embed_threads: 1,
            embed_batch_size: 64,
            max_chunk_chars: 2000,
            max_embed_chunks_per_session: 200,
            max_attachment_bytes: 2 * 1024 * 1024,
            max_upload_bytes: 100 * 1024 * 1024,
            detail_turn_page_size: 50,
            detail_inline_turn_chars: 1_000_000,
            detail_summary_chars: 2_000,
            detail_file_limit: 200,
            detail_link_limit: 100,
            detail_attachment_limit: 200,
            max_highlight_chars: DEFAULT_MAX_HIGHLIGHT_CHARS,
            collection_ranked_limit: COLLECTION_RANKED_LIMIT,
            max_extracted_text_chars: 5_000_000,
            max_pdf_pages: 1_000,
            source_overrides: HashMap::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(copilot) = &self.copilot {
            if !cfg!(feature = "copilot") {
                bail!("MARK_ENABLE_COPILOT requires a build with --features copilot");
            }
            if !self.enable_ask || !matches!(self.host.as_str(), "127.0.0.1" | "[::1]") {
                bail!(
                    "Copilot requires MARK_ENABLE_ASK=1 and a loopback MARK_HOST (127.0.0.1 or [::1])"
                );
            }
            if copilot.client_id.is_empty() {
                bail!("Copilot requires MARK_COPILOT_CLIENT_ID");
            }
            if !copilot.runtime.is_absolute() || !copilot.runtime.is_file() {
                bail!(
                    "MARK_COPILOT_RUNTIME must be an absolute path to the copilot-runtime executable"
                );
            }
        }
        if self.max_chunk_chars <= CHUNK_OVERLAP_CHARS {
            bail!(
                "MARK_MAX_CHUNK_CHARS must be greater than the {} character overlap",
                CHUNK_OVERLAP_CHARS
            );
        }
        if self.sync_retry_max < self.sync_retry_base {
            bail!("MARK_SYNC_RETRY_MAX must be >= MARK_SYNC_RETRY_BASE");
        }
        if self.ask_per_session_passages > self.ask_max_candidate_passages {
            bail!("MARK_ASK_PER_SESSION_PASSAGES must be <= MARK_ASK_MAX_CANDIDATE_PASSAGES");
        }
        if self.ask_reserve_output_tokens >= self.ask_num_ctx_cap {
            bail!("MARK_ASK_RESERVE_OUTPUT_TOKENS must be less than MARK_ASK_NUM_CTX_CAP");
        }
        let neighbor_pairs = self.ask_max_candidate_passages * (2 * self.ask_neighbor_turns + 1);
        if neighbor_pairs > 10_000 {
            bail!(
                "MARK_ASK_MAX_CANDIDATE_PASSAGES and MARK_ASK_NEIGHBOR_TURNS may select at most 10000 turn rows"
            );
        }
        Ok(())
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.uploads_dir)?;
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(())
    }

    pub fn resolve_source_config(&self, default: SourceConfig) -> SourceConfig {
        if let Some(explicit) = self.source_overrides.get(&default.key) {
            return explicit.clone();
        }
        let mut cfg = default;

        let file_sources = load_sources_file(&self.sources_file);
        if let Some(entry) = file_sources.get(&cfg.key).and_then(|v| v.as_table()) {
            if let Some(en) = entry.get("enabled").and_then(|v| v.as_bool()) {
                cfg.enabled = en;
            }
            if let Some(roots) = entry.get("roots").and_then(|v| v.as_array()) {
                let parsed: Vec<PathBuf> = roots
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(expand_tilde)
                    .collect();
                if !parsed.is_empty() {
                    cfg.roots = parsed;
                }
            }
            if let Some(lbl) = entry.get("label").and_then(|v| v.as_str())
                && !lbl.is_empty()
            {
                cfg.label = Some(lbl.to_string());
            }
            if let Some(opts) = entry.get("options").and_then(|v| v.as_table()) {
                for (k, v) in opts {
                    if let Ok(json_val) = serde_json::to_value(v) {
                        cfg.options.insert(k.clone(), json_val);
                    }
                }
            }
        }

        let key_up = cfg.key.to_uppercase();
        if let Ok(raw) = env::var(format!("MARK_SOURCE_{key_up}_ENABLED")) {
            cfg.enabled = !matches!(
                raw.trim().to_lowercase().as_str(),
                "0" | "" | "false" | "no" | "off"
            );
        }
        if let Ok(raw_roots) = env::var(format!("MARK_SOURCE_{key_up}_ROOTS")) {
            let roots: Vec<PathBuf> = env::split_paths(&raw_roots)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| expand_tilde(&p.to_string_lossy()))
                .collect();
            if !roots.is_empty() {
                cfg.roots = roots;
            }
        }

        cfg
    }
}

type SourcesCacheEntry = (PathBuf, SystemTime, toml::Table);
static SOURCES_TOML_CACHE: LazyLock<Mutex<Option<SourcesCacheEntry>>> =
    LazyLock::new(|| Mutex::new(None));

fn load_sources_file(path: &Path) -> toml::Table {
    let Ok(meta) = std::fs::metadata(path) else {
        return toml::Table::new();
    };
    let Ok(mtime) = meta.modified() else {
        return toml::Table::new();
    };
    if let Ok(guard) = SOURCES_TOML_CACHE.lock()
        && let Some((cached_path, cached_mtime, cached_table)) = guard.as_ref()
        && cached_path == path
        && *cached_mtime == mtime
    {
        return cached_table.clone();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return toml::Table::new();
    };
    let Ok(parsed) = text.parse::<toml::Table>() else {
        return toml::Table::new();
    };
    let sources = parsed
        .get("sources")
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_default();
    if let Ok(mut guard) = SOURCES_TOML_CACHE.lock() {
        *guard = Some((path.to_path_buf(), mtime, sources.clone()));
    }
    sources
}

fn editor_config_base() -> PathBuf {
    let home = home_dir();
    #[cfg(target_os = "macos")]
    {
        home.join("Library").join("Application Support")
    }
    #[cfg(target_os = "windows")]
    {
        env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Roaming"))
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".config"))
    }
}

fn candidate_storage_roots(subdir: &str) -> Vec<PathBuf> {
    let base = editor_config_base();
    ["Code", "Code - Insiders", "VSCodium"]
        .into_iter()
        .map(|variant| base.join(variant).join("User").join(subdir))
        .collect()
}

pub fn vscode_storage_roots() -> Vec<PathBuf> {
    candidate_storage_roots("workspaceStorage")
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

pub fn vscode_global_storage_roots() -> Vec<PathBuf> {
    candidate_storage_roots("globalStorage")
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

fn cursor_user_dirs() -> Vec<PathBuf> {
    let base = editor_config_base();
    ["Cursor", "Cursor Nightly"]
        .into_iter()
        .map(|v| base.join(v).join("User"))
        .collect()
}

pub fn cursor_global_db_paths() -> Vec<PathBuf> {
    cursor_user_dirs()
        .into_iter()
        .map(|u| u.join("globalStorage").join("state.vscdb"))
        .filter(|p| p.exists())
        .collect()
}

pub fn cursor_workspace_storage_roots() -> Vec<PathBuf> {
    cursor_user_dirs()
        .into_iter()
        .map(|u| u.join("workspaceStorage"))
        .filter(|p| p.exists())
        .collect()
}

pub fn claude_projects_roots() -> Vec<PathBuf> {
    if let Ok(base) = env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = base.trim();
        if !trimmed.is_empty() {
            return env::split_paths(trimmed)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| expand_tilde(&p.to_string_lossy()).join("projects"))
                .collect();
        }
    }
    vec![home_dir().join(".claude").join("projects")]
}
