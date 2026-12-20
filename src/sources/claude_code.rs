use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{Config, SourceConfig, claude_projects_roots};
use crate::model_pricing;
use crate::persist::{
    SessionInput, SessionMetrics, TurnInput, load_file_signatures, record_file_signature,
    write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, dedup_strings, derive_title, estimate_tokens,
    extract_code_blocks, extract_urls, file_mtime_ns, parse_iso, repo_from_cwd, tool_trace,
    ts_diff_seconds,
};

static SYSTEM_REMINDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap());
static TAG_UNWRAP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"</?(?:command-name|command-message|command-args|local-command-stdout|local-command-stderr|user-prompt-submit-hook)>",
    )
    .unwrap()
});

const FILE_WRITE_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit"];
const FILE_ARG_KEYS: &[&str] = &["file_path", "notebook_path", "path"];

fn tool_file_path(name: Option<&str>, args: Option<&Value>) -> Option<String> {
    let n = name?;
    if !FILE_WRITE_TOOLS.contains(&n) {
        return None;
    }
    let obj = args?.as_object()?;
    for key in FILE_ARG_KEYS {
        if let Some(s) = obj.get(*key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn block_text(block: &Value) -> String {
    if let Some(s) = block.as_str() {
        return s.to_string();
    }
    let Some(obj) = block.as_object() else {
        return String::new();
    };
    match obj.get("type").and_then(|v| v.as_str()) {
        Some("text") => obj
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        Some("tool_use") => format!(
            "\n\n{}\n\n",
            tool_trace(obj.get("name").and_then(|v| v.as_str()), obj.get("input"))
        ),
        Some("tool_result") => {
            let text = match obj.get("content") {
                Some(Value::Array(arr)) => arr.iter().map(block_text).collect::<Vec<_>>().join(" "),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                String::new()
            } else {
                let prefix: String = collapsed.chars().take(240).collect();
                format!("  ⮑ {prefix}\n")
            }
        }
        Some("image") => "[image]".into(),
        _ => String::new(),
    }
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(block_text)
            .collect::<String>()
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn has_real_text(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(arr)) => arr.iter().any(|b| {
            b.as_object().is_some_and(|o| {
                o.get("type").and_then(|v| v.as_str()) == Some("text")
                    && o.get("text")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
            })
        }),
        _ => false,
    }
}

fn clean_user_text(text: &str) -> String {
    let s = SYSTEM_REMINDER_RE.replace_all(text, " ");
    TAG_UNWRAP_RE.replace_all(&s, "").trim().to_string()
}

fn claude_turns(events: &[Map<String, Value>]) -> Vec<TurnInput> {
    let mut turns: Vec<TurnInput> = Vec::new();
    let mut commands = super::MessageCommands::default();
    let mut cur_user: Option<String> = None;
    let mut cur_asst: Vec<String> = Vec::new();
    let mut cur_thinking: Vec<String> = Vec::new();
    let mut cur_tools: Vec<String> = Vec::new();
    let mut cur_files: Vec<String> = Vec::new();
    let mut cur_ts: Option<String> = None;

    let flush = |turns: &mut Vec<TurnInput>,
                 cur_user: &mut Option<String>,
                 cur_asst: &mut Vec<String>,
                 cur_thinking: &mut Vec<String>,
                 cur_tools: &mut Vec<String>,
                 cur_files: &mut Vec<String>,
                 cur_ts: &mut Option<String>| {
        if cur_user.is_some() || !cur_asst.is_empty() {
            let asst = cur_asst.concat().trim().to_string();
            let user = cur_user.as_deref().unwrap_or("").trim().to_string();
            if !user.is_empty() || !asst.is_empty() {
                let code_blocks = extract_code_blocks(&asst);
                let urls = extract_urls(&format!("{user} {asst}"));
                turns.push(TurnInput {
                    turn_index: turns.len() as i64,
                    user_message: user,
                    assistant_response: asst,
                    thinking: cur_thinking.join("\n\n").trim().to_string(),
                    tools: dedup_strings(std::mem::take(cur_tools)),
                    timestamp: cur_ts.take(),
                    files: dedup_strings(std::mem::take(cur_files)),
                    urls,
                    code_blocks,
                });
            }
        }
        *cur_user = None;
        cur_asst.clear();
        cur_thinking.clear();
        cur_tools.clear();
        cur_files.clear();
        *cur_ts = None;
    };

    for ev in events {
        if ev
            .get("isSidechain")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let kind = ev.get("type").and_then(|v| v.as_str());
        let Some(msg) = ev.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        let content = msg.get("content");
        commands.observe(turns.len(), kind, content);
        let ts = ev
            .get("timestamp")
            .and_then(|v| v.as_str())
            .map(String::from);

        if kind == Some("user") {
            if ev.get("isMeta").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            if has_real_text(content) {
                flush(
                    &mut turns,
                    &mut cur_user,
                    &mut cur_asst,
                    &mut cur_thinking,
                    &mut cur_tools,
                    &mut cur_files,
                    &mut cur_ts,
                );
                cur_user = Some(clean_user_text(&content_text(content)));
                cur_ts = ts;
            } else {
                cur_asst.push(format!("\n{}", content_text(content)));
            }
        } else if kind == Some("assistant") {
            if cur_ts.is_none() {
                cur_ts = ts;
            }
            if let Some(Value::Array(arr)) = content {
                for b in arr {
                    let Some(bo) = b.as_object() else {
                        continue;
                    };
                    match bo.get("type").and_then(|v| v.as_str()) {
                        Some("thinking") => {
                            if let Some(th) = bo.get("thinking").and_then(|v| v.as_str())
                                && !th.trim().is_empty()
                            {
                                cur_thinking.push(th.trim().to_string());
                            }
                        }
                        Some("tool_use") => {
                            let nm = bo.get("name").and_then(|v| v.as_str());
                            if let Some(n) = nm {
                                cur_tools.push(n.to_string());
                            }
                            if let Some(fp) = tool_file_path(nm, bo.get("input")) {
                                cur_files.push(fp);
                            }
                        }
                        _ => {}
                    }
                }
            }
            cur_asst.push(format!("{}\n", content_text(content)));
        }
    }

    flush(
        &mut turns,
        &mut cur_user,
        &mut cur_asst,
        &mut cur_thinking,
        &mut cur_tools,
        &mut cur_files,
        &mut cur_ts,
    );
    commands.attach(&mut turns);
    turns
}

fn session_metrics(
    cfg: &Config,
    events: &[Map<String, Value>],
    turns: &[TurnInput],
) -> SessionMetrics {
    let mut inp = 0i64;
    let mut outp = 0i64;
    let mut model_counts: HashMap<String, usize> = HashMap::new();
    let mut usage_by_model: HashMap<Option<String>, [i64; 5]> = HashMap::new();

    for ev in events {
        if ev.get("type").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        let Some(msg) = ev.get("message").and_then(|v| v.as_object()) else {
            continue;
        };
        let event_model = msg
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && *s != "<synthetic>")
            .map(String::from);
        if let Some(ref em) = event_model {
            *model_counts.entry(em.clone()).or_insert(0) += 1;
        }
        if let Some(usage) = msg.get("usage").and_then(|v| v.as_object()) {
            let u_in = usage
                .get("input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let u_out = usage
                .get("output_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let u_read = usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let u_write = usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let u_write_1h = usage
                .get("cache_creation")
                .and_then(|v| v.get("ephemeral_1h_input_tokens"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let totals = usage_by_model.entry(event_model).or_insert([0; 5]);
            totals[0] += u_in;
            totals[1] += u_out;
            totals[2] += u_read;
            totals[3] += u_write;
            totals[4] += u_write_1h;
            inp += u_in;
            outp += u_out;
        }
    }

    let model = model_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(m, _)| m);
    let estimated = inp == 0 && outp == 0;
    let cost = if estimated {
        inp = turns.iter().map(|t| estimate_tokens(&t.user_message)).sum();
        outp = turns
            .iter()
            .map(|t| estimate_tokens(&t.assistant_response))
            .sum();
        model_pricing::compute_cost(
            model.as_deref(),
            cfg.pricing_file.as_deref(),
            inp,
            outp,
            0,
            0,
            true,
            0,
            true,
        )
    } else {
        let sum: f64 = usage_by_model
            .iter()
            .map(|(um, totals)| {
                let m = um.as_deref().or(model.as_deref());
                model_pricing::compute_cost(
                    m,
                    cfg.pricing_file.as_deref(),
                    totals[0],
                    totals[1],
                    totals[2],
                    (totals[3] - totals[4]).max(0),
                    false,
                    totals[4],
                    false,
                )
            })
            .sum();
        (sum * 10_000.0).round() / 10_000.0
    };

    let stamps: Vec<&str> = turns
        .iter()
        .filter_map(|t| t.timestamp.as_deref())
        .collect();
    let duration = if stamps.len() >= 2 {
        ts_diff_seconds(Some(stamps[0]), Some(stamps[stamps.len() - 1]))
    } else {
        None
    };

    SessionMetrics {
        duration_seconds: duration,
        model,
        input_tokens: Some(inp),
        output_tokens: Some(outp),
        premium_requests: None,
        aiu: None,
        est_cost_usd: Some(cost),
        tokens_estimated: if estimated { 1 } else { 0 },
    }
}

fn bounds(stamps: &[String]) -> (Option<String>, Option<String>) {
    let mut dated: Vec<_> = stamps
        .iter()
        .filter_map(|s| parse_iso(Some(s)).map(|dt| (dt, s.clone())))
        .collect();
    if dated.is_empty() {
        return (None, None);
    }
    dated.sort_by_key(|(dt, _)| *dt);
    (
        Some(dated.first().unwrap().1.clone()),
        Some(dated.last().unwrap().1.clone()),
    )
}

pub fn parse_transcript(cfg: &Config, path: &Path) -> Option<SessionInput> {
    let raw = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let mut events: Vec<Map<String, Value>> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
            events.push(obj);
        }
    }
    if events.is_empty() {
        return None;
    }
    let turns = claude_turns(&events);
    if turns.is_empty() {
        return None;
    }
    let cwd = events.iter().find_map(|ev| {
        ev.get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    });
    let stamps: Vec<String> = events
        .iter()
        .filter_map(|ev| {
            ev.get("timestamp")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .collect();
    let (created, updated) = bounds(&stamps);
    let title = events
        .iter()
        .rev()
        .find_map(|ev| {
            if ev.get("type").and_then(|v| v.as_str()) == Some("summary") {
                ev.get("summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            } else {
                None
            }
        })
        .unwrap_or_else(|| derive_title(&turns));
    let session_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let metrics = session_metrics(cfg, &events, &turns);

    Some(SessionInput {
        id: format!("claude-code-{session_id}"),
        source: "claude-code".into(),
        source_adapter: Some("claude_code".into()),
        title,
        workspace_id: None,
        repository: repo_from_cwd(None, cwd.as_deref()),
        repo_path: cwd,
        requester: None,
        responder: Some("Claude Code".into()),
        created_at: created.clone(),
        updated_at: updated.or(created),
        source_path: Some(path.to_string_lossy().into_owned()),
        content_hash: hex::encode(Sha256::digest(&raw)),
        turns,
        metrics,
        extra_files: Vec::new(),
        attachments: Vec::new(),
    })
}

fn iter_transcripts(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(dirs) = fs::read_dir(root) else {
            continue;
        };
        for dir in dirs.flatten() {
            if !dir.path().is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(dir.path()) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

pub struct ClaudeCodeSource;

impl WatchedSource for ClaudeCodeSource {
    fn key(&self) -> &'static str {
        "claude_code"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["claude-code"]
    }

    fn default_config(&self, _cfg: &Config) -> SourceConfig {
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: claude_projects_roots(),
            label: Some("Claude Code".into()),
            options: HashMap::new(),
        }
    }

    fn fingerprint(&self, _cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let mut count = 0usize;
        let mut newest: i128 = 0;
        for f in iter_transcripts(&scfg.roots) {
            if let Ok(st) = fs::metadata(&f) {
                count += 1;
                let m = file_mtime_ns(&st);
                if m > newest {
                    newest = m;
                }
            }
        }
        Ok(format!("cc:{count}:{newest}"))
    }

    fn ingest(
        &self,
        conn: &Connection,
        existing: &HashMap<String, String>,
        cfg: &Config,
        scfg: &SourceConfig,
        rebuild: bool,
        progress: Option<ProgressCb<'_>>,
    ) -> Result<IngestCounts> {
        let sigs = load_file_signatures(conn, "cc:")?;
        let mut counts = IngestCounts::default();
        let mut to_parse: Vec<(PathBuf, String, String)> = Vec::new();

        for path in iter_transcripts(&scfg.roots) {
            let Ok(st) = fs::metadata(&path) else {
                continue;
            };
            let sp = path.to_string_lossy().into_owned();
            let sig = format!("{}:{}", file_mtime_ns(&st), st.len());
            let key = format!("cc:{sp}");
            if !rebuild && sigs.get(&key).map(String::as_str) == Some(sig.as_str()) {
                counts.skipped += 1;
                continue;
            }
            to_parse.push((path, key, sig));
        }

        let parsed: Vec<(String, String, Option<SessionInput>)> = to_parse
            .into_par_iter()
            .map(|(path, key, sig)| {
                let s = parse_transcript(cfg, &path);
                (key, sig, s)
            })
            .collect();

        let mut seen = 0usize;
        for (key, sig, session_opt) in parsed {
            record_file_signature(conn, &key, &sig)?;
            let Some(session) = session_opt else {
                continue;
            };
            let prior = existing.get(&session.id);
            if !rebuild && prior.is_some_and(|h| h == &session.content_hash) {
                counts.skipped += 1;
                continue;
            }
            write_session_tx(conn, cfg, &session)?;
            if prior.is_none() {
                counts.added += 1;
            } else {
                counts.updated += 1;
            }
            seen += 1;
            if let Some(cb) = progress
                && seen.is_multiple_of(50)
            {
                cb(&format!("Indexed {seen} Claude Code sessions..."));
            }
        }
        Ok(counts)
    }
}
