//! SQLite: opening, the protection triggers, the write helper, JSON helpers and the API error type.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, functions::FunctionFlags, params, types::ValueRef};
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::text;

pub type Db = Arc<Mutex<Connection>>;

const SCHEMA: &str = include_str!("../sql/schema.sql");
const DEMO: &str = include_str!("../sql/demo.sql");

/// Tables that are append-only (no UPDATE) on top of the no-DELETE rule that covers every table.
const APPEND_ONLY: &[&str] = &["memos", "change_log"];
/// Tables that are not business data and so are not written to change_log.
/// sessions: every sign-in is already a row there (who, when); its token hash must not be copied.
const NOT_LOGGED: &[&str] = &["change_log", "write_context", "sessions"];
/// Columns that are secret: their changes are logged, but never their values.
/// The WhatsApp card photo is personal data and a BLOB (JSON cannot hold it): it is not copied either.
const HIDDEN_COLUMNS: &[(&str, &str)] = &[("user_credentials", "password_hash"), ("whatsapp_messages", "photo")];
/// Tables whose definition in schema.sql may change in a way ALTER TABLE cannot make (a CHECK
/// list, for example). When an older database has another definition, the table is rebuilt
/// with the new one and every row is copied (see rebuild_changed_tables).
const REBUILT_TABLES: &[&str] = &["entries"];
/// Columns added to a table after it was first created: (table, column, definition).
/// `CREATE TABLE IF NOT EXISTS` in schema.sql never changes a table that already exists, so an
/// older database gets these here, before the schema runs (its indexes may use them). A new
/// database gets them from schema.sql. The definition must be valid for ALTER TABLE ADD COLUMN.
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("users", "email", "TEXT"),
    ("positions", "region_id", "INTEGER REFERENCES regions(id)"),
    ("transfer_requests", "to_region_id", "INTEGER REFERENCES regions(id)"),
];

pub fn open(path: &str, demo: bool) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
    conn.create_scalar_function(
        "normalize_ar",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|s| text::normalize(&s))),
    )?;
    add_missing_columns(&conn)?;
    rebuild_changed_tables(&conn)?;
    conn.execute_batch(SCHEMA)?;
    install_triggers(&conn)?;
    let empty: i64 = conn.query_row("SELECT count(*) = 0 FROM persons", [], |r| r.get(0))?;
    if demo && empty == 1 {
        conn.execute_batch(&format!(
            "BEGIN; UPDATE write_context SET source = 'seed' WHERE id = 1; {DEMO}
             UPDATE write_context SET actor_id = NULL, source = NULL WHERE id = 1; COMMIT;"
        ))?;
        println!("demo data loaded");
    }
    Ok(conn)
}

fn add_missing_columns(conn: &Connection) -> rusqlite::Result<()> {
    for (table, column, definition) in ADDED_COLUMNS {
        let exists: bool =
            conn.query_row("SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| r.get(0))?;
        if !exists {
            continue; // a new database: schema.sql creates the table with the column
        }
        let has: bool = conn.query_row(
            &format!("SELECT count(*) > 0 FROM pragma_table_info('{table}') WHERE name = ?1"),
            [column],
            |r| r.get(0),
        )?;
        if !has {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"))?;
        }
    }
    Ok(())
}

/// The `CREATE TABLE IF NOT EXISTS {table} (...)` statement of schema.sql, without its final ";"
/// (it ends with a line that is only ");").
fn schema_statement(table: &str) -> Option<&'static str> {
    let start = SCHEMA.find(&format!("CREATE TABLE IF NOT EXISTS {table} ("))?;
    let len = SCHEMA[start..].find("\n);")? + 2;
    Some(&SCHEMA[start..start + len])
}

/// A table definition without comments, quotes, "IF NOT EXISTS", a final ";" and spacing, to
/// compare the one stored in a database (SQLite keeps it without the ";") with schema.sql.
fn definition_shape(sql: &str) -> String {
    let no_comments: String = sql.lines().map(|l| l.split("--").next().unwrap_or("")).collect::<Vec<_>>().join(" ");
    let shape = no_comments.replace("IF NOT EXISTS", " ").replace('"', "").split_whitespace().collect::<Vec<_>>().join(" ");
    shape.trim_end_matches(';').trim_end().to_string()
}

/// The tables of REBUILT_TABLES whose stored definition differs from schema.sql (none in a new
/// database, where schema.sql creates them).
pub(crate) fn outdated_tables(conn: &Connection) -> rusqlite::Result<Vec<&'static str>> {
    let mut out = Vec::new();
    for table in REBUILT_TABLES {
        let Some(wanted) = schema_statement(table) else { continue };
        let stored: Option<String> = conn
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| r.get(0))
            .optional()?;
        if stored.is_some_and(|s| definition_shape(&s) != definition_shape(wanted)) {
            out.push(*table);
        }
    }
    Ok(out)
}

fn column_names(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?.query_map([], |r| r.get(0))?.collect()
}

/// Brings each table of REBUILT_TABLES to its schema.sql definition in an older database, with
/// SQLite's documented procedure: foreign keys off; in one transaction create the new table,
/// copy the rows (the columns both have), drop the old table, rename the new one, and check the
/// foreign keys. The old table's triggers go with it; install_triggers makes them again, and
/// schema.sql makes the indexes. The copy is not written to change_log: no data changes.
fn rebuild_changed_tables(conn: &Connection) -> rusqlite::Result<()> {
    for table in outdated_tables(conn)? {
        let Some(wanted) = schema_statement(table) else { continue };
        let temp = format!("{table}_rebuilt");
        let create = wanted.replacen(&format!("CREATE TABLE IF NOT EXISTS {table} ("), &format!("CREATE TABLE {temp} ("), 1);
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        let rebuilt = (|| -> rusqlite::Result<()> {
            conn.execute_batch("BEGIN;")?;
            conn.execute_batch(&create)?;
            let old = column_names(conn, table)?;
            let shared: Vec<String> = column_names(conn, &temp)?.into_iter().filter(|c| old.contains(c)).collect();
            let cols = shared.join(", ");
            conn.execute_batch(&format!(
                "INSERT INTO {temp} ({cols}) SELECT {cols} FROM {table};
                 DROP TABLE {table};
                 ALTER TABLE {temp} RENAME TO {table};"
            ))?;
            let broken: i64 = conn.query_row(&format!("SELECT count(*) FROM pragma_foreign_key_check('{table}')"), [], |r| r.get(0))?;
            if broken > 0 {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                    Some(format!("rebuilding {table}: {broken} rows point to missing rows")),
                ));
            }
            conn.execute_batch("COMMIT;")
        })();
        if rebuilt.is_err() {
            let _ = conn.execute_batch("ROLLBACK;");
        }
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        rebuilt?;
        println!("table {table} brought to the current definition");
    }
    Ok(())
}

/// (Re)creates the protection and logging triggers from the live table definitions, so a column
/// added later is logged without touching this code.
fn install_triggers(conn: &Connection) -> rusqlite::Result<()> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut sql = String::from("BEGIN;");
    for t in &tables {
        sql += &format!(
            "DROP TRIGGER IF EXISTS {t}_no_delete;
             CREATE TRIGGER {t}_no_delete BEFORE DELETE ON {t}
             BEGIN SELECT RAISE(ABORT, 'الحذف غير مسموح؛ استخدم الأرشفة بدلًا منه'); END;"
        );
        if APPEND_ONLY.contains(&t.as_str()) {
            sql += &format!(
                "DROP TRIGGER IF EXISTS {t}_no_update;
                 CREATE TRIGGER {t}_no_update BEFORE UPDATE ON {t}
                 BEGIN SELECT RAISE(ABORT, 'هذا السجل للإضافة فقط ولا يُعدَّل'); END;"
            );
        }
        if NOT_LOGGED.contains(&t.as_str()) {
            continue;
        }
        let cols: Vec<String> = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{t}')"))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
            .into_iter()
            .filter(|c| !HIDDEN_COLUMNS.contains(&(t.as_str(), c.as_str())))
            .collect();
        let obj = |alias: &str| {
            let pairs: Vec<String> = cols.iter().map(|c| format!("'{c}', {alias}.{c}")).collect();
            format!("json_object({})", pairs.join(", "))
        };
        let (old, new) = (obj("OLD"), obj("NEW"));
        let ctx = "(SELECT actor_id FROM write_context WHERE id = 1), \
                   COALESCE((SELECT source FROM write_context WHERE id = 1), 'external')";
        sql += &format!(
            "DROP TRIGGER IF EXISTS {t}_log_insert;
             CREATE TRIGGER {t}_log_insert AFTER INSERT ON {t} BEGIN
               INSERT INTO change_log (actor_id, source, table_name, row_id, action, before, after)
               VALUES ({ctx}, '{t}', NEW.id, 'insert', NULL, {new});
             END;
             DROP TRIGGER IF EXISTS {t}_log_update;
             CREATE TRIGGER {t}_log_update AFTER UPDATE ON {t} WHEN {old} IS NOT {new} BEGIN
               INSERT INTO change_log (actor_id, source, table_name, row_id, action, before, after)
               VALUES ({ctx}, '{t}', NEW.id, 'update', {old}, {new});
             END;"
        );
    }
    sql += "COMMIT;";
    conn.execute_batch(&sql)
}

pub fn lock(db: &Db) -> MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `f` in one transaction with the actor and source recorded for the change_log triggers.
/// An unknown or disabled user id is treated as "no actor".
pub fn write<T>(
    conn: &mut Connection,
    actor: Option<i64>,
    source: &str,
    f: impl FnOnce(&Transaction, Option<i64>) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let tx = conn.transaction()?;
    let actor = match actor {
        Some(id) => tx
            .query_row("SELECT id FROM users WHERE id = ?1 AND status = 'active'", [id], |r| r.get(0))
            .optional()?,
        None => None,
    };
    tx.execute("UPDATE write_context SET actor_id = ?1, source = ?2 WHERE id = 1", params![actor, source])?;
    let out = f(&tx, actor)?;
    tx.execute("UPDATE write_context SET actor_id = NULL, source = NULL WHERE id = 1", [])?;
    tx.commit()?;
    Ok(out)
}

/// Runs a query and returns each row as a JSON object keyed by column name.
pub fn rows_json(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(String::from).collect();
    let rows = stmt.query_map(params, |row| {
        let mut obj = Map::new();
        for (i, name) in names.iter().enumerate() {
            let v = match row.get_ref(i)? {
                ValueRef::Null | ValueRef::Blob(_) => Value::Null,
                ValueRef::Integer(x) => x.into(),
                ValueRef::Real(x) => x.into(),
                ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
            };
            obj.insert(name.clone(), v);
        }
        Ok(Value::Object(obj))
    })?;
    rows.collect()
}

/// First row of a query as JSON, or 404.
pub fn row_json(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Value, ApiError> {
    rows_json(conn, sql, params)?.into_iter().next().ok_or_else(not_found)
}

// ---- errors ------------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

pub fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

pub fn not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "السجل غير موجود".into())
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        match &e {
            // Trigger RAISE(ABORT) and CHECK/UNIQUE/FOREIGN KEY failures: the message is useful to the user.
            rusqlite::Error::SqliteFailure(f, msg) if f.code == ErrorCode::ConstraintViolation => {
                bad(msg.clone().unwrap_or_else(|| e.to_string()))
            }
            rusqlite::Error::QueryReturnedNoRows => not_found(),
            _ => {
                eprintln!("database error: {e}");
                ApiError(StatusCode::INTERNAL_SERVER_ERROR, "خطأ في قاعدة البيانات".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        open(":memory:", true).unwrap()
    }

    #[test]
    fn seeds_fifteen_sectors_and_other_title() {
        let c = mem();
        let n: i64 = c.query_row("SELECT count(*) FROM sectors", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 15);
        let other: i64 = c.query_row("SELECT count(*) FROM job_titles WHERE is_other = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(other, 1);
    }

    #[test]
    fn delete_fails_on_every_table() {
        let c = mem();
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(tables.len() >= 13);
        let mut checked = 0;
        for t in tables {
            // A row trigger only fires when there is a row, so only non-empty tables can prove it.
            let rows: i64 = c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap();
            if rows == 0 {
                continue;
            }
            let err = c.execute(&format!("DELETE FROM {t}"), []).unwrap_err();
            assert!(err.to_string().contains("الحذف غير مسموح"), "{t}: {err}");
            checked += 1;
        }
        assert!(checked >= 10, "only {checked} tables had rows");
    }

    #[test]
    fn memos_and_log_are_append_only() {
        let c = mem();
        assert!(c.execute("UPDATE memos SET body = 'x'", []).is_err());
        assert!(c.execute("UPDATE change_log SET source = 'x'", []).is_err());
    }

    #[test]
    fn writes_are_logged_with_actor_and_source() {
        let mut c = mem();
        let before: i64 = c.query_row("SELECT count(*) FROM change_log", [], |r| r.get(0)).unwrap();
        write(&mut c, Some(1), "grid", |tx, _| {
            tx.execute("UPDATE persons SET name_en = 'Changed' WHERE id = 1", [])?;
            tx.execute("UPDATE persons SET name_en = 'Changed' WHERE id = 1", [])?; // no-op: not logged
            Ok(())
        })
        .unwrap();
        let (n, actor, source, before_json, after_json): (i64, Option<i64>, String, String, String) = c
            .query_row(
                "SELECT (SELECT count(*) FROM change_log), actor_id, source, before, after FROM change_log ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(n, before + 1);
        assert_eq!(actor, Some(1));
        assert_eq!(source, "grid");
        assert!(before_json.contains("Ahmed Demo") && after_json.contains("Changed"));
        // Context is cleared after commit: a direct write is attributed to nobody.
        c.execute("UPDATE persons SET name_en = 'Direct' WHERE id = 1", []).unwrap();
        let (actor, source): (Option<i64>, String) = c
            .query_row("SELECT actor_id, source FROM change_log ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((actor, source.as_str()), (None, "external"));
    }

    #[test]
    fn one_open_position_per_person() {
        let c = mem();
        let err = c
            .execute("INSERT INTO positions (person_id, entity_id, job_title_id) SELECT 1, 2, id FROM job_titles LIMIT 1", [])
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "{err}");
    }
}
