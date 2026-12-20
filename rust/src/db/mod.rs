pub mod migrations;
pub mod schema;

use std::path::{Path, PathBuf};

use anyhow::Result;
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::config::Config;

pub type DbConn = PooledConnection<SqliteConnectionManager>;

#[derive(Clone)]
pub struct Db {
    pool: Pool<SqliteConnectionManager>,
    path: PathBuf,
}

impl Db {
    pub fn open(cfg: &Config) -> Result<Self> {
        cfg.ensure_dirs()?;
        let manager = SqliteConnectionManager::file(&cfg.db_path).with_init(|conn| {
            conn.execute_batch(
                "PRAGMA busy_timeout=5000;
                 PRAGMA foreign_keys=ON;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA temp_store=MEMORY;",
            )
        });
        let pool = Pool::builder().max_size(16).build(manager)?;
        let db = Self {
            pool,
            path: cfg.db_path.clone(),
        };
        db.init(cfg)?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conn(&self) -> Result<DbConn> {
        Ok(self.pool.get()?)
    }

    pub fn init(&self, cfg: &Config) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        conn.execute_batch(schema::SCHEMA)?;
        migrations::apply_all(&conn, cfg)?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn()?;
        get_meta_conn(&conn, key)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn()?;
        set_meta_conn(&conn, key, value)
    }

    pub fn vacuum(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
        Ok(())
    }
}

pub fn get_meta_conn(conn: &Connection, key: &str) -> Result<Option<String>> {
    let val = conn
        .query_row("SELECT value FROM meta WHERE key = ?", params![key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    Ok(val)
}

pub fn set_meta_conn(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// RAII guard for a connection-local temporary ID table.
pub struct TempIdTable<'a> {
    conn: &'a Connection,
    pub name: String,
}

impl<'a> TempIdTable<'a> {
    pub fn text<I, S>(conn: &'a Connection, ids: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let name = format!("_mark_ids_{}", Uuid::new_v4().simple());
        conn.execute(
            &format!("CREATE TEMP TABLE {name}(id TEXT PRIMARY KEY) WITHOUT ROWID"),
            [],
        )?;
        {
            let mut stmt = conn.prepare(&format!("INSERT OR IGNORE INTO {name}(id) VALUES (?)"))?;
            for id in ids {
                stmt.execute(params![id.as_ref()])?;
            }
        }
        Ok(Self { conn, name })
    }

    pub fn integers<I>(conn: &'a Connection, ids: I) -> Result<Self>
    where
        I: IntoIterator<Item = i64>,
    {
        let name = format!("_mark_ids_{}", Uuid::new_v4().simple());
        conn.execute(
            &format!("CREATE TEMP TABLE {name}(id INTEGER PRIMARY KEY) WITHOUT ROWID"),
            [],
        )?;
        {
            let mut stmt = conn.prepare(&format!("INSERT OR IGNORE INTO {name}(id) VALUES (?)"))?;
            for id in ids {
                stmt.execute(params![id])?;
            }
        }
        Ok(Self { conn, name })
    }
}

impl Drop for TempIdTable<'_> {
    fn drop(&mut self) {
        let _ = self
            .conn
            .execute(&format!("DROP TABLE IF EXISTS {}", self.name), []);
    }
}

/// RAII guard for `(session_id, turn_index)` pairs.
pub struct TempTurnTable<'a> {
    conn: &'a Connection,
    pub name: String,
}

impl<'a> TempTurnTable<'a> {
    pub fn create<I>(conn: &'a Connection, keys: I) -> Result<Self>
    where
        I: IntoIterator<Item = (String, i64)>,
    {
        let name = format!("_mark_turns_{}", Uuid::new_v4().simple());
        conn.execute(
            &format!(
                "CREATE TEMP TABLE {name}(\
                    session_id TEXT NOT NULL, \
                    turn_index INTEGER NOT NULL, \
                    PRIMARY KEY(session_id, turn_index)\
                 ) WITHOUT ROWID"
            ),
            [],
        )?;
        {
            let mut stmt = conn.prepare(&format!(
                "INSERT OR IGNORE INTO {name}(session_id, turn_index) VALUES (?, ?)"
            ))?;
            for (sid, ti) in keys {
                stmt.execute(params![sid, ti])?;
            }
        }
        Ok(Self { conn, name })
    }
}

impl Drop for TempTurnTable<'_> {
    fn drop(&mut self) {
        let _ = self
            .conn
            .execute(&format!("DROP TABLE IF EXISTS {}", self.name), []);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn initializes_schema_and_temp_tables() {
        let dir = tempdir().unwrap();
        let cfg = Config::for_data_dir(dir.path());
        let db = Db::open(&cfg).unwrap();
        db.set_meta("hello", "world").unwrap();
        assert_eq!(db.get_meta("hello").unwrap().as_deref(), Some("world"));

        let conn = db.conn().unwrap();
        let tbl = TempIdTable::text(&conn, ["a", "b", "a"]).unwrap();
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {}", tbl.name), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }
}
