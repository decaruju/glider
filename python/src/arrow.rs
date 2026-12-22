//! Hands a table to other libraries without copying it, through the C stream
//! interface: https://arrow.apache.org/docs/format/CStreamInterface.html

use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::Arc;

use crate::columns::{Column, Data, Kind, Table};

const NULLABLE: i64 = 2;

#[repr(C)]
pub struct Schema {
    format: *const c_char,
    name: *const c_char,
    metadata: *const c_char,
    flags: i64,
    n_children: i64,
    children: *mut *mut Schema,
    dictionary: *mut Schema,
    release: Option<unsafe extern "C" fn(*mut Schema)>,
    private_data: *mut c_void,
}

#[repr(C)]
pub struct Array {
    length: i64,
    null_count: i64,
    offset: i64,
    n_buffers: i64,
    n_children: i64,
    buffers: *mut *const c_void,
    children: *mut *mut Array,
    dictionary: *mut Array,
    release: Option<unsafe extern "C" fn(*mut Array)>,
    private_data: *mut c_void,
}

/// Whoever takes it moves it out, and sets `release` to null.
#[repr(C)]
pub struct Stream {
    get_schema: unsafe extern "C" fn(*mut Stream, *mut Schema) -> c_int,
    get_next: unsafe extern "C" fn(*mut Stream, *mut Array) -> c_int,
    get_last_error: unsafe extern "C" fn(*mut Stream) -> *const c_char,
    release: Option<unsafe extern "C" fn(*mut Stream)>,
    private_data: *mut c_void,
}

// SAFETY: it owns what it points to, which is `Send`.
unsafe impl Send for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(release) = self.release {
            // SAFETY: not released yet, or this would be null.
            unsafe { release(self) };
        }
    }
}

/// What a stream points to.
struct Position {
    table: Arc<Table>,
    next: usize,
}

impl Stream {
    pub fn new(table: Arc<Table>) -> Stream {
        Stream {
            get_schema,
            get_next,
            get_last_error,
            release: Some(release_stream),
            private_data: Box::into_raw(Box::new(Position { table, next: 0 })).cast(),
        }
    }
}

// SAFETY of these four: callers pass a stream that is not released, which
// `Stream::new` made, and room for the result.

unsafe extern "C" fn get_schema(stream: *mut Stream, out: *mut Schema) -> c_int {
    let position = unsafe { &*(*stream).private_data.cast::<Position>() };
    unsafe { out.write(table_schema(&position.table)) };
    0
}

unsafe extern "C" fn get_next(stream: *mut Stream, out: *mut Array) -> c_int {
    let position = unsafe { &mut *(*stream).private_data.cast::<Position>() };
    let array = if position.next < position.table.batches.len() {
        batch_array(&position.table, position.next)
    } else {
        // Released: the end.
        Array {
            length: 0,
            null_count: 0,
            offset: 0,
            n_buffers: 0,
            n_children: 0,
            buffers: null_mut(),
            children: null_mut(),
            dictionary: null_mut(),
            release: None,
            private_data: null_mut(),
        }
    };
    position.next += 1;
    unsafe { out.write(array) };
    0
}

unsafe extern "C" fn get_last_error(_: *mut Stream) -> *const c_char {
    null()
}

unsafe extern "C" fn release_stream(stream: *mut Stream) {
    unsafe {
        drop(Box::from_raw((*stream).private_data.cast::<Position>()));
        (*stream).release = None;
    }
}

/// What a schema points to.
struct SchemaParts {
    _format: CString,
    _name: CString,
    children: Vec<*mut Schema>,
}

fn schema(format: &str, name: &str, flags: i64, children: Vec<Schema>) -> Schema {
    let boxed = |child| Box::into_raw(Box::new(child));
    let mut parts = Box::new(SchemaParts {
        _format: CString::new(format).expect("no zeros"),
        _name: CString::new(name).expect("checked by the caller of `columns`"),
        children: children.into_iter().map(boxed).collect(),
    });
    Schema {
        format: parts._format.as_ptr(),
        name: parts._name.as_ptr(),
        metadata: null(),
        flags,
        n_children: parts.children.len() as i64,
        children: parts.children.as_mut_ptr(),
        dictionary: null_mut(),
        release: Some(release_schema),
        private_data: Box::into_raw(parts).cast(),
    }
}

unsafe extern "C" fn release_schema(this: *mut Schema) {
    // SAFETY: `schema` made it. Children may have been moved out, and are then
    // marked as released, but their boxes are still ours.
    unsafe {
        let parts = Box::from_raw((*this).private_data.cast::<SchemaParts>());
        for &child in &parts.children {
            if let Some(release) = (*child).release {
                release(child);
            }
            drop(Box::from_raw(child));
        }
        (*this).release = None;
    }
}

fn table_schema(table: &Table) -> Schema {
    let column = |(name, kind): (&String, &Kind)| {
        let format = match kind {
            Kind::Null => "n",
            Kind::Bool => "b",
            Kind::Int => "l",
            Kind::UInt => "L",
            Kind::Float => "g",
            Kind::Text => "U",
        };
        schema(format, name, NULLABLE, Vec::new())
    };
    let columns = table.names.iter().zip(&table.kinds).map(column).collect();
    schema("+s", "", 0, columns)
}

/// What an array points to.
struct ArrayParts {
    buffers: Vec<*const c_void>,
    children: Vec<*mut Array>,
    /// Has the memory of the buffers.
    _table: Arc<Table>,
}

fn array(
    rows: usize,
    nulls: usize,
    buffers: Vec<*const c_void>,
    children: Vec<Array>,
    table: &Arc<Table>,
) -> Array {
    let boxed = |child| Box::into_raw(Box::new(child));
    let mut parts = Box::new(ArrayParts {
        buffers,
        children: children.into_iter().map(boxed).collect(),
        _table: table.clone(),
    });
    Array {
        length: rows as i64,
        null_count: nulls as i64,
        offset: 0,
        n_buffers: parts.buffers.len() as i64,
        n_children: parts.children.len() as i64,
        buffers: parts.buffers.as_mut_ptr(),
        children: parts.children.as_mut_ptr(),
        dictionary: null_mut(),
        release: Some(release_array),
        private_data: Box::into_raw(parts).cast(),
    }
}

unsafe extern "C" fn release_array(this: *mut Array) {
    // SAFETY: as in `release_schema`.
    unsafe {
        let parts = Box::from_raw((*this).private_data.cast::<ArrayParts>());
        for &child in &parts.children {
            if let Some(release) = (*child).release {
                release(child);
            }
            drop(Box::from_raw(child));
        }
        (*this).release = None;
    }
}

fn batch_array(table: &Arc<Table>, i: usize) -> Array {
    let batch = &table.batches[i];
    let column = |column: &Column| {
        let valid = if column.nulls == 0 {
            null()
        } else {
            column.valid.bytes.as_ptr().cast()
        };
        let buffers = match &column.data {
            Data::Null => Vec::new(),
            Data::Bool(v) => vec![valid, v.bytes.as_ptr().cast()],
            Data::Int(v) => vec![valid, v.as_ptr().cast()],
            Data::UInt(v) => vec![valid, v.as_ptr().cast()],
            Data::Float(v) => vec![valid, v.as_ptr().cast()],
            Data::Text(ends, text) => vec![valid, ends.as_ptr().cast(), text.as_ptr().cast()],
        };
        array(batch.rows, column.nulls, buffers, Vec::new(), table)
    };
    let columns = batch.columns.iter().map(column).collect();
    array(batch.rows, 0, vec![null()], columns, table)
}
