use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{LazyLock, Mutex};

use comrak::adapters::{SyntaxHighlightMeta, SyntaxHighlighterAdapter};
use comrak::options::Plugins;
use comrak::{Options, markdown_to_html_with_plugins};
use sha2::{Digest, Sha256};
use syntect::highlighting::ThemeSet;
use syntect::html::{ClassStyle, ClassedHTMLGenerator, css_for_theme_with_class_style};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

use crate::config::DEFAULT_MAX_HIGHLIGHT_CHARS;

const RENDER_CACHE_MAX_ENTRIES: usize = 4_096;
const RENDER_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const RENDER_CACHE_MAX_ITEM_BYTES: usize = 4 * 1024 * 1024;
const CLASS_STYLE: ClassStyle = ClassStyle::SpacedPrefixed { prefix: "hl-" };

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

struct RenderCache {
    map: HashMap<[u8; 32], String>,
    order: VecDeque<[u8; 32]>,
    total_bytes: usize,
}

impl RenderCache {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(256),
            order: VecDeque::with_capacity(256),
            total_bytes: 0,
        }
    }

    fn get(&self, key: &[u8; 32]) -> Option<String> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: [u8; 32], html: String) {
        let item_bytes = html.len();
        if item_bytes > RENDER_CACHE_MAX_ITEM_BYTES || self.map.contains_key(&key) {
            return;
        }
        while (self.map.len() >= RENDER_CACHE_MAX_ENTRIES
            || self.total_bytes + item_bytes > RENDER_CACHE_MAX_BYTES)
            && let Some(old) = self.order.pop_front()
        {
            if let Some(removed) = self.map.remove(&old) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
        self.total_bytes += item_bytes;
        self.order.push_back(key);
        self.map.insert(key, html);
    }
}

static RENDER_CACHE: LazyLock<Mutex<RenderCache>> =
    LazyLock::new(|| Mutex::new(RenderCache::new()));

pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

struct MarkHighlighter {
    /// Max byte length of a code block to syntax-highlight (`0` = unlimited).
    max_highlight_chars: usize,
}

impl SyntaxHighlighterAdapter for MarkHighlighter {
    fn write_highlighted(
        &self,
        output: &mut dyn fmt::Write,
        highlight: &SyntaxHighlightMeta<'_>,
    ) -> fmt::Result {
        let code = highlight.code;
        if self.max_highlight_chars > 0 && code.len() > self.max_highlight_chars {
            output.write_str(&html_escape(code))?;
            return Ok(());
        }
        let ss = &*SYNTAX_SET;
        let token = (!highlight.lang.is_empty())
            .then_some(highlight.lang)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|l| l.split_whitespace().next());
        let syntax = token
            .and_then(|l| {
                ss.find_syntax_by_token(l)
                    .or_else(|| ss.find_syntax_by_extension(l))
                    .or_else(|| match l.to_lowercase().as_str() {
                        "ts" | "tsx" | "typescript" => ss.find_syntax_by_extension("js"),
                        "shell" | "zsh" | "shellscript" | "console" | "shell-session" => {
                            ss.find_syntax_by_token("bash")
                        }
                        "yml" => ss.find_syntax_by_token("yaml"),
                        "dockerfile" => ss.find_syntax_by_token("sh"),
                        _ => None,
                    })
            })
            .or_else(|| ss.find_syntax_by_first_line(code));

        let Some(syntax) = syntax else {
            output.write_str(&html_escape(code))?;
            return Ok(());
        };
        let mut gen_html = ClassedHTMLGenerator::new_with_class_style(syntax, ss, CLASS_STYLE);
        for line in LinesWithEndings::from(code) {
            if gen_html
                .parse_html_for_line_which_includes_newline(line)
                .is_err()
            {
                output.write_str(&html_escape(code))?;
                return Ok(());
            }
        }
        output.write_str(&gen_html.finalize())
    }

    fn write_pre_tag<'s>(
        &self,
        output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        _attributes: BTreeMap<&str, Cow<'s, str>>,
    ) -> fmt::Result {
        output.write_str("<div class=\"hl\"><pre>")
    }

    fn write_code_tag<'s>(
        &self,
        output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        attributes: BTreeMap<&str, Cow<'s, str>>,
    ) -> fmt::Result {
        if let Some(cls) = attributes.get("class") {
            write!(output, "<code class=\"{}\">", html_escape(cls))
        } else {
            output.write_str("<code>")
        }
    }
}

pub fn render_markdown(text: &str) -> String {
    render_markdown_with_limit(text, DEFAULT_MAX_HIGHLIGHT_CHARS)
}

pub fn render_markdown_with_limit(text: &str, max_highlight_chars: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update((max_highlight_chars as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    let key: [u8; 32] = hasher.finalize().into();
    if let Ok(cache) = RENDER_CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit;
    }

    let mut options = Options::default();
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.autolink = false;
    options.render.r#unsafe = false;
    options.render.escape = false;

    let adapter = MarkHighlighter {
        max_highlight_chars,
    };
    let mut plugins = Plugins::default();
    plugins.render.codefence_syntax_highlighter = Some(&adapter);

    // Close the wrapper <div class="hl"> emitted in write_pre_tag cleanly.
    let raw = markdown_to_html_with_plugins(text, &options, &plugins);
    let html = raw.replace("</code></pre>", "</code></pre></div>");

    if let Ok(mut cache) = RENDER_CACHE.lock() {
        cache.insert(key, html.clone());
    }
    html
}

fn scope_css(raw_css: &str, scope_prefix: &str) -> String {
    let mut out = String::with_capacity(raw_css.len() * 2);
    for line in raw_css.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("/*") {
            continue;
        }
        // Drop theme background-color rules so styles.css var(--code-bg) owns background.
        if trimmed.contains("background-color:") {
            continue;
        }
        if let Some((selector_part, rest)) = trimmed.split_once('{') {
            let scoped_selectors: Vec<String> = selector_part
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s == ".code" {
                        scope_prefix.to_string()
                    } else {
                        format!("{scope_prefix} {s}")
                    }
                })
                .collect();
            if !scoped_selectors.is_empty() {
                out.push_str(&scoped_selectors.join(", "));
                out.push_str(" {");
                out.push_str(rest);
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

static PYGMENTS_CSS: LazyLock<String> = LazyLock::new(|| {
    let dark_theme = &THEME_SET.themes["base16-ocean.dark"];
    let light_theme = &THEME_SET.themes["InspiredGitHub"];
    let dark_raw = css_for_theme_with_class_style(dark_theme, CLASS_STYLE).unwrap_or_default();
    let light_raw = css_for_theme_with_class_style(light_theme, CLASS_STYLE).unwrap_or_default();
    format!(
        "{}\n{}",
        scope_css(&dark_raw, r#"[data-theme="dark"] .hl"#),
        scope_css(&light_raw, r#"[data-theme="light"] .hl"#),
    )
});

pub fn pygments_css() -> &'static str {
    &PYGMENTS_CSS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_gfm_tables_code_blocks_and_blocks_raw_html() {
        let md = "Hello **world**\n\n<script>alert(1)</script>\n\n```rust\nfn main() {}\n```\n";
        let html = render_markdown(md);
        assert!(html.contains("<strong>world</strong>"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("<div class=\"hl\"><pre>"));
        assert!(html.contains("</code></pre></div>"));
        assert!(pygments_css().contains(r#"[data-theme="dark"] .hl"#));
    }

    #[test]
    fn highlights_large_code_blocks_and_respects_zero_unlimited() {
        let big_code = "fn hello() -> usize { 42 }\n".repeat(300); // ~8,100 bytes (> legacy 4KB cap)
        let md = format!("```rust\n{big_code}```\n");
        let default_html = render_markdown(&md);
        assert!(default_html.contains("hl-"));

        let capped_html = render_markdown_with_limit(&md, 100);
        assert!(!capped_html.contains("class=\"hl-"));

        let unlimited_html = render_markdown_with_limit(&md, 0);
        assert!(unlimited_html.contains("hl-"));
    }
}
