use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Result;
use base64::Engine;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::attachments;
use crate::config::{Config, SourceConfig, vscode_storage_roots};
use crate::persist::{
    AttachmentInput, SessionInput, SessionMetrics, TurnInput, UsagePart, load_file_signatures,
    record_file_signature, write_session_tx,
};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, dedup_strings, derive_title, epoch_ms_val_to_iso,
    extract_code_blocks, extract_urls, file_mtime_ns, friendly_repo, model_id, turn_usage,
    turns_duration, uri_to_path,
};

static MD_LINK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\]\(([^)]+)\)").unwrap());
static TRAILING_FENCE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n```\s*$").unwrap());

#[derive(Debug, Clone, Default)]
pub struct WorkspaceFolder {
    pub path: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceInfo {
    pub path: Option<String>,
    pub name: Option<String>,
    pub folders: Vec<WorkspaceFolder>,
}

fn workspace_folders(descriptor_uri: &Value) -> Vec<String> {
    let Some(wpath) = uri_to_path(Some(descriptor_uri)) else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(&wpath) else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let base = Path::new(&wpath).parent().unwrap_or_else(|| Path::new("/"));
    let mut out = Vec::new();
    if let Some(arr) = data.get("folders").and_then(|v| v.as_array()) {
        for entry in arr {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let p_opt = obj
                .get("uri")
                .and_then(|u| uri_to_path(Some(u)))
                .or_else(|| obj.get("path").and_then(|x| x.as_str()).map(String::from));
            let Some(mut p) = p_opt.filter(|s| !s.is_empty()) else {
                continue;
            };
            if !p.starts_with('/') && !p.contains("://") {
                if let Ok(resolved) = fs::canonicalize(base.join(&p)) {
                    p = resolved.to_string_lossy().into_owned();
                } else {
                    p = base.join(&p).to_string_lossy().into_owned();
                }
            }
            out.push(p);
        }
    }
    out
}

pub fn load_workspace_map(roots: &[PathBuf]) -> HashMap<String, WorkspaceInfo> {
    let mut mapping = HashMap::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let ws_dir = entry.path();
            if !ws_dir.is_dir() {
                continue;
            }
            let wj = ws_dir.join("workspace.json");
            let Ok(raw) = fs::read_to_string(&wj) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let ws_id = entry.file_name().to_string_lossy().into_owned();
            let folder = data.get("folder").and_then(|f| uri_to_path(Some(f)));
            let mut folders: Vec<String> = folder.iter().cloned().collect();
            let mut primary = folder;
            if folders.is_empty()
                && let Some(ws_val) = data.get("workspace")
            {
                folders = workspace_folders(ws_val);
                primary = folders.first().cloned();
            }
            let name = friendly_repo(primary.as_deref());
            let folder_structs = folders
                .into_iter()
                .map(|f| WorkspaceFolder {
                    name: friendly_repo(Some(&f)),
                    path: f,
                })
                .collect();
            mapping.insert(
                ws_id,
                WorkspaceInfo {
                    path: primary,
                    name,
                    folders: folder_structs,
                },
            );
        }
    }
    mapping
}

fn part_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => obj
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn resolve_md_links(text: &str, uris: Option<&Map<String, Value>>) -> String {
    MD_LINK_RE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let uri = &caps[1];
            let resolved = uris
                .and_then(|m| m.get(uri))
                .and_then(|v| uri_to_path(Some(v)))
                .or_else(|| uri_to_path(Some(&Value::String(uri.to_string()))));
            if let Some(path) = resolved
                && let Some(fname) = Path::new(&path).file_name()
            {
                return format!("`{}`", fname.to_string_lossy());
            }
            uri.to_string()
        })
        .into_owned()
}

fn message_part_text(msg: Option<&Value>) -> String {
    let Some(obj) = msg.and_then(|v| v.as_object()) else {
        return String::new();
    };
    let Some(val) = obj.get("value").and_then(|v| v.as_str()) else {
        return String::new();
    };
    resolve_md_links(val, obj.get("uris").and_then(|u| u.as_object()))
}

fn inline_ref_text(ref_val: Option<&Value>) -> String {
    let Some(obj) = ref_val.and_then(|v| v.as_object()) else {
        return String::new();
    };
    if let Some(name) = obj.get("name").and_then(|v| v.as_str())
        && !name.trim().is_empty()
    {
        return format!("`{}`", name.trim());
    }
    let path = obj
        .get("location")
        .and_then(|l| l.get("uri"))
        .and_then(|u| uri_to_path(Some(u)))
        .or_else(|| uri_to_path(ref_val));
    if let Some(p) = path
        && let Some(fname) = Path::new(&p).file_name()
    {
        return format!("`{}`", fname.to_string_lossy());
    }
    String::new()
}

fn text_edit_text(part: &Map<String, Value>) -> String {
    let mut chunks = String::new();
    if let Some(groups) = part.get("edits").and_then(|v| v.as_array()) {
        for g in groups {
            if let Some(edits) = g.as_array() {
                for edit in edits {
                    if let Some(text) = edit.get("text").and_then(|v| v.as_str()) {
                        chunks.push_str(text);
                    }
                }
            }
        }
    }
    chunks
}

fn fence_lang(path: Option<&str>) -> String {
    path.and_then(|p| Path::new(p).extension())
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_fence_only(text: &str) -> bool {
    text.replace('`', "").trim().is_empty()
}

fn ref_path(ref_val: Option<&Value>) -> Option<String> {
    let obj = ref_val?.as_object()?;
    if let Some(p) = obj
        .get("location")
        .and_then(|l| l.get("uri"))
        .and_then(|u| uri_to_path(Some(u)))
    {
        return Some(p);
    }
    uri_to_path(ref_val)
}

fn strip_trailing_fence_opener(segments: &mut [String]) {
    if let Some(last) = segments.last_mut() {
        *last = TRAILING_FENCE_RE.replace(last, "").into_owned();
    }
}

fn tool_message_paths(part: &Map<String, Value>) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["pastTenseMessage", "invocationMessage"] {
        if let Some(uris) = part
            .get(key)
            .and_then(|m| m.get("uris"))
            .and_then(|u| u.as_object())
        {
            for v in uris.values() {
                if let Some(p) = uri_to_path(Some(v)) {
                    paths.push(p);
                }
            }
        }
    }
    paths
}

fn append_code_fence(segments: &mut Vec<String>, uri_path: Option<&str>, content: &str) {
    let body = content.trim_end();
    if body.is_empty() {
        return;
    }
    let lang = fence_lang(uri_path);
    segments.push(format!("\n```{lang}\n{body}\n```\n"));
}

struct ExtractedResponse {
    text: String,
    thinking: String,
    tools: Vec<String>,
    commands: Vec<crate::persist::CodeBlockInput>,
    files: Vec<String>,
    urls: Vec<String>,
}

fn extract_response(parts: Option<&Value>) -> ExtractedResponse {
    let Some(arr) = parts.and_then(|v| v.as_array()) else {
        return ExtractedResponse {
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            files: Vec::new(),
            urls: Vec::new(),
        };
    };

    let mut text_segments: Vec<String> = Vec::new();
    let mut think_segments: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut commands = Vec::new();
    let mut files: Vec<String> = Vec::new();

    let mut i = 0;
    while i < arr.len() {
        let p = &arr[i];
        i += 1;
        let Some(obj) = p.as_object() else {
            if let Some(s) = p.as_str() {
                text_segments.push(s.to_string());
            }
            continue;
        };
        let kind = obj.get("kind").and_then(|k| k.as_str());
        if kind.is_none() && obj.contains_key("value") {
            let raw = part_text(obj.get("value"));
            let resolved = resolve_md_links(&raw, obj.get("uris").and_then(|u| u.as_object()));
            if !is_fence_only(&resolved) {
                text_segments.push(resolved);
            }
        } else if kind == Some("thinking") {
            let seg = part_text(obj.get("value").or_else(|| obj.get("text")));
            if !seg.trim().is_empty() {
                think_segments.push(seg.trim().to_string());
            }
        } else if kind == Some("inlineReference") {
            let r = obj.get("inlineReference").or_else(|| obj.get("reference"));
            let label = inline_ref_text(r);
            if !label.is_empty() {
                text_segments.push(label);
            }
            if let Some(path) = ref_path(r) {
                files.push(path);
            }
        } else if kind == Some("codeblockUri") {
            let uri_path = uri_to_path(obj.get("uri"));
            if let Some(ref up) = uri_path {
                files.push(up.clone());
            }
            if let Some(nxt) = arr.get(i).and_then(|v| v.as_object())
                && nxt.get("kind").and_then(|k| k.as_str()) == Some("textEditGroup")
            {
                let edit_path = uri_to_path(nxt.get("uri")).or_else(|| uri_path.clone());
                if let Some(ref ep) = edit_path {
                    files.push(ep.clone());
                }
                let content = text_edit_text(nxt);
                strip_trailing_fence_opener(&mut text_segments);
                if !content.trim().is_empty() {
                    append_code_fence(&mut text_segments, edit_path.as_deref(), &content);
                }
                i += 1;
            }
        } else if kind == Some("textEditGroup") {
            let uri_path = uri_to_path(obj.get("uri"));
            if let Some(ref up) = uri_path {
                files.push(up.clone());
            }
            let content = text_edit_text(obj);
            if !content.trim().is_empty() {
                strip_trailing_fence_opener(&mut text_segments);
                append_code_fence(&mut text_segments, uri_path.as_deref(), &content);
            }
        } else if kind == Some("toolInvocationSerialized") {
            if let Some(t) = obj
                .get("toolId")
                .or_else(|| obj.get("toolName"))
                .and_then(|v| v.as_str())
            {
                tools.push(t.to_string());
                if let Some(data) = obj.get("toolSpecificData")
                    && let Some(command) =
                        super::tool_command(t, data, super::tool_result_success(data))
                {
                    commands.push(command);
                }
            }
            files.extend(tool_message_paths(obj));
            let is_complete = obj
                .get("isComplete")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut msg = if is_complete {
                message_part_text(obj.get("pastTenseMessage"))
            } else {
                message_part_text(obj.get("invocationMessage"))
            };
            if msg.trim().is_empty() {
                msg = message_part_text(obj.get("pastTenseMessage"));
                if msg.trim().is_empty() {
                    msg = message_part_text(obj.get("invocationMessage"));
                }
            }
            if !msg.trim().is_empty() {
                text_segments.push(format!("\n{}\n", msg.trim()));
            }
        }
    }

    let text = text_segments.concat().trim().to_string();
    let urls = extract_urls(&text);
    ExtractedResponse {
        text,
        thinking: think_segments.join("\n\n").trim().to_string(),
        tools,
        commands,
        files,
        urls,
    }
}

fn content_references(req: &Map<String, Value>) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut urls = Vec::new();
    if let Some(arr) = req.get("contentReferences").and_then(|v| v.as_array()) {
        for cr in arr {
            let Some(obj) = cr.as_object() else {
                continue;
            };
            let ref_val = obj.get("reference").or_else(|| obj.get("value"));
            if let Some(path) = uri_to_path(ref_val) {
                if path.starts_with("http") {
                    urls.push(path);
                } else {
                    files.push(path);
                }
            }
        }
    }
    (files, urls)
}

fn parse_turn(req: &Map<String, Value>, index: i64) -> TurnInput {
    let user_text = match req.get("message") {
        Some(Value::Object(m)) => m
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let resp = extract_response(req.get("response"));
    let (cr_files, cr_urls) = content_references(req);
    let mut code_blocks = extract_code_blocks(&resp.text);
    code_blocks.extend(resp.commands);
    let mut files = resp.files;
    files.extend(cr_files);
    let mut urls = resp.urls;
    urls.extend(cr_urls);

    TurnInput {
        turn_index: index,
        user_message: user_text.trim().to_string(),
        assistant_response: resp.text,
        thinking: resp.thinking,
        tools: dedup_strings(resp.tools),
        timestamp: epoch_ms_val_to_iso(req.get("timestamp")),
        files: dedup_strings(files),
        urls: dedup_strings(urls),
        code_blocks,
    }
}

fn request_usage(cfg: &Config, request: &Value, turn: &TurnInput) -> UsagePart {
    let result = &request["result"];
    let metadata = &result["metadata"];
    let resolved =
        model_id(&metadata["resolvedModel"]).or_else(|| model_id(&result["resolvedModel"]));
    let model = resolved.or_else(|| model_id(&request["modelId"]));
    let tokens = |names: &[&str]| {
        [metadata, &metadata["usage"], &result["usage"], request]
            .into_iter()
            .find_map(|fields| {
                names
                    .iter()
                    .find_map(|name| fields[*name].as_i64().filter(|count| *count >= 0))
            })
    };
    let input = tokens(&["promptTokens", "inputTokens"]);
    let output = tokens(&["outputTokens", "completionTokens"]);
    let cached = tokens(&["cacheReadTokens", "cachedInputTokens"])
        .or_else(|| request["promptTokenDetails"]["cachedTokens"].as_i64())
        .unwrap_or(0);
    let mut usage = turn_usage(turn, input, output);
    usage.model = model.map(String::from);
    usage.requested_only = resolved.is_none() && model.is_some();
    usage.priced(
        cfg,
        cached,
        tokens(&["cacheWriteTokens"]).unwrap_or(0),
        true,
        0,
    )
}

fn is_request(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|o| o.contains_key("requestId") && o.contains_key("message"))
}

fn apply_session_edit(session: &mut Value, mut event: Map<String, Value>) -> Option<()> {
    let kind = event.get("kind")?.as_u64()?;
    let value = event.remove("v");
    if kind == 0 {
        *session = value.filter(Value::is_object)?;
        return Some(());
    }
    let path = match event.remove("k") {
        Some(Value::Array(path)) => path,
        None if kind == 2 => {
            let first = value.as_ref()?.as_array()?.first()?;
            if is_request(first) {
                vec![Value::from("requests")]
            } else {
                let last = session.get("requests")?.as_array()?.len().checked_sub(1)?;
                vec![
                    Value::from("requests"),
                    Value::from(last),
                    Value::from("response"),
                ]
            }
        }
        _ => return None,
    };
    let (key, parents) = path.split_last()?;
    let mut parent = session;
    for part in parents {
        parent = match part {
            Value::String(name) => parent.get_mut(name)?,
            _ => parent.get_mut(usize::try_from(part.as_u64()?).ok()?)?,
        };
    }
    let target = match key {
        Value::String(name) => {
            let fields = parent.as_object_mut()?;
            if kind == 3 || (kind == 1 && value.is_none()) {
                fields.remove(name);
                return Some(());
            }
            fields.entry(name.clone()).or_insert(Value::Null)
        }
        _ => parent.get_mut(usize::try_from(key.as_u64()?).ok()?)?,
    };
    match kind {
        1 => *target = value.unwrap_or(Value::Null),
        3 => *target = Value::Null,
        2 => {
            let additions = match value {
                Some(Value::Array(items)) => items,
                None => Vec::new(),
                _ => return None,
            };
            if target.is_null() {
                *target = Value::Array(Vec::new());
            }
            let items = target.as_array_mut()?;
            if let Some(index) = event.get("i") {
                let start = usize::try_from(index.as_u64()?).ok()?;
                if start > items.len() {
                    return None;
                }
                items.truncate(start);
            }
            items.extend(additions);
        }
        _ => return None,
    }
    Some(())
}

fn reconstruct_jsonl(text: &str) -> Option<Map<String, Value>> {
    let mut session = Value::Object(Map::new());
    for line in text.lines() {
        if let Ok(Value::Object(event)) = serde_json::from_str(line) {
            apply_session_edit(&mut session, event);
        }
    }
    let Value::Object(mut result) = session else {
        return None;
    };
    let requests = result.get("requests")?.as_array()?;
    if result.get("lastMessageDate").is_none_or(Value::is_null)
        && let Some(timestamp) = requests
            .iter()
            .filter_map(|request| request.get("timestamp")?.as_i64())
            .max()
    {
        result.insert("lastMessageDate".into(), timestamp.into());
    }
    Some(result)
}

fn load_session_data(path: &Path, raw: &[u8]) -> Option<Map<String, Value>> {
    let text = String::from_utf8_lossy(raw);
    let is_jsonl = path.extension().and_then(|e| e.to_str()) == Some("jsonl");
    if !is_jsonl
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
        && obj.contains_key("requests")
        && !obj.contains_key("kind")
    {
        return Some(obj);
    }
    reconstruct_jsonl(&text)
}

fn decode_session_id(name: &str) -> Option<String> {
    let pad = "=".repeat((4 - (name.len() % 4)) % 4);
    let padded = format!("{name}{pad}");
    for engine in [
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::STANDARD,
    ] {
        if let Ok(bytes) = engine.decode(padded.as_bytes())
            && let Ok(s) = String::from_utf8(bytes)
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.chars().all(|c| !c.is_control()) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn session_memory_attachments(
    cfg: &Config,
    ws_dir: &Path,
    session_id: &str,
) -> Vec<AttachmentInput> {
    let base = ws_dir
        .join("GitHub.copilot-chat")
        .join("memory-tool")
        .join("memories");
    if !base.is_dir() {
        return Vec::new();
    }
    let mut dirs_vec: Vec<PathBuf> = fs::read_dir(&base)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs_vec.sort();

    let mut out = Vec::new();
    for d in dirs_vec {
        let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "repo" || decode_session_id(name).as_deref() != Some(session_id) {
            continue;
        }
        let mut md_files: Vec<PathBuf> = walkdir::WalkDir::new(&d)
            .into_iter()
            .flatten()
            .filter(|e| {
                e.file_type().is_file()
                    && e.path().extension().and_then(|s| s.to_str()) == Some("md")
            })
            .map(|e| e.into_path())
            .collect();
        md_files.sort();
        for md in md_files {
            if let Some(att) = attachments::inline_file(cfg, &md, &d) {
                out.push(att);
            }
        }
    }
    out
}

pub fn parse_session(
    cfg: &Config,
    path: &Path,
    wsmap: &HashMap<String, WorkspaceInfo>,
) -> Option<SessionInput> {
    let raw = fs::read(path).ok()?;
    let data = load_session_data(path, &raw)?;
    let requests = data.get("requests").and_then(|v| v.as_array())?;
    let turns: Vec<TurnInput> = requests
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.as_object().map(|obj| parse_turn(obj, i as i64)))
        .filter(|t| !t.user_message.is_empty() || !t.assistant_response.is_empty())
        .collect();
    if turns.is_empty() {
        return None;
    }

    let parent = path.parent()?;
    let grandparent = parent.parent();
    let workspace_id =
        if parent.file_name().and_then(|n| n.to_str()) == Some("emptyWindowChatSessions") {
            None
        } else {
            grandparent
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        };
    let repo = workspace_id.as_deref().and_then(|id| wsmap.get(id));
    let session_id = data
        .get("sessionId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let atts = grandparent
        .map(|ws_dir| session_memory_attachments(cfg, ws_dir, &session_id))
        .unwrap_or_default();

    let created = epoch_ms_val_to_iso(data.get("creationDate"));
    let updated = epoch_ms_val_to_iso(data.get("lastMessageDate")).or_else(|| created.clone());
    let title = derive_title(&turns);
    let usage = turns
        .iter()
        .map(|turn| request_usage(cfg, &requests[turn.turn_index as usize], turn))
        .collect();
    let metrics = SessionMetrics::from_usage(usage, turns_duration(&turns));

    Some(SessionInput {
        id: session_id,
        source: "vscode".into(),
        source_adapter: Some("vscode".into()),
        title,
        workspace_id,
        repository: repo.and_then(|info| super::repo_from_cwd(None, info.path.as_deref())),
        repo_path: repo.and_then(|r| r.path.clone()),
        requester: data
            .get("requesterUsername")
            .and_then(|v| v.as_str())
            .map(String::from),
        responder: data
            .get("responderUsername")
            .and_then(|v| v.as_str())
            .map(String::from),
        created_at: created,
        updated_at: updated,
        source_path: Some(path.to_string_lossy().into_owned()),
        content_hash: hex::encode(Sha256::digest(&raw)),
        turns,
        metrics,
        extra_files: Vec::new(),
        attachments: atts,
    })
}

pub fn iter_session_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen_empty: HashSet<PathBuf> = HashSet::new();
    for root in roots {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let cs = entry.path().join("chatSessions");
                if cs.is_dir()
                    && let Ok(files) = fs::read_dir(&cs)
                {
                    for f in files.flatten() {
                        let p = f.path();
                        if matches!(
                            p.extension().and_then(|e| e.to_str()),
                            Some("json" | "jsonl")
                        ) {
                            paths.push(p);
                        }
                    }
                }
            }
        }
        if let Some(parent) = root.parent() {
            let empty = parent.join("globalStorage").join("emptyWindowChatSessions");
            if empty.is_dir()
                && seen_empty.insert(empty.clone())
                && let Ok(files) = fs::read_dir(&empty)
            {
                for f in files.flatten() {
                    let p = f.path();
                    if matches!(
                        p.extension().and_then(|e| e.to_str()),
                        Some("json" | "jsonl")
                    ) {
                        paths.push(p);
                    }
                }
            }
        }
    }
    paths.sort();
    paths
}

pub struct VSCodeSource;

impl WatchedSource for VSCodeSource {
    fn key(&self) -> &'static str {
        "vscode"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["vscode"]
    }

    fn default_config(&self, _cfg: &Config) -> SourceConfig {
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: vscode_storage_roots(),
            label: Some("VS Code chat".into()),
            options: HashMap::new(),
        }
    }

    fn fingerprint(&self, _cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let mut count = 0usize;
        let mut newest: i128 = 0;
        for f in iter_session_paths(&scfg.roots) {
            if let Ok(st) = fs::metadata(&f) {
                count += 1;
                let m = file_mtime_ns(&st);
                if m > newest {
                    newest = m;
                }
            }
        }
        Ok(format!("vs:{count}:{newest}"))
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
        let wsmap = load_workspace_map(&scfg.roots);
        let sigs = load_file_signatures(conn, "")?;
        let mut counts = IngestCounts::default();

        // Filter unchanged files before parsing in parallel with Rayon.
        let mut to_parse: Vec<(PathBuf, String, String)> = Vec::new();
        for path in iter_session_paths(&scfg.roots) {
            let Ok(st) = fs::metadata(&path) else {
                continue;
            };
            let sp = path.to_string_lossy().into_owned();
            let sig = format!("{}:{}", file_mtime_ns(&st), st.len());
            if !rebuild && sigs.get(&sp).map(String::as_str) == Some(sig.as_str()) {
                counts.skipped += 1;
                continue;
            }
            to_parse.push((path, sp, sig));
        }

        let parsed: Vec<(String, String, Option<SessionInput>)> = to_parse
            .into_par_iter()
            .map(|(path, sp, sig)| {
                let session = parse_session(cfg, &path, &wsmap);
                (sp, sig, session)
            })
            .collect();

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
            if let Some(cb) = progress {
                cb(&format!("Indexed VS Code: {:?}", session.title));
            }
        }
        Ok(counts)
    }
}
