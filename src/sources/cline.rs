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
use crate::persist::{
    SessionInput, SessionMetrics, TurnInput, UsagePart, load_file_signatures,
    record_file_signature, write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, epoch_ms_to_iso, epoch_ms_val_to_iso, estimate_tokens,
    extract_code_blocks, extract_urls, file_mtime_ns, parse_iso, recorded_model, repo_from_cwd,
    tool_trace, ts_diff_seconds,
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

const TASK_FILES: [&str; 4] = [
    "api_conversation_history.json",
    "history_item.json",
    "ui_messages.json",
    "task_metadata.json",
];

fn task_signature(task_dir: &Path) -> String {
    let mut digest = Sha256::new();
    for name in TASK_FILES {
        if let Ok(stat) = fs::metadata(task_dir.join(name)) {
            digest.update(name);
            digest.update(file_mtime_ns(&stat).to_le_bytes());
            digest.update(stat.len().to_le_bytes());
        }
    }
    hex::encode(digest.finalize())
}

fn cline_counts(record: &Map<String, Value>) -> [i64; 4] {
    ["tokensIn", "tokensOut", "cacheReads", "cacheWrites"]
        .map(|key| val_to_i64(record.get(key)).max(0))
}

fn cline_usage(
    cfg: &Config,
    history: &Map<String, Value>,
    metadata: &Value,
    ui: &[Value],
    messages: &[Value],
    turns: &[TurnInput],
) -> Vec<UsagePart> {
    let mut models = std::collections::BTreeSet::new();
    for record in metadata
        .get("model_usage")
        .or_else(|| metadata.get("modelUsage"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(
            messages
                .iter()
                .filter(|message| message["role"] == "assistant"),
        )
        .chain([metadata])
    {
        if let Some(name) = record.as_object().and_then(recorded_model) {
            models.insert(name.to_owned());
        }
    }
    if let Some(name) = recorded_model(history) {
        models.insert(name.to_owned());
    }
    let has_task_model = models.len() == 1;
    let mut requests = Vec::new();
    let mut sums = [0_i64; 4];
    for entry in ui.iter().filter(|entry| entry["say"] == "api_req_started") {
        let Some(payload) = entry["text"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
        else {
            continue;
        };
        let model = recorded_model(&payload)
            .or_else(|| entry.as_object().and_then(recorded_model))
            .map(String::from);
        models.extend(model.iter().cloned());
        let counts = cline_counts(&payload);
        for (total, count) in sums.iter_mut().zip(counts) {
            *total += count;
        }
        let cost = val_to_f64(payload.get("cost"));
        if counts != [0; 4] || cost > 0.0 {
            requests.push((model, counts, cost));
        }
    }
    let all_named = requests.iter().all(|(model, _, _)| model.is_some());
    let sole_model = if models.len() == 1 && (has_task_model || all_named) {
        models.pop_first()
    } else {
        None
    };
    let summary = cline_counts(history);
    let total_cost = val_to_f64(history.get("totalCost"));
    let request_cost: f64 = requests.iter().map(|row| row.2).sum();
    let has_summary = summary != [0; 4];
    let consistent = (!has_summary || summary == sums)
        && (total_cost <= 0.0
            || ((total_cost - request_cost).abs() < 0.00005
                && requests.iter().all(|row| row.2 > 0.0)));
    let estimate = !has_summary && sums == [0; 4];
    if estimate || !consistent {
        let counts = if has_summary { summary } else { sums };
        let cost = if total_cost > 0.0 {
            total_cost
        } else if !has_summary || summary == sums {
            request_cost
        } else {
            0.0
        };
        requests = vec![(None, counts, cost)];
    }
    requests
        .into_iter()
        .map(|(model, [input, output, read, write], cost)| {
            let part = UsagePart {
                model: model.or_else(|| sole_model.clone()),
                input_tokens: if estimate {
                    turns
                        .iter()
                        .map(|turn| estimate_tokens(&turn.user_message))
                        .sum()
                } else {
                    input
                },
                output_tokens: if estimate {
                    turns
                        .iter()
                        .map(|turn| estimate_tokens(&turn.assistant_response))
                        .sum()
                } else {
                    output
                },
                input_estimated: estimate,
                output_estimated: estimate,
                ..Default::default()
            };
            if cost.is_finite() && cost > 0.0 {
                UsagePart {
                    cost_usd: cost,
                    cost_reported: true,
                    ..part
                }
            } else {
                part.priced(cfg, read, write, false, 0)
            }
        })
        .collect()
}

fn parse_cline_task(cfg: &Config, task_dir: &Path, source: &str) -> Option<SessionInput> {
    let [raw, history_bytes, ui_bytes, metadata_bytes] =
        TASK_FILES.map(|name| fs::read(task_dir.join(name)).unwrap_or_default());
    let messages: Vec<Value> = serde_json::from_slice(&raw).ok()?;
    if messages.is_empty() {
        return None;
    }
    let turns = cline_turns(&messages);
    if turns.is_empty() {
        return None;
    }

    let history: Map<String, Value> = serde_json::from_slice(&history_bytes).unwrap_or_default();
    let ui: Vec<Value> = serde_json::from_slice(&ui_bytes).unwrap_or_default();
    let metadata: Value = serde_json::from_slice(&metadata_bytes).unwrap_or_default();
    let usage = cline_usage(cfg, &history, &metadata, &ui, &messages, &turns);
    let mut digest = Sha256::new();
    for bytes in [raw, history_bytes, ui_bytes, metadata_bytes] {
        digest.update(bytes.len().to_le_bytes());
        digest.update(bytes);
    }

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
        content_hash: hex::encode(digest.finalize()),
        turns,
        metrics: SessionMetrics::from_usage(usage, duration),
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
        let mut tasks = iter_cline_task_dirs(&scfg.roots, &ext_map);
        tasks.sort_unstable();
        let mut digest = Sha256::new();
        for (task_dir, _) in tasks {
            digest.update(task_dir.as_os_str().as_encoded_bytes());
            digest.update(task_signature(&task_dir));
        }
        Ok(format!("ag:{}", hex::encode(digest.finalize())))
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
            let sp = task_dir.to_string_lossy().into_owned();
            let sig = task_signature(&task_dir);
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
