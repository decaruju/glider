//! Python bindings. The GIL is released while parsing and writing.

mod arrow;
mod columns;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use glider_core::{Document, Error, FileError, MAX_DEPTH, Value};
use pyo3::exceptions::{PyIndexError, PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyCapsule, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

/// A document, and the Python object that its text is in, if any.
struct Shared {
    // Dropped first, since it borrows from the source.
    document: Document<'static>,
    _source: Option<Py<PyAny>>,
}

/// A container, and what keeps it alive.
#[derive(Clone)]
struct View {
    // Not really static: only valid as long as `shared`.
    value: Value<'static>,
    shared: Arc<Shared>,
}

impl View {
    fn root(document: Document<'static>, source: Option<Py<PyAny>>) -> View {
        let shared = Arc::new(Shared {
            document,
            _source: source,
        });
        // SAFETY: the document is never moved or changed inside the `Arc`,
        // which lives as long as the view.
        let value =
            unsafe { std::mem::transmute::<Value<'_>, Value<'static>>(shared.document.root()) };
        View { value, shared }
    }

    /// Another value of the same document.
    fn with(&self, value: Value<'static>) -> View {
        View {
            value,
            shared: self.shared.clone(),
        }
    }

    /// Containers become views, and the rest Python values.
    fn into_python(self, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        let len = OnceLock::new();
        Ok(match self.value {
            Value::Array(_) => Bound::new(py, Array { view: self, len })?.into_any(),
            Value::Object(_) => Bound::new(py, Object { view: self, len })?.into_any(),
            scalar => scalar_to_python(py, scalar),
        })
    }

    fn to_json<'py>(
        &self,
        py: Python<'py>,
        threads: Option<usize>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let threads = or_all_cores(threads);
        let parts = py.detach(|| glider_core::json_parts(self.value, threads));
        let len = parts.iter().map(String::len).sum();
        // SAFETY: this makes a new object with room for `len` bytes, or sets
        // an exception. No one else sees it before it is filled.
        unsafe {
            let bytes = pyo3::ffi::PyBytes_FromStringAndSize(std::ptr::null(), len as isize);
            let bytes = Bound::from_owned_ptr_or_err(py, bytes)?.cast_into_unchecked::<PyBytes>();
            let start = pyo3::ffi::PyBytes_AsString(bytes.as_ptr()).cast();
            let out = std::slice::from_raw_parts_mut(start, len);
            py.detach(|| glider_core::join(parts, out, threads));
            Ok(bytes)
        }
    }

    fn write_file(&self, py: Python, path: PathBuf, threads: Option<usize>) -> PyResult<()> {
        let threads = or_all_cores(threads);
        Ok(py.detach(|| glider_core::write_file(&path, self.value, threads))?)
    }
}

fn or_all_cores(threads: Option<usize>) -> usize {
    threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

fn invalid(error: Error) -> PyErr {
    PyValueError::new_err(error.to_string())
}

fn file_error(error: FileError) -> PyErr {
    match error {
        FileError::Io(error) => error.into(),
        FileError::Json(error) => invalid(error),
        FileError::NoList => PyValueError::new_err(error.to_string()),
    }
}

#[pyfunction]
#[pyo3(signature = (data, threads=None))]
fn parse<'py>(data: &Bound<'py, PyAny>, threads: Option<usize>) -> PyResult<Bound<'py, PyAny>> {
    let py = data.py();
    let threads = or_all_cores(threads);
    let document = if let Ok(text) = data.cast::<PyString>() {
        let text = text.to_str()?;
        py.detach(|| glider_core::parse_with_threads(text, threads))
    } else if let Ok(bytes) = data.cast::<PyBytes>() {
        let bytes = bytes.as_bytes();
        py.detach(|| glider_core::parse_bytes_with_threads(bytes, threads))
    } else {
        return Err(PyTypeError::new_err("expected str or bytes"));
    };
    let document = document.map_err(invalid)?;
    // SAFETY: the text is in `data`, or the UTF-8 copy that a str keeps. Both
    // types are immutable, and `View` keeps `data` alive.
    let document = unsafe { std::mem::transmute::<Document<'_>, Document<'static>>(document) };
    View::root(document, Some(data.clone().unbind())).into_python(py)
}

#[pyfunction]
#[pyo3(signature = (path, threads=None))]
fn parse_file(py: Python, path: PathBuf, threads: Option<usize>) -> PyResult<Bound<PyAny>> {
    let document = py.detach(|| glider_core::parse_file(&path, or_all_cores(threads)));
    View::root(document.map_err(file_error)?, None).into_python(py)
}

#[pyfunction]
#[pyo3(signature = (path, path_to_list, f, threads=None))]
fn for_each(
    py: Python,
    path: PathBuf,
    path_to_list: Vec<String>,
    f: Py<PyAny>,
    threads: Option<usize>,
) -> PyResult<u64> {
    let keys: Vec<&str> = path_to_list.iter().map(String::as_str).collect();
    // Calls take turns, so more threads mostly wait for the GIL.
    let threads = threads.unwrap_or(2);
    let stopped = AtomicBool::new(false);
    let raised = Mutex::new(None);
    let count = py.detach(|| {
        glider_core::for_each(&path, &keys, threads, |item| {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            Python::attach(|py| {
                let call = || f.bind(py).call1((to_python(py, item, &mut Keys::new())?,));
                if let Err(error) = call() {
                    stopped.store(true, Ordering::Relaxed);
                    raised.lock().unwrap().get_or_insert(error);
                }
            })
        })
    });
    if let Some(error) = raised.into_inner().unwrap() {
        return Err(error);
    }
    count.map_err(file_error)
}

/// Keys that were seen, since most repeat. Saves making and hashing them.
type Keys<'py, 'd> = HashMap<&'d str, Bound<'py, PyString>>;
/// Most keys to remember, for documents where they do not repeat.
const MAX_KEYS: usize = 1024;

fn scalar_to_python<'py>(py: Python<'py>, value: Value) -> Bound<'py, PyAny> {
    match value {
        Value::Null => py.None().into_bound(py),
        Value::Bool(b) => PyBool::new(py, b).to_owned().into_any(),
        Value::Int(n) => PyInt::new(py, n).into_any(),
        Value::UInt(n) => PyInt::new(py, n).into_any(),
        Value::Float(n) => PyFloat::new(py, n).into_any(),
        Value::String(s) => PyString::new(py, s).into_any(),
        Value::Array(_) | Value::Object(_) => unreachable!("not a scalar"),
    }
}

/// Nesting is limited, so this may recurse.
fn to_python<'py, 'd>(
    py: Python<'py>,
    value: Value<'d>,
    keys: &mut Keys<'py, 'd>,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Value::Array(array) => {
            let list = PyList::empty(py);
            for item in array.iter() {
                list.append(to_python(py, item, keys)?)?;
            }
            Ok(list.into_any())
        }
        Value::Object(object) => {
            let dict = PyDict::new(py);
            for (key, value) in object.iter() {
                let value = to_python(py, value, keys)?;
                if let Some(key) = keys.get(key) {
                    dict.set_item(key, value)?;
                    continue;
                }
                let made = PyString::new(py, key);
                dict.set_item(&made, value)?;
                if keys.len() < MAX_KEYS {
                    keys.insert(key, made);
                }
            }
            Ok(dict.into_any())
        }
        scalar => Ok(scalar_to_python(py, scalar)),
    }
}

#[pyfunction]
#[pyo3(signature = (value, threads=None))]
fn to_json<'py>(
    value: &Bound<'py, PyAny>,
    threads: Option<usize>,
) -> PyResult<Bound<'py, PyBytes>> {
    if let Some(view) = view_of(value) {
        return view.to_json(value.py(), threads);
    }
    let mut out = String::new();
    write_python(value, threads, 0, &mut out)?;
    Ok(PyBytes::new(value.py(), out.as_bytes()))
}

fn view_of(value: &Bound<PyAny>) -> Option<View> {
    if let Ok(array) = value.cast::<Array>() {
        Some(array.get().view.clone())
    } else if let Ok(object) = value.cast::<Object>() {
        Some(object.get().view.clone())
    } else {
        None
    }
}

fn write_python(
    value: &Bound<PyAny>,
    threads: Option<usize>,
    depth: usize,
    out: &mut String,
) -> PyResult<()> {
    let enter = || {
        if depth == MAX_DEPTH {
            return Err(PyValueError::new_err("nesting is too deep, or circular"));
        }
        Ok(())
    };
    let list = |items: &mut dyn Iterator<Item = Bound<PyAny>>, out: &mut String| -> PyResult<()> {
        enter()?;
        out.push('[');
        for (i, item) in items.enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_python(&item, threads, depth + 1, out)?;
        }
        out.push(']');
        Ok(())
    };
    if let Ok(s) = value.cast::<PyString>() {
        glider_core::write_string(s.to_str()?, out);
    } else if value.is_none() {
        out.push_str("null");
    } else if let Ok(b) = value.cast::<PyBool>() {
        out.push_str(if b.is_true() { "true" } else { "false" });
    } else if let Ok(n) = value.cast::<PyInt>() {
        // Not `str`, which subclasses such as enums change.
        let digits = value
            .py()
            .get_type::<PyInt>()
            .call_method1("__repr__", (n,))?;
        out.push_str(digits.cast::<PyString>()?.to_str()?);
    } else if let Ok(n) = value.cast::<PyFloat>() {
        if !n.value().is_finite() {
            return Err(PyValueError::new_err("JSON has no infinity or NaN"));
        }
        glider_core::write_float(n.value(), out);
    } else if let Ok(items) = value.cast::<PyList>() {
        list(&mut items.iter(), out)?;
    } else if let Ok(items) = value.cast::<PyTuple>() {
        list(&mut items.iter(), out)?;
    } else if let Ok(dict) = value.cast::<PyDict>() {
        enter()?;
        out.push('{');
        for (i, (key, value)) in dict.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let Ok(key) = key.cast::<PyString>() else {
                return Err(PyTypeError::new_err("keys must be str"));
            };
            glider_core::write_string(key.to_str()?, out);
            out.push(':');
            write_python(&value, threads, depth + 1, out)?;
        }
        out.push('}');
    } else if let Some(view) = view_of(value) {
        let threads = or_all_cores(threads);
        out.push_str(&value.py().detach(|| view.value.to_json(threads)));
    } else {
        let name = value.get_type().name()?;
        return Err(PyTypeError::new_err(format!("cannot write {name} as JSON")));
    }
    Ok(())
}

#[pyclass(frozen, module = "glider")]
struct Array {
    view: View,
    len: OnceLock<usize>,
}

impl Array {
    fn items(&self) -> glider_core::Array<'static> {
        match self.view.value {
            Value::Array(array) => array,
            _ => unreachable!("made from an array"),
        }
    }
}

#[pymethods]
impl Array {
    fn __len__(&self) -> usize {
        *self.len.get_or_init(|| self.items().iter().count())
    }

    fn __getitem__<'py>(&self, py: Python<'py>, index: isize) -> PyResult<Bound<'py, PyAny>> {
        let from_start = if index < 0 {
            self.__len__().checked_add_signed(index)
        } else {
            Some(index as usize)
        };
        match from_start.and_then(|index| self.view.value.at(index)) {
            Some(value) => self.view.with(value).into_python(py),
            None => Err(PyIndexError::new_err("array index out of range")),
        }
    }

    fn __iter__(&self) -> Items {
        Items {
            items: Box::new(self.items().iter().map(|value| (None, Some(value)))),
            view: self.view.clone(),
        }
    }

    #[pyo3(signature = (fields, threads=None))]
    fn columns(&self, py: Python, fields: Vec<Field>, threads: Option<usize>) -> PyResult<Table> {
        let paths: Vec<Vec<String>> = fields
            .into_iter()
            .map(|field| match field {
                Field::Key(key) => vec![key],
                Field::Path(path) => path,
            })
            .collect();
        let names: Vec<String> = paths.iter().map(|path| path.join(".")).collect();
        for (i, name) in names.iter().enumerate() {
            if paths[i].is_empty() || name.contains('\0') || names[..i].contains(name) {
                let message = format!("empty, invalid or repeated field {name:?}");
                return Err(PyValueError::new_err(message));
            }
        }
        let threads = or_all_cores(threads);
        let table = py.detach(|| columns::columns(self.items(), names, &paths, threads));
        Ok(Table(Arc::new(table.map_err(PyValueError::new_err)?)))
    }

    fn to_python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_python(py, self.view.value, &mut Keys::new())
    }

    #[pyo3(signature = (threads=None))]
    fn to_json<'py>(
        &self,
        py: Python<'py>,
        threads: Option<usize>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        self.view.to_json(py, threads)
    }

    #[pyo3(signature = (path, threads=None))]
    fn write_file(&self, py: Python, path: PathBuf, threads: Option<usize>) -> PyResult<()> {
        self.view.write_file(py, path, threads)
    }
}

#[pyclass(frozen, module = "glider")]
struct Object {
    view: View,
    len: OnceLock<usize>,
}

impl Object {
    fn members(&self) -> glider_core::Object<'static> {
        match self.view.value {
            Value::Object(object) => object,
            _ => unreachable!("made from an object"),
        }
    }
}

#[pymethods]
impl Object {
    fn __len__(&self) -> usize {
        *self.len.get_or_init(|| self.members().iter().count())
    }

    fn __contains__(&self, key: &Bound<PyAny>) -> PyResult<bool> {
        match key.cast::<PyString>() {
            Ok(key) => Ok(self.view.value.get(key.to_str()?).is_some()),
            Err(_) => Ok(false),
        }
    }

    fn __getitem__<'py>(&self, py: Python<'py>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        match self.view.value.get(key) {
            Some(value) => self.view.with(value).into_python(py),
            None => Err(PyKeyError::new_err(key.to_string())),
        }
    }

    #[pyo3(signature = (key, default=None))]
    fn get<'py>(
        &self,
        py: Python<'py>,
        key: &str,
        default: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match self.view.value.get(key) {
            Some(value) => self.view.with(value).into_python(py),
            None => Ok(default.unwrap_or_else(|| py.None().into_bound(py))),
        }
    }

    fn __iter__(&self) -> Items {
        self.keys()
    }

    fn keys(&self) -> Items {
        Items {
            items: Box::new(self.members().iter().map(|(key, _)| (Some(key), None))),
            view: self.view.clone(),
        }
    }

    fn values(&self) -> Items {
        Items {
            items: Box::new(self.members().iter().map(|(_, value)| (None, Some(value)))),
            view: self.view.clone(),
        }
    }

    fn items(&self) -> Items {
        Items {
            items: Box::new(
                self.members()
                    .iter()
                    .map(|(key, value)| (Some(key), Some(value))),
            ),
            view: self.view.clone(),
        }
    }

    fn to_python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_python(py, self.view.value, &mut Keys::new())
    }

    #[pyo3(signature = (threads=None))]
    fn to_json<'py>(
        &self,
        py: Python<'py>,
        threads: Option<usize>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        self.view.to_json(py, threads)
    }

    #[pyo3(signature = (path, threads=None))]
    fn write_file(&self, py: Python, path: PathBuf, threads: Option<usize>) -> PyResult<()> {
        self.view.write_file(py, path, threads)
    }
}

/// Where to find a column in each item.
#[derive(FromPyObject)]
enum Field {
    Key(String),
    Path(Vec<String>),
}

#[pyclass(frozen, module = "glider")]
struct Table(Arc<columns::Table>);

#[pymethods]
impl Table {
    fn __len__(&self) -> usize {
        self.0.batches.iter().map(|batch| batch.rows).sum()
    }

    /// Consumers must accept the schema as it is, so a request for another
    /// one may be ignored.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        let _ = requested_schema;
        let stream = arrow::Stream::new(self.0.clone());
        PyCapsule::new_with_value(py, stream, c"arrow_array_stream")
    }

    fn to_python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        use columns::Data;
        let dict = PyDict::new(py);
        for (i, name) in self.0.names.iter().enumerate() {
            let list = PyList::empty(py);
            for batch in &self.0.batches {
                let column = &batch.columns[i];
                for row in 0..batch.rows {
                    let value = match &column.data {
                        _ if !column.valid.get(row) => Value::Null,
                        Data::Null => Value::Null,
                        Data::Bool(v) => Value::Bool(v.get(row)),
                        Data::Int(v) => Value::Int(v[row]),
                        Data::UInt(v) => Value::UInt(v[row]),
                        Data::Float(v) => Value::Float(v[row]),
                        Data::Text(ends, text) => {
                            Value::String(&text[ends[row] as usize..ends[row + 1] as usize])
                        }
                    };
                    list.append(scalar_to_python(py, value))?;
                }
            }
            dict.set_item(name, list)?;
        }
        Ok(dict)
    }
}

/// A key, a value, or both.
type Item = (Option<&'static str>, Option<Value<'static>>);

#[pyclass(module = "glider")]
struct Items {
    items: Box<dyn Iterator<Item = Item> + Send + Sync>,
    /// Keeps what `items` reads alive.
    view: View,
}

#[pymethods]
impl Items {
    fn __iter__(this: Bound<Self>) -> Bound<Self> {
        this
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some((key, value)) = self.items.next() else {
            return Ok(None);
        };
        let key = key.map(|key| PyString::new(py, key).into_any());
        let value = value
            .map(|value| self.view.with(value).into_python(py))
            .transpose()?;
        Ok(match (key, value) {
            (Some(key), Some(value)) => Some(PyTuple::new(py, [key, value])?.into_any()),
            (key, value) => key.or(value),
        })
    }
}

#[pymodule(name = "glider")]
fn glider_module(m: &Bound<PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(parse, m)?)?;
    m.add_function(wrap_pyfunction!(parse_file, m)?)?;
    m.add_function(wrap_pyfunction!(for_each, m)?)?;
    m.add_function(wrap_pyfunction!(to_json, m)?)?;
    m.add_class::<Array>()?;
    m.add_class::<Table>()?;
    m.add_class::<Object>()
}
