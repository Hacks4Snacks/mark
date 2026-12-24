use std::fs;
use std::path::Path;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiResult, AppState};
use crate::background::AdmissionResult;
use crate::config::{Config, SourceConfig};
use crate::persist;
use crate::repositories::stats as stats_repo;
use crate::sources;

fn status_payload(state: &AppState, semantic: Option<&Value>) -> ApiResult<Value> {
    let owned_sem;
    let sem = match semantic {
        Some(s) => s,
        None => {
            owned_sem = state.ingest.semantic_status(false)?;
            &owned_sem
        }
    };
    let model = sem.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let active = sem.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut st = state.background.status_snapshot();
    if let Some(obj) = st.as_object_mut() {
        obj.insert("embed_model".into(), Value::String(model.to_string()));
        obj.insert("semantic_active".into(), Value::Bool(active));
        obj.insert(
            "semantic".into(),
            Value::Bool(active && !model.starts_with("builtin")),
        );
        obj.insert(
            "semantic_pending".into(),
            sem.get("pending").cloned().unwrap_or(Value::Bool(false)),
        );
        obj.insert(
            "semantic_generation".into(),
            sem.get("generation").cloned().unwrap_or(json!(0)),
        );
        obj.insert(
            "semantic_fingerprint".into(),
            sem.get("fingerprint").cloned().unwrap_or(Value::Null),
        );
        obj.insert(
            "semantic_target_fingerprint".into(),
            sem.get("target_fingerprint")
                .cloned()
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "semantic_error".into(),
            sem.get("error").cloned().unwrap_or(Value::Null),
        );
        obj.insert("auto_sync".into(), Value::Bool(state.cfg.auto_sync));
        obj.insert("sync_interval".into(), json!(state.cfg.sync_interval));
        obj.insert(
            "last_ingest".into(),
            state
                .db
                .get_meta("last_ingest")?
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "resume_cmd".into(),
            Value::String(state.cfg.resume_command.clone()),
        );
        obj.insert("ask_enabled".into(), Value::Bool(state.cfg.enable_ask));
        obj.insert(
            "copilot_enabled".into(),
            Value::Bool(state.cfg.copilot.is_some()),
        );
    }
    Ok(st)
}

fn root_status(path: &Path) -> Value {
    match fs::metadata(path) {
        Ok(meta) => {
            let readable = if meta.is_dir() {
                fs::read_dir(path).is_ok()
            } else {
                fs::File::open(path).is_ok()
            };
            if readable {
                json!({
                    "path": path.to_string_lossy(),
                    "state": "present",
                    "error": Value::Null,
                })
            } else {
                json!({
                    "path": path.to_string_lossy(),
                    "state": "unreadable",
                    "error": "Read access denied",
                })
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({
            "path": path.to_string_lossy(),
            "state": "missing",
            "error": Value::Null,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => json!({
            "path": path.to_string_lossy(),
            "state": "unreadable",
            "error": e.to_string(),
        }),
        Err(e) => json!({
            "path": path.to_string_lossy(),
            "state": "error",
            "error": e.to_string(),
        }),
    }
}

fn input_status(cfg: &Config, scfg: &SourceConfig) -> Vec<Value> {
    if scfg.key != "copilot_cli" {
        return scfg.roots.iter().map(|path| root_status(path)).collect();
    }

    let mut inputs = Vec::new();
    if let Some(store) = scfg.roots.first() {
        let mut database = root_status(store);
        database["kind"] = json!("database");
        if database["state"] == "present" && !store.is_file() {
            database["state"] = json!("error");
            database["error"] = json!("Expected a session database file");
        }
        inputs.push(database);
    }

    let directory = sources::copilot_cli::event_directory(cfg, scfg);
    let mut events = root_status(&directory);
    events["kind"] = json!("events");
    if events["state"] == "present" && !directory.is_dir() {
        events["state"] = json!("error");
        events["error"] = json!("Expected a session event directory");
    } else if events["state"] == "present" && scfg.enabled {
        events["state"] = json!("empty");
        for (_, path) in sources::copilot_cli::event_files(&directory) {
            match fs::File::open(path).and_then(|file| file.metadata()) {
                Ok(meta) if meta.len() > 0 => {
                    events["state"] = json!("present");
                    events["error"] = Value::Null;
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    events["state"] = json!("unreadable");
                    events["error"] = json!(error.to_string());
                }
            }
        }
    }
    inputs.push(events);
    inputs
}

fn source_health(
    scfg: &SourceConfig,
    roots: &[Value],
    history: Option<&Value>,
) -> (&'static str, bool, Option<String>, &'static str) {
    let changed = history
        .and_then(|h| h.get("configuration"))
        .and_then(|v| v.as_str())
        .is_some_and(|c| c != persist::source_config_fingerprint(scfg));
    let current_error = if changed {
        None
    } else {
        history
            .and_then(|h| h.get("current_error"))
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    let present = roots
        .iter()
        .filter(|r| r.get("state").and_then(|v| v.as_str()) == Some("present"))
        .count();
    let path_error = roots
        .iter()
        .find_map(|r| r.get("error").and_then(|v| v.as_str()).map(String::from));

    if !scfg.enabled {
        return (
            "disabled",
            changed,
            None,
            "Re-enable this adapter in source configuration to resume scanning. Indexed conversations are retained.",
        );
    }
    if path_error.is_some() {
        return (
            "error",
            changed,
            path_error,
            "Check read permissions and container mounts for the reported root, then retry the scan.",
        );
    }
    if present == 0 {
        return (
            "missing",
            changed,
            current_error,
            "No usable root was detected. Check source installation, configured roots, and container mount paths.",
        );
    }
    if current_error.is_some() {
        return (
            "error",
            changed,
            current_error,
            "The last adapter attempt failed. Check the error, source files and permissions, then retry.",
        );
    }
    if present < roots.len() && scfg.key != "copilot_cli" {
        return (
            "degraded",
            changed,
            None,
            "Some configured roots are missing. Check each root; available roots can still contribute sessions.",
        );
    }
    if changed {
        return (
            "detected",
            true,
            None,
            "Paths or options changed since the recorded scan. Retry to check the current configuration.",
        );
    }
    let healthy = history.is_some_and(|h| {
        matches!(
            h.get("status").and_then(|v| v.as_str()),
            Some("ok" | "unchanged")
        ) && h.get("last_success_at").and_then(|v| v.as_str()).is_some()
    });
    if healthy {
        (
            "healthy",
            false,
            None,
            "Last scan completed. Counts include hidden sessions; use search filters if expected results are not visible.",
        )
    } else {
        (
            "detected",
            false,
            None,
            "Roots are accessible; a successful scan has not been recorded for this configuration yet.",
        )
    }
}

fn build_sources_list(state: &AppState) -> ApiResult<Vec<Value>> {
    let by_source = stats_repo::source_counts(&state.db)?;
    let by_adapter = stats_repo::source_adapter_counts(&state.db)?;
    let legacy_by_source = stats_repo::legacy_source_counts(&state.db)?;
    let conn = state.db.conn()?;
    let histories = persist::source_health_records(&conn)?;
    let mut out = Vec::new();

    for s in sources::watched_sources() {
        let key = s.key();
        let history = histories.get(key);
        let indexed = by_adapter.get(key).copied().unwrap_or(0)
            + s.row_sources()
                .iter()
                .map(|n| legacy_by_source.get(*n).copied().unwrap_or(0))
                .sum::<i64>();
        let scfg = state
            .cfg
            .resolve_source_config(s.default_config(&state.cfg));
        let roots = input_status(&state.cfg, &scfg);
        let (health, changed, error, action) = source_health(&scfg, &roots, history);
        let exists = roots
            .iter()
            .any(|r| r.get("state").and_then(|v| v.as_str()) == Some("present"));
        out.push(json!({
            "key": scfg.key,
            "label": scfg.label.as_deref().unwrap_or(key),
            "kind": "watched",
            "enabled": scfg.enabled,
            "roots": roots.iter().map(|root| &root["path"]).collect::<Vec<_>>(),
            "exists": exists,
            "indexed": indexed,
            "root_status": roots,
            "health": health,
            "history": history.cloned().unwrap_or(Value::Null),
            "configuration_changed": changed,
            "error": error,
            "action": action,
        }));
    }

    for imp in sources::import_sources() {
        let key = imp.key();
        let history = histories.get(key);
        let error = history
            .and_then(|h| h.get("current_error"))
            .and_then(|v| v.as_str())
            .map(String::from);
        out.push(json!({
            "key": key,
            "label": imp.label(),
            "kind": "import",
            "enabled": true,
            "roots": [],
            "exists": true,
            "indexed": by_source.get(key).copied().unwrap_or(0),
            "health": if error.is_some() { "error" } else { "import" },
            "root_status": [],
            "history": history.cloned().unwrap_or(Value::Null),
            "configuration_changed": false,
            "error": error,
            "action": "Import a new export using Add. Imported sources are not watched and cannot be refreshed by a re-scan.",
        }));
    }
    Ok(out)
}

async fn api_status(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(status_payload(&state, None)?))
}

async fn api_sources(State(state): State<AppState>) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(build_sources_list(&state)?))
}

async fn api_health(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let index = state.ingest.semantic_status(true)?;
    let coordinator = status_payload(&state, Some(&index))?;
    let sources = build_sources_list(&state)?;
    Ok(Json(json!({
        "checked_at": Utc::now().to_rfc3339(),
        "coordinator": coordinator,
        "sources": sources,
        "index": index,
    })))
}

#[derive(Debug, Deserialize)]
struct ReindexParams {
    #[serde(default)]
    rebuild: bool,
    #[serde(default)]
    repair_semantic: bool,
}

async fn api_reindex(
    State(state): State<AppState>,
    Query(p): Query<ReindexParams>,
) -> ApiResult<Json<Value>> {
    let admission = state
        .background
        .request_reindex(p.rebuild, p.repair_semantic, true);
    let mut st = status_payload(&state, None)?;
    if let Some(obj) = st.as_object_mut() {
        obj.insert(
            "started".into(),
            Value::Bool(admission == AdmissionResult::Accepted),
        );
        obj.insert("admission".into(), Value::String(admission.as_str().into()));
    }
    Ok(Json(st))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/status", get(api_status))
        .route("/api/sources", get(api_sources))
        .route("/api/health", get(api_health))
        .route("/api/reindex", post(api_reindex))
}
