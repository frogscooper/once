//! Native SQLite storage backend backed by bundled `rusqlite` with prepared
//! statement caching and per-thread connections.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyList, PyTuple};
use rusqlite::{Connection, Error as SqlError, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::json::parse_json_str;
use crate::time_fmt::{cutoff_iso, next_token, now_iso};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS effects (
    key TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    result TEXT,
    error TEXT,
    args_hash TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    expires_at TEXT,
    args TEXT
)
";

const EXPIRES_INDEX: &str = "CREATE INDEX IF NOT EXISTS effects_expires_at ON effects (expires_at) \
     WHERE expires_at IS NOT NULL";

const ADDED_COLUMNS: &[(&str, &str)] = &[("expires_at", "TEXT"), ("args", "TEXT")];

const SELECT_ONE_SQL: &str =
    "SELECT key, status, result, error, args_hash, created_at, updated_at, expires_at, args \
     FROM effects WHERE key = ?1";

const CLAIM_SQL: &str =
    "INSERT INTO effects (key, status, args_hash, created_at, updated_at, args) \
     VALUES (?1, 'pending', ?2, ?3, ?4, ?5) ON CONFLICT(key) DO NOTHING";

const FINISH_SQL: &str =
    "UPDATE effects SET status = ?1, result = ?2, error = ?3, updated_at = ?4, expires_at = ?5 \
     WHERE key = ?6 AND status = 'pending' AND updated_at = ?7";

const TAKE_SQL: &str =
    "UPDATE effects SET status = ?1, result = ?2, error = ?3, updated_at = ?4, expires_at = ?5 \
     WHERE key = ?6 AND status = ?7 AND updated_at = ?8";

const RENEW_SQL: &str =
    "UPDATE effects SET status = 'pending', result = NULL, error = NULL, args_hash = ?1, \
     args = ?2, created_at = ?3, updated_at = ?4, expires_at = NULL \
     WHERE key = ?5 AND status = ?6 AND updated_at = ?7";

const DELETE_SQL: &str = "DELETE FROM effects WHERE key = ?1";

const PURGE_EXPIRED_SQL: &str =
    "DELETE FROM effects WHERE status = 'done' AND expires_at IS NOT NULL AND expires_at <= ?1";

const PREFIX_SQL: &str =
    "SELECT key FROM effects WHERE substr(key, 1, ?1) = ?2 ORDER BY key LIMIT ?3";

struct PyStoreTypes {
    record_cls: Py<PyAny>,
    status_pending: Py<PyAny>,
    status_done: Py<PyAny>,
    status_failed: Py<PyAny>,
    status_unknown: Py<PyAny>,
    op_error_cls: Py<PyAny>,
}

static PY_TYPES: PyOnceLock<PyStoreTypes> = PyOnceLock::new();

fn py_types(py: Python<'_>) -> PyResult<&'static PyStoreTypes> {
    PY_TYPES.get_or_try_init(py, || {
        let store_mod = py.import("once.store")?;
        let record_cls = store_mod.getattr("Record")?.unbind();
        let status_cls = store_mod.getattr("Status")?;
        let status_pending = status_cls.getattr("PENDING")?.unbind();
        let status_done = status_cls.getattr("DONE")?.unbind();
        let status_failed = status_cls.getattr("FAILED")?.unbind();
        let status_unknown = status_cls.getattr("UNKNOWN")?.unbind();
        let sqlite3_mod = py.import("sqlite3")?;
        let op_error_cls = sqlite3_mod.getattr("OperationalError")?.unbind();
        Ok(PyStoreTypes {
            record_cls,
            status_pending,
            status_done,
            status_failed,
            status_unknown,
            op_error_cls,
        })
    })
}

fn sqlite_err_to_py(py: Python<'_>, err: SqlError) -> PyErr {
    let msg = err.to_string();
    if let Ok(types) = py_types(py) {
        let exc_type = types.op_error_cls.bind(py);
        if let Ok(inst) = exc_type.call1((msg.as_str(),)) {
            return PyErr::from_value(inst);
        }
    }
    PyRuntimeError::new_err(msg)
}

#[inline]
fn is_locked_error(err: &SqlError) -> bool {
    match err {
        SqlError::SqliteFailure(f, _) => {
            matches!(f.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        }
        _ => err.to_string().contains("locked"),
    }
}

pub struct RawRecord {
    pub key: String,
    pub status: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub args_hash: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: Option<String>,
    pub args: Option<String>,
}

impl RawRecord {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            key: row.get(0)?,
            status: row.get(1)?,
            result: row.get(2)?,
            error: row.get(3)?,
            args_hash: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
            expires_at: row.get(7)?,
            args: row.get(8)?,
        })
    }

    pub fn into_py(self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let types = py_types(py)?;
        let status_obj = match self.status.as_str() {
            "pending" => types.status_pending.bind(py),
            "done" => types.status_done.bind(py),
            "failed" => types.status_failed.bind(py),
            "unknown" => types.status_unknown.bind(py),
            other => {
                let store_mod = py.import("once.store")?;
                let status_cls = store_mod.getattr("Status")?;
                let s = status_cls.call1((other,))?;
                return Ok(types
                    .record_cls
                    .bind(py)
                    .call1((
                        self.key,
                        s,
                        self.result,
                        self.error,
                        self.args_hash,
                        self.created_at,
                        self.updated_at,
                        self.expires_at,
                        self.args,
                    ))?
                    .unbind());
            }
        };
        Ok(types
            .record_cls
            .bind(py)
            .call1((
                self.key,
                status_obj,
                self.result,
                self.error,
                self.args_hash,
                self.created_at,
                self.updated_at,
                self.expires_at,
                self.args,
            ))?
            .unbind())
    }
}

enum Pool {
    Memory(Mutex<Option<Connection>>),
    File(RwLock<HashMap<ThreadId, Arc<Mutex<Connection>>>>),
}

#[pyclass]
pub struct NativeSQLiteStore {
    path: String,
    busy_timeout: f64,
    is_memory: bool,
    pool: Pool,
    generation: AtomicU64,
}

impl NativeSQLiteStore {
    fn open_connection(&self) -> rusqlite::Result<Connection> {
        let conn = if self.is_memory {
            Connection::open_in_memory()?
        } else {
            Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        };
        let busy_ms = (self.busy_timeout * 1000.0) as i64;
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout={busy_ms};\
             PRAGMA synchronous=NORMAL;\
             PRAGMA temp_store=MEMORY;\
             PRAGMA cache_size=-16000;\
             PRAGMA mmap_size=67108864;"
        ))?;
        Ok(conn)
    }

    fn with_conn<T, F>(&self, f: F) -> rusqlite::Result<T>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T>,
    {
        match &self.pool {
            Pool::Memory(guard) => {
                let mut opt = guard.lock();
                if opt.is_none() {
                    *opt = Some(self.open_connection()?);
                }
                f(opt.as_ref().unwrap())
            }
            Pool::File(map) => {
                let tid = thread::current().id();
                if let Some(arc) = map.read().get(&tid).cloned() {
                    let conn = arc.lock();
                    return f(&conn);
                }
                let conn = self.open_connection()?;
                let arc = Arc::new(Mutex::new(conn));
                map.write().insert(tid, Arc::clone(&arc));
                let conn_guard = arc.lock();
                f(&conn_guard)
            }
        }
    }

    fn setup(&self) -> rusqlite::Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(self.busy_timeout.max(0.0));
        loop {
            let res = self.with_conn(|conn| {
                if !self.is_memory {
                    conn.pragma_update(None, "journal_mode", "WAL")?;
                }
                conn.execute_batch(SCHEMA)?;
                Self::migrate(conn)?;
                Ok(())
            });
            match res {
                Ok(()) => return Ok(()),
                Err(e) if is_locked_error(&e) && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn columns(conn: &Connection) -> rusqlite::Result<Vec<String>> {
        let mut stmt = conn.prepare("PRAGMA table_info(effects)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        rows.collect()
    }

    fn migrated(conn: &Connection) -> rusqlite::Result<bool> {
        let has_idx: Option<i32> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'effects_expires_at'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if has_idx.is_none() {
            return Ok(false);
        }
        let cols = Self::columns(conn)?;
        Ok(ADDED_COLUMNS
            .iter()
            .all(|(name, _)| cols.iter().any(|c| c == name)))
    }

    fn migrate(conn: &Connection) -> rusqlite::Result<()> {
        if Self::migrated(conn)? {
            return Ok(());
        }
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> rusqlite::Result<()> {
            let cols = Self::columns(conn)?;
            for &(name, kind) in ADDED_COLUMNS {
                if !cols.iter().any(|c| c == name) {
                    conn.execute(&format!("ALTER TABLE effects ADD COLUMN {name} {kind}"), [])?;
                }
            }
            conn.execute_batch(EXPIRES_INDEX)?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    #[inline]
    fn bump_gen(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }
}

#[pymethods]
impl NativeSQLiteStore {
    #[new]
    #[pyo3(signature = (path="once.db", busy_timeout=5.0))]
    fn new(py: Python<'_>, path: &str, busy_timeout: f64) -> PyResult<Self> {
        let is_memory = path == ":memory:";
        let pool = if is_memory {
            Pool::Memory(Mutex::new(None))
        } else {
            Pool::File(RwLock::new(HashMap::new()))
        };
        let store = Self {
            path: path.to_owned(),
            busy_timeout,
            is_memory,
            pool,
            generation: AtomicU64::new(0),
        };
        // Pre-warm Python types cache
        let _ = py_types(py)?;
        store.setup().map_err(|e| sqlite_err_to_py(py, e))?;
        Ok(store)
    }

    #[getter]
    fn path(&self) -> &str {
        &self.path
    }

    #[getter]
    fn busy_timeout(&self) -> f64 {
        self.busy_timeout
    }

    fn close(&self) {
        self.bump_gen();
        match &self.pool {
            Pool::Memory(guard) => {
                *guard.lock() = None;
            }
            Pool::File(map) => {
                map.write().clear();
            }
        }
    }

    #[pyo3(signature = (key, args_hash=None, args=None, now=None))]
    fn claim(
        &self,
        py: Python<'_>,
        key: &str,
        args_hash: Option<&str>,
        args: Option<&str>,
        now: Option<&str>,
    ) -> PyResult<Option<String>> {
        let ts = match now {
            Some(s) => s.to_owned(),
            None => now_iso(),
        };
        let inserted = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(CLAIM_SQL)?;
                    let n = stmt.execute(params![key, args_hash, &ts, &ts, args])?;
                    Ok(n == 1)
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if inserted {
            self.bump_gen();
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    fn get(&self, py: Python<'_>, key: &str) -> PyResult<Option<Py<PyAny>>> {
        let raw = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare_cached(SELECT_ONE_SQL)?;
                stmt.query_row(params![key], RawRecord::from_row).optional()
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        match raw {
            None => Ok(None),
            Some(r) => Ok(Some(r.into_py(py)?)),
        }
    }

    /// Fast single-call replay check for non-intent tools:
    /// Returns:
    /// - `(0, None)` if no row or row is not an unexpired DONE record
    /// - `(1, decoded_result)` if unexpired DONE and `args_hash` matches
    /// - `(2, stored_args_hash)` if unexpired DONE and `args_hash` mismatches (KeyConflict)
    fn try_replay_done<'py>(
        &self,
        py: Python<'py>,
        key: &str,
        expected_hash: &str,
    ) -> PyResult<Bound<'py, PyTuple>> {
        let row: Option<(String, Option<String>, Option<String>, Option<String>)> = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT status, result, args_hash, expires_at FROM effects WHERE key = ?1",
                )?;
                stmt.query_row(params![key], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;

        let Some((status, result, stored_hash, expires_at)) = row else {
            return PyTuple::new(py, [0i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)]);
        };
        if status != "done" {
            return PyTuple::new(py, [0i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)]);
        }
        if let Some(exp) = expires_at {
            if exp <= now_iso() {
                return PyTuple::new(
                    py,
                    [0i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)],
                );
            }
        }
        if stored_hash.as_deref() != Some(expected_hash) {
            let sh = match stored_hash {
                Some(s) => s.into_pyobject(py)?.into_any(),
                None => py.None().into_bound(py),
            };
            return PyTuple::new(py, [2i32.into_pyobject(py)?.into_any(), sh]);
        }
        let decoded = match result {
            None => py.None().into_bound(py),
            Some(ref s) => parse_json_str(py, s)?,
        };
        PyTuple::new(py, [1i32.into_pyobject(py)?.into_any(), decoded])
    }

    #[pyo3(signature = (key, token, status, result=None, error=None, expires_at=None, now=None))]
    fn finish(
        &self,
        py: Python<'_>,
        key: &str,
        token: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        expires_at: Option<&str>,
        now: Option<&str>,
    ) -> PyResult<bool> {
        let ts = match now {
            Some(s) => s.to_owned(),
            None => now_iso(),
        };
        let changed = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(FINISH_SQL)?;
                    let n = stmt.execute(params![
                        status, result, error, &ts, expires_at, key, token
                    ])?;
                    Ok(n == 1)
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if changed {
            self.bump_gen();
        }
        Ok(changed)
    }

    #[pyo3(signature = (key, prev_status, prev_updated_at, status, result=None, error=None, expires_at=None, now=None))]
    #[allow(clippy::too_many_arguments)]
    fn take(
        &self,
        py: Python<'_>,
        key: &str,
        prev_status: &str,
        prev_updated_at: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        expires_at: Option<&str>,
        now: Option<&str>,
    ) -> PyResult<Option<String>> {
        let ts = next_token(prev_updated_at, now);
        let changed = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(TAKE_SQL)?;
                    let n = stmt.execute(params![
                        status,
                        result,
                        error,
                        &ts,
                        expires_at,
                        key,
                        prev_status,
                        prev_updated_at
                    ])?;
                    Ok(n == 1)
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if changed {
            self.bump_gen();
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    #[pyo3(signature = (key, prev_status, prev_updated_at, args_hash=None, args=None, now=None))]
    #[allow(clippy::too_many_arguments)]
    fn renew(
        &self,
        py: Python<'_>,
        key: &str,
        prev_status: &str,
        prev_updated_at: &str,
        args_hash: Option<&str>,
        args: Option<&str>,
        now: Option<&str>,
    ) -> PyResult<Option<String>> {
        let ts = next_token(prev_updated_at, now);
        let changed = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(RENEW_SQL)?;
                    let n = stmt.execute(params![
                        args_hash,
                        args,
                        &ts,
                        &ts,
                        key,
                        prev_status,
                        prev_updated_at
                    ])?;
                    Ok(n == 1)
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if changed {
            self.bump_gen();
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    #[pyo3(signature = (statuses=None, limit=None))]
    fn records<'py>(
        &self,
        py: Python<'py>,
        statuses: Option<Vec<String>>,
        limit: Option<i64>,
    ) -> PyResult<Bound<'py, PyList>> {
        let rows = self
            .with_conn(|conn| {
                let mut sql = String::from(
                    "SELECT key, status, result, error, args_hash, created_at, updated_at, \
                     expires_at, args FROM effects",
                );
                let mut param_vals: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(ref st) = statuses {
                    sql.push_str(" WHERE status IN (");
                    for (i, s) in st.iter().enumerate() {
                        if i > 0 {
                            sql.push(',');
                        }
                        sql.push('?');
                        param_vals.push(rusqlite::types::Value::Text(s.clone()));
                    }
                    sql.push(')');
                }
                sql.push_str(" ORDER BY updated_at DESC, key");
                if let Some(lim) = limit {
                    sql.push_str(" LIMIT ?");
                    param_vals.push(rusqlite::types::Value::Integer(lim));
                }
                let mut stmt = conn.prepare(&sql)?;
                let mapped = stmt.query_map(
                    rusqlite::params_from_iter(param_vals.iter()),
                    RawRecord::from_row,
                )?;
                mapped.collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;

        let list = PyList::empty(py);
        for r in rows {
            list.append(r.into_py(py)?)?;
        }
        Ok(list)
    }

    #[pyo3(signature = (prefix, limit=2))]
    fn keys_with_prefix(&self, py: Python<'_>, prefix: &str, limit: i64) -> PyResult<Vec<String>> {
        let prefix_chars = prefix.chars().count() as i64;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(PREFIX_SQL)?;
            let mapped = stmt.query_map(params![prefix_chars, prefix, limit], |r| {
                r.get::<_, String>(0)
            })?;
            mapped.collect()
        })
        .map_err(|e| sqlite_err_to_py(py, e))
    }

    fn purge(&self, py: Python<'_>, older_than: f64, statuses: Vec<String>) -> PyResult<usize> {
        if statuses.is_empty() {
            return Ok(0);
        }
        let Some(cutoff) = cutoff_iso(older_than) else {
            return Err(pyo3::exceptions::PyOverflowError::new_err(
                "older_than out of range",
            ));
        };
        let count = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut sql = String::from("DELETE FROM effects WHERE updated_at < ? AND status IN (");
                    let mut param_vals: Vec<rusqlite::types::Value> =
                        Vec::with_capacity(statuses.len() + 1);
                    param_vals.push(rusqlite::types::Value::Text(cutoff));
                    for (i, s) in statuses.iter().enumerate() {
                        if i > 0 {
                            sql.push(',');
                        }
                        sql.push('?');
                        param_vals.push(rusqlite::types::Value::Text(s.clone()));
                    }
                    sql.push(')');
                    let mut stmt = conn.prepare(&sql)?;
                    stmt.execute(rusqlite::params_from_iter(param_vals.iter()))
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if count > 0 {
            self.bump_gen();
        }
        Ok(count)
    }

    #[pyo3(signature = (now=None))]
    fn purge_expired(&self, py: Python<'_>, now: Option<&str>) -> PyResult<usize> {
        let ts = match now {
            Some(s) => s.to_owned(),
            None => now_iso(),
        };
        let count = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(PURGE_EXPIRED_SQL)?;
                    stmt.execute(params![&ts])
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if count > 0 {
            self.bump_gen();
        }
        Ok(count)
    }

    fn delete(&self, py: Python<'_>, key: &str) -> PyResult<bool> {
        let deleted = py
            .detach(|| {
                self.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(DELETE_SQL)?;
                    let n = stmt.execute(params![key])?;
                    Ok(n == 1)
                })
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;
        if deleted {
            self.bump_gen();
        }
        Ok(deleted)
    }
}
