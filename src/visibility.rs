use std::collections::HashSet;

use anyhow::Result;
use rusqlite::Connection;

use crate::config::Config;
use crate::db::TempIdTable;

/// Known `(adapter_key, row_sources)` descriptors matching Python's `WATCHED_SOURCES`.
pub const WATCHED_ADAPTER_META: &[(&str, &[&str])] = &[
    ("vscode", &["vscode"]),
    ("copilot_cli", &["cli"]),
    ("copilot_memory", &["copilot_memory"]),
    ("cline", &["cline", "kilocode", "roo", "zoocode"]),
    ("cursor", &["cursor"]),
    ("claude_code", &["claude-code"]),
];

pub fn disabled_adapters(cfg: &Config) -> (Vec<String>, Vec<String>) {
    let mut adapters: Vec<String> = Vec::new();
    let mut legacy_sources: HashSet<String> = HashSet::new();

    for &(key, row_sources) in WATCHED_ADAPTER_META {
        let default = crate::config::SourceConfig::new(key);
        let resolved = cfg.resolve_source_config(default);
        if !resolved.enabled {
            adapters.push(key.to_string());
            for s in row_sources {
                legacy_sources.insert((*s).to_string());
            }
        }
    }
    adapters.sort();
    let mut legacy: Vec<String> = legacy_sources.into_iter().collect();
    legacy.sort();
    (adapters, legacy)
}

pub fn sql_where(cfg: &Config, alias: &str, only_hidden: bool) -> (String, Vec<String>) {
    let prefix = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    if only_hidden {
        return (format!("{prefix}hidden = 1"), Vec::new());
    }

    let mut clause = format!("{prefix}hidden = 0");
    let mut params: Vec<String> = Vec::new();
    let (disabled, legacy) = disabled_adapters(cfg);
    if !disabled.is_empty() {
        let placeholders = vec!["?"; disabled.len()].join(",");
        clause.push_str(&format!(
            " AND ({prefix}source_adapter IS NULL OR {prefix}source_adapter NOT IN ({placeholders}))"
        ));
        params.extend(disabled);
    }
    if !legacy.is_empty() {
        let placeholders = vec!["?"; legacy.len()].join(",");
        clause.push_str(&format!(
            " AND ({prefix}source_adapter IS NOT NULL OR {prefix}source NOT IN ({placeholders}))"
        ));
        params.extend(legacy);
    }
    (clause, params)
}

pub fn filter_visible<'a, I>(conn: &Connection, cfg: &Config, ids: I) -> Result<HashSet<String>>
where
    I: IntoIterator<Item = &'a str>,
{
    let unique: Vec<&'a str> = {
        let mut seen = HashSet::new();
        ids.into_iter().filter(|id| seen.insert(*id)).collect()
    };
    if unique.is_empty() {
        return Ok(HashSet::new());
    }
    let (clause, params) = sql_where(cfg, "s", false);
    let table = TempIdTable::text(conn, unique)?;
    let sql = format!(
        "SELECT s.id FROM sessions s JOIN {} scope ON scope.id = s.id WHERE {clause}",
        table.name
    );
    let mut stmt = conn.prepare(&sql)?;
    let param_refs: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let rows = stmt
        .query_map(param_refs.as_slice(), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}
