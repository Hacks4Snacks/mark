use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use serde::Deserialize;

const EMBEDDED_PRICING_JSON: &str = include_str!("../model_pricing.json");

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
pub struct PriceEntry {
    pub input: f64,
    pub output: f64,
    pub cached_input: f64,
    pub cache_write_5m: Option<f64>,
    pub cache_write_1h: Option<f64>,
}

impl PriceEntry {
    pub fn cache_write_5m_rate(&self) -> f64 {
        self.cache_write_5m.unwrap_or(self.input * 1.25)
    }

    pub fn cache_write_1h_rate(&self) -> f64 {
        self.cache_write_1h.unwrap_or(self.input * 2.0)
    }
}

#[derive(Debug, Deserialize)]
struct RegistryFile {
    models: HashMap<String, ModelRecord>,
}

#[derive(Debug, Deserialize)]
struct ModelRecord {
    pricing: PriceEntry,
    #[serde(default)]
    aliases: Vec<String>,
}

pub fn normalise_model_name(name: &str) -> String {
    name.to_lowercase().replace(['.', '_'], "-")
}

type PriceTable = Arc<HashMap<String, PriceEntry>>;

static BUILTIN_PRICING: LazyLock<PriceTable> = LazyLock::new(|| {
    let reg: RegistryFile =
        serde_json::from_str(EMBEDDED_PRICING_JSON).expect("embedded model_pricing.json is valid");
    reg.models
        .into_iter()
        .flat_map(|(name, record)| {
            std::iter::once(name)
                .chain(record.aliases)
                .map(move |key| (normalise_model_name(&key), record.pricing))
        })
        .collect::<HashMap<_, _>>()
        .into()
});

type PricingCacheEntry = (String, SystemTime, PriceTable);
static CUSTOM_PRICING_CACHE: LazyLock<Mutex<Option<PricingCacheEntry>>> =
    LazyLock::new(|| Mutex::new(None));

fn parse_custom_pricing_file(path: &Path) -> Option<PriceTable> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: HashMap<String, Vec<f64>> = serde_json::from_str(&raw).ok()?;
    let mut table = HashMap::with_capacity(parsed.len());
    for (name, values) in parsed {
        if name.trim().is_empty()
            || name
                .replace('_', "-")
                .trim_matches(['-', '.', ' '])
                .is_empty()
        {
            return None;
        }
        let norm = normalise_model_name(&name);
        if table.contains_key(&norm) {
            return None;
        }
        if !(3..=5).contains(&values.len()) {
            return None;
        }
        if values.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return None;
        }
        table.insert(
            norm,
            PriceEntry {
                input: values[0],
                output: values[1],
                cached_input: values[2],
                cache_write_5m: values.get(3).copied(),
                cache_write_1h: values.get(4).copied(),
            },
        );
    }
    Some(Arc::new(table))
}

fn load_effective_pricing(pricing_file: Option<&Path>) -> PriceTable {
    if let Some(path) = pricing_file {
        if let Ok(meta) = std::fs::metadata(path) {
            if let Ok(mtime) = meta.modified() {
                let key = path.to_string_lossy().into_owned();
                if let Ok(guard) = CUSTOM_PRICING_CACHE.lock()
                    && let Some((cached_path, cached_mtime, cached_map)) = guard.as_ref()
                    && cached_path == &key
                    && *cached_mtime == mtime
                {
                    return cached_map.clone();
                }
                if let Some(table) = parse_custom_pricing_file(path) {
                    if let Ok(mut guard) = CUSTOM_PRICING_CACHE.lock() {
                        *guard = Some((key, mtime, table.clone()));
                    }
                    return table;
                } else {
                    tracing::warn!(
                        "MARK_PRICING_FILE {} ignored (invalid JSON or values); using built-in prices",
                        path.display()
                    );
                }
            }
        } else {
            tracing::warn!(
                "MARK_PRICING_FILE {} not found; using built-in prices",
                path.display()
            );
        }
    }
    BUILTIN_PRICING.clone()
}

pub fn price_entry_for(model: Option<&str>, pricing_file: Option<&Path>) -> PriceEntry {
    let table = load_effective_pricing(pricing_file);
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        let key = normalise_model_name(m);
        if let Some(entry) = table.get(&key) {
            return *entry;
        }
        let best = table
            .iter()
            .filter(|(name, _)| name.as_str() != "-default" && key.contains(name.as_str()))
            .max_by_key(|(name, _)| name.len());
        if let Some((matched_name, matched_price)) = best {
            if key.contains("mini")
                && !matched_name.contains("mini")
                && let Some(mini) = table.get(&format!("{matched_name}-mini"))
            {
                return *mini;
            }
            return *matched_price;
        }
    }
    table.get("-default").copied().unwrap_or(PriceEntry {
        input: 3.0,
        output: 15.0,
        cached_input: 0.30,
        cache_write_5m: None,
        cache_write_1h: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn compute_cost(
    model: Option<&str>,
    pricing_file: Option<&Path>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read: i64,
    cache_write: i64,
    input_includes_cache: bool,
    cache_write_1h: i64,
    round_result: bool,
) -> f64 {
    let entry = price_entry_for(model, pricing_file);
    let fresh_input = if input_includes_cache {
        (input_tokens - cache_read - cache_write - cache_write_1h).max(0)
    } else {
        input_tokens.max(0)
    };
    let cost = (fresh_input as f64 * entry.input
        + cache_read.max(0) as f64 * entry.cached_input
        + cache_write.max(0) as f64 * entry.cache_write_5m_rate()
        + cache_write_1h.max(0) as f64 * entry.cache_write_1h_rate()
        + output_tokens.max(0) as f64 * entry.output)
        / 1_000_000.0;
    if round_result {
        (cost * 10_000.0).round() / 10_000.0
    } else {
        cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_builtin_pricing_and_matches_normalised_names() {
        let entry = price_entry_for(Some("claude-opus-5.5"), None);
        assert_eq!(entry.input, 4.0);
        assert_eq!(entry.output, 20.0);
        assert_eq!(entry.cached_input, 0.2);

        let fallback = price_entry_for(Some("completely-unknown-model"), None);
        assert!(fallback.input > 0.0);
    }

    #[test]
    fn aliases_respect_specific_models_and_custom_tables() {
        for (alias, canonical) in [
            ("openai/GPT_5.6", "gpt-5.6-sol"),
            ("gpt-daybreak-red-latest", "gpt-5.6-cyber"),
            ("Composer 2.5 (Fast)", "composer-2.5-fast"),
            ("grok-build-latest", "grok-4.5"),
        ] {
            assert_eq!(
                price_entry_for(Some(alias), None),
                price_entry_for(Some(canonical), None)
            );
        }
        assert_eq!(
            compute_cost(Some("gpt-5.6"), None, 100_000, 0, 0, 0, true, 0, true),
            0.5
        );
        assert_eq!(price_entry_for(Some("gpt-5.6-luna"), None).input, 0.2);
        assert_eq!(
            price_entry_for(Some("unknown-id"), None),
            price_entry_for(None, None)
        );

        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("pricing.json");
        std::fs::write(&custom, r#"{"gpt-5.6":[7,9,1],"_default":[2,3,1]}"#).unwrap();
        assert_eq!(price_entry_for(Some("GPT_5_6"), Some(&custom)).input, 7.0);
        assert_eq!(
            price_entry_for(Some("grok-build-latest"), Some(&custom)).input,
            2.0
        );
    }

    #[test]
    fn computes_cache_aware_cost() {
        let cost = compute_cost(
            Some("claude-opus-5-5"),
            None,
            1_000_000,
            100_000,
            800_000,
            0,
            true,
            0,
            true,
        );
        // fresh = 200k @ 4.0 = 0.80, cache_read = 800k @ 0.2 = 0.16, out = 100k @ 20.0 = 2.00 => 2.96
        assert!((cost - 2.96).abs() < 1e-6, "got {cost}");
    }
}
