use std::sync::LazyLock;

use chrono::{TimeZone, Utc};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::persist::{SessionInput, TurnInput};
use crate::sources::{
    ImportSource, dedup_strings, derive_title, estimate_metrics, extract_code_blocks, extract_urls,
    parse_iso,
};

static CONVO_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/c/([0-9a-fA-F][0-9a-fA-F-]{15,})").unwrap());

fn speaker_role(label: &str) -> Option<&'static str> {
    match label.trim().to_lowercase().as_str() {
        "human" | "user" | "you" => Some("user"),
        "grok" | "assistant" => Some("assistant"),
        _ => None,
    }
}

fn iso_from_val(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        return parse_iso(Some(s)).map(|dt| dt.to_rfc3339());
    }
    if let Some(n) = v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)) {
        let secs = if n >= 1e11 { n / 1000.0 } else { n };
        let whole = secs.floor() as i64;
        let nanos = ((secs - secs.floor()) * 1e9) as u32;
        return Utc
            .timestamp_opt(whole, nanos)
            .single()
            .map(|dt| dt.to_rfc3339());
    }
    None
}

fn matches_enhanced_v2(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    let platform = obj
        .get("platform")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if platform != "grok" {
        return false;
    }
    obj.get("conversation")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| {
            arr.iter().any(|m| {
                m.as_object()
                    .is_some_and(|o| o.contains_key("speaker") && o.contains_key("content"))
            })
        })
}

struct GrokMsg {
    role: &'static str,
    text: String,
    mode: String,
    ts: Option<Value>,
}

fn parse_v2_session(cfg: &Config, obj: &Map<String, Value>) -> Option<SessionInput> {
    let mut messages: Vec<GrokMsg> = Vec::new();
    for m in obj.get("conversation").and_then(|v| v.as_array())? {
        let Some(mo) = m.as_object() else {
            continue;
        };
        let Some(role) = mo
            .get("speaker")
            .and_then(|v| v.as_str())
            .and_then(speaker_role)
        else {
            continue;
        };
        let text = mo
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let mode = mo
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        messages.push(GrokMsg {
            role,
            text,
            mode,
            ts: mo.get("timestamp").cloned(),
        });
    }
    if messages.is_empty() {
        return None;
    }

    // Hash normalized messages
    let hash_payload: Vec<Value> = messages
        .iter()
        .map(|m| {
            serde_json::json!({
                "mode": m.mode,
                "role": m.role,
                "text": m.text,
                "ts": m.ts,
            })
        })
        .collect();
    let content_hash = hex::encode(Sha256::digest(
        serde_json::to_string(&hash_payload)
            .unwrap_or_default()
            .as_bytes(),
    ));

    struct Pair {
        user: String,
        asst: String,
        modes: Vec<String>,
        ts: Option<Value>,
    }
    let mut paired: Vec<Pair> = Vec::new();
    let mut cur: Option<Pair> = None;
    for m in messages {
        if m.role == "user" {
            if let Some(p) = cur.take() {
                paired.push(p);
            }
            cur = Some(Pair {
                user: m.text,
                asst: String::new(),
                modes: if m.mode.is_empty() {
                    vec![]
                } else {
                    vec![m.mode]
                },
                ts: m.ts,
            });
        } else {
            let p = cur.get_or_insert(Pair {
                user: String::new(),
                asst: String::new(),
                modes: Vec::new(),
                ts: m.ts,
            });
            if !p.asst.is_empty() {
                p.asst.push_str("\n\n");
            }
            p.asst.push_str(&m.text);
            if !m.mode.is_empty() {
                p.modes.push(m.mode);
            }
        }
    }
    if let Some(p) = cur {
        paired.push(p);
    }

    let mut turns: Vec<TurnInput> = Vec::new();
    for p in paired {
        let user = p.user.trim().to_string();
        let asst = p.asst.trim().to_string();
        if user.is_empty() && asst.is_empty() {
            continue;
        }
        let code_blocks = extract_code_blocks(&asst);
        let urls = extract_urls(&format!("{user} {asst}"));
        let modes = dedup_strings(
            p.modes
                .into_iter()
                .filter(|m| !m.eq_ignore_ascii_case("standard"))
                .collect(),
        );
        let thinking = if modes.is_empty() {
            String::new()
        } else {
            format!("Mode: {}", modes.join(", "))
        };
        turns.push(TurnInput {
            turn_index: turns.len() as i64,
            user_message: user,
            assistant_response: asst,
            thinking,
            tools: Vec::new(),
            timestamp: iso_from_val(p.ts.as_ref()),
            files: Vec::new(),
            urls,
            code_blocks,
        });
    }
    if turns.is_empty() {
        return None;
    }

    let url = obj.get("url").and_then(|v| v.as_str()).map(String::from);
    let cid = url
        .as_deref()
        .and_then(|u| CONVO_URL_RE.captures(u))
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| content_hash[..16].to_string());
    let stamps: Vec<String> = turns.iter().filter_map(|t| t.timestamp.clone()).collect();
    let created = iso_from_val(obj.get("exportDate")).or_else(|| stamps.first().cloned());
    let updated = stamps.last().cloned().or_else(|| created.clone());
    let title: String = {
        let d = derive_title(&turns);
        let t = if d.is_empty() {
            "Grok conversation".into()
        } else {
            d
        };
        t.chars().take(200).collect()
    };
    let metrics = estimate_metrics(cfg, &turns);

    Some(SessionInput {
        id: format!("grok-{cid}"),
        source: "grok".into(),
        source_adapter: None,
        title,
        workspace_id: None,
        repository: None,
        repo_path: None,
        requester: None,
        responder: Some("Grok".into()),
        created_at: created,
        updated_at: updated,
        source_path: url,
        content_hash,
        turns,
        metrics,
        extra_files: Vec::new(),
        attachments: Vec::new(),
    })
}

pub struct GrokSource;

impl ImportSource for GrokSource {
    fn key(&self) -> &'static str {
        "grok"
    }

    fn label(&self) -> &'static str {
        "Grok export"
    }

    fn detect(&self, _filename: &str, data: &[u8]) -> bool {
        serde_json::from_slice::<Value>(data)
            .ok()
            .is_some_and(|v| matches_enhanced_v2(&v))
    }

    fn parse_export(&self, cfg: &Config, data: &[u8]) -> Vec<SessionInput> {
        let Ok(val) = serde_json::from_slice::<Value>(data) else {
            return Vec::new();
        };
        if !matches_enhanced_v2(&val) {
            return Vec::new();
        }
        parse_v2_session(cfg, val.as_object().unwrap())
            .into_iter()
            .collect()
    }
}
