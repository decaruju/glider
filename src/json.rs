//! Writes values as JSON, without spaces.
//!
//! A block's tape can be written without the ones before it: what it needs is
//! which containers are open at its start, and `Document::spans` has those.
//! Every block but the first starts just after a comma.

use std::fmt::Write;
use std::mem::MaybeUninit;
use std::sync::Mutex;

use crate::tape::{Array, Children, Cursor, Document, Object, Value, Word};
use crate::{Kind, parallel_map};

impl Value<'_> {
    /// Writes the value as JSON, with up to `threads` threads. There is one
    /// task per block that the value was parsed from, so one that lies within
    /// a block is written by one thread.
    ///
    /// Numbers inside a container keep their digits, unless they had an
    /// exponent or more than 19 digits: then they are written as the shortest
    /// text that reads as the same number. Duplicate keys are kept.
    pub fn to_json(&self, threads: usize) -> String {
        let mut parts = json_parts(*self, threads);
        if parts.len() == 1 {
            return parts.remove(0);
        }
        let len = parts.iter().map(String::len).sum();
        let mut out = Vec::with_capacity(len);
        join(parts, &mut out.spare_capacity_mut()[..len], threads);
        // SAFETY: `join` filled all of it, with whole strings.
        unsafe {
            out.set_len(len);
            String::from_utf8_unchecked(out)
        }
    }
}

/// The text of a value, in consecutive pieces. At least one.
#[doc(hidden)]
pub fn json_parts(value: Value, threads: usize) -> Vec<String> {
    let segments = segments(value);
    if segments.is_empty() {
        let mut out = String::new();
        write_scalar(value, &mut out);
        return vec![out];
    }
    parallel_map(segments.len(), threads, |i| {
        let mut out = String::new();
        segments[i].write(&mut out);
        out
    })
}

/// Copies the pieces one after another into `out`, which they must fill.
#[doc(hidden)]
pub fn join(parts: Vec<String>, mut out: &mut [MaybeUninit<u8>], threads: usize) {
    assert_eq!(out.len(), parts.iter().map(String::len).sum::<usize>());
    let mut tasks = Vec::with_capacity(parts.len());
    for part in parts {
        let (into, rest) = out.split_at_mut(part.len());
        out = rest;
        tasks.push(Mutex::new(Some((part, into))));
    }
    parallel_map(tasks.len(), threads, |i| {
        let (part, into) = tasks[i].lock().unwrap().take().expect("done once");
        // SAFETY: they have the same length, and `into` is borrowed mutably.
        unsafe {
            std::ptr::copy_nonoverlapping(part.as_ptr(), into.as_mut_ptr().cast(), part.len())
        }
    });
}

/// The part of a container that is on one tape.
pub(crate) struct Segment<'d> {
    doc: &'d Document<'d>,
    block: usize,
    from: usize,
    to: usize,
    /// Whether this is where the value starts.
    first: bool,
    /// Containers open at `from`, outermost first, and where they end.
    open: Vec<(Kind, Cursor)>,
}

/// Splits a container where its blocks do. Empty if the value is a scalar.
pub(crate) fn segments(value: Value) -> Vec<Segment> {
    let (
        kind,
        Children {
            doc, mut at, end, ..
        },
    ) = match value {
        Value::Array(Array(children)) => (Kind::Array, children),
        Value::Object(Object(children)) => (Kind::Object, children),
        _ => return Vec::new(),
    };
    if at != end && at.at == doc.words(at.block).len() {
        // The same place, written the other way.
        at = Cursor {
            block: at.block + 1,
            at: 0,
        };
    }
    let mut spans = doc.spans[doc.spans.partition_point(|span| span.0 < at)..]
        .iter()
        .map(|span| span.0)
        .take_while(|&open| open < end)
        .peekable();
    let mut open = vec![(kind, end)];
    (at.block..=end.block)
        .map(|block| {
            while let Some(span) = spans.next_if(|span| span.block < block) {
                let (Word::Container(kind, blocks, end), _) =
                    Word::read(doc.words(span.block), span.at)
                else {
                    unreachable!("only containers span blocks")
                };
                let block = span.block + blocks;
                open.push((kind, Cursor { block, at: end }));
            }
            open.retain(|(_, end)| end.block >= block);
            let first = block == at.block;
            Segment {
                doc,
                block,
                from: if first { at.at } else { 0 },
                to: if block == end.block {
                    end.at
                } else {
                    doc.words(block).len()
                },
                first,
                open: open.clone(),
            }
        })
        .collect()
}

impl Segment<'_> {
    pub fn write(&self, out: &mut String) {
        let words = self.doc.words(self.block);
        let text = self.doc.text(self.block);
        let unescaped = &self.doc.tapes[self.block].unescaped;
        // Where a container ends on this tape, if it does.
        let end_here = |end: Cursor| {
            if end.block == self.block {
                end.at
            } else {
                usize::MAX
            }
        };
        // A guess. Unused pages are never touched.
        out.reserve((self.to - self.from) * 12 + 16);
        let mut open: Vec<(Kind, usize)> = self
            .open
            .iter()
            .map(|&(kind, end)| (kind, end_here(end)))
            .collect();
        if self.first {
            out.push(bracket(open[0].0, true));
        }
        let (mut kind, mut end) = open.pop().expect("the value itself");
        let mut at = self.from;
        // Whether the next item is the first of its container.
        let mut fresh = self.first;
        // Whether the next item is the value of a key.
        let mut has_key = false;
        loop {
            while at == end {
                out.push(bracket(kind, false));
                fresh = false;
                let Some(around) = open.pop() else {
                    return; // The value itself ended.
                };
                (kind, end) = around;
            }
            if at == self.to {
                return;
            }
            if !fresh && !has_key {
                out.push(',');
            }
            fresh = false;
            let (word, len) = Word::read(words, at);
            at += len;
            match word {
                Word::Null => out.push_str("null"),
                Word::Bool(true) => out.push_str("true"),
                Word::Bool(false) => out.push_str("false"),
                Word::Int(n) => out.push_str(itoa::Buffer::new().format(n)),
                Word::UInt(n) => out.push_str(itoa::Buffer::new().format(n)),
                Word::Float(n) => write_float(n, out),
                Word::Decimal {
                    negative,
                    digits,
                    places,
                } => write_decimal(negative, digits, places, out),
                // It had no escapes, so it needs none. Takes its quotes too.
                Word::Plain { start, len } => out.push_str(&text[start - 1..start + len + 1]),
                Word::Unescaped { start, len } => write_string(&unescaped[start..start + len], out),
                Word::Container(inner, blocks, inner_end) => {
                    out.push(bracket(inner, true));
                    open.push((kind, end));
                    kind = inner;
                    end = if blocks == 0 { inner_end } else { usize::MAX };
                    fresh = true;
                    has_key = false;
                    continue;
                }
            }
            has_key = kind == Kind::Object && !has_key;
            if has_key {
                out.push(':');
            }
        }
    }
}

fn bracket(kind: Kind, open: bool) -> char {
    match (kind, open) {
        (Kind::Array, true) => '[',
        (Kind::Array, false) => ']',
        (Kind::Object, true) => '{',
        (Kind::Object, false) => '}',
    }
}

/// Writes a value that is not a container.
pub(crate) fn write_scalar(value: Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        Value::Int(n) => out.push_str(itoa::Buffer::new().format(n)),
        Value::UInt(n) => out.push_str(itoa::Buffer::new().format(n)),
        Value::Float(n) => write_float(n, out),
        Value::String(s) => write_string(s, out),
        Value::Array(_) | Value::Object(_) => unreachable!("not a scalar"),
    }
}

/// Parsing never gives infinities or NaN, but anyone can make such a `Value`.
/// JSON does not have them, so they become `null`.
#[doc(hidden)]
pub fn write_float(n: f64, out: &mut String) {
    if n.is_finite() {
        // The shortest text that reads as `n`, always with a `.` or an `e`.
        write!(out, "{n:?}").expect("strings take any text");
    } else {
        out.push_str("null");
    }
}

/// Writes the digits as they were in the text.
fn write_decimal(negative: bool, digits: u64, places: usize, out: &mut String) {
    const ZEROS: &str = "0.000000000000000000000000000";
    if negative {
        out.push('-');
    }
    let mut buffer = itoa::Buffer::new();
    let digits = buffer.format(digits);
    if let Some(whole @ 1..) = digits.len().checked_sub(places) {
        out.push_str(&digits[..whole]);
        out.push('.');
        out.push_str(&digits[whole..]);
    } else {
        out.push_str(&ZEROS[..2 + places - digits.len()]);
        out.push_str(digits);
    }
}

#[doc(hidden)]
pub fn write_string(s: &str, out: &mut String) {
    out.push('"');
    let mut from = 0;
    for (i, byte) in s.bytes().enumerate() {
        if byte >= b' ' && byte != b'"' && byte != b'\\' {
            continue;
        }
        out.push_str(&s[from..i]);
        from = i + 1;
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            _ => write!(out, "\\u{byte:04x}").expect("strings take any text"),
        }
    }
    out.push_str(&s[from..]);
    out.push('"');
}
