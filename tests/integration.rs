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
use mark::db::schema::SESSION_FTS_ROWS;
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
                                        { "kind": "toolInvocationSerialized", "toolId": "run_in_terminal", "isComplete": true,
                                            "toolSpecificData": {"commandLine":{"original":"cargo test --lib no_exit_code"}} },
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

#[test]
fn vscode_replays_indexed_edits_on_the_correct_request() {
    let tmp = tempdir().unwrap();
    let cfg = Config::for_data_dir(tmp.path());
    let path = tmp.path().join("stream.jsonl");
    let records = [
        json!({"kind":0,"v":{"requests":[]}}),
        json!({"kind":2,"k":["requests"],"v":[{"requestId":"a","message":"First","response":[{"value":"Start "}]}]}),
        json!({"kind":2,"k":["requests",0,"response"],"v":[{"value":"par"}]}),
        json!({"kind":2,"k":["requests",0,"response"],"i":1,"v":[{"value":"partial"}]}),
        json!({"kind":2,"k":["requests"],"v":[{"requestId":"b","message":"Second","response":[]}]}),
        json!({"kind":2,"k":["requests",1,"response"],"v":[{"value":"Second answer"}]}),
        json!({"kind":2,"k":["requests",0,"response"],"i":1,"v":[{"value":"final"},{"value":"obsolete"}]}),
        json!({"kind":2,"k":["requests",0,"response"],"i":2}),
        json!({"kind":1,"k":["requests",1,"response",0,"value"],"v":"Revised"}),
        json!({"kind":2,"k":["requests",1,"contentReferences"],"v":[{"value":"Not an answer"}]}),
        json!({"kind":2,"k":["requests",42,"response"],"v":[{"value":"Invalid"}]}),
    ];
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let session = mark::sources::vscode::parse_session(&cfg, &path, &HashMap::new()).unwrap();
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].assistant_response, "Start final");
    assert_eq!(session.turns[1].assistant_response, "Revised");
    assert_eq!(session.metrics.output_tokens, Some(3));
}

#[test]
fn vscode_prunes_removed_requests_and_counts_cached_input_once() {
    let tmp = tempdir().unwrap();
    let cfg = Config::for_data_dir(tmp.path());
    let path = tmp.path().join("revision.jsonl");
    let records = [
        json!({"kind":0,"v":{"requests":[
            {"requestId":"a","message":"Keep","modelId":"copilot/auto"},
            {"requestId":"b","message":"Removed","modelId":"gpt-6.3-astra","promptTokens":1_000_000}
        ]}}),
        json!({"kind":2,"k":["requests"],"i":1}),
        json!({"kind":2,"k":["requests",0,"response"],"v":[{"value":"Final answer"}]}),
        json!({"kind":1,"k":["requests",0,"result"],"v":{"metadata":{"resolvedModel":"gpt-5.6","promptTokens":500000,"outputTokens":500}}}),
        json!({"kind":1,"k":["requests",0,"result","metadata","promptTokens"],"v":100000}),
        json!({"kind":1,"k":["requests",0,"result","metadata","cacheReadTokens"],"v":80000}),
        json!({"kind":1,"k":["requests",0,"result","metadata","cacheWriteTokens"],"v":10000}),
        json!({"kind":3,"k":["requests",0,"result","metadata","cacheWriteTokens"]}),
        json!({"kind":1,"k":["requests",0,"result","metadata","outputTokens"],"v":1000}),
        json!({"kind":2,"k":["requests",0,"response"],"i":-1,"v":[{"value":"Bad index"}]}),
    ];
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let session = mark::sources::vscode::parse_session(&cfg, &path, &HashMap::new()).unwrap();
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].assistant_response, "Final answer");
    assert_eq!(session.metrics.model.as_deref(), Some("gpt-5.6"));
    assert_eq!(session.metrics.input_tokens, Some(100000));
    assert_eq!(session.metrics.output_tokens, Some(1000));
    assert_eq!(session.metrics.est_cost_usd, Some(0.17));
}

#[test]
fn vscode_costs_final_request_counters_by_resolved_model() {
    let tmp = tempdir().unwrap();
    let cfg = Config::for_data_dir(tmp.path());
    let path = tmp.path().join("billing.jsonl");
    let records = [
        json!({"kind":0,"v":{"requests":[
            {"requestId":"a","message":"First","modelId":"copilot/auto","response":[{"value":"Answer"}]},
            {"requestId":"b","message":"Second","modelId":"copilot/gpt-5.6","promptTokens":123,"response":[]}
        ]}}),
        json!({"kind":1,"k":["requests",0,"result"],"v":{"metadata":{"outputTokens":2000}}}),
        json!({"kind":1,"k":["requests",0,"result"],"v":{"metadata":{"resolvedModel":"gpt-6-luna","promptTokens":100000,"outputTokens":0}}}),
        json!({"kind":1,"k":["requests",1,"result"],"v":{"metadata":{"resolvedModel":"gpt-6.3-astra","promptTokens":100000,"outputTokens":0}}}),
    ];
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let session = mark::sources::vscode::parse_session(&cfg, &path, &HashMap::new()).unwrap();
    assert_eq!(session.metrics.est_cost_usd, Some(0.81));
    assert_eq!(session.metrics.input_tokens, Some(200_000));
    assert_eq!(session.metrics.output_tokens, Some(0));
    assert_eq!(session.metrics.tokens_estimated, 0);
    assert_eq!(session.metrics.usage.len(), 2);
    assert_eq!(
        session.metrics.usage[0].model.as_deref(),
        Some("gpt-6-luna")
    );
    assert_eq!(
        session.metrics.usage[1].model.as_deref(),
        Some("gpt-6.3-astra")
    );
    assert!(!session.metrics.usage[1].requested_only);

    let legacy = tmp.path().join("billing.json");
    fs::write(&legacy, json!({"requests":[
        {"message":"abcd","modelId":"copilot/gpt-5.6","promptTokens":100000,"response":[{"value":"abcd"}]},
        {"message":"abcd","modelId":"copilot/auto","response":[{"value":"abcdefgh"}]}
    ]}).to_string()).unwrap();
    let metrics = mark::sources::vscode::parse_session(&cfg, &legacy, &HashMap::new())
        .unwrap()
        .metrics;
    assert_eq!(metrics.input_tokens, Some(100001));
    assert_eq!(metrics.output_tokens, Some(3));
    assert_eq!(metrics.tokens_estimated, 1);
    assert_eq!(metrics.model.as_deref(), Some("gpt-5.6"));
    assert!(metrics.usage[0].requested_only && metrics.usage[0].output_estimated);
    assert_eq!(metrics.usage[1].model, None);
    assert_eq!(metrics.est_cost_usd, Some(0.5001));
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
                    { "type": "text", "text": "Add a composite B-tree index on `(tenant_id, created_at)`:\n\n```sql\nCREATE INDEX CONCURRENTLY idx_events_tenant ON events(tenant_id, created_at);\n```" },
                    { "type": "tool_use", "id":"check", "name":"Bash", "input":{"command":"cargo test --lib index_check"}},
                    { "type": "tool_use", "id":"missing", "name":"Bash", "input":{"command":"cargo test --lib missing_result"}},
                    { "type": "tool_use", "id":"ambiguous", "name":"Bash", "input":{"command":"cargo test --lib ambiguous_result"}}
                ]
            }
        })
        .to_string(),
        json!({"type":"user", "message":{"role":"user", "content":[
            {"type":"tool_result", "tool_use_id":"check", "is_error":false},
            {"type":"tool_result", "tool_use_id":"ambiguous", "is_error":true},
            {"type":"tool_result", "tool_use_id":"ambiguous", "is_error":false}
        ]}}).to_string(),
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
        json!({"type":"tool.execution_start", "data":{"toolCallId":"c2","toolName":"bash","arguments":{"command":"helm template ./chart"}}}).to_string(),
        json!({"type":"tool.execution_complete", "data":{"toolCallId":"c2","success":true,"result":{"exitCode":1}}}).to_string(),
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
        rusqlite::params![json!({"type": 2, "text": "Use `tokio::sync::mpsc::channel` with bounded backpressure.", "tokenCount": {"inputTokens": 600, "outputTokens": 300},
            "toolFormerData":{"name":"run_terminal_cmd", "rawArgs":{"command":"cargo test --lib queue"}, "result":{"exitCode":0}}
        }).to_string()],
    )
    .unwrap();
    db_path
}

#[tokio::test]
async fn usage_separates_measurement_attribution_and_non_llm_records() {
    let tmp = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(tmp.path());
    disable_all_sources(&mut cfg);
    cfg.source_overrides
        .get_mut("copilot_memory")
        .unwrap()
        .enabled = true;
    let state = AppState::new(cfg).unwrap();
    state.db.conn().unwrap().execute_batch(
        "INSERT INTO sessions(id,source,model,input_tokens,output_tokens,est_cost_usd,tokens_estimated,hidden) VALUES
          ('split','example','gpt-6.3-astra',200000,0,0.81,0,0),
          ('partial','example','gpt-5.6',100000,1000,0.53,1,0),
          ('legacy','grok',NULL,200,300,0.01,1,0),
          ('unidentified','agent',NULL,400,500,0.15,0,0),
          ('memory','copilot_memory',NULL,0,0,0,0,0),
          ('doc','upload',NULL,NULL,NULL,NULL,0,0),
          ('disabled','cursor',NULL,1000,1000,100,0,0),
          ('private','example',NULL,1000,1000,100,0,1);
         INSERT INTO session_usage VALUES
          ('split',0,'gpt-6-luna',0,100000,0,0,0,0.01,0,NULL),
          ('split',1,'gpt-6.3-astra',0,50000,0,0,0,0.40,0,NULL),
          ('split',2,'gpt-6.3-astra',0,50000,0,0,0,0.40,0,NULL),
          ('partial',0,'gpt-5.6',1,100000,1000,0,1,0.53,0,NULL),
          ('unidentified',0,NULL,0,400,500,0,0,0.15,1,NULL);"
    ).unwrap();
    let app = build_router(state.clone());
    let (status, usage) = send_json(&app, "GET", "/api/usage", None).await;
    assert_eq!(status, StatusCode::OK, "{usage}");
    assert_eq!(usage["totals"]["sessions"], 6);
    assert_eq!(usage["totals"]["cost"], 1.5);
    assert_eq!(
        usage["coverage"],
        json!({
            "llm_sessions":4,"non_llm_records":2,"measured_sessions":2,"mixed_sessions":1,
            "estimated_sessions":1,"unmetered_sessions":0,"measured_tokens":300900,"estimated_tokens":1500,
            "unattributed_sessions":2,"unattributed_cost":0.16,"requested_sessions":1,"requested_cost":0.53,
            "reported_cost":0.15,"calculated_cost":1.35
        })
    );
    let models = usage["by_model"].as_array().unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["model"], "gpt-6.3-astra");
    assert_eq!(models[0]["cost"], 0.80);
    assert_eq!(models[0]["sessions"], 1);
    assert_eq!(models[1]["requested_only"], true);
    assert_eq!(models[2]["model"], "gpt-6-luna");
    assert_eq!(usage["unattributed_by_source"][0]["source"], "agent");
    state
        .db
        .conn()
        .unwrap()
        .execute("DELETE FROM sessions WHERE id='split'", [])
        .unwrap();
    let remaining: i64 = state
        .db
        .conn()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM session_usage", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 2);
}

#[tokio::test]
async fn cline_uses_request_models_and_preserves_reported_costs() {
    let tmp = tempdir().unwrap();
    seed_cline_fixture(tmp.path());
    let task = tmp
        .path()
        .join("saoudrizwan.claude-dev/tasks/1760000500000");
    let mut cfg = Config::for_data_dir(tmp.path().join("archive"));
    disable_all_sources(&mut cfg);
    let mut source = SourceConfig::new("cline");
    source.roots.push(tmp.path().to_owned());
    cfg.source_overrides.insert(source.key.clone(), source);
    let state = AppState::new(cfg).unwrap();
    let session = || {
        state
            .search
            .get_session("cline-1760000500000", 0, None, None, None)
            .unwrap()
            .unwrap()
    };
    state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(session()["model"], Value::Null);
    assert_eq!(session()["est_cost_usd"], 0.02);
    let requests = json!([
        {"say":"api_req_started","modelInfo":{"modelId":"openai/gpt-6-luna"},"text":json!({"tokensIn":100000}).to_string()},
        {"say":"api_req_started","text":json!({"modelId":"gpt-6.3-astra","tokensIn":100000}).to_string()}
    ]);
    fs::write(task.join("ui_messages.json"), requests.to_string()).unwrap();
    fs::write(
        task.join("history_item.json"),
        json!({"apiConfigName":"Work profile","tokensIn":200000}).to_string(),
    )
    .unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(session()["est_cost_usd"], 0.81);
    assert_eq!(session()["input_tokens"], 200000);
    fs::write(
        task.join("history_item.json"),
        json!({"tokensIn":200000,"totalCost":0.42}).to_string(),
    )
    .unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(session()["est_cost_usd"], 0.42);
    assert_eq!(session()["model"], Value::Null);
    let mut partial = requests;
    partial[1]["text"] = json!({"modelId":"auto","tokensIn":100000})
        .to_string()
        .into();
    fs::write(task.join("ui_messages.json"), partial.to_string()).unwrap();
    fs::write(
        task.join("history_item.json"),
        json!({"tokensIn":200000}).to_string(),
    )
    .unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    let app = build_router(state);
    let (_, usage) = send_json(&app, "GET", "/api/usage", None).await;
    assert_eq!(usage["totals"]["cost"], 0.31);
    assert_eq!(usage["coverage"]["unattributed_cost"], 0.30);
    assert_eq!(usage["by_model"][0]["cost"], 0.01);
}

#[tokio::test]
async fn cursor_reprices_reply_metadata_without_changing_the_composer() {
    let tmp = tempdir().unwrap();
    let store = seed_cursor_fixture(tmp.path());
    let conn = Connection::open(&store).unwrap();
    let update = |model: &str, refunded: bool| {
        let bubble = json!({"type":2, "text":"Answer", "modelInfo":{"modelName":model},
            "isRefunded":refunded, "tokenCount":{"inputTokens":100000,"outputTokens":1000}});
        conn.execute(
            "UPDATE cursorDiskKV SET value=? WHERE key='bubbleId:comp-1:b2'",
            [bubble.to_string()],
        )
        .unwrap();
    };
    let mut cfg = Config::for_data_dir(tmp.path().join("archive"));
    disable_all_sources(&mut cfg);
    let mut source = SourceConfig::new("cursor");
    source.roots.push(store);
    cfg.source_overrides.insert(source.key.clone(), source);
    let state = AppState::new(cfg).unwrap();
    for (model, refunded, cost) in [
        ("gpt-6-luna", false, 0.0105),
        ("gpt-6.3-astra", false, 0.84),
        ("gpt-6.3-astra", true, 0.0),
    ] {
        update(model, refunded);
        state.ingest.ingest_all(false, false, None).unwrap();
        let row = state
            .search
            .get_session("cursor-comp-1", 0, None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(row["est_cost_usd"], cost, "{model}");
        if !refunded {
            assert_eq!(row["model"], model);
            assert_eq!(row["premium_requests"], 1.0);
        }
    }
    let mixed = json!({"composerId":"comp-1", "modelConfig":{"modelName":"default"}, "conversation":[
        {"type":1,"text":"First"},
        {"type":2,"text":"Response","modelInfo":{"modelName":"gpt-6-luna"},"tokenCount":{"inputTokens":100000,"outputTokens":0}},
        {"type":1,"text":"abcd"},
        {"type":2,"text":"abcdefghijkl","modelInfo":{"modelName":"gpt-6.3-astra"}},
        {"type":1,"text":"Refunded"},
        {"type":2,"text":"Do not charge","isRefunded":true}
    ]});
    conn.execute(
        "UPDATE cursorDiskKV SET value=? WHERE key='composerData:comp-1'",
        [mixed.to_string()],
    )
    .unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    let row = state
        .search
        .get_session("cursor-comp-1", 0, None, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(row["input_tokens"], 100001);
    assert_eq!(row["output_tokens"], 3);
    assert_eq!(row["tokens_estimated"], 1);
    assert_eq!(row["est_cost_usd"], 0.0101);
    assert!(row["premium_requests"].is_null());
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
    assert_eq!(sres["results"][0]["score_kind"], "relative_rank");
    assert!(sres["results"][0]["keyword_bm25"].is_number());

    let (code, semantic) = send_json(
        &app,
        "GET",
        "/api/search?q=OAuth+token+expiry+timeout+in+Rust&mode=semantic",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(semantic["results"][0]["id"], "vs-sess-1", "{semantic}");
    assert!(
        semantic["results"][0]["semantic_similarity"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    for mode in ["keyword", "semantic", "hybrid"] {
        let uri = format!("/api/search?q=zymovoltquadrant&mode={mode}");
        let (code, hits) = send_json(&app, "GET", &uri, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(hits["count"], 0, "unrelated {mode} hits");
    }
    let (_, absent) = send_json(
        &app,
        "GET",
        "/api/search?q=how+to+zymovoltquadrant&mode=hybrid",
        None,
    )
    .await;
    assert_eq!(absent["count"], 0);
    let (_, literal) = send_json(
        &app,
        "GET",
        "/api/search?q=how+to+zymovoltquadrant&mode=keyword",
        None,
    )
    .await;
    assert!(literal["count"].as_u64().unwrap() > 0);
    let (code, answer) = send_json(
        &app,
        "POST",
        "/api/ask",
        Some(json!({"question": "Find conversations about zymovoltquadrant"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let events = answer.as_str().unwrap();
    assert!(events.contains(r#""sources":[]"#), "{events}");
    assert!(events.contains(r#""citations":[]"#), "{events}");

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

    let (_, commands) = send_json(&app, "GET", "/api/snippets?commands=true", None).await;
    let proposed = commands["snippets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["content"] == "curl -sS https://example.com/token")
        .unwrap();
    assert_eq!(proposed["command_status"], "suggested");
    assert_eq!(proposed["turn_index"], 1);
    let executed = commands["snippets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["content"] == "helm lint ./chart")
        .unwrap();
    assert_eq!(executed["command_status"], "failed");
    assert_eq!(executed["session_id"], "cli-sess-1");
    assert_eq!(executed["turn_index"], 0);
    for (command, expected, turn) in [
        ("helm template ./chart", "unknown", 0),
        ("cargo test --lib index_check", "succeeded", 0),
        ("cargo test --lib missing_result", "unknown", 0),
        ("cargo test --lib ambiguous_result", "unknown", 0),
        ("cargo test --lib queue", "succeeded", 0),
        ("cargo test --lib no_exit_code", "unknown", 1),
    ] {
        let row = commands["snippets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["content"] == command)
            .unwrap();
        assert_eq!(row["command_status"], expected);
        assert_eq!(row["turn_index"], turn);
    }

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
async fn late_cli_events_refresh_usage_and_outcome_without_new_turns() {
    let tmp = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(tmp.path().join("archive"));
    disable_all_sources(&mut cfg);
    cfg.source_overrides.remove("copilot_cli");
    let (store, logs) = seed_copilot_cli_fixture(tmp.path());
    let events = logs.join("cli-sess-1/events.jsonl");
    cfg.copilot_store_path = store;
    cfg.session_state_dir = logs;
    let state = AppState::new(cfg).unwrap();
    let app = build_router(state.clone());
    let mut stream = [
        json!({"type":"user.message", "data":{"content":"Check the clock"}}),
        json!({"type":"tool.execution_start", "data":{"toolCallId":"call", "toolName":"bash", "arguments":{"command":"cargo test --lib clock"}}}),
    ].map(|record| record.to_string()).join("\n");
    fs::write(&events, &stream).unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    let (_, pending) = send_json(&app, "GET", "/api/snippets?commands=true", None).await;
    assert_eq!(pending["snippets"][0]["command_status"], "unknown");
    stream.push('\n');
    stream.push_str(
        &json!({"type":"tool.execution_complete", "data":{"toolCallId":"call", "exitCode":0}})
            .to_string(),
    );
    fs::write(&events, &stream).unwrap();
    let updated = state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(updated["updated"], 1, "{updated}");
    let (_, complete) = send_json(&app, "GET", "/api/snippets?commands=true", None).await;
    assert_eq!(complete["snippets"][0]["command_status"], "succeeded");
    stream.push('\n');
    stream.push_str(&json!({"type":"session.shutdown", "data":{"currentModel":"gpt-6-luna", "modelMetrics":{
        "gpt-6-luna":{"usage":{"inputTokens":100000}},"gpt-6.3-astra":{"usage":{"inputTokens":100000}}
    }}}).to_string());
    fs::write(&events, &stream).unwrap();
    let updated = state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(updated["updated"], 1, "{updated}");
    let (_, usage) = send_json(&app, "GET", "/api/usage", None).await;
    assert_eq!(usage["totals"]["cost"], 0.81);
    assert_eq!(usage["by_model"][0]["model"], "gpt-6.3-astra");
    assert_eq!(usage["by_model"][0]["cost"], 0.80);
    assert_eq!(usage["by_model"][1]["cost"], 0.01);
    let (_, detail) = send_json(&app, "GET", "/api/sessions/cli-sess-1", None).await;
    let parts = detail["usage_by_model"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["model"], "gpt-6.3-astra");
    assert_eq!(parts[0]["cost"], 0.80);
    assert_eq!(parts[1]["cost"], 0.01);
    assert_eq!(parts[1]["estimated_tokens"], 0);
}

#[tokio::test]
async fn copilot_health_uses_the_configured_database_and_event_directory() {
    let tmp = tempdir().unwrap();
    let (store, logs) = seed_copilot_cli_fixture(tmp.path());
    let missing = tmp.path().join("missing");
    let empty = tmp.path().join("empty");
    fs::create_dir_all(empty.join("new")).unwrap();
    fs::write(empty.join("new/events.jsonl"), "").unwrap();
    for (database, directory, event_state, health) in [
        (&missing, &missing, "missing", "missing"),
        (&missing, &empty, "empty", "missing"),
        (&missing, &logs, "present", "detected"),
        (&store, &missing, "missing", "detected"),
        (&store, &logs, "present", "detected"),
    ] {
        let mut cfg = Config::for_data_dir(tmp.path().join("archive"));
        disable_all_sources(&mut cfg);
        let mut source = SourceConfig::new("copilot_cli");
        source.roots.push(database.clone());
        source.options.insert("state_dir".into(), json!(directory));
        cfg.source_overrides.insert(source.key.clone(), source);
        let app = build_router(AppState::new(cfg).unwrap());
        let (status, sources) = send_json(&app, "GET", "/api/sources", None).await;
        assert_eq!(status, StatusCode::OK);
        let cli = sources
            .as_array()
            .unwrap()
            .iter()
            .find(|source| source["key"] == "copilot_cli")
            .unwrap();
        assert_eq!(cli["roots"], json!([database, directory]));
        assert_eq!(cli["root_status"][1]["state"], event_state);
        assert_eq!(cli["health"], health, "{cli}");
        assert_eq!(cli["exists"], health == "detected");
    }
}

#[tokio::test]
async fn qualified_repos_keep_same_title_sessions_and_costs_separate() {
    let tmp = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(tmp.path().join("archive"));
    disable_all_sources(&mut cfg);
    let logs = tmp.path().join("session-state");
    for (id, repo, model) in [
        ("north", "north/core", "gpt-5.6"),
        ("south", "south/core", "gpt-6.3-astra"),
    ] {
        let folder = logs.join(id);
        fs::create_dir_all(&folder).unwrap();
        let records = [
            json!({"type":"session.start", "data":{"context":{"repository":repo,"cwd":format!("/tmp/{repo}")}}}),
            json!({"type":"user.message", "data":{"content":"Fix the clock"}}),
            json!({"type":"assistant.message", "data":{"content":"```bash\ncargo test --lib proposed\n```"}}),
            json!({"type":"tool.execution_start", "data":{"toolName":"bash","toolCallId":"check","arguments":{"command":"cargo test --lib clock"}}}),
            json!({"type":"tool.execution_complete", "data":{"toolCallId":"check","success":true}}),
            json!({"type":"session.shutdown", "data":{"currentModel":model,"modelMetrics":{(model):{"usage":{"inputTokens":100000}}}}}),
        ];
        fs::write(
            folder.join("events.jsonl"),
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
    }
    cfg.session_state_dir = logs;
    cfg.copilot_store_path = tmp.path().join("absent.db");
    cfg.source_overrides.remove("copilot_cli");
    let state = AppState::new(cfg).unwrap();
    let res = state.ingest.ingest_all(false, true, None).unwrap();
    assert_eq!(res["added"], 2, "{res}");
    let app = build_router(state.clone());
    let (_, health) = send_json(&app, "GET", "/api/health", None).await;
    let cli = health["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["key"] == "copilot_cli")
        .unwrap();
    assert_eq!(cli["indexed"], 2);
    assert_eq!(cli["exists"], true);
    assert_eq!(cli["health"], "healthy", "{cli}");
    assert_eq!(cli["root_status"][0]["kind"], "database");
    assert_eq!(cli["root_status"][0]["state"], "missing");
    assert_eq!(cli["root_status"][1]["kind"], "events");
    assert_eq!(cli["root_status"][1]["state"], "present");
    let (_, facets) = send_json(&app, "GET", "/api/facets", None).await;
    assert_eq!(facets["repositories"].as_array().unwrap().len(), 2);
    let (_, usage) = send_json(&app, "GET", "/api/usage", None).await;
    let (_, ambiguous) = send_json(&app, "GET", "/api/search?repo=core", None).await;
    assert_eq!(ambiguous["count"], 0);
    for (id, cost) in [("north", 0.50), ("south", 0.80)] {
        let repo = format!("{id}/core");
        let (_, found) = send_json(
            &app,
            "GET",
            &format!("/api/search?repo={id}%2Fcore&q=clock"),
            None,
        )
        .await;
        assert_eq!(found["count"], 1, "{found}");
        assert_eq!(found["results"][0]["id"], id);
        let total = usage["by_repo"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["repository"] == repo)
            .unwrap();
        assert_eq!(total["cost"], cost);
        let (_, snippets) = send_json(
            &app,
            "GET",
            &format!("/api/snippets?repo={id}%2Fcore&commands=true"),
            None,
        )
        .await;
        assert_eq!(snippets["total"], 2);
        assert!(
            snippets["snippets"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["session_id"] == id && row["turn_index"] == 0)
        );
        assert!(
            snippets["snippets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["command_status"] == "succeeded")
        );
        let (_, created) = send_json(
            &app,
            "POST",
            "/api/collections",
            Some(json!({"name":id, "rule":{"repo":repo}})),
        )
        .await;
        let path = format!("/api/collections/{}", created["id"].as_str().unwrap());
        let (_, saved) = send_json(&app, "GET", &path, None).await;
        assert_eq!(saved["count"], 1);
        assert_eq!(saved["members"][0]["id"], id);
        assert_eq!(saved["overview"]["totals"]["cost"], cost);
    }
    assert_eq!(
        mark::sources::repo_from_cwd(None, Some("/work/north/core/")).as_deref(),
        Some("/work/north/core")
    );
    assert_eq!(
        mark::sources::repo_from_cwd(Some("core"), Some("/work/south/core")).as_deref(),
        Some("/work/south/core")
    );
}

#[tokio::test]
async fn search_orders_all_matches_before_paging() {
    let tmp = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(tmp.path());
    disable_all_sources(&mut cfg);
    let state = AppState::new(cfg).unwrap();
    let chats: Vec<_> = (0..10)
        .map(|index| {
            let (title, text) = match index {
                0 => ("Deploy plan".to_string(), "deploy ".repeat(8)),
                9 => (
                    "A new release".to_string(),
                    "Before we deploy confirm the new release has passed every check".to_string(),
                ),
                _ => (format!("Report {index}"), "deploy changes".to_string()),
            };
            json!({
                "id":format!("sort-{index}"), "title":title, "current_node":"prompt",
                "mapping":{"prompt":{"message":{"author":{"role":"user"},"content":text}}}
            })
        })
        .collect();
    let data = serde_json::to_vec(&chats).unwrap();
    let imported = state
        .ingest
        .import_export("conversations.json", &data, true, None)
        .unwrap();
    assert_eq!(imported["added"], 10);
    state
        .db
        .conn()
        .unwrap()
        .execute(
            "UPDATE sessions SET updated_at = CASE id
             WHEN 'chatgpt-sort-0' THEN '2026-12-01T00:00:00Z'
             WHEN 'chatgpt-sort-9' THEN NULL ELSE '2026-12-02T00:00:00Z' END,
         created_at = '2026-12-03T00:00:00Z',
         turn_count = CASE id WHEN 'chatgpt-sort-9' THEN 8 ELSE 1 END",
            [],
        )
        .unwrap();
    let mcp = McpServer::from_search(Arc::clone(&state.search));
    assert!(
        mcp.search_history("deploy", "keyword", 1, None, None)
            .unwrap()
            .contains("chatgpt-sort-0")
    );
    assert!(
        mcp.list_recent(1, None, None)
            .unwrap()
            .contains("chatgpt-sort-9")
    );
    let app = build_router(state);
    let (_, default_search) = send_json(
        &app,
        "GET",
        "/api/search?q=deploy&mode=keyword&limit=1",
        None,
    )
    .await;
    assert_eq!(default_search["results"][0]["id"], "chatgpt-sort-0");
    assert!(
        default_search["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("<mark>")
    );
    let (_, browse) = send_json(&app, "GET", "/api/search?limit=1", None).await;
    assert_eq!(browse["results"][0]["id"], "chatgpt-sort-9");
    for (sort, first) in [
        ("recent", 9),
        ("relevance", 0),
        ("oldest", 0),
        ("turns", 9),
        ("title", 9),
    ] {
        let uri = format!("/api/search?mode=keyword&q=deploy&sort={sort}");
        let (_, page) = send_json(&app, "GET", &format!("{uri}&limit=1"), None).await;
        assert_eq!(
            page["results"][0]["id"],
            format!("chatgpt-sort-{first}"),
            "{sort}"
        );
        let (_, all) = send_json(&app, "GET", &format!("{uri}&limit=10"), None).await;
        assert_eq!(all["count"], 10);
        assert_eq!(page["results"][0], all["results"][0], "{sort}");
        let (_, more) = send_json(&app, "GET", &format!("{uri}&limit=4"), None).await;
        assert_eq!(
            more["results"].as_array().unwrap(),
            &all["results"].as_array().unwrap()[..4],
            "{sort}"
        );
    }
    for query in ["", "q=%22deploy%22&", "q=deploy&mode=hybrid&"] {
        let (_, page) = send_json(
            &app,
            "GET",
            &format!("/api/search?{query}sort=recent&limit=3"),
            None,
        )
        .await;
        let ids: Vec<_> = page["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["chatgpt-sort-9", "chatgpt-sort-1", "chatgpt-sort-2"],
            "{query}"
        );
    }
}

#[tokio::test]
async fn ranked_collection_preview_and_ask_use_visible_overrides() {
    let tmp = tempdir().unwrap();
    let mut cfg = Config::for_data_dir(tmp.path());
    disable_all_sources(&mut cfg);
    cfg.enable_ask = true;
    cfg.collection_ranked_limit = 2;
    let state = AppState::new(cfg).unwrap();
    let chats: Vec<_> = [
        "clockskewguard",
        "postgres",
        "stylesheet",
        "helm",
        "tokio",
        "releases",
    ]
    .into_iter()
    .map(|topic| {
        json!({
            "id": topic, "title": topic, "current_node": "prompt",
            "mapping": {"prompt": {"message": {"author": {"role":"user"}, "content": topic}}}
        })
    })
    .collect();
    let data = serde_json::to_vec(&chats).unwrap();
    let result = state
        .ingest
        .import_export("conversations.json", &data, true, None)
        .unwrap();
    assert_eq!(result["added"], 6);
    state.db.conn().unwrap().execute(
        "UPDATE sessions SET est_cost_usd = CASE id WHEN 'chatgpt-postgres' THEN 1.25 ELSE 2 END",
        [],
    ).unwrap();
    let app = build_router(state.clone());
    let rule = json!({"q":"clockskewguard", "mode":"hybrid"});
    let (code, preview) = send_json(
        &app,
        "POST",
        "/api/collections/preview",
        Some(json!({"rule":rule})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{preview}");
    assert_eq!(preview["count"], 1);
    assert_eq!(preview["members"][0]["id"], "chatgpt-clockskewguard");
    assert_eq!(preview["membership_policy"]["truncated"], false);
    for (query, count, truncated) in [
        ("the zymovoltquadrant", 0, false),
        ("clockskewguard postgres stylesheet", 2, true),
    ] {
        let (code, page) = send_json(
            &app,
            "POST",
            "/api/collections/preview",
            Some(json!({"rule":{"q":query}})),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{page}");
        assert_eq!(page["count"], count);
        assert_eq!(
            page["membership_policy"],
            json!({"kind":"ranked","cap":2,"truncated":truncated})
        );
    }
    assert!(state.collections.list_collections().unwrap().is_empty());
    let (code, created) = send_json(
        &app,
        "POST",
        "/api/collections",
        Some(
            json!({"name":"Skew", "rule":rule, "description":"Clock", "icon":"S", "color":"cyan"}),
        ),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let cid = created["id"].as_str().unwrap();
    let path = format!("/api/collections/{cid}");
    state
        .collections
        .set_member(cid, "chatgpt-postgres", "include")
        .unwrap();
    state
        .collections
        .set_member(cid, "chatgpt-clockskewguard", "exclude")
        .unwrap();
    let (_, edited) = send_json(
        &app,
        "POST",
        "/api/collections/preview",
        Some(json!({"collection_id":cid, "rule":rule})),
    )
    .await;
    let (_, saved) = send_json(&app, "GET", &path, None).await;
    assert_eq!(edited["count"], 1);
    assert_eq!(saved["count"], edited["count"]);
    assert_eq!(edited["members"][0]["id"], "chatgpt-postgres");
    assert_eq!(saved["members"][0]["id"], edited["members"][0]["id"]);
    assert_eq!(saved["overview"]["totals"]["cost"], 1.25);
    let (code, answer) = send_json(
        &app,
        "POST",
        &format!("{path}/ask"),
        Some(json!({
            "question": "Find conversations about postgres or clockskewguard"
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let events = answer.as_str().unwrap();
    assert!(events.contains("chatgpt-postgres"), "{events}");
    assert!(!events.contains("chatgpt-clockskewguard"), "{events}");

    let (code, renamed) = send_json(&app, "PATCH", &path, Some(json!({"name":"Renamed"}))).await;
    assert_eq!(code, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "Renamed");
    assert_eq!(renamed["rule"], saved["rule"]);
    assert_eq!(renamed["description"], "Clock");
    let (code, _) = send_json(
        &app,
        "PATCH",
        &path,
        Some(json!({"rule":null, "description":null, "icon":null, "color":null})),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (_, manual) = send_json(&app, "GET", &path, None).await;
    for field in ["rule", "description", "icon", "color"] {
        assert_eq!(manual.get(field), Some(&Value::Null), "{field}");
    }
    assert_eq!(manual["membership_policy"]["kind"], "manual");
    assert_eq!(manual["count"], 1);
    assert_eq!(manual["members"][0]["id"], "chatgpt-postgres");
}

#[test]
fn resync_replans_only_the_changed_session() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("vscode");
    seed_vscode_fixture(&root);
    let mut cfg = Config::for_data_dir(tmp.path().join("data"));
    cfg.max_embed_chunks_per_session = 2;
    disable_all_sources(&mut cfg);
    cfg.source_overrides.insert(
        "vscode".into(),
        SourceConfig {
            roots: vec![root.clone()],
            ..SourceConfig::new("vscode")
        },
    );
    let state = AppState::new(cfg).unwrap();
    let conn = state.db.conn().unwrap();
    let vectors = |session: &str| -> Vec<i64> {
        conn.prepare("SELECT chunk_id FROM embeddings WHERE session_id = ? ORDER BY 1")
            .unwrap()
            .query_map([session], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    state.ingest.ingest_all(false, true, None).unwrap();
    let (untouched, stale) = (vectors("vs-sess-1"), vectors("vs-sess-2"));
    assert_eq!((untouched.len(), stale.len()), (2, 2));

    let path = root.join("ws-demo-1/chatSessions/vs-sess-2.jsonl");
    for turn in 2..5 {
        let event = json!({"kind": 2, "k": ["requests"], "v": [{
            "requestId": format!("r{turn}"),
            "message": {"text": format!("Follow-up question {turn}")},
            "response": [{"value": format!("Follow-up answer {turn}")}],
        }]});
        let log = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{log}\n{event}")).unwrap();
        let res = state.ingest.ingest_all(false, true, None).unwrap();
        assert_eq!(res["updated"], 1, "{res}");

        assert_eq!(vectors("vs-sess-1"), untouched);
        assert!(vectors("vs-sess-2").iter().all(|id| !stale.contains(id)));
        let coverage = &state.ingest.semantic_status(true).unwrap()["coverage"];
        assert_eq!(coverage["pending_chunks"], 0, "{coverage}");
        assert_eq!(coverage["stored_vectors"], coverage["eligible_chunks"]);
        let full_text_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_index", [], |row| row.get(0))
            .unwrap();
        assert_eq!(coverage["total_chunks"], full_text_rows);
        assert_eq!(coverage["keyword_chunks"], full_text_rows);
    }

    let plan: Vec<String> = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN DELETE FROM search_index WHERE {SESSION_FTS_ROWS}"
        ))
        .unwrap()
        .query_map(["vs-sess-2"], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step.contains("idx_search_session")),
        "{plan:?}"
    );
}

#[test]
fn attachment_cleanup_removes_only_unreferenced_files() {
    let tmp = tempdir().unwrap();
    let cfg = Config::for_data_dir(tmp.path().join("data"));
    let state = AppState::new(cfg.clone()).unwrap();
    let stored = cfg.data_dir.join("attachments/session");
    fs::create_dir_all(&stored).unwrap();
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&cfg.data_dir, &alias).unwrap();
    for name in ["direct", "aliased", "orphan"] {
        fs::write(stored.join(name), name).unwrap();
    }

    let conn = state.db.conn().unwrap();
    conn.execute("INSERT INTO sessions(id) VALUES ('s')", [])
        .unwrap();
    for path in [
        stored.join("direct"),
        alias.join("attachments/session/aliased"),
    ] {
        conn.execute(
            "INSERT INTO documents(session_id, stored_path, storage_kind) VALUES ('s', ?, 'managed')",
            [path.to_string_lossy()],
        )
        .unwrap();
    }
    mark::attachments::cleanup_unreferenced(&conn, &cfg);
    assert!(stored.join("direct").exists());
    assert!(stored.join("aliased").exists());
    assert!(!stored.join("orphan").exists());
}

#[tokio::test]
async fn refreshes_legacy_watched_rows_once_without_losing_pins_or_tags() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("vscode");
    seed_vscode_fixture(&root);
    let mut cfg = Config::for_data_dir(tmp.path().join("data"));
    disable_all_sources(&mut cfg);
    cfg.source_overrides.insert(
        "vscode".into(),
        SourceConfig {
            key: "vscode".into(),
            enabled: true,
            roots: vec![root.clone()],
            ..SourceConfig::new("vscode")
        },
    );
    let state = AppState::new(cfg.clone()).unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    state
        .db
        .conn()
        .unwrap()
        .execute_batch(
            "UPDATE meta SET value = '2' WHERE key = 'import_version:vscode';
            DROP TABLE session_usage;
         ALTER TABLE code_blocks DROP COLUMN command_status;
         PRAGMA user_version = 13;
         UPDATE sessions SET repository = 'my-rust-repo', hidden = 1 WHERE id = 'vs-sess-1';
         INSERT INTO tags(session_id, tag, manual) VALUES ('vs-sess-1', 'custom', 1);
         INSERT INTO collections(id, name) VALUES ('reviews', 'Reviews');
         INSERT INTO collection_members(collection_id,session_id) VALUES ('reviews','vs-sess-1');",
        )
        .unwrap();
    drop(state);
    let state = AppState::new(cfg).unwrap();
    let res = state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(res["updated"], 2, "{res}");
    let detail = state
        .search
        .get_session("vs-sess-1", 0, None, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(detail["repository"], "/tmp/my-rust-repo");
    assert_eq!(detail["hidden"], 1);
    assert_eq!(detail["manual_tags"], json!(["custom"]));
    assert_eq!(
        state
            .collections
            .collections_for_session("vs-sess-1")
            .unwrap()[0]["manual_include"],
        true
    );
    let incremental = state.ingest.ingest_all(false, false, None).unwrap();
    assert_eq!(incremental["updated"], 0);
    assert_eq!(incremental["sources"]["vscode"]["status"], "unchanged");
    let counts =
        || {
            state.db.conn().unwrap().query_row(
        "SELECT COUNT(*), SUM(input_estimated), SUM(output_estimated) FROM session_usage",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
    ).unwrap()
        };
    assert_eq!(counts(), (3, 3, 3));
    state.ingest.ingest_all(true, false, None).unwrap();
    assert_eq!(counts(), (3, 3, 3));
    let old = state
        .search
        .get_session("vs-sess-2", 0, None, None, None)
        .unwrap()
        .unwrap();
    fs::write(
        root.join("ws-demo-1/chatSessions/vs-sess-2.jsonl"),
        json!({"kind":0,"v":{"sessionId":"vs-sess-2","requests":[]}}).to_string(),
    )
    .unwrap();
    state.ingest.ingest_all(false, false, None).unwrap();
    let retained = state
        .search
        .get_session("vs-sess-2", 0, None, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(retained["turns"], old["turns"]);
    assert_eq!(retained["est_cost_usd"], old["est_cost_usd"]);
    assert_eq!(counts(), (3, 3, 3));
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

    // Verify migrations added documents.source_path and advanced user_version.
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
