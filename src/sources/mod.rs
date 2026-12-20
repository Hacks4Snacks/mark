pub mod chatgpt;
pub mod claude_code;
pub mod cline;
pub mod copilot_cli;
pub mod copilot_memory;
pub mod cursor;
pub mod grok;
pub mod vscode;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::config::{Config, SourceConfig, home_dir};
use crate::model_pricing;
use crate::persist::{CodeBlockInput, SessionInput, SessionMetrics, TurnInput};

pub static FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```([\w+-]*)\n(.*?)```").unwrap());
pub static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://[^\s)>\]]+").unwrap());
static PATCH_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*\*\s+(?:Update|Add|Delete|Move)\s+File:\s*(.+)").unwrap());

const TRACE_FILE_KEYS: &[&str] = &["filePath", "file_path", "target_file", "filename", "uri"];
const TRACE_TEXT_KEYS: &[&str] = &[
    "command",
    "query",
    "pattern",
    "regex",
    "url",
    "question",
    "action",
    "description",
    "prompt",
];

#[derive(Debug, Default, Clone, Copy)]
pub struct IngestCounts {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
}

impl IngestCounts {
    pub fn add_assign(&mut self, other: IngestCounts) {
        self.added += other.added;
        self.updated += other.updated;
        self.skipped += other.skipped;
    }
}

pub type ProgressCb<'a> = &'a (dyn Fn(&str) + Send + Sync);

pub trait WatchedSource: Send + Sync {
    fn key(&self) -> &'static str;
    fn row_sources(&self) -> &'static [&'static str];
    fn default_config(&self, cfg: &Config) -> SourceConfig;
    fn fingerprint(&self, cfg: &Config, scfg: &SourceConfig) -> Result<String>;
    fn ingest(
        &self,
        conn: &Connection,
        existing: &HashMap<String, String>,
        cfg: &Config,
        scfg: &SourceConfig,
        rebuild: bool,
        progress: Option<ProgressCb<'_>>,
    ) -> Result<IngestCounts>;
}

pub trait ImportSource: Send + Sync {
    fn key(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn detect(&self, filename: &str, data: &[u8]) -> bool;
    fn parse_export(&self, cfg: &Config, data: &[u8]) -> Vec<SessionInput>;
}

pub fn watched_sources() -> Vec<Box<dyn WatchedSource>> {
    vec![
        Box::new(vscode::VSCodeSource),
        Box::new(copilot_cli::CopilotCliSource),
        Box::new(copilot_memory::CopilotMemorySource),
        Box::new(cline::ClineSource),
        Box::new(cursor::CursorSource),
        Box::new(claude_code::ClaudeCodeSource),
    ]
}

pub fn import_sources() -> Vec<Box<dyn ImportSource>> {
    vec![Box::new(chatgpt::ChatGptSource), Box::new(grok::GrokSource)]
}

pub fn file_mtime_ns(meta: &fs::Metadata) -> i128 {
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

pub fn file_ctime_ns(meta: &fs::Metadata) -> i128 {
    (meta.ctime() as i128) * 1_000_000_000 + (meta.ctime_nsec() as i128)
}

pub fn snapshot_sqlite(cfg: &Config, src: &Path, dest: &Path) -> Result<PathBuf> {
    cfg.ensure_dirs()?;
    cleanup_snapshot(dest);
    let ro_res = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    );
    if let Ok(source_conn) = ro_res
        && let Ok(mut target_conn) = Connection::open(dest)
    {
        let backup_res =
            rusqlite::backup::Backup::new(&source_conn, &mut target_conn).and_then(|b| {
                loop {
                    match b.step(16_384)? {
                        rusqlite::backup::StepResult::Done => return Ok(()),
                        rusqlite::backup::StepResult::More => continue,
                        _ => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            });
        if backup_res.is_ok() {
            return Ok(dest.to_path_buf());
        }
    }
    // Fallback for WAL databases on read-only bind mounts.
    cleanup_snapshot(dest);
    for suffix in ["", "-wal"] {
        let s = PathBuf::from(format!("{}{suffix}", src.display()));
        if s.exists() {
            let d = PathBuf::from(format!("{}{suffix}", dest.display()));
            fs::copy(&s, &d)?;
        }
    }
    Ok(dest.to_path_buf())
}

pub fn cleanup_snapshot(dest: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", dest.display()));
        let _ = fs::remove_file(p);
    }
}

pub fn epoch_ms_to_iso(ms: i64) -> Option<String> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.to_rfc3339())
}

pub fn epoch_ms_val_to_iso(val: Option<&Value>) -> Option<String> {
    let v = val?;
    let ms = v
        .as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))?;
    epoch_ms_to_iso(ms)
}

pub fn parse_iso(ts: Option<&str>) -> Option<DateTime<Utc>> {
    let s = ts?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(naive.and_utc());
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some(naive.and_utc());
    }
    None
}

pub fn ts_diff_seconds(a: Option<&str>, b: Option<&str>) -> Option<f64> {
    let da = parse_iso(a)?;
    let db = parse_iso(b)?;
    Some((db - da).num_milliseconds().max(0) as f64 / 1000.0)
}

pub fn turns_duration(turns: &[TurnInput]) -> Option<f64> {
    let mut first: Option<&str> = None;
    let mut last: Option<&str> = None;
    let mut count = 0usize;
    for t in turns {
        if let Some(ts) = t.timestamp.as_deref() {
            if first.is_none() {
                first = Some(ts);
            }
            last = Some(ts);
            count += 1;
        }
    }
    if count >= 2 {
        ts_diff_seconds(first, last)
    } else {
        None
    }
}

pub fn uri_to_path(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        if let Some(rest) = s.strip_prefix("file://") {
            return Some(
                urlencoding::decode(rest)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| rest.to_string()),
            );
        }
        if !s.contains("://") {
            return Some(
                urlencoding::decode(s)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| s.to_string()),
            );
        }
        return Some(s.to_string());
    }
    if let Some(obj) = v.as_object() {
        for key in ["fsPath", "path", "external"] {
            if let Some(s) = obj.get(key).and_then(|x| x.as_str())
                && !s.is_empty()
            {
                return Some(
                    urlencoding::decode(s)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| s.to_string()),
                );
            }
        }
        if let Some(inner) = obj.get("uri") {
            return uri_to_path(Some(inner));
        }
    }
    None
}

pub fn uri_str_to_path(s: &str) -> Option<String> {
    uri_to_path(Some(&Value::String(s.to_string())))
}

pub fn friendly_repo(path: Option<&str>) -> Option<String> {
    let p = path?.trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

pub fn repo_from_cwd(repository: Option<&str>, cwd: Option<&str>) -> Option<String> {
    if let Some(r) = repository.filter(|s| !s.is_empty()) {
        return r
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    let c = cwd?;
    if c.is_empty() || c.contains("/.paperclip/") {
        return None;
    }
    let trimmed = c.trim_end_matches('/');
    if trimmed == home_dir().to_string_lossy() {
        return None;
    }
    trimmed
        .split('/')
        .rev()
        .find(|p| !p.is_empty())
        .map(String::from)
}

pub fn tool_call_label(args: Option<&Value>) -> String {
    let Some(v) = args else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        if let Some(cap) = PATCH_FILE_RE.captures(s) {
            let p = cap[1].trim();
            return uri_str_to_path(p).unwrap_or_else(|| p.to_string());
        }
        return String::new();
    }
    let Some(obj) = v.as_object() else {
        return String::new();
    };
    for key in TRACE_FILE_KEYS {
        if let Some(s) = obj.get(*key).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return uri_str_to_path(trimmed).unwrap_or_else(|| trimmed.to_string());
            }
        }
    }
    for key in TRACE_TEXT_KEYS {
        if let Some(s) = obj.get(*key).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Some(s) = obj.get("path").and_then(|x| x.as_str()) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return uri_str_to_path(trimmed).unwrap_or_else(|| trimmed.to_string());
        }
    }
    String::new()
}

fn code_fence(content: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            if run > longest {
                longest = run;
            }
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

pub fn tool_trace(name: Option<&str>, args: Option<&Value>) -> String {
    let name = name.filter(|s| !s.is_empty()).unwrap_or("tool");
    let label = tool_call_label(args);
    if label.is_empty() {
        return format!("`▷ {name}`");
    }
    if !label.contains('\n') {
        return format!("`▷ {name}` {label}");
    }
    let fence = code_fence(&label);
    format!("`▷ {name}`\n{fence}\n{label}\n{fence}")
}

pub fn extract_code_blocks(text: &str) -> Vec<CodeBlockInput> {
    FENCE_RE
        .captures_iter(text)
        .map(|cap| {
            let lang = cap[1].trim();
            CodeBlockInput {
                language: if lang.is_empty() {
                    None
                } else {
                    Some(lang.to_string())
                },
                content: cap[2].trim().to_string(),
            }
        })
        .collect()
}

pub fn extract_urls(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in URL_RE.find_iter(text) {
        let u = m
            .as_str()
            .trim_end_matches(['.', ',', ')', ';'])
            .to_string();
        if seen.insert(u.clone()) {
            out.push(u);
        }
    }
    out
}

pub fn dedup_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub fn estimate_tokens(text: &str) -> i64 {
    (text.chars().count() / 4) as i64
}

pub fn estimate_metrics(cfg: &Config, turns: &[TurnInput]) -> SessionMetrics {
    let inp: i64 = turns.iter().map(|t| estimate_tokens(&t.user_message)).sum();
    let outp: i64 = turns
        .iter()
        .map(|t| estimate_tokens(&t.assistant_response))
        .sum();
    let cost = model_pricing::compute_cost(
        None,
        cfg.pricing_file.as_deref(),
        inp,
        outp,
        0,
        0,
        true,
        0,
        true,
    );
    SessionMetrics {
        duration_seconds: turns_duration(turns),
        model: None,
        input_tokens: Some(inp),
        output_tokens: Some(outp),
        premium_requests: None,
        aiu: None,
        est_cost_usd: Some(cost),
        tokens_estimated: 1,
    }
}

pub fn derive_title(turns: &[TurnInput]) -> String {
    for t in turns {
        let msg = t.user_message.trim();
        if !msg.is_empty() {
            for line in msg.lines() {
                let cleaned = line
                    .trim()
                    .trim_start_matches(['#', '>', '*', '-', '•', ' '])
                    .trim();
                if !cleaned.is_empty() {
                    if cleaned.chars().count() > 90 {
                        let prefix: String = cleaned.chars().take(90).collect();
                        return format!("{prefix}...");
                    }
                    return cleaned.to_string();
                }
            }
        }
    }
    "Untitled session".into()
}
