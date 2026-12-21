use anyhow::Result;
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::Db;
use crate::search::row_to_json_map;
use crate::visibility;

fn format_premium(val: f64) -> Value {
    let rounded = (val * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        json!(rounded.round() as i64)
    } else {
        json!(rounded)
    }
}

fn usage_parts(scope: &str) -> String {
    format!(
        "WITH parts AS (
            SELECT s.id, s.source,
                   CASE WHEN u.session_id IS NOT NULL THEN u.model
                        WHEN lower(trim(s.model)) NOT IN ('', 'auto', 'default', 'unknown', '(unknown)', '<synthetic>')
                        THEN trim(s.model) END model,
                   COALESCE(u.requested_only, 0) requested,
                   COALESCE(u.input_tokens, s.input_tokens, 0) input_tokens,
                   COALESCE(u.output_tokens, s.output_tokens, 0) output_tokens,
                   COALESCE(u.input_estimated, s.tokens_estimated, 0) input_estimated,
                   COALESCE(u.output_estimated, s.tokens_estimated, 0) output_estimated,
                   COALESCE(u.cost_usd, s.est_cost_usd, 0) cost,
                   COALESCE(u.cost_reported, 0) reported,
                   CASE WHEN u.session_id IS NULL THEN s.premium_requests ELSE u.premium_requests END premium
            FROM (SELECT * FROM sessions WHERE {scope} AND source NOT IN ('upload','copilot_memory')) s
            LEFT JOIN session_usage u ON u.session_id = s.id
        )"
    )
}

pub fn session_breakdown(db: &Db, session_id: &str) -> Result<Vec<Value>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT model, requested_only, SUM(input_tokens) input_tokens, SUM(output_tokens) output_tokens,
                SUM(input_tokens * input_estimated + output_tokens * output_estimated) estimated_tokens,
                ROUND(SUM(cost_usd),4) cost, ROUND(SUM(cost_usd * cost_reported),4) reported_cost
         FROM session_usage WHERE session_id = ? GROUP BY model, requested_only
         ORDER BY SUM(cost_usd) DESC, model, requested_only",
    )?;
    let rows = stmt.query_map([session_id], |row| Ok(Value::Object(row_to_json_map(row)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn usage(cfg: &Config, db: &Db) -> Result<Value> {
    let (vclause, vparams) = visibility::sql_where(cfg, "", false);
    let mut connection = db.conn()?;
    let conn = connection.transaction()?;
    let refs: Vec<&dyn rusqlite::ToSql> =
        vparams.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

    let (sessions, cost, premium, inp, outp, duration, aiu): (i64, f64, f64, f64, f64, f64, f64) =
        conn.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(est_cost_usd),0), COALESCE(SUM(premium_requests),0), \
                 COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
                 COALESCE(SUM(duration_seconds),0), COALESCE(SUM(aiu),0) \
                 FROM sessions WHERE {vclause}"
            ),
            refs.as_slice(),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?;

    let by_day: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT substr(COALESCE(updated_at, created_at),1,10) day, COUNT(*) sessions, \
             COALESCE(SUM(est_cost_usd),0) cost, COALESCE(SUM(premium_requests),0) premium \
             FROM sessions WHERE COALESCE(updated_at, created_at) IS NOT NULL AND {vclause} \
             GROUP BY day ORDER BY day"
        ))?;
        stmt.query_map(refs.as_slice(), |r| {
            let c: f64 = r.get(2)?;
            let p: f64 = r.get(3)?;
            Ok(json!({
                "day": r.get::<_, String>(0)?,
                "sessions": r.get::<_, i64>(1)?,
                "cost": (c * 10_000.0).round() / 10_000.0,
                "premium": format_premium(p),
            }))
        })?
        .filter_map(Result::ok)
        .collect()
    };

    let parts = usage_parts(&vclause);
    let by_model: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "{parts}
             SELECT model, COUNT(DISTINCT id) sessions, ROUND(SUM(cost),2) cost,
                    COALESCE(SUM(premium),0) premium, SUM(input_tokens) input_tokens,
                    SUM(output_tokens) output_tokens, MIN(requested) requested_only,
                    COUNT(DISTINCT id) FILTER (WHERE requested) requested_sessions
             FROM parts WHERE model IS NOT NULL
             GROUP BY model ORDER BY SUM(cost) DESC, sessions DESC, model LIMIT 12"
        ))?;
        stmt.query_map(refs.as_slice(), |row| {
            let mut model = row_to_json_map(row)?;
            model.insert("premium".into(), format_premium(row.get("premium")?));
            model.insert(
                "requested_only".into(),
                json!(row.get::<_, bool>("requested_only")?),
            );
            Ok(Value::Object(model))
        })?
        .collect::<rusqlite::Result<_>>()?
    };

    let mut coverage = conn.query_row(
        &format!("{parts}, per_session AS (
            SELECT id, SUM(input_tokens * (1-input_estimated) + output_tokens * (1-output_estimated)) measured,
                   SUM(input_tokens * input_estimated + output_tokens * output_estimated) estimated,
                   MAX(model IS NULL) unattributed, SUM(CASE WHEN model IS NULL THEN cost ELSE 0 END) missing_cost,
                   MAX(requested) requested, SUM(cost * requested) requested_cost,
                   SUM(cost * reported) reported_cost, SUM(cost * (1-reported)) calculated_cost
            FROM parts GROUP BY id
        )
        SELECT COUNT(*) llm_sessions,
               COUNT(*) FILTER (WHERE measured > 0 AND estimated = 0) measured_sessions,
               COUNT(*) FILTER (WHERE estimated > 0 AND measured = 0) estimated_sessions,
               COUNT(*) FILTER (WHERE estimated > 0 AND measured > 0) mixed_sessions,
               COUNT(*) FILTER (WHERE estimated = 0 AND measured = 0) unmetered_sessions,
               COALESCE(SUM(measured),0) measured_tokens, COALESCE(SUM(estimated),0) estimated_tokens,
               COUNT(*) FILTER (WHERE unattributed) unattributed_sessions,
               ROUND(COALESCE(SUM(missing_cost),0),2) unattributed_cost,
               COUNT(*) FILTER (WHERE requested) requested_sessions,
               ROUND(COALESCE(SUM(requested_cost),0),2) requested_cost,
               ROUND(COALESCE(SUM(reported_cost),0),2) reported_cost,
               ROUND(COALESCE(SUM(calculated_cost),0),2) calculated_cost
        FROM per_session"),
        refs.as_slice(), row_to_json_map,
    )?;
    coverage.insert(
        "non_llm_records".into(),
        json!(sessions - coverage["llm_sessions"].as_i64().unwrap_or(0)),
    );
    let unattributed_by_source: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "{parts} SELECT source, COUNT(DISTINCT id) sessions, ROUND(SUM(cost),2) cost,
             SUM(input_tokens) input_tokens, SUM(output_tokens) output_tokens
             FROM parts WHERE model IS NULL GROUP BY source ORDER BY SUM(cost) DESC, source"
        ))?;
        stmt.query_map(refs.as_slice(), |row| {
            Ok(Value::Object(row_to_json_map(row)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };

    let by_repo: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT COALESCE(NULLIF(repository,''),'(none)') repository, COUNT(*) sessions, \
             COALESCE(SUM(est_cost_usd),0) cost FROM sessions WHERE {vclause} \
             GROUP BY repository ORDER BY cost DESC, sessions DESC LIMIT 12"
        ))?;
        stmt.query_map(refs.as_slice(), |r| {
            let c: f64 = r.get(2)?;
            Ok(json!({
                "repository": r.get::<_, String>(0)?,
                "sessions": r.get::<_, i64>(1)?,
                "cost": (c * 100.0).round() / 100.0,
            }))
        })?
        .filter_map(Result::ok)
        .collect()
    };

    let by_source: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT source, COUNT(*) sessions, COALESCE(SUM(est_cost_usd),0) cost, \
             COALESCE(SUM(premium_requests),0) premium, COALESCE(SUM(aiu),0) aiu, \
             COALESCE(SUM(input_tokens),0) input_tokens, COALESCE(SUM(output_tokens),0) output_tokens, \
             COALESCE(SUM(duration_seconds),0) duration FROM sessions WHERE {vclause} \
             GROUP BY source ORDER BY cost DESC"
        ))?;
        stmt.query_map(refs.as_slice(), |r| {
            let c: f64 = r.get(2)?;
            let p: f64 = r.get(3)?;
            let a: f64 = r.get(4)?;
            let it: f64 = r.get(5)?;
            let ot: f64 = r.get(6)?;
            Ok(json!({
                "source": r.get::<_, String>(0)?,
                "sessions": r.get::<_, i64>(1)?,
                "cost": (c * 100.0).round() / 100.0,
                "premium": format_premium(p),
                "aiu": (a * 100.0).round() / 100.0,
                "input_tokens": it as i64,
                "output_tokens": ot as i64,
                "duration": r.get::<_, f64>(7)?,
            }))
        })?
        .filter_map(Result::ok)
        .collect()
    };

    conn.commit()?;
    Ok(json!({
        "coverage": coverage,
        "unattributed_by_source": unattributed_by_source,
        "totals": {
            "sessions": sessions,
            "cost": (cost * 100.0).round() / 100.0,
            "premium": format_premium(premium),
            "input_tokens": inp as i64,
            "output_tokens": outp as i64,
            "duration": duration,
            "aiu": (aiu * 100.0).round() / 100.0,
        },
        "by_day": by_day,
        "by_model": by_model,
        "by_repo": by_repo,
        "by_source": by_source,
    }))
}
