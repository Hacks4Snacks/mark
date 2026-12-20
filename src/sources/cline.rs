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

use crate::config::{Config, SourceConfig, cline_family_sources, vscode_global_storage_roots};
use crate::model_pricing;
use crate::persist::{
    SessionInput, SessionMetrics, TurnInput, load_file_signatures, record_file_signature,
    write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, epoch_ms_to_iso, epoch_ms_val_to_iso, estimate_tokens,
    extract_code_blocks, extract_urls, file_mtime_ns, parse_iso, repo_from_cwd, tool_trace,
    ts_diff_seconds,
};

static ENV_DETAILS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<environment_details>.*?</environment_details>").unwrap());
static TAG_UNWRAP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?(?:task|user_message|feedback|answer|thinking)>").unwrap());
static CWD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Current Working Directory \(([^)]+)\)").unwrap());
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());

fn cline_source_name(ext_id: &str, ext_map: &HashMap<String, String>) -> String {
    if let Some(mapped) = ext_map.get(ext_id) {
        return mapped.clone();
    }
    let base = ext_id.rsplit('.').next().unwrap_or(ext_id).to_lowercase();
    let slug = NON_ALNUM_RE.replace_all(&base, "-");
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "agent".into()
    } else {
        trimmed.to_string()
    }
}

fn clean_user_text(text: &str) -> String {
    let s = ENV_DETAILS_RE.replace_all(text, " ");
    TAG_UNWRAP_RE.replace_all(&s, "").trim().to_string()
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

fn cline_turns(messages: &[Value]) -> Vec<TurnInput> {
    let mut turns: Vec<TurnInput> = Vec::new();
    let mut commands = super::MessageCommands::default();
    let mut cur_user: Option<String> = None;
    let mut cur_asst: Vec<String> = Vec::new();
    let mut cur_ts: Option<Value> = None;

    let flush = |turns: &mut Vec<TurnInput>,
                 cur_user: &mut Option<String>,
                 cur_asst: &mut Vec<String>,
                 cur_ts: &mut Option<Value>| {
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
                    thinking: String::new(),
                    tools: Vec::new(),
                    timestamp: epoch_ms_val_to_iso(cur_ts.as_ref()),
                    files: Vec::new(),
                    urls,
                    code_blocks,
                });
            }
        }
        *cur_user = None;
        cur_asst.clear();
        *cur_ts = None;
    };

    for m in messages {
        let Some(obj) = m.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(|v| v.as_str());
        let content = obj.get("content");
        commands.observe(turns.len(), role, content);
        let ts = obj.get("ts").cloned();
        if role == Some("user") && has_real_text(content) {
            flush(&mut turns, &mut cur_user, &mut cur_asst, &mut cur_ts);
            cur_user = Some(clean_user_text(&content_text(content)));
            cur_ts = ts;
        } else if role == Some("user") {
            cur_asst.push(format!("\n{}", content_text(content)));
        } else if role == Some("assistant") {
            if cur_ts.is_none() {
                cur_ts = ts;
            }
            cur_asst.push(format!("{}\n", content_text(content)));
        }
    }
    flush(&mut turns, &mut cur_user, &mut cur_asst, &mut cur_ts);
    commands.attach(&mut turns);
    turns
}

fn val_to_i64(v: Option<&Value>) -> i64 {
    let Some(val) = v else {
        return 0;
    };
    val.as_i64()
        .or_else(|| val.as_f64().map(|f| f as i64))
        .or_else(|| {
            val.as_str()
                .and_then(|s| s.parse::<f64>().ok().map(|f| f as i64))
        })
        .unwrap_or(0)
}

fn val_to_f64(v: Option<&Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    val.as_f64()
        .or_else(|| val.as_i64().map(|i| i as f64))
        .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
        .unwrap_or(0.0)
}

fn parse_cline_task(cfg: &Config, task_dir: &Path, source: &str) -> Option<SessionInput> {
    let raw = fs::read(task_dir.join("api_conversation_history.json")).ok()?;
    let messages: Vec<Value> = serde_json::from_slice(&raw).ok()?;
    if messages.is_empty() {
        return None;
    }
    let turns = cline_turns(&messages);
    if turns.is_empty() {
        return None;
    }

    let history: Map<String, Value> = fs::read_to_string(task_dir.join("history_item.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let ui: Vec<Value> = fs::read_to_string(task_dir.join("ui_messages.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let payloads: Vec<Map<String, Value>> = ui
        .iter()
        .filter_map(|m| {
            let obj = m.as_object()?;
            if obj.get("say").and_then(|v| v.as_str()) != Some("api_req_started") {
                return None;
            }
            let text = obj.get("text").and_then(|v| v.as_str())?;
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.as_object().cloned())
        })
        .collect();

    let model = {
        let mut counts: HashMap<String, usize> = HashMap::new();
        if let Ok(tm_raw) = fs::read_to_string(task_dir.join("task_metadata.json"))
            && let Ok(tm) = serde_json::from_str::<Value>(&tm_raw)
            && let Some(arr) = tm.get("model_usage").and_then(|v| v.as_array())
        {
            for u in arr {
                if let Some(mid) = u.get("model_id").and_then(|v| v.as_str()) {
                    *counts.entry(mid.to_string()).or_insert(0) += 1;
                }
            }
        }
        if let Some((m, _)) = counts.into_iter().max_by_key(|(_, c)| *c) {
            Some(m.split_once('/').map(|(_, r)| r.to_string()).unwrap_or(m))
        } else if let Some(acn) = history
            .get("apiConfigName")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
        {
            Some(acn.to_string())
        } else {
            payloads.iter().find_map(|p| {
                for key in ["model", "apiModelId", "modelId"] {
                    if let Some(s) = p.get(key).and_then(|v| v.as_str()).map(str::trim)
                        && !s.is_empty()
                    {
                        return Some(
                            s.split_once('/')
                                .map(|(_, r)| r.to_string())
                                .unwrap_or_else(|| s.to_string()),
                        );
                    }
                }
                None
            })
        }
    };

    let workspace = history
        .get("workspace")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            messages.iter().find_map(|m| {
                let txt = content_text(m.get("content"));
                CWD_RE.captures(&txt).map(|c| c[1].trim().to_string())
            })
        });

    let raw_title = history
        .get("task")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&turns[0].user_message)
        .trim();
    let title: String = raw_title
        .lines()
        .next()
        .unwrap_or("Untitled")
        .chars()
        .take(90)
        .collect();
    let title = if title.is_empty() {
        "Untitled".into()
    } else {
        title
    };

    let mut tokens_in = val_to_i64(history.get("tokensIn"));
    let mut tokens_out = val_to_i64(history.get("tokensOut"));
    let mut cache_r = val_to_i64(history.get("cacheReads"));
    let mut cache_w = val_to_i64(history.get("cacheWrites"));
    let mut cost = val_to_f64(history.get("totalCost"));

    if tokens_in == 0 && tokens_out == 0 && !payloads.is_empty() {
        let mut ui_cost = 0.0;
        for j in &payloads {
            tokens_in += val_to_i64(j.get("tokensIn"));
            tokens_out += val_to_i64(j.get("tokensOut"));
            cache_r += val_to_i64(j.get("cacheReads"));
            cache_w += val_to_i64(j.get("cacheWrites"));
            ui_cost += val_to_f64(j.get("cost"));
        }
        if cost == 0.0 {
            cost = ui_cost;
        }
    }
    let estimated = tokens_in == 0 && tokens_out == 0;
    if estimated {
        tokens_in = turns.iter().map(|t| estimate_tokens(&t.user_message)).sum();
        tokens_out = turns
            .iter()
            .map(|t| estimate_tokens(&t.assistant_response))
            .sum();
    }
    if cost == 0.0 {
        cost = model_pricing::compute_cost(
            model.as_deref(),
            cfg.pricing_file.as_deref(),
            tokens_in,
            tokens_out,
            cache_r,
            cache_w,
            false,
            0,
            true,
        );
    }

    let stamps: Vec<&str> = turns
        .iter()
        .filter_map(|t| t.timestamp.as_deref())
        .collect();
    let mut epochs: Vec<i64> = Vec::new();
    let dir_name = task_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Ok(ms) = dir_name.parse::<i64>() {
        epochs.push(ms);
    }
    if let Some(ts) = history
        .get("ts")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
    {
        epochs.push(ts);
    }
    for m in &ui {
        if let Some(ts) = m
            .get("ts")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        {
            epochs.push(ts);
        }
    }
    for s in &stamps {
        if let Some(dt) = parse_iso(Some(s)) {
            epochs.push(dt.timestamp_millis());
        }
    }

    let (created, updated) = if !epochs.is_empty() {
        (
            epoch_ms_to_iso(*epochs.iter().min().unwrap()),
            epoch_ms_to_iso(*epochs.iter().max().unwrap()),
        )
    } else {
        (
            stamps.first().map(|s| (*s).to_string()),
            stamps.last().map(|s| (*s).to_string()),
        )
    };

    let duration = if stamps.len() >= 2 {
        ts_diff_seconds(Some(stamps[0]), Some(stamps[stamps.len() - 1]))
    } else {
        ts_diff_seconds(created.as_deref(), updated.as_deref())
    };

    Some(SessionInput {
        id: format!("{source}-{dir_name}"),
        source: source.to_string(),
        source_adapter: Some("cline".into()),
        title,
        workspace_id: None,
        repository: repo_from_cwd(None, workspace.as_deref()),
        repo_path: workspace,
        requester: None,
        responder: Some(source.to_string()),
        created_at: created,
        updated_at: updated,
        source_path: Some(task_dir.to_string_lossy().into_owned()),
        content_hash: hex::encode(Sha256::digest(&raw)),
        turns,
        metrics: SessionMetrics {
            duration_seconds: duration,
            model,
            input_tokens: Some(tokens_in),
            output_tokens: Some(tokens_out),
            premium_requests: None,
            aiu: None,
            est_cost_usd: Some((cost * 10_000.0).round() / 10_000.0),
            tokens_estimated: if estimated { 1 } else { 0 },
        },
        extra_files: Vec::new(),
        attachments: Vec::new(),
    })
}

fn iter_cline_task_dirs(
    roots: &[PathBuf],
    ext_map: &HashMap<String, String>,
) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for gs in roots {
        let Ok(exts) = fs::read_dir(gs) else {
            continue;
        };
        for ext in exts.flatten() {
            let tasks_dir = ext.path().join("tasks");
            if !tasks_dir.is_dir() {
                continue;
            }
            let ext_name = ext.file_name().to_string_lossy().into_owned();
            let source = cline_source_name(&ext_name, ext_map);
            let Ok(tasks) = fs::read_dir(&tasks_dir) else {
                continue;
            };
            for t in tasks.flatten() {
                let p = t.path();
                if p.is_dir() && p.join("api_conversation_history.json").exists() {
                    out.push((p, source.clone()));
                }
            }
        }
    }
    out
}

pub struct ClineSource;

impl WatchedSource for ClineSource {
    fn key(&self) -> &'static str {
        "cline"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["cline", "kilocode", "roo", "zoocode"]
    }

    fn default_config(&self, _cfg: &Config) -> SourceConfig {
        let mut opts = HashMap::new();
        opts.insert("extensions".into(), Value::Object(Map::new()));
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: vscode_global_storage_roots(),
            label: Some("Coding agents (Cline family)".into()),
            options: opts,
        }
    }

    fn fingerprint(&self, _cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let ext_map = cline_family_sources();
        let mut count = 0usize;
        let mut newest: i128 = 0;
        for (task_dir, _) in iter_cline_task_dirs(&scfg.roots, &ext_map) {
            if let Ok(st) = fs::metadata(task_dir.join("api_conversation_history.json")) {
                count += 1;
                let m = file_mtime_ns(&st);
                if m > newest {
                    newest = m;
                }
            }
        }
        Ok(format!("ag:{count}:{newest}"))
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
        let mut ext_map = cline_family_sources();
        if let Some(obj) = scfg.options.get("extensions").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    ext_map.insert(k.clone(), s.to_string());
                }
            }
        }
        let sigs = load_file_signatures(conn, "")?;
        let mut counts = IngestCounts::default();
        let mut to_parse: Vec<(PathBuf, String, String, String)> = Vec::new();

        for (task_dir, source) in iter_cline_task_dirs(&scfg.roots, &ext_map) {
            let Ok(st) = fs::metadata(task_dir.join("api_conversation_history.json")) else {
                continue;
            };
            let sp = task_dir.to_string_lossy().into_owned();
            let sig = format!("{}:{}", file_mtime_ns(&st), st.len());
            if !rebuild && sigs.get(&sp).map(String::as_str) == Some(sig.as_str()) {
                counts.skipped += 1;
                continue;
            }
            to_parse.push((task_dir, source, sp, sig));
        }

        let parsed: Vec<(String, String, Option<SessionInput>)> = to_parse
            .into_par_iter()
            .map(|(dir, source, sp, sig)| {
                let s = parse_cline_task(cfg, &dir, &source);
                (sp, sig, s)
            })
            .collect();

        let mut seen = 0usize;
        for (sp, sig, session_opt) in parsed {
            record_file_signature(conn, &sp, &sig)?;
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
                cb(&format!("Indexed {seen} coding-agent tasks..."));
            }
        }
        Ok(counts)
    }
}
