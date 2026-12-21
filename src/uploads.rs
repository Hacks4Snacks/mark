use std::fs;
use std::path::Path;

use anyhow::Result;
use chrono::Utc;
use rusqlite::params;
use uuid::Uuid;

use crate::attachments;
use crate::config::{CHUNK_OVERLAP_CHARS, Config, TEXT_EXTENSIONS};
use crate::db::Db;
use crate::embeddings;
use crate::enrich;
use crate::ingest::IngestService;
use crate::persist::window_chunks;

fn extract_pdf(cfg: &Config, data: &[u8]) -> String {
    let Ok(doc) = lopdf::Document::load_mem(data) else {
        return String::new();
    };
    let pages = doc.get_pages();
    let mut out = String::new();
    let mut remaining = cfg.max_extracted_text_chars;
    for (idx, (&page_num, _)) in pages.iter().enumerate() {
        if remaining == 0 || idx >= cfg.max_pdf_pages {
            break;
        }
        let Ok(page_text) = doc.extract_text(&[page_num]) else {
            continue;
        };
        let cleaned = page_text.trim();
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            if remaining <= 1 {
                break;
            }
            out.push('\n');
            remaining -= 1;
        }
        let piece: String = cleaned.chars().take(remaining).collect();
        remaining = remaining.saturating_sub(piece.chars().count());
        out.push_str(&piece);
    }
    out.trim().to_string()
}

fn extract_text(cfg: &Config, filename: &str, data: &[u8]) -> String {
    let ext = Path::new(filename)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    if ext == ".pdf" {
        return extract_pdf(cfg, data);
    }
    let decoded = if TEXT_EXTENSIONS.contains(ext.as_str()) || ext.is_empty() {
        match std::str::from_utf8(data) {
            Ok(s) => s.to_string(),
            Err(_) => data.iter().map(|&b| b as char).collect(),
        }
    } else {
        String::from_utf8_lossy(data).into_owned()
    };
    decoded
        .chars()
        .take(cfg.max_extracted_text_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn index_document_locked(
    cfg: &Config,
    db: &Db,
    title: &str,
    kind: &str,
    content: &str,
    filename: Option<&str>,
    stored_path: Option<&str>,
    mime: Option<&str>,
    size: Option<i64>,
) -> Result<String> {
    let session_id = format!("{kind}-{}", Uuid::new_v4().simple());
    let (summary, tags) = enrich::enrich_text(title, content);
    let mut chunks = window_chunks(content.trim(), cfg.max_chunk_chars, CHUNK_OVERLAP_CHARS)?;
    if chunks.is_empty() {
        chunks.push(title.to_string());
    }
    let tag_text = tags
        .iter()
        .map(|(t, _)| t.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let now = Utc::now().to_rfc3339();

    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO sessions \
         (id, source, title, summary, repository, created_at, updated_at, turn_count, source_path) \
         VALUES (?,?,?,?,?,?,?,?,?)",
        params![
            session_id,
            "upload",
            title,
            summary,
            Option::<String>::None,
            now,
            now,
            1i64,
            stored_path,
        ],
    )?;
    let storage_kind = if kind == "file" && stored_path.is_some() {
        Some("upload")
    } else {
        None
    };
    let capture_version = storage_kind.map(|_| 1i64);
    tx.execute(
        "INSERT INTO documents \
         (session_id, kind, filename, stored_path, mime, size_bytes, content, storage_kind, capture_version) \
         VALUES (?,?,?,?,?,?,?,?,?)",
        params![
            session_id,
            kind,
            filename,
            stored_path,
            mime,
            size,
            content,
            storage_kind,
            capture_version,
        ],
    )?;
    for (tag, score) in &tags {
        tx.execute(
            "INSERT OR IGNORE INTO tags(session_id, tag, score) VALUES (?,?,?)",
            params![session_id, tag, score],
        )?;
    }
    for (i, piece) in chunks.iter().enumerate() {
        tx.execute(
            "INSERT INTO chunks(session_id, source_type, turn_index, content) VALUES (?,?,?,?)",
            params![session_id, "document", i as i64, piece],
        )?;
        let chunk_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO search_index(content, title, tags, chunk_id, session_id, source_type, turn_index) \
             VALUES (?,?,?,?,?,?,?)",
            params![piece, title, tag_text, chunk_id, session_id, "document", i as i64],
        )?;
    }
    embeddings::mark_index_dirty(&tx)?;
    tx.commit()?;
    Ok(session_id)
}

pub fn add_note(
    cfg: &Config,
    db: &Db,
    ingest: &IngestService,
    title: &str,
    text: &str,
    do_embed: bool,
) -> Result<String> {
    let clean_title: String = {
        let t = title.trim();
        let base = if t.is_empty() { "Untitled note" } else { t };
        base.chars().take(200).collect()
    };
    let _gate = ingest.exclusive_guard()?;
    let sid = index_document_locked(
        cfg,
        db,
        &clean_title,
        "note",
        text.trim(),
        None,
        None,
        Some("text/markdown"),
        None,
    )?;
    if let Ok(conn) = db.conn() {
        attachments::cleanup_unreferenced(&conn, cfg);
    }
    if do_embed {
        ingest.try_embed_pending_locked(None);
    }
    Ok(sid)
}

pub fn add_file(
    cfg: &Config,
    db: &Db,
    ingest: &IngestService,
    filename: &str,
    data: &[u8],
    mime: Option<&str>,
    do_embed: bool,
) -> Result<String> {
    let safe_name = Path::new(filename)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "upload.bin".into());
    let ext = Path::new(&safe_name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let stored = cfg
        .uploads_dir
        .join(format!("{}{ext}", Uuid::new_v4().simple()));

    let _gate = ingest.exclusive_guard()?;
    cfg.ensure_dirs()?;
    fs::write(&stored, data)?;
    let content = extract_text(cfg, &safe_name, data);
    let stored_str = stored.to_string_lossy().into_owned();
    let res = index_document_locked(
        cfg,
        db,
        &safe_name,
        "file",
        &content,
        Some(&safe_name),
        Some(&stored_str),
        mime,
        Some(data.len() as i64),
    );
    if let Ok(conn) = db.conn() {
        attachments::cleanup_unreferenced(&conn, cfg);
    }
    let sid = res?;
    if do_embed {
        ingest.try_embed_pending_locked(None);
    }
    Ok(sid)
}
