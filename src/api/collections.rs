use std::convert::Infallible;

use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::api::{ApiError, ApiResult, AppState};
use crate::collections::{CollectionRule, parse_rule_value};
use crate::config::{
    MAX_ASK_QUESTION_CHARS, MAX_ASK_SESSION_LIMIT, MAX_COLLECTION_DESCRIPTION_CHARS,
    MAX_COLLECTION_NAME_CHARS,
};
use crate::repositories::sessions as sessions_repo;

const VALID_COLORS: &[&str] = &["purple", "cyan", "green", "amber", "rose"];

#[derive(Debug, Deserialize)]
struct CollectionIn {
    name: String,
    description: Option<String>,
    icon: Option<String>,
    color: Option<String>,
    rule: Option<CollectionRule>,
    #[serde(default)]
    pinned: bool,
}

fn patch_field<'de, Field, Decoder>(
    decoder: Decoder,
) -> Result<Option<Option<Field>>, Decoder::Error>
where
    Field: Deserialize<'de>,
    Decoder: serde::Deserializer<'de>,
{
    Option::deserialize(decoder).map(Some)
}

#[derive(Debug, Deserialize)]
struct CollectionPatch {
    name: Option<String>,
    #[serde(default, deserialize_with = "patch_field")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "patch_field")]
    icon: Option<Option<String>>,
    #[serde(default, deserialize_with = "patch_field")]
    color: Option<Option<String>>,
    #[serde(default, deserialize_with = "patch_field")]
    rule: Option<Option<CollectionRule>>,
    pinned: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct CollectionDetailParams {
    #[serde(default)]
    members_offset: usize,
    #[serde(default = "default_members_limit")]
    members_limit: usize,
    members_sort: Option<String>,
    #[serde(default = "default_true")]
    include_overview: bool,
}

fn default_members_limit() -> usize {
    100
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct MemberIn {
    session_id: String,
    #[serde(default = "default_include")]
    state: String,
}

fn default_include() -> String {
    "include".into()
}

#[derive(Debug, Deserialize)]
struct CollAskIn {
    question: String,
    limit: Option<usize>,
}

async fn api_collections(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    let svc = state.collections.clone();
    let res = tokio::task::spawn_blocking(move || svc.list_collections())
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(res))
}

async fn api_create_collection(
    State(state): State<AppState>,
    Json(body): Json<CollectionIn>,
) -> ApiResult<Json<Value>> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("name is required"));
    }
    if name.chars().count() > MAX_COLLECTION_NAME_CHARS {
        return Err(ApiError::unprocessable("name exceeds maximum length"));
    }
    if let Some(ref d) = body.description
        && d.chars().count() > MAX_COLLECTION_DESCRIPTION_CHARS
    {
        return Err(ApiError::unprocessable(
            "description exceeds maximum length",
        ));
    }
    if let Some(ref c) = body.color
        && !VALID_COLORS.contains(&c.as_str())
    {
        return Err(ApiError::unprocessable("invalid color"));
    }
    let cid = state
        .collections
        .create(
            name,
            body.description.as_deref(),
            body.icon.as_deref(),
            body.color.as_deref(),
            body.rule,
            body.pinned,
        )
        .map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let created = state
        .collections
        .get_collection(&cid)?
        .ok_or_else(|| ApiError::internal("created collection disappeared"))?;
    Ok(Json(created))
}

#[derive(Debug, Deserialize)]
struct CollectionPreview {
    collection_id: Option<String>,
    pending_session_id: Option<String>,
    rule: Option<Value>,
}

async fn api_preview_collection(
    State(state): State<AppState>,
    Json(body): Json<CollectionPreview>,
) -> ApiResult<Json<Value>> {
    let parsed = parse_rule_value(body.rule.as_ref());
    if let Some(error) = parsed.error.as_ref() {
        return Err(ApiError::unprocessable(error));
    }
    let svc = state.collections;
    tokio::task::spawn_blocking(move || {
        let cid = body.collection_id.as_deref();
        if let Some(id) = cid && svc.get_collection(id)?.is_none() {
            return Err(ApiError::not_found("collection not found"));
        }
        let resolved = svc.resolve_membership(cid, parsed, body.pending_session_id)?;
        let sort = resolved.rule.as_ref().map_or("recent", |rule| rule.sort.as_str());
        let members: Vec<_> = svc.member_cards(&resolved.ids, 0, Some(3), sort)?
            .into_iter()
            .map(|row| json!({"id": row["id"], "title": row["title"], "repository": row["repository"]}))
            .collect();
        Ok(Json(json!({
            "count": resolved.ids.len(),
            "membership_policy": resolved.policy,
            "members": members,
        })))
    })
    .await
    .map_err(ApiError::internal)?
}

async fn api_collection(
    State(state): State<AppState>,
    Path(cid): Path<String>,
    Query(p): Query<CollectionDetailParams>,
) -> ApiResult<Json<Value>> {
    let svc = state.collections.clone();
    let res = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let mut coll = svc
            .get_collection(&cid)?
            .ok_or_else(|| ApiError::not_found("collection not found"))?;
        let resolved = svc.resolution(&cid)?;
        let members_limit = p.members_limit.clamp(1, 1000);
        let member_sort = p
            .members_sort
            .filter(|s| matches!(s.as_str(), "recent" | "oldest" | "turns" | "title"))
            .or_else(|| resolved.rule.as_ref().map(|r| r.sort.clone()))
            .unwrap_or_else(|| "recent".into());
        let members = svc.member_cards(
            &resolved.ids,
            p.members_offset,
            Some(members_limit),
            &member_sort,
        )?;
        let has_more = p.members_offset + members.len() < resolved.ids.len();
        let overview = if p.include_overview {
            svc.overview_for_ids(&resolved.ids)?
        } else {
            Value::Null
        };
        let obj = coll.as_object_mut().unwrap();
        obj.insert("membership_policy".into(), resolved.policy);
        obj.insert(
            "rule_error".into(),
            resolved.error.map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert("members".into(), Value::Array(members));
        obj.insert("members_offset".into(), json!(p.members_offset));
        obj.insert("members_limit".into(), json!(members_limit));
        obj.insert("members_sort".into(), Value::String(member_sort));
        obj.insert("has_more_members".into(), Value::Bool(has_more));
        obj.insert("overview".into(), overview);
        obj.insert("count".into(), json!(resolved.ids.len()));
        Ok(coll)
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(res))
}

async fn api_update_collection(
    State(state): State<AppState>,
    Path(cid): Path<String>,
    Json(body): Json<CollectionPatch>,
) -> ApiResult<Json<Value>> {
    if state.collections.get_collection(&cid)?.is_none() {
        return Err(ApiError::not_found("collection not found"));
    }
    let mut fields: Vec<(String, rusqlite::types::Value)> = Vec::new();
    if let Some(name) = body.name {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("name cannot be empty"));
        }
        if trimmed.chars().count() > MAX_COLLECTION_NAME_CHARS {
            return Err(ApiError::unprocessable("name exceeds maximum length"));
        }
        fields.push((
            "name".into(),
            rusqlite::types::Value::Text(trimmed.to_string()),
        ));
    }
    if let Some(desc_opt) = body.description {
        if let Some(ref d) = desc_opt
            && d.chars().count() > MAX_COLLECTION_DESCRIPTION_CHARS
        {
            return Err(ApiError::unprocessable(
                "description exceeds maximum length",
            ));
        }
        fields.push((
            "description".into(),
            desc_opt
                .map(rusqlite::types::Value::Text)
                .unwrap_or(rusqlite::types::Value::Null),
        ));
    }
    if let Some(icon_opt) = body.icon {
        fields.push((
            "icon".into(),
            icon_opt
                .map(rusqlite::types::Value::Text)
                .unwrap_or(rusqlite::types::Value::Null),
        ));
    }
    if let Some(color_opt) = body.color {
        if let Some(ref c) = color_opt
            && !VALID_COLORS.contains(&c.as_str())
        {
            return Err(ApiError::unprocessable("invalid color"));
        }
        fields.push((
            "color".into(),
            color_opt
                .map(rusqlite::types::Value::Text)
                .unwrap_or(rusqlite::types::Value::Null),
        ));
    }
    if let Some(rule_opt) = body.rule {
        let val = match rule_opt {
            Some(r) => match r
                .validate_and_normalize()
                .map_err(|e| ApiError::unprocessable(e.to_string()))?
            {
                Some(norm) => rusqlite::types::Value::Text(serde_json::to_string(&norm).unwrap()),
                None => rusqlite::types::Value::Null,
            },
            None => rusqlite::types::Value::Null,
        };
        fields.push(("rule".into(), val));
    }
    if let Some(pinned) = body.pinned {
        fields.push((
            "pinned".into(),
            rusqlite::types::Value::Integer(if pinned { 1 } else { 0 }),
        ));
    }
    state.collections.update(&cid, fields)?;
    let updated = state
        .collections
        .get_collection(&cid)?
        .ok_or_else(|| ApiError::not_found("collection not found"))?;
    Ok(Json(updated))
}

async fn api_delete_collection(
    State(state): State<AppState>,
    Path(cid): Path<String>,
) -> ApiResult<Json<Value>> {
    if !state.collections.delete(&cid)? {
        return Err(ApiError::not_found("collection not found"));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn api_add_member(
    State(state): State<AppState>,
    Path(cid): Path<String>,
    Json(body): Json<MemberIn>,
) -> ApiResult<Json<Value>> {
    let coll = state
        .collections
        .get_collection(&cid)?
        .ok_or_else(|| ApiError::not_found("collection not found"))?;
    if !sessions_repo::exists(&state.db, &body.session_id)? {
        return Err(ApiError::not_found("session not found"));
    }
    if !matches!(body.state.as_str(), "include" | "exclude") {
        return Err(ApiError::unprocessable("state must be include or exclude"));
    }
    state
        .collections
        .set_member(&cid, &body.session_id, &body.state)?;
    let count = state.collections.resolve_member_ids(&coll)?.len();
    Ok(Json(json!({ "ok": true, "count": count })))
}

async fn api_remove_member(
    State(state): State<AppState>,
    Path((cid, session_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let coll = state
        .collections
        .get_collection(&cid)?
        .ok_or_else(|| ApiError::not_found("collection not found"))?;
    state.collections.remove_member(&cid, &session_id)?;
    let count = state.collections.resolve_member_ids(&coll)?.len();
    Ok(Json(json!({ "ok": true, "count": count })))
}

async fn api_session_collections(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let svc = state.collections.clone();
    let res = tokio::task::spawn_blocking(move || svc.collections_for_session(&session_id))
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(res))
}

async fn api_collection_ask(
    State(state): State<AppState>,
    Path(cid): Path<String>,
    Json(body): Json<CollAskIn>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    if !state.cfg.enable_ask {
        return Err(ApiError::not_found("ask is disabled"));
    }
    let coll = state
        .collections
        .get_collection(&cid)?
        .ok_or_else(|| ApiError::not_found("collection not found"))?;
    let question = body.question.trim().to_string();
    if question.is_empty() {
        return Err(ApiError::bad_request("empty question"));
    }
    if question.chars().count() > MAX_ASK_QUESTION_CHARS {
        return Err(ApiError::unprocessable("question exceeds maximum length"));
    }
    let limit = body.limit.map(|l| l.clamp(1, MAX_ASK_SESSION_LIMIT));
    let member_ids = state.collections.resolve_member_ids(&coll)?;
    let rx = state
        .ask
        .clone()
        .stream_answer(question, limit, Some(member_ids));
    let stream = ReceiverStream::new(rx).map(|ev| Ok(Event::default().data(ev.to_string())));
    Ok(Sse::new(stream))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/collections",
            get(api_collections).post(api_create_collection),
        )
        .route("/api/collections/preview", post(api_preview_collection))
        .route(
            "/api/collections/{cid}",
            get(api_collection)
                .patch(api_update_collection)
                .delete(api_delete_collection),
        )
        .route("/api/collections/{cid}/members", post(api_add_member))
        .route(
            "/api/collections/{cid}/members/{session_id}",
            delete(api_remove_member),
        )
        .route(
            "/api/sessions/{session_id}/collections",
            get(api_session_collections),
        )
        .route("/api/collections/{cid}/ask", post(api_collection_ask))
}
