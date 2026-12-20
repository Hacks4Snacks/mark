use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiError, ApiResult, AppState};
use crate::config::{MAX_NOTE_TEXT_CHARS, MAX_NOTE_TITLE_CHARS, MAX_RENDER_TEXT_CHARS};
use crate::{render, uploads};

#[derive(Debug, Deserialize)]
struct NoteIn {
    #[serde(default = "default_note_title")]
    title: String,
    #[serde(default)]
    text: String,
}

fn default_note_title() -> String {
    "Untitled note".into()
}

async fn api_add_note(
    State(state): State<AppState>,
    Json(body): Json<NoteIn>,
) -> ApiResult<Json<Value>> {
    if body.title.chars().count() > MAX_NOTE_TITLE_CHARS {
        return Err(ApiError::unprocessable("title exceeds maximum length"));
    }
    if body.text.chars().count() > MAX_NOTE_TEXT_CHARS {
        return Err(ApiError::unprocessable("text exceeds maximum length"));
    }
    if body.text.trim().is_empty() && body.title.trim().is_empty() {
        return Err(ApiError::bad_request("note is empty"));
    }
    let st = state.clone();
    let sid = tokio::task::spawn_blocking(move || {
        uploads::add_note(&st.cfg, &st.db, &st.ingest, &body.title, &body.text, false)
    })
    .await
    .map_err(ApiError::internal)??;
    state.background.request_semantic_repair();
    Ok(Json(json!({ "id": sid })))
}

async fn api_upload(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> ApiResult<Json<Value>> {
    let cap = state.cfg.max_upload_bytes;
    let mut found: Option<(String, Option<String>, Vec<u8>)> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(format!("multipart error: {e}")))?
    {
        if field.name() != Some("file") && found.is_some() {
            continue;
        }
        let filename = field
            .file_name()
            .map(String::from)
            .unwrap_or_else(|| "upload.bin".into());
        let content_type = field.content_type().map(String::from);
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| ApiError::bad_request(format!("upload read error: {e}")))?
        {
            if buf.len() + chunk.len() > cap {
                return Err(ApiError::payload_too_large("file too large"));
            }
            buf.extend_from_slice(&chunk);
        }
        found = Some((filename, content_type, buf));
        break;
    }

    let (filename, content_type, data) =
        found.ok_or_else(|| ApiError::bad_request("missing file"))?;
    if data.is_empty() {
        return Err(ApiError::bad_request("empty file"));
    }

    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let imported = st.ingest.import_export(&filename, &data, false, None)?;
        if imported.get("matched").is_some_and(|v| !v.is_null()) {
            return Ok(imported);
        }
        let sid = uploads::add_file(
            &st.cfg,
            &st.db,
            &st.ingest,
            &filename,
            &data,
            content_type.as_deref(),
            false,
        )?;
        Ok(json!({ "id": sid }))
    })
    .await
    .map_err(ApiError::internal)??;

    state.background.request_semantic_repair();
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
struct RenderIn {
    #[serde(default)]
    text: String,
}

async fn api_render(
    State(state): State<AppState>,
    Json(body): Json<RenderIn>,
) -> ApiResult<Json<Value>> {
    if body.text.chars().count() > MAX_RENDER_TEXT_CHARS {
        return Err(ApiError::unprocessable("text exceeds maximum length"));
    }
    Ok(Json(json!({
        "html": render::render_markdown_with_limit(&body.text, state.cfg.max_highlight_chars)
    })))
}

async fn api_pygments_css() -> Response {
    let mut resp = (StatusCode::OK, render::pygments_css()).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    resp
}

pub fn router(cfg: &crate::config::Config) -> Router<AppState> {
    // Allow 1 MiB for multipart framing overhead above `max_upload_bytes` so
    // the handler's own streaming byte check enforces the exact configured cap.
    let upload_body_limit = cfg.max_upload_bytes.saturating_add(1024 * 1024);
    Router::new()
        .route(
            "/api/notes",
            post(api_add_note).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route(
            "/api/uploads",
            post(api_upload).layer(DefaultBodyLimit::max(upload_body_limit)),
        )
        .route(
            "/api/render",
            post(api_render).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/api/pygments.css", get(api_pygments_css))
}
