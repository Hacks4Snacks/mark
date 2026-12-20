use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;
use tower::ServiceExt;

use mark::api::{AppState, build_router};
use mark::config::{Config, SourceConfig};
use mark::mcp::McpServer;

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder.body(Body::from(v.to_string())).unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json_val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, json_val)
}

async fn send_raw(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn disable_all_sources(cfg: &mut Config) {
    for key in [
        "vscode",
        "copilot_cli",
        "copilot_memory",
        "cline",
        "cursor",
        "claude_code",
    ] {
        cfg.source_overrides.insert(
            key.into(),
            SourceConfig {
                key: key.into(),
                enabled: false,
                roots: Vec::new(),
                label: None,
                options: HashMap::new(),
            },
        );
    }
}

fn seed_vscode_fixture(root: &Path) {
    let ws_dir = root.join("ws-demo-1");
    let chat_dir = ws_dir.join("chatSessions");
    fs::create_dir_all(&chat_dir).unwrap();
    fs::write(
        ws_dir.join("workspace.json"),
        json!({ "folder": "file:///tmp/my-rust-repo" }).to_string(),
    )
    .unwrap();

    // Legacy JSON chat session
    let session_json = json!({
        "sessionId": "vs-sess-1",
        "creationDate": 1_760_000_000_000i64,
        "lastMessageDate": 1_760_000_120_000i64,
        "requesterUsername": "graymark",
        "responderUsername": "GitHub Copilot",
        "requests": [
            {
                "requestId": "req-1",
                "timestamp": 1_760_000_000_000i64,
                "message": { "text": "How do I fix OAuth token expiry timeout in Rust?" },
                "response": [
                    { "kind": "thinking", "value": "Checking refresh token flow." },
                    { "value": "Refresh the OAuth token before expiry:\n\n```rust\nfn refresh_token() -> bool { true }\n```\nSee https://example.com/oauth for details." }
                ]
            },
            {
                "requestId": "req-2",
                "timestamp": 1_760_000_120_000i64,
                "message": { "text": "Show me a curl command to test it" },
                "response": [
                    { "value": "Run this command:\n\n```bash\ncurl -sS https://example.com/token\n```" }
                ]
            }
        ]
    });
    fs::write(chat_dir.join("vs-sess-1.json"), session_json.to_string()).unwrap();

    // Append-only JSONL session
    let jsonl = [
        json!({"kind": 0, "v": {"sessionId": "vs-sess-2", "creationDate": 1_760_001_000_000i64, "requests": []}}).to_string(),
        json!({"kind": 2, "v": [{"requestId": "r1", "timestamp": 1_760_001_000_000i64, "message": {"text": "Explain SQLite WAL checkpoints"}, "response": []}]}).to_string(),
        json!({"kind": 2, "v": [{"value": "WAL mode appends frames until checkpointing merges them back into the main database file."}]}).to_string(),
    ]
    .join("\n");
    fs::write(chat_dir.join("vs-sess-2.jsonl"), jsonl).unwrap();

    // Session-scoped memory attachment for vs-sess-1
    let encoded_sid = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("vs-sess-1");
    let mem_dir = ws_dir
        .join("GitHub.copilot-chat")
        .join("memory-tool")
        .join("memories")
        .join(encoded_sid);
    fs::create_dir_all(&mem_dir).unwrap();
    fs::write(
        mem_dir.join("notes.md"),
        "# Working notes\nRemember clock skew.",
    )
    .unwrap();

    // Repo-scoped memory for copilot_memory source
    let repo_mem_dir = ws_dir
        .join("GitHub.copilot-chat")
        .join("memory-tool")
        .join("memories")
        .join("repo");
    fs::create_dir_all(&repo_mem_dir).unwrap();
    fs::write(
        repo_mem_dir.join("architecture.md"),
        "Use bundled SQLite with FTS5 for zero-dependency deployment.",
    )
    .unwrap();
}

fn seed_claude_code_fixture(root: &Path) {
    let proj = root.join("encoded-project");
    fs::create_dir_all(&proj).unwrap();
    let lines = [
        json!({
            "type": "user",
            "cwd": "/Users/dev/billing-service",
            "timestamp": "2026-10-10T10:00:00Z",
            "message": { "role": "user", "content": "Diagnose high latency on PostgreSQL index scans" }
        })
        .to_string(),
        json!({
            "type": "assistant",
            "timestamp": "2026-10-10T10:05:00Z",
            "message": {
                "role": "assistant",
                "model": "claude-opus-5-5",
                "usage": {
                    "input_tokens": 1000,
                    "output_tokens": 500,
                    "cache_read_input_tokens": 4000,
                    "cache_creation_input_tokens": 200
                },
                "content": [
                    { "type": "text", "text": "Add a composite B-tree index on `(tenant_id, created_at)`:\n\n```sql\nCREATE INDEX CONCURRENTLY idx_events_tenant ON events(tenant_id, created_at);\n```" }
                ]
            }
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(proj.join("cc-sess-1.jsonl"), lines).unwrap();
}

fn seed_cline_fixture(root: &Path) {
    let task_dir = root
        .join("saoudrizwan.claude-dev")
        .join("tasks")
        .join("1760000500000");
    fs::create_dir_all(&task_dir).unwrap();
    let api_hist = json!([
        {"role": "user", "content": "Refactor Kubernetes deployment YAML", "ts": 1_760_000_500_000i64},
        {"role": "assistant", "content": [{"type": "text", "text": "Updated the readiness probe and resource limits."}], "ts": 1_760_000_560_000i64}
    ]);
    fs::write(
        task_dir.join("api_conversation_history.json"),
        api_hist.to_string(),
    )
    .unwrap();
    let ui_msgs = json!([
        {"say": "api_req_started", "ts": 1_760_000_505_000i64, "text": json!({"tokensIn": 500, "tokensOut": 250, "cost": 0.02}).to_string()}
    ]);
    fs::write(task_dir.join("ui_messages.json"), ui_msgs.to_string()).unwrap();
}

fn seed_copilot_cli_fixture(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let store_path = root.join("session-store.db");
    let state_dir = root.join("session-state");
    let sid = "cli-sess-1";
    fs::create_dir_all(state_dir.join(sid)).unwrap();

    let conn = Connection::open(&store_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, repository TEXT, summary TEXT, created_at TEXT, updated_at TEXT);
         CREATE TABLE turns (session_id TEXT, turn_index INTEGER, user_message TEXT, assistant_response TEXT, timestamp TEXT);
         CREATE TABLE session_files (session_id TEXT, file_path TEXT, tool_name TEXT, turn_index INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions VALUES (?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            sid,
            "/tmp/cli-repo",
            "org/cli-repo",
            "Fix helm template",
            "2026-10-12T08:00:00Z",
            "2026-10-12T08:15:00Z"
        ],
    )
    .unwrap();

    let events = [
        json!({"type": "session.start", "timestamp": "2026-10-12T08:00:00Z", "data": {"selectedModel": "claude-sonnet-5"}}).to_string(),
        json!({"type": "user.message", "timestamp": "2026-10-12T08:00:05Z", "data": {"content": "Fix Helm chart tpl rendering crash"}}).to_string(),
        json!({"type": "tool.execution_start", "timestamp": "2026-10-12T08:01:00Z", "data": {"toolCallId": "c1", "toolName": "bash", "arguments": {"command": "helm lint ./chart"}}}).to_string(),
        json!({"type": "tool.execution_complete", "timestamp": "2026-10-12T08:01:05Z", "data": {"toolCallId": "c1", "success": false}}).to_string(),
        json!({"type": "assistant.message", "timestamp": "2026-10-12T08:15:00Z", "data": {"content": "Fixed missing default in Helm template."}}).to_string(),
        json!({"type": "session.shutdown", "timestamp": "2026-10-12T08:15:00Z", "data": {"currentModel": "claude-sonnet-5", "totalPremiumRequests": 2, "modelMetrics": {"m": {"usage": {"inputTokens": 2000, "outputTokens": 800, "cacheReadTokens": 1000, "cacheWriteTokens": 0}}}}}).to_string(),
    ]
    .join("\n");
    fs::write(state_dir.join(sid).join("events.jsonl"), events).unwrap();
    (store_path, state_dir)
}

fn seed_cursor_fixture(root: &Path) -> std::path::PathBuf {
    let db_path = root.join("state.vscdb");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)",
        [],
    )
    .unwrap();
    let composer = json!({
        "composerId": "comp-1",
        "name": "Cursor async worker",
        "createdAt": 1_760_100_000_000i64,
        "lastUpdatedAt": 1_760_100_060_000i64,
        "modelConfig": {"modelName": "gpt-5.4-mini"},
        "fullConversationHeadersOnly": [
            {"bubbleId": "b1"},
            {"bubbleId": "b2"}
        ]
    });
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES ('composerData:comp-1', ?)",
        rusqlite::params![composer.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES ('bubbleId:comp-1:b1', ?)",
        rusqlite::params![json!({"type": 1, "text": "Build a Tokio worker queue"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES ('bubbleId:comp-1:b2', ?)",
        rusqlite::params![json!({"type": 2, "text": "Use `tokio::sync::mpsc::channel` with bounded backpressure.", "tokenCount": {"inputTokens": 600, "outputTokens": 300}}).to_string()],
    )
    .unwrap();
    db_path
}

#[tokio::test]
async fn end_to_end_ingest_search_ui_collections_solutions_and_mcp() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let fixtures = tmp.path().join("fixtures");

    let vs_root = fixtures.join("vscode");
    let cc_root = fixtures.join("claude");
    let cline_root = fixtures.join("cline");
    let cli_root = fixtures.join("cli");
    let cursor_root = fixtures.join("cursor");
    fs::create_dir_all(&cli_root).unwrap();
    fs::create_dir_all(&cursor_root).unwrap();

    seed_vscode_fixture(&vs_root);
    seed_claude_code_fixture(&cc_root);
    seed_cline_fixture(&cline_root);
    let (cli_store, cli_state) = seed_copilot_cli_fixture(&cli_root);
    let cursor_db = seed_cursor_fixture(&cursor_root);

    let mut cfg = Config::for_data_dir(&data_dir);
    cfg.enable_ask = true;
    disable_all_sources(&mut cfg);
    cfg.source_overrides.insert(
        "vscode".into(),
        SourceConfig {
            key: "vscode".into(),
            enabled: true,
            roots: vec![vs_root.clone()],
            label: Some("VS Code chat".into()),
            options: HashMap::new(),
        },
    );
    cfg.source_overrides.insert(
        "copilot_memory".into(),
        SourceConfig {
            key: "copilot_memory".into(),
            enabled: true,
            roots: vec![vs_root.clone()],
            label: Some("Copilot memory".into()),
            options: HashMap::new(),
        },
    );
    cfg.source_overrides.insert(
        "claude_code".into(),
        SourceConfig {
            key: "claude_code".into(),
            enabled: true,
            roots: vec![cc_root],
            label: Some("Claude Code".into()),
            options: HashMap::new(),
        },
    );
    cfg.source_overrides.insert(
        "cline".into(),
        SourceConfig {
            key: "cline".into(),
            enabled: true,
            roots: vec![cline_root],
            label: Some("Cline".into()),
            options: HashMap::new(),
        },
    );
    cfg.source_overrides.insert(
        "copilot_cli".into(),
        SourceConfig {
            key: "copilot_cli".into(),
            enabled: true,
            roots: vec![cli_store],
            label: Some("Copilot CLI".into()),
            options: HashMap::from([(
                "state_dir".into(),
                Value::String(cli_state.to_string_lossy().into_owned()),
            )]),
        },
    );
    cfg.source_overrides.insert(
        "cursor".into(),
        SourceConfig {
            key: "cursor".into(),
            enabled: true,
            roots: vec![cursor_db],
            label: Some("Cursor".into()),
            options: HashMap::new(),
        },
    );

    let state = AppState::new(cfg).unwrap();
    let res = state.ingest.ingest_all(false, true, None).unwrap();
    assert_eq!(
        res["added"], 7,
        "expected 7 ingested sessions across all 6 watched adapters: {res}"
    );
    assert!(state.ingest.semantic_verified());

    let app = build_router(state.clone());

    // 1. Static embedded web UI & CSS
    let (code, headers, body) = send_raw(&app, "/").await;
    assert_eq!(code, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("<title>Mark"));
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-cache");

    let (code, _, css) = send_raw(&app, "/api/pygments.css").await;
    assert_eq!(code, StatusCode::OK);
    assert!(String::from_utf8_lossy(&css).contains("[data-theme=\"dark\"] .hl"));

    // 2. Hybrid, semantic, keyword search + exact quoted phrase
    let (code, sres) = send_json(
        &app,
        "GET",
        "/api/search?q=OAuth+token+expiry&mode=hybrid",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(sres["count"].as_u64().unwrap() >= 1);
    assert_eq!(sres["results"][0]["id"], "vs-sess-1");

    let (code, kws) = send_json(
        &app,
        "GET",
        "/api/search?q=%22composite+B-tree%22&mode=hybrid",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "kws={kws}");
    assert_eq!(kws["count"], 1, "kws={kws}");
    assert_eq!(kws["results"][0]["id"], "claude-code-cc-sess-1");

    // 3. Session detail, rendered HTML, attachment content, tags, export.md
    let (code, detail) = send_json(&app, "GET", "/api/sessions/vs-sess-1", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(detail["turns"].as_array().unwrap().len(), 2);
    assert!(
        detail["turns"][0]["assistant_html"]
            .as_str()
            .unwrap()
            .contains("<div class=\"hl\">")
    );
    assert_eq!(detail["attachments"].as_array().unwrap().len(), 1);
    let att_id = detail["attachments"][0]["id"].as_i64().unwrap();
    let (code, att_body) = send_json(
        &app,
        "GET",
        &format!("/api/sessions/vs-sess-1/attachments/{att_id}"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(att_body["html"].as_str().unwrap().contains("clock skew"));

    let (code, _) = send_json(
        &app,
        "POST",
        "/api/sessions/vs-sess-1/tags",
        Some(json!({"tag": "Auth Fix"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = send_json(&app, "GET", "/api/sessions/vs-sess-1/export.md", None).await;
    assert_eq!(code, StatusCode::OK);

    // 4. Snippets & Curated Solutions lifecycle (preview -> 201 create -> 200 idempotent -> 200 update -> 409 stale -> delete)
    let (code, snips) = send_json(&app, "GET", "/api/snippets?commands=true", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(snips["total"].as_u64().unwrap() >= 1);
    let snip_id = snips["snippets"][0]["id"].as_i64().unwrap();
    let snip_sid = snips["snippets"][0]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (code, prev) = send_json(
        &app,
        "POST",
        "/api/solutions/preview",
        Some(json!({"kind": "snippet", "session_id": snip_sid, "snippet_id": snip_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let sha = prev["source_sha256"].as_str().unwrap().to_string();

    let create_payload = json!({
        "title": "OAuth test curl",
        "notes": "Quick verification",
        "tags": ["oauth", "curl"],
        "favorite": true,
        "status": "verified",
        "prerequisites": "",
        "source": {"kind": "snippet", "session_id": snip_sid, "snippet_id": snip_id},
        "source_sha256": sha,
    });
    let (code, created) =
        send_json(&app, "POST", "/api/solutions", Some(create_payload.clone())).await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(created["created"], true);
    let sol_id = created["id"].as_str().unwrap().to_string();

    let (code, dup) = send_json(&app, "POST", "/api/solutions", Some(create_payload)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(dup["created"], false);
    assert_eq!(dup["id"], sol_id);

    let (code, _) = send_json(
        &app,
        "PUT",
        &format!("/api/solutions/{sol_id}"),
        Some(json!({
            "title": "OAuth test curl v2",
            "notes": "Updated",
            "tags": ["oauth"],
            "favorite": false,
            "status": "verified",
            "prerequisites": "curl",
            "revision": 1
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    let (code, _) = send_json(
        &app,
        "DELETE",
        &format!("/api/solutions/{sol_id}?revision=1"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);

    let (code, _) = send_json(
        &app,
        "DELETE",
        &format!("/api/solutions/{sol_id}?revision=2"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    // 5. Collections (rule + manual exclude)
    let (code, coll) = send_json(
        &app,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "Rust & DB",
            "color": "purple",
            "rule": {"repo": "my-rust-repo"}
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let cid = coll["id"].as_str().unwrap().to_string();
    let (code, cdetail) = send_json(&app, "GET", &format!("/api/collections/{cid}"), None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(cdetail["count"].as_u64().unwrap() >= 2);

    // 6. Importers: ChatGPT + Grok
    let chatgpt_export = json!([{
        "conversation_id": "cg-1",
        "title": "ChatGPT test",
        "current_node": "n2",
        "mapping": {
            "n1": {"parent": null, "message": {"author": {"role": "user"}, "content": {"content_type": "text", "parts": ["What is RAII in Rust?"]}}},
            "n2": {"parent": "n1", "message": {"author": {"role": "assistant"}, "content": {"content_type": "text", "parts": ["Resource Acquisition Is Initialization ties lifetimes to scope."]}}}
        }
    }]);
    let imp_cg = state
        .ingest
        .import_export(
            "conversations.json",
            chatgpt_export.to_string().as_bytes(),
            true,
            None,
        )
        .unwrap();
    assert_eq!(imp_cg["matched"], "chatgpt");
    assert_eq!(imp_cg["added"], 1);

    let grok_export = json!({
        "platform": "grok",
        "url": "https://grok.com/c/12345678-1234-1234-1234-1234567890ab",
        "conversation": [
            {"speaker": "human", "content": "Compare Axum and Actix", "mode": "deepsearch"},
            {"speaker": "grok", "content": "Axum builds directly on Tower and Hyper."}
        ]
    });
    let imp_gk = state
        .ingest
        .import_export("grok.json", grok_export.to_string().as_bytes(), true, None)
        .unwrap();
    assert_eq!(imp_gk["matched"], "grok");
    assert_eq!(imp_gk["added"], 1);

    // 7. Notes, hide/unhide, purge + tombstone persistence across re-ingest
    let (code, note) = send_json(
        &app,
        "POST",
        "/api/notes",
        Some(json!({"title": "Deploy checklist", "text": "Always run migrations before traffic switch."})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let note_id = note["id"].as_str().unwrap().to_string();

    let (code, _) = send_json(&app, "POST", &format!("/api/sessions/{note_id}/hide"), None).await;
    assert_eq!(code, StatusCode::OK);
    let (code, hidden_list) = send_json(&app, "GET", "/api/search?hidden=true", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(hidden_list["count"], 1);

    let (code, _) = send_json(&app, "DELETE", "/api/sessions/vs-sess-2", None).await;
    assert_eq!(code, StatusCode::OK);
    // Re-ingest must NOT resurrect tombstoned vs-sess-2.
    let re = state.ingest.ingest_all(true, true, None).unwrap();
    assert_eq!(re["errors"], json!({}));
    let (code, _) = send_json(&app, "GET", "/api/sessions/vs-sess-2", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // 8. Usage, Stats, Health, Sources, Deterministic Ask SSE
    let (code, stats) = send_json(&app, "GET", "/api/stats", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(stats["sessions"].as_u64().unwrap() >= 7);

    let (code, usage) = send_json(&app, "GET", "/api/usage", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(usage["totals"]["cost"].as_f64().unwrap() >= 0.0);

    let (code, health) = send_json(&app, "GET", "/api/health", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(health["index"]["active"], true);

    let (code, ask_sse) = send_json(
        &app,
        "POST",
        "/api/ask",
        Some(json!({"question": "Which problems took me the longest to solve?"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(ask_sse.as_str().unwrap().contains("mark-analytics"));

    // 9. MCP JSON-RPC protocol verification
    let mcp = McpServer::from_search(Arc::clone(&state.search));
    let init_resp = mcp
        .handle_request(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}))
        .unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "mark");

    let list_resp = mcp
        .handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .unwrap();
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 3);

    let call_resp = mcp
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "search_history", "arguments": {"query": "OAuth token"}}
        }))
        .unwrap();
    assert!(
        call_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("vs-sess-1")
    );

    let sess_resp = mcp
        .handle_request(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "get_session", "arguments": {"session_id": "vs-sess-1"}}
        }))
        .unwrap();
    assert!(
        sess_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("OAuth token expiry")
    );
}

#[tokio::test]
async fn legacy_python_sqlite_migrations_and_background_coordinator() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("legacy");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("mark.db");

    // Seed an older Python-era SQLite database missing newer columns/tables.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                source TEXT NOT NULL DEFAULT 'vscode',
                title TEXT,
                summary TEXT,
                workspace_id TEXT,
                repository TEXT,
                repo_path TEXT,
                requester TEXT,
                responder TEXT,
                created_at TEXT,
                updated_at TEXT,
                turn_count INTEGER DEFAULT 0,
                duration_seconds REAL,
                model TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                premium_requests INTEGER,
                aiu REAL,
                est_cost_usd REAL,
                tokens_estimated INTEGER DEFAULT 0,
                source_path TEXT,
                content_hash TEXT,
                indexed_at TEXT
            );
            CREATE TABLE turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                turn_index INTEGER NOT NULL,
                user_message TEXT,
                assistant_response TEXT,
                tools TEXT,
                timestamp TEXT
            );
            CREATE TABLE tags (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                tag TEXT NOT NULL,
                score REAL DEFAULT 0,
                UNIQUE(session_id, tag)
            );
            CREATE TABLE chunks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                source_type TEXT NOT NULL,
                turn_index INTEGER,
                heading TEXT,
                content TEXT NOT NULL
            );
            CREATE TABLE documents (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'note',
                filename TEXT,
                stored_path TEXT,
                mime TEXT,
                size_bytes INTEGER,
                content TEXT
            );
            CREATE TABLE embeddings (
                chunk_id INTEGER PRIMARY KEY,
                session_id TEXT NOT NULL,
                model TEXT NOT NULL,
                dim INTEGER NOT NULL,
                vector BLOB NOT NULL
            );
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
            CREATE VIRTUAL TABLE search_index USING fts5(
                content, title, tags, chunk_id UNINDEXED, session_id UNINDEXED, source_type UNINDEXED, turn_index UNINDEXED,
                tokenize = 'porter unicode61'
            );
            PRAGMA user_version = 5;
            INSERT INTO sessions (id, source, title, summary, repository, created_at, updated_at, turn_count, model, input_tokens, output_tokens, premium_requests, est_cost_usd)
                VALUES ('legacy-1', 'vscode', 'Legacy migration test', 'Migrated seamlessly', 'mark', '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', 1, 'claude-haiku-4.5', 1000, 500, 0.33, 0.05);
            INSERT INTO sessions (id, source, title, summary, repository, created_at, updated_at, turn_count, model, input_tokens, output_tokens, premium_requests, est_cost_usd)
                VALUES ('legacy-2', 'cli', 'Legacy fractional premium', 'Fractional CLI premium requests', 'mark', '2026-01-01T00:02:00Z', '2026-01-01T00:03:00Z', 1, 'claude-sonnet-4.5', 2000, 800, 1.5, 0.12);
            INSERT INTO documents (session_id, kind, filename, mime, size_bytes, content)
                VALUES ('legacy-1', 'attachment', 'notes.md', 'text/markdown', 5, 'hello');
            INSERT INTO turns (session_id, turn_index, user_message, assistant_response, tools)
                VALUES ('legacy-1', 0, 'Migrate old db', 'Schema upgraded cleanly', '[]');
            INSERT INTO tags (session_id, tag, score) VALUES ('legacy-1', 'sqlite', 1.0);
            INSERT INTO chunks (id, session_id, source_type, turn_index, content)
                VALUES (1, 'legacy-1', 'turn', 0, 'User: Migrate old db');
            INSERT INTO search_index (content, title, tags, chunk_id, session_id, source_type, turn_index)
                VALUES ('User: Migrate old db', 'Legacy migration test', 'sqlite', 1, 'legacy-1', 'turn', 0);",
        )
        .unwrap();
    }

    let mut cfg = Config::for_data_dir(&data_dir);
    disable_all_sources(&mut cfg);
    cfg.source_overrides.insert(
        "vscode".into(),
        SourceConfig {
            key: "vscode".into(),
            enabled: true,
            roots: Vec::new(),
            label: Some("VS Code chat".into()),
            options: HashMap::new(),
        },
    );
    cfg.source_overrides.insert(
        "copilot_cli".into(),
        SourceConfig {
            key: "copilot_cli".into(),
            enabled: true,
            roots: Vec::new(),
            label: Some("Copilot CLI".into()),
            options: HashMap::new(),
        },
    );
    let state = AppState::new(cfg).unwrap();

    // Verify migrations added documents.source_path and advanced user_version to 13.
    {
        let conn = state.db.conn().unwrap();
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, mark::db::migrations::CURRENT_VERSION);
        let att_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM documents WHERE source_path IS NULL AND storage_kind = 'inline'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(att_count, 1);
    }

    // Start background coordinator gated behind HTTP readiness, trigger via GET /api/status,
    // wait for idle, and confirm legacy session was migrated + semantic index repaired.
    state.background.start(true);
    let app = build_router(state.clone());
    let (code, _) = send_json(&app, "GET", "/api/status", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(
        state
            .background
            .wait_for_idle(std::time::Duration::from_secs(10))
    );

    let (code, detail) = send_json(&app, "GET", "/api/sessions/legacy-1", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(detail["source_adapter"], "vscode");
    assert_eq!(detail["hidden"], 0);

    // Usage and stats endpoints handle fractional REAL premium_requests without error.
    let (code, usage) = send_json(&app, "GET", "/api/usage", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(usage["totals"]["premium"], json!(1.83));
    assert_eq!(usage["by_day"][0]["premium"], json!(1.83));

    let (code, stats) = send_json(&app, "GET", "/api/stats", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(stats["premium_requests"], json!(1.83));

    let (code, sres) = send_json(
        &app,
        "GET",
        "/api/search?q=Migrate+old+db&mode=hybrid",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(sres["count"], 1);
    assert_eq!(sres["results"][0]["id"], "legacy-1");

    state.background.stop();
}

#[tokio::test]
async fn embedded_web_assets_match_source_byte_for_byte() {
    let dir = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(dir.path());
    disable_all_sources(&mut cfg);
    let state = AppState::new(cfg).unwrap();
    let app = build_router(state);

    let web_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    let mut count = 0usize;
    for entry in walkdir::WalkDir::new(&web_root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
    {
        let rel = entry
            .path()
            .strip_prefix(&web_root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let uri = if rel == "index.html" {
            "/".to_string()
        } else {
            format!("/{rel}")
        };
        let (code, _hdrs, body) = send_raw(&app, &uri).await;
        assert_eq!(code, StatusCode::OK, "asset {uri} returned {code}");
        let expected = fs::read(entry.path()).unwrap();
        assert_eq!(body, expected, "asset {uri} differs from web/{rel}");
        count += 1;
    }
    assert!(count >= 10, "expected web assets under web/, found {count}");
}
