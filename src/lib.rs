//! Parses one large JSON document on many threads.
//!
//! The text is cut into blocks at arbitrary places. Each block becomes a
//! partial tree: containers it closes but did not open, complete values, and
//! containers it opens but does not close. Each is a flat tape, so the tapes in
//! order are the whole document once those containers know where they end.
//!
//! A block may start inside a string. Usually only one possibility survives a
//! look at the first few bytes. If both do, counting quotes settles it.

/// Checks that the examples in the readme compile.
#[cfg(all(doctest, unix))]
#[doc = include_str!("../README.md")]
struct Readme;

mod block;
#[cfg(unix)]
mod file;
mod index;
mod json;
mod number;
mod split;
#[cfg(unix)]
mod stream;
mod tape;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use block::Partial;
#[cfg(unix)]
pub use file::{FileError, parse_file, parse_file_mapped, write_file};
#[doc(hidden)]
pub use json::{join, json_parts, write_float, write_string};
use split::Cut;
#[cfg(unix)]
pub use stream::for_each;
pub use tape::{Array, Document, Object, Value};
use tape::{Cursor, Tape, Texts};

/// Deepest nesting accepted.
pub const MAX_DEPTH: usize = 512;

/// Blocks smaller than this are not worth handing to a thread.
const MIN_BLOCK: usize = 64 * 1024;

/// More blocks than threads, so that slow cores do not hold up the rest.
const BLOCKS_PER_THREAD: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Array,
    Object,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Eof,
    Unexpected,
    Mismatch,
    Trailing,
    TooDeep,
    TooBig,
    ControlCharacter,
    BadEscape,
    BadNumber,
    BadUtf8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    /// Byte offset in the document.
    pub offset: usize,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let what = match self.kind {
            ErrorKind::Eof => "unexpected end of input",
            ErrorKind::Unexpected => "unexpected character",
            ErrorKind::Mismatch => "mismatched bracket",
            ErrorKind::Trailing => "characters after the document",
            ErrorKind::TooDeep => "nesting is too deep",
            ErrorKind::TooBig => "document is too big",
            ErrorKind::ControlCharacter => "control character in string",
            ErrorKind::BadEscape => "invalid escape",
            ErrorKind::BadNumber => "invalid number",
            ErrorKind::BadUtf8 => "invalid UTF-8",
        };
        write!(f, "{what} at byte {}", self.offset)
    }
}

impl std::error::Error for Error {}

/// Parses with every available core.
pub fn parse(text: &str) -> Result<Document<'_>, Error> {
    parse_with_threads(text, thread::available_parallelism().map_or(1, |n| n.get()))
}

/// Parses on the calling thread only.
pub fn parse_sequential(text: &str) -> Result<Document<'_>, Error> {
    let (whole, _) = block::parse(text, 0, text.len())?;
    Ok(Document {
        texts: Texts::Shared(text),
        tapes: vec![whole.tape],
        spans: Vec::new(),
    })
}

/// Parses with up to `threads` threads; small documents use fewer.
pub fn parse_with_threads(text: &str, threads: usize) -> Result<Document<'_>, Error> {
    let offsets = even_offsets(text.len(), threads);
    if offsets.is_empty() {
        return parse_sequential(text);
    }
    // Blocks fail in ways that depend on where the cuts are. Parsing again
    // gives the error, and its position, that a normal parser would.
    parse_blocks(text, &offsets, threads).map_or_else(|| parse_sequential(text), Ok)
}

/// Checks that `bytes` are UTF-8 and parses them, with every available core.
///
/// Faster than calling `str::from_utf8` first, which uses one core. Invalid
/// UTF-8 is reported even if a syntax error comes before it.
pub fn parse_bytes(bytes: &[u8]) -> Result<Document<'_>, Error> {
    parse_bytes_with_threads(
        bytes,
        thread::available_parallelism().map_or(1, |n| n.get()),
    )
}

/// Like [`parse_bytes`], with up to `threads` threads.
pub fn parse_bytes_with_threads(bytes: &[u8], threads: usize) -> Result<Document<'_>, Error> {
    let offsets = even_offsets(bytes.len(), threads);
    let text = if is_utf8(bytes, &offsets, threads) {
        // SAFETY: `is_utf8` checked every byte, in pieces that are each valid
        // UTF-8, and valid pieces joined together are valid.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    } else {
        std::str::from_utf8(bytes).map_err(|e| Error {
            kind: ErrorKind::BadUtf8,
            offset: e.valid_up_to(),
        })?
    };
    parse_with_threads(text, threads)
}

/// Like `String::from_utf8`, but faster if they are.
#[cfg(unix)]
fn to_text(bytes: Vec<u8>) -> Result<String, std::string::FromUtf8Error> {
    if simdutf8::basic::from_utf8(&bytes).is_ok() {
        // SAFETY: just checked.
        return Ok(unsafe { String::from_utf8_unchecked(bytes) });
    }
    // Tells where the error is.
    String::from_utf8(bytes)
}

/// Checks the pieces between ascending `offsets` separately.
fn is_utf8(bytes: &[u8], offsets: &[usize], threads: usize) -> bool {
    // A character has at most 3 continuation bytes. If there are more, the
    // piece starts with one, and is rejected as it should be.
    let boundary = |at: usize| {
        let rest = &bytes[at..];
        at + rest
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count()
    };
    let mut bounds = vec![0];
    bounds.extend(offsets.iter().map(|&at| boundary(at)));
    bounds.push(bytes.len());
    parallel_map(bounds.len() - 1, threads, |i| {
        simdutf8::basic::from_utf8(&bytes[bounds[i]..bounds[i + 1]]).is_ok()
    })
    .into_iter()
    .all(|ok| ok)
}

/// Where to split a document of `len` bytes; empty if it is not worth it.
fn even_offsets(len: usize, threads: usize) -> Vec<usize> {
    if threads <= 1 {
        return Vec::new();
    }
    let blocks = (threads * BLOCKS_PER_THREAD).min(len / MIN_BLOCK);
    (1..blocks)
        .map(|i| (len as u128 * i as u128 / blocks as u128) as usize)
        .collect()
}

/// Parses with blocks that start near `offsets`, which must be ascending.
/// `None` means invalid. Exposed so that tests can put boundaries anywhere.
#[doc(hidden)]
pub fn parse_blocks<'a>(text: &'a str, offsets: &[usize], threads: usize) -> Option<Document<'a>> {
    let (document, _) = stitch(read_blocks(text, offsets, threads))?;
    Some(Document {
        texts: Texts::Shared(text),
        ..document
    })
}

/// Follows the blocks from the start of the document, and joins them.
/// Returns their texts apart, and none in the document.
fn stitch<'a, T>(blocks: Vec<Block<T>>) -> Option<(Document<'a>, Vec<T>)> {
    let mut blocks = blocks.into_iter();
    let mut stitcher = Stitcher::default();
    let mut texts = Vec::new();
    let mut next = Some(0);
    while let Some(start) = next {
        // Skips wrong readings, and blocks that the previous one ran past.
        let block = blocks.find(|block| block.start == start)?;
        stitcher.add(block.partial)?;
        texts.push(block.text);
        next = block.next;
    }
    let Stitcher {
        tapes,
        open,
        mut spans,
    } = stitcher;
    spans.sort_unstable_by_key(|span| span.0);
    open.is_empty().then_some((
        Document {
            texts: Texts::Shared(""),
            tapes,
            spans,
        },
        texts,
    ))
}

/// Joins partial trees, by telling containers that span blocks where they end.
#[derive(Default)]
struct Stitcher {
    tapes: Vec<Tape>,
    open: Vec<Open>,
    spans: Vec<(Cursor, Vec<Cursor>)>,
}

/// A container that is not closed yet.
struct Open {
    kind: Kind,
    at: Cursor,
    /// Where a child starts at or after the start of a block.
    splits: Vec<Cursor>,
}

impl Open {
    fn split(&mut self, at: Cursor) {
        // A block can end right after a container that it closes.
        if self.splits.last() != Some(&at) {
            self.splits.push(at);
        }
    }
}

impl Stitcher {
    fn add(&mut self, partial: Partial) -> Option<()> {
        let block = self.tapes.len();
        if self.open.len() as isize + partial.rise > MAX_DEPTH as isize {
            return None;
        }
        // A block starts with a child of the innermost container.
        if let (Some(innermost), Some(tape)) = (self.open.last_mut(), self.tapes.last()) {
            innermost.split(Cursor {
                block: block - 1,
                at: tape.words.len(),
            });
        }
        for (kind, end, _) in partial.closes {
            let mut closed = self.open.pop()?;
            if closed.kind != kind {
                return None;
            }
            let word = tape::container(kind, block - closed.at.block, end)?;
            self.tapes[closed.at.block].words[closed.at.at] = word;
            let end = Cursor { block, at: end };
            // Nothing followed the last child that ended here.
            if closed.splits.last() == Some(&end) {
                closed.splits.pop();
            }
            self.spans.push((closed.at, closed.splits));
            if let Some(around) = self.open.last_mut() {
                around.split(end);
            }
        }
        // The first block's middle is the document level, checked already.
        let innermost = self.open.last().map(|open| open.kind);
        if block > 0 && partial.middle.is_some() && partial.middle != innermost {
            return None;
        }
        self.open
            .extend(partial.opens.into_iter().map(|(kind, at)| Open {
                kind,
                at: Cursor { block, at },
                splits: Vec::new(),
            }));
        self.tapes.push(partial.tape);
        Some(())
    }
}

struct Block<T> {
    start: usize,
    partial: Partial,
    next: Option<usize>,
    /// The text it was parsed from, unless all blocks share it.
    text: T,
}

/// The blocks that parse, in document order.
fn read_blocks(text: &str, offsets: &[usize], threads: usize) -> Vec<Block<()>> {
    let mut bounds = vec![0];
    bounds.extend_from_slice(offsets);
    bounds.push(text.len());
    let starts = find_starts(text.as_bytes(), &bounds, threads);
    let blocks = parallel_map(starts.len(), threads, |i| {
        let start = starts[i]?;
        let (partial, next) = block::parse(text, start, bounds[i + 1]).ok()?;
        Some(Block {
            start,
            partial,
            next,
            text: (),
        })
    });
    blocks.into_iter().flatten().collect()
}

/// Where to start each block, or `None` if the one before should run past it.
fn find_starts(bytes: &[u8], bounds: &[usize], threads: usize) -> Vec<Option<usize>> {
    let count = bounds.len() - 1;
    let cuts = parallel_map(count, threads, |i| {
        if i == 0 {
            return [Cut::At(0), Cut::Impossible];
        }
        [false, true].map(|in_string| split::find_cut(bytes, bounds[i], bounds[i + 1], in_string))
    });
    let is_clear = |[outside, inside]: &[Cut; 2]| {
        outside == inside || *outside == Cut::Impossible || *inside == Cut::Impossible
    };
    let choices: Vec<Cut> = if cuts.iter().all(is_clear) {
        let choose = |[outside, inside]: [Cut; 2]| {
            if outside == Cut::Impossible {
                inside
            } else {
                outside
            }
        };
        cuts.into_iter().map(choose).collect()
    } else {
        let odd = parallel_map(count, threads, |i| {
            index::odd_quotes(bytes, bounds[i], bounds[i + 1])
        });
        let mut in_string = false;
        let choose = |([outside, inside], odd): ([Cut; 2], bool)| {
            let cut = if in_string { inside } else { outside };
            in_string ^= odd;
            cut
        };
        cuts.into_iter().zip(odd).map(choose).collect()
    };
    let start = |cut| {
        if let Cut::At(at) = cut {
            Some(at)
        } else {
            None
        }
    };
    choices.into_iter().map(start).collect()
}

/// Computes `f(0..count)` on up to `threads` threads, in order.
fn parallel_map<T: Send>(count: usize, threads: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(count));
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break;
            }
            let result = f(i);
            results.lock().unwrap().push((i, result));
        }
    };
    thread::scope(|scope| {
        for _ in 1..threads.min(count) {
            scope.spawn(work);
        }
        work();
    });
    let mut results = results.into_inner().unwrap();
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every start must be right, or a block is parsed for nothing.
    #[test]
    fn starts_are_exact() {
        let record =
            r#"{"id":1,"name":"a b","tags":["red","blue"],"note":"said \"hi\", then left, ok"},"#;
        let numbers = format!("\"{}\",", "1,2,".repeat(300));
        for unit in [record, "\",\",", &numbers, "1,2,", "\"1,\\\",2\","] {
            let text = format!("[{}1]", unit.repeat(6000 / unit.len() + 1));
            // The cuts of the whole document, found by parsing it in order.
            let mut cuts = Vec::new();
            let mut next = Some(0);
            while let Some(start) = next {
                cuts.push(start);
                next = block::parse(&text, start, start).unwrap().1;
            }
            for shift in 0..100 {
                let mut bounds: Vec<usize> = (0..10)
                    .map(|i| i * text.len() / 10 + shift.min(i * 99))
                    .collect();
                bounds.push(text.len());
                let starts = find_starts(text.as_bytes(), &bounds, 1);
                for i in 1..10 {
                    // A cut belongs to the range that holds its comma.
                    let expected = cuts
                        .iter()
                        .copied()
                        .find(|&c| c > bounds[i] && c <= bounds[i + 1]);
                    assert_eq!(starts[i], expected, "{unit:.20} from {}", bounds[i]);
                }
            }
        }
    }

    /// Every pair of split points gives the same answer as the standard library.
    #[test]
    fn utf8_pieces() {
        let valid = "aé€😀é😀€z".as_bytes();
        let mut cases = vec![
            valid.to_vec(),
            vec![0x80; 9],
            "😀".as_bytes()[..3].to_vec(),
            Vec::new(),
        ];
        for at in 0..valid.len() {
            for byte in [b'a', 0x80, 0xBF, 0xC0, 0xC3, 0xED, 0xF0, 0xFF] {
                let mut bytes = valid.to_vec();
                bytes[at] = byte;
                cases.push(bytes.clone());
                bytes.remove(at);
                cases.push(bytes);
            }
        }
        for bytes in cases {
            let expected = std::str::from_utf8(&bytes).is_ok();
            for a in 0..=bytes.len() {
                for b in a..=bytes.len() {
                    assert_eq!(
                        is_utf8(&bytes, &[a, b], 1),
                        expected,
                        "{bytes:x?} at {a}, {b}"
                    );
                }
            }
        }
    }
}
