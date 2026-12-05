//! Hardware-accelerated SHA-256 idempotency keys and argument hashes.

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};
use sha2::{Digest, Sha256};

use crate::json::{serialize_canonical_into, write_py_str};

const HEX: &[u8; 16] = b"0123456789abcdef";

#[inline]
pub fn sha256_hex_buf(digest: &[u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &b) in digest.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    out
}

#[inline]
pub fn sha256_hex_bytes(data: &[u8]) -> [u8; 64] {
    let digest: [u8; 32] = Sha256::digest(data).into();
    sha256_hex_buf(&digest)
}

#[inline]
pub fn sha256_hex_slices(slices: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha256::new();
    for s in slices {
        hasher.update(s);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    sha256_hex_buf(&digest)
}

#[inline]
pub fn hex64_to_pystring<'py>(py: Python<'py>, hex: &[u8; 64]) -> Bound<'py, PyString> {
    // SAFETY: hex contains only ASCII lowercase hex digits.
    let s = unsafe { std::str::from_utf8_unchecked(hex) };
    PyString::new(py, s)
}

/// Ensure any `Mapping` is serialized as a `dict` (fast-path exact `dict`).
#[inline]
fn serialize_mapping_into(
    py: Python<'_>,
    args: &Bound<'_, PyAny>,
    out: &mut Vec<u8>,
) -> PyResult<()> {
    if unsafe { ffi::PyDict_Check(args.as_ptr()) != 0 } {
        return serialize_canonical_into(py, args, out);
    }
    let dict = PyDict::new(py);
    dict.call_method1("update", (args,))?;
    serialize_canonical_into(py, dict.as_any(), out)
}

/// `args_hash(args: Mapping[str, Any]) -> str`
#[pyfunction]
pub fn args_hash<'py>(
    py: Python<'py>,
    args: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyString>> {
    let mut buf = Vec::with_capacity(128);
    serialize_mapping_into(py, args, &mut buf)?;
    let hex = sha256_hex_bytes(&buf);
    Ok(hex64_to_pystring(py, &hex))
}

/// `make_key(tool_name: str, args: Mapping[str, Any], scope: str | None = None) -> str`
#[pyfunction]
#[pyo3(signature = (tool_name, args, scope=None))]
pub fn make_key<'py>(
    py: Python<'py>,
    tool_name: &Bound<'py, PyString>,
    args: &Bound<'py, PyAny>,
    scope: Option<&Bound<'py, PyString>>,
) -> PyResult<Bound<'py, PyString>> {
    let mut buf = Vec::with_capacity(160);
    buf.push(b'[');
    unsafe { write_py_str(tool_name.as_ptr(), &mut buf, true) };
    buf.push(b',');
    serialize_mapping_into(py, args, &mut buf)?;
    buf.push(b',');
    match scope {
        None => buf.extend_from_slice(b"null"),
        Some(sc) => unsafe { write_py_str(sc.as_ptr(), &mut buf, true) },
    }
    buf.push(b']');
    let hex = sha256_hex_bytes(&buf);
    Ok(hex64_to_pystring(py, &hex))
}

/// `key_and_hash_from_json(tool_json, args_json, scope, explicit_key) -> (key, args_hash)`
#[pyfunction]
pub fn key_and_hash_from_json<'py>(
    py: Python<'py>,
    tool_json: &str,
    args_json: &str,
    scope: Option<&Bound<'py, PyString>>,
    explicit_key: Option<&Bound<'py, PyString>>,
) -> (Bound<'py, PyString>, Bound<'py, PyString>) {
    let h_hex = sha256_hex_slices(&[
        br#"{"args":"#,
        args_json.as_bytes(),
        br#","tool":"#,
        tool_json.as_bytes(),
        b"}",
    ]);
    let h_py = hex64_to_pystring(py, &h_hex);

    if let Some(ek) = explicit_key {
        return (ek.clone(), h_py);
    }

    let mut scope_buf = Vec::new();
    let scope_bytes: &[u8] = match scope {
        None => b"null",
        Some(sc) => {
            unsafe { write_py_str(sc.as_ptr(), &mut scope_buf, true) };
            &scope_buf
        }
    };
    let k_hex = sha256_hex_slices(&[
        b"[",
        tool_json.as_bytes(),
        b",",
        args_json.as_bytes(),
        b",",
        scope_bytes,
        b"]",
    ]);
    (hex64_to_pystring(py, &k_hex), h_py)
}

/// Single-pass serialize `call_args` in Rust and compute `(key, args_hash)` directly
/// without allocating an intermediate Python `args_json` string.
#[pyfunction]
pub fn key_and_hash_for_call<'py>(
    py: Python<'py>,
    tool_json: &str,
    call_args: &Bound<'py, PyAny>,
    scope: Option<&Bound<'py, PyString>>,
    explicit_key: Option<&Bound<'py, PyString>>,
) -> PyResult<(Bound<'py, PyString>, Bound<'py, PyString>)> {
    let mut args_buf = Vec::with_capacity(128);
    serialize_canonical_into(py, call_args, &mut args_buf)?;

    let h_hex = sha256_hex_slices(&[
        br#"{"args":"#,
        &args_buf,
        br#","tool":"#,
        tool_json.as_bytes(),
        b"}",
    ]);
    let h_py = hex64_to_pystring(py, &h_hex);

    if let Some(ek) = explicit_key {
        return Ok((ek.clone(), h_py));
    }

    let mut scope_buf = Vec::new();
    let scope_bytes: &[u8] = match scope {
        None => b"null",
        Some(sc) => {
            unsafe { write_py_str(sc.as_ptr(), &mut scope_buf, true) };
            &scope_buf
        }
    };
    let k_hex = sha256_hex_slices(&[
        b"[",
        tool_json.as_bytes(),
        b",",
        &args_buf,
        b",",
        scope_bytes,
        b"]",
    ]);
    Ok((hex64_to_pystring(py, &k_hex), h_py))
}
