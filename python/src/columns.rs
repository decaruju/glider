//! Takes fields out of a list of objects, on many threads and without the GIL.
//! Each part of the list becomes a batch, in the memory layout of Arrow.

use glider_core::{Array, Value};

/// The type of a column.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// Only nulls.
    Null,
    Bool,
    Int,
    UInt,
    Float,
    Text,
}

impl Kind {
    /// The type for the values of both. Negative integers do not fit in `UInt`:
    /// then it has to be `Float`, whatever the order in which values come.
    fn join(self, other: Kind) -> Option<Kind> {
        use Kind::*;
        match (self, other) {
            (a, b) if a == b => Some(a),
            (Null, kind) | (kind, Null) => Some(kind),
            (Int, UInt) | (UInt, Int) => Some(UInt),
            (Int | UInt, Float) | (Float, Int | UInt) => Some(Float),
            _ => None,
        }
    }
}

/// Bits, lowest first.
#[derive(Default)]
pub struct Bits {
    pub bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    fn push(&mut self, bit: bool) {
        if self.len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        self.bytes[self.len / 8] |= (bit as u8) << (self.len % 8);
        self.len += 1;
    }

    pub fn get(&self, i: usize) -> bool {
        self.bytes[i / 8] >> (i % 8) & 1 == 1
    }
}

/// One slot per row, also for nulls.
pub enum Data {
    Null,
    Bool(Bits),
    Int(Vec<i64>),
    UInt(Vec<u64>),
    Float(Vec<f64>),
    /// Where each text starts, then where the last ends.
    Text(Vec<i64>, String),
}

/// One field of the rows of one batch.
pub struct Column {
    pub data: Data,
    /// Whether each row has a value.
    pub valid: Bits,
    pub nulls: usize,
}

impl Column {
    fn new() -> Self {
        Column {
            data: Data::Null,
            valid: Bits::default(),
            nulls: 0,
        }
    }

    fn kind(&self) -> Kind {
        match self.data {
            Data::Null => Kind::Null,
            Data::Bool(_) => Kind::Bool,
            Data::Int(_) => Kind::Int,
            Data::UInt(_) => Kind::UInt,
            Data::Float(_) => Kind::Float,
            Data::Text(..) => Kind::Text,
        }
    }

    fn has_negative(&self) -> bool {
        matches!(&self.data, Data::Int(v) if v.iter().any(|&n| n < 0))
    }

    /// Changes the type to one that `join` gave. `None` if there is no way.
    fn convert(&mut self, kind: Kind) -> Option<()> {
        if self.kind() == kind {
            return Some(());
        }
        let len = self.valid.len;
        self.data = match (std::mem::replace(&mut self.data, Data::Null), kind) {
            (Data::Null, Kind::Bool) => Data::Bool(Bits {
                bytes: vec![0; len.div_ceil(8)],
                len,
            }),
            (Data::Null, Kind::Int) => Data::Int(vec![0; len]),
            (Data::Null, Kind::UInt) => Data::UInt(vec![0; len]),
            (Data::Null, Kind::Float) => Data::Float(vec![0.0; len]),
            (Data::Null, Kind::Text) => Data::Text(vec![0; len + 1], String::new()),
            (Data::Int(v), Kind::UInt) => {
                Data::UInt(v.into_iter().map(|n| n as u64).collect()) // None is negative.
            }
            (Data::Int(v), Kind::Float) => Data::Float(v.into_iter().map(|n| n as f64).collect()),
            (Data::UInt(v), Kind::Float) => Data::Float(v.into_iter().map(|n| n as f64).collect()),
            _ => return None,
        };
        Some(())
    }

    fn push(&mut self, value: Option<Value>) -> Result<(), &'static str> {
        const MIXED: &str = "has values of different types";
        let value = value.unwrap_or(Value::Null);
        let kind = match value {
            Value::Null => Kind::Null,
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Int,
            Value::UInt(_) => Kind::UInt,
            Value::Float(_) => Kind::Float,
            Value::String(_) => Kind::Text,
            Value::Array(_) | Value::Object(_) => return Err("has arrays or objects"),
        };
        if kind != Kind::Null && kind != self.kind() {
            let mut joined = self.kind().join(kind).ok_or(MIXED)?;
            let negative = matches!(value, Value::Int(n) if n < 0);
            if joined == Kind::UInt && (negative || self.has_negative()) {
                joined = Kind::Float;
            }
            self.convert(joined).ok_or(MIXED)?;
        }
        self.valid.push(kind != Kind::Null);
        self.nulls += (kind == Kind::Null) as usize;
        match (&mut self.data, value) {
            (Data::Null, _) => {}
            (Data::Bool(v), Value::Bool(b)) => v.push(b),
            (Data::Bool(v), _) => v.push(false),
            (Data::Int(v), Value::Int(n)) => v.push(n),
            (Data::Int(v), _) => v.push(0),
            (Data::UInt(v), Value::UInt(n)) => v.push(n),
            (Data::UInt(v), Value::Int(n)) => v.push(n as u64), // Not negative.
            (Data::UInt(v), _) => v.push(0),
            (Data::Float(v), Value::Float(n)) => v.push(n),
            (Data::Float(v), Value::Int(n)) => v.push(n as f64),
            (Data::Float(v), Value::UInt(n)) => v.push(n as f64),
            (Data::Float(v), _) => v.push(0.0),
            (Data::Text(ends, text), value) => {
                if let Value::String(s) = value {
                    text.push_str(s);
                }
                ends.push(text.len() as i64);
            }
        }
        Ok(())
    }
}

pub struct Batch {
    pub rows: usize,
    pub columns: Vec<Column>,
}

pub struct Table {
    pub names: Vec<String>,
    pub kinds: Vec<Kind>,
    pub batches: Vec<Batch>,
}

/// The wanted keys of an object, and what is wanted of their values.
#[derive(Default)]
struct Wanted<'k> {
    column: Option<usize>,
    members: Vec<(&'k str, Wanted<'k>)>,
}

impl<'k> Wanted<'k> {
    fn add(&mut self, path: &'k [String], column: usize) {
        let Some((key, rest)) = path.split_first() else {
            self.column = Some(column);
            return;
        };
        let at = self.members.iter().position(|(k, _)| k == key);
        let at = at.unwrap_or_else(|| {
            self.members.push((key, Wanted::default()));
            self.members.len() - 1
        });
        self.members[at].1.add(rest, column);
    }

    fn find<'d>(&self, value: Value<'d>, row: &mut [Option<Value<'d>>]) {
        if let Some(column) = self.column {
            row[column] = Some(value);
        }
        let Value::Object(object) = value else {
            return;
        };
        if self.members.is_empty() {
            return;
        }
        for (key, value) in object.iter() {
            if let Some((_, wanted)) = self.members.iter().find(|(k, _)| *k == key) {
                // The last duplicate wins, so nothing of an earlier one stays.
                wanted.forget(row);
                wanted.find(value, row);
            }
        }
    }

    fn forget(&self, row: &mut [Option<Value>]) {
        if let Some(column) = self.column {
            row[column] = None;
        }
        self.members.iter().for_each(|(_, below)| below.forget(row));
    }
}

/// `paths` are the keys that lead to each field, and must differ. The error
/// tells which column is wrong, and how.
pub fn columns(
    list: Array,
    names: Vec<String>,
    paths: &[Vec<String>],
    threads: usize,
) -> Result<Table, String> {
    let mut wanted = Wanted::default();
    for (i, path) in paths.iter().enumerate() {
        wanted.add(path, i);
    }
    let error = |i: usize, what: &str| format!("column {:?} {what}", names[i]);
    let batches = list.map_parts(threads, |part| {
        let mut columns: Vec<Column> = paths.iter().map(|_| Column::new()).collect();
        let mut row = vec![None; paths.len()];
        let mut rows = 0;
        for item in part.iter() {
            row.fill(None);
            wanted.find(item, &mut row);
            for (i, (column, value)) in columns.iter_mut().zip(&row).enumerate() {
                column.push(*value).map_err(|what| error(i, what))?;
            }
            rows += 1;
        }
        Ok(Batch { rows, columns })
    });
    let mut batches: Vec<Batch> = batches.into_iter().collect::<Result<_, String>>()?;
    let mut kinds = Vec::new();
    for i in 0..names.len() {
        let mixed = || error(i, "has values of different types");
        let mut kind = Kind::Null;
        for batch in &batches {
            kind = kind.join(batch.columns[i].kind()).ok_or_else(mixed)?;
        }
        if kind == Kind::UInt && batches.iter().any(|batch| batch.columns[i].has_negative()) {
            kind = Kind::Float;
        }
        for batch in &mut batches {
            batch.columns[i].convert(kind).ok_or_else(mixed)?;
        }
        kinds.push(kind);
    }
    Ok(Table {
        names,
        kinds,
        batches,
    })
}
