//! Loads and parses a file at once: each block reads its own part, and shares
//! nothing with the others until their tapes are joined.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;

use crate::json::{segments, write_scalar};
use crate::split::{self, Cut};
use crate::tape::{Texts, Value};
use crate::{
    Block, Document, Error, ErrorKind, Kind, block, even_offsets, parallel_map,
    parse_bytes_with_threads, stitch, to_text,
};

/// Bytes to read before a block, to see whether its first byte is escaped.
const LOOK_BACK: usize = 64;
/// Bytes to read after a block, to finish the item that crosses its end.
pub(crate) const LOOK_AHEAD: usize = 64 * 1024;
/// If a block is cut short, its error is at most this far from the end: only
/// a string can be longer, and an unfinished one is reported at the end.
const LONGEST_TOKEN: usize = 16;

#[derive(Debug)]
pub enum FileError {
    Io(io::Error),
    Json(Error),
    /// There is no list where the path leads.
    NoList,
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            FileError::Io(e) => e.fmt(f),
            FileError::Json(e) => e.fmt(f),
            FileError::NoList => f.write_str("no list at this path"),
        }
    }
}

impl std::error::Error for FileError {}

/// Loads and parses a file with up to `threads` threads.
pub fn parse_file(path: &Path, threads: usize) -> Result<Document<'static>, FileError> {
    use std::os::unix::fs::FileExt;

    let file = File::open(path).map_err(FileError::Io)?;
    let len = file.metadata().map_err(FileError::Io)?.len() as usize;
    let offsets = even_offsets(len, threads);
    if !offsets.is_empty() {
        let read = |at: usize, into: &mut [u8]| file.read_exact_at(into, at as u64);
        let parsed = parse_parts(&read, len, &offsets, LOOK_AHEAD, threads);
        if let Some(document) = parsed.map_err(FileError::Io)? {
            return Ok(document);
        }
    }
    // Small, or invalid: parsing in order gives the right error.
    let bytes = std::fs::read(path).map_err(FileError::Io)?;
    parse_owned(bytes).map_err(FileError::Json)
}

/// Like [`parse_file`], but maps the file into memory instead of copying it.
/// Faster if the system has the file cached.
///
/// # Safety
///
/// Nothing may change or shorten the file, in this process or any other, until
/// the document is dropped. Strings would change while borrowed, which is
/// undefined behaviour, and reading past the new end kills the process.
pub unsafe fn parse_file_mapped(
    path: &Path,
    threads: usize,
) -> Result<Document<'static>, FileError> {
    let file = File::open(path).map_err(FileError::Io)?;
    let len = file.metadata().map_err(FileError::Io)?.len() as usize;
    if len == 0 {
        // Cannot be mapped, and is not a document.
        return parse_owned(Vec::new()).map_err(FileError::Json);
    }
    let mapping = Mapping::new(&file, len).map_err(FileError::Io)?;
    let Document { tapes, spans, .. } =
        parse_bytes_with_threads(mapping.bytes(), threads).map_err(FileError::Json)?;
    Ok(Document {
        texts: Texts::Mapped(mapping),
        tapes,
        spans,
    })
}

/// Writes a value to a file as JSON, with up to `threads` threads. The text is
/// that of [`Value::to_json`], but only one block per thread is in memory.
///
/// Replaces the file if there is one. After an error, what is there is
/// incomplete.
pub fn write_file(path: &Path, value: Value, threads: usize) -> io::Result<()> {
    use std::io::Write;

    let mut file = File::create(path)?;
    let segments = segments(value);
    if segments.is_empty() {
        let mut out = String::new();
        write_scalar(value, &mut out);
        return file.write_all(out.as_bytes());
    }
    let turns = Mutex::new(Turns {
        next: 0,
        stopped: false,
    });
    let changed = Condvar::new();
    let next = AtomicUsize::new(0);
    let work = || {
        // Also when this panics, so that no other thread waits forever.
        let stop = Defer(|| {
            turns.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
            changed.notify_all();
        });
        let mut out = String::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(segment) = segments.get(i) else {
                break;
            };
            out.clear();
            segment.write(&mut out);
            // One at a time and in order: systems lock a file while writing
            // to it, so more threads would only get in each other's way.
            let guard = turns.lock().unwrap();
            let turn = changed
                .wait_while(guard, |turn| !turn.stopped && turn.next != i)
                .unwrap();
            if turn.stopped {
                break;
            }
            drop(turn);
            (&file).write_all(out.as_bytes())?;
            turns.lock().unwrap().next += 1;
            changed.notify_all();
        }
        std::mem::forget(stop);
        Ok(())
    };
    thread::scope(|scope| {
        let others: Vec<_> = (1..threads.min(segments.len()))
            .map(|_| scope.spawn(work))
            .collect();
        let mut result = work();
        for other in others {
            let other = other
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            result = result.and(other);
        }
        result
    })
}

/// Whose turn it is to write to the file.
struct Turns {
    next: usize,
    /// A thread failed, and may never take its turn.
    stopped: bool,
}

struct Defer<F: Fn()>(F);

impl<F: Fn()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// A file in memory, for reading only.
pub(crate) struct Mapping {
    start: NonNull<u8>,
    len: usize,
}

// SAFETY: it owns the mapping, and only ever reads from it.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    /// `len` must not be 0.
    fn new(file: &File, len: usize) -> io::Result<Self> {
        // SAFETY: the system picks a free range of addresses.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let start = NonNull::new(start.cast()).expect("not mapped at 0");
        Ok(Mapping { start, len })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: mapped until `self` is dropped. The caller of
        // `parse_file_mapped` promised that the file stays as it is.
        unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is what `new` mapped, and nothing borrows it any more.
        unsafe { libc::munmap(self.start.as_ptr().cast(), self.len) };
    }
}

fn parse_owned(bytes: Vec<u8>) -> Result<Document<'static>, Error> {
    let text = to_text(bytes).map_err(|e| Error {
        kind: ErrorKind::BadUtf8,
        offset: e.utf8_error().valid_up_to(),
    })?;
    let (whole, _) = block::parse(&text, 0, text.len())?;
    Ok(Document {
        texts: Texts::PerBlock(vec![text]),
        tapes: vec![whole.tape],
        spans: Vec::new(),
    })
}

/// Fills the slice with the bytes at an offset.
pub(crate) type ReadAt<'r> = dyn Fn(usize, &mut [u8]) -> io::Result<()> + Sync + 'r;

/// `None` means that the document is invalid, or too odd to parse in parts.
fn parse_parts(
    read: &ReadAt,
    len: usize,
    offsets: &[usize],
    look_ahead: usize,
    threads: usize,
) -> io::Result<Option<Document<'static>>> {
    let mut bounds = vec![0];
    bounds.extend_from_slice(offsets);
    bounds.push(len);
    let readings = parallel_map(bounds.len() - 1, threads, |i| {
        let part = Part {
            read,
            len,
            from: bounds[i],
            to: bounds[i + 1],
            first: i == 0,
        };
        part.parse(look_ahead)
    });
    let mut blocks = Vec::new();
    for reading in readings {
        blocks.extend(reading?);
    }
    Ok(stitch(blocks).map(|(document, texts)| Document {
        texts: Texts::PerBlock(texts.into_iter().map(|loaded| loaded.text).collect()),
        ..document
    }))
}

/// What a block loaded: a piece of the file that starts at `base`.
pub(crate) struct Loaded {
    pub base: usize,
    pub text: String,
}

pub(crate) struct Part<'r> {
    pub read: &'r ReadAt<'r>,
    /// Of the whole file.
    pub len: usize,
    pub from: usize,
    pub to: usize,
    /// Whether this part starts the document.
    pub first: bool,
}

impl Part<'_> {
    /// Usually gives one block. Gives two if it cannot tell whether it starts
    /// inside a string: only one starts where the block before it ends. That
    /// block also checks the bytes before the cut.
    pub fn parse(&self, look_ahead: usize) -> io::Result<Vec<Block<Loaded>>> {
        let base = self.from.saturating_sub(LOOK_BACK);
        let end = (self.to + look_ahead).min(self.len);
        let mut bytes = vec![0; end - base];
        (self.read)(base, &mut bytes)?;

        let (from, to) = (self.from - base, self.to - base);
        if base > 0 && bytes[..from].iter().all(|&b| b == b'\\') {
            return Ok(Vec::new()); // Cannot tell what is escaped.
        }
        let (outside, inside) = if self.first {
            (Cut::At(0), Cut::Impossible)
        } else {
            let cut = |in_string| split::find_cut(&bytes, from, to, in_string);
            (cut(false), cut(true))
        };
        let mut blocks = Vec::new();
        if let Cut::At(start) = inside
            && inside != outside
        {
            blocks.extend(self.parse_from(bytes.clone(), base, start, None, look_ahead)?);
        }
        if let Cut::At(start) = outside {
            blocks.extend(self.parse_from(bytes, base, start, None, look_ahead)?);
        }
        // The one that is right is found by its start, going forwards.
        blocks.sort_by_key(|block| block.start);
        Ok(blocks)
    }

    /// Parses from `start`, inside the containers `around`.
    pub fn parse_again(
        &self,
        start: usize,
        around: &[Kind],
        look_ahead: usize,
    ) -> io::Result<Result<Block<Loaded>, Error>> {
        let end = (self.to.max(start) + look_ahead).min(self.len);
        let mut bytes = vec![0; end - start];
        (self.read)(start, &mut bytes)?;
        self.parse_from(bytes, start, 0, Some(around), look_ahead)
    }

    /// `base` is where `bytes` start in the file, and `start` is within them.
    fn parse_from(
        &self,
        mut bytes: Vec<u8>,
        base: usize,
        start: usize,
        around: Option<&[Kind]>,
        mut look_ahead: usize,
    ) -> io::Result<Result<Block<Loaded>, Error>> {
        // Not part of this block, and may start in the middle of a character.
        bytes[..start].fill(b' ');
        loop {
            let at_end = base + bytes.len() == self.len;
            if !at_end {
                // Drops a last character that is cut short, or checking would
                // fail and start over. Those have up to 3 of their bytes.
                let lead = bytes.iter().rev().take(3).position(|&b| b >= 0xC0);
                bytes.truncate(bytes.len() - lead.map_or(0, |back| back + 1));
            }
            let text = match to_text(bytes) {
                Ok(text) => text,
                Err(e) => {
                    return Ok(Err(Error {
                        kind: ErrorKind::BadUtf8,
                        offset: base + e.utf8_error().valid_up_to(),
                    }));
                }
            };
            let around = around.or(self.first.then_some(&[]));
            match block::parse_within(&text, start, self.to.saturating_sub(base), around) {
                Ok((partial, next)) if next.is_some() || at_end => {
                    let next = next.map(|next| base + next);
                    return Ok(Ok(Block {
                        start: base + start,
                        partial,
                        next,
                        text: Loaded { base, text },
                    }));
                }
                Err(e) if at_end || e.offset + LONGEST_TOKEN < text.len() => {
                    return Ok(Err(Error {
                        offset: base + e.offset,
                        ..e
                    }));
                }
                // The buffer ended before the block did.
                _ => {}
            }
            look_ahead = (look_ahead * 8).max(LONGEST_TOKEN);
            bytes = text.into_bytes();
            let loaded = bytes.len();
            bytes.resize((self.to.max(base) + look_ahead).min(self.len) - base, 0);
            (self.read)(base + loaded, &mut bytes[loaded..])?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_sequential;

    fn check(bytes: &[u8], offsets: &[usize], look_ahead: usize) {
        let read = |at: usize, into: &mut [u8]| {
            into.copy_from_slice(&bytes[at..at + into.len()]);
            Ok(())
        };
        let parsed = parse_parts(&read, bytes.len(), offsets, look_ahead, 1).unwrap();
        let expected = std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| parse_sequential(text).ok());
        let shown = String::from_utf8_lossy(bytes);
        assert_eq!(
            parsed, expected,
            "{shown:.200} split at {offsets:?}, {look_ahead} ahead"
        );
    }

    const DOCS: &[&str] = &[
        r#"[{"a":1},{"key":"value, \"x\", \\"},{"é€😀":[1,2,{"z":null}]},true,-12.5e3]"#,
        r#"{"a":{"b":[[1,[2,[3,"\ud83d\ude00,"],4],5],6]},"c":"😀,😀,","d":[],"e":{}}   "#,
        r#"[",",",",",",",",[1,2],"1,2,3",4]"#,
        r#""one, long, string""#,
        "[1,2],3",
        "[1,2",
        "1,2",
        "[1,2,]",
        "[1,\"a\":2]",
        "[1,truex,2]",
        "",
    ];

    #[test]
    fn parts_match_whole() {
        for doc in DOCS {
            for a in 0..=doc.len() {
                for b in a..=doc.len() {
                    for look_ahead in [0, 1, 5, 1000] {
                        check(doc.as_bytes(), &[a, b], look_ahead);
                    }
                }
            }
        }
    }

    #[test]
    fn damaged_parts_match_whole() {
        let mut seed = 7u64;
        let mut below = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..100_000 {
            let mut bytes = DOCS[below(4)].as_bytes().to_vec();
            for _ in 0..below(3) {
                let at = below(bytes.len());
                bytes[at] = b"\"\\,:[]{}1 x\x01\x80\xC3\xF0"[below(15)];
            }
            let mut offsets: Vec<usize> = (0..below(6)).map(|_| below(bytes.len() + 1)).collect();
            offsets.sort_unstable();
            check(&bytes, &offsets, [0, 3, 20][below(3)]);
        }
    }

    /// Strings much longer than a block, and long runs of backslashes.
    #[test]
    fn oversized_strings() {
        for body in [
            "x".repeat(5000),
            "1,2,".repeat(1200),
            "\\\\".repeat(2500),
            "é".repeat(2500),
        ] {
            let doc = format!("[1,\"{body}\",[2,{{\"a\":\"{body}\"}}],3]");
            for shift in 0..5 {
                let offsets: Vec<usize> = (1..8).map(|i| doc.len() * i / 8 + shift).collect();
                let read = |at: usize, into: &mut [u8]| {
                    into.copy_from_slice(&doc.as_bytes()[at..at + into.len()]);
                    Ok(())
                };
                let parsed = parse_parts(&read, doc.len(), &offsets, 10, 1).unwrap();
                // Giving up is only fine when nothing but backslashes is near.
                if body.starts_with('\\') && parsed.is_none() {
                    continue;
                }
                assert_eq!(parsed.unwrap(), parse_sequential(&doc).unwrap());
            }
        }
    }

    #[test]
    fn real_files() {
        let path = std::env::temp_dir().join(format!("glider-test-{}.json", std::process::id()));
        let mut doc = format!(
            "[{}1]",
            "{\"name\":\"é, \\\"x\\\"\",\"n\":[1.5,-2]},".repeat(30_000)
        );
        std::fs::write(&path, &doc).unwrap();
        let parsed = parse_file(&path, 4).unwrap();
        assert!(parsed.block_count() > 1);
        assert_eq!(parsed, parse_sequential(&doc).unwrap());

        doc.replace_range(doc.len() / 2..doc.len() / 2 + 1, "\u{1}");
        std::fs::write(&path, &doc).unwrap();
        let Err(FileError::Json(error)) = parse_file(&path, 4) else {
            panic!("should be invalid")
        };
        assert_eq!(error, parse_sequential(&doc).unwrap_err());

        std::fs::remove_file(&path).unwrap();
        assert!(matches!(parse_file(&path, 4), Err(FileError::Io(_))));
    }

    #[test]
    fn mapped_file_matches_text() {
        let path = std::env::temp_dir().join(format!("glider-mapped-{}.json", std::process::id()));
        let long = format!("[{}{}]", "{\"é\":\"a\\n\",\"b\":-1.5},".repeat(20_000), "1");
        for text in DOCS
            .iter()
            .copied()
            .chain([&*long, "", " ", "[1,", "[\"a]"])
        {
            std::fs::write(&path, text).unwrap();
            for threads in [1, 4] {
                // SAFETY: nothing else knows about this file.
                match (
                    unsafe { parse_file_mapped(&path, threads) },
                    parse_sequential(text),
                ) {
                    (Ok(found), Ok(expected)) => assert!(found == expected, "{text:.200}"),
                    (Err(FileError::Json(found)), Err(expected)) => assert_eq!(found, expected),
                    (found, _) => panic!("{text:.200}: {:?}", found.map(|_| ())),
                }
            }
        }
        std::fs::write(&path, b"[\"\xff\"]").unwrap();
        // SAFETY: as above.
        let found = unsafe { parse_file_mapped(&path, 4) };
        assert!(matches!(found, Err(FileError::Json(e)) if e.kind == ErrorKind::BadUtf8));
        std::fs::remove_file(&path).unwrap();
        // SAFETY: there is no file.
        let found = unsafe { parse_file_mapped(&path, 4) };
        assert!(matches!(found, Err(FileError::Io(_))));
    }
}
