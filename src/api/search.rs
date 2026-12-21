use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiResult, AppState};
use crate::search::SessionScope;

#[derive(Debug, Deserialize)]
pub struct SearchParams {
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub repo: Option<String>,
    pub source: Option<String>,
    pub tags: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    #[serde(default = "default_sort")]
    pub sort: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub hidden: bool,
}

fn default_mode() -> String {
    "hybrid".into()
}
fn default_sort() -> String {
    "relevance".into()
}
fn default_limit() -> usize {
    30
}

async fn api_search(
    State(state): State<AppState>,
    Query(p): Query<SearchParams>,
) -> ApiResult<Json<Value>> {
    let tag_list: Vec<String> = p
        .tags
        .as_deref()
        .map(|s| {
            s.split(',')
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let scope = SessionScope {
        repo: p.repo.filter(|s| !s.is_empty()),
        source: p.source.filter(|s| !s.is_empty()),
        tags: tag_list,
        date_from: p.date_from.filter(|s| !s.is_empty()),
        date_to: p.date_to.filter(|s| !s.is_empty()),
        only_ids: None,
        only_hidden: p.hidden,
    };
    let limit = p.limit.clamp(1, 2000);
    let q = p.q.clone();
    let mode = p.mode.clone();
    let sort = p.sort.clone();
    let search_svc = state.search.clone();
    let results =
        tokio::task::spawn_blocking(move || search_svc.search(&q, &mode, &scope, &sort, limit))
            .await
            .map_err(crate::api::ApiError::internal)??;

    Ok(Json(json!({
        "query": p.q,
        "mode": p.mode,
        "count": results.len(),
        "results": results,
    })))
}

async fn api_facets(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let search_svc = state.search.clone();
    let res = tokio::task::spawn_blocking(move || search_svc.facets())
        .await
        .map_err(crate::api::ApiError::internal)??;
    Ok(Json(res))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/search", get(api_search))
        .route("/api/facets", get(api_facets))
}
