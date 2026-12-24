pub mod ask;
pub mod collections;
#[cfg(feature = "copilot")]
mod copilot;
pub mod search;
pub mod sessions;
pub mod sources;
pub mod uploads;
pub mod usage;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;
use serde_json::json;

use crate::ask::AskService;
use crate::background::BackgroundCoordinator;
use crate::collections::CollectionsService;
use crate::config::Config;
use crate::db::Db;
use crate::embeddings::EmbeddingEngine;
use crate::ingest::IngestService;
use crate::search::SearchService;

#[derive(Embed)]
#[folder = "web"]
struct EmbeddedWebAssets;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Config,
    pub db: Db,
    pub embeddings: Arc<EmbeddingEngine>,
    pub ingest: Arc<IngestService>,
    pub search: Arc<SearchService>,
    pub collections: Arc<CollectionsService>,
    pub ask: Arc<AskService>,
    pub background: Arc<BackgroundCoordinator>,
}

impl AppState {
    pub fn new(cfg: Config) -> anyhow::Result<Self> {
        cfg.validate()?;
        let db = Db::open(&cfg)?;
        let embeddings = Arc::new(EmbeddingEngine::new(cfg.clone()));
        let ingest = Arc::new(IngestService::new(
            cfg.clone(),
            db.clone(),
            Arc::clone(&embeddings),
        ));
        let search = Arc::new(SearchService::new(
            cfg.clone(),
            db.clone(),
            Arc::clone(&embeddings),
            Arc::clone(&ingest),
        ));
        let collections = Arc::new(CollectionsService::new(
            cfg.clone(),
            db.clone(),
            Arc::clone(&search),
        ));
        let ask = Arc::new(AskService::new(
            cfg.clone(),
            db.clone(),
            Arc::clone(&search),
            Arc::clone(&embeddings),
        ));
        let background = BackgroundCoordinator::new(cfg.clone(), db.clone(), Arc::clone(&ingest));
        Ok(Self {
            cfg,
            db,
            embeddings,
            ingest,
            search,
            collections,
            ask,
            background,
        })
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: String,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            detail: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            detail: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            detail: msg.into(),
        }
    }

    pub fn payload_too_large(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            detail: msg.into(),
        }
    }

    pub fn unprocessable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: msg.into(),
        }
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!("internal API error: {err}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: err.to_string(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, axum::Json(json!({ "detail": self.detail }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

async fn http_ready_and_cache_middleware(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let is_static_get =
        matches!(req.method().as_str(), "GET" | "HEAD") && !req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    state.background.mark_http_ready();
    if is_static_get {
        resp.headers_mut()
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-cache"));
    }
    resp
}

fn serve_web_asset(web_dir: Option<&PathBuf>, req_path: &str, headers: &HeaderMap) -> Response {
    let clean = req_path.trim_start_matches('/');
    let rel = if clean.is_empty() {
        "index.html"
    } else {
        clean
    };
    if rel.contains("..") {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Optional filesystem override (useful when iterating on web assets without recompiling).
    if let Some(dir) = web_dir {
        let candidate = dir.join(rel);
        if candidate.is_file()
            && let Ok(bytes) = std::fs::read(&candidate)
        {
            let mime = mime_guess::from_path(&candidate)
                .first_or_octet_stream()
                .to_string();
            let mut resp = (StatusCode::OK, bytes).into_response();
            if let Ok(val) = HeaderValue::from_str(&mime) {
                resp.headers_mut().insert(header::CONTENT_TYPE, val);
            }
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            return resp;
        }
    }

    let Some(asset) = EmbeddedWebAssets::get(rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{}\"", hex::encode(asset.metadata.sha256_hash()));
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm == etag)
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(ev) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, ev);
        }
        return resp;
    }

    let mime = mime_guess::from_path(rel)
        .first_or_octet_stream()
        .to_string();
    let mut resp = (StatusCode::OK, asset.data.into_owned()).into_response();
    if let Ok(val) = HeaderValue::from_str(&mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, val);
    }
    if let Ok(ev) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, ev);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

async fn static_fallback(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> Response {
    if uri.path().starts_with("/api/") {
        return ApiError::not_found("not found").into_response();
    }
    serve_web_asset(state.cfg.web_dir.as_ref(), uri.path(), &headers)
}

pub fn build_router(state: AppState) -> Router {
    let mut router = Router::new()
        .merge(search::router())
        .merge(sessions::router())
        .merge(collections::router())
        .merge(usage::router())
        .merge(sources::router())
        .merge(uploads::router(&state.cfg));

    if state.cfg.enable_ask {
        router = router.merge(ask::router());
        #[cfg(feature = "copilot")]
        if state.cfg.copilot.is_some() {
            router = router.merge(copilot::router(state.cfg.port));
        }
    }

    router
        .fallback(static_fallback)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            http_ready_and_cache_middleware,
        ))
        .with_state(state)
}
