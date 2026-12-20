use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::db::{Db, TempIdTable};
use crate::search::row_to_json_map;

pub fn list_rows(db: &Db) -> Result<Vec<Value>> {
    let conn = db.conn()?;
    let mut stmt =
        conn.prepare("SELECT * FROM collections ORDER BY pinned DESC, updated_at DESC")?;
    let rows = stmt
        .query_map([], |r| Ok(Value::Object(row_to_json_map(r)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn get_row(db: &Db, cid: &str) -> Result<Option<Value>> {
    let conn = db.conn()?;
    Ok(conn
        .query_row(
            "SELECT * FROM collections WHERE id = ?",
            params![cid],
            |r| Ok(Value::Object(row_to_json_map(r)?)),
        )
        .optional()?)
}

#[allow(clippy::too_many_arguments)]
pub fn insert(
    db: &Db,
    cid: &str,
    name: &str,
    description: Option<&str>,
    icon: Option<&str>,
    color: Option<&str>,
    rule_json: Option<&str>,
    pinned: i64,
    now: &str,
) -> Result<()> {
    let conn = db.conn()?;
    conn.execute(
        "INSERT INTO collections(id, name, description, icon, color, rule, pinned, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?)",
        params![cid, name, description, icon, color, rule_json, pinned, now, now],
    )?;
    Ok(())
}

pub fn update(
    db: &Db,
    cid: &str,
    fields: &[(String, rusqlite::types::Value)],
    now: &str,
) -> Result<bool> {
    if fields.is_empty() {
        return Ok(get_row(db, cid)?.is_some());
    }
    let mut sets: Vec<String> = Vec::with_capacity(fields.len() + 1);
    let mut params_vec: Vec<rusqlite::types::Value> = Vec::with_capacity(fields.len() + 2);
    for (k, v) in fields {
        if matches!(
            k.as_str(),
            "name" | "description" | "icon" | "color" | "rule" | "pinned"
        ) {
            sets.push(format!("{k} = ?"));
            params_vec.push(v.clone());
        }
    }
    if sets.is_empty() {
        return Ok(get_row(db, cid)?.is_some());
    }
    sets.push("updated_at = ?".into());
    params_vec.push(rusqlite::types::Value::Text(now.to_string()));
    params_vec.push(rusqlite::types::Value::Text(cid.to_string()));

    let conn = db.conn()?;
    let refs: Vec<&dyn rusqlite::ToSql> = params_vec
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let changed = conn.execute(
        &format!("UPDATE collections SET {} WHERE id = ?", sets.join(", ")),
        refs.as_slice(),
    )?;
    Ok(changed > 0)
}

pub fn delete(db: &Db, cid: &str) -> Result<bool> {
    let conn = db.conn()?;
    let changed = conn.execute("DELETE FROM collections WHERE id = ?", params![cid])?;
    Ok(changed > 0)
}

pub fn member_states(db: &Db, cid: &str) -> Result<Vec<(String, String)>> {
    let conn = db.conn()?;
    let mut stmt =
        conn.prepare("SELECT session_id, state FROM collection_members WHERE collection_id = ?")?;
    let rows = stmt
        .query_map(params![cid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn set_member(db: &Db, cid: &str, session_id: &str, state: &str, now: &str) -> Result<()> {
    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO collection_members(collection_id, session_id, state, added_at) \
         VALUES (?,?,?,?) ON CONFLICT(collection_id, session_id) \
         DO UPDATE SET state = excluded.state, added_at = excluded.added_at",
        params![cid, session_id, state, now],
    )?;
    tx.execute(
        "UPDATE collections SET updated_at = ? WHERE id = ?",
        params![now, cid],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn delete_member(db: &Db, cid: &str, session_id: &str, now: &str) -> Result<()> {
    let mut conn = db.conn()?;
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM collection_members WHERE collection_id = ? AND session_id = ?",
        params![cid, session_id],
    )?;
    tx.execute(
        "UPDATE collections SET updated_at = ? WHERE id = ?",
        params![now, cid],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn session_rows(
    db: &Db,
    ids: &[String],
    offset: usize,
    limit: Option<usize>,
    sort: &str,
) -> Result<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let order = match sort {
        "oldest" => {
            "COALESCE(s.updated_at, s.created_at) IS NULL, julianday(COALESCE(s.updated_at, s.created_at)) ASC, s.id"
        }
        "turns" => "s.turn_count DESC, s.id",
        "title" => "s.title COLLATE NOCASE ASC, s.id",
        _ => {
            "COALESCE(s.updated_at, s.created_at) IS NULL, julianday(COALESCE(s.updated_at, s.created_at)) DESC, s.id"
        }
    };
    let conn = db.conn()?;
    let tbl = TempIdTable::text(&conn, ids.iter().map(String::as_str))?;
    let mut sql = format!(
        "SELECT s.* FROM sessions s JOIN {} scope ON scope.id = s.id ORDER BY {order}",
        tbl.name
    );
    let rows: Vec<Value> = if let Some(lim) = limit {
        sql.push_str(" LIMIT ? OFFSET ?");
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(params![lim as i64, offset as i64], |r| {
            Ok(Value::Object(row_to_json_map(r)?))
        })?
        .filter_map(Result::ok)
        .collect()
    } else {
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map([], |r| Ok(Value::Object(row_to_json_map(r)?)))?
            .filter_map(Result::ok)
            .collect()
    };
    Ok(rows)
}

pub fn member_aggregates(db: &Db, ids: &[String]) -> Result<Value> {
    let conn = db.conn()?;
    let tbl = TempIdTable::text(&conn, ids.iter().map(String::as_str))?;
    let totals = conn.query_row(
        &format!(
            "SELECT COUNT(*) sessions, COALESCE(SUM(est_cost_usd),0) cost, \
             COALESCE(SUM(premium_requests),0) premium, \
             COALESCE(SUM(input_tokens),0) input_tokens, \
             COALESCE(SUM(output_tokens),0) output_tokens, \
             COALESCE(SUM(duration_seconds),0) duration, \
             MIN(COALESCE(created_at, updated_at)) date_min, \
             MAX(COALESCE(updated_at, created_at)) date_max \
             FROM sessions s JOIN {} scope ON scope.id = s.id",
            tbl.name
        ),
        [],
        |r| Ok(Value::Object(row_to_json_map(r)?)),
    )?;
    let files: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(DISTINCT sf.file_path) FROM session_files sf \
             JOIN {} scope ON scope.id = sf.session_id",
            tbl.name
        ),
        [],
        |r| r.get(0),
    )?;
    let by_source: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT s.source, COUNT(*) sessions FROM sessions s \
             JOIN {} scope ON scope.id = s.id GROUP BY s.source ORDER BY sessions DESC",
            tbl.name
        ))?;
        stmt.query_map([], |r| {
            Ok(json!({"source": r.get::<_, String>(0)?, "sessions": r.get::<_, i64>(1)?}))
        })?
        .filter_map(Result::ok)
        .collect()
    };
    let topics: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT t.tag, COUNT(*) n FROM tags t JOIN {} scope ON scope.id = t.session_id \
             GROUP BY t.tag ORDER BY n DESC, t.tag LIMIT 12",
            tbl.name
        ))?;
        stmt.query_map([], |r| {
            Ok(json!({"tag": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?}))
        })?
        .filter_map(Result::ok)
        .collect()
    };
    let by_day: Vec<Value> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT substr(COALESCE(s.updated_at, s.created_at),1,10) day, \
             COUNT(*) sessions, COALESCE(SUM(s.est_cost_usd),0) cost \
             FROM sessions s JOIN {} scope ON scope.id = s.id \
             WHERE COALESCE(s.updated_at, s.created_at) IS NOT NULL GROUP BY day ORDER BY day",
            tbl.name
        ))?;
        stmt.query_map([], |r| {
            let cost: f64 = r.get(2)?;
            Ok(json!({
                "day": r.get::<_, String>(0)?,
                "sessions": r.get::<_, i64>(1)?,
                "cost": (cost * 10_000.0).round() / 10_000.0,
            }))
        })?
        .filter_map(Result::ok)
        .collect()
    };

    let t = totals.as_object().unwrap();
    let cost = t.get("cost").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let premium = t.get("premium").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let premium_rounded = (premium * 100.0).round() / 100.0;
    let premium_val = if (premium_rounded - premium_rounded.round()).abs() < 1e-6 {
        json!(premium_rounded.round() as i64)
    } else {
        json!(premium_rounded)
    };
    Ok(json!({
        "totals": {
            "sessions": t.get("sessions").and_then(|v| v.as_i64()).unwrap_or(0),
            "cost": (cost * 100.0).round() / 100.0,
            "premium": premium_val,
            "input_tokens": t.get("input_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0) as i64,
            "output_tokens": t.get("output_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0) as i64,
            "duration": t.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
            "files": files,
        },
        "date_min": t.get("date_min").cloned().unwrap_or(Value::Null),
        "date_max": t.get("date_max").cloned().unwrap_or(Value::Null),
        "by_source": by_source,
        "topics": topics,
        "by_day": by_day,
    }))
}
