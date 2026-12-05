//! Native Rust extension module `once._native`.

mod hash;
mod json;
mod store;
mod time_fmt;
mod tool;
mod wal_cache;

use pyo3::exceptions::PyOverflowError;
use pyo3::prelude::*;

#[pyfunction]
fn now_iso() -> String {
    time_fmt::now_iso()
}

#[pyfunction]
fn expiry_iso(ttl: f64) -> PyResult<String> {
    time_fmt::expiry_iso(ttl)
        .ok_or_else(|| PyOverflowError::new_err("date value out of range"))
}

#[pyfunction]
fn age_seconds(ts: &str) -> Option<f64> {
    time_fmt::parse_utc_us(ts).map(|then| (time_fmt::now_us() - then) as f64 / 1_000_000.0)
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(json::canonical_json, m)?)?;
    m.add_function(wrap_pyfunction!(json::fast_dumps, m)?)?;
    m.add_function(wrap_pyfunction!(json::fast_loads, m)?)?;
    m.add_function(wrap_pyfunction!(hash::args_hash, m)?)?;
    m.add_function(wrap_pyfunction!(hash::make_key, m)?)?;
    m.add_function(wrap_pyfunction!(hash::key_and_hash_from_json, m)?)?;
    m.add_function(wrap_pyfunction!(hash::key_and_hash_for_call, m)?)?;
    m.add_function(wrap_pyfunction!(now_iso, m)?)?;
    m.add_function(wrap_pyfunction!(expiry_iso, m)?)?;
    m.add_function(wrap_pyfunction!(age_seconds, m)?)?;
    m.add_function(wrap_pyfunction!(tool::make_fast_tool, m)?)?;
    m.add_function(wrap_pyfunction!(tool::miss_sentinel, m)?)?;
    m.add_class::<store::NativeSQLiteStore>()?;
    m.add_class::<tool::NativeInFlight>()?;
    Ok(())
}
