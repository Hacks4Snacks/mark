use std::path::Path as StdPath;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::{ApiError, ApiResult, AppState};
use crate::attachments;
use crate::config::MAX_TAG_CHARS;
use crate::exporting;
use crate::render;
use crate::repositories::{sessions as sessions_repo, usage as usage_repo};

fn safe_filename(name: Option<&str>, fallback: &str) -> String {
    let base = StdPath::new(name.unwrap_or(""))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = base
        .trim()
        .chars()
        .filter(|&c| c >= ' ' && c != '"' && c != '\\')
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn render_turn(
    turn: &Value,
    allow_deferred: bool,
    inline_cap: usize,
    max_highlight_chars: usize,
) -> Value {
    let um = turn
        .get("user_message")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let ar = turn
        .get("assistant_response")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let th = turn.get("thinking").and_then(|v| v.as_str()).unwrap_or("");
    let content_chars = turn
        .get("content_chars")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or_else(|| um.len() + ar.len() + th.len());

    let tools: Value = match turn.get("tools") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!([])),
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };

    let mut out = Map::new();
    out.insert(
        "turn_index".into(),
        turn.get("turn_index").cloned().unwrap_or(json!(0)),
    );
    out.insert(
        "timestamp".into(),
        turn.get("timestamp").cloned().unwrap_or(Value::Null),
    );
    out.insert("content_chars".into(), json!(content_chars));
    out.insert("tools".into(), tools);
    if turn
        .get("preview")
        .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
        .unwrap_or(false)
    {
        out.insert("preview".into(), Value::Bool(true));
    }
    if allow_deferred && content_chars > inline_cap {
        out.insert("deferred".into(), Value::Bool(true));
        return Value::Object(out);
    }
    out.insert("deferred".into(), Value::Bool(false));
    out.insert(
        "user_html".into(),
        Value::String(render::render_markdown_with_limit(um, max_highlight_chars)),
    );
    out.insert(
        "assistant_html".into(),
        Value::String(render::render_markdown_with_limit(ar, max_highlight_chars)),
    );
    out.insert(
        "thinking_html".into(),
        Value::String(if th.is_empty() {
            String::new()
        } else {
            render::render_markdown_with_limit(th, max_highlight_chars)
        }),
    );
    Value::Object(out)
}

fn render_turn_page(turns: &[Value], inline_cap: usize, max_highlight_chars: usize) -> Vec<Value> {
    if turns.len() >= 4 {
        turns
            .par_iter()
            .map(|t| render_turn(t, true, inline_cap, max_highlight_chars))
            .collect()
    } else {
        turns
            .iter()
            .map(|t| render_turn(t, true, inline_cap, max_highlight_chars))
            .collect()
    }
}

fn attachment_metadata(att: &Value) -> Value {
    let mut map = att.as_object().cloned().unwrap_or_default();
    let kind = map
        .get("storage_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let downloadable = matches!(kind.as_str(), "inline" | "managed");
    map.insert(
        "category".into(),
        Value::String(if kind == "inline" { "memory" } else { "agent" }.into()),
    );
    map.insert("downloadable".into(), Value::Bool(downloadable));
    map.insert("content_available".into(), Value::Bool(downloadable));
    map.insert("content".into(), Value::Null);
    for secret in [
        "source_path",
        "stored_path",
        "storage_kind",
        "sha256",
        "capture_version",
    ] {
        map.remove(secret);
    }
    Value::Object(map)
}

#[derive(Debug, Deserialize)]
struct SessionDetailParams {
    turns_offset: Option<usize>,
    turns_limit: Option<usize>,
    turn_index: Option<i64>,
}

async fn api_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<SessionDetailParams>,
) -> ApiResult<Json<Value>> {
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let turns_limit = p
            .turns_limit
            .unwrap_or(st.cfg.detail_turn_page_size)
            .clamp(1, 500);
        let mut turns_offset = p.turns_offset.unwrap_or(0);
        let mut target_offset: Option<usize> = None;
        if let Some(ti) = p.turn_index {
            if ti < 0 {
                return Err(ApiError::unprocessable("turn_index must be >= 0"));
            }
            target_offset = sessions_repo::turn_offset(&st.db, &session_id, ti)?;
            turns_offset = target_offset
                .map(|off| (off / turns_limit) * turns_limit)
                .unwrap_or(0);
        }
        let Some(mut session) = st.search.get_session(
            &session_id,
            turns_offset,
            Some(turns_limit),
            Some(st.cfg.detail_inline_turn_chars),
            Some(st.cfg.detail_inline_turn_chars),
        )?
        else {
            return Err(ApiError::not_found("session not found"));
        };
        let turns_total = sessions_repo::turn_count(&st.db, &session_id)?;
        let obj = session.as_object_mut().unwrap();
        obj.insert(
            "usage_by_model".into(),
            Value::Array(usage_repo::session_breakdown(&st.db, &session_id)?),
        );
        let raw_turns = obj
            .get("turns")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let rendered = render_turn_page(
            &raw_turns,
            st.cfg.detail_inline_turn_chars,
            st.cfg.max_highlight_chars,
        );
        let has_more = turns_offset + rendered.len() < turns_total;
        obj.insert("turns".into(), Value::Array(rendered));
        obj.insert("turns_offset".into(), json!(turns_offset));
        obj.insert("turns_limit".into(), json!(turns_limit));
        if p.turn_index.is_some() {
            obj.insert(
                "target_turn_found".into(),
                Value::Bool(target_offset.is_some()),
            );
        }
        obj.insert("turns_total".into(), json!(turns_total));
        obj.insert("has_more_turns".into(), Value::Bool(has_more));

        if let Some(sum) = obj
            .get("summary")
            .and_then(|v| v.as_str())
            .map(String::from)
            && sum.chars().count() > st.cfg.detail_summary_chars
        {
            let clipped: String = sum.chars().take(st.cfg.detail_summary_chars).collect();
            obj.insert("summary".into(), Value::String(format!("{clipped}...")));
        }
        for key in ["tags", "manual_tags"] {
            if let Some(arr) = obj.get(key).and_then(|v| v.as_array()).cloned() {
                let capped: Vec<Value> = arr
                    .into_iter()
                    .filter_map(|v| {
                        v.as_str()
                            .map(|s| Value::String(s.chars().take(MAX_TAG_CHARS).collect()))
                    })
                    .collect();
                obj.insert(key.into(), Value::Array(capped));
            }
        }
        if let Some(Value::Object(doc)) = obj.get_mut("document") {
            if let Some(content) = doc
                .get("content")
                .and_then(|v| v.as_str())
                .map(String::from)
            {
                doc.insert(
                    "html".into(),
                    Value::String(render::render_markdown_with_limit(
                        &content,
                        st.cfg.max_highlight_chars,
                    )),
                );
                doc.insert("deferred".into(), Value::Bool(false));
            } else {
                let has_chars = doc
                    .get("content_chars")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    > 0;
                doc.insert("deferred".into(), Value::Bool(has_chars));
            }
            doc.insert("content".into(), Value::Null);
        }
        if let Some(arr) = obj.get("attachments").and_then(|v| v.as_array()).cloned() {
            let shaped: Vec<Value> = arr.iter().map(attachment_metadata).collect();
            obj.insert("attachments".into(), Value::Array(shaped));
        }
        Ok(session)
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
struct PageParams {
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

async fn api_session_turns(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<PageParams>,
) -> ApiResult<Json<Value>> {
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        if !sessions_repo::exists(&st.db, &session_id)? {
            return Err(ApiError::not_found("session not found"));
        }
        let limit = p
            .limit
            .unwrap_or(st.cfg.detail_turn_page_size)
            .clamp(1, 500);
        let turns = st.search.get_session_turns(
            &session_id,
            p.offset,
            Some(limit),
            Some(st.cfg.detail_inline_turn_chars),
        )?;
        let total = sessions_repo::turn_count(&st.db, &session_id)?;
        let rendered = render_turn_page(
            &turns,
            st.cfg.detail_inline_turn_chars,
            st.cfg.max_highlight_chars,
        );
        let has_more = p.offset + rendered.len() < total;
        Ok(json!({
            "turns": rendered,
            "offset": p.offset,
            "limit": limit,
            "total": total,
            "has_more": has_more,
        }))
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
struct TurnParams {
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    q: String,
}

async fn api_session_turn(
    State(state): State<AppState>,
    Path((session_id, turn_index)): Path<(String, i64)>,
    Query(p): Query<TurnParams>,
) -> ApiResult<Json<Value>> {
    if turn_index < 0 {
        return Err(ApiError::unprocessable("turn_index must be >= 0"));
    }
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let turn = if p.preview {
            st.search
                .get_session_turn_preview(&session_id, turn_index, &p.q)?
        } else {
            st.search.get_session_turn(&session_id, turn_index)?
        }
        .ok_or_else(|| ApiError::not_found("turn not found"))?;
        Ok(render_turn(
            &turn,
            false,
            st.cfg.detail_inline_turn_chars,
            st.cfg.max_highlight_chars,
        ))
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
struct MatchParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    turn_index: Option<i64>,
}

async fn api_session_matches(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<MatchParams>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::exists(&state.db, &session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    let limit = p.limit.unwrap_or(100).clamp(1, 500);
    let q: String = p.q.chars().take(2000).collect();
    let res = state
        .search
        .session_matches(&session_id, &q, p.offset, limit, p.turn_index)?;
    Ok(Json(res))
}

async fn api_session_files(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<PageParams>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::exists(&state.db, &session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    let limit = p
        .limit
        .unwrap_or(state.cfg.detail_file_limit)
        .clamp(1, 5000);
    let items = state
        .search
        .get_session_files(&session_id, p.offset, limit)?;
    let total = sessions_repo::file_count(&state.db, &session_id)?;
    let has_more = p.offset + items.len() < total;
    Ok(Json(json!({
        "items": items,
        "offset": p.offset,
        "limit": limit,
        "total": total,
        "has_more": has_more,
    })))
}

async fn api_session_refs(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<PageParams>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::exists(&state.db, &session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    let limit = p
        .limit
        .unwrap_or(state.cfg.detail_link_limit)
        .clamp(1, 5000);
    let items = state
        .search
        .get_session_refs(&session_id, p.offset, limit)?;
    let total = sessions_repo::ref_count(&state.db, &session_id)?;
    let has_more = p.offset + items.len() < total;
    Ok(Json(json!({
        "items": items,
        "offset": p.offset,
        "limit": limit,
        "total": total,
        "has_more": has_more,
    })))
}

async fn api_session_attachments(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(p): Query<PageParams>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::exists(&state.db, &session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    let limit = p
        .limit
        .unwrap_or(state.cfg.detail_attachment_limit)
        .clamp(1, 5000);
    let items: Vec<Value> = state
        .search
        .get_session_attachments(&session_id, p.offset, limit)?
        .iter()
        .map(attachment_metadata)
        .collect();
    let total = sessions_repo::attachment_count(&state.db, &session_id)?;
    let has_more = p.offset + items.len() < total;
    Ok(Json(json!({
        "items": items,
        "offset": p.offset,
        "limit": limit,
        "total": total,
        "has_more": has_more,
    })))
}

async fn api_document_content(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let doc = sessions_repo::get_document(&state.db, &session_id)?
        .ok_or_else(|| ApiError::not_found("document not found"))?;
    let content = doc
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::not_found("document content unavailable"))?;
    Ok(Json(json!({
        "html": render::render_markdown_with_limit(content, state.cfg.max_highlight_chars)
    })))
}

async fn api_attachment_content(
    State(state): State<AppState>,
    Path((session_id, doc_id)): Path<(String, i64)>,
) -> ApiResult<Json<Value>> {
    let att = sessions_repo::get_attachment(&state.db, &session_id, doc_id)?
        .ok_or_else(|| ApiError::not_found("attachment not found"))?;
    let content = attachments::attachment_text(
        &state.cfg,
        att.get("storage_kind").and_then(|v| v.as_str()),
        att.get("stored_path").and_then(|v| v.as_str()),
        att.get("content").and_then(|v| v.as_str()),
        att.get("size_bytes").and_then(|v| v.as_i64()),
        att.get("sha256").and_then(|v| v.as_str()),
        att.get("capture_version").and_then(|v| v.as_i64()),
    )
    .ok_or_else(|| ApiError::not_found("attachment content unavailable"))?;
    let name = att
        .get("filename")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let html = if name.ends_with(".md") || name.ends_with(".markdown") {
        render::render_markdown_with_limit(&content, state.cfg.max_highlight_chars)
    } else {
        let lang = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
        render::render_markdown_with_limit(
            &format!("```{lang}\n{content}\n```"),
            state.cfg.max_highlight_chars,
        )
    };
    Ok(Json(json!({ "html": html })))
}

async fn api_download_attachment(
    State(state): State<AppState>,
    Path((session_id, doc_id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let att = sessions_repo::get_attachment(&state.db, &session_id, doc_id)?
        .ok_or_else(|| ApiError::not_found("attachment not found"))?;
    let body = attachments::attachment_bytes(
        &state.cfg,
        att.get("storage_kind").and_then(|v| v.as_str()),
        att.get("stored_path").and_then(|v| v.as_str()),
        att.get("content").and_then(|v| v.as_str()),
        att.get("size_bytes").and_then(|v| v.as_i64()),
        att.get("sha256").and_then(|v| v.as_str()),
        att.get("capture_version").and_then(|v| v.as_i64()),
    )
    .ok_or_else(|| {
        ApiError::not_found("attachment content was not captured or is no longer available")
    })?;
    let fname = safe_filename(
        att.get("filename").and_then(|v| v.as_str()),
        &format!("attachment-{doc_id}"),
    );
    let mime = att
        .get("mime")
        .and_then(|v| v.as_str())
        .unwrap_or("application/octet-stream");
    let mut resp = (StatusCode::OK, body).into_response();
    if let Ok(ct) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{fname}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    Ok(resp)
}

async fn api_related(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let search_svc = state.search.clone();
    let res = tokio::task::spawn_blocking(move || search_svc.related_sessions(&session_id, 8))
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(res))
}

async fn api_hide(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::set_hidden(&state.db, &session_id, true)? {
        return Err(ApiError::not_found("session not found"));
    }
    Ok(Json(json!({ "ok": true, "hidden": true })))
}

async fn api_unhide(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !sessions_repo::set_hidden(&state.db, &session_id, false)? {
        return Err(ApiError::not_found("session not found"));
    }
    Ok(Json(json!({ "ok": true, "hidden": false })))
}

async fn api_delete(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let st = state.clone();
    let deleted = tokio::task::spawn_blocking(move || {
        sessions_repo::purge(&st.cfg, &st.db, &st.ingest, &session_id)
    })
    .await
    .map_err(ApiError::internal)??;
    if !deleted {
        return Err(ApiError::not_found("session not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_export_markdown(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let session = state
        .search
        .get_session(&session_id, 0, None, None, None)?
        .ok_or_else(|| ApiError::not_found("session not found"))?;
    let body = exporting::session_to_markdown(&session);
    let fname = format!(
        "{}.md",
        exporting::slug(
            session.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            &session_id
        )
    );
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{fname}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct TagBody {
    tag: String,
}

async fn api_add_tag(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<TagBody>,
) -> ApiResult<Json<Value>> {
    let tag = sessions_repo::norm_tag(&body.tag);
    if tag.is_empty() {
        return Err(ApiError::bad_request("empty topic"));
    }
    if !sessions_repo::exists(&state.db, &session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    sessions_repo::add_tag(&state.db, &session_id, &tag)?;
    Ok(Json(json!({ "tag": tag })))
}

async fn api_remove_tag(
    State(state): State<AppState>,
    Path((session_id, tag)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    sessions_repo::remove_tag(&state.db, &session_id, &tag)?;
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/sessions/{session_id}",
            get(api_session).delete(api_delete),
        )
        .route("/api/sessions/{session_id}/turns", get(api_session_turns))
        .route(
            "/api/sessions/{session_id}/turns/{turn_index}",
            get(api_session_turn),
        )
        .route(
            "/api/sessions/{session_id}/matches",
            get(api_session_matches),
        )
        .route("/api/sessions/{session_id}/files", get(api_session_files))
        .route("/api/sessions/{session_id}/refs", get(api_session_refs))
        .route(
            "/api/sessions/{session_id}/attachments",
            get(api_session_attachments),
        )
        .route(
            "/api/sessions/{session_id}/attachments/{doc_id}",
            get(api_attachment_content),
        )
        .route(
            "/api/sessions/{session_id}/attachments/{doc_id}/download",
            get(api_download_attachment),
        )
        .route(
            "/api/sessions/{session_id}/document",
            get(api_document_content),
        )
        .route("/api/sessions/{session_id}/related", get(api_related))
        .route("/api/sessions/{session_id}/hide", post(api_hide))
        .route("/api/sessions/{session_id}/unhide", post(api_unhide))
        .route(
            "/api/sessions/{session_id}/export.md",
            get(api_export_markdown),
        )
        .route("/api/sessions/{session_id}/tags", post(api_add_tag))
        .route(
            "/api/sessions/{session_id}/tags/{tag}",
            delete(api_remove_tag),
        )
}
