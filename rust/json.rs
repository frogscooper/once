//! Direct CPython C-API JSON serialization and deserialization.
//!
//! `write_canonical_json` matches Python's:
//!   `json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False)`
//! byte-for-byte, including lone surrogates, arbitrary-precision ints, `-0.0`,
//! and Unicode code-point key sorting.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyString};
use smallvec::SmallVec;

struct RichTypes {
    uuid_cls: Py<PyAny>,
    date_cls: Py<PyAny>,
    time_cls: Py<PyAny>,
    decimal_cls: Py<PyAny>,
    path_cls: Py<PyAny>,
    enum_cls: Py<PyAny>,
}

static RICH_TYPES: PyOnceLock<RichTypes> = PyOnceLock::new();

fn rich_types(py: Python<'_>) -> PyResult<&'static RichTypes> {
    RICH_TYPES.get_or_try_init(py, || {
        let uuid_cls = py.import("uuid")?.getattr("UUID")?.unbind();
        let dt_mod = py.import("datetime")?;
        let date_cls = dt_mod.getattr("date")?.unbind();
        let time_cls = dt_mod.getattr("time")?.unbind();
        let decimal_cls = py.import("decimal")?.getattr("Decimal")?.unbind();
        let path_cls = py.import("pathlib")?.getattr("PurePath")?.unbind();
        let enum_cls = py.import("enum")?.getattr("Enum")?.unbind();
        Ok(RichTypes {
            uuid_cls,
            date_cls,
            time_cls,
            decimal_cls,
            path_cls,
            enum_cls,
        })
    })
}

const HEX: &[u8; 16] = b"0123456789abcdef";
const MAX_DEPTH: usize = 512;

#[inline]
fn write_hex4(out: &mut Vec<u8>, code: u32) {
    out.extend_from_slice(&[
        b'\\',
        b'u',
        HEX[((code >> 12) & 0xf) as usize],
        HEX[((code >> 8) & 0xf) as usize],
        HEX[((code >> 4) & 0xf) as usize],
        HEX[(code & 0xf) as usize],
    ]);
}

#[inline]
fn write_escaped_byte(out: &mut Vec<u8>, b: u8) {
    match b {
        b'"' => out.extend_from_slice(b"\\\""),
        b'\\' => out.extend_from_slice(b"\\\\"),
        0x08 => out.extend_from_slice(b"\\b"),
        0x0c => out.extend_from_slice(b"\\f"),
        b'\n' => out.extend_from_slice(b"\\n"),
        b'\r' => out.extend_from_slice(b"\\r"),
        b'\t' => out.extend_from_slice(b"\\t"),
        _ => write_hex4(out, b as u32),
    }
}

/// Write a Python `str` (`PyUnicodeObject*`) as a JSON ASCII string literal.
///
/// # Safety
/// `ptr` must be a valid `PyUnicodeObject*` with the GIL held.
#[inline]
pub unsafe fn write_py_str(ptr: *mut ffi::PyObject, out: &mut Vec<u8>, ensure_ascii: bool) {
    unsafe {
        let len = ffi::PyUnicode_GET_LENGTH(ptr) as usize;
        let kind = ffi::PyUnicode_KIND(ptr);
        let data = ffi::PyUnicode_DATA(ptr);

        out.push(b'"');
        match kind {
            ffi::PyUnicode_1BYTE_KIND => {
                let slice = std::slice::from_raw_parts(data as *const u8, len);
                let mut start = 0;
                for (i, &b) in slice.iter().enumerate() {
                    if b >= 0x20 && b <= 0x7e && b != b'"' && b != b'\\' {
                        continue;
                    }
                    if i > start {
                        out.extend_from_slice(&slice[start..i]);
                    }
                    if !ensure_ascii && b >= 0x80 {
                        // Latin-1 code point 0x80..=0xff -> 2-byte UTF-8
                        out.push(0xc0 | (b >> 6));
                        out.push(0x80 | (b & 0x3f));
                    } else {
                        write_escaped_byte(out, b);
                    }
                    start = i + 1;
                }
                if start < len {
                    out.extend_from_slice(&slice[start..len]);
                }
            }
            ffi::PyUnicode_2BYTE_KIND => {
                let slice = std::slice::from_raw_parts(data as *const u16, len);
                for &c in slice {
                    if c >= 0x20 && c <= 0x7e && c != b'"' as u16 && c != b'\\' as u16 {
                        out.push(c as u8);
                    } else if c < 0x80 {
                        write_escaped_byte(out, c as u8);
                    } else if !ensure_ascii && !(0xd800..=0xdfff).contains(&c) {
                        let ch = char::from_u32(c as u32).unwrap();
                        let mut utf8 = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
                    } else {
                        write_hex4(out, c as u32);
                    }
                }
            }
            ffi::PyUnicode_4BYTE_KIND => {
                let slice = std::slice::from_raw_parts(data as *const u32, len);
                for &c in slice {
                    if c >= 0x20 && c <= 0x7e && c != b'"' as u32 && c != b'\\' as u32 {
                        out.push(c as u8);
                    } else if c < 0x80 {
                        write_escaped_byte(out, c as u8);
                    } else if !ensure_ascii && !(0xd800..=0xdfff).contains(&c) {
                        if let Some(ch) = char::from_u32(c) {
                            let mut utf8 = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
                        } else {
                            write_hex4(out, c);
                        }
                    } else if c <= 0xffff {
                        write_hex4(out, c);
                    } else {
                        let n = c - 0x10000;
                        write_hex4(out, 0xd800 + (n >> 10));
                        write_hex4(out, 0xdc00 + (n & 0x3ff));
                    }
                }
            }
            _ => unreachable!(),
        }
        out.push(b'"');
    }
}

/// Compare two `PyUnicodeObject*` keys in exact Python Unicode code-point order.
#[inline]
unsafe fn cmp_py_str(a: *mut ffi::PyObject, b: *mut ffi::PyObject) -> std::cmp::Ordering {
    unsafe {
        let ka = ffi::PyUnicode_KIND(a);
        let kb = ffi::PyUnicode_KIND(b);
        if ka == ffi::PyUnicode_1BYTE_KIND && kb == ffi::PyUnicode_1BYTE_KIND {
            let sa = std::slice::from_raw_parts(
                ffi::PyUnicode_DATA(a) as *const u8,
                ffi::PyUnicode_GET_LENGTH(a) as usize,
            );
            let sb = std::slice::from_raw_parts(
                ffi::PyUnicode_DATA(b) as *const u8,
                ffi::PyUnicode_GET_LENGTH(b) as usize,
            );
            return sa.cmp(sb);
        }
        let r = ffi::PyUnicode_Compare(a, b);
        r.cmp(&0)
    }
}

enum NonStrKey {
    Fallback,
}

/// Core recursive JSON serializer directly walking `PyObject*`.
///
/// If `sort_keys` is true and `ensure_ascii` is true, output is byte-for-byte
/// identical to Python's `canonical_json`.
pub(crate) unsafe fn write_value(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        if ptr == ffi::Py_None() {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        if ptr == ffi::Py_True() {
            out.extend_from_slice(b"true");
            return Ok(());
        }
        if ptr == ffi::Py_False() {
            out.extend_from_slice(b"false");
            return Ok(());
        }

        let tp = ffi::Py_TYPE(ptr);

        // Fast exact type checks (pointer equality — 1 CPU instruction!)
        if tp == &raw mut ffi::PyUnicode_Type {
            write_py_str(ptr, out, ensure_ascii);
            return Ok(());
        }
        if tp == &raw mut ffi::PyLong_Type {
            return write_py_long(py, ptr, out);
        }
        if tp == &raw mut ffi::PyFloat_Type {
            return write_py_float(ptr, out);
        }
        if tp == &raw mut ffi::PyDict_Type {
            return write_py_dict(py, ptr, out, sort_keys, ensure_ascii, markers);
        }
        if tp == &raw mut ffi::PyList_Type {
            return write_py_list(py, ptr, out, sort_keys, ensure_ascii, markers);
        }
        if tp == &raw mut ffi::PyTuple_Type {
            return write_py_tuple(py, ptr, out, sort_keys, ensure_ascii, markers);
        }

        // Subclass fallbacks (e.g. StrEnum, IntEnum, float/dict/list/tuple subclasses)
        if ffi::PyBool_Check(ptr) != 0 {
            if ffi::PyObject_IsTrue(ptr) != 0 {
                out.extend_from_slice(b"true");
            } else {
                out.extend_from_slice(b"false");
            }
            return Ok(());
        }
        if ffi::PyUnicode_Check(ptr) != 0 {
            write_py_str(ptr, out, ensure_ascii);
            return Ok(());
        }
        if ffi::PyLong_Check(ptr) != 0 {
            return write_py_long(py, ptr, out);
        }
        if ffi::PyFloat_Check(ptr) != 0 {
            return write_py_float(ptr, out);
        }
        if ffi::PyDict_Check(ptr) != 0 {
            return write_py_dict(py, ptr, out, sort_keys, ensure_ascii, markers);
        }
        if ffi::PyList_Check(ptr) != 0 {
            return write_py_list(py, ptr, out, sort_keys, ensure_ascii, markers);
        }
        if ffi::PyTuple_Check(ptr) != 0 {
            return write_py_tuple(py, ptr, out, sort_keys, ensure_ascii, markers);
        }

        // Rich Python types (cold path: zero overhead for standard JSON primitives/containers).
        write_rich_value(py, ptr, out, sort_keys, ensure_ascii, markers)
    }
}

unsafe fn write_py_set(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        let len = ffi::PySet_GET_SIZE(ptr);
        if len == 0 {
            out.extend_from_slice(b"[]");
            return Ok(());
        }
        if markers.contains(&ptr) {
            return Err(PyValueError::new_err("Circular reference detected"));
        }
        if markers.len() >= MAX_DEPTH {
            return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
        }
        markers.push(ptr);

        let iter = ffi::PyObject_GetIter(ptr);
        if iter.is_null() {
            markers.pop();
            return Err(PyErr::fetch(py));
        }

        let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(len as usize);
        loop {
            let item = ffi::PyIter_Next(iter);
            if item.is_null() {
                if !ffi::PyErr_Occurred().is_null() {
                    ffi::Py_DECREF(iter);
                    markers.pop();
                    return Err(PyErr::fetch(py));
                }
                break;
            }
            let mut buf = Vec::with_capacity(32);
            let res = write_value(py, item, &mut buf, sort_keys, ensure_ascii, markers);
            ffi::Py_DECREF(item);
            if let Err(e) = res {
                ffi::Py_DECREF(iter);
                markers.pop();
                return Err(e);
            }
            encoded.push(buf);
        }
        ffi::Py_DECREF(iter);
        markers.pop();

        // Sort encoded representations so set/frozenset serialization is deterministic.
        encoded.sort_unstable();
        out.push(b'[');
        for (idx, buf) in encoded.iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(buf);
        }
        out.push(b']');
        Ok(())
    }
}

unsafe fn write_rich_value(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        // set / frozenset: fast C-API check, no Python imports needed
        if ffi::PyAnySet_Check(ptr) != 0 {
            return write_py_set(py, ptr, out, sort_keys, ensure_ascii, markers);
        }

        let tp = ffi::Py_TYPE(ptr);
        let obj = Bound::from_borrowed_ptr(py, ptr);

        // Stdlib rich scalar types (UUID, date/datetime/time, Decimal, Path, Enum)
        let types = rich_types(py)?;

        if ffi::PyObject_IsInstance(ptr, types.uuid_cls.as_ptr()) == 1
            || ffi::PyObject_IsInstance(ptr, types.path_cls.as_ptr()) == 1
        {
            let s = obj.str()?;
            write_py_str(s.as_ptr(), out, ensure_ascii);
            return Ok(());
        }

        if ffi::PyObject_IsInstance(ptr, types.date_cls.as_ptr()) == 1
            || ffi::PyObject_IsInstance(ptr, types.time_cls.as_ptr()) == 1
        {
            let iso = obj.call_method0("isoformat")?;
            if ffi::PyUnicode_Check(iso.as_ptr()) == 0 {
                return Err(PyTypeError::new_err("isoformat() did not return str"));
            }
            write_py_str(iso.as_ptr(), out, ensure_ascii);
            return Ok(());
        }

        if ffi::PyObject_IsInstance(ptr, types.decimal_cls.as_ptr()) == 1 {
            let finite: bool = obj.call_method0("is_finite")?.extract()?;
            if !finite {
                return Err(PyValueError::new_err(
                    "Out of range Decimal values are not JSON compliant",
                ));
            }
            let s = obj.str()?;
            write_py_str(s.as_ptr(), out, ensure_ascii);
            return Ok(());
        }

        if ffi::PyObject_IsInstance(ptr, types.enum_cls.as_ptr()) == 1 {
            if markers.contains(&ptr) {
                return Err(PyValueError::new_err("Circular reference detected"));
            }
            if markers.len() >= MAX_DEPTH {
                return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
            }
            let val = obj.getattr("value")?;
            markers.push(ptr);
            let res = write_value(py, val.as_ptr(), out, sort_keys, ensure_ascii, markers);
            markers.pop();
            return res;
        }

        // Duck-typed Pydantic v2 BaseModel and dataclasses instances (not classes themselves)
        if ffi::PyType_Check(ptr) == 0 {
            let tp_obj = Bound::from_borrowed_ptr(py, tp as *mut ffi::PyObject);

            // Pydantic v2: type has `model_fields` and instance has callable `model_dump`
            if tp_obj.hasattr("model_fields")? {
                if let Ok(dump_fn) = obj.getattr("model_dump") {
                    if dump_fn.is_callable() {
                        if markers.contains(&ptr) {
                            return Err(PyValueError::new_err("Circular reference detected"));
                        }
                        if markers.len() >= MAX_DEPTH {
                            return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
                        }
                        let kwargs = PyDict::new(py);
                        kwargs.set_item("mode", "json")?;
                        let dumped = dump_fn.call((), Some(&kwargs))?;
                        markers.push(ptr);
                        let res = write_value(
                            py,
                            dumped.as_ptr(),
                            out,
                            sort_keys,
                            ensure_ascii,
                            markers,
                        );
                        markers.pop();
                        return res;
                    }
                }
            }

            // Dataclass instance: type has dict `__dataclass_fields__`
            if let Ok(dc_fields) = tp_obj.getattr("__dataclass_fields__") {
                if ffi::PyDict_Check(dc_fields.as_ptr()) != 0 {
                    if markers.contains(&ptr) {
                        return Err(PyValueError::new_err("Circular reference detected"));
                    }
                    if markers.len() >= MAX_DEPTH {
                        return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
                    }
                    let dc_ptr = dc_fields.as_ptr();
                    let len = ffi::PyDict_Size(dc_ptr);
                    if len == 0 {
                        out.extend_from_slice(b"{}");
                        return Ok(());
                    }
                    let mut field_names: SmallVec<[*mut ffi::PyObject; 16]> =
                        SmallVec::with_capacity(len as usize);
                    let mut pos: ffi::Py_ssize_t = 0;
                    let mut fkey: *mut ffi::PyObject = ptr::null_mut();
                    let mut fval: *mut ffi::PyObject = ptr::null_mut();
                    while ffi::PyDict_Next(dc_ptr, &mut pos, &mut fkey, &mut fval) != 0 {
                        if ffi::PyUnicode_Check(fkey) != 0 {
                            field_names.push(fkey);
                        }
                    }
                    if sort_keys && field_names.len() > 1 {
                        field_names.sort_unstable_by(|a, b| cmp_py_str(*a, *b));
                    }
                    markers.push(ptr);
                    out.push(b'{');
                    for (idx, &name_ptr) in field_names.iter().enumerate() {
                        if idx > 0 {
                            out.push(b',');
                        }
                        write_py_str(name_ptr, out, ensure_ascii);
                        out.push(b':');
                        let attr = ffi::PyObject_GetAttr(ptr, name_ptr);
                        if attr.is_null() {
                            markers.pop();
                            return Err(PyErr::fetch(py));
                        }
                        let res = write_value(py, attr, out, sort_keys, ensure_ascii, markers);
                        ffi::Py_DECREF(attr);
                        if let Err(e) = res {
                            markers.pop();
                            return Err(e);
                        }
                    }
                    out.push(b'}');
                    markers.pop();
                    return Ok(());
                }
            }
        }

        let name_ptr = (*tp).tp_name;
        let name = if name_ptr.is_null() {
            "object"
        } else {
            CStr::from_ptr(name_ptr).to_str().unwrap_or("object")
        };
        Err(PyTypeError::new_err(format!(
            "Object of type {name} is not JSON serializable"
        )))
    }
}

#[inline]
unsafe fn write_py_long(py: Python<'_>, ptr: *mut ffi::PyObject, out: &mut Vec<u8>) -> PyResult<()> {
    unsafe {
        let mut overflow: c_int = 0;
        let val = ffi::PyLong_AsLongLongAndOverflow(ptr, &mut overflow);
        if overflow == 0 && (val != -1 || ffi::PyErr_Occurred().is_null()) {
            let mut buf = itoa::Buffer::new();
            out.extend_from_slice(buf.format(val).as_bytes());
            return Ok(());
        }
        if !ffi::PyErr_Occurred().is_null() {
            return Err(PyErr::fetch(py));
        }
        // Arbitrary precision integer (or int subclass): coerce to exact int, then str()
        let exact = if ffi::Py_TYPE(ptr) == &raw mut ffi::PyLong_Type {
            ffi::Py_INCREF(ptr);
            ptr
        } else {
            let n = ffi::PyNumber_Long(ptr);
            if n.is_null() {
                return Err(PyErr::fetch(py));
            }
            n
        };
        let s = ffi::PyObject_Str(exact);
        ffi::Py_DECREF(exact);
        if s.is_null() {
            return Err(PyErr::fetch(py));
        }
        let len = ffi::PyUnicode_GET_LENGTH(s) as usize;
        let data = ffi::PyUnicode_DATA(s) as *const u8;
        out.extend_from_slice(std::slice::from_raw_parts(data, len));
        ffi::Py_DECREF(s);
        Ok(())
    }
}

#[inline]
unsafe fn write_py_float(ptr: *mut ffi::PyObject, out: &mut Vec<u8>) -> PyResult<()> {
    unsafe {
        let val = ffi::PyFloat_AsDouble(ptr);
        if !val.is_finite() {
            return Err(PyValueError::new_err(
                "Out of range float values are not JSON compliant",
            ));
        }
        let s = ffi::PyOS_double_to_string(
            val,
            b'r' as c_char,
            0,
            ffi::Py_DTSF_ADD_DOT_0,
            ptr::null_mut(),
        );
        if s.is_null() {
            return Err(PyValueError::new_err("failed to format float"));
        }
        let bytes = CStr::from_ptr(s).to_bytes();
        out.extend_from_slice(bytes);
        ffi::PyMem_Free(s as *mut std::ffi::c_void);
        Ok(())
    }
}

unsafe fn write_py_list(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        let len = ffi::PyList_GET_SIZE(ptr);
        if len == 0 {
            out.extend_from_slice(b"[]");
            return Ok(());
        }
        if markers.contains(&ptr) {
            return Err(PyValueError::new_err("Circular reference detected"));
        }
        if markers.len() >= MAX_DEPTH {
            return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
        }
        markers.push(ptr);
        out.push(b'[');
        for i in 0..len {
            if i > 0 {
                out.push(b',');
            }
            let item = ffi::PyList_GET_ITEM(ptr, i);
            if let Err(e) = write_value(py, item, out, sort_keys, ensure_ascii, markers) {
                markers.pop();
                return Err(e);
            }
        }
        out.push(b']');
        markers.pop();
        Ok(())
    }
}

unsafe fn write_py_tuple(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        let len = ffi::PyTuple_GET_SIZE(ptr);
        if len == 0 {
            out.extend_from_slice(b"[]");
            return Ok(());
        }
        if markers.contains(&ptr) {
            return Err(PyValueError::new_err("Circular reference detected"));
        }
        if markers.len() >= MAX_DEPTH {
            return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
        }
        markers.push(ptr);
        out.push(b'[');
        for i in 0..len {
            if i > 0 {
                out.push(b',');
            }
            let item = ffi::PyTuple_GET_ITEM(ptr, i);
            if let Err(e) = write_value(py, item, out, sort_keys, ensure_ascii, markers) {
                markers.pop();
                return Err(e);
            }
        }
        out.push(b']');
        markers.pop();
        Ok(())
    }
}

unsafe fn write_py_dict(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
    out: &mut Vec<u8>,
    sort_keys: bool,
    ensure_ascii: bool,
    markers: &mut SmallVec<[*mut ffi::PyObject; 16]>,
) -> PyResult<()> {
    unsafe {
        let len = ffi::PyDict_Size(ptr);
        if len == 0 {
            out.extend_from_slice(b"{}");
            return Ok(());
        }
        if markers.contains(&ptr) {
            return Err(PyValueError::new_err("Circular reference detected"));
        }
        if markers.len() >= MAX_DEPTH {
            return Err(PyValueError::new_err("Maximum recursion depth exceeded"));
        }

        let mut items: SmallVec<[(*mut ffi::PyObject, *mut ffi::PyObject); 16]> =
            SmallVec::with_capacity(len as usize);
        let mut pos: ffi::Py_ssize_t = 0;
        let mut key: *mut ffi::PyObject = ptr::null_mut();
        let mut val: *mut ffi::PyObject = ptr::null_mut();
        let mut non_str_key: Option<NonStrKey> = None;

        while ffi::PyDict_Next(ptr, &mut pos, &mut key, &mut val) != 0 {
            if ffi::PyUnicode_Check(key) == 0 {
                if key == ffi::Py_None()
                    || ffi::PyBool_Check(key) != 0
                    || ffi::PyLong_Check(key) != 0
                    || ffi::PyFloat_Check(key) != 0
                {
                    non_str_key = Some(NonStrKey::Fallback);
                    break;
                }
                let tp = ffi::Py_TYPE(key);
                let name = if (*tp).tp_name.is_null() {
                    "object"
                } else {
                    CStr::from_ptr((*tp).tp_name).to_str().unwrap_or("object")
                };
                return Err(PyTypeError::new_err(format!(
                    "keys must be str, int, float, bool or None, not {name}"
                )));
            }
            items.push((key, val));
        }

        if non_str_key.is_some() {
            // Defer non-string dict keys to Python's stdlib json.dumps for exact compatibility
            let json_mod = py.import("json")?;
            let kwargs = pyo3::types::PyDict::new(py);
            kwargs.set_item("sort_keys", sort_keys)?;
            kwargs.set_item("separators", (",", ":"))?;
            kwargs.set_item("ensure_ascii", ensure_ascii)?;
            kwargs.set_item("allow_nan", false)?;
            let obj = Bound::from_borrowed_ptr(py, ptr);
            let dumped: String = json_mod.call_method("dumps", (obj,), Some(&kwargs))?.extract()?;
            out.extend_from_slice(dumped.as_bytes());
            return Ok(());
        }

        if sort_keys && items.len() > 1 {
            items.sort_unstable_by(|(a, _), (b, _)| cmp_py_str(*a, *b));
        }

        markers.push(ptr);
        out.push(b'{');
        for (idx, &(k, v)) in items.iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            write_py_str(k, out, ensure_ascii);
            out.push(b':');
            if let Err(e) = write_value(py, v, out, sort_keys, ensure_ascii, markers) {
                markers.pop();
                return Err(e);
            }
        }
        out.push(b'}');
        markers.pop();
        Ok(())
    }
}

/// Serialize a Python object to canonical JSON bytes in `out`.
#[inline]
pub fn serialize_canonical_into(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
    out: &mut Vec<u8>,
) -> PyResult<()> {
    let mut markers = SmallVec::new();
    unsafe { write_value(py, value.as_ptr(), out, true, true, &mut markers) }
}

/// Serialize a Python object to compact JSON bytes (non-sorted, `allow_nan=False`).
#[inline]
pub fn serialize_compact_into(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
    out: &mut Vec<u8>,
) -> PyResult<()> {
    let mut markers = SmallVec::new();
    unsafe { write_value(py, value.as_ptr(), out, false, true, &mut markers) }
}

/// Python-exposed `canonical_json(value) -> str`.
#[pyfunction]
pub fn canonical_json<'py>(py: Python<'py>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyString>> {
    let mut buf = Vec::with_capacity(128);
    serialize_canonical_into(py, value, &mut buf)?;
    // SAFETY: canonical JSON with ensure_ascii=True is guaranteed valid ASCII/UTF-8.
    let s = unsafe { std::str::from_utf8_unchecked(&buf) };
    Ok(PyString::new(py, s))
}

/// Python-exposed `fast_dumps(value) -> str` (compact JSON, `allow_nan=False`, raises `TypeError`).
#[pyfunction]
pub fn fast_dumps<'py>(py: Python<'py>, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyString>> {
    let mut buf = Vec::with_capacity(128);
    if let Err(err) = serialize_compact_into(py, value, &mut buf) {
        if err.is_instance_of::<PyValueError>(py) {
            return Err(PyTypeError::new_err(err.to_string()));
        }
        return Err(err);
    }
    let s = unsafe { std::str::from_utf8_unchecked(&buf) };
    Ok(PyString::new(py, s))
}

// ============================================================================
// Direct UTF-8 JSON -> PyObject* recursive-descent parser
// ============================================================================

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

enum ParseErr {
    Fallback,
    Py(PyErr),
}

impl<'a> Parser<'a> {
    #[inline]
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            depth: 0,
        }
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    unsafe fn parse_value(&mut self, py: Python<'_>) -> Result<*mut ffi::PyObject, ParseErr> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(ParseErr::Fallback);
        }
        unsafe {
            match self.bytes[self.pos] {
                b'"' => self.parse_string(py),
                b'{' => self.parse_object(py),
                b'[' => self.parse_array(py),
                b't' => {
                    if self.bytes[self.pos..].starts_with(b"true") {
                        self.pos += 4;
                        let p = ffi::Py_True();
                        ffi::Py_INCREF(p);
                        Ok(p)
                    } else {
                        Err(ParseErr::Fallback)
                    }
                }
                b'f' => {
                    if self.bytes[self.pos..].starts_with(b"false") {
                        self.pos += 5;
                        let p = ffi::Py_False();
                        ffi::Py_INCREF(p);
                        Ok(p)
                    } else {
                        Err(ParseErr::Fallback)
                    }
                }
                b'n' => {
                    if self.bytes[self.pos..].starts_with(b"null") {
                        self.pos += 4;
                        let p = ffi::Py_None();
                        ffi::Py_INCREF(p);
                        Ok(p)
                    } else {
                        Err(ParseErr::Fallback)
                    }
                }
                b'-' | b'0'..=b'9' => self.parse_number(py),
                _ => Err(ParseErr::Fallback),
            }
        }
    }

    #[inline]
    unsafe fn parse_string(&mut self, py: Python<'_>) -> Result<*mut ffi::PyObject, ParseErr> {
        self.pos += 1; // skip opening '"'
        let start = self.pos;
        let bytes = self.bytes;
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b == b'"' {
                let slice = &bytes[start..self.pos];
                self.pos += 1;
                unsafe {
                    let obj = ffi::PyUnicode_FromStringAndSize(
                        slice.as_ptr() as *const c_char,
                        slice.len() as ffi::Py_ssize_t,
                    );
                    if obj.is_null() {
                        return Err(ParseErr::Py(PyErr::fetch(py)));
                    }
                    return Ok(obj);
                }
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            self.pos += 1;
        }
        // Slow path: string contains escape sequences
        let mut buf = Vec::with_capacity(self.pos - start + 16);
        buf.extend_from_slice(&bytes[start..self.pos]);
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                unsafe {
                    let obj = ffi::PyUnicode_FromStringAndSize(
                        buf.as_ptr() as *const c_char,
                        buf.len() as ffi::Py_ssize_t,
                    );
                    if obj.is_null() {
                        return Err(ParseErr::Py(PyErr::fetch(py)));
                    }
                    return Ok(obj);
                }
            }
            if b < 0x20 {
                return Err(ParseErr::Fallback);
            }
            if b != b'\\' {
                buf.push(b);
                self.pos += 1;
                continue;
            }
            self.pos += 1;
            if self.pos >= bytes.len() {
                return Err(ParseErr::Fallback);
            }
            match bytes[self.pos] {
                b'"' => {
                    buf.push(b'"');
                    self.pos += 1;
                }
                b'\\' => {
                    buf.push(b'\\');
                    self.pos += 1;
                }
                b'/' => {
                    buf.push(b'/');
                    self.pos += 1;
                }
                b'b' => {
                    buf.push(0x08);
                    self.pos += 1;
                }
                b'f' => {
                    buf.push(0x0c);
                    self.pos += 1;
                }
                b'n' => {
                    buf.push(b'\n');
                    self.pos += 1;
                }
                b'r' => {
                    buf.push(b'\r');
                    self.pos += 1;
                }
                b't' => {
                    buf.push(b'\t');
                    self.pos += 1;
                }
                b'u' => {
                    self.pos += 1;
                    let code = self.parse_hex4()?;
                    let ch = if (0xd800..=0xdbff).contains(&code) {
                        // Expect low surrogate
                        if self.pos + 2 <= bytes.len()
                            && bytes[self.pos] == b'\\'
                            && bytes[self.pos + 1] == b'u'
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if (0xdc00..=0xdfff).contains(&low) {
                                let cp = 0x10000
                                    + (((code as u32 - 0xd800) << 10) | (low as u32 - 0xdc00));
                                char::from_u32(cp).ok_or(ParseErr::Fallback)?
                            } else {
                                return Err(ParseErr::Fallback);
                            }
                        } else {
                            // Lone surrogate -> defer to Python json.loads
                            return Err(ParseErr::Fallback);
                        }
                    } else if (0xdc00..=0xdfff).contains(&code) {
                        // Lone low surrogate -> defer to Python json.loads
                        return Err(ParseErr::Fallback);
                    } else {
                        char::from_u32(code as u32).ok_or(ParseErr::Fallback)?
                    };
                    let mut utf8 = [0u8; 4];
                    buf.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
                }
                _ => return Err(ParseErr::Fallback),
            }
        }
        Err(ParseErr::Fallback)
    }

    #[inline]
    fn parse_hex4(&mut self) -> Result<u16, ParseErr> {
        if self.pos + 4 > self.bytes.len() {
            return Err(ParseErr::Fallback);
        }
        let mut val: u16 = 0;
        for &b in &self.bytes[self.pos..self.pos + 4] {
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(ParseErr::Fallback),
            };
            val = (val << 4) | d;
        }
        self.pos += 4;
        Ok(val)
    }

    #[inline]
    unsafe fn parse_number(&mut self, py: Python<'_>) -> Result<*mut ffi::PyObject, ParseErr> {
        let start = self.pos;
        let bytes = self.bytes;
        let mut is_float = false;

        if self.pos < bytes.len() && bytes[self.pos] == b'-' {
            self.pos += 1;
        }
        if self.pos >= bytes.len() {
            return Err(ParseErr::Fallback);
        }
        if bytes[self.pos] == b'0' {
            self.pos += 1;
            if self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                return Err(ParseErr::Fallback);
            }
        } else if bytes[self.pos].is_ascii_digit() {
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        } else {
            return Err(ParseErr::Fallback);
        }

        if self.pos < bytes.len() && bytes[self.pos] == b'.' {
            is_float = true;
            self.pos += 1;
            if self.pos >= bytes.len() || !bytes[self.pos].is_ascii_digit() {
                return Err(ParseErr::Fallback);
            }
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos < bytes.len() && (bytes[self.pos] == b'e' || bytes[self.pos] == b'E') {
            is_float = true;
            self.pos += 1;
            if self.pos < bytes.len() && (bytes[self.pos] == b'+' || bytes[self.pos] == b'-') {
                self.pos += 1;
            }
            if self.pos >= bytes.len() || !bytes[self.pos].is_ascii_digit() {
                return Err(ParseErr::Fallback);
            }
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }

        let s = unsafe { std::str::from_utf8_unchecked(&bytes[start..self.pos]) };
        unsafe {
            if !is_float {
                if let Ok(n) = s.parse::<i64>() {
                    let obj = ffi::PyLong_FromLongLong(n);
                    if obj.is_null() {
                        return Err(ParseErr::Py(PyErr::fetch(py)));
                    }
                    return Ok(obj);
                }
                // Arbitrary precision int -> null-terminated buffer for PyLong_FromString
                let mut cbuf = Vec::with_capacity(s.len() + 1);
                cbuf.extend_from_slice(s.as_bytes());
                cbuf.push(0);
                let obj = ffi::PyLong_FromString(cbuf.as_ptr() as *const c_char, ptr::null_mut(), 10);
                if obj.is_null() {
                    return Err(ParseErr::Py(PyErr::fetch(py)));
                }
                return Ok(obj);
            }
            let f: f64 = s.parse().map_err(|_| ParseErr::Fallback)?;
            let obj = ffi::PyFloat_FromDouble(f);
            if obj.is_null() {
                return Err(ParseErr::Py(PyErr::fetch(py)));
            }
            Ok(obj)
        }
    }

    unsafe fn parse_array(&mut self, py: Python<'_>) -> Result<*mut ffi::PyObject, ParseErr> {
        if self.depth >= MAX_DEPTH {
            return Err(ParseErr::Fallback);
        }
        self.depth += 1;
        self.pos += 1; // skip '['
        self.skip_ws();
        unsafe {
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b']' {
                self.pos += 1;
                self.depth -= 1;
                let list = ffi::PyList_New(0);
                if list.is_null() {
                    return Err(ParseErr::Py(PyErr::fetch(py)));
                }
                return Ok(list);
            }
            let mut items: SmallVec<[*mut ffi::PyObject; 16]> = SmallVec::new();
            loop {
                match self.parse_value(py) {
                    Ok(v) => items.push(v),
                    Err(e) => {
                        for p in items {
                            ffi::Py_DECREF(p);
                        }
                        self.depth -= 1;
                        return Err(e);
                    }
                }
                self.skip_ws();
                if self.pos >= self.bytes.len() {
                    for p in items {
                        ffi::Py_DECREF(p);
                    }
                    self.depth -= 1;
                    return Err(ParseErr::Fallback);
                }
                match self.bytes[self.pos] {
                    b',' => self.pos += 1,
                    b']' => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        for p in items {
                            ffi::Py_DECREF(p);
                        }
                        self.depth -= 1;
                        return Err(ParseErr::Fallback);
                    }
                }
            }
            self.depth -= 1;
            let list = ffi::PyList_New(items.len() as ffi::Py_ssize_t);
            if list.is_null() {
                for p in items {
                    ffi::Py_DECREF(p);
                }
                return Err(ParseErr::Py(PyErr::fetch(py)));
            }
            for (i, p) in items.into_iter().enumerate() {
                ffi::PyList_SET_ITEM(list, i as ffi::Py_ssize_t, p);
            }
            Ok(list)
        }
    }

    unsafe fn parse_object(&mut self, py: Python<'_>) -> Result<*mut ffi::PyObject, ParseErr> {
        if self.depth >= MAX_DEPTH {
            return Err(ParseErr::Fallback);
        }
        self.depth += 1;
        self.pos += 1; // skip '{'
        self.skip_ws();
        unsafe {
            let dict = ffi::PyDict_New();
            if dict.is_null() {
                self.depth -= 1;
                return Err(ParseErr::Py(PyErr::fetch(py)));
            }
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'}' {
                self.pos += 1;
                self.depth -= 1;
                return Ok(dict);
            }
            loop {
                self.skip_ws();
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != b'"' {
                    ffi::Py_DECREF(dict);
                    self.depth -= 1;
                    return Err(ParseErr::Fallback);
                }
                let k = match self.parse_string(py) {
                    Ok(k) => k,
                    Err(e) => {
                        ffi::Py_DECREF(dict);
                        self.depth -= 1;
                        return Err(e);
                    }
                };
                self.skip_ws();
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != b':' {
                    ffi::Py_DECREF(k);
                    ffi::Py_DECREF(dict);
                    self.depth -= 1;
                    return Err(ParseErr::Fallback);
                }
                self.pos += 1;
                let v = match self.parse_value(py) {
                    Ok(v) => v,
                    Err(e) => {
                        ffi::Py_DECREF(k);
                        ffi::Py_DECREF(dict);
                        self.depth -= 1;
                        return Err(e);
                    }
                };
                let rc = ffi::PyDict_SetItem(dict, k, v);
                ffi::Py_DECREF(k);
                ffi::Py_DECREF(v);
                if rc != 0 {
                    ffi::Py_DECREF(dict);
                    self.depth -= 1;
                    return Err(ParseErr::Py(PyErr::fetch(py)));
                }
                self.skip_ws();
                if self.pos >= self.bytes.len() {
                    ffi::Py_DECREF(dict);
                    self.depth -= 1;
                    return Err(ParseErr::Fallback);
                }
                match self.bytes[self.pos] {
                    b',' => self.pos += 1,
                    b'}' => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        ffi::Py_DECREF(dict);
                        self.depth -= 1;
                        return Err(ParseErr::Fallback);
                    }
                }
            }
            self.depth -= 1;
            Ok(dict)
        }
    }
}

/// Fast JSON decoder directly into Python objects, falling back to `json.loads`
/// for lone surrogates or invalid JSON (so `JSONDecodeError` matches Python).
#[inline]
pub fn parse_json_str<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let mut parser = Parser::new(text.as_bytes());
    let res = unsafe { parser.parse_value(py) };
    match res {
        Ok(ptr) => {
            parser.skip_ws();
            if parser.pos == parser.bytes.len() {
                return Ok(unsafe { Bound::from_owned_ptr(py, ptr) });
            }
            unsafe { ffi::Py_DECREF(ptr) };
        }
        Err(ParseErr::Py(e)) => return Err(e),
        Err(ParseErr::Fallback) => {}
    }
    let json_mod = py.import("json")?;
    json_mod.call_method1("loads", (text,))
}

/// Python-exposed `fast_loads(payload: str | None) -> Any`.
#[pyfunction]
pub fn fast_loads<'py>(py: Python<'py>, payload: Option<&str>) -> PyResult<Bound<'py, PyAny>> {
    match payload {
        None => Ok(py.None().into_bound(py)),
        Some(s) => parse_json_str(py, s),
    }
}

/// Return true if `ptr` is a deeply immutable JSON primitive (`None`, `bool`, `int`, `float`, `str`).
///
/// # Safety
/// `ptr` must be a valid `PyObject*` with the GIL held.
#[inline]
pub unsafe fn is_json_immutable(ptr: *mut ffi::PyObject) -> bool {
    unsafe {
        if ptr == ffi::Py_None() || ptr == ffi::Py_True() || ptr == ffi::Py_False() {
            return true;
        }
        let tp = ffi::Py_TYPE(ptr);
        tp == &raw mut ffi::PyUnicode_Type
            || tp == &raw mut ffi::PyLong_Type
            || tp == &raw mut ffi::PyFloat_Type
    }
}

/// Fast deep clone of a JSON-decoded Python object.
///
/// Immutable primitives (`None`, `bool`, `int`, `float`, `str`) are simply
/// `Py_INCREF`'d; `dict` and `list` containers are freshly allocated so caller
/// mutations never corrupt cached templates.
///
/// # Safety
/// `ptr` must be a valid `PyObject*` produced by JSON decoding, with the GIL held.
pub unsafe fn clone_json_py(
    py: Python<'_>,
    ptr: *mut ffi::PyObject,
) -> PyResult<*mut ffi::PyObject> {
    unsafe {
        if is_json_immutable(ptr) {
            ffi::Py_INCREF(ptr);
            return Ok(ptr);
        }
        let tp = ffi::Py_TYPE(ptr);
        if tp == &raw mut ffi::PyDict_Type {
            let new_dict = ffi::PyDict_New();
            if new_dict.is_null() {
                return Err(PyErr::fetch(py));
            }
            let mut pos: ffi::Py_ssize_t = 0;
            let mut k: *mut ffi::PyObject = ptr::null_mut();
            let mut v: *mut ffi::PyObject = ptr::null_mut();
            while ffi::PyDict_Next(ptr, &mut pos, &mut k, &mut v) != 0 {
                let v_clone = match clone_json_py(py, v) {
                    Ok(p) => p,
                    Err(e) => {
                        ffi::Py_DECREF(new_dict);
                        return Err(e);
                    }
                };
                let rc = ffi::PyDict_SetItem(new_dict, k, v_clone);
                ffi::Py_DECREF(v_clone);
                if rc != 0 {
                    ffi::Py_DECREF(new_dict);
                    return Err(PyErr::fetch(py));
                }
            }
            return Ok(new_dict);
        }
        if tp == &raw mut ffi::PyList_Type {
            let len = ffi::PyList_GET_SIZE(ptr);
            let new_list = ffi::PyList_New(len);
            if new_list.is_null() {
                return Err(PyErr::fetch(py));
            }
            for i in 0..len {
                let item = ffi::PyList_GET_ITEM(ptr, i);
                let item_clone = match clone_json_py(py, item) {
                    Ok(p) => p,
                    Err(e) => {
                        ffi::Py_DECREF(new_list);
                        return Err(e);
                    }
                };
                ffi::PyList_SET_ITEM(new_list, i, item_clone);
            }
            return Ok(new_list);
        }
        ffi::Py_INCREF(ptr);
        Ok(ptr)
    }
}
