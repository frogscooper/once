//! Native SQLite storage backend backed by bundled `rusqlite` with prepared
//! statement caching, per-thread connections, and zero-syscall WAL `-shm`
//! replay caching.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyList, PyTuple};
use rusqlite::{Connection, Error as SqlError, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::json::{clone_json_py, is_json_immutable, parse_json_str};
use crate::time_fmt::{cutoff_iso, next_token, now_iso};
use crate::wal_cache::{IntentReplayLookup, ReplayLookup, WalReplayCache};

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
) WITHOUT ROWID
";

const EXPIRES_INDEX: &str = "CREATE INDEX IF NOT EXISTS effects_expires_at ON effects (expires_at) \
     WHERE expires_at IS NOT NULL";

const ADDED_COLUMNS: &[(&str, &str)] = &[("expires_at", "TEXT"), ("args", "TEXT")];

const SELECT_ONE_SQL: &str =
    "SELECT key, status, result, error, args_hash, created_at, updated_at, expires_at, args \
     FROM effects WHERE key = ?1";

const SELECT_REPLAY_SQL: &str =
    "SELECT status, result, args_hash, expires_at, args FROM effects WHERE key = ?1";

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

pub fn sqlite_err_to_py(py: Python<'_>, err: SqlError) -> PyErr {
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

pub enum ReplayOutcome {
    Miss,
    Hit(Py<PyAny>),
    Conflict(Option<String>),
}

pub enum IntentReplayOutcome {
    Miss,
    Hit(Py<PyAny>, Option<Py<PyAny>>),
    Conflict(Option<String>),
}

#[pyclass]
pub struct NativeSQLiteStore {
    path: String,
    busy_timeout: f64,
    is_memory: bool,
    pool: Pool,
    pub(crate) cache: WalReplayCache,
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
             PRAGMA mmap_size=67108864;\
             PRAGMA wal_autocheckpoint=10000;"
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
                    let _ = conn.pragma_update(None, "page_size", 1024i64);
                    conn.pragma_update(None, "journal_mode", "WAL")?;
                }
                conn.execute_batch(SCHEMA)?;
                Self::migrate(conn)?;
                Ok(())
            });
            match res {
                Ok(()) => {
                    self.cache.ensure_mapped();
                    return Ok(());
                }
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

    /// Fast replay check for non-intent tools: checks WAL-shm validated cache
    /// first (~35 ns), falling back to prepared SQLite SELECT and populating
    /// the cache on hit.
    #[inline]
    pub fn replay_done_fast(
        &self,
        py: Python<'_>,
        key: &str,
        expected_hash: &str,
    ) -> PyResult<ReplayOutcome> {
        match self.cache.lookup_done(py, key, expected_hash)? {
            ReplayLookup::Hit(val) => return Ok(ReplayOutcome::Hit(val)),
            ReplayLookup::Conflict(sh) => return Ok(ReplayOutcome::Conflict(Some(sh))),
            ReplayLookup::Miss => {}
        }

        let row: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>)> =
            self.with_conn(|conn| {
                let mut stmt = conn.prepare_cached(SELECT_REPLAY_SQL)?;
                stmt.query_row(params![key], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .optional()
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;

        let Some((status, result, stored_hash, expires_at, args_json)) = row else {
            return Ok(ReplayOutcome::Miss);
        };
        if status != "done" {
            return Ok(ReplayOutcome::Miss);
        }
        if let Some(ref exp) = expires_at {
            if exp.as_str() <= now_iso().as_str() {
                return Ok(ReplayOutcome::Miss);
            }
        }
        let template = match result {
            None => py.None(),
            Some(ref s) => parse_json_str(py, s)?.unbind(),
        };
        let compared_py = match args_json {
            None => None,
            Some(ref s) => Some(parse_json_str(py, s)?.unbind()),
        };

        let out_val = if unsafe { is_json_immutable(template.as_ptr()) } {
            template.clone_ref(py)
        } else {
            let p = unsafe { clone_json_py(py, template.as_ptr())? };
            unsafe { Bound::from_owned_ptr(py, p).unbind() }
        };

        if let Some(ref sh) = stored_hash {
            self.cache.insert_done(
                py,
                key.to_owned(),
                sh.clone(),
                expires_at.as_deref(),
                template,
                compared_py,
                None,
            );
        }

        if stored_hash.as_deref() != Some(expected_hash) {
            return Ok(ReplayOutcome::Conflict(stored_hash));
        }
        Ok(ReplayOutcome::Hit(out_val))
    }

    /// Fast replay check for intent tools: checks WAL-shm validated cache first,
    /// returning both the cloned result and the pre-parsed `compared_args` dict.
    #[inline]
    pub fn replay_intent_done_fast(
        &self,
        py: Python<'_>,
        key: &str,
        expected_hash: &str,
    ) -> PyResult<IntentReplayOutcome> {
        match self.cache.lookup_intent_done(py, key, expected_hash)? {
            IntentReplayLookup::Hit(val, compared) => {
                return Ok(IntentReplayOutcome::Hit(val, compared));
            }
            IntentReplayLookup::Conflict(sh) => return Ok(IntentReplayOutcome::Conflict(Some(sh))),
            IntentReplayLookup::Miss => {}
        }

        let row: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>)> =
            self.with_conn(|conn| {
                let mut stmt = conn.prepare_cached(SELECT_REPLAY_SQL)?;
                stmt.query_row(params![key], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .optional()
            })
            .map_err(|e| sqlite_err_to_py(py, e))?;

        let Some((status, result, stored_hash, expires_at, args_json)) = row else {
            return Ok(IntentReplayOutcome::Miss);
        };
        if status != "done" {
            return Ok(IntentReplayOutcome::Miss);
        }
        if let Some(ref exp) = expires_at {
            if exp.as_str() <= now_iso().as_str() {
                return Ok(IntentReplayOutcome::Miss);
            }
        }
        let template = match result {
            None => py.None(),
            Some(ref s) => parse_json_str(py, s)?.unbind(),
        };
        let compared_py = match args_json {
            None => None,
            Some(ref s) => Some(parse_json_str(py, s)?.unbind()),
        };

        let out_val = if unsafe { is_json_immutable(template.as_ptr()) } {
            template.clone_ref(py)
        } else {
            let p = unsafe { clone_json_py(py, template.as_ptr())? };
            unsafe { Bound::from_owned_ptr(py, p).unbind() }
        };
        let out_compared = compared_py.as_ref().map(|c| c.clone_ref(py));

        if let Some(ref sh) = stored_hash {
            self.cache.insert_done(
                py,
                key.to_owned(),
                sh.clone(),
                expires_at.as_deref(),
                template,
                compared_py,
                None,
            );
        }

        if stored_hash.as_deref() != Some(expected_hash) {
            return Ok(IntentReplayOutcome::Conflict(stored_hash));
        }
        Ok(IntentReplayOutcome::Hit(out_val, out_compared))
    }

    /// Direct internal claim (without GIL detach overhead for single-call fast path).
    #[inline]
    pub fn claim_direct(
        &self,
        key: &str,
        args_hash: Option<&str>,
        args: Option<&str>,
        now: Option<&str>,
    ) -> rusqlite::Result<Option<String>> {
        let ts = match now {
            Some(s) => s.to_owned(),
            None => now_iso(),
        };
        let epoch_before = self.cache.current_epoch_fast();
        let inserted = self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(CLAIM_SQL)?;
            let n = stmt.execute(params![key, args_hash, &ts, &ts, args])?;
            Ok(n == 1)
        })?;
        if inserted {
            self.cache.advance_after_non_destructive_write(epoch_before);
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    /// Direct internal finish for a `DONE` record that also populates the replay cache.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn finish_done_and_cache(
        &self,
        py: Python<'_>,
        key: &str,
        token: &str,
        args_hash: &str,
        result_json: &str,
        expires_at: Option<&str>,
        template: Py<PyAny>,
        compared_args: Option<Py<PyAny>>,
    ) -> rusqlite::Result<bool> {
        let ts = now_iso();
        let epoch_before = self.cache.current_epoch_fast();
        let changed = self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(FINISH_SQL)?;
            let n = stmt.execute(params![
                "done",
                Some(result_json),
                None::<&str>,
                &ts,
                expires_at,
                key,
                token
            ])?;
            Ok(n == 1)
        })?;
        if changed {
            if self.is_memory {
                self.cache.advance_after_non_destructive_write(epoch_before);
            }
            self.cache.insert_done(
                py,
                key.to_owned(),
                args_hash.to_owned(),
                expires_at,
                template,
                compared_args,
                if self.is_memory { None } else { epoch_before },
            );
        }
        Ok(changed)
    }

    /// Direct internal finish for non-DONE outcomes (`failed` / `unknown`).
    #[inline]
    pub fn finish_error_direct(
        &self,
        key: &str,
        token: &str,
        status: &str,
        error: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let ts = now_iso();
        let epoch_before = self.cache.current_epoch_fast();
        let changed = self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(FINISH_SQL)?;
            let n = stmt.execute(params![
                status,
                None::<&str>,
                error,
                &ts,
                None::<&str>,
                key,
                token
            ])?;
            Ok(n == 1)
        })?;
        if changed {
            self.cache.invalidate_key(key, epoch_before);
        }
        Ok(changed)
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
            cache: WalReplayCache::new(path, is_memory),
        };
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
        // Drop -shm mmap FIRST so SQLite can cleanly unlink -shm/-wal when the
        // last connection closes (especially important on Windows).
        self.cache.close();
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
        let epoch_before = self.cache.current_epoch_fast();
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
            self.cache.advance_after_non_destructive_write(epoch_before);
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    /// Non-blocking claim for async fast path (`busy_timeout=0`).
    /// Returns: `(0, None)` if key exists, `(1, token)` if claimed, `(2, None)` if DB busy.
    #[pyo3(signature = (key, args_hash=None, args=None))]
    fn try_claim_nowait<'py>(
        &self,
        py: Python<'py>,
        key: &str,
        args_hash: Option<&str>,
        args: Option<&str>,
    ) -> PyResult<Bound<'py, PyTuple>> {
        let ts = now_iso();
        let epoch_before = self.cache.current_epoch_fast();
        let restore_ms = (self.busy_timeout * 1000.0) as i64;
        let res = self.with_conn(|conn| {
            let _ = conn.busy_timeout(Duration::ZERO);
            let r = (|| {
                let mut stmt = conn.prepare_cached(CLAIM_SQL)?;
                let n = stmt.execute(params![key, args_hash, &ts, &ts, args])?;
                Ok(n == 1)
            })();
            let _ = conn.busy_timeout(Duration::from_millis(restore_ms.max(0) as u64));
            r
        });
        match res {
            Ok(true) => {
                self.cache.advance_after_non_destructive_write(epoch_before);
                PyTuple::new(py, [1i32.into_pyobject(py)?.into_any(), ts.into_pyobject(py)?.into_any()])
            }
            Ok(false) => PyTuple::new(
                py,
                [0i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)],
            ),
            Err(e) if is_locked_error(&e) => PyTuple::new(
                py,
                [2i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)],
            ),
            Err(e) => Err(sqlite_err_to_py(py, e)),
        }
    }

    /// Non-blocking finish for async fast path (`busy_timeout=0`).
    /// Returns: `0` if token didn't match, `1` if updated, `2` if DB busy.
    #[pyo3(signature = (key, token, status, result=None, error=None, expires_at=None))]
    fn try_finish_nowait(
        &self,
        py: Python<'_>,
        key: &str,
        token: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        expires_at: Option<&str>,
    ) -> PyResult<i32> {
        let ts = now_iso();
        let epoch_before = self.cache.current_epoch_fast();
        let restore_ms = (self.busy_timeout * 1000.0) as i64;
        let res = self.with_conn(|conn| {
            let _ = conn.busy_timeout(Duration::ZERO);
            let r = (|| {
                let mut stmt = conn.prepare_cached(FINISH_SQL)?;
                let n = stmt.execute(params![
                    status, result, error, &ts, expires_at, key, token
                ])?;
                Ok(n == 1)
            })();
            let _ = conn.busy_timeout(Duration::from_millis(restore_ms.max(0) as u64));
            r
        });
        match res {
            Ok(true) => {
                self.cache.invalidate_key(key, epoch_before);
                Ok(1)
            }
            Ok(false) => Ok(0),
            Err(e) if is_locked_error(&e) => Ok(2),
            Err(e) => Err(sqlite_err_to_py(py, e)),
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

    /// Fast single-call replay check for non-intent tools (uses WAL-shm cache first):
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
        match self.replay_done_fast(py, key, expected_hash)? {
            ReplayOutcome::Miss => PyTuple::new(
                py,
                [0i32.into_pyobject(py)?.into_any(), py.None().into_bound(py)],
            ),
            ReplayOutcome::Hit(val) => PyTuple::new(
                py,
                [1i32.into_pyobject(py)?.into_any(), val.into_bound(py)],
            ),
            ReplayOutcome::Conflict(sh) => {
                let sh_obj = match sh {
                    Some(s) => s.into_pyobject(py)?.into_any(),
                    None => py.None().into_bound(py),
                };
                PyTuple::new(py, [2i32.into_pyobject(py)?.into_any(), sh_obj])
            }
        }
    }

    #[pyo3(signature = (key, token, status, result=None, error=None, expires_at=None, now=None))]
    #[allow(clippy::too_many_arguments)]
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
        let epoch_before = self.cache.current_epoch_fast();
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
            self.cache.invalidate_key(key, epoch_before);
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
        let epoch_before = self.cache.current_epoch_fast();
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
            self.cache.invalidate_key(key, epoch_before);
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
        let epoch_before = self.cache.current_epoch_fast();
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
            self.cache.invalidate_key(key, epoch_before);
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
                    let mut sql =
                        String::from("DELETE FROM effects WHERE updated_at < ? AND status IN (");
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
            self.cache.clear();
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
            self.cache.clear();
        }
        Ok(count)
    }

    fn delete(&self, py: Python<'_>, key: &str) -> PyResult<bool> {
        let epoch_before = self.cache.current_epoch_fast();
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
            self.cache.invalidate_key(key, epoch_before);
        }
        Ok(deleted)
    }
}
