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
use crate::persist::{CodeBlockInput, SessionInput, SessionMetrics, TurnInput, UsagePart};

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
    let name = repository.and_then(|raw| {
        let raw = raw.trim().trim_end_matches('/');
        if raw.contains("://") {
            let remote = reqwest::Url::parse(raw).ok()?;
            let path = remote.path().trim_end_matches('/').trim_end_matches(".git");
            return Some(format!("{}{path}", remote.host_str()?));
        }
        let name = raw.trim_end_matches(".git");
        if let Some((_, remote)) = name.split_once('@')
            && let Some((host, path)) = remote.split_once(':')
        {
            return Some(format!("{host}/{path}"));
        }
        (!name.is_empty()).then(|| name.to_owned())
    });
    if name.as_ref().is_some_and(|value| value.contains('/')) {
        return name;
    }
    cwd.map(|path| path.trim().trim_end_matches('/'))
        .filter(|path| {
            !path.is_empty()
                && !path.contains("/.paperclip/")
                && *path != home_dir().to_string_lossy()
        })
        .map(String::from)
        .or(name)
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

#[derive(Default)]
struct MessageCommands {
    calls: Vec<(usize, CodeBlockInput)>,
    indices: HashMap<String, usize>,
}

impl MessageCommands {
    fn observe(&mut self, turn: usize, role: Option<&str>, content: Option<&Value>) {
        let Some(blocks) = content.and_then(Value::as_array) else {
            return;
        };
        for block in blocks {
            match (role, block["type"].as_str()) {
                (Some("assistant"), Some("tool_use")) => {
                    let Some(mut command) = block["name"]
                        .as_str()
                        .and_then(|name| tool_command(name, &block["input"], None))
                    else {
                        continue;
                    };
                    if let Some(id) = block["id"].as_str().filter(|id| !id.is_empty()) {
                        if let Some(prior) = self.indices.insert(id.to_string(), self.calls.len()) {
                            self.calls[prior].1.command_status = Some("unknown");
                        } else {
                            command.command_status = None;
                        }
                    }
                    self.calls.push((turn, command));
                }
                (Some("user"), Some("tool_result")) => {
                    if let Some(index) = block["tool_use_id"]
                        .as_str()
                        .and_then(|id| self.indices.get(id))
                    {
                        let status = &mut self.calls[*index].1.command_status;
                        let success = tool_result_success(block);
                        *status = Some(if status.is_some() {
                            "unknown"
                        } else {
                            command_status(success)
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn attach(self, turns: &mut [TurnInput]) {
        for (index, mut command) in self.calls {
            if let Some(turn) = turns.get_mut(index) {
                command.command_status.get_or_insert("unknown");
                attach_command(turn, command);
            }
        }
    }
}

fn tool_command(name: &str, args: &Value, success: Option<bool>) -> Option<CodeBlockInput> {
    let language = match name.to_ascii_lowercase().as_str() {
        "bash" => "bash",
        "powershell" | "pwsh" => "powershell",
        "sh" | "shell" | "zsh" | "run_in_terminal" | "run_terminal_cmd" | "execute_command"
        | "run_command" | "shell_command" => "shell",
        _ => return None,
    };
    let line = &args["commandLine"];
    let content = args["command"]
        .as_str()
        .or_else(|| line.as_str())
        .or_else(|| line["userEdited"].as_str())
        .or_else(|| line["toolEdited"].as_str())
        .or_else(|| line["original"].as_str())?
        .trim();
    if content.is_empty() {
        return None;
    }
    Some(CodeBlockInput {
        language: Some(language.to_string()),
        content: content.to_string(),
        command_status: Some(command_status(success)),
    })
}

fn tool_result_success(result: &Value) -> Option<bool> {
    let mut signals = [result, &result["result"], &result["terminalCommandState"]]
        .into_iter()
        .flat_map(|record| {
            [
                record["exitCode"].as_i64().map(|code| code == 0),
                record["success"].as_bool(),
                record["is_error"].as_bool().map(|error| !error),
            ]
        })
        .flatten();
    let first = signals.next()?;
    signals.all(|signal| signal == first).then_some(first)
}

fn command_status(success: Option<bool>) -> &'static str {
    match success {
        Some(true) => "succeeded",
        Some(false) => "failed",
        None => "unknown",
    }
}

fn attach_command(turn: &mut TurnInput, command: CodeBlockInput) {
    if command.content.contains('\n')
        && let Some(index) = turn
            .code_blocks
            .iter()
            .rposition(|block| block.language.is_none() && block.content == command.content)
    {
        turn.code_blocks.remove(index);
    }
    turn.code_blocks.push(command);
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
                command_status: None,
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

fn named_model(raw: &str) -> Option<&str> {
    let name = raw.trim().rsplit('/').next()?.trim();
    match name.to_ascii_lowercase().as_str() {
        "" | "auto" | "auto-select" | "automatic" | "default" | "unknown" | "(unknown)"
        | "<synthetic>" => None,
        _ => Some(name),
    }
}

fn model_id(value: &Value) -> Option<&str> {
    named_model(value.as_str()?)
}

fn recorded_model(fields: &serde_json::Map<String, Value>) -> Option<&str> {
    let info = fields.get("modelInfo").and_then(Value::as_object);
    fields.get("resolvedModel").and_then(model_id).or_else(|| {
        info.into_iter().chain([fields]).find_map(|record| {
            ["modelId", "model_id", "modelName", "model", "apiModelId"]
                .iter()
                .find_map(|key| record.get(*key).and_then(model_id))
        })
    })
}

fn turn_usage(turn: &TurnInput, input: Option<i64>, output: Option<i64>) -> UsagePart {
    UsagePart {
        input_tokens: input.unwrap_or_else(|| estimate_tokens(&turn.user_message)),
        output_tokens: output.unwrap_or_else(|| estimate_tokens(&turn.assistant_response)),
        input_estimated: input.is_none(),
        output_estimated: output.is_none(),
        ..UsagePart::default()
    }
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
        usage: Vec::new(),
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
