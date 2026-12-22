//! The parsed document: a flat list of words per block, in document order.
//!
//! Each value is one word, or two for large or fractional numbers and huge
//! strings. The low 4 bits are a tag. A container is one word that says where
//! its children end; the children follow it, possibly into later blocks. An
//! object's children alternate between keys and values.

use std::fmt;

use crate::{Kind, parallel_map};

const TAG_BITS: u32 = 4;
const LEN_BITS: u32 = 24;
const OFFSET_BITS: u32 = 36;
const END_BITS: u32 = 40;

pub const NULL: u64 = 0;
pub const FALSE: u64 = 1;
pub const TRUE: u64 = 2;
/// A signed 60-bit integer in the word itself.
const INT: u64 = 3;
/// The next word holds the number.
const BIG_INT: u64 = 4;
const UINT: u64 = 5;
const FLOAT: u64 = 6;
/// Offset and length in the input.
const PLAIN: u64 = 7;
/// Offset and length in `Tape::unescaped`.
const UNESCAPED: u64 = 8;
/// As above, with the length in the next word.
const LONG_PLAIN: u64 = 9;
const LONG_UNESCAPED: u64 = 10;
/// How many blocks later the children end, and the index there.
const ARRAY: u64 = 11;
const OBJECT: u64 = 12;
/// The next word holds digits, to divide by a power of 10 when read. The power
/// is above the lowest bit, which tells whether the number is negative.
const DECIMAL: u64 = 13;

/// The word for a container, or `None` if the document is too big for it.
#[inline]
pub fn container(kind: Kind, blocks: usize, end: usize) -> Option<u64> {
    let tag = match kind {
        Kind::Array => ARRAY,
        Kind::Object => OBJECT,
    };
    if end >> END_BITS != 0 || blocks >> (64 - TAG_BITS - END_BITS) != 0 {
        return None;
    }
    Some((((blocks as u64) << END_BITS | end as u64) << TAG_BITS) | tag)
}

/// What one block adds to the document.
#[derive(Default)]
pub struct Tape {
    pub words: Vec<u64>,
    /// Contents of the strings that had escapes, one after another.
    pub unescaped: String,
}

impl Tape {
    #[inline]
    pub fn int(&mut self, n: i64) {
        let word = (n << TAG_BITS) as u64 | INT;
        if word as i64 >> TAG_BITS == n {
            self.words.push(word);
        } else {
            self.words.extend([BIG_INT, n as u64]);
        }
    }

    pub fn uint(&mut self, n: u64) {
        self.words.extend([UINT, n]);
    }

    #[inline]
    pub fn float(&mut self, n: f64) {
        self.words.push(FLOAT);
        self.words.push(n.to_bits());
    }

    /// `places` must be from 1 to 27.
    #[inline]
    pub fn decimal(&mut self, negative: bool, digits: u64, places: usize) {
        self.words
            .push((places as u64) << (TAG_BITS + 1) | (negative as u64) << TAG_BITS | DECIMAL);
        self.words.push(digits);
    }

    #[inline]
    pub fn plain(&mut self, offset: usize, len: usize) {
        self.string(offset, len, PLAIN, LONG_PLAIN);
    }

    /// Adds the string that starts at `offset` in `unescaped` and ends it.
    pub fn unescaped_from(&mut self, offset: usize) {
        self.string(
            offset,
            self.unescaped.len() - offset,
            UNESCAPED,
            LONG_UNESCAPED,
        );
    }

    #[inline]
    fn string(&mut self, offset: usize, len: usize, tag: u64, long_tag: u64) {
        if len >> LEN_BITS == 0 && offset as u64 >> OFFSET_BITS == 0 {
            self.words
                .push((offset as u64) << (LEN_BITS + TAG_BITS) | (len as u64) << TAG_BITS | tag);
        } else {
            self.words
                .extend([(offset as u64) << TAG_BITS | long_tag, len as u64]);
        }
    }
}

/// A parsed document. Freeing it takes a few steps per block, not per value.
pub struct Document<'a> {
    pub(crate) texts: Texts<'a>,
    pub(crate) tapes: Vec<Tape>,
    /// All containers that span blocks, in document order, and the places
    /// inside them where a child starts at or after the start of a block.
    pub(crate) spans: Vec<(Cursor, Vec<Cursor>)>,
}

/// What the offsets of plain strings refer to.
pub(crate) enum Texts<'a> {
    /// The whole input, for every block.
    Shared(&'a str),
    /// What each block loaded.
    PerBlock(Vec<String>),
    /// As `Shared`. Only for a mapping that was checked to be UTF-8.
    #[cfg(unix)]
    Mapped(crate::file::Mapping),
}

/// A place on the tapes. The end of a block and the start of the next one are
/// the same place; it is always written as the end.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Cursor {
    pub block: usize,
    pub at: usize,
}

impl Document<'_> {
    pub fn root(&self) -> Value<'_> {
        Children::new(self, Cursor { block: 0, at: 0 }, Cursor { block: 0, at: 0 }).read()
    }

    #[doc(hidden)]
    pub fn block_count(&self) -> usize {
        self.tapes.len()
    }

    /// Calls `f` for the values in a range of the first tape.
    #[cfg(unix)]
    pub(crate) fn walk<'d>(&'d self, range: std::ops::Range<usize>, f: impl FnMut(Value<'d>)) {
        let place = |at| Cursor { block: 0, at };
        Children::new(self, place(range.start), place(range.end)).for_each(f);
    }

    pub(crate) fn words(&self, block: usize) -> &[u64] {
        &self.tapes[block].words
    }

    pub(crate) fn text(&self, block: usize) -> &str {
        match &self.texts {
            Texts::Shared(text) => text,
            Texts::PerBlock(texts) => &texts[block],
            #[cfg(unix)]
            // SAFETY: whoever made this checked that it is UTF-8, and the
            // caller of `parse_file_mapped` promised that it does not change.
            Texts::Mapped(mapping) => unsafe { std::str::from_utf8_unchecked(mapping.bytes()) },
        }
    }
}

/// A view of one value. Copying it is cheap.
#[derive(Clone, Copy, PartialEq)]
pub enum Value<'d> {
    Null,
    Bool(bool),
    /// Integers that fit in an `i64`.
    Int(i64),
    /// Integers above `i64::MAX` that fit in a `u64`.
    UInt(u64),
    Float(f64),
    String(&'d str),
    Array(Array<'d>),
    Object(Object<'d>),
}

impl<'d> Value<'d> {
    /// Looks up an object member. Linear; the last duplicate wins.
    pub fn get(&self, key: &str) -> Option<Value<'d>> {
        match self {
            Value::Object(object) => object
                .iter()
                .filter(|(k, _)| *k == key)
                .last()
                .map(|(_, v)| v),
            _ => None,
        }
    }

    /// Looks up an array element. Linear, but skips over nested values.
    pub fn at(&self, index: usize) -> Option<Value<'d>> {
        match self {
            Value::Array(array) => array.iter().nth(index),
            _ => None,
        }
    }
}

/// One value as it is on a tape.
#[derive(Clone, Copy)]
pub(crate) enum Word {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Decimal {
        negative: bool,
        digits: u64,
        places: usize,
    },
    /// In the input.
    Plain {
        start: usize,
        len: usize,
    },
    /// In `Tape::unescaped`.
    Unescaped {
        start: usize,
        len: usize,
    },
    /// How many blocks later the children end, and the index there.
    Container(Kind, usize, usize),
}

impl Word {
    /// The value at `at`, and how many words it takes, without its children.
    #[inline(always)]
    pub fn read(words: &[u64], at: usize) -> (Word, usize) {
        let word = words[at];
        let payload = word >> TAG_BITS;
        let start = (payload >> LEN_BITS) as usize;
        let len = (payload & ((1 << LEN_BITS) - 1)) as usize;
        let second = || words[at + 1];
        match word & ((1 << TAG_BITS) - 1) {
            NULL => (Word::Null, 1),
            FALSE => (Word::Bool(false), 1),
            TRUE => (Word::Bool(true), 1),
            INT => (Word::Int(word as i64 >> TAG_BITS), 1),
            BIG_INT => (Word::Int(second() as i64), 2),
            UINT => (Word::UInt(second()), 2),
            FLOAT => (Word::Float(f64::from_bits(second())), 2),
            DECIMAL => {
                let word = Word::Decimal {
                    negative: payload & 1 == 1,
                    digits: second(),
                    places: (payload >> 1) as usize,
                };
                (word, 2)
            }
            PLAIN => (Word::Plain { start, len }, 1),
            UNESCAPED => (Word::Unescaped { start, len }, 1),
            tag @ (LONG_PLAIN | LONG_UNESCAPED) => {
                let (start, len) = (payload as usize, second() as usize);
                if tag == LONG_PLAIN {
                    (Word::Plain { start, len }, 2)
                } else {
                    (Word::Unescaped { start, len }, 2)
                }
            }
            tag => {
                let kind = if tag == ARRAY {
                    Kind::Array
                } else {
                    Kind::Object
                };
                let blocks = (payload >> END_BITS) as usize;
                let end = (payload & ((1 << END_BITS) - 1)) as usize;
                (Word::Container(kind, blocks, end), 1)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Children<'d> {
    pub doc: &'d Document<'d>,
    /// The tape of the block that `at` is in.
    words: &'d [u64],
    pub at: Cursor,
    pub end: Cursor,
}

impl<'d> Iterator for Children<'d> {
    type Item = Value<'d>;

    #[inline]
    fn next(&mut self) -> Option<Value<'d>> {
        if self.at == self.end {
            return None;
        }
        Some(self.read())
    }
}

impl<'d> Children<'d> {
    #[inline]
    fn new(doc: &'d Document<'d>, at: Cursor, end: Cursor) -> Self {
        Children {
            doc,
            words: doc.words(at.block),
            at,
            end,
        }
    }

    #[cold]
    fn next_block(&mut self) {
        self.at = Cursor {
            block: self.at.block + 1,
            at: 0,
        };
        self.words = self.doc.words(self.at.block);
    }

    /// Reads the value at `at`, and moves to the one after it.
    #[inline]
    fn read(&mut self) -> Value<'d> {
        if self.at.at == self.words.len() {
            // Every block has at least one word.
            self.next_block();
        }
        let (word, len) = Word::read(self.words, self.at.at);
        self.at.at += len;
        let block = self.at.block;
        match word {
            Word::Null => Value::Null,
            Word::Bool(b) => Value::Bool(b),
            Word::Int(n) => Value::Int(n),
            Word::UInt(n) => Value::UInt(n),
            Word::Float(n) => Value::Float(n),
            Word::Decimal {
                negative,
                digits,
                places,
            } => {
                let value = crate::number::decimal(digits, places).expect("at most 27 places");
                Value::Float(if negative { -value } else { value })
            }
            Word::Plain { start, len } => Value::String(&self.doc.text(block)[start..start + len]),
            Word::Unescaped { start, len } => {
                Value::String(&self.doc.tapes[block].unescaped[start..start + len])
            }
            Word::Container(kind, blocks, end) => {
                let end = Cursor {
                    block: block + blocks,
                    at: end,
                };
                let children = Children { end, ..*self };
                self.at = end;
                if blocks > 0 {
                    self.words = self.doc.words(end.block);
                }
                match kind {
                    Kind::Array => Value::Array(Array(children)),
                    Kind::Object => Value::Object(Object(children)),
                }
            }
        }
    }

    /// Splits where blocks do. A part is never empty, unless the whole is.
    fn parts(self) -> impl Iterator<Item = Children<'d>> {
        // The first part has the same start as the whole, so splits after its
        // end are left out. No other part follows the start of a container
        // that spans blocks. So a part does not split further.
        let open = Cursor {
            at: self.at.at - 1,
            ..self.at
        };
        let spans = &self.doc.spans;
        let splits: &'d [Cursor] = match spans.binary_search_by_key(&open, |span| span.0) {
            Ok(found) => &spans[found].1,
            Err(_) => &[],
        };
        let splits = &splits[..splits.partition_point(|&split| split < self.end)];
        let starts = std::iter::once(self.at).chain(splits.iter().copied());
        let ends = splits.iter().copied().chain(std::iter::once(self.end));
        starts
            .zip(ends)
            .map(move |(at, end)| Children::new(self.doc, at, end))
    }
}

#[derive(Clone, Copy)]
pub struct Array<'d>(pub(crate) Children<'d>);

impl<'d> Array<'d> {
    /// Where the elements are on the tape, if one block has them all.
    #[cfg(unix)]
    pub(crate) fn range(&self) -> std::ops::Range<usize> {
        self.0.at.at..self.0.end.at
    }

    pub fn iter(&self) -> impl Iterator<Item = Value<'d>> + use<'d> {
        self.0
    }

    /// Splits a long array into consecutive parts, without walking over it.
    ///
    /// There is about one part per block that it was parsed from, so an array
    /// that lies within one block comes back whole.
    pub fn parts(&self) -> impl Iterator<Item = Array<'d>> + use<'d> {
        self.0.parts().map(Array)
    }

    /// Calls `f` for each of the [`parts`](Self::parts), on up to `threads`
    /// threads. The results are in document order.
    pub fn map_parts<T: Send>(&self, threads: usize, f: impl Fn(Array<'d>) -> T + Sync) -> Vec<T> {
        let parts: Vec<_> = self.parts().collect();
        parallel_map(parts.len(), threads, |i| f(parts[i]))
    }
}

#[derive(Clone, Copy)]
pub struct Object<'d>(pub(crate) Children<'d>);

impl<'d> Object<'d> {
    /// Members in document order, duplicates included.
    pub fn iter(&self) -> impl Iterator<Item = (&'d str, Value<'d>)> + use<'d> {
        let mut children = self.0;
        std::iter::from_fn(move || {
            let Value::String(key) = children.next()? else {
                unreachable!("keys are strings")
            };
            Some((key, children.next()?))
        })
    }

    /// Like [`Array::parts`].
    pub fn parts(&self) -> impl Iterator<Item = Object<'d>> + use<'d> {
        self.0.parts().map(Object)
    }

    /// Like [`Array::map_parts`].
    pub fn map_parts<T: Send>(&self, threads: usize, f: impl Fn(Object<'d>) -> T + Sync) -> Vec<T> {
        let parts: Vec<_> = self.parts().collect();
        parallel_map(parts.len(), threads, |i| f(parts[i]))
    }
}

impl PartialEq for Array<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl PartialEq for Object<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl PartialEq for Document<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.root() == other.root()
    }
}

impl fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(b) => b.fmt(f),
            Value::Int(n) => n.fmt(f),
            Value::UInt(n) => n.fmt(f),
            Value::Float(n) => n.fmt(f),
            Value::String(s) => s.fmt(f),
            Value::Array(a) => f.debug_list().entries(a.iter()).finish(),
            Value::Object(o) => f.debug_map().entries(o.iter()).finish(),
        }
    }
}

impl fmt::Debug for Document<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.root().fmt(f)
    }
}
