use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{
    Config, SourceConfig, cursor_global_db_paths, cursor_workspace_storage_roots, expand_tilde,
};
use crate::persist::{
    SessionInput, SessionMetrics, TurnInput, UsagePart, load_file_signatures,
    record_file_signature, write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, cleanup_snapshot, dedup_strings, derive_title,
    epoch_ms_val_to_iso, estimate_tokens, extract_code_blocks, extract_urls, file_mtime_ns,
    recorded_model, snapshot_sqlite, tool_trace, turns_duration, uri_to_path,
};

const BUBBLE_USER: i64 = 1;
const BUBBLE_ASSISTANT: i64 = 2;
const FILE_ARG_KEYS: &[&str] = &[
    "target_file",
    "file_path",
    "relative_workspace_path",
    "path",
    "filename",
    "uri",
];

#[derive(Debug, Clone, Default)]
struct CursorRepo {
    workspace_id: Option<String>,
    path: Option<String>,
}

fn ro_connect(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    Some(conn)
}

fn load_workspace_map(roots: &[PathBuf]) -> HashMap<String, CursorRepo> {
    let mut mapping = HashMap::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let wsdir = entry.path();
            let wsdb = wsdir.join("state.vscdb");
            if !wsdb.is_file() {
                continue;
            }
            let ws_id = entry.file_name().to_string_lossy().into_owned();
            let folder = fs::read_to_string(wsdir.join("workspace.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("folder").cloned());
            let path = uri_to_path(folder.as_ref());

            let Some(con) = ro_connect(&wsdb) else {
                continue;
            };
            let raw: Option<String> = con
                .query_row(
                    "SELECT value FROM ItemTable WHERE key='composer.composerData'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let Some(raw) = raw else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(composers) = parsed.get("allComposers").and_then(|v| v.as_array()) {
                for c in composers {
                    if let Some(cid) = c.get("composerId").and_then(|v| v.as_str()) {
                        mapping.insert(
                            cid.to_string(),
                            CursorRepo {
                                workspace_id: Some(ws_id.clone()),
                                path: path.clone(),
                            },
                        );
                    }
                }
            }
        }
    }
    mapping
}

fn parse_raw_args(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| Value::Object(Map::new())),
        _ => Value::Object(Map::new()),
    }
}

fn looks_like_path(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && (trimmed.contains('/') || trimmed.contains('.'))
}

fn assistant_segment(
    bubble: &Map<String, Value>,
    turn: usize,
    commands: &mut super::MessageCommands,
) -> (String, String, Vec<String>, Vec<String>) {
    let mut text = bubble
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut tools = Vec::new();
    let mut files = Vec::new();

    let thinking = bubble
        .get("thinking")
        .and_then(|t| t.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if let Some(tfd) = bubble.get("toolFormerData").and_then(|v| v.as_object())
        && let Some(name) = tfd
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        tools.push(name.to_string());
        let args = parse_raw_args(tfd.get("rawArgs"));
        let result = parse_raw_args(tfd.get("result"));
        if let Some(command) = super::tool_command(name, &args, super::tool_result_success(&result))
        {
            commands.calls.push((turn, command));
        }
        if let Some(obj) = args.as_object() {
            for key in FILE_ARG_KEYS {
                if let Some(s) = obj.get(*key).and_then(|v| v.as_str())
                    && looks_like_path(s)
                {
                    files.push(s.trim().to_string());
                }
            }
        }
        let mut trace = tool_trace(Some(name), Some(&args));
        let rtext = match tfd.get("result") {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => String::new(),
        };
        let collapsed = rtext.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            let prefix: String = collapsed.chars().take(240).collect();
            trace.push_str(&format!("\n\n  ⮑ {prefix}"));
        }
        if text.is_empty() {
            text = trace;
        } else {
            text = format!("{text}\n\n{trace}");
        }
    }

    (text, thinking, tools, files)
}

fn composer_turns(bubbles: &[Map<String, Value>]) -> Vec<TurnInput> {
    let mut turns: Vec<TurnInput> = Vec::new();
    let mut commands = super::MessageCommands::default();
    let mut cur_user: Option<String> = None;
    let mut cur_asst: Vec<String> = Vec::new();
    let mut cur_think: Vec<String> = Vec::new();
    let mut cur_tools: Vec<String> = Vec::new();
    let mut cur_files: Vec<String> = Vec::new();

    let flush = |turns: &mut Vec<TurnInput>,
                 cur_user: &mut Option<String>,
                 cur_asst: &mut Vec<String>,
                 cur_think: &mut Vec<String>,
                 cur_tools: &mut Vec<String>,
                 cur_files: &mut Vec<String>| {
        if cur_user.is_none() && cur_asst.is_empty() {
            return;
        }
        let asst = cur_asst.concat().trim().to_string();
        let thinking = cur_think.join("\n\n").trim().to_string();
        let user = cur_user.as_deref().unwrap_or("").trim().to_string();
        if !user.is_empty() || !asst.is_empty() {
            let code_blocks = extract_code_blocks(&asst);
            let urls = extract_urls(&format!("{user} {asst}"));
            turns.push(TurnInput {
                turn_index: turns.len() as i64,
                user_message: user,
                assistant_response: asst,
                thinking,
                tools: dedup_strings(std::mem::take(cur_tools)),
                timestamp: None,
                files: dedup_strings(std::mem::take(cur_files)),
                urls,
                code_blocks,
            });
        }
        *cur_user = None;
        cur_asst.clear();
        cur_think.clear();
        cur_tools.clear();
        cur_files.clear();
    };

    for b in bubbles {
        let btype = b.get("type").and_then(|v| v.as_i64());
        if btype == Some(BUBBLE_USER) {
            let txt = b.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if !txt.is_empty() {
                flush(
                    &mut turns,
                    &mut cur_user,
                    &mut cur_asst,
                    &mut cur_think,
                    &mut cur_tools,
                    &mut cur_files,
                );
                cur_user = Some(txt.to_string());
            }
        } else if btype == Some(BUBBLE_ASSISTANT) {
            let (seg, thinking, tools, files) = assistant_segment(b, turns.len(), &mut commands);
            if !seg.is_empty() {
                cur_asst.push(format!("{seg}\n\n"));
            }
            if !thinking.is_empty() {
                cur_think.push(thinking);
            }
            cur_tools.extend(tools);
            cur_files.extend(files);
        }
    }
    flush(
        &mut turns,
        &mut cur_user,
        &mut cur_asst,
        &mut cur_think,
        &mut cur_tools,
        &mut cur_files,
    );
    commands.attach(&mut turns);
    turns
}

fn composer_hash(
    data: &Map<String, Value>,
    headers: &[Value],
    bubbles: &[Map<String, Value>],
) -> String {
    let last = headers
        .last()
        .and_then(|v| v.get("bubbleId"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let updated = data
        .get("lastUpdatedAt")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "None".into());
    let mut digest = Sha256::new();
    digest.update(format!("{updated}:{}:{last}", headers.len()));
    digest.update(serde_json::to_vec(&data.get("modelConfig")).unwrap());
    for bubble in bubbles {
        digest.update(
            serde_json::to_vec(&(
                recorded_model(bubble),
                bubble.get("tokenCount"),
                bubble.get("isRefunded"),
            ))
            .unwrap(),
        );
    }
    hex::encode(digest.finalize())
}

fn cursor_metrics(
    cfg: &Config,
    data: &Map<String, Value>,
    bubbles: &[Map<String, Value>],
    turns: &[TurnInput],
) -> SessionMetrics {
    let configured = data
        .get("modelConfig")
        .and_then(Value::as_object)
        .and_then(|config| {
            recorded_model(config).or_else(|| {
                let [choice] = config.get("selectedModels")?.as_array()?.as_slice() else {
                    return None;
                };
                recorded_model(choice.as_object()?)
            })
        });
    let mut usage = Vec::new();
    let mut prompt = None;
    for bubble in bubbles {
        let kind = bubble.get("type").and_then(Value::as_i64);
        let text = bubble
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if kind == Some(BUBBLE_USER) {
            prompt = Some(text);
            continue;
        }
        if kind != Some(BUBBLE_ASSISTANT) {
            continue;
        }
        let token = |field: &str| {
            bubble.get("tokenCount")?[field]
                .as_i64()
                .filter(|count| *count >= 0)
        };
        let mut input = token("inputTokens");
        let mut output = token("outputTokens");
        if input.unwrap_or(0) == 0 && output.unwrap_or(0) == 0 {
            if text.is_empty() {
                continue;
            }
            input = None;
            output = None;
        }
        let question = prompt.take().unwrap_or("");
        if bubble.get("isRefunded").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let resolved = recorded_model(bubble);
        let part = UsagePart {
            model: resolved.or(configured).map(String::from),
            requested_only: resolved.is_none() && configured.is_some(),
            input_tokens: input.unwrap_or_else(|| estimate_tokens(question)),
            output_tokens: output.unwrap_or_else(|| estimate_tokens(text)),
            input_estimated: input.is_none(),
            output_estimated: output.is_none(),
            premium_requests: (output.unwrap_or(0) > 0).then_some(1.0),
            ..Default::default()
        };
        usage.push(part.priced(
            cfg,
            token("cacheReadTokens").unwrap_or(0),
            token("cacheWriteTokens").unwrap_or(0),
            true,
            0,
        ));
    }
    SessionMetrics::from_usage(usage, turns_duration(turns))
}

fn load_bubbles(
    con: &Connection,
    composer_id: &str,
    data: &Map<String, Value>,
) -> Vec<Map<String, Value>> {
    let headers = data
        .get("fullConversationHeadersOnly")
        .and_then(|v| v.as_array());
    if headers.is_none_or(|h| h.is_empty())
        && let Some(conv) = data.get("conversation").and_then(|v| v.as_array())
    {
        return conv.iter().filter_map(|v| v.as_object().cloned()).collect();
    }
    let mut bubbles = Vec::new();
    let Ok(mut stmt) = con.prepare("SELECT value FROM cursorDiskKV WHERE key = ?") else {
        return bubbles;
    };
    for h in headers.into_iter().flatten() {
        let Some(bid) = h
            .get("bubbleId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let key = format!("bubbleId:{composer_id}:{bid}");
        if let Ok(Some(val_str)) = stmt
            .query_row(params![key], |r| r.get::<_, String>(0))
            .optional()
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&val_str)
        {
            bubbles.push(obj);
        }
    }
    bubbles
}

fn vscdb_signature(store: &Path) -> String {
    // Omit `-shm`: SQLite mutates the volatile WAL-index mtime even on read-only opens.
    ["", "-wal"]
        .into_iter()
        .map(|suffix| {
            let p = PathBuf::from(format!("{}{suffix}", store.display()));
            match fs::metadata(&p) {
                Ok(st) => format!("{}:{}", file_mtime_ns(&st), st.len()),
                Err(_) => "-".into(),
            }
        })
        .collect::<Vec<_>>()
        .join("|")
}

pub struct CursorSource;

impl WatchedSource for CursorSource {
    fn key(&self) -> &'static str {
        "cursor"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["cursor"]
    }

    fn default_config(&self, _cfg: &Config) -> SourceConfig {
        let mut opts = HashMap::new();
        let ws_roots: Vec<Value> = cursor_workspace_storage_roots()
            .into_iter()
            .map(|p| Value::String(p.to_string_lossy().into_owned()))
            .collect();
        opts.insert("workspace_roots".into(), Value::Array(ws_roots));
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: cursor_global_db_paths(),
            label: Some("Cursor".into()),
            options: opts,
        }
    }

    fn fingerprint(&self, _cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let mut parts = Vec::new();
        for store in &scfg.roots {
            // Omit `-shm`: SQLite mutates the volatile WAL-index mtime even on read-only opens.
            for suffix in ["", "-wal"] {
                let p = PathBuf::from(format!("{}{suffix}", store.display()));
                if let Ok(st) = fs::metadata(&p) {
                    parts.push(format!("cu{suffix}:{}:{}", file_mtime_ns(&st), st.len()));
                }
            }
        }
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
        let sigs = load_file_signatures(conn, "cursor:")?;
        let stores: Vec<PathBuf> = scfg.roots.iter().filter(|p| p.exists()).cloned().collect();
        let store_sigs: HashMap<String, String> = stores
            .iter()
            .map(|s| (s.to_string_lossy().into_owned(), vscdb_signature(s)))
            .collect();

        if !rebuild
            && !stores.is_empty()
            && stores.iter().all(|s| {
                let sp = s.to_string_lossy();
                sigs.get(&format!("cursor:{sp}")) == store_sigs.get(sp.as_ref())
            })
        {
            return Ok(counts);
        }

        let ws_roots: Vec<PathBuf> = scfg
            .options
            .get("workspace_roots")
            .and_then(|v| v.as_array())
            .filter(|a| !a.is_empty())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(expand_tilde)
                    .collect()
            })
            .unwrap_or_else(cursor_workspace_storage_roots);
        let wsmap = load_workspace_map(&ws_roots);

        let mut seen = 0usize;
        for store in stores {
            let sp = store.to_string_lossy().into_owned();
            let s_sig = store_sigs.get(&sp).cloned().unwrap_or_default();
            if !rebuild && sigs.get(&format!("cursor:{sp}")).map(String::as_str) == Some(&s_sig) {
                continue;
            }
            let snap_path = cfg.data_dir.join("_cursor_store_snapshot.db");
            let Ok(snap) = snapshot_sqlite(cfg, &store, &snap_path) else {
                continue;
            };
            let con = match Connection::open(&snap) {
                Ok(c) => c,
                Err(_) => {
                    cleanup_snapshot(&snap);
                    continue;
                }
            };

            let keys: Option<Vec<String>> = (|| {
                let mut stmt = con
                    .prepare("SELECT key FROM cursorDiskKV WHERE key LIKE 'composerData:%'")
                    .ok()?;
                let list: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .ok()?
                    .filter_map(Result::ok)
                    .collect();
                Some(list)
            })();
            let Some(keys) = keys else {
                drop(con);
                cleanup_snapshot(&snap);
                continue;
            };

            for key in keys {
                let val_str: Option<String> = con
                    .query_row(
                        "SELECT value FROM cursorDiskKV WHERE key = ?",
                        params![key],
                        |r| r.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                let Some(val_str) = val_str else {
                    continue;
                };
                let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&val_str) else {
                    continue;
                };
                let composer_id = data
                    .get("composerId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| {
                        key.split_once(':')
                            .map(|(_, r)| r)
                            .unwrap_or(&key)
                            .to_string()
                    });
                let headers = data
                    .get("fullConversationHeadersOnly")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let bubbles = load_bubbles(&con, &composer_id, &data);
                let content_hash = composer_hash(&data, &headers, &bubbles);
                let sid = format!("cursor-{composer_id}");
                let prior = existing.get(&sid);
                if !rebuild && prior.is_some_and(|h| h == &content_hash) {
                    counts.skipped += 1;
                    continue;
                }
                let turns = composer_turns(&bubbles);
                if turns.is_empty() {
                    continue;
                }
                let name = data
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let mut title = if name.is_empty() {
                    derive_title(&turns)
                } else {
                    name.to_string()
                };
                if title.chars().count() > 90 {
                    title = format!(
                        "{}...",
                        title.chars().take(90).collect::<String>().trim_end()
                    );
                }
                let created = epoch_ms_val_to_iso(data.get("createdAt"));
                let updated =
                    epoch_ms_val_to_iso(data.get("lastUpdatedAt")).or_else(|| created.clone());
                let repo = wsmap.get(&composer_id);
                let metrics = cursor_metrics(cfg, &data, &bubbles, &turns);

                let session = SessionInput {
                    id: sid,
                    source: "cursor".into(),
                    source_adapter: Some("cursor".into()),
                    title,
                    workspace_id: repo.and_then(|r| r.workspace_id.clone()),
                    repository: repo
                        .and_then(|info| super::repo_from_cwd(None, info.path.as_deref())),
                    repo_path: repo.and_then(|r| r.path.clone()),
                    requester: None,
                    responder: Some("cursor".into()),
                    created_at: created,
                    updated_at: updated,
                    source_path: Some(format!("{sp}::{composer_id}")),
                    content_hash,
                    turns,
                    metrics,
                    extra_files: Vec::new(),
                    attachments: Vec::new(),
                };
                write_session_tx(conn, cfg, &session)?;
                if prior.is_none() {
                    counts.added += 1;
                } else {
                    counts.updated += 1;
                }
                seen += 1;
                if let Some(cb) = progress
                    && seen.is_multiple_of(25)
                {
                    cb(&format!("Indexed {seen} Cursor conversations..."));
                }
            }

            drop(con);
            cleanup_snapshot(&snap);
            record_file_signature(conn, &format!("cursor:{sp}"), &s_sig)?;
        }

        Ok(counts)
    }
}
