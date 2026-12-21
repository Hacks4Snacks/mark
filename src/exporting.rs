use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

static SLUG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());

pub fn session_to_markdown(s: &Value) -> String {
    let title = s
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
        .unwrap_or("Untitled conversation");
    let mut out: Vec<String> = vec![format!("# {title}\n")];
    if let Some(summary) = s
        .get("summary")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        out.push(format!("> {summary}\n"));
    }

    let mut meta: Vec<String> = Vec::new();
    if let Some(src) = s
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        meta.push(format!("- **Source:** {src}"));
    }
    if let Some(repo) = s
        .get("repository")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        meta.push(format!("- **Repository:** {repo}"));
    }
    if let Some(model) = s
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        meta.push(format!("- **Model:** {model}"));
    }
    if let Some(when) = s
        .get("updated_at")
        .or_else(|| s.get("created_at"))
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        meta.push(format!("- **Date:** {when}"));
    }
    if let Some(tc) = s
        .get("turn_count")
        .and_then(|v| v.as_i64())
        .filter(|&n| n > 0)
    {
        meta.push(format!("- **Turns:** {tc}"));
    }
    if let Some(cost) = s.get("est_cost_usd").and_then(|v| v.as_f64()) {
        meta.push(format!("- **Est. cost:** ~${cost:.2}"));
    }
    if !meta.is_empty() {
        out.push(format!("{}\n", meta.join("\n")));
    }
    out.push("---\n".into());

    if let Some(turns) = s
        .get("turns")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
    {
        for t in turns {
            let ti = t.get("turn_index").and_then(|v| v.as_i64()).unwrap_or(0);
            out.push(format!("## Turn {}\n", ti + 1));
            if let Some(um) = t
                .get("user_message")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
            {
                out.push("**You:**\n".into());
                out.push(format!("{}\n", um.trim()));
            }
            if let Some(th) = t
                .get("thinking")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
            {
                out.push("**Reasoning:**\n".into());
                out.push(format!("> {}\n", th.trim().replace('\n', "\n> ")));
            }
            if let Some(ar) = t
                .get("assistant_response")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
            {
                let tools: Vec<String> = match t.get("tools") {
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect(),
                    Some(Value::String(raw)) => {
                        serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
                    }
                    _ => Vec::new(),
                };
                out.push("**Assistant:**\n".into());
                if !tools.is_empty() {
                    out.push(format!("_tools: {}_\n", tools.join(", ")));
                }
                out.push(format!("{}\n", ar.trim()));
            }
            out.push("---\n".into());
        }
    } else if let Some(content) = s
        .get("document")
        .and_then(|d| d.get("content"))
        .and_then(|v| v.as_str())
        .filter(|x| !x.is_empty())
    {
        out.push(format!("{}\n", content.trim()));
    }

    format!("{}\n", out.join("\n").trim_end())
}

pub fn slug(text: &str, fallback: &str) -> String {
    let lower = text.to_lowercase();
    let replaced = SLUG_RE.replace_all(&lower, "-");
    let trimmed = replaced.trim_matches('-');
    let capped: String = trimmed.chars().take(60).collect();
    if capped.is_empty() {
        fallback.to_string()
    } else {
        capped
    }
}
