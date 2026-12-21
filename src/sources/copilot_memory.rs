use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::attachments;
use crate::config::{Config, SourceConfig, vscode_storage_roots};
use crate::persist::{
    SessionInput, SessionMetrics, TurnInput, load_file_signatures, record_file_signature,
    write_session_tx,
};
use crate::sources::vscode::{WorkspaceFolder, WorkspaceInfo, load_workspace_map};
use crate::sources::{
    IngestCounts, ProgressCb, WatchedSource, extract_code_blocks, extract_urls, file_mtime_ns,
};

fn iter_memory_files(roots: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let memories = entry
                .path()
                .join("GitHub.copilot-chat")
                .join("memory-tool")
                .join("memories");
            if !memories.is_dir() {
                continue;
            }
            let mut mds: Vec<PathBuf> = walkdir::WalkDir::new(&memories)
                .into_iter()
                .flatten()
                .filter(|e| {
                    e.file_type().is_file()
                        && e.path().extension().and_then(|s| s.to_str()) == Some("md")
                })
                .map(|e| e.into_path())
                .collect();
            mds.sort();
            for p in mds {
                out.push((memories.clone(), p));
            }
        }
    }
    out
}

fn scope(memories: &Path, path: &Path) -> &'static str {
    let Ok(rel) = path.strip_prefix(memories) else {
        return "user";
    };
    let parts: Vec<_> = rel.components().collect();
    if parts.len() < 2 {
        "user"
    } else if parts[0].as_os_str() == "repo" {
        "repo"
    } else {
        "session"
    }
}

fn match_folder<'a>(folders: &'a [WorkspaceFolder], stem: &str) -> &'a WorkspaceFolder {
    let low = stem.to_lowercase();
    let prefix_len = |name: Option<&str>| -> usize {
        low.chars()
            .zip(name.unwrap_or("").to_lowercase().chars())
            .take_while(|(a, b)| a == b)
            .count()
    };
    let best = folders
        .iter()
        .max_by_key(|f| prefix_len(f.name.as_deref()))
        .unwrap();
    if prefix_len(best.name.as_deref()) >= 3 {
        best
    } else {
        &folders[0]
    }
}

fn timestamps(meta: &fs::Metadata) -> (String, String) {
    let updated = DateTime::<Utc>::from_timestamp(meta.mtime(), meta.mtime_nsec() as u32)
        .unwrap_or_else(Utc::now)
        .to_rfc3339();
    let created = meta
        .created()
        .ok()
        .map(|st| DateTime::<Utc>::from(st).to_rfc3339())
        .unwrap_or_else(|| updated.clone());
    (created, updated)
}

fn parse_memory_file(
    cfg: &Config,
    memories: &Path,
    path: &Path,
    wsmap: &HashMap<String, WorkspaceInfo>,
) -> Option<SessionInput> {
    let raw = fs::read(path).ok()?;
    let meta = fs::metadata(path).ok()?;
    let text = String::from_utf8_lossy(&raw).trim().to_string();
    let att = attachments::inline_file(cfg, path, memories);

    let sc = scope(memories, path);
    let ws_id = memories
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned());
    let info = ws_id.as_deref().and_then(|id| wsmap.get(id));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut repo_name = info.and_then(|i| i.name.clone());
    let mut repo_path = info.and_then(|i| i.path.clone());

    let (title, context) = if sc == "repo" {
        if let Some(info) = info
            && info.folders.len() > 1
        {
            let best = match_folder(&info.folders, &stem);
            repo_name = best.name.clone();
            repo_path = Some(best.path.clone());
        }
        (
            format!("Repo memory · {stem}"),
            format!(
                "Repository memory ({})",
                repo_name.as_deref().unwrap_or("workspace")
            ),
        )
    } else {
        (format!("Memory · {stem}"), "User memory".to_string())
    };

    let (created, updated) = timestamps(&meta);
    let code_blocks = extract_code_blocks(&text);
    let urls = extract_urls(&text);
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let turn = TurnInput {
        turn_index: 0,
        user_message: format!("{context}: {fname}"),
        assistant_response: text,
        thinking: String::new(),
        tools: Vec::new(),
        timestamp: Some(updated.clone()),
        files: Vec::new(),
        urls,
        code_blocks,
    };

    let id_digest = hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()));
    Some(SessionInput {
        id: format!("copilot-memory-{}", &id_digest[..16]),
        source: "copilot_memory".into(),
        source_adapter: Some("copilot_memory".into()),
        title,
        workspace_id: ws_id,
        repository: super::repo_from_cwd(repo_name.as_deref(), repo_path.as_deref()),
        repo_path,
        requester: None,
        responder: Some("GitHub Copilot".into()),
        created_at: Some(created),
        updated_at: Some(updated),
        source_path: Some(path.to_string_lossy().into_owned()),
        content_hash: hex::encode(Sha256::digest(&raw)),
        turns: vec![turn],
        metrics: SessionMetrics {
            duration_seconds: None,
            model: None,
            input_tokens: Some(0),
            output_tokens: Some(0),
            premium_requests: None,
            aiu: None,
            est_cost_usd: Some(0.0),
            tokens_estimated: 0,
            usage: Vec::new(),
        },
        extra_files: Vec::new(),
        attachments: att.into_iter().collect(),
    })
}

pub struct CopilotMemorySource;

impl WatchedSource for CopilotMemorySource {
    fn key(&self) -> &'static str {
        "copilot_memory"
    }

    fn row_sources(&self) -> &'static [&'static str] {
        &["copilot_memory"]
    }

    fn default_config(&self, _cfg: &Config) -> SourceConfig {
        SourceConfig {
            key: self.key().into(),
            enabled: true,
            roots: vscode_storage_roots(),
            label: Some("Copilot memory".into()),
            options: HashMap::new(),
        }
    }

    fn fingerprint(&self, _cfg: &Config, scfg: &SourceConfig) -> Result<String> {
        let mut count = 0usize;
        let mut newest: i128 = 0;
        for (memories, path) in iter_memory_files(&scfg.roots) {
            if scope(&memories, &path) == "session" {
                continue;
            }
            if let Ok(st) = fs::metadata(&path) {
                count += 1;
                let m = file_mtime_ns(&st);
                if m > newest {
                    newest = m;
                }
            }
        }
        Ok(format!(
            "mem:v{}:{count}:{newest}",
            attachments::CAPTURE_VERSION
        ))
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
        let ver_prefix = format!("v{}:", attachments::CAPTURE_VERSION);

        for (memories, path) in iter_memory_files(&scfg.roots) {
            if scope(&memories, &path) == "session" {
                continue;
            }
            let Ok(st) = fs::metadata(&path) else {
                continue;
            };
            let sp = path.to_string_lossy().into_owned();
            let prev_sig = sigs.get(&sp);
            let att_current = prev_sig.is_some_and(|s| s.starts_with(&ver_prefix));
            let sig = format!(
                "v{}:{}:{}",
                attachments::CAPTURE_VERSION,
                file_mtime_ns(&st),
                st.len()
            );
            if !rebuild && prev_sig.map(String::as_str) == Some(sig.as_str()) {
                counts.skipped += 1;
                continue;
            }
            let session_opt = parse_memory_file(cfg, &memories, &path, &wsmap);
            record_file_signature(conn, &sp, &sig)?;
            let Some(session) = session_opt else {
                continue;
            };
            let prior = existing.get(&session.id);
            if !rebuild && att_current && prior.is_some_and(|h| h == &session.content_hash) {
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
                cb(&format!("Indexed memory: {:?}", session.title));
            }
        }
        Ok(counts)
    }
}
