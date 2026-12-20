use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::attachments;
use crate::config::{Config, SourceConfig, expand_tilde};
use crate::model_pricing;
use crate::persist::{
    AttachmentInput, ExtraFile, SessionInput, SessionMetrics, TurnInput, load_file_signatures,
    record_file_signature, write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, attach_command, cleanup_snapshot, command_status,
    dedup_strings, derive_title, epoch_ms_val_to_iso, estimate_metrics, extract_code_blocks,
    extract_urls, file_ctime_ns, file_mtime_ns, repo_from_cwd, snapshot_sqlite, tool_command,
    tool_trace, ts_diff_seconds, uri_str_to_path,
};

const INGEST_VERSION: i64 = 3;

const FILE_WRITE_TOOLS: &[&str] = &[
    "create",
    "create_file",
    "create_directory",
    "write",
    "write_file",
    "edit",
    "edit_file",
    "str_replace",
    "str_replace_editor",
    "apply_patch",
    "replace_string_in_file",
    "multi_replace_string_in_file",
    "insert_edit_into_file",
];
const FILE_ARG_KEYS: &[&str] = &[
    "filePath",
    "file_path",
    "path",
    "filename",
    "target_file",
    "uri",
];

#[derive(Debug, Clone, Default)]
struct StoredCliSession {
    id: String,
    cwd: Option<String>,
    repository: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

fn tool_file_path(name: Option<&str>, args: Option<&Value>) -> Option<String> {
    let n = name?;
    if !FILE_WRITE_TOOLS.contains(&n) {
        return None;
    }
    let obj = args?.as_object()?;
    let mut paths = Vec::new();
    for key in FILE_ARG_KEYS {
        if let Some(s) = obj.get(*key).and_then(|v| v.as_str()).map(str::trim)
            && !s.is_empty()
        {
            let p = uri_str_to_path(s).unwrap_or_else(|| s.to_string());
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    if paths.len() == 1 {
        paths.into_iter().next()
    } else {
        None
    }
}

fn read_session_metrics(
    cfg: &Config,
    session_id: &str,
    state_dir: &Path,
) -> Option<SessionMetrics> {
    let path = state_dir.join(session_id).join("events.jsonl");
    let file = File::open(&path).ok()?;
    let reader = BufReader::new(file);

    let mut first_ts: Option<String> = None;
    let mut last_ts: Option<String> = None;
    let mut start_model: Option<String> = None;
    let mut message_outputs: HashMap<Option<String>, i64> = HashMap::new();
    let mut msg_models: HashMap<String, usize> = HashMap::new();
    let mut shutdown: Option<Map<String, Value>> = None;

    for line in reader.lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(ev)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(ts) = ev
            .get("timestamp")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            if first_ts.is_none() {
                first_ts = Some(ts.to_string());
            }
            last_ts = Some(ts.to_string());
        }
        let et = ev.get("type").and_then(|v| v.as_str());
        let Some(data) = ev.get("data").and_then(|v| v.as_object()) else {
            continue;
        };
        match et {
            Some("session.start") => {
                if let Some(m) = data.get("selectedModel").and_then(|v| v.as_str()) {
                    start_model = Some(m.to_string());
                }
            }
            Some("session.model_change") => {
                if let Some(m) = data.get("newModel").and_then(|v| v.as_str()) {
                    start_model = Some(m.to_string());
                }
            }
            Some("assistant.message") => {
                let message_model = data
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                if let Some(name) = &message_model {
                    *msg_models.entry(name.clone()).or_default() += 1;
                }
                if let Some(tokens) = data.get("outputTokens").and_then(Value::as_i64) {
                    *message_outputs
                        .entry(message_model.or_else(|| start_model.clone()))
                        .or_default() += tokens;
                }
            }
            Some("session.shutdown") => {
                shutdown = Some(data.clone());
            }
            _ => {}
        }
    }

    let mut inp = 0i64;
    let mut outp = 0i64;
    let mut cost = 0.0;
    let mut premium: Option<f64> = None;
    let mut aiu: Option<f64> = None;
    let mut model = start_model;

    if let Some(ref sd) = shutdown {
        if let Some(mm) = sd.get("modelMetrics").and_then(|v| v.as_object()) {
            for (name, metrics) in mm {
                let Some(usage) = metrics.get("usage").and_then(Value::as_object) else {
                    continue;
                };
                let tokens = |field: &str| usage.get(field).and_then(Value::as_i64).unwrap_or(0);
                let input = tokens("inputTokens");
                let output = tokens("outputTokens");
                inp += input;
                outp += output;
                cost += model_pricing::compute_cost(
                    Some(name),
                    cfg.pricing_file.as_deref(),
                    input,
                    output,
                    tokens("cacheReadTokens"),
                    tokens("cacheWriteTokens"),
                    true,
                    0,
                    false,
                );
            }
            if model.is_none() {
                model = mm.keys().next().cloned();
            }
        }
        if let Some(cm) = sd
            .get("currentModel")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            model = Some(cm.to_string());
        }
        premium = sd.get("totalPremiumRequests").and_then(|v| v.as_f64());
        aiu = sd
            .get("totalNanoAiu")
            .and_then(|v| v.as_f64())
            .map(|n| ((n / 1e9) * 1000.0).round() / 1000.0);
    }
    if model.is_none() {
        model = msg_models
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(m, _)| m);
    }
    if outp == 0 {
        for (name, tokens) in message_outputs {
            outp += tokens;
            cost += model_pricing::compute_cost(
                name.as_deref().or(model.as_deref()),
                cfg.pricing_file.as_deref(),
                0,
                tokens,
                0,
                0,
                true,
                0,
                false,
            );
        }
    }
    let mut duration = ts_diff_seconds(first_ts.as_deref(), last_ts.as_deref());
    if duration.is_none()
        && let (Some(sd), Some(lt)) = (&shutdown, last_ts.as_deref())
    {
        let start_iso = epoch_ms_val_to_iso(sd.get("sessionStartTime"));
        duration = ts_diff_seconds(start_iso.as_deref(), Some(lt));
    }

    Some(SessionMetrics {
        duration_seconds: duration,
        model,
        input_tokens: Some(inp),
        output_tokens: Some(outp),
        premium_requests: premium,
        aiu,
        est_cost_usd: Some((cost * 10_000.0).round() / 10_000.0),
        tokens_estimated: if inp == 0 && outp == 0 { 1 } else { 0 },
    })
}

fn artifact_root_from_state_root(session_id: &str, state_root: &Path) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.contains('/') || session_id == "." || session_id == ".."
    {
        return None;
    }
    let session_root = state_root.join(session_id);
    let root = session_root.join("files");
    let sr_meta = fs::symlink_metadata(&session_root).ok()?;
    let r_meta = fs::symlink_metadata(&root).ok()?;
    if sr_meta.file_type().is_dir() && r_meta.file_type().is_dir() {
        Some(root)
    } else {
        None
    }
}

fn scan_artifact_root(root: &Path) -> (Vec<String>, String) {
    let mut records: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for entry in items {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let rel = rel_dir.join(entry.file_name());
            if meta.file_type().is_dir() {
                stack.push((entry.path(), rel));
            } else if meta.file_type().is_file() {
                let posix = rel.to_string_lossy().replace('\\', "/");
                records.push((posix, entry.path(), meta));
            }
        }
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));
    if records.is_empty() {
        return (Vec::new(), String::new());
    }
    let mut digest = Sha256::new();
    let mut files = Vec::with_capacity(records.len());
    for (posix, path, meta) in &records {
        digest.update(posix.as_bytes());
        digest.update(
            format!(
                ":{}:{}:{}\0",
                meta.len(),
                file_mtime_ns(meta),
                file_ctime_ns(meta)
            )
            .as_bytes(),
        );
        files.push(path.to_string_lossy().into_owned());
    }
    (
        files,
        format!(
            "artifacts:{}:{}",
            records.len(),
            hex::encode(digest.finalize())
        ),
    )
}

fn session_artifact_states(state_dir: &Path) -> HashMap<String, (Vec<String>, String, PathBuf)> {
    let Ok(state_root) = fs::canonicalize(state_dir) else {
        return HashMap::new();
    };
    let Ok(entries) = fs::read_dir(&state_root) else {
        return HashMap::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut out = HashMap::new();
    for sid in names {
        if let Some(root) = artifact_root_from_state_root(&sid, &state_root) {
            let (files, sig) = scan_artifact_root(&root);
            if !files.is_empty() {
                out.insert(sid, (files, sig, root));
            }
        }
    }
    out
}

fn cli_session_signature(
    sid: &str,
    updated_at: Option<&str>,
    state_dir: &Path,
    artifact_signature: &str,
) -> String {
    let ev = state_dir.join(sid).join("events.jsonl");
    let ev_part = match fs::metadata(&ev) {
        Ok(st) => format!("{}:{}", file_mtime_ns(&st), st.len()),
        Err(_) => "0:0".into(),
    };
    format!(
        "v{INGEST_VERSION}|{}|{ev_part}|{artifact_signature}",
        updated_at.unwrap_or("")
    )
}

fn live_session_signatures(
    src: &Path,
    state_dir: &Path,
    artifact_states: &HashMap<String, (Vec<String>, String, PathBuf)>,
) -> Option<HashMap<String, String>> {
    let mut updated_by_id: HashMap<String, Option<String>> = HashMap::new();
    if src.exists() {
        let ro = Connection::open_with_flags(
            src,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let mut stmt = ro.prepare("SELECT id, updated_at FROM sessions").ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .ok()?;
        for row in rows {
            let (id, upd) = row.ok()?;
            updated_by_id.insert(id, upd);
        }
    }
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let ev = entry.path().join("events.jsonl");
            if ev.is_file() {
                let sid = entry.file_name().to_string_lossy().into_owned();
                updated_by_id.entry(sid).or_insert(None);
            }
        }
    }
    Some(
        updated_by_id
            .into_iter()
            .map(|(sid, upd)| {
                let art_sig = artifact_states
                    .get(&sid)
                    .map(|s| s.1.as_str())
                    .unwrap_or("");
                let sig = cli_session_signature(&sid, upd.as_deref(), state_dir, art_sig);
                (sid, sig)
            })
            .collect(),
    )
}

fn event_session_metadata(session_id: &str, state_dir: &Path) -> StoredCliSession {
    let mut session = StoredCliSession {
        id: session_id.to_string(),
        ..Default::default()
    };
    let path = state_dir.join(session_id).join("events.jsonl");
    let Ok(file) = File::open(&path) else {
        return session;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(ev)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(ts) = ev
            .get("timestamp")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            if session.created_at.is_none() {
                session.created_at = Some(ts.to_string());
            }
            session.updated_at = Some(ts.to_string());
        }
        if ev.get("type").and_then(|v| v.as_str()) == Some("session.start")
            && let Some(data) = ev.get("data").and_then(|v| v.as_object())
        {
            if let Some(st) = data
                .get("startTime")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                session.created_at = Some(st.to_string());
            }
            if let Some(ctx) = data.get("context").and_then(|v| v.as_object()) {
                if let Some(c) = ctx
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    session.cwd = Some(c.to_string());
                }
                if let Some(r) = ctx
                    .get("repository")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    session.repository = Some(r.to_string());
                }
            }
        }
    }
    session
}

fn cli_turns(ro: &Connection, session_id: &str) -> Vec<TurnInput> {
    let Ok(mut stmt) = ro.prepare(
        "SELECT turn_index, user_message, assistant_response, timestamp \
         FROM turns WHERE session_id = ? ORDER BY turn_index",
    ) else {
        return Vec::new();
    };
    let rows = stmt
        .query_map(params![session_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .ok();
    let mut turns = Vec::new();
    for row in rows.into_iter().flatten().flatten() {
        let um = row.1.unwrap_or_default().trim().to_string();
        let ar = row.2.unwrap_or_default().trim().to_string();
        if um.is_empty() && ar.is_empty() {
            continue;
        }
        let code_blocks = extract_code_blocks(&ar);
        let urls = extract_urls(&format!("{um} {ar}"));
        turns.push(TurnInput {
            turn_index: row.0,
            user_message: um,
            assistant_response: ar,
            thinking: String::new(),
            tools: Vec::new(),
            timestamp: row.3,
            files: Vec::new(),
            urls,
            code_blocks,
        });
    }
    turns
}

struct DraftTurn {
    turn_index: i64,
    user_message: String,
    segments: Vec<(String, String)>,
    thinking: String,
    tools: Vec<String>,
    files: Vec<String>,
    timestamp: Option<String>,
    calls: HashMap<String, usize>,
}

struct WriteLedgerEntry {
    starts: usize,
    paths: Vec<String>,
    terminals: Vec<Option<bool>>,
    turn_idx: Option<usize>,
    invalid: bool,
}

fn finish_draft(d: DraftTurn) -> TurnInput {
    let um = d.user_message.trim().to_string();
    let tools = dedup_strings(d.tools);
    let files = dedup_strings(d.files);
    let mut ar = d
        .segments
        .into_iter()
        .map(|(_, t)| t)
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string();
    if ar.is_empty() && !tools.is_empty() {
        ar = tools
            .iter()
            .map(|t| format!("`▷ {t}`"))
            .collect::<Vec<_>>()
            .join(", ");
    }
    let code_blocks = extract_code_blocks(&ar);
    let urls = extract_urls(&format!("{um} {ar}"));
    TurnInput {
        turn_index: d.turn_index,
        user_message: um,
        assistant_response: ar,
        thinking: d.thinking.trim().to_string(),
        tools,
        timestamp: d.timestamp,
        files,
        urls,
        code_blocks,
    }
}

fn events_to_turns(session_id: &str, state_dir: &Path) -> Option<(Vec<TurnInput>, Vec<String>)> {
    let path = state_dir.join(session_id).join("events.jsonl");
    let file = File::open(&path).ok()?;
    let reader = BufReader::new(file);

    let mut drafts: Vec<DraftTurn> = Vec::new();
    let mut files_modified: Vec<String> = Vec::new();
    let mut ledger: HashMap<String, WriteLedgerEntry> = HashMap::new();
    let mut commands = Vec::new();

    let ensure_draft = |drafts: &mut Vec<DraftTurn>, ts: Option<String>| -> usize {
        if drafts.is_empty() {
            drafts.push(DraftTurn {
                turn_index: 0,
                user_message: String::new(),
                segments: Vec::new(),
                thinking: String::new(),
                tools: Vec::new(),
                files: Vec::new(),
                timestamp: ts,
                calls: HashMap::new(),
            });
        }
        drafts.len() - 1
    };

    for line in reader.lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(ev)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let et = ev.get("type").and_then(|v| v.as_str());
        let Some(data) = ev.get("data").and_then(|v| v.as_object()) else {
            continue;
        };
        let ts = ev
            .get("timestamp")
            .and_then(|v| v.as_str())
            .map(String::from);

        match et {
            Some("user.message") => {
                let content = data
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if content.is_empty() {
                    continue;
                }
                let idx = drafts.len() as i64;
                drafts.push(DraftTurn {
                    turn_index: idx,
                    user_message: content.to_string(),
                    segments: Vec::new(),
                    thinking: String::new(),
                    tools: Vec::new(),
                    files: Vec::new(),
                    timestamp: ts,
                    calls: HashMap::new(),
                });
            }
            Some("assistant.message") => {
                let di = ensure_draft(&mut drafts, ts);
                let cur = &mut drafts[di];
                if let Some(c) = data.get("content").and_then(|v| v.as_str())
                    && !c.trim().is_empty()
                {
                    cur.segments.push(("prose".into(), c.trim().to_string()));
                }
                if let Some(rt) = data.get("reasoningText").and_then(|v| v.as_str())
                    && !rt.trim().is_empty()
                {
                    if !cur.thinking.is_empty() {
                        cur.thinking.push_str("\n\n");
                    }
                    cur.thinking.push_str(rt.trim());
                }
                if let Some(trs) = data.get("toolRequests").and_then(|v| v.as_array()) {
                    for tr in trs {
                        if let Some(nm) = tr
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            cur.tools.push(nm.to_string());
                        }
                    }
                }
            }
            Some("tool.execution_start") => {
                let di = ensure_draft(&mut drafts, ts);
                let nm = data.get("toolName").and_then(|v| v.as_str());
                let args = data.get("arguments");
                if let Some(n) = nm.filter(|s| !s.is_empty()) {
                    drafts[di].tools.push(n.to_string());
                }
                let fp = tool_file_path(nm, args);
                let call_id = data
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(name), Some(input)) = (nm, args)
                    && let Some(command) = tool_command(name, input, None)
                {
                    commands.push((di, call_id.map(String::from), command));
                }
                if let Some(call_id) = call_id {
                    let entry =
                        ledger
                            .entry(call_id.to_string())
                            .or_insert_with(|| WriteLedgerEntry {
                                starts: 0,
                                paths: Vec::new(),
                                terminals: Vec::new(),
                                turn_idx: None,
                                invalid: false,
                            });
                    entry.starts += 1;
                    if entry.turn_idx.is_none() {
                        entry.turn_idx = Some(di);
                    }
                    if let Some(p) = fp {
                        entry.paths.push(p);
                    }
                    if entry.starts == 1 {
                        let seg_idx = drafts[di].segments.len();
                        drafts[di].calls.insert(call_id.to_string(), seg_idx);
                    } else {
                        if let Some(prev_di) = entry.turn_idx {
                            drafts[prev_di].calls.remove(call_id);
                        }
                        drafts[di].calls.remove(call_id);
                    }
                }
                drafts[di]
                    .segments
                    .push(("tool".into(), tool_trace(nm, args)));
            }
            Some("tool.execution_complete") => {
                let success = super::tool_result_success(&ev["data"]);
                if let Some(call_id) = data
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let entry =
                        ledger
                            .entry(call_id.to_string())
                            .or_insert_with(|| WriteLedgerEntry {
                                starts: 0,
                                paths: Vec::new(),
                                terminals: Vec::new(),
                                turn_idx: None,
                                invalid: false,
                            });
                    if entry.starts == 0 {
                        entry.invalid = true;
                    }
                    entry.terminals.push(success);

                    if success == Some(false)
                        && let Some(cur) = drafts.last_mut()
                        && let Some(&seg_idx) = cur.calls.get(call_id)
                        && let Some((_, seg)) = cur.segments.get_mut(seg_idx)
                    {
                        if let Some((head, rest)) = seg.split_once('\n') {
                            *seg = format!("{head} — failed\n{rest}");
                        } else {
                            seg.push_str(" — failed");
                        }
                    }
                }
            }
            Some("session.shutdown") => {
                if let Some(files) = data
                    .get("codeChanges")
                    .and_then(|cc| cc.get("filesModified"))
                    .and_then(|v| v.as_array())
                {
                    for f in files {
                        if let Some(s) = f.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            files_modified.push(s.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    for entry in ledger.values() {
        if let Some(ti) = entry.turn_idx
            && !entry.invalid
            && entry.starts == 1
            && entry.paths.len() == 1
            && entry.terminals.len() == 1
            && entry.terminals[0] == Some(true)
        {
            drafts[ti].files.push(entry.paths[0].clone());
        }
    }

    let mut turns: Vec<TurnInput> = drafts.into_iter().map(finish_draft).collect();
    for (index, id, mut command) in commands {
        if let Some(entry) = id.as_ref().and_then(|key| ledger.get(key))
            && !entry.invalid
            && entry.starts == 1
            && entry.terminals.len() == 1
        {
            command.command_status = Some(command_status(entry.terminals[0]));
        }
        attach_command(&mut turns[index], command);
    }
    turns.retain(|turn| !turn.user_message.is_empty() || !turn.assistant_response.is_empty());
    Some((turns, dedup_strings(files_modified)))
}

fn hash_cli_session(
    session: &StoredCliSession,
    metrics: &SessionMetrics,
    turns: &[TurnInput],
    files_modified: &[String],
    artifact_signature: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(INGEST_VERSION.to_le_bytes());
    h.update(format!("attachment-capture-v{}\0", attachments::CAPTURE_VERSION).as_bytes());
    h.update(
        json!([
            session.updated_at,
            session.repository,
            session.cwd,
            metrics.model,
            metrics.input_tokens,
            metrics.output_tokens,
            metrics.est_cost_usd,
            metrics.premium_requests,
            metrics.aiu,
            metrics.duration_seconds,
            metrics.tokens_estimated,
        ])
        .to_string()
        .as_bytes(),
    );
    for t in turns {
        h.update(t.user_message.as_bytes());
        h.update(t.assistant_response.as_bytes());
        for command in &t.code_blocks {
            if let Some(status) = command.command_status {
                h.update(b"\0command\0");
                h.update(status.as_bytes());
            }
        }
        for p in &t.files {
            h.update(b"\0write\0");
            h.update(p.as_bytes());
        }
    }
    for p in files_modified {
        h.update(b"\0shutdown-write\0");
        h.update(p.as_bytes());
    }
    if !artifact_signature.is_empty() {
        h.update(b"\0session-artifacts\0");
        h.update(artifact_signature.as_bytes());
    }
    hex::encode(h.finalize())
}

fn attachment_source_path(path: &str, root: &Path) -> String {
    let p = expand_tilde(path);
    let joined = if p.is_absolute() { p } else { root.join(p) };
    joined.to_string_lossy().into_owned()
}

fn merge_retained_attachments(
    current: Vec<AttachmentInput>,
    prior: Vec<AttachmentInput>,
) -> Vec<AttachmentInput> {
    let is_captured = |k: Option<&str>| matches!(k, Some("managed" | "inline"));
    let mut current_by_path: HashMap<String, Vec<&AttachmentInput>> = HashMap::new();
    let mut current_by_name: HashMap<String, Vec<&AttachmentInput>> = HashMap::new();
    let mut prior_by_path: HashMap<String, Vec<&AttachmentInput>> = HashMap::new();
    let mut legacy_by_name: HashMap<String, usize> = HashMap::new();

    for att in &current {
        if let Some(ref sp) = att.source_path
            && !sp.is_empty()
        {
            current_by_path.entry(sp.clone()).or_default().push(att);
        }
        if let Some(ref fnm) = att.filename {
            current_by_name.entry(fnm.clone()).or_default().push(att);
        }
    }
    for att in &prior {
        if let Some(ref sp) = att.source_path
            && !sp.is_empty()
        {
            prior_by_path.entry(sp.clone()).or_default().push(att);
            continue;
        }
        if let Some(ref fnm) = att.filename {
            *legacy_by_name.entry(fnm.clone()).or_insert(0) += 1;
        }
    }

    let mut merged: Vec<AttachmentInput> = Vec::new();
    for att in &current {
        if att.storage_kind.as_deref() == Some("metadata")
            && let Some(ref sp) = att.source_path
            && prior_by_path
                .get(sp)
                .is_some_and(|list| list.iter().any(|o| is_captured(o.storage_kind.as_deref())))
        {
            continue;
        }
        merged.push(att.clone());
    }

    for att in &prior {
        if let Some(ref sp) = att.source_path
            && !sp.is_empty()
        {
            let replacements = current_by_path.get(sp);
            if replacements
                .is_some_and(|list| list.iter().any(|r| is_captured(r.storage_kind.as_deref())))
            {
                continue;
            }
            if replacements.is_some() && !is_captured(att.storage_kind.as_deref()) {
                continue;
            }
            merged.push(att.clone());
            continue;
        }
        let candidates = att
            .filename
            .as_ref()
            .and_then(|f| current_by_name.get(f))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if candidates
            .iter()
            .any(|c| c.sha256.is_some() && c.sha256 == att.sha256 && c.size_bytes == att.size_bytes)
        {
            continue;
        }
        if let Some(ref fnm) = att.filename
            && legacy_by_name.get(fnm).copied().unwrap_or(0) == 1
            && candidates.len() == 1
            && is_captured(candidates[0].storage_kind.as_deref())
        {
            continue;
        }
        merged.push(att.clone());
    }
    merged
}

pub struct CopilotCliSource;

impl WatchedSource for CopilotCliSource {
    fn key(&self) -> &'static str {
        "copilot_cli"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["cli"]
    }

    fn default_config(&self, cfg: &Config) -> SourceConfig {
        let mut opts = HashMap::new();
        opts.insert(
            "state_dir".into(),
            Value::String(cfg.session_state_dir.to_string_lossy().into_owned()),
        );
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: vec![cfg.copilot_store_path.clone()],
            label: Some("Copilot CLI".into()),
            options: opts,
        }
    }

    fn fingerprint(&self, cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let Some(store) = scfg.roots.first() else {
            return Ok(String::new());
        };
        let mut parts = vec![
            format!("version:{INGEST_VERSION}"),
            "event-discovery:1".into(),
        ];
        // Omit `-shm`: SQLite mutates the volatile WAL-index mtime even on read-only opens.
        for suffix in ["", "-wal"] {
            let p = PathBuf::from(format!("{}{suffix}", store.display()));
            if let Ok(st) = fs::metadata(&p) {
                parts.push(format!("c{suffix}:{}:{}", file_mtime_ns(&st), st.len()));
            }
        }
        let state_dir = scfg
            .options
            .get("state_dir")
            .and_then(|v| v.as_str())
            .map(expand_tilde)
            .unwrap_or_else(|| cfg.session_state_dir.clone());
        let mut event_hash = Sha256::new();
        let mut event_entries: Vec<(String, PathBuf)> = fs::read_dir(&state_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path().join("events.jsonl");
                if p.is_file() {
                    Some((e.file_name().to_string_lossy().into_owned(), p))
                } else {
                    None
                }
            })
            .collect();
        event_entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut event_count = 0usize;
        for (name, p) in event_entries {
            if let Ok(st) = fs::metadata(&p) {
                event_count += 1;
                event_hash.update(name.as_bytes());
                event_hash.update(format!(":{}:{}\0", file_mtime_ns(&st), st.len()).as_bytes());
            }
        }
        parts.push(format!(
            "events:{event_count}:{}",
            hex::encode(event_hash.finalize())
        ));
        let art_states = session_artifact_states(&state_dir);
        let mut sorted_art: Vec<_> = art_states.iter().collect();
        sorted_art.sort_by_key(|(k, _)| *k);
        let mut art_hash = Sha256::new();
        for (sid, (_, sig, _)) in &sorted_art {
            art_hash.update(sid.as_bytes());
            art_hash.update(format!(":{sig}\0").as_bytes());
        }
        parts.push(format!(
            "artifacts:{}:{}",
            art_states.len(),
            hex::encode(art_hash.finalize())
        ));
        Ok(parts.join("|"))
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
        let mut counts = IngestCounts::default();
        let Some(src) = scfg.roots.first() else {
            return Ok(counts);
        };
        let state_dir = scfg
            .options
            .get("state_dir")
            .and_then(|v| v.as_str())
            .map(expand_tilde)
            .unwrap_or_else(|| cfg.session_state_dir.clone());
        let artifact_states = session_artifact_states(&state_dir);
        let sigs = load_file_signatures(conn, "cli:")?;

        if let Some(live_sigs) = live_session_signatures(src, &state_dir, &artifact_states)
            && !rebuild
            && live_sigs.iter().all(|(sid, sig)| {
                sigs.get(&format!("cli:{sid}")).map(String::as_str) == Some(sig.as_str())
            })
        {
            counts.skipped = live_sigs.len();
            return Ok(counts);
        }

        let snap_path = cfg.data_dir.join("_copilot_store_snapshot.db");
        let snapshot = if src.exists() {
            Some(snapshot_sqlite(cfg, src, &snap_path)?)
        } else {
            None
        };
        let ro = match &snapshot {
            Some(p) => Some(Connection::open(p)?),
            None => None,
        };

        let result = (|| -> Result<IngestCounts> {
            let mut files_by: HashMap<String, Vec<ExtraFile>> = HashMap::new();
            let mut sessions: HashMap<String, Option<StoredCliSession>> = HashMap::new();

            if let Some(ref ro_conn) = ro {
                if let Ok(mut stmt) = ro_conn.prepare(
                    "SELECT session_id, file_path, tool_name, turn_index FROM session_files",
                ) && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        files_by.entry(row.0).or_default().push(ExtraFile {
                            path: row.1,
                            tool_name: row.2,
                            turn_index: row.3,
                        });
                    }
                }
                if let Ok(mut stmt) = ro_conn
                    .prepare("SELECT id, cwd, repository, created_at, updated_at FROM sessions")
                    && let Ok(rows) = stmt.query_map([], |r| {
                        Ok(StoredCliSession {
                            id: r.get(0)?,
                            cwd: r.get(1)?,
                            repository: r.get(2)?,
                            created_at: r.get(3)?,
                            updated_at: r.get(4)?,
                        })
                    })
                {
                    for s in rows.flatten() {
                        sessions.insert(s.id.clone(), Some(s));
                    }
                }
            }

            if let Ok(entries) = fs::read_dir(&state_dir) {
                for entry in entries.flatten() {
                    if entry.path().join("events.jsonl").is_file() {
                        let sid = entry.file_name().to_string_lossy().into_owned();
                        sessions.entry(sid).or_insert(None);
                    }
                }
            }

            let mut seen = 0usize;
            for (sid, stored_opt) in sessions {
                let (art_files, art_sig, art_root) = artifact_states
                    .get(&sid)
                    .map(|(f, s, r)| (f.clone(), s.clone(), Some(r.clone())))
                    .unwrap_or_else(|| (Vec::new(), String::new(), None));
                let updated_hint = stored_opt.as_ref().and_then(|s| s.updated_at.as_deref());
                let sig = cli_session_signature(&sid, updated_hint, &state_dir, &art_sig);
                if !rebuild
                    && existing.contains_key(&sid)
                    && sigs.get(&format!("cli:{sid}")).map(String::as_str) == Some(sig.as_str())
                {
                    counts.skipped += 1;
                    continue;
                }

                let is_stored = stored_opt.is_some();
                let mut s = stored_opt.unwrap_or_else(|| event_session_metadata(&sid, &state_dir));
                if is_stored
                    && !s
                        .repository
                        .as_deref()
                        .is_some_and(|name| name.contains('/'))
                {
                    let metadata = event_session_metadata(&sid, &state_dir);
                    s.repository = metadata.repository.or(s.repository);
                    s.cwd = s.cwd.or(metadata.cwd);
                }
                let (turns, mut files_modified) = match events_to_turns(&sid, &state_dir) {
                    Some((t, fm)) if !t.is_empty() => (t, fm),
                    _ if is_stored => match &ro {
                        Some(ro_conn) => (cli_turns(ro_conn, &sid), Vec::new()),
                        None => continue,
                    },
                    _ => continue,
                };
                if turns.is_empty() {
                    continue;
                }

                files_modified.extend(art_files.iter().cloned());
                files_modified = dedup_strings(files_modified);
                let mut metrics = read_session_metrics(cfg, &sid, &state_dir)
                    .unwrap_or_else(|| estimate_metrics(cfg, &turns));
                if metrics.duration_seconds.is_none() {
                    metrics.duration_seconds =
                        ts_diff_seconds(s.created_at.as_deref(), s.updated_at.as_deref());
                }
                let content_hash =
                    hash_cli_session(&s, &metrics, &turns, &files_modified, &art_sig);
                let prior = existing.get(&sid);
                if !rebuild && prior.is_some_and(|h| h == &content_hash) {
                    record_file_signature(conn, &format!("cli:{sid}"), &sig)?;
                    counts.skipped += 1;
                    continue;
                }

                let mut agent_files: Vec<String> = files_modified.clone();
                for t in &turns {
                    agent_files.extend(t.files.iter().cloned());
                }
                agent_files =
                    dedup_strings(agent_files.into_iter().filter(|p| !p.is_empty()).collect());

                let mut extra_files = files_by.remove(&sid).unwrap_or_default();
                for p in &files_modified {
                    extra_files.push(ExtraFile {
                        path: p.clone(),
                        tool_name: Some("agent".into()),
                        turn_index: None,
                    });
                }
                {
                    let mut stmt = conn.prepare(
                        "SELECT file_path, tool_name, turn_index FROM session_files WHERE session_id = ?",
                    )?;
                    let prior_files = stmt.query_map(params![sid], |r| {
                        Ok(ExtraFile {
                            path: r.get(0)?,
                            tool_name: r.get(1)?,
                            turn_index: r.get(2)?,
                        })
                    })?;
                    for pf in prior_files.flatten() {
                        extra_files.push(pf);
                    }
                }

                let prior_attachments: Vec<AttachmentInput> = {
                    let mut stmt = conn.prepare(
                        "SELECT filename, source_path, stored_path, mime, size_bytes, content, \
                         storage_kind, sha256, capture_version FROM documents \
                         WHERE session_id = ? AND kind = 'attachment'",
                    )?;
                    stmt.query_map(params![sid], |r| {
                        Ok(AttachmentInput {
                            filename: r.get(0)?,
                            source_path: r.get(1)?,
                            stored_path: r.get(2)?,
                            mime: r.get(3)?,
                            size_bytes: r.get(4)?,
                            content: r.get(5)?,
                            storage_kind: r.get(6)?,
                            sha256: r.get(7)?,
                            capture_version: r.get(8)?,
                        })
                    })?
                    .filter_map(Result::ok)
                    .collect()
                };

                let art_file_set: HashSet<&str> = art_files.iter().map(String::as_str).collect();
                let mut captured_atts: Vec<AttachmentInput> = Vec::new();
                for fp in &agent_files {
                    let mut att = attachments::snapshot_file(cfg, fp, s.cwd.as_deref(), &sid);
                    let mut sp: Option<String> = None;
                    if att.is_some()
                        && let Some(ref cwd) = s.cwd
                    {
                        sp = Some(attachment_source_path(fp, Path::new(cwd)));
                    }
                    if att.is_none()
                        && let Some(ref aroot) = art_root
                    {
                        let ap = attachment_source_path(fp, aroot);
                        if art_file_set.contains(ap.as_str()) {
                            let aroot_str = aroot.to_string_lossy().into_owned();
                            att = attachments::snapshot_file(cfg, fp, Some(&aroot_str), &sid);
                            if att.is_some() {
                                sp = Some(ap);
                            }
                        }
                    }
                    if let (Some(mut a), Some(source_path)) = (att, sp) {
                        a.source_path = Some(source_path);
                        captured_atts.push(a);
                    }
                }
                let merged_atts = merge_retained_attachments(captured_atts, prior_attachments);

                let title = derive_title(&turns);
                let session = SessionInput {
                    id: sid.clone(),
                    source: "cli".into(),
                    source_adapter: Some("copilot_cli".into()),
                    title,
                    workspace_id: None,
                    repository: repo_from_cwd(s.repository.as_deref(), s.cwd.as_deref()),
                    repo_path: s.cwd.clone(),
                    requester: None,
                    responder: Some("GitHub Copilot".into()),
                    created_at: s.created_at.clone(),
                    updated_at: s.updated_at.clone().or(s.created_at),
                    source_path: Some(if is_stored {
                        src.to_string_lossy().into_owned()
                    } else {
                        state_dir
                            .join(&sid)
                            .join("events.jsonl")
                            .to_string_lossy()
                            .into_owned()
                    }),
                    content_hash,
                    turns,
                    metrics,
                    extra_files,
                    attachments: merged_atts,
                };
                write_session_tx(conn, cfg, &session)?;
                record_file_signature(conn, &format!("cli:{sid}"), &sig)?;
                if prior.is_none() {
                    counts.added += 1;
                } else {
                    counts.updated += 1;
                }
                seen += 1;
                if let Some(cb) = progress
                    && seen.is_multiple_of(100)
                {
                    cb(&format!("Indexed {seen} Copilot CLI sessions..."));
                }
            }
            Ok(counts)
        })();

        drop(ro);
        if let Some(snap) = snapshot {
            cleanup_snapshot(&snap);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_cost_uses_each_models_inclusive_cache_counts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::for_data_dir(dir.path());
        let session = dir.path().join("mixed");
        fs::create_dir(&session).unwrap();
        for current in ["gpt-6-luna", "gpt-6.3-astra"] {
            for (cached, expected) in [(false, 0.81), (true, 0.7263)] {
                let factor = i64::from(cached);
                let event = json!({"type":"session.shutdown", "data":{
                    "currentModel":current, "modelMetrics":{
                        "gpt-6-luna":{"usage":{"inputTokens":100000,"outputTokens":5000*factor,
                            "cacheReadTokens":30000*factor,"cacheWriteTokens":20000*factor}},
                        "gpt-6.3-astra":{"usage":{"inputTokens":100000,"outputTokens":5000*factor,
                            "cacheReadTokens":40000*factor,"cacheWriteTokens":10000*factor}}
                    }
                }});
                fs::write(session.join("events.jsonl"), event.to_string()).unwrap();
                let metrics = read_session_metrics(&cfg, "mixed", dir.path()).unwrap();
                assert_eq!(metrics.model.as_deref(), Some(current));
                assert_eq!(metrics.input_tokens, Some(200_000));
                assert_eq!(metrics.output_tokens, Some(10_000 * factor));
                assert_eq!(metrics.est_cost_usd, Some(expected));
            }
        }
    }
}
