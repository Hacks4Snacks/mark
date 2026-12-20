use std::collections::HashSet;

use chrono::{TimeZone, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::persist::{SessionInput, TurnInput};
use crate::sources::{
    ImportSource, derive_title, estimate_metrics, extract_code_blocks, extract_urls,
};

fn iso_from_val(val: Option<&Value>) -> Option<String> {
    let v = val?;
    let secs = v
        .as_f64()
        .or_else(|| v.as_i64().map(|i| i as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))?;
    let whole = secs.floor() as i64;
    let nanos = ((secs - secs.floor()) * 1e9) as u32;
    Utc.timestamp_opt(whole, nanos)
        .single()
        .map(|dt| dt.to_rfc3339())
}

fn load_convos(data: &[u8]) -> Option<Vec<Value>> {
    let val: Value = serde_json::from_slice(data).ok()?;
    match val {
        Value::Array(arr) => Some(arr),
        Value::Object(mut obj) => {
            if let Some(Value::Array(arr)) = obj.remove("conversations") {
                Some(arr)
            } else if obj.get("mapping").is_some_and(|m| m.is_object()) {
                Some(vec![Value::Object(obj)])
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_convo(val: &Value) -> bool {
    val.as_object()
        .and_then(|o| o.get("mapping"))
        .is_some_and(|m| m.is_object())
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => match obj.get("content_type").and_then(|v| v.as_str()) {
            Some("text") => obj
                .get("parts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| p.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default(),
            Some("code" | "execution_output") => obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            Some("multimodal_text") => obj
                .get("parts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            p.as_str()
                                .or_else(|| p.get("text").and_then(|t| t.as_str()))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn ordered_messages(convo: &Map<String, Value>) -> Vec<(String, String, Option<Value>)> {
    let Some(mapping) = convo.get("mapping").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut chain: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cur = convo
        .get("current_node")
        .and_then(|v| v.as_str())
        .map(String::from);
    while let Some(node_id) = cur {
        if !mapping.contains_key(&node_id) || !seen.insert(node_id.clone()) {
            break;
        }
        chain.push(node_id.clone());
        cur = mapping
            .get(&node_id)
            .and_then(|n| n.get("parent"))
            .and_then(|v| v.as_str())
            .map(String::from);
    }
    if chain.is_empty() {
        chain = mapping.keys().cloned().collect();
    } else {
        chain.reverse();
    }

    let mut msgs = Vec::new();
    for nid in chain {
        let Some(m) = mapping
            .get(&nid)
            .and_then(|n| n.get("message"))
            .and_then(|m| m.as_object())
        else {
            continue;
        };
        let role = m
            .get("author")
            .and_then(|a| a.get("role"))
            .and_then(|r| r.as_str());
        if !matches!(role, Some("user" | "assistant")) {
            continue;
        }
        if m.get("metadata")
            .and_then(|md| md.get("is_visually_hidden_from_conversation"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let text = content_text(m.get("content")).trim().to_string();
        if text.is_empty() {
            continue;
        }
        msgs.push((
            role.unwrap().to_string(),
            text,
            m.get("create_time").cloned(),
        ));
    }
    msgs
}

fn build_turns(msgs: Vec<(String, String, Option<Value>)>) -> Vec<TurnInput> {
    struct Pair {
        user: String,
        asst: String,
        ts: Option<Value>,
    }
    let mut paired: Vec<Pair> = Vec::new();
    let mut cur: Option<Pair> = None;
    for (role, text, ts) in msgs {
        if role == "user" {
            if let Some(p) = cur.take() {
                paired.push(p);
            }
            cur = Some(Pair {
                user: text,
                asst: String::new(),
                ts,
            });
        } else {
            let p = cur.get_or_insert(Pair {
                user: String::new(),
                asst: String::new(),
                ts,
            });
            if !p.asst.is_empty() {
                p.asst.push_str("\n\n");
            }
            p.asst.push_str(&text);
        }
    }
    if let Some(p) = cur {
        paired.push(p);
    }

    let mut turns = Vec::new();
    for p in paired {
        let user = p.user.trim().to_string();
        let asst = p.asst.trim().to_string();
        if user.is_empty() && asst.is_empty() {
            continue;
        }
        let code_blocks = extract_code_blocks(&asst);
        let urls = extract_urls(&format!("{user} {asst}"));
        turns.push(TurnInput {
            turn_index: turns.len() as i64,
            user_message: user,
            assistant_response: asst,
            thinking: String::new(),
            tools: Vec::new(),
            timestamp: iso_from_val(p.ts.as_ref()),
            files: Vec::new(),
            urls,
            code_blocks,
        });
    }
    turns
}

pub struct ChatGptSource;

impl ImportSource for ChatGptSource {
    fn key(&self) -> &'static str {
        "chatgpt"
    }

    fn label(&self) -> &'static str {
        "ChatGPT export"
    }

    fn detect(&self, _filename: &str, data: &[u8]) -> bool {
        let Some(convos) = load_convos(data) else {
            return false;
        };
        convos.iter().take(5).any(is_convo)
    }

    fn parse_export(&self, cfg: &Config, data: &[u8]) -> Vec<SessionInput> {
        let Some(convos) = load_convos(data) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for convo_val in convos {
            if !is_convo(&convo_val) {
                continue;
            }
            let obj = convo_val.as_object().unwrap();
            let turns = build_turns(ordered_messages(obj));
            if turns.is_empty() {
                continue;
            }
            let raw = serde_json::to_string(&convo_val).unwrap_or_default();
            let content_hash = hex::encode(Sha256::digest(raw.as_bytes()));
            let cid = obj
                .get("conversation_id")
                .or_else(|| obj.get("id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| content_hash[..16].to_string());
            let title_raw = obj
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| derive_title(&turns));
            let title: String = if title_raw.is_empty() {
                "ChatGPT conversation".into()
            } else {
                title_raw.chars().take(200).collect()
            };
            let stamps: Vec<String> = turns.iter().filter_map(|t| t.timestamp.clone()).collect();
            let created = iso_from_val(obj.get("create_time")).or_else(|| stamps.first().cloned());
            let updated = iso_from_val(obj.get("update_time"))
                .or_else(|| stamps.last().cloned())
                .or_else(|| created.clone());
            let metrics = estimate_metrics(cfg, &turns);
            out.push(SessionInput {
                id: format!("chatgpt-{cid}"),
                source: "chatgpt".into(),
                source_adapter: None,
                title,
                workspace_id: None,
                repository: None,
                repo_path: None,
                requester: None,
                responder: Some("ChatGPT".into()),
                created_at: created,
                updated_at: updated,
                source_path: None,
                content_hash,
                turns,
                metrics,
                extra_files: Vec::new(),
                attachments: Vec::new(),
            });
        }
        out
    }
}
