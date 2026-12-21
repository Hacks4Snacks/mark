use std::io::{BufRead, Write};
use std::sync::{Arc, LazyLock};

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::Db;
use crate::embeddings::EmbeddingEngine;
use crate::exporting;
use crate::ingest::IngestService;
use crate::search::{SearchService, SessionScope};

static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());

fn unescape_html(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
}

fn clean_snippet(text: &str) -> String {
    unescape_html(&TAG_RE.replace_all(text, ""))
        .trim()
        .to_string()
}

fn format_hit(s: &Value) -> String {
    let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let title = s
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
        .unwrap_or("Untitled");
    let mut facts: Vec<String> = Vec::new();
    if let Some(src) = s
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        facts.push(src.to_string());
    }
    if let Some(repo) = s
        .get("repository")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        facts.push(repo.to_string());
    }
    if let Some(when) = s
        .get("updated_at")
        .filter(|v| !v.is_null())
        .or_else(|| s.get("created_at"))
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        facts.push(when.chars().take(10).collect());
    }
    if let Some(score) = s.get("score").and_then(|v| v.as_f64()) {
        facts.push(format!("relative rank {score}"));
    }
    if let Some(similarity) = s.get("semantic_similarity").and_then(|v| v.as_f64()) {
        facts.push(format!("cosine similarity {similarity:.3}"));
    }
    let mut out = format!("- [{id}] {title}");
    if !facts.is_empty() {
        out.push_str(&format!("  · {}", facts.join(" · ")));
    }
    if let Some(snip) = s.get("snippet").and_then(|v| v.as_str()) {
        let cleaned = clean_snippet(snip);
        if !cleaned.is_empty() {
            out.push_str(&format!("\n  {cleaned}"));
        }
    }
    out
}

pub struct McpServer {
    search: Arc<SearchService>,
}

impl McpServer {
    pub fn new(cfg: Config) -> Result<Self> {
        cfg.validate()?;
        let db = Db::open(&cfg)?;
        let embeddings = Arc::new(EmbeddingEngine::new(cfg.clone()));
        let ingest = Arc::new(IngestService::new(
            cfg.clone(),
            db.clone(),
            Arc::clone(&embeddings),
        ));
        ingest.ensure_index_ready(None);
        let search = Arc::new(SearchService::new(cfg, db, embeddings, ingest));
        Ok(Self { search })
    }

    pub fn from_search(search: Arc<SearchService>) -> Self {
        Self { search }
    }

    pub fn search_history(
        &self,
        query: &str,
        mode: &str,
        limit: usize,
        source: Option<String>,
        repo: Option<String>,
    ) -> Result<String> {
        let lim = limit.clamp(1, 25);
        let effective_mode = if matches!(mode, "hybrid" | "semantic" | "keyword") {
            mode
        } else {
            "hybrid"
        };
        let scope = SessionScope {
            repo: repo.filter(|s| !s.is_empty()),
            source: source.filter(|s| !s.is_empty()),
            ..Default::default()
        };
        let results = self
            .search
            .search(query, effective_mode, &scope, "relevance", lim)?;
        if results.is_empty() {
            return Ok(format!("No conversations found for: {query:?}"));
        }
        let body = results
            .iter()
            .map(format_hit)
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(format!(
            "{} conversation(s) matching {query:?}:\n\n{body}",
            results.len()
        ))
    }

    pub fn get_session(&self, session_id: &str) -> Result<String> {
        let Some(session) = self.search.get_session(session_id, 0, None, None, None)? else {
            return Ok(format!("No conversation found with id: {session_id}"));
        };
        Ok(exporting::session_to_markdown(&session))
    }

    pub fn list_recent(
        &self,
        limit: usize,
        source: Option<String>,
        repo: Option<String>,
    ) -> Result<String> {
        let lim = limit.clamp(1, 50);
        let scope = SessionScope {
            repo: repo.filter(|s| !s.is_empty()),
            source: source.filter(|s| !s.is_empty()),
            ..Default::default()
        };
        let results = self.search.browse(&scope, "recent", lim)?;
        if results.is_empty() {
            return Ok("No conversations indexed yet.".into());
        }
        Ok(results
            .iter()
            .map(format_hit)
            .collect::<Vec<_>>()
            .join("\n"))
    }

    pub fn handle_request(&self, req: &Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params");

        // Notifications (no id) require no response.
        if id.is_none() && method.starts_with("notifications/") {
            return None;
        }
        let req_id = id.unwrap_or(Value::Null);

        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05"),
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "mark",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": [
                    {
                        "name": "search_history",
                        "description": "Search your past AI coding conversations by meaning or keyword.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "string", "description": "What to look for (natural language or keywords)." },
                                "mode": { "type": "string", "enum": ["hybrid", "semantic", "keyword"], "default": "hybrid" },
                                "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 8 },
                                "source": { "type": "string", "description": "Optional source filter (vscode, cli, cline, cursor, claude-code, chatgpt, grok)." },
                                "repo": { "type": "string", "description": "Optional repository name filter." }
                            },
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "get_session",
                        "description": "Retrieve a full past conversation as Markdown, given its id.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "session_id": { "type": "string", "description": "Session id from search_history or list_recent." }
                            },
                            "required": ["session_id"]
                        }
                    },
                    {
                        "name": "list_recent",
                        "description": "List your most recent conversations, optionally filtered by source/repo.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 },
                                "source": { "type": "string" },
                                "repo": { "type": "string" }
                            }
                        }
                    }
                ]
            })),
            "tools/call" => {
                let name = params
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let args = params
                    .and_then(|p| p.get("arguments"))
                    .and_then(|v| v.as_object());
                let text_res = match name {
                    "search_history" => {
                        let query = args
                            .and_then(|a| a.get("query"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let mode = args
                            .and_then(|a| a.get("mode"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("hybrid");
                        let limit = args
                            .and_then(|a| a.get("limit"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(8) as usize;
                        let source = args
                            .and_then(|a| a.get("source"))
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        let repo = args
                            .and_then(|a| a.get("repo"))
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        self.search_history(query, mode, limit, source, repo)
                    }
                    "get_session" => {
                        let sid = args
                            .and_then(|a| a.get("session_id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        self.get_session(sid)
                    }
                    "list_recent" => {
                        let limit = args
                            .and_then(|a| a.get("limit"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(10) as usize;
                        let source = args
                            .and_then(|a| a.get("source"))
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        let repo = args
                            .and_then(|a| a.get("repo"))
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        self.list_recent(limit, source, repo)
                    }
                    other => Err(anyhow::anyhow!("unknown tool: {other}")),
                };
                match text_res {
                    Ok(text) => Ok(json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false,
                    })),
                    Err(e) => Ok(json!({
                        "content": [{ "type": "text", "text": e.to_string() }],
                        "isError": true,
                    })),
                }
            }
            _ => Err(anyhow::anyhow!("method not found: {method}")),
        };

        Some(match result {
            Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": e.to_string() }
            }),
        })
    }

    pub fn serve_stdio(&self) -> Result<()> {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        for line in stdin.lock().lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(resp) = self.handle_request(&req) {
                writeln!(out, "{resp}")?;
                out.flush()?;
            }
        }
        Ok(())
    }
}
