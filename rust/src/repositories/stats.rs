use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::{Db, get_meta_conn};
use crate::visibility;

pub fn source_counts(db: &Db) -> Result<HashMap<String, i64>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare("SELECT source, COUNT(*) FROM sessions GROUP BY source")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn source_adapter_counts(db: &Db) -> Result<HashMap<String, i64>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT source_adapter, COUNT(*) FROM sessions WHERE source_adapter IS NOT NULL GROUP BY source_adapter",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn legacy_source_counts(db: &Db) -> Result<HashMap<String, i64>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT source, COUNT(*) FROM sessions WHERE source_adapter IS NULL GROUP BY source",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn overview(cfg: &Config, db: &Db) -> Result<Value> {
    let (vclause, vparams) = visibility::sql_where(cfg, "", false);
    let visible_subq = format!("(SELECT id FROM sessions WHERE {vclause})");
    let conn = db.conn()?;
    let refs: Vec<&dyn rusqlite::ToSql> =
        vparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

    let by_source: serde_json::Map<String, Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT source, COUNT(*) FROM sessions WHERE {vclause} GROUP BY source"
        ))?;
        stmt.query_map(refs.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, json!(r.get::<_, i64>(1)?)))
        })?
        .filter_map(Result::ok)
        .collect()
    };
    let visible: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM sessions WHERE {vclause}"),
        refs.as_slice(),
        |r| r.get(0),
    )?;
    let turns: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM turns WHERE session_id IN {visible_subq}"),
        refs.as_slice(),
        |r| r.get(0),
    )?;
    let files: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(DISTINCT file_path) FROM session_files WHERE session_id IN {visible_subq}"
        ),
        refs.as_slice(),
        |r| r.get(0),
    )?;
    let tags: i64 = conn.query_row(
        &format!("SELECT COUNT(DISTINCT tag) FROM tags WHERE session_id IN {visible_subq}"),
        refs.as_slice(),
        |r| r.get(0),
    )?;
    let (cost, premium, duration): (f64, f64, f64) = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(est_cost_usd),0), COALESCE(SUM(premium_requests),0), \
             COALESCE(SUM(duration_seconds),0) FROM sessions WHERE {vclause}"
        ),
        refs.as_slice(),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (date_min, date_max): (Option<String>, Option<String>) = conn.query_row(
        &format!(
            "SELECT MIN(COALESCE(created_at, updated_at)), MAX(COALESCE(updated_at, created_at)) \
             FROM sessions WHERE {vclause}"
        ),
        refs.as_slice(),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let embed_model = get_meta_conn(&conn, "embed_model")?;
    let last_ingest = get_meta_conn(&conn, "last_ingest")?;

    let premium_rounded = (premium * 100.0).round() / 100.0;
    let premium_val = if (premium_rounded - premium_rounded.round()).abs() < 1e-6 {
        json!(premium_rounded.round() as i64)
    } else {
        json!(premium_rounded)
    };

    Ok(json!({
        "sessions": visible,
        "by_source": by_source,
        "turns": turns,
        "files": files,
        "tags": tags,
        "total_cost_usd": (cost * 100.0).round() / 100.0,
        "premium_requests": premium_val,
        "total_duration_seconds": duration,
        "date_min": date_min,
        "date_max": date_max,
        "embed_model": embed_model,
        "last_ingest": last_ingest,
    }))
}
