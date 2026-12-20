use anyhow::Result;
use serde_json::{Value, json};

use crate::config::Config;
use crate::db::Db;
use crate::visibility;

fn format_premium(val: f64) -> Value {
    let rounded = (val * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        json!(rounded.round() as i64)
    } else {
        json!(rounded)
    }
}

pub fn usage(cfg: &Config, db: &Db) -> Result<Value> {
    let (vclause, vparams) = visibility::sql_where(cfg, "", false);
    let conn = db.conn()?;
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

    let by_model: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT COALESCE(NULLIF(model,''),'(unknown)') model, COUNT(*) sessions, \
             COALESCE(SUM(est_cost_usd),0) cost, COALESCE(SUM(premium_requests),0) premium \
             FROM sessions WHERE {vclause} GROUP BY model ORDER BY cost DESC, sessions DESC LIMIT 12"
        ))?;
        stmt.query_map(refs.as_slice(), |r| {
            let c: f64 = r.get(2)?;
            let p: f64 = r.get(3)?;
            Ok(json!({
                "model": r.get::<_, String>(0)?,
                "sessions": r.get::<_, i64>(1)?,
                "cost": (c * 100.0).round() / 100.0,
                "premium": format_premium(p),
            }))
        })?
        .filter_map(Result::ok)
        .collect()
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

    Ok(json!({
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
