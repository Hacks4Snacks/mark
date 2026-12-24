mod account;
mod chat;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::post;
use axum::{Extension, Json, Router};
use futures_util::Stream;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use super::ask::question_text;
use super::{ApiError, ApiResult, AppState};
use crate::search::SessionScope;
use crate::visibility;
use account::Account;
use chat::{Approval, Dialog, Preview};

const MAX_PASSAGES: usize = 6;
const PASSAGE_CHARS: usize = 1200;

#[derive(Clone, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "lowercase",
    deny_unknown_fields
)]
enum Scope {
    Session(String),
    Collection(String),
    Repository(String),
}

#[derive(Clone, Serialize, PartialEq, Eq)]
struct Passage {
    #[serde(skip)]
    chunk: i64,
    id: String,
    turn_index: i64,
    title: String,
    text: String,
}

impl Scope {
    fn members(&self, state: &AppState) -> Result<HashSet<String>> {
        let conn = state.db.conn()?;
        match self {
            Self::Session(id) => visibility::filter_visible(&conn, &state.cfg, [id.as_str()]),
            Self::Collection(id) => Ok(state.collections.resolution(id)?.ids),
            Self::Repository(repo) => {
                let mut stmt = conn.prepare("SELECT id FROM sessions WHERE repository = ?")?;
                let ids = stmt
                    .query_map([repo], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                visibility::filter_visible(&conn, &state.cfg, ids.iter().map(String::as_str))
            }
        }
    }

    fn preview(&self, state: &AppState, query: &str) -> Result<Vec<Passage>> {
        let ids = self.members(state)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let scope = SessionScope {
            only_ids: Some(ids),
            ..Default::default()
        };
        let candidates =
            state
                .search
                .search_passages(query, MAX_PASSAGES, 3, &scope, "none", 0, "hybrid")?;
        Ok(candidates
            .into_iter()
            .filter_map(|hit| {
                if hit["source_type"] != "turn" {
                    return None;
                }
                Some(Passage {
                    chunk: hit["chunk_id"].as_i64()?,
                    id: hit["session_id"].as_str()?.to_owned(),
                    turn_index: hit["turn_index"].as_i64()?,
                    title: hit["title"]
                        .as_str()
                        .unwrap_or("Untitled")
                        .chars()
                        .take(160)
                        .collect(),
                    text: hit["content"]
                        .as_str()?
                        .chars()
                        .take(PASSAGE_CHARS)
                        .collect(),
                })
            })
            .collect())
    }

    fn still_allowed(&self, state: &AppState, passages: &[Passage]) -> Result<bool> {
        let members = self.members(state)?;
        let conn = state.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT c.content, s.repository FROM chunks c JOIN sessions s ON s.id=c.session_id
             WHERE c.id=? AND c.session_id=? AND c.turn_index=? AND c.source_type='turn' AND s.hidden=0",
        )?;
        for passage in passages {
            if !members.contains(&passage.id) {
                return Ok(false);
            }
            let row = stmt
                .query_row(
                    rusqlite::params![passage.chunk, passage.id, passage.turn_index],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            let Some((text, repo)) = row else {
                return Ok(false);
            };
            if !text.chars().take(PASSAGE_CHARS).eq(passage.text.chars())
                || matches!(self, Self::Repository(name) if repo.as_ref() != Some(name))
            {
                return Ok(false);
            }
        }
        Ok(!passages.is_empty())
    }
}

#[derive(Default)]
struct Conversation {
    pending: Option<Preview>,
    active: Option<(Option<Approval>, Dialog)>,
}

struct Connection {
    account: Arc<Account>,
    chat: Arc<Mutex<Conversation>>,
    lease: watch::Sender<()>,
    slot: OwnedSemaphorePermit,
}

struct Access {
    account: Arc<Account>,
    chat: OwnedMutexGuard<Conversation>,
    revoked: watch::Receiver<()>,
}

struct Registry {
    connections: Mutex<HashMap<String, Connection>>,
    slots: Arc<Semaphore>,
}

fn unauthorized() -> ApiError {
    ApiError {
        status: StatusCode::UNAUTHORIZED,
        detail: account::EXPIRED.into(),
    }
}

fn handle(headers: &HeaderMap) -> ApiResult<&str> {
    headers
        .get("x-mark-copilot")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(unauthorized)
}

impl Registry {
    async fn attach(self: &Arc<Self>, account: Arc<Account>, slot: OwnedSemaphorePermit) -> String {
        let id = Uuid::new_v4().simple().to_string();
        let expires = account.expires;
        let (lease, mut revoked) = watch::channel(());
        let connection = Connection {
            account,
            slot,
            lease,
            chat: Arc::default(),
        };
        self.connections.lock().await.insert(id.clone(), connection);
        let registry = Arc::downgrade(self);
        let key = id.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = revoked.changed() => (),
                _ = sleep_until(expires) => {
                    if let Some(registry) = registry.upgrade() {
                        registry.connections.lock().await.remove(&key);
                    }
                }
            }
        });
        id
    }

    async fn access(&self, headers: &HeaderMap) -> ApiResult<Access> {
        let key = handle(headers)?;
        let connections = self.connections.lock().await;
        let connection = connections
            .get(key)
            .filter(|item| item.account.expires > Instant::now())
            .ok_or_else(unauthorized)?;
        Ok(Access {
            account: connection.account.clone(),
            chat: connection
                .chat
                .clone()
                .try_lock_owned()
                .map_err(|_| ApiError::conflict("Wait for the current request to finish."))?,
            revoked: connection.lease.subscribe(),
        })
    }
}

fn stream(rx: mpsc::Receiver<Value>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    Sse::new(ReceiverStream::new(rx).map(|event| Ok(Event::default().data(event.to_string()))))
        .keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn sign_in(
    State(state): State<AppState>,
    Extension(registry): Extension<Arc<Registry>>,
    Json(_): Json<Empty>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let config = state
        .cfg
        .copilot
        .ok_or_else(|| ApiError::not_found("Copilot is disabled"))?;
    let slot =
        registry.slots.clone().try_acquire_owned().map_err(|_| {
            ApiError::conflict("Too many open Copilot chats. Sign out of another tab.")
        })?;
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = Account::connect(&config, &tx) => result,
        };
        match result {
            Ok(account) => {
                let account = Arc::new(account);
                let id = registry.attach(account.clone(), slot).await;
                let event = json!({"type":"connected", "handle":id, "login":account.login, "plan":account.plan, "chat_remaining_percent":account.remaining});
                if tx.send(event).await.is_err() {
                    registry.connections.lock().await.remove(&id);
                }
            }
            Err(error) => {
                let _ = tx.send(json!({"type":"error", "error":error})).await;
            }
        }
    });
    Ok(stream(rx))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewIn {
    scope: Scope,
    query: String,
}

async fn preview(
    State(state): State<AppState>,
    Extension(registry): Extension<Arc<Registry>>,
    headers: HeaderMap,
    Json(body): Json<PreviewIn>,
) -> ApiResult<Json<Value>> {
    let Access {
        mut chat, revoked, ..
    } = registry.access(&headers).await?;
    if chat.active.is_some() {
        return Err(ApiError::conflict("Start a new chat to change access."));
    }
    chat.pending = None;
    let query = question_text(&body.query)?;
    let scope = body.scope;
    let (scope, passages) = tokio::task::spawn_blocking(move || {
        scope
            .preview(&state, &query)
            .map(|passages| (scope, passages))
    })
    .await
    .map_err(ApiError::internal)??;
    if revoked.has_changed().is_err() {
        return Err(unauthorized());
    }
    let id = Uuid::new_v4().simple().to_string();
    let response = json!({"preview":id, "passages":passages});
    chat.pending = Some(Preview {
        id,
        scope,
        passages,
    });
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    question: String,
    approval: Option<Approval>,
}

async fn message(
    State(state): State<AppState>,
    Extension(registry): Extension<Arc<Registry>>,
    headers: HeaderMap,
    Json(body): Json<Message>,
) -> ApiResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let Access {
        account,
        mut chat,
        mut revoked,
    } = registry.access(&headers).await?;
    let question = question_text(&body.question)?;
    let approved = match (&chat.active, &body.approval) {
        (Some((existing, _)), incoming) if existing != incoming => {
            return Err(ApiError::conflict("Start a new chat to change access."));
        }
        (None, Some(approval)) => Some(
            chat.pending
                .take()
                .ok_or_else(|| ApiError::conflict("Preview the history again."))?
                .approve(approval)
                .map_err(ApiError::conflict)?,
        ),
        _ => None,
    };
    chat.pending = None;
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let lease = revoked.clone();
        let send = async {
            if chat.active.is_none() {
                let dialog = Dialog::open(&account, state, approved, lease).await?;
                chat.active = Some((body.approval, dialog));
            }
            let (_, dialog) = chat.active.as_ref().ok_or(account::EXPIRED)?;
            dialog.answer(question, &tx).await
        };
        let result = tokio::select! {
            biased;
            _ = revoked.changed() => Err(account::EXPIRED),
            _ = tx.closed() => Err("Stopped"),
            result = timeout(Duration::from_secs(180), send) => result.unwrap_or(Err("GitHub Copilot timed out.")),
        };
        let event = match result {
            Ok(()) => json!({"type":"done"}),
            Err(error) => {
                if let Some((_, dialog)) = &chat.active {
                    let _ = timeout(Duration::from_secs(5), dialog.session.abort()).await;
                }
                json!({"type":"error", "error":error})
            }
        };
        drop(chat);
        let _ = tx.send(event).await;
    });
    Ok(stream(rx))
}

async fn new_chat(
    Extension(registry): Extension<Arc<Registry>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let old = registry
        .connections
        .lock()
        .await
        .remove(handle(&headers)?)
        .ok_or_else(unauthorized)?;
    drop(old.lease);
    if old.account.expires <= Instant::now() {
        return Err(unauthorized());
    }
    let id = registry.attach(old.account.clone(), old.slot).await;
    tokio::spawn(async move {
        if let Some((_, dialog)) = old.chat.lock().await.active.take() {
            let _ = timeout(Duration::from_secs(10), async {
                dialog.session.disconnect().await?;
                old.account.client.delete_session(dialog.session.id()).await
            })
            .await;
        }
    });
    Ok(Json(json!({"handle":id})))
}

async fn sign_out(
    Extension(registry): Extension<Arc<Registry>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    if let Some(old) = registry.connections.lock().await.remove(handle(&headers)?) {
        drop(old.lease);
        old.account.client.force_stop();
    }
    Ok(Json(json!({"signed_out":true})))
}

async fn local_only(State(port): State<u16>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let valid = ["127.0.0.1", "[::1]", "localhost"]
        .iter()
        .any(|name| host == format!("{name}:{port}") || (port == 80 && host == *name));
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if !valid || origin != Some(format!("http://{host}").as_str()) {
        return axum::response::IntoResponse::into_response(StatusCode::FORBIDDEN);
    }
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn router(port: u16) -> Router<AppState> {
    let registry = Arc::new(Registry {
        connections: Mutex::default(),
        slots: Arc::new(Semaphore::new(4)),
    });
    Router::new()
        .route("/api/ask/copilot/sign-in", post(sign_in))
        .route("/api/ask/copilot/preview", post(preview))
        .route("/api/ask/copilot/chat", post(message))
        .route("/api/ask/copilot/new", post(new_chat))
        .route("/api/ask/copilot/sign-out", post(sign_out))
        .layer(Extension(registry))
        .layer(middleware::from_fn_with_state(port, local_only))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, CopilotConfig, SourceConfig};
    use axum::response::IntoResponse;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

    async fn write_frame(wire: &mut BufReader<DuplexStream>, frame: Value) -> Result<()> {
        let body = serde_json::to_vec(&frame)?;
        wire.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        wire.write_all(&body).await?;
        Ok(())
    }

    async fn receive(wire: &mut BufReader<DuplexStream>, method: &str) -> Result<Value> {
        let mut header = String::new();
        timeout(Duration::from_secs(5), wire.read_line(&mut header)).await??;
        let length = header
            .trim()
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse::<usize>()?;
        let mut bytes = vec![0; length + 2];
        wire.read_exact(&mut bytes).await?;
        let frame: Value = serde_json::from_slice(&bytes[2..])?;
        assert_eq!(frame["method"], method);
        let result = match method {
            "session.create" => json!({"sessionId":frame["params"]["sessionId"]}),
            "session.options.update" => json!({"success":true}),
            "session.send" => json!({"messageId":"prompt"}),
            _ => json!({}),
        };
        write_frame(
            wire,
            json!({"jsonrpc":"2.0", "id":frame["id"], "result":result}),
        )
        .await?;
        Ok(frame["params"].clone())
    }

    #[tokio::test]
    async fn sdk_dispatches_only_approved_evidence_and_streams_follow_up() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = AppState::new(Config::for_data_dir(tmp.path()))?;
        let chats: Vec<_> = ["inside", "outside"].iter().map(|id| json!({"id":id,"title":id,"current_node":"msg",
            "mapping":{"msg":{"message":{"author":{"role":"user"},"content":format!("skewfix {id}")}}}})).collect();
        state.ingest.import_export(
            "conversations.json",
            &serde_json::to_vec(&chats)?,
            false,
            None,
        )?;
        let collection = state
            .collections
            .create("Reviewed", None, None, None, None, false)?;
        state
            .collections
            .set_member(&collection, "chatgpt-inside", "include")?;
        let (client, server) = tokio::io::duplex(32768);
        let (reader, writer) = tokio::io::split(client);
        let home = tempfile::tempdir()?;
        let client = copilot_sdk::Client::from_streams(
            copilot_sdk::ClientMode::Empty,
            reader,
            writer,
            home.path().to_owned(),
        )?;
        let account = Arc::new(Account {
            client,
            home,
            expires: Instant::now() + Duration::from_secs(60),
            login: "fixture".into(),
            plan: "test".into(),
            remaining: None,
        });
        let registry = Arc::new(Registry {
            connections: Mutex::default(),
            slots: Arc::new(Semaphore::new(1)),
        });
        let key = registry
            .attach(account, registry.slots.clone().try_acquire_owned()?)
            .await;
        let mut headers = HeaderMap::new();
        headers.insert("x-mark-copilot", key.parse()?);
        let Json(data) = preview(
            State(state.clone()),
            Extension(registry.clone()),
            headers.clone(),
            Json(PreviewIn {
                scope: Scope::Collection(collection),
                query: "skewfix".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(data["passages"].as_array().unwrap().len(), 1);
        let mut wire = BufReader::new(server);
        let mut session = Value::Null;
        for question in ["How was it fixed?", "Why?"] {
            let body = serde_json::from_value(
                json!({"question":question,"approval":{"preview":data["preview"],"selected":[0]}}),
            )?;
            let answer = message(
                State(state.clone()),
                Extension(registry.clone()),
                headers.clone(),
                Json(body),
            )
            .await
            .unwrap();
            if session.is_null() {
                let create = receive(&mut wire, "session.create").await?;
                session = create["sessionId"].clone();
                assert!(!session.is_null());
                assert!(create.to_string().contains("custom:mark_read"));
                assert!(!create.to_string().contains("skewfix"));
                let options = receive(&mut wire, "session.options.update").await?;
                assert!(
                    options
                        .to_string()
                        .contains("\"skipCustomInstructions\":true")
                );
                assert!(options.to_string().contains("\"installed\":[]"));
            }
            let sent = receive(&mut wire, "session.send").await?;
            assert_eq!(sent["sessionId"], session);
            assert_eq!(sent["prompt"], question);
            let event = |kind: &str, payload: Value| {
                json!({"jsonrpc":"2.0", "method":"session.event",
                "params":{"sessionId":session,"event":{"id":Uuid::new_v4().to_string(),"timestamp":"2026-12-22T00:00:00Z","type":kind,"data":payload}}})
            };
            for args in [json!({"session_id":"chatgpt-outside"}), json!({})] {
                write_frame(&mut wire, event("external_tool.requested", json!({
                    "sessionId":session,"toolName":"mark_read","requestId":Uuid::new_v4().to_string(),
                    "toolCallId":Uuid::new_v4().to_string(),"arguments":args}))).await?;
                let call = receive(&mut wire, "session.tools.handlePendingToolCall").await?;
                let payload = call["result"].as_str().unwrap();
                assert_eq!(payload.contains("skewfix inside"), args == json!({}));
                assert!(!payload.contains("outside"));
            }
            for (kind, payload) in [
                (
                    "assistant.reasoning_delta",
                    json!({"deltaContent":"private reasoning"}),
                ),
                ("assistant.message_delta", json!({"deltaContent":"Answer "})),
                ("assistant.message_delta", json!({"deltaContent":"[1]"})),
                ("assistant.message", json!({"content":"Answer [1]"})),
                ("session.idle", json!({})),
            ] {
                write_frame(&mut wire, event(kind, payload)).await?;
            }
            let bytes = timeout(
                Duration::from_secs(5),
                axum::body::to_bytes(answer.into_response().into_body(), 16384),
            )
            .await??;
            let stream = std::str::from_utf8(&bytes)?;
            assert_eq!(stream.matches("\"token\"").count(), 2, "{stream}");
            assert!(stream.contains("chatgpt-inside") && stream.contains("\"done\""));
            assert!(!stream.contains("outside") && !stream.contains("private reasoning"));
        }
        let _ = sign_out(Extension(registry.clone()), headers.clone())
            .await
            .unwrap();
        assert!(registry.access(&headers).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn routes_require_opt_in_same_origin_and_a_live_handle() -> Result<()> {
        use axum::body::Body;
        use tower::ServiceExt;
        let tmp = tempfile::tempdir()?;
        let mut cfg = Config::for_data_dir(tmp.path());
        cfg.enable_ask = true;
        let request = |origin: &str, host: &str| {
            axum::http::Request::post("/api/ask/copilot/chat")
                .header("host", host)
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"question":"test"}"#))
                .unwrap()
        };
        let local = "http://127.0.0.1:8765";
        let host = "127.0.0.1:8765";
        let app = crate::api::build_router(AppState::new(cfg.clone())?);
        assert_eq!(
            app.oneshot(request(local, host)).await?.status(),
            StatusCode::NOT_FOUND
        );
        cfg.copilot = Some(CopilotConfig {
            client_id: "test".into(),
            runtime: std::env::current_exe()?,
        });
        let app = crate::api::build_router(AppState::new(cfg)?);
        for (origin, authority) in [
            ("https://example.org", host),
            ("http://example.org:8765", "example.org:8765"),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(request(origin, authority))
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let response = app.oneshot(request(local, host)).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        Ok(())
    }

    #[test]
    fn copilot_requires_explicit_local_configuration() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cfg = Config::for_data_dir(tmp.path());
        assert!(cfg.copilot.is_none());
        cfg.copilot = Some(CopilotConfig {
            client_id: "example".into(),
            runtime: std::env::current_exe()?,
        });
        assert!(cfg.validate().is_err());
        cfg.enable_ask = true;
        cfg.validate()?;
        cfg.host = "0.0.0.0".into();
        assert!(cfg.validate().is_err());
        Ok(())
    }

    #[test]
    fn scoped_preview_rechecks_visibility_membership_and_text() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cfg = Config::for_data_dir(tmp.path());
        let mut disabled = SourceConfig::new("vscode");
        disabled.enabled = false;
        cfg.source_overrides.insert("vscode".into(), disabled);
        let state = AppState::new(cfg)?;
        let chats: Vec<_> = ["allowed", "outside", "hidden", "disabled"].iter().map(|id| json!({
            "id": id, "title": id, "current_node": "turn",
            "mapping": {"turn": {"message":{"author":{"role":"user"},"content":format!("skewfix {id}")}}}
        })).collect();
        state.ingest.import_export(
            "conversations.json",
            &serde_json::to_vec(&chats)?,
            false,
            None,
        )?;
        let conn = state.db.conn()?;
        conn.execute("UPDATE sessions SET repository = CASE WHEN title='outside' THEN 'east/core' ELSE 'west/core' END, hidden=(title='hidden')", [])?;
        conn.execute(
            "UPDATE sessions SET source_adapter='vscode' WHERE title='disabled'",
            [],
        )?;
        let collection = state
            .collections
            .create("Selected", None, None, None, None, false)?;
        state
            .collections
            .set_member(&collection, "chatgpt-allowed", "include")?;
        let scope = Scope::Collection(collection.clone());
        let approved = scope.preview(&state, "skewfix")?;
        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].id, "chatgpt-allowed");
        assert!(scope.still_allowed(&state, &approved)?);
        let outside = Scope::Session("chatgpt-outside".into()).preview(&state, "skewfix")?;
        assert_eq!(outside.len(), 1);
        assert!(!scope.still_allowed(&state, &outside)?);
        assert!(
            Scope::Repository("core".into())
                .preview(&state, "skewfix")?
                .is_empty()
        );
        let repo = Scope::Repository("west/core".into());
        assert!(repo.preview(&state, "skewfix")? == approved);
        for id in ["chatgpt-hidden", "chatgpt-disabled", "missing"] {
            assert!(
                Scope::Session(id.into())
                    .preview(&state, "skewfix")?
                    .is_empty()
            );
        }
        state
            .collections
            .set_member(&collection, "chatgpt-allowed", "exclude")?;
        assert!(!scope.still_allowed(&state, &approved)?);
        conn.execute("UPDATE sessions SET hidden=1 WHERE title='allowed'", [])?;
        assert!(!repo.still_allowed(&state, &approved)?);
        conn.execute("UPDATE sessions SET hidden=0 WHERE title='allowed'", [])?;
        conn.execute(
            "UPDATE chunks SET content='changed' WHERE session_id='chatgpt-allowed'",
            [],
        )?;
        assert!(!repo.still_allowed(&state, &approved)?);
        Ok(())
    }
}
