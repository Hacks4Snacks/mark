use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::config::MAX_TAG_CHARS;
use crate::persist::TurnInput;

static FENCE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```.*?```").unwrap());
static INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`[^`]*`").unwrap());
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\([^)]+\)").unwrap());
static MD_SYNTAX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[#>*_~|]+").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z][A-Za-z0-9+.#_-]{1,}").unwrap());
static TOPIC_ORPHAN_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)</?[A-Za-z][A-Za-z0-9_-]*(?:context|info|instructions|memory|tools|attachments?)\b[^>]*>",
    )
    .unwrap()
});
static TOPIC_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?|file)://[^\s<>'"]+"#).unwrap());
static TOPIC_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:^|[\s(\[{"',;:])(?:~?/|[A-Za-z]:[\\/])[^\s<>'"]+"#).unwrap());
static TOPIC_RELATIVE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:\.\.?|[A-Za-z0-9_.-]+)[\\/])+[A-Za-z0-9_.-]+\.(?:css|db|go|html|ini|java|js|json|jsx|log|md|py|rs|sh|sql|swift|toml|ts|tsx|txt|xml|yaml|yml)\b",
    )
    .unwrap()
});
static DOTTED_TECH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,30}\.(?:io|js|net)$").unwrap());
static ENVIRONMENT_TERM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:dev|stg|stage|prod|test|qa)\d+(?:-\d+)?$").unwrap());
static CLOSING_SENTENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:no problem(?: at all)?|you(?:'re| are) welcome|happy to help|glad (?:i|we) could help|let me know if (?:you )?(?:need|want)|feel free to (?:ask|reach out))\b",
    )
    .unwrap()
});

static TOPIC_FILE_SUFFIXES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "css", "db", "go", "html", "ini", "java", "js", "json", "jsx", "log", "md", "py", "rs",
        "sh", "sql", "swift", "toml", "ts", "tsx", "txt", "xml", "yaml", "yml",
    ]
    .into_iter()
    .collect()
});

static TOPIC_HOST_SUFFIXES: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ["com", "dev", "io", "net", "org"].into_iter().collect());

static SHORT_TOPIC_TERMS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    ["ai", "ca", "db", "ip", "os", "ui", "vm"]
        .into_iter()
        .collect()
});

static STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the",
        "a",
        "an",
        "and",
        "or",
        "but",
        "if",
        "then",
        "this",
        "that",
        "these",
        "those",
        "is",
        "are",
        "was",
        "were",
        "be",
        "been",
        "being",
        "to",
        "of",
        "in",
        "on",
        "for",
        "with",
        "as",
        "at",
        "by",
        "it",
        "its",
        "i",
        "you",
        "we",
        "they",
        "can",
        "will",
        "would",
        "should",
        "could",
        "do",
        "does",
        "did",
        "not",
        "no",
        "from",
        "so",
        "my",
        "your",
        "me",
        "he",
        "she",
        "them",
        "there",
        "here",
        "what",
        "which",
        "who",
        "when",
        "where",
        "how",
        "why",
        "all",
        "any",
        "some",
        "more",
        "most",
        "other",
        "into",
        "than",
        "too",
        "very",
        "just",
        "also",
        "use",
        "using",
        "used",
        "want",
        "need",
        "like",
        "get",
        "got",
        "make",
        "made",
        "let",
        "please",
        "okay",
        "ok",
        "yes",
        "thanks",
        "thank",
        "now",
        "out",
        "up",
        "about",
        "have",
        "has",
        "had",
        "may",
        "might",
        "must",
        "one",
        "two",
        "see",
        "add",
        "added",
        "session",
        "sessions",
        "file",
        "files",
        "path",
        "paths",
        "filepath",
        "directory",
        "directories",
        "task",
        "tasks",
        "work",
        "output",
        "result",
        "results",
        "continue",
        "prior",
        "specified",
        "based",
        "step",
        "steps",
        "following",
        "current",
        "given",
        "above",
        "below",
        "via",
        "hack",
        "http",
        "https",
        "users",
        "www",
        "command",
        "concept",
        "design",
        "env",
        "however",
        "include",
        "including",
        "involving",
        "poc",
        "supporting",
        "working",
    ]
    .into_iter()
    .collect()
});

static CONTEXT_TAG_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<([A-Za-z][A-Za-z0-9_-]*(?:context|info|instructions|memory|tools|attachments?))\b[^>]*>",
    )
    .unwrap()
});

fn strip_context_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let Some(m) = CONTEXT_TAG_OPEN_RE.captures(rest) else {
            out.push_str(rest);
            break;
        };
        let full = m.get(0).unwrap();
        let tag = m.get(1).unwrap().as_str();
        out.push_str(&rest[..full.start()]);
        let after_open = cursor + full.end();
        let close_needle = format!("</{}>", tag.to_lowercase());
        let remaining_lower = text[after_open..].to_lowercase();
        if let Some(pos) = remaining_lower.find(&close_needle) {
            out.push(' ');
            cursor = after_open + pos + close_needle.len();
        } else {
            out.push_str(full.as_str());
            cursor = after_open;
        }
    }
    out
}

pub fn plaintext(markdown: &str) -> String {
    if markdown.is_empty() {
        return String::new();
    }
    let s = FENCE_RE.replace_all(markdown, " ");
    let s = INLINE_CODE_RE.replace_all(&s, " ");
    let s = MD_LINK_RE.replace_all(&s, "$1");
    let s = MD_SYNTAX_RE.replace_all(&s, " ");
    WS_RE.replace_all(&s, " ").trim().to_string()
}

pub fn topic_plaintext(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let s = strip_context_blocks(text);
    let s = TOPIC_ORPHAN_CONTEXT_RE.replace_all(&s, " ");
    let s = TOPIC_URL_RE.replace_all(&s, " ");
    let s = TOPIC_PATH_RE.replace_all(&s, " ");
    let s = TOPIC_RELATIVE_PATH_RE.replace_all(&s, " ");
    plaintext(&s)
}

fn clip_words(text: &str, cap: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= cap {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(cap).collect();
    if let Some((before, _)) = prefix.rsplit_once(' ') {
        let cleaned = before.trim_end_matches([' ', ',', '.', ';', ':', '-']);
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    prefix.trim_end().to_string()
}

fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if matches!(chars[i], '.' | '!' | '?')
            && i + 1 < chars.len()
            && chars[i + 1].is_whitespace()
        {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j].is_ascii_uppercase() || chars[j].is_ascii_digit()) {
                let seg: String = chars[start..=i].iter().collect();
                let s = seg.trim().to_string();
                let len = s.chars().count();
                if (25..=320).contains(&len) {
                    out.push(s);
                }
                start = j;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    if start < chars.len() {
        let seg: String = chars[start..].iter().collect();
        let s = seg.trim().to_string();
        let len = s.chars().count();
        if (25..=320).contains(&len) {
            out.push(s);
        }
    }
    out
}

fn topic_term_is_noise(term: &str, occurrences: usize) -> bool {
    if occurrences >= 2 && DOTTED_TECH_RE.is_match(term) {
        return false;
    }
    for token in term.split_whitespace() {
        let lowered = token.to_lowercase();
        let lowered = lowered.trim_matches(['.', '-', '_', '#']);
        if lowered.is_empty() {
            return true;
        }
        if ENVIRONMENT_TERM_RE.is_match(lowered) {
            return true;
        }
        if let Some((_, suffix)) = lowered.rsplit_once('.')
            && (TOPIC_FILE_SUFFIXES.contains(suffix) || TOPIC_HOST_SUFFIXES.contains(suffix))
        {
            return true;
        }
    }
    false
}

fn topic_words(text: &str) -> Vec<String> {
    let lower = topic_plaintext(text).to_lowercase();
    WORD_RE
        .find_iter(&lower)
        .filter_map(|m| {
            let w = m.as_str().trim_matches(['.', '-', '_', '#', '+']);
            if w.is_empty()
                || STOP_WORDS.contains(w)
                || (w.len() <= 2 && !SHORT_TOPIC_TERMS.contains(w))
                || w.len() > MAX_TAG_CHARS
                || w.replace('.', "").chars().all(|c| c.is_ascii_digit())
            {
                None
            } else {
                Some(w.to_string())
            }
        })
        .collect()
}

fn topic_segments(title: &str, turns: &[TurnInput]) -> Vec<(String, f64)> {
    let mut parts = Vec::new();
    let title_text = topic_plaintext(title);
    if !title_text.is_empty() {
        parts.push((title_text, 3.0));
    }
    for turn in turns {
        let user = clip_words(&topic_plaintext(&turn.user_message), 1600);
        let asst = clip_words(&topic_plaintext(&turn.assistant_response), 1000);
        if !user.is_empty() {
            parts.push((user, 2.0));
        }
        if !asst.is_empty() {
            parts.push((asst, 1.0));
        }
    }
    parts
}

fn candidate_segments(segments: &[(String, f64)], max_candidates: usize) -> Vec<(String, f64)> {
    let mut unigrams: HashMap<String, f64> = HashMap::new();
    let mut bigrams: HashMap<String, f64> = HashMap::new();
    let mut occurrences: HashMap<String, usize> = HashMap::new();

    for (text, weight) in segments {
        let words = topic_words(text);
        let mut word_counts: HashMap<&str, usize> = HashMap::new();
        for w in &words {
            *word_counts.entry(w.as_str()).or_insert(0) += 1;
        }
        for (word, count) in word_counts {
            *unigrams.entry(word.to_string()).or_insert(0.0) += (count as f64) * weight;
            *occurrences.entry(word.to_string()).or_insert(0) += count;
        }
        let mut phrase_counts: HashMap<String, usize> = HashMap::new();
        for pair in words.windows(2) {
            *phrase_counts
                .entry(format!("{} {}", pair[0], pair[1]))
                .or_insert(0) += 1;
        }
        for (phrase, count) in phrase_counts {
            *bigrams.entry(phrase.clone()).or_insert(0.0) += (count as f64) * weight;
            *occurrences.entry(phrase).or_insert(0) += count;
        }
    }

    let mut raw: Vec<(String, f64)> = Vec::new();
    for (w, score) in unigrams {
        let occ = *occurrences.get(&w).unwrap_or(&0);
        if !topic_term_is_noise(&w, occ) {
            raw.push((w, score));
        }
    }
    for (bg, score) in bigrams {
        let occ = *occurrences.get(&bg).unwrap_or(&0);
        if occ >= 2 && !topic_term_is_noise(&bg, occ) {
            raw.push((bg, score * 2.5));
        }
    }
    if raw.is_empty() {
        return Vec::new();
    }
    raw.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    raw.truncate(max_candidates);
    let max_score = raw[0].1.max(1e-9);
    raw.into_iter().map(|(t, s)| (t, s / max_score)).collect()
}

fn select_keywords(candidates: Vec<(String, f64)>, top_k: usize) -> Vec<(String, f64)> {
    let mut selected: Vec<(String, f64)> = Vec::new();
    for (term, score) in candidates {
        if selected
            .iter()
            .any(|(s, _)| term.contains(s.as_str()) || s.contains(term.as_str()))
        {
            continue;
        }
        selected.push((term, (score * 1000.0).round() / 1000.0));
        if selected.len() >= top_k {
            break;
        }
    }
    selected
}

fn summarize_fast(turns: &[TurnInput]) -> String {
    let mut lead = String::new();
    for t in turns {
        if !t.user_message.is_empty() {
            let cand = topic_plaintext(&t.user_message);
            if !cand.is_empty() {
                lead = cand;
                break;
            }
        }
    }
    if let Some((first, _)) = lead.split_once(". ") {
        lead = first.to_string();
    }
    lead = clip_words(&lead, 160);

    let mut body = String::new();
    for t in turns.iter().rev() {
        let plain = topic_plaintext(&t.assistant_response);
        if plain.chars().count() > 40 {
            let sents = sentences(&plain);
            let pool = if sents.is_empty() { vec![plain] } else { sents };
            let substantive: Vec<String> = pool
                .into_iter()
                .filter(|s| !CLOSING_SENTENCE_RE.is_match(s))
                .collect();
            if substantive.is_empty() {
                continue;
            }
            body = substantive
                .into_iter()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            break;
        }
    }

    let summary = if !lead.is_empty() && !body.is_empty() && !body.starts_with(&lead) {
        format!("{lead} {body}")
    } else if !body.is_empty() {
        body
    } else {
        lead
    };

    if summary.chars().count() > 380 {
        format!("{}...", clip_words(&summary, 377))
    } else {
        summary
    }
}

pub fn enrich_session(title: &str, turns: &[TurnInput]) -> (String, Vec<(String, f64)>) {
    let summary = summarize_fast(turns);
    let segments = topic_segments(title, turns);
    let tags = select_keywords(candidate_segments(&segments, 30), 6);
    (summary, tags)
}

pub fn enrich_text(title: &str, text: &str) -> (String, Vec<(String, f64)>) {
    let turn = TurnInput {
        turn_index: 0,
        user_message: title.to_string(),
        assistant_response: text.to_string(),
        thinking: String::new(),
        tools: Vec::new(),
        timestamp: None,
        files: Vec::new(),
        urls: Vec::new(),
        code_blocks: Vec::new(),
    };
    let summary = summarize_fast(&[turn]);
    let combined = format!("{title}\n{}", plaintext(text));
    let tags = select_keywords(candidate_segments(&[(combined, 1.0)], 30), 6);
    (summary, tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriches_session_with_summary_and_topics() {
        let turns = vec![TurnInput {
            turn_index: 0,
            user_message: "How do I fix Kubernetes RBAC forbidden errors in AKS?".into(),
            assistant_response: "Check the ClusterRoleBinding and verify the Kubernetes service account permissions for the namespace.".into(),
            thinking: String::new(),
            tools: vec![],
            timestamp: None,
            files: vec![],
            urls: vec![],
            code_blocks: vec![],
        }];
        let (summary, tags) = enrich_session("Kubernetes RBAC fix", &turns);
        assert!(!summary.is_empty());
        assert!(
            tags.iter()
                .any(|(t, _)| t.contains("kubernetes") || t.contains("rbac"))
        );
    }
}
