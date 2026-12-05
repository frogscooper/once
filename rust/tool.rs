//! Native CPython `vectorcall` tool wrapper and fast execution engine.
//!
//! Eliminates Python wrapper frame overhead, argument-binding overhead,
//! temporary dict/tuple allocations, and redundant serialization on `@once.tool`
//! calls, talking directly to `NativeSQLiteStore`'s WAL `-shm` replay cache.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::offset_of;
use std::ptr;
use std::sync::Arc;

use foldhash::fast::RandomState;
use parking_lot::{Condvar, Mutex};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyString, PyTuple};
use smallvec::SmallVec;

use crate::hash::{hex64_to_pystring, sha256_hex_slices};
use crate::json::{
    clone_json_py, is_json_immutable, parse_json_str, serialize_canonical_into,
    serialize_compact_into, write_py_str, write_value,
};
use crate::store::{
    IntentReplayOutcome, NativeSQLiteStore, ReplayOutcome, sqlite_err_to_py,
};
use crate::time_fmt::expiry_iso;
use crate::wal_cache::ReplayLookup;

// Reusable per-thread scratch buffers so hot calls perform zero heap allocations.
thread_local! {
    static SCRATCH_ARGS: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(256));
    static SCRATCH_SCOPE: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(64));
    static SCRATCH_OUT: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(256));
}

pub(crate) struct InFlightEntry {
    done: Mutex<bool>,
    cvar: Condvar,
}

/// Fast native in-flight coordinator shared by a `Once` instance so concurrent
/// threads or coroutines hitting a key currently running on the native cold-write
/// fast path wait cleanly without raising `EffectPending`.
#[pyclass]
pub struct NativeInFlight {
    map: Mutex<HashMap<String, Arc<InFlightEntry>, RandomState>>,
}

impl NativeInFlight {
    pub(crate) fn register(&self, key: &str) -> Arc<InFlightEntry> {
        let entry = Arc::new(InFlightEntry {
            done: Mutex::new(false),
            cvar: Condvar::new(),
        });
        self.map.lock().insert(key.to_owned(), Arc::clone(&entry));
        entry
    }

    pub fn release(&self, key: &str) {
        if let Some(entry) = self.map.lock().remove(key) {
            *entry.done.lock() = true;
            entry.cvar.notify_all();
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<InFlightEntry>> {
        self.map.lock().get(key).cloned()
    }
}

#[pymethods]
impl NativeInFlight {
    #[new]
    fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::with_hasher(RandomState::default())),
        }
    }

    /// Block (with GIL released) until any native in-flight owner of `key` finishes.
    /// Returns `True` if we waited on one, `False` if none was active.
    fn wait(&self, py: Python<'_>, key: &str) -> bool {
        let Some(entry) = self.get(key) else {
            return false;
        };
        py.detach(|| {
            let mut done = entry.done.lock();
            while !*done {
                entry.cvar.wait(&mut done);
            }
        });
        true
    }
}

struct RuntimeRefs {
    otel_dict: Py<PyDict>,
    store_dict: Py<PyDict>,
    orig_now: Py<PyAny>,
    active_cvar: Py<PyAny>,
    scope_cvar: Py<PyAny>,
    key_conflict_cls: Py<PyAny>,
    effect_unknown_cls: Py<PyAny>,
    miss_sentinel: Py<PyAny>,
    // Pre-interned attribute / dict key names for ~5ns PyDict_GetItem lookups
    s_claim: Py<PyString>,
    s_get: Py<PyString>,
    s_finish: Py<PyString>,
    s_take: Py<PyString>,
    s_renew: Py<PyString>,
    s_tracer: Py<PyString>,
    s_otel_trace: Py<PyString>,
    s_proxy_type: Py<PyString>,
    s_noop_type: Py<PyString>,
    s_unset: Py<PyString>,
    s_now: Py<PyString>,
    s_hooks: Py<PyString>,
    s_store: Py<PyString>,
    s_ttl: Py<PyString>,
    s_unknown_on: Py<PyString>,
    s_real_tracer: Py<PyString>,
    s_tracer_provider: Py<PyString>,
}

static RUNTIME_REFS: PyOnceLock<RuntimeRefs> = PyOnceLock::new();

fn runtime_refs(py: Python<'_>) -> PyResult<&'static RuntimeRefs> {
    RUNTIME_REFS.get_or_try_init(py, || {
        let otel_mod = py.import("once._otel")?;
        let store_mod = py.import("once.store")?;
        let core_mod = py.import("once.core")?;
        let exc_mod = py.import("once.exceptions")?;
        let builtins = py.import("builtins")?;
        let miss = builtins.getattr("object")?.call0()?;

        Ok(RuntimeRefs {
            otel_dict: otel_mod.dict().unbind(),
            store_dict: store_mod.dict().unbind(),
            orig_now: store_mod.getattr("_ORIG_NOW")?.unbind(),
            active_cvar: core_mod.getattr("_active")?.unbind(),
            scope_cvar: core_mod.getattr("_current_scope")?.unbind(),
            key_conflict_cls: exc_mod.getattr("KeyConflict")?.unbind(),
            effect_unknown_cls: exc_mod.getattr("EffectUnknown")?.unbind(),
            miss_sentinel: miss.unbind(),
            s_claim: PyString::intern(py, "claim").unbind(),
            s_get: PyString::intern(py, "get").unbind(),
            s_finish: PyString::intern(py, "finish").unbind(),
            s_take: PyString::intern(py, "take").unbind(),
            s_renew: PyString::intern(py, "renew").unbind(),
            s_tracer: PyString::intern(py, "_tracer").unbind(),
            s_otel_trace: PyString::intern(py, "_otel_trace").unbind(),
            s_proxy_type: PyString::intern(py, "_proxy_tracer_type").unbind(),
            s_noop_type: PyString::intern(py, "_noop_tracer_type").unbind(),
            s_unset: PyString::intern(py, "_UNSET").unbind(),
            s_now: PyString::intern(py, "_now").unbind(),
            s_hooks: PyString::intern(py, "hooks").unbind(),
            s_store: PyString::intern(py, "store").unbind(),
            s_ttl: PyString::intern(py, "ttl").unbind(),
            s_unknown_on: PyString::intern(py, "unknown_on").unbind(),
            s_real_tracer: PyString::intern(py, "_real_tracer").unbind(),
            s_tracer_provider: PyString::intern(py, "_TRACER_PROVIDER").unbind(),
        })
    })
}

/// Fast ~15ns check whether OpenTelemetry tracing is currently inactive.
/// Returns `true` ONLY when we are 100% certain `active_tracer()` would return `None`.
#[inline]
unsafe fn is_otel_inactive(refs: &RuntimeRefs) -> bool {
    unsafe {
        let otel_d = refs.otel_dict.as_ptr();
        let tr = ffi::PyDict_GetItem(otel_d, refs.s_tracer.as_ptr());
        if tr.is_null() {
            return false;
        }
        if tr == ffi::Py_None() {
            return true;
        }
        let unset = ffi::PyDict_GetItem(otel_d, refs.s_unset.as_ptr());
        if tr == unset {
            return false; // not initialized yet -> let Python initialize once
        }
        let proxy_tp = ffi::PyDict_GetItem(otel_d, refs.s_proxy_type.as_ptr());
        if !proxy_tp.is_null() && proxy_tp != ffi::Py_None() && (ffi::Py_TYPE(tr) as *mut ffi::PyObject) == proxy_tp {
            let tr_dict = ffi::PyObject_GenericGetDict(tr, ptr::null_mut());
            if !tr_dict.is_null() {
                let real = ffi::PyDict_GetItem(tr_dict, refs.s_real_tracer.as_ptr());
                ffi::Py_DECREF(tr_dict);
                if real == ffi::Py_None() {
                    let otel_mod = ffi::PyDict_GetItem(otel_d, refs.s_otel_trace.as_ptr());
                    if !otel_mod.is_null() && otel_mod != ffi::Py_None() {
                        let mod_dict = ffi::PyModule_GetDict(otel_mod);
                        if !mod_dict.is_null() {
                            let prov = ffi::PyDict_GetItem(mod_dict, refs.s_tracer_provider.as_ptr());
                            if prov == ffi::Py_None() {
                                return true;
                            }
                        }
                    }
                }
            }
            return false;
        }
        let noop_tp = ffi::PyDict_GetItem(otel_d, refs.s_noop_type.as_ptr());
        if !noop_tp.is_null() && noop_tp != ffi::Py_None() && (ffi::Py_TYPE(tr) as *mut ffi::PyObject) == noop_tp {
            return true;
        }
        false
    }
}

/// Fast ~30ns check of all fast-path preconditions for `FastTool`.
#[inline]
unsafe fn preconditions_ok(
    inner: &FastToolInner,
    refs: &RuntimeRefs,
) -> bool {
    unsafe {
        // 1. Check `once.hooks is None` and `once.store is original_py_store`
        let once_dict = ffi::PyObject_GenericGetDict(inner.once.as_ptr(), ptr::null_mut());
        if once_dict.is_null() {
            ffi::PyErr_Clear();
            return false;
        }
        let hooks = ffi::PyDict_GetItem(once_dict, refs.s_hooks.as_ptr());
        let cur_store = ffi::PyDict_GetItem(once_dict, refs.s_store.as_ptr());
        ffi::Py_DECREF(once_dict);
        if hooks != ffi::Py_None() || cur_store != inner.py_store.as_ptr() {
            return false;
        }

        // 2. Check no monkeypatch on `store.__dict__`
        let store_inst_dict = ffi::PyObject_GenericGetDict(cur_store, ptr::null_mut());
        if store_inst_dict.is_null() {
            ffi::PyErr_Clear();
            return false;
        }
        let patched = !ffi::PyDict_GetItem(store_inst_dict, refs.s_claim.as_ptr()).is_null()
            || !ffi::PyDict_GetItem(store_inst_dict, refs.s_get.as_ptr()).is_null()
            || !ffi::PyDict_GetItem(store_inst_dict, refs.s_finish.as_ptr()).is_null()
            || !ffi::PyDict_GetItem(store_inst_dict, refs.s_take.as_ptr()).is_null()
            || !ffi::PyDict_GetItem(store_inst_dict, refs.s_renew.as_ptr()).is_null();
        ffi::Py_DECREF(store_inst_dict);
        if patched {
            return false;
        }

        // 3. Check `once.store._now is _ORIG_NOW`
        let cur_now = ffi::PyDict_GetItem(refs.store_dict.as_ptr(), refs.s_now.as_ptr());
        if cur_now != refs.orig_now.as_ptr() {
            return false;
        }

        // 4. Check OpenTelemetry is inactive
        if !is_otel_inactive(refs) {
            return false;
        }

        // 5. Check `_active` ContextVar is empty (no active re-entry stack)
        let mut active_val: *mut ffi::PyObject = ptr::null_mut();
        if ffi::PyContextVar_Get(refs.active_cvar.as_ptr(), ptr::null_mut(), &mut active_val) != 0 {
            ffi::PyErr_Clear();
            return false;
        }
        let is_empty = !active_val.is_null()
            && ffi::PyTuple_CheckExact(active_val) != 0
            && ffi::PyTuple_GET_SIZE(active_val) == 0;
        ffi::Py_XDECREF(active_val);
        is_empty
    }
}

struct ParamInfo {
    name: Py<PyString>,
    /// Pre-quoted ASCII JSON prefix (`"name":` for first sorted key, `,"name":` for rest).
    sorted_key_prefix: Vec<u8>,
    default_val: Option<Py<PyAny>>,
    /// Pre-serialized canonical JSON bytes for `default_val` (if JSON-serializable).
    default_json: Option<Vec<u8>>,
    excluded: bool,
    is_key_param: bool,
}

enum IdNormalizer {
    Keep,
    Str,
    Callable(Py<PyAny>),
}

struct IntentIdField {
    param_idx: usize,
    /// Pre-quoted sorted JSON key prefix (`"id_name":` or `,"id_name":`).
    key_prefix: Vec<u8>,
    normalizer: IdNormalizer,
}

enum CompiledMatcher {
    Exact,
    Within { abs_tol: Option<f64>, pct_tol: Option<f64> },
    Callable(Py<PyAny>),
}

struct IntentComparedField {
    param_idx: usize,
    name: Py<PyString>,
    matcher: CompiledMatcher,
}

struct CompiledIntent {
    tag_json: Vec<u8>,
    id_fields: Vec<IntentIdField>,
    compared_fields: Vec<IntentComparedField>,
}

enum ToolMode {
    Standard {
        /// Indices into `params` in exact canonical sorted key order (excluding `exclude` & `idempotency_key`).
        sorted_indices: Vec<usize>,
    },
    KeyFn {
        key_fn: Py<PyAny>,
    },
    Intent(CompiledIntent),
}

struct FastToolInner {
    once: Py<PyAny>,
    once_id: usize,
    py_store: Py<PyAny>,
    native_store: Py<NativeSQLiteStore>,
    native_inflight: Py<NativeInFlight>,
    func: Py<PyAny>,
    fallback: Py<PyAny>,
    precomputed_fallback: Option<Py<PyAny>>,
    tool_json: Vec<u8>,
    params: Vec<ParamInfo>,
    n_pos: usize,
    key_param_idx: Option<usize>,
    tool_ttl: Option<f64>,
    can_native_cold_write: bool,
    replay_only: bool,
    mode: ToolMode,
}

/// Bind `args[0..nargs]` + `kwnames` + defaults into `out_vals` and `used_default`.
/// Returns `true` on clean bind, `false` to fall back to Python `sig.bind` for exact `TypeError`.
#[inline]
unsafe fn bind_vectorcall_args(
    inner: &FastToolInner,
    args: *const *mut ffi::PyObject,
    nargs: usize,
    kwnames: *mut ffi::PyObject,
    out_vals: &mut [*mut ffi::PyObject],
    used_default: &mut [bool],
) -> bool {
    unsafe {
        if nargs > inner.n_pos {
            return false;
        }
        let n_params = inner.params.len();
        for i in 0..n_params {
            out_vals[i] = ptr::null_mut();
            used_default[i] = false;
        }
        for i in 0..nargs {
            out_vals[i] = *args.add(i);
        }
        if !kwnames.is_null() {
            let nkw = ffi::PyTuple_GET_SIZE(kwnames) as usize;
            for j in 0..nkw {
                let kw_name = ffi::PyTuple_GET_ITEM(kwnames, j as ffi::Py_ssize_t);
                let kw_val = *args.add(nargs + j);
                let mut found = None;
                // Pointer equality fast scan (interned kwarg names match in 1 instruction!)
                for (idx, p) in inner.params.iter().enumerate() {
                    if p.name.as_ptr() == kw_name {
                        found = Some(idx);
                        break;
                    }
                }
                if found.is_none() {
                    for (idx, p) in inner.params.iter().enumerate() {
                        if ffi::PyUnicode_Compare(p.name.as_ptr(), kw_name) == 0 {
                            found = Some(idx);
                            break;
                        }
                    }
                }
                let Some(idx) = found else {
                    return false;
                };
                if !out_vals[idx].is_null() {
                    return false; // duplicate argument
                }
                out_vals[idx] = kw_val;
            }
        }
        for (i, p) in inner.params.iter().enumerate() {
            if out_vals[i].is_null() {
                match p.default_val {
                    Some(ref d) => {
                        out_vals[i] = d.as_ptr();
                        used_default[i] = true;
                    }
                    None => return false, // missing required arg
                }
            }
        }
        true
    }
}

/// Extract optional `explicit_key` string pointer if `idempotency_key` parameter is present.
/// Returns `Ok(None)` if no explicit key (or `None`/`""`), `Ok(Some(ptr))` if non-empty `str`,
/// `Err(())` if invalid type (delegate to fallback for exact `TypeError`).
#[inline]
unsafe fn extract_explicit_key(
    inner: &FastToolInner,
    bound_vals: &[*mut ffi::PyObject],
) -> Result<Option<*mut ffi::PyObject>, ()> {
    let Some(idx) = inner.key_param_idx else {
        return Ok(None);
    };
    let val = bound_vals[idx];
    unsafe {
        if val == ffi::Py_None() {
            return Ok(None);
        }
        if ffi::PyUnicode_Check(val) == 0 {
            return Err(());
        }
        if ffi::PyUnicode_GET_LENGTH(val) == 0 {
            return Ok(None);
        }
        Ok(Some(val))
    }
}

#[inline]
unsafe fn read_scope_json_into(refs: &RuntimeRefs, buf: &mut Vec<u8>) -> bool {
    buf.clear();
    unsafe {
        let mut scope_ptr: *mut ffi::PyObject = ptr::null_mut();
        if ffi::PyContextVar_Get(refs.scope_cvar.as_ptr(), ptr::null_mut(), &mut scope_ptr) != 0 {
            ffi::PyErr_Clear();
            return false;
        }
        if scope_ptr.is_null() || scope_ptr == ffi::Py_None() {
            ffi::Py_XDECREF(scope_ptr);
            buf.extend_from_slice(b"null");
            return true;
        }
        if ffi::PyUnicode_Check(scope_ptr) != 0 {
            write_py_str(scope_ptr, buf, true);
            ffi::Py_DECREF(scope_ptr);
            return true;
        }
        ffi::Py_DECREF(scope_ptr);
        false
    }
}

#[inline]
unsafe fn py_str_as_utf8<'a>(ptr: *mut ffi::PyObject) -> Option<&'a str> {
    unsafe {
        let mut size: ffi::Py_ssize_t = 0;
        let cptr = ffi::PyUnicode_AsUTF8AndSize(ptr, &mut size);
        if cptr.is_null() {
            ffi::PyErr_Clear();
            return None;
        }
        let slice = std::slice::from_raw_parts(cptr as *const u8, size as usize);
        std::str::from_utf8(slice).ok()
    }
}

#[inline]
unsafe fn py_as_number_f64(ptr: *mut ffi::PyObject) -> Option<f64> {
    unsafe {
        if ptr == ffi::Py_True() || ptr == ffi::Py_False() || ffi::PyBool_Check(ptr) != 0 {
            return None;
        }
        let tp = ffi::Py_TYPE(ptr);
        if tp == &raw mut ffi::PyLong_Type {
            let v = ffi::PyLong_AsDouble(ptr);
            if v == -1.0 && !ffi::PyErr_Occurred().is_null() {
                ffi::PyErr_Clear();
                return None;
            }
            return Some(v);
        }
        if tp == &raw mut ffi::PyFloat_Type {
            return Some(ffi::PyFloat_AS_DOUBLE(ptr));
        }
        if ffi::PyLong_Check(ptr) != 0 || ffi::PyFloat_Check(ptr) != 0 {
            let v = ffi::PyFloat_AsDouble(ptr);
            if v == -1.0 && !ffi::PyErr_Occurred().is_null() {
                ffi::PyErr_Clear();
                return None;
            }
            return Some(v);
        }
        None
    }
}

/// Fast canonical JSON equality check between two `PyObject*` values (for intent `exact`).
#[inline]
unsafe fn py_same_json(py: Python<'_>, a: *mut ffi::PyObject, b: *mut ffi::PyObject) -> bool {
    unsafe {
        if a == b {
            // Fast path for identical immutable objects (excluding float NaN)
            if a == ffi::Py_None() || a == ffi::Py_True() || a == ffi::Py_False() {
                return true;
            }
            let tp = ffi::Py_TYPE(a);
            if tp == &raw mut ffi::PyUnicode_Type || tp == &raw mut ffi::PyLong_Type {
                return true;
            }
        }
        let ta = ffi::Py_TYPE(a);
        let tb = ffi::Py_TYPE(b);
        if ta == tb {
            if ta == &raw mut ffi::PyUnicode_Type {
                return ffi::PyUnicode_Compare(a, b) == 0;
            }
            if ta == &raw mut ffi::PyLong_Type {
                return ffi::PyObject_RichCompareBool(a, b, ffi::Py_EQ) == 1;
            }
        }
        let mut ba = Vec::with_capacity(64);
        let mut bb = Vec::with_capacity(64);
        let mut ma = SmallVec::new();
        let mut mb = SmallVec::new();
        if write_value(py, a, &mut ba, true, true, &mut ma).is_err() {
            return false;
        }
        if write_value(py, b, &mut bb, true, true, &mut mb).is_err() {
            return false;
        }
        ba == bb
    }
}

/// Execute the native fast path for a `FastTool` call.
/// Returns `Some(PyResult<*mut PyObject>)` if handled natively, or `None` to delegate to `fallback`.
unsafe fn try_fast_call(
    py: Python<'_>,
    inner: &FastToolInner,
    refs: &RuntimeRefs,
    args: *const *mut ffi::PyObject,
    nargsf: usize,
    kwnames: *mut ffi::PyObject,
) -> Option<PyResult<*mut ffi::PyObject>> {
    unsafe {
        if !preconditions_ok(inner, refs) {
            return None;
        }

        let nargs = ffi::PyVectorcall_NARGS(nargsf) as usize;
        let n_params = inner.params.len();
        let mut stack_vals = [ptr::null_mut::<ffi::PyObject>(); 16];
        let mut stack_defs = [false; 16];
        let mut heap_vals: Vec<*mut ffi::PyObject>;
        let mut heap_defs: Vec<bool>;
        let (bound_vals, used_default): (&mut [*mut ffi::PyObject], &mut [bool]) = if n_params <= 16 {
            (&mut stack_vals[..n_params], &mut stack_defs[..n_params])
        } else {
            heap_vals = vec![ptr::null_mut(); n_params];
            heap_defs = vec![false; n_params];
            (&mut heap_vals, &mut heap_defs)
        };

        if !bind_vectorcall_args(inner, args, nargs, kwnames, bound_vals, used_default) {
            return None;
        }

        let explicit_key_ptr = match extract_explicit_key(inner, bound_vals) {
            Ok(opt) => opt,
            Err(()) => return None,
        };

        match &inner.mode {
            ToolMode::Standard { sorted_indices } => {
                // 1. Serialize canonical args JSON directly from bound_vals into scratch buffer
                let mut key_hex = [0u8; 64];
                let mut hash_hex = [0u8; 64];
                let mut explicit_key_str: Option<&str> = None;

                if let Some(ek) = explicit_key_ptr {
                    explicit_key_str = py_str_as_utf8(ek);
                    if explicit_key_str.is_none() {
                        return None;
                    }
                }

                let ok = SCRATCH_ARGS.with(|cell| {
                    let mut args_buf = cell.borrow_mut();
                    args_buf.clear();
                    args_buf.push(b'{');
                    let mut markers = SmallVec::new();
                    for &idx in sorted_indices {
                        let p = &inner.params[idx];
                        args_buf.extend_from_slice(&p.sorted_key_prefix);
                        if used_default[idx] {
                            if let Some(ref dj) = p.default_json {
                                args_buf.extend_from_slice(dj);
                                continue;
                            }
                        }
                        if write_value(py, bound_vals[idx], &mut args_buf, true, true, &mut markers)
                            .is_err()
                        {
                            // Non-JSON argument: delegate to fallback for exact parameter-naming error
                            return false;
                        }
                    }
                    args_buf.push(b'}');

                    hash_hex = sha256_hex_slices(&[
                        br#"{"args":"#,
                        &args_buf,
                        br#","tool":"#,
                        &inner.tool_json,
                        b"}",
                    ]);

                    if explicit_key_str.is_none() {
                        let scope_ok = SCRATCH_SCOPE.with(|scell| {
                            let mut sbuf = scell.borrow_mut();
                            if !read_scope_json_into(refs, &mut sbuf) {
                                return false;
                            }
                            key_hex = sha256_hex_slices(&[
                                b"[",
                                &inner.tool_json,
                                b",",
                                &args_buf,
                                b",",
                                &sbuf,
                                b"]",
                            ]);
                            true
                        });
                        if !scope_ok {
                            return false;
                        }
                    }
                    true
                });

                if !ok {
                    return None;
                }

                let key_str = match explicit_key_str {
                    Some(s) => s,
                    None => std::str::from_utf8_unchecked(&key_hex),
                };
                let hash_str = std::str::from_utf8_unchecked(&hash_hex);

                let store_ref = inner.native_store.bind(py).borrow();

                // 1. Zero-syscall WAL-shm cache check first (~35 ns).
                match store_ref.cache.lookup_done(py, key_str, hash_str) {
                    Ok(ReplayLookup::Hit(val)) => return Some(Ok(val.into_ptr())),
                    Ok(ReplayLookup::Conflict(stored_hash)) => {
                        let exc = refs
                            .key_conflict_cls
                            .bind(py)
                            .call1((key_str, stored_hash, hash_str));
                        return match exc {
                            Ok(inst) => Some(Err(PyErr::from_value(inst))),
                            Err(e) => Some(Err(e)),
                        };
                    }
                    Ok(ReplayLookup::Miss) => {}
                    Err(e) => return Some(Err(e)),
                }

                if inner.replay_only || !inner.can_native_cold_write {
                    // Replay-only or non-native-cold-write: check SQLite and warm cache
                    match store_ref.replay_done_fast(py, key_str, hash_str) {
                        Ok(ReplayOutcome::Hit(val)) => return Some(Ok(val.into_ptr())),
                        Ok(ReplayOutcome::Conflict(stored_hash)) => {
                            let exc = refs
                                .key_conflict_cls
                                .bind(py)
                                .call1((key_str, stored_hash, hash_str));
                            return match exc {
                                Ok(inst) => Some(Err(PyErr::from_value(inst))),
                                Err(e) => Some(Err(e)),
                            };
                        }
                        Ok(ReplayOutcome::Miss) => return None,
                        Err(e) => return Some(Err(e)),
                    }
                }

                // 2. Cache miss on native-cold-write tool: try direct INSERT claim first
                // (avoids a redundant SELECT on cold writes!). If the row already exists
                // (e.g. written by another process), try replay_done_fast to warm cache.
                let inflight_ref = inner.native_inflight.bind(py).borrow();
                if inflight_ref.get(key_str).is_some() {
                    return None; // contended in-process -> let fallback wait cleanly
                }
                let token = match store_ref.claim_direct(key_str, Some(hash_str), None, None) {
                    Ok(Some(tok)) => tok,
                    Ok(None) => {
                        drop(inflight_ref);
                        match store_ref.replay_done_fast(py, key_str, hash_str) {
                            Ok(ReplayOutcome::Hit(val)) => return Some(Ok(val.into_ptr())),
                            Ok(ReplayOutcome::Conflict(stored_hash)) => {
                                let exc = refs
                                    .key_conflict_cls
                                    .bind(py)
                                    .call1((key_str, stored_hash, hash_str));
                                return match exc {
                                    Ok(inst) => Some(Err(PyErr::from_value(inst))),
                                    Err(e) => Some(Err(e)),
                                };
                            }
                            Ok(ReplayOutcome::Miss) => return None,
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    Err(e) => return Some(Err(sqlite_err_to_py(py, e))),
                };
                let _entry = inflight_ref.register(key_str);
                drop(inflight_ref);
                drop(store_ref);

                // Push re-entry marker onto `_active` ContextVar
                let key_py = PyString::new(py, key_str);
                let finished_list = ffi::PyList_New(1);
                if finished_list.is_null() {
                    inner.native_inflight.bind(py).borrow().release(key_str);
                    return Some(Err(PyErr::fetch(py)));
                }
                let f_false = ffi::Py_False();
                ffi::Py_INCREF(f_false);
                ffi::PyList_SET_ITEM(finished_list, 0, f_false);

                let active_entry = ffi::PyTuple_New(3);
                let oid = ffi::PyLong_FromSize_t(inner.once_id);
                let kptr = key_py.as_ptr();
                ffi::Py_INCREF(kptr);
                ffi::Py_INCREF(finished_list);
                ffi::PyTuple_SET_ITEM(active_entry, 0, oid);
                ffi::PyTuple_SET_ITEM(active_entry, 1, kptr);
                ffi::PyTuple_SET_ITEM(active_entry, 2, finished_list);

                let new_active = ffi::PyTuple_New(1);
                ffi::PyTuple_SET_ITEM(new_active, 0, active_entry);
                let cvar_token = ffi::PyContextVar_Set(refs.active_cvar.as_ptr(), new_active);
                ffi::Py_DECREF(new_active);
                if cvar_token.is_null() {
                    ffi::Py_DECREF(finished_list);
                    inner.native_inflight.bind(py).borrow().release(key_str);
                    return Some(Err(PyErr::fetch(py)));
                }

                // Invoke user's tool function directly via vectorcall!
                let call_res = ffi::PyObject_Vectorcall(inner.func.as_ptr(), args, nargsf, kwnames);

                // Pop re-entry marker
                let t_true = ffi::Py_True();
                ffi::Py_INCREF(t_true);
                let _ = ffi::PyList_SetItem(finished_list, 0, t_true);
                ffi::Py_DECREF(finished_list);
                let _ = ffi::PyContextVar_Reset(refs.active_cvar.as_ptr(), cvar_token);
                ffi::Py_DECREF(cvar_token);

                if call_res.is_null() {
                    let err = PyErr::fetch(py);
                    let status = classify_error_status(py, inner, refs, &err);
                    let desc = describe_py_err(py, &err);
                    let _ = inner
                        .native_store
                        .bind(py)
                        .borrow()
                        .finish_error_direct(key_str, &token, status, Some(&desc));
                    inner.native_inflight.bind(py).borrow().release(key_str);
                    return Some(Err(err));
                }

                let res_bound = Bound::from_owned_ptr(py, call_res);
                let mut payload_str_opt: Option<String> = None;
                let ser_res = SCRATCH_OUT.with(|cell| {
                    let mut buf = cell.borrow_mut();
                    buf.clear();
                    if let Err(e) = serialize_compact_into(py, &res_bound, &mut buf) {
                        return Err(e);
                    }
                    payload_str_opt = Some(std::str::from_utf8_unchecked(&buf).to_owned());
                    Ok(())
                });

                let payload_str = match ser_res {
                    Ok(()) => payload_str_opt.unwrap(),
                    Err(ser_err) => {
                        let msg = format!(
                            "result is not JSON serializable: {}",
                            ser_err.value(py)
                        );
                        let st = inner.native_store.bind(py).borrow();
                        let _ = st.finish_error_direct(key_str, &token, "unknown", Some(&msg));
                        inner.native_inflight.bind(py).borrow().release(key_str);
                        let rec = inner.once.bind(py).call_method1("_record", (key_str, &msg));
                        return match rec {
                            Ok(r) => match refs.effect_unknown_cls.bind(py).call1((r,)) {
                                Ok(inst) => Some(Err(PyErr::from_value(inst))),
                                Err(e) => Some(Err(e)),
                            },
                            Err(e) => Some(Err(e)),
                        };
                    }
                };

                // Compute TTL expiry if configured on tool or Once instance
                let expires_at: Option<String> = match compute_expiry(py, inner, refs) {
                    Ok(exp) => exp,
                    Err(e) => {
                        inner.native_inflight.bind(py).borrow().release(key_str);
                        return Some(Err(e));
                    }
                };

                // Prepare normalized template & return value (tuples -> lists, fresh clone for mutable)
                let (template, ret_ptr) = if is_json_immutable(res_bound.as_ptr()) {
                    let p = res_bound.as_ptr();
                    ffi::Py_INCREF(p);
                    (res_bound.unbind(), p)
                } else {
                    let decoded = match parse_json_str(py, &payload_str) {
                        Ok(d) => d,
                        Err(e) => {
                            inner.native_inflight.bind(py).borrow().release(key_str);
                            return Some(Err(e));
                        }
                    };
                    let cloned = match clone_json_py(py, decoded.as_ptr()) {
                        Ok(p) => p,
                        Err(e) => {
                            inner.native_inflight.bind(py).borrow().release(key_str);
                            return Some(Err(e));
                        }
                    };
                    (decoded.unbind(), cloned)
                };

                let finish_res = inner.native_store.bind(py).borrow().finish_done_and_cache(
                    py,
                    key_str,
                    &token,
                    hash_str,
                    &payload_str,
                    expires_at.as_deref(),
                    template,
                    None,
                );
                inner.native_inflight.bind(py).borrow().release(key_str);

                match finish_res {
                    Ok(true) => Some(Ok(ret_ptr)),
                    Ok(false) => {
                        // Record was reset/taken over while call ran: log warning like Python _finish
                        let _ = inner.once.bind(py).call_method1(
                            "_log_unstored",
                            ("done", key_str),
                        );
                        Some(Ok(ret_ptr))
                    }
                    Err(e) => {
                        ffi::Py_DECREF(ret_ptr);
                        Some(Err(sqlite_err_to_py(py, e)))
                    }
                }
            }

            ToolMode::KeyFn { key_fn } => {
                // Build copied args dict in one pass (only deep-copying mutable containers)
                let copy_ptr = ffi::PyDict_New();
                if copy_ptr.is_null() {
                    return Some(Err(PyErr::fetch(py)));
                }
                for (i, p) in inner.params.iter().enumerate() {
                    if p.excluded || p.is_key_param {
                        continue;
                    }
                    let v = bound_vals[i];
                    let tp = ffi::Py_TYPE(v);
                    if tp == &raw mut ffi::PyDict_Type
                        || tp == &raw mut ffi::PyList_Type
                        || tp == &raw mut ffi::PyTuple_Type
                        || tp == &raw mut ffi::PySet_Type
                    {
                        // Delegate nested container copy to Python _copy
                        let copied = match py.import("once.core").and_then(|m| {
                            let memo = PyDict::new(py);
                            m.call_method1("_copy", (Bound::from_borrowed_ptr(py, v), memo))
                        }) {
                            Ok(c) => c.into_ptr(),
                            Err(e) => {
                                ffi::Py_DECREF(copy_ptr);
                                return Some(Err(e));
                            }
                        };
                        let rc = ffi::PyDict_SetItem(copy_ptr, p.name.as_ptr(), copied);
                        ffi::Py_DECREF(copied);
                        if rc != 0 {
                            ffi::Py_DECREF(copy_ptr);
                            return Some(Err(PyErr::fetch(py)));
                        }
                    } else if ffi::PyDict_SetItem(copy_ptr, p.name.as_ptr(), v) != 0 {
                        ffi::Py_DECREF(copy_ptr);
                        return Some(Err(PyErr::fetch(py)));
                    }
                }
                let key_val_ptr = ffi::PyObject_CallOneArg(key_fn.as_ptr(), copy_ptr);
                ffi::Py_DECREF(copy_ptr);
                if key_val_ptr.is_null() {
                    ffi::PyErr_Clear();
                    return None; // let fallback raise formatted ValueError
                }
                let key_val = Bound::from_owned_ptr(py, key_val_ptr);
                if key_val.is_none() {
                    return None;
                }
                // Check non-empty for str/list/tuple/dict
                let kv_ptr = key_val.as_ptr();
                if (ffi::PyUnicode_Check(kv_ptr) != 0 && ffi::PyUnicode_GET_LENGTH(kv_ptr) == 0)
                    || (ffi::PyList_Check(kv_ptr) != 0 && ffi::PyList_GET_SIZE(kv_ptr) == 0)
                    || (ffi::PyTuple_Check(kv_ptr) != 0 && ffi::PyTuple_GET_SIZE(kv_ptr) == 0)
                    || (ffi::PyDict_Check(kv_ptr) != 0 && ffi::PyDict_Size(kv_ptr) == 0)
                {
                    return None;
                }

                let mut key_hex = [0u8; 64];
                let mut hash_hex = [0u8; 64];
                let explicit_key_str = match explicit_key_ptr {
                    Some(ek) => match py_str_as_utf8(ek) {
                        Some(s) => Some(s),
                        None => return None,
                    },
                    None => None,
                };

                let ok = SCRATCH_ARGS.with(|cell| {
                    let mut val_buf = cell.borrow_mut();
                    val_buf.clear();
                    if serialize_canonical_into(py, &key_val, &mut val_buf).is_err() {
                        return false;
                    }
                    hash_hex = sha256_hex_slices(&[
                        br#"{"key":"#,
                        &val_buf,
                        br#","tool":"#,
                        &inner.tool_json,
                        b"}",
                    ]);
                    if explicit_key_str.is_none() {
                        return SCRATCH_SCOPE.with(|scell| {
                            let mut sbuf = scell.borrow_mut();
                            if !read_scope_json_into(refs, &mut sbuf) {
                                return false;
                            }
                            key_hex = sha256_hex_slices(&[
                                b"[",
                                &inner.tool_json,
                                br#",{"key":"#,
                                &val_buf,
                                b"},",
                                &sbuf,
                                b"]",
                            ]);
                            true
                        });
                    }
                    true
                });
                if !ok {
                    return None;
                }

                let key_str = explicit_key_str
                    .unwrap_or_else(|| std::str::from_utf8_unchecked(&key_hex));
                let hash_str = std::str::from_utf8_unchecked(&hash_hex);
                let store_ref = inner.native_store.bind(py).borrow();
                match store_ref.replay_done_fast(py, key_str, hash_str) {
                    Ok(ReplayOutcome::Hit(val)) => Some(Ok(val.into_ptr())),
                    Ok(ReplayOutcome::Conflict(stored_hash)) => {
                        let exc = refs
                            .key_conflict_cls
                            .bind(py)
                            .call1((key_str, stored_hash, hash_str));
                        match exc {
                            Ok(inst) => Some(Err(PyErr::from_value(inst))),
                            Err(e) => Some(Err(e)),
                        }
                    }
                    Ok(ReplayOutcome::Miss) => {
                        // key_fn already ran once: pass precomputed (key, hash) to fallback
                        // so key_fn is NEVER invoked twice for the same call!
                        if let Some(ref pf) = inner.precomputed_fallback {
                            drop(store_ref);
                            let args_tup = PyTuple::new(
                                py,
                                (0..nargs).map(|i| Bound::from_borrowed_ptr(py, *args.add(i))),
                            );
                            let args_tup = match args_tup {
                                Ok(t) => t,
                                Err(e) => return Some(Err(e)),
                            };
                            let kw_dict = PyDict::new(py);
                            if !kwnames.is_null() {
                                let nkw = ffi::PyTuple_GET_SIZE(kwnames) as usize;
                                for j in 0..nkw {
                                    let k = Bound::from_borrowed_ptr(
                                        py,
                                        ffi::PyTuple_GET_ITEM(kwnames, j as ffi::Py_ssize_t),
                                    );
                                    let v = Bound::from_borrowed_ptr(py, *args.add(nargs + j));
                                    if let Err(e) = kw_dict.set_item(k, v) {
                                        return Some(Err(e));
                                    }
                                }
                            }
                            let res = pf.bind(py).call1((key_str, hash_str, args_tup, kw_dict));
                            return Some(res.map(|b| b.into_ptr()));
                        }
                        None
                    }
                    Err(e) => Some(Err(e)),
                }
            }

            ToolMode::Intent(intent) => {
                let mut key_hex = [0u8; 64];
                let mut hash_hex = [0u8; 64];
                let explicit_key_str = match explicit_key_ptr {
                    Some(ek) => match py_str_as_utf8(ek) {
                        Some(s) => Some(s),
                        None => return None,
                    },
                    None => None,
                };

                // Normalize id fields and serialize canonical `ident_json` directly
                let ok = SCRATCH_ARGS.with(|cell| {
                    let mut id_buf = cell.borrow_mut();
                    id_buf.clear();
                    id_buf.push(b'{');
                    let mut markers = SmallVec::new();
                    for idf in &intent.id_fields {
                        let raw_val = bound_vals[idf.param_idx];
                        let norm_owned: Option<*mut ffi::PyObject> = match &idf.normalizer {
                            IdNormalizer::Keep => None,
                            IdNormalizer::Str => {
                                if ffi::Py_TYPE(raw_val) == &raw mut ffi::PyUnicode_Type {
                                    None // str(str) is identity!
                                } else {
                                    let s = ffi::PyObject_Str(raw_val);
                                    if s.is_null() {
                                        ffi::PyErr_Clear();
                                        return false;
                                    }
                                    Some(s)
                                }
                            }
                            IdNormalizer::Callable(norm_fn) => {
                                let res = ffi::PyObject_CallOneArg(norm_fn.as_ptr(), raw_val);
                                if res.is_null() {
                                    ffi::PyErr_Clear();
                                    return false;
                                }
                                Some(res)
                            }
                        };
                        let val_ptr = norm_owned.unwrap_or(raw_val);
                        if val_ptr == ffi::Py_None() {
                            if let Some(p) = norm_owned {
                                ffi::Py_DECREF(p);
                            }
                            return false;
                        }
                        id_buf.extend_from_slice(&idf.key_prefix);
                        let wr = write_value(py, val_ptr, &mut id_buf, true, true, &mut markers);
                        if let Some(p) = norm_owned {
                            ffi::Py_DECREF(p);
                        }
                        if wr.is_err() {
                            return false;
                        }
                    }
                    id_buf.push(b'}');

                    hash_hex = sha256_hex_slices(&[
                        br#"{"id":"#,
                        &id_buf,
                        br#","intent":"#,
                        &intent.tag_json,
                        b"}",
                    ]);
                    if explicit_key_str.is_none() {
                        return SCRATCH_SCOPE.with(|scell| {
                            let mut sbuf = scell.borrow_mut();
                            if !read_scope_json_into(refs, &mut sbuf) {
                                return false;
                            }
                            key_hex = sha256_hex_slices(&[
                                b"[",
                                &intent.tag_json,
                                br#",{"id":"#,
                                &id_buf,
                                b"},",
                                &sbuf,
                                b"]",
                            ]);
                            true
                        });
                    }
                    true
                });
                if !ok {
                    return None;
                }

                let key_str = explicit_key_str
                    .unwrap_or_else(|| std::str::from_utf8_unchecked(&key_hex));
                let hash_str = std::str::from_utf8_unchecked(&hash_hex);
                let store_ref = inner.native_store.bind(py).borrow();
                match store_ref.replay_intent_done_fast(py, key_str, hash_str) {
                    Ok(IntentReplayOutcome::Hit(val, Some(stored_compared))) => {
                        let stored_dict = stored_compared.as_ptr();
                        if ffi::PyDict_Check(stored_dict) == 0
                            || ffi::PyDict_Size(stored_dict) as usize != intent.compared_fields.len()
                        {
                            return None; // missing/extra stored fields -> fallback builds exact KeyConflict
                        }
                        for cf in &intent.compared_fields {
                            let stored_val = ffi::PyDict_GetItem(stored_dict, cf.name.as_ptr());
                            if stored_val.is_null() {
                                return None;
                            }
                            let new_val = bound_vals[cf.param_idx];
                            // Verify new_val is JSON serializable / matches matcher
                            let matched = match &cf.matcher {
                                CompiledMatcher::Exact => {
                                    // Must be JSON serializable AND equal
                                    py_same_json(py, stored_val, new_val)
                                }
                                CompiledMatcher::Within { abs_tol, pct_tol } => {
                                    if let (Some(sv), Some(nv)) =
                                        (py_as_number_f64(stored_val), py_as_number_f64(new_val))
                                    {
                                        if sv.is_finite() && nv.is_finite() {
                                            let a = abs_tol.unwrap_or(0.0);
                                            let p = match pct_tol {
                                                None => 0.0,
                                                Some(pct) => (pct / 100.0) * sv.abs(),
                                            };
                                            (nv - sv).abs() <= a.max(p)
                                        } else {
                                            false
                                        }
                                    } else {
                                        py_same_json(py, stored_val, new_val)
                                    }
                                }
                                CompiledMatcher::Callable(mfn) => {
                                    // First ensure new_val is JSON-serializable (as _prepare requires)
                                    let mut tmp = Vec::with_capacity(32);
                                    let mut m = SmallVec::new();
                                    if write_value(py, new_val, &mut tmp, true, true, &mut m)
                                        .is_err()
                                    {
                                        return None;
                                    }
                                    let new_decoded = match parse_json_str(
                                        py,
                                        std::str::from_utf8_unchecked(&tmp),
                                    ) {
                                        Ok(d) => d,
                                        Err(_) => return None,
                                    };
                                    let r = mfn.bind(py).call1((
                                        Bound::from_borrowed_ptr(py, stored_val),
                                        new_decoded,
                                    ));
                                    match r {
                                        Ok(obj) => obj.is_truthy().unwrap_or(false),
                                        Err(_) => return None,
                                    }
                                }
                            };
                            if !matched {
                                // Delegate to fallback so exact KeyConflict detail string is produced
                                return None;
                            }
                        }
                        Some(Ok(val.into_ptr()))
                    }
                    Ok(IntentReplayOutcome::Hit(_, None)) => None,
                    Ok(IntentReplayOutcome::Conflict(_)) => None,
                    Ok(IntentReplayOutcome::Miss) => None,
                    Err(e) => Some(Err(e)),
                }
            }
        }
    }
}

unsafe fn classify_error_status(
    py: Python<'_>,
    inner: &FastToolInner,
    refs: &RuntimeRefs,
    err: &PyErr,
) -> &'static str {
    let exc_val = err.value(py);
    if !exc_val.is_instance_of::<pyo3::exceptions::PyException>() {
        return "unknown";
    }
    if let Ok(unknown_on) = inner.once.bind(py).getattr(refs.s_unknown_on.bind(py)) {
        if let Ok(true) = exc_val.is_instance(&unknown_on) {
            return "unknown";
        }
    }
    "failed"
}

fn describe_py_err(py: Python<'_>, err: &PyErr) -> String {
    let val = err.value(py);
    let ty_name = val
        .get_type()
        .name()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "Exception".to_owned());
    let msg = val.str().map(|s| s.to_string()).unwrap_or_default();
    format!("{ty_name}: {msg}")
}

fn compute_expiry(
    py: Python<'_>,
    inner: &FastToolInner,
    refs: &RuntimeRefs,
) -> PyResult<Option<String>> {
    let ttl = match inner.tool_ttl {
        Some(t) => Some(t),
        None => {
            let v = inner.once.bind(py).getattr(refs.s_ttl.bind(py))?;
            if v.is_none() {
                None
            } else {
                Some(v.extract::<f64>()?)
            }
        }
    };
    match ttl {
        None => Ok(None),
        Some(t) if t.is_infinite() => Ok(None),
        Some(t) => Ok(expiry_iso(t)),
    }
}

// ============================================================================
// Custom CPython PyTypeObject with native vectorcall + __dict__ + __get__
// ============================================================================

#[repr(C)]
struct FastToolObject {
    ob_base: ffi::PyObject,
    vectorcall: ffi::vectorcallfunc,
    dict: *mut ffi::PyObject,
    inner: *mut FastToolInner,
}

unsafe extern "C" fn fast_tool_vectorcall(
    callable: *mut ffi::PyObject,
    args: *const *mut ffi::PyObject,
    nargsf: usize,
    kwnames: *mut ffi::PyObject,
) -> *mut ffi::PyObject {
    unsafe {
        let py = Python::assume_attached();
        let obj = &*(callable as *const FastToolObject);
        let inner = &*obj.inner;
        let refs = match runtime_refs(py) {
            Ok(r) => r,
            Err(e) => {
                e.restore(py);
                return ptr::null_mut();
            }
        };
        if let Some(res) = try_fast_call(py, inner, refs, args, nargsf, kwnames) {
            return match res {
                Ok(ptr) => ptr,
                Err(e) => {
                    e.restore(py);
                    ptr::null_mut()
                }
            };
        }
        if inner.replay_only {
            let miss = refs.miss_sentinel.as_ptr();
            ffi::Py_INCREF(miss);
            return miss;
        }
        ffi::PyObject_Vectorcall(inner.fallback.as_ptr(), args, nargsf, kwnames)
    }
}

unsafe extern "C" fn fast_tool_descr_get(
    self_obj: *mut ffi::PyObject,
    obj: *mut ffi::PyObject,
    _tp: *mut ffi::PyObject,
) -> *mut ffi::PyObject {
    unsafe {
        if obj.is_null() || obj == ffi::Py_None() {
            ffi::Py_INCREF(self_obj);
            return self_obj;
        }
        let py = Python::assume_attached();
        let types_mod = match py.import("types") {
            Ok(m) => m,
            Err(e) => {
                e.restore(py);
                return ptr::null_mut();
            }
        };
        let method_type = match types_mod.getattr("MethodType") {
            Ok(m) => m,
            Err(e) => {
                e.restore(py);
                return ptr::null_mut();
            }
        };
        let self_b = Bound::from_borrowed_ptr(py, self_obj);
        let obj_b = Bound::from_borrowed_ptr(py, obj);
        match method_type.call1((self_b, obj_b)) {
            Ok(bound_m) => bound_m.into_ptr(),
            Err(e) => {
                e.restore(py);
                ptr::null_mut()
            }
        }
    }
}

unsafe extern "C" fn fast_tool_dealloc(self_obj: *mut ffi::PyObject) {
    unsafe {
        let obj = &mut *(self_obj as *mut FastToolObject);
        if !obj.inner.is_null() {
            drop(Box::from_raw(obj.inner));
            obj.inner = ptr::null_mut();
        }
        ffi::Py_XDECREF(obj.dict);
        obj.dict = ptr::null_mut();
        let tp = ffi::Py_TYPE(self_obj);
        if let Some(free_fn) = (*tp).tp_free {
            free_fn(self_obj as *mut c_void);
        }
    }
}

static mut FAST_TOOL_GETSET: [ffi::PyGetSetDef; 2] = [
    ffi::PyGetSetDef {
        name: c"__dict__".as_ptr(),
        get: Some(ffi::PyObject_GenericGetDict),
        set: Some(ffi::PyObject_GenericSetDict),
        doc: ptr::null(),
        closure: ptr::null_mut(),
    },
    ffi::PyGetSetDef {
        name: ptr::null(),
        get: None,
        set: None,
        doc: ptr::null(),
        closure: ptr::null_mut(),
    },
];

static mut FAST_TOOL_TYPE: ffi::PyTypeObject = unsafe {
    let mut tp: ffi::PyTypeObject = std::mem::zeroed();
    tp.tp_name = c"once._native.FastTool".as_ptr();
    tp.tp_basicsize = std::mem::size_of::<FastToolObject>() as ffi::Py_ssize_t;
    tp.tp_dealloc = Some(fast_tool_dealloc);
    tp.tp_vectorcall_offset = offset_of!(FastToolObject, vectorcall) as ffi::Py_ssize_t;
    tp.tp_call = Some(ffi::PyVectorcall_Call);
    tp.tp_getset = &raw mut FAST_TOOL_GETSET as *mut ffi::PyGetSetDef;
    tp.tp_descr_get = Some(fast_tool_descr_get);
    tp.tp_dictoffset = offset_of!(FastToolObject, dict) as ffi::Py_ssize_t;
    tp
};

static FAST_TOOL_READY: std::sync::Once = std::sync::Once::new();

fn ensure_fast_tool_type() -> PyResult<*mut ffi::PyTypeObject> {
    let mut ok = true;
    FAST_TOOL_READY.call_once(|| unsafe {
        FAST_TOOL_TYPE.tp_flags =
            (ffi::Py_TPFLAGS_DEFAULT | ffi::Py_TPFLAGS_HAVE_VECTORCALL).into();
        if ffi::PyType_Ready(&raw mut FAST_TOOL_TYPE) < 0 {
            ok = false;
        }
    });
    if !ok {
        return Err(PyValueError::new_err("failed to initialize FastTool type"));
    }
    Ok(&raw mut FAST_TOOL_TYPE)
}

/// Return the unique `_MISS` sentinel object used by replay-only async checkers.
#[pyfunction]
pub fn miss_sentinel(py: Python<'_>) -> PyResult<Py<PyAny>> {
    Ok(runtime_refs(py)?.miss_sentinel.clone_ref(py))
}

/// Build a native CPython `vectorcall` tool wrapper (`FastTool`).
#[pyfunction]
#[pyo3(signature = (
    once,
    py_store,
    native_store,
    native_inflight,
    func,
    fallback,
    tool_json,
    param_specs,
    n_pos,
    key_param_idx,
    tool_ttl,
    can_native_cold_write,
    replay_only,
    key_fn=None,
    intent_spec=None,
    precomputed_fallback=None,
))]
#[allow(clippy::too_many_arguments)]
pub fn make_fast_tool<'py>(
    py: Python<'py>,
    once: &Bound<'py, PyAny>,
    py_store: &Bound<'py, PyAny>,
    native_store: &Bound<'py, NativeSQLiteStore>,
    native_inflight: &Bound<'py, NativeInFlight>,
    func: &Bound<'py, PyAny>,
    fallback: &Bound<'py, PyAny>,
    tool_json: &str,
    param_specs: &Bound<'py, PyTuple>,
    n_pos: usize,
    key_param_idx: Option<usize>,
    tool_ttl: Option<f64>,
    can_native_cold_write: bool,
    replay_only: bool,
    key_fn: Option<&Bound<'py, PyAny>>,
    intent_spec: Option<&Bound<'py, PyTuple>>,
    precomputed_fallback: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let _ = runtime_refs(py)?;
    let tp = ensure_fast_tool_type()?;

    // Parse param_specs: tuple of (name: str, has_default: bool, default_val: Any, excluded: bool, is_key_param: bool)
    let mut params: Vec<ParamInfo> = Vec::with_capacity(param_specs.len());
    for item in param_specs.iter() {
        let tup = item.cast::<PyTuple>()?;
        let name_str: Bound<'py, PyString> = tup.get_item(0)?.cast_into()?;
        let has_default: bool = tup.get_item(1)?.extract()?;
        let default_obj = tup.get_item(2)?;
        let excluded: bool = tup.get_item(3)?.extract()?;
        let is_key_param: bool = tup.get_item(4)?.extract()?;

        let (default_val, default_json) = if has_default {
            let mut dj = Vec::new();
            let dj_opt = if serialize_canonical_into(py, &default_obj, &mut dj).is_ok() {
                Some(dj)
            } else {
                None
            };
            (Some(default_obj.unbind()), dj_opt)
        } else {
            (None, None)
        };

        params.push(ParamInfo {
            name: PyString::intern(py, name_str.to_str()?).unbind(),
            sorted_key_prefix: Vec::new(),
            default_val,
            default_json,
            excluded,
            is_key_param,
        });
    }

    let mode = if let Some(spec) = intent_spec {
        // intent_spec = (tag_json, id_specs, compared_specs)
        // id_specs = tuple of (param_idx, name, norm_kind, norm_fn)
        // compared_specs = tuple of (param_idx, name, matcher_kind, abs_tol, pct_tol, matcher_fn)
        let tag_json: String = spec.get_item(0)?.extract()?;
        let id_specs_obj = spec.get_item(1)?;
        let id_specs = id_specs_obj.cast::<PyTuple>()?;
        let cmp_specs_obj = spec.get_item(2)?;
        let cmp_specs = cmp_specs_obj.cast::<PyTuple>()?;

        let mut id_entries: Vec<(String, usize, IdNormalizer)> = Vec::with_capacity(id_specs.len());
        for entry in id_specs.iter() {
            let et = entry.cast::<PyTuple>()?;
            let pidx: usize = et.get_item(0)?.extract()?;
            let pname: String = et.get_item(1)?.extract()?;
            let kind: i32 = et.get_item(2)?.extract()?;
            let nfn = et.get_item(3)?;
            let normalizer = match kind {
                0 => IdNormalizer::Keep,
                1 => IdNormalizer::Str,
                _ => IdNormalizer::Callable(nfn.unbind()),
            };
            id_entries.push((pname, pidx, normalizer));
        }
        // Sort id fields by canonical Python string order
        id_entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut id_fields = Vec::with_capacity(id_entries.len());
        for (i, (pname, pidx, normalizer)) in id_entries.into_iter().enumerate() {
            let mut prefix = Vec::new();
            if i > 0 {
                prefix.push(b',');
            }
            let ppy = PyString::new(py, &pname);
            unsafe { write_py_str(ppy.as_ptr(), &mut prefix, true) };
            prefix.push(b':');
            id_fields.push(IntentIdField {
                param_idx: pidx,
                key_prefix: prefix,
                normalizer,
            });
        }

        let mut compared_fields = Vec::with_capacity(cmp_specs.len());
        for entry in cmp_specs.iter() {
            let et = entry.cast::<PyTuple>()?;
            let pidx: usize = et.get_item(0)?.extract()?;
            let pname: String = et.get_item(1)?.extract()?;
            let mkind: i32 = et.get_item(2)?.extract()?;
            let abs_tol: Option<f64> = et.get_item(3)?.extract()?;
            let pct_tol: Option<f64> = et.get_item(4)?.extract()?;
            let mfn = et.get_item(5)?;
            let matcher = match mkind {
                0 => CompiledMatcher::Exact,
                1 => CompiledMatcher::Within { abs_tol, pct_tol },
                _ => CompiledMatcher::Callable(mfn.unbind()),
            };
            compared_fields.push(IntentComparedField {
                param_idx: pidx,
                name: PyString::intern(py, &pname).unbind(),
                matcher,
            });
        }

        ToolMode::Intent(CompiledIntent {
            tag_json: tag_json.into_bytes(),
            id_fields,
            compared_fields,
        })
    } else if let Some(kf) = key_fn {
        ToolMode::KeyFn {
            key_fn: kf.clone().unbind(),
        }
    } else {
        // Pre-sort parameter indices by Python string order and pre-encode JSON key prefixes!
        let mut sorted: Vec<(String, usize)> = Vec::new();
        for (idx, p) in params.iter().enumerate() {
            if !p.excluded && !p.is_key_param {
                let s = p.name.bind(py).to_str()?.to_owned();
                sorted.push((s, idx));
            }
        }
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut sorted_indices = Vec::with_capacity(sorted.len());
        for (pos, (_, idx)) in sorted.into_iter().enumerate() {
            let mut prefix = Vec::new();
            if pos > 0 {
                prefix.push(b',');
            }
            unsafe { write_py_str(params[idx].name.as_ptr(), &mut prefix, true) };
            prefix.push(b':');
            params[idx].sorted_key_prefix = prefix;
            sorted_indices.push(idx);
        }
        ToolMode::Standard { sorted_indices }
    };

    let inner = Box::new(FastToolInner {
        once: once.clone().unbind(),
        once_id: once.as_ptr() as usize,
        py_store: py_store.clone().unbind(),
        native_store: native_store.clone().unbind(),
        native_inflight: native_inflight.clone().unbind(),
        func: func.clone().unbind(),
        fallback: fallback.clone().unbind(),
        precomputed_fallback: precomputed_fallback.map(|f| f.clone().unbind()),
        tool_json: tool_json.as_bytes().to_vec(),
        params,
        n_pos,
        key_param_idx,
        tool_ttl,
        can_native_cold_write,
        replay_only,
        mode,
    });

    unsafe {
        let alloc_fn = (*tp)
            .tp_alloc
            .ok_or_else(|| PyTypeError::new_err("FastTool missing tp_alloc"))?;
        let raw = alloc_fn(tp, 0) as *mut FastToolObject;
        if raw.is_null() {
            return Err(PyErr::fetch(py));
        }
        (*raw).vectorcall = fast_tool_vectorcall;
        (*raw).dict = ffi::PyDict_New();
        if (*raw).dict.is_null() {
            drop(inner);
            ffi::Py_DECREF(raw as *mut ffi::PyObject);
            return Err(PyErr::fetch(py));
        }
        (*raw).inner = Box::into_raw(inner);
        Ok(Bound::from_owned_ptr(py, raw as *mut ffi::PyObject))
    }
}

/// Expose `hex64_to_pystring` usage check suppression
#[allow(dead_code)]
fn _keep_imports() {
    let _ = hex64_to_pystring;
}
