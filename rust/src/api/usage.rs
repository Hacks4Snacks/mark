use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiError, ApiResult, AppState};
use crate::config::{
    MAX_SOLUTION_NOTES_CHARS, MAX_SOLUTION_PREREQUISITES_CHARS, MAX_SOLUTION_TITLE_CHARS,
    MAX_TAG_CHARS,
};
use crate::repositories::snippets::{
    self as snippets_repo, SolutionError, SolutionMetadata, SolutionSourceRef,
};
use crate::repositories::{stats as stats_repo, usage as usage_repo};

impl From<SolutionError> for ApiError {
    fn from(err: SolutionError) -> Self {
        match err {
            SolutionError::NotFound(m) => ApiError::not_found(m),
            SolutionError::TooLarge(m) => ApiError::payload_too_large(m),
            SolutionError::Conflict(m) => ApiError::conflict(m),
            SolutionError::Internal(e) => ApiError::internal(e),
        }
    }
}

async fn api_stats(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(stats_repo::overview(&state.cfg, &state.db)?))
}

async fn api_usage(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(usage_repo::usage(&state.cfg, &state.db)?))
}

async fn api_snippet_languages(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(snippets_repo::languages(&state.cfg, &state.db)?))
}

async fn api_snippet_repositories(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(snippets_repo::repositories(&state.cfg, &state.db)?))
}

#[derive(Debug, Deserialize)]
struct SnippetsParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    language: String,
    #[serde(default)]
    commands: bool,
    #[serde(default = "default_snippets_limit")]
    limit: usize,
    repo: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    #[serde(default)]
    offset: usize,
}

fn default_snippets_limit() -> usize {
    80
}

async fn api_snippets(
    State(state): State<AppState>,
    Query(p): Query<SnippetsParams>,
) -> ApiResult<Json<Value>> {
    let df = p.date_from.as_deref().filter(|s| !s.is_empty());
    let dt = p.date_to.as_deref().filter(|s| !s.is_empty());
    if let (Some(a_str), Some(b_str)) = (df, dt) {
        let a = NaiveDate::parse_from_str(a_str, "%Y-%m-%d")
            .map_err(|_| ApiError::unprocessable("invalid date_from"))?;
        let b = NaiveDate::parse_from_str(b_str, "%Y-%m-%d")
            .map_err(|_| ApiError::unprocessable("invalid date_to"))?;
        if a > b {
            return Err(ApiError::unprocessable(
                "date_from must not be after date_to",
            ));
        }
    }
    Ok(Json(snippets_repo::list_snippets(
        &state.cfg,
        &state.db,
        &p.q,
        &p.language,
        p.commands,
        p.repo.as_deref(),
        df,
        dt,
        p.offset,
        p.limit,
    )?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SolutionSourceIn {
    kind: String,
    session_id: String,
    turn_index: Option<i64>,
    snippet_id: Option<i64>,
}

impl SolutionSourceIn {
    fn validate(self) -> ApiResult<SolutionSourceRef> {
        let sid = self.session_id.trim().to_string();
        if sid.is_empty() || sid.len() > 512 {
            return Err(ApiError::unprocessable("invalid session_id"));
        }
        match self.kind.as_str() {
            "answer" => {
                if self.turn_index.is_none() || self.snippet_id.is_some() {
                    return Err(ApiError::unprocessable(
                        "answers require a turn_index, not a snippet_id",
                    ));
                }
                if self.turn_index.unwrap() < 0 {
                    return Err(ApiError::unprocessable("turn_index must be >= 0"));
                }
            }
            "snippet" => {
                if self.snippet_id.is_none() || self.turn_index.is_some() {
                    return Err(ApiError::unprocessable(
                        "snippets require a snippet_id, not a turn_index",
                    ));
                }
                if self.snippet_id.unwrap() < 1 {
                    return Err(ApiError::unprocessable("snippet_id must be >= 1"));
                }
            }
            _ => return Err(ApiError::unprocessable("kind must be answer or snippet")),
        }
        Ok(SolutionSourceRef {
            kind: self.kind,
            session_id: sid,
            turn_index: self.turn_index,
            snippet_id: self.snippet_id,
        })
    }
}

fn validate_solution_metadata(
    title: String,
    notes: String,
    tags: Vec<String>,
    favorite: bool,
    status: String,
    prerequisites: String,
) -> ApiResult<SolutionMetadata> {
    let title = title.trim().to_string();
    if title.is_empty() || title.chars().count() > MAX_SOLUTION_TITLE_CHARS {
        return Err(ApiError::unprocessable("invalid title length"));
    }
    let notes = notes.trim().to_string();
    if notes.chars().count() > MAX_SOLUTION_NOTES_CHARS {
        return Err(ApiError::unprocessable("notes exceed maximum length"));
    }
    let prerequisites = prerequisites.trim().to_string();
    if prerequisites.chars().count() > MAX_SOLUTION_PREREQUISITES_CHARS {
        return Err(ApiError::unprocessable(
            "prerequisites exceed maximum length",
        ));
    }
    if !matches!(status.as_str(), "needs_review" | "verified" | "outdated") {
        return Err(ApiError::unprocessable("invalid status"));
    }
    if tags.len() > 20 {
        return Err(ApiError::unprocessable("at most 20 tags allowed"));
    }
    let mut norm_tags = Vec::new();
    for raw in tags {
        let t = raw
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if t.is_empty() {
            continue;
        }
        if t.chars().count() > MAX_TAG_CHARS {
            return Err(ApiError::unprocessable(format!(
                "tags must be at most {MAX_TAG_CHARS} characters"
            )));
        }
        if t.contains(',') {
            return Err(ApiError::unprocessable("tags cannot contain commas"));
        }
        if !norm_tags.contains(&t) {
            norm_tags.push(t);
        }
    }
    Ok(SolutionMetadata {
        title,
        notes,
        tags: norm_tags,
        favorite,
        status,
        prerequisites,
    })
}

async fn api_solution_preview(
    State(state): State<AppState>,
    Json(body): Json<SolutionSourceIn>,
) -> ApiResult<Json<Value>> {
    let reference = body.validate()?;
    Ok(Json(snippets_repo::solution_preview(
        &state.db, &reference,
    )?))
}

#[derive(Debug, Deserialize)]
struct SolutionsListParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    favorite: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_solutions_limit")]
    limit: usize,
}

fn default_solutions_limit() -> usize {
    25
}

async fn api_solutions(
    State(state): State<AppState>,
    Query(p): Query<SolutionsListParams>,
) -> ApiResult<Json<Value>> {
    if !matches!(
        p.status.as_str(),
        "" | "needs_review" | "verified" | "outdated"
    ) {
        return Err(ApiError::unprocessable("invalid status filter"));
    }
    let limit = p.limit.clamp(1, 100);
    Ok(Json(snippets_repo::list_solutions(
        &state.cfg, &state.db, &p.q, &p.tag, &p.status, p.favorite, p.offset, limit,
    )?))
}

async fn api_solution(
    State(state): State<AppState>,
    Path(solution_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let sol = snippets_repo::get_solution(&state.cfg, &state.db, &solution_id)?
        .ok_or_else(|| ApiError::not_found("Saved solution not found"))?;
    Ok(Json(sol))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SolutionIn {
    title: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    favorite: bool,
    #[serde(default = "default_solution_status")]
    status: String,
    #[serde(default)]
    prerequisites: String,
    source: SolutionSourceIn,
    source_sha256: String,
}

fn default_solution_status() -> String {
    "needs_review".into()
}

async fn api_create_solution(
    State(state): State<AppState>,
    Json(body): Json<SolutionIn>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if body.source_sha256.len() != 64
        || !body
            .source_sha256
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    {
        return Err(ApiError::unprocessable("invalid source_sha256"));
    }
    let reference = body.source.validate()?;
    let meta = validate_solution_metadata(
        body.title,
        body.notes,
        body.tags,
        body.favorite,
        body.status,
        body.prerequisites,
    )?;
    let (id, created) =
        snippets_repo::create_solution(&state.db, &reference, &body.source_sha256, &meta)?;
    let code = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((code, Json(json!({ "id": id, "created": created }))))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SolutionUpdate {
    title: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    favorite: bool,
    #[serde(default = "default_solution_status")]
    status: String,
    #[serde(default)]
    prerequisites: String,
    revision: i64,
}

async fn api_update_solution(
    State(state): State<AppState>,
    Path(solution_id): Path<String>,
    Json(body): Json<SolutionUpdate>,
) -> ApiResult<Json<Value>> {
    if body.revision < 1 {
        return Err(ApiError::unprocessable("revision must be >= 1"));
    }
    let meta = validate_solution_metadata(
        body.title,
        body.notes,
        body.tags,
        body.favorite,
        body.status,
        body.prerequisites,
    )?;
    let updated = snippets_repo::update_solution(&state.db, &solution_id, body.revision, &meta)?;
    if !updated {
        return Err(ApiError::not_found("Saved solution not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct DeleteSolutionParams {
    revision: i64,
}

async fn api_delete_solution(
    State(state): State<AppState>,
    Path(solution_id): Path<String>,
    Query(p): Query<DeleteSolutionParams>,
) -> ApiResult<Json<Value>> {
    if p.revision < 1 {
        return Err(ApiError::unprocessable("revision must be >= 1"));
    }
    let deleted = snippets_repo::delete_solution(&state.db, &solution_id, p.revision)?;
    if !deleted {
        return Err(ApiError::not_found("Saved solution not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/stats", get(api_stats))
        .route("/api/usage", get(api_usage))
        .route("/api/snippets", get(api_snippets))
        .route("/api/snippets/languages", get(api_snippet_languages))
        .route("/api/snippets/repositories", get(api_snippet_repositories))
        .route("/api/solutions/preview", post(api_solution_preview))
        .route(
            "/api/solutions",
            get(api_solutions).post(api_create_solution),
        )
        .route(
            "/api/solutions/{solution_id}",
            get(api_solution)
                .put(api_update_solution)
                .delete(api_delete_solution),
        )
}
