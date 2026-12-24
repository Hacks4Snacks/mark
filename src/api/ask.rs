use std::collections::HashSet;
use std::convert::Infallible;

use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::Value;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::api::{ApiError, ApiResult, AppState};
use crate::config::{MAX_ASK_QUESTION_CHARS, MAX_ASK_SESSION_LIMIT};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AskIn {
    question: String,
    limit: Option<usize>,
}

async fn api_ask_status(State(state): State<AppState>) -> Json<Value> {
    Json(state.ask.status().await)
}

async fn api_ask(
    State(state): State<AppState>,
    Json(body): Json<AskIn>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    local_answer(state, body, None)
}

pub(super) fn question_text(input: &str) -> ApiResult<String> {
    let question = input.trim();
    if question.is_empty() {
        return Err(ApiError::bad_request("empty question"));
    }
    if question.chars().count() > MAX_ASK_QUESTION_CHARS {
        return Err(ApiError::unprocessable("question exceeds maximum length"));
    }
    Ok(question.to_owned())
}

pub(super) fn local_answer(
    state: AppState,
    body: AskIn,
    members: Option<HashSet<String>>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let question = question_text(&body.question)?;
    let limit = body.limit.map(|l| l.clamp(1, MAX_ASK_SESSION_LIMIT));
    let rx = state.ask.stream_answer(question, limit, members);
    let stream = ReceiverStream::new(rx).map(|ev| Ok(Event::default().data(ev.to_string())));
    Ok(Sse::new(stream))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/ask/status", get(api_ask_status))
        .route("/api/ask", post(api_ask))
}

#[cfg(test)]
mod tests {
    use super::AskIn;
    use serde_json::{from_value, json};

    #[test]
    fn local_ask_rejects_copilot_requests() {
        assert!(from_value::<AskIn>(json!({"question": "local", "limit": 2})).is_ok());
        assert!(from_value::<AskIn>(json!({"question": "local"})).is_ok());
        assert!(from_value::<AskIn>(json!({"question": "cloud", "provider": "copilot"})).is_err());
    }
}
