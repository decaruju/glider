//! Goes through the items of one list in a file, with only a few blocks of it
//! in memory at a time.
//!
//! Threads load and parse blocks as `parse_file` does. Blocks are then joined
//! in order, but all that is kept of them is which containers are still open.
//! Items that lie within a block are read from its tape. An item that crosses
//! blocks is put together as text, and parsed again.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;

use crate::file::{FileError, LOOK_AHEAD, Loaded, Part, ReadAt};
use crate::tape::{Texts, Value};
use crate::{
    Block, Document, Error, ErrorKind, Kind, MAX_DEPTH, parse_sequential, parse_with_threads,
};

/// Bytes per block.
const BLOCK: usize = 2 * 1024 * 1024;
/// How many blocks per thread can be waiting for something. More lets the
/// other threads go on while a slow one holds up the order.
const WAITING_PER_THREAD: usize = 4;
/// Above this, an item that crosses blocks is worth more than one thread.
const BIG_ITEM: usize = 16 * 1024 * 1024;

/// Calls `f` for each item of the list at `path_to_list`, on up to `threads`
/// threads, and returns how many there were. For files that do not fit in
/// memory: it needs a few blocks of 2 MB per thread, or the largest item if
/// that is more.
///
/// The path is the object keys that lead to the list, and is empty if the
/// document itself is the list. With more than one thread, items come in no
/// particular order.
///
/// The whole file is checked, but as it goes: when this returns an error, `f`
/// was already called for items before it, and maybe for some after it.
pub fn for_each(
    file: &Path,
    path_to_list: &[&str],
    threads: usize,
    f: impl Fn(Value<'_>) + Sync,
) -> Result<u64, FileError> {
    use std::os::unix::fs::FileExt;

    let file = File::open(file).map_err(FileError::Io)?;
    let len = file.metadata().map_err(FileError::Io)?.len() as usize;
    let read = |at: usize, into: &mut [u8]| file.read_exact_at(into, at as u64);
    let source = Source {
        read: &read,
        len,
        block: BLOCK,
        look_ahead: LOOK_AHEAD,
    };
    stream(&source, path_to_list, threads.max(1), &f)
}

struct Source<'r> {
    read: &'r ReadAt<'r>,
    len: usize,
    block: usize,
    look_ahead: usize,
}

impl Source<'_> {
    fn blocks(&self) -> usize {
        self.len.div_ceil(self.block).max(1)
    }

    fn part(&self, i: usize) -> Part<'_> {
        Part {
            read: self.read,
            len: self.len,
            from: i * self.block,
            to: ((i + 1) * self.block).min(self.len),
            first: i == 0,
        }
    }
}

/// What the threads share.
struct State<'k> {
    /// The next block to load.
    next: usize,
    /// Parsed, but a block before it is not. By number.
    parsed: BTreeMap<usize, Vec<Block<Loaded>>>,
    /// The next block to join.
    join: usize,
    joiner: Joiner<'k>,
    /// Blocks whose items are ready for `f`.
    ready: VecDeque<Items>,
    /// Blocks loaded or being loaded that are not dropped yet.
    waiting: usize,
    failed: Option<FileError>,
    /// Whether another thread panicked, so that waiting for it is no use.
    panicked: bool,
}

fn stream(
    source: &Source,
    keys: &[&str],
    threads: usize,
    f: &(impl Fn(Value<'_>) + Sync),
) -> Result<u64, FileError> {
    let state = Mutex::new(State {
        next: 0,
        parsed: BTreeMap::new(),
        join: 0,
        joiner: Joiner::new(keys),
        ready: VecDeque::new(),
        waiting: 0,
        failed: None,
        panicked: false,
    });
    let changed = Condvar::new();
    let count = AtomicU64::new(0);
    let threads = threads.min(source.blocks());
    let work = || {
        let _guard = PanicGuard(&state, &changed);
        count.fetch_add(run(source, threads, &state, &changed, f), Ordering::Relaxed);
    };
    thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(work);
        }
        work();
    });
    let state = state.into_inner().unwrap();
    if let Some(error) = state.failed {
        return Err(error);
    }
    if !state.joiner.found {
        return Err(FileError::NoList);
    }
    Ok(count.into_inner())
}

/// Wakes the other threads if this one panics, for example in `f`.
struct PanicGuard<'s, 'k>(&'s Mutex<State<'k>>, &'s Condvar);

impl Drop for PanicGuard<'_, '_> {
    fn drop(&mut self) {
        if thread::panicking() {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.panicked = true;
            self.1.notify_all();
        }
    }
}

/// One thread. Returns how many items it called `f` for.
fn run<'k>(
    source: &Source,
    threads: usize,
    shared: &Mutex<State<'k>>,
    changed: &Condvar,
    f: &impl Fn(Value<'_>),
) -> u64 {
    let lock = || -> MutexGuard<State<'k>> { shared.lock().unwrap_or_else(|e| e.into_inner()) };
    let mut count = 0;
    let mut state = lock();
    loop {
        if state.failed.is_some() || state.panicked {
            return count;
        }
        if let Some(items) = state.ready.pop_front() {
            drop(state);
            count += items.for_each(threads, f);
            drop(items);
            state = lock();
            state.waiting -= 1;
        } else if state.next < source.blocks() && state.waiting < threads * WAITING_PER_THREAD {
            let i = state.next;
            state.next += 1;
            state.waiting += 1;
            drop(state);
            let readings = source.part(i).parse(source.look_ahead);
            state = lock();
            let joined = readings.map_err(FileError::Io).and_then(|readings| {
                state.parsed.insert(i, readings);
                state.join_parsed(source)
            });
            if let Err(error) = joined {
                state.failed.get_or_insert(error);
            }
        } else if state.join == source.blocks() {
            return count;
        } else {
            state = changed.wait(state).unwrap_or_else(|e| e.into_inner());
            continue;
        }
        changed.notify_all();
    }
}

impl State<'_> {
    /// Joins the blocks that have none missing before them.
    fn join_parsed(&mut self, source: &Source) -> Result<(), FileError> {
        while let Some(readings) = self.parsed.remove(&self.join) {
            let part = source.part(self.join);
            self.join += 1;
            let is_last = self.join == source.blocks();
            let items = match self.joiner.next {
                // The block before ran past this one, or to the end.
                Some(start) if start >= part.to && !is_last => None,
                None => None,
                Some(start) => Some(self.join_one(readings, start, part, source.look_ahead)?),
            };
            match items {
                Some(items) if !items.is_empty() => self.ready.push_back(items),
                _ => self.waiting -= 1,
            }
        }
        Ok(())
    }

    fn join_one(
        &mut self,
        readings: Vec<Block<Loaded>>,
        start: usize,
        part: Part,
        look_ahead: usize,
    ) -> Result<Items, FileError> {
        let fitting = readings
            .into_iter()
            .find(|block| block.start == start && self.joiner.accepts(block));
        let block = match fitting {
            Some(block) => block,
            // Either the document is invalid, or the block could not tell how
            // it starts. Now that this is known, parsing it again gives the
            // error that a normal parser would, or the right block.
            None => {
                let context = self.joiner.context();
                let block = part
                    .parse_again(start, &context, look_ahead)
                    .map_err(FileError::Io)?
                    .map_err(FileError::Json)?;
                if !self.joiner.accepts(&block) {
                    return Err(FileError::Json(Error {
                        kind: ErrorKind::Unexpected,
                        offset: start,
                    }));
                }
                block
            }
        };
        Ok(self.joiner.add(block))
    }
}

/// What a container that is still open has to do with the list.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    /// Not a container: the level of the document's only value.
    Document,
    /// The object that this many keys lead to.
    OnPath(usize),
    List,
    /// An item of the list. The containers in it are `Other`.
    Item,
    Other,
}

/// Follows the containers that are open where one block ends and the next
/// starts, and finds the items of the list.
struct Joiner<'k> {
    keys: &'k [&'k str],
    open: Vec<(Kind, Role)>,
    /// Where the next block starts, or `None` after the end.
    next: Option<usize>,
    /// The text so far of the item that is open.
    item: String,
    /// Whether there was a list where the keys lead.
    found: bool,
}

impl<'k> Joiner<'k> {
    fn new(keys: &'k [&'k str]) -> Self {
        Joiner {
            keys,
            open: vec![(Kind::Array, Role::Document)],
            next: Some(0),
            item: String::new(),
            found: false,
        }
    }

    /// The kinds of the containers that are open, outermost first.
    fn context(&self) -> Vec<Kind> {
        self.open[1..].iter().map(|(kind, _)| *kind).collect()
    }

    /// Whether the document can go on with `block`.
    fn accepts(&self, block: &Block<Loaded>) -> bool {
        let partial = &block.partial;
        // The document level is never closed.
        let Some(left) = self.open.len().checked_sub(partial.closes.len()) else {
            return false;
        };
        let closing = self.open.iter().rev().map(|(kind, _)| *kind);
        let (around, role) = match left {
            0 => return false,
            left => self.open[left - 1],
        };
        let is_first = block.start == 0;
        let may_follow = match partial.middle {
            None => true,
            Some(_) if role == Role::Document => is_first,
            Some(middle) => middle == around,
        };
        may_follow
            && partial
                .closes
                .iter()
                .map(|close| close.0)
                .eq(closing.take(partial.closes.len()))
            && self.open.len() as isize - 1 + partial.rise <= MAX_DEPTH as isize
            // The document ends where the text does.
            && block.next.is_none() == (left + partial.opens.len() == 1)
    }

    /// `block` must be accepted.
    fn add(&mut self, block: Block<Loaded>) -> Items {
        let Block {
            start,
            partial,
            next,
            text: Loaded { base, text },
        } = block;
        let doc = Document {
            texts: Texts::PerBlock(vec![text]),
            tapes: vec![partial.tape],
            spans: Vec::new(),
        };
        let text = doc.text(0);
        let mut ranges = Vec::new();
        let mut crossing = None;

        // Up to each bracket that closes something from an earlier block, the
        // tape has children of what it closes.
        let mut at = 0;
        for close in partial.closes {
            let (_, role) = *self.open.last().expect("accepted");
            self.children(&doc, role, at..close.1, None, &mut ranges);
            if role == Role::Item {
                self.item.push_str(&text[start - base..=close.2]);
                crossing = Some(std::mem::take(&mut self.item));
            }
            self.open.pop();
            at = close.1;
        }
        let is_inside = |role: &(Kind, Role)| role.1 == Role::Item;
        let end = next.map_or(text.len(), |next| next - base);
        if self.open.iter().any(is_inside) {
            self.item.push_str(&text[start - base..end]);
        }
        // Then come children of what is still open, up to each container that
        // this block leaves open.
        for (kind, place) in partial.opens {
            let (_, around) = *self.open.last().expect("accepted");
            let role = self.children(&doc, around, at..place, Some(kind), &mut ranges);
            if role == Role::Item {
                // The tape has where it starts in place of where it ends.
                let from = doc.tapes[0].words[place] as usize;
                self.item.push_str(&text[from..end]);
            }
            self.open.push((kind, role));
            at = place + 1;
        }
        let (_, role) = *self.open.last().expect("accepted");
        self.children(&doc, role, at..doc.tapes[0].words.len(), None, &mut ranges);
        self.next = next;
        Items {
            doc,
            ranges,
            crossing,
        }
    }

    /// Looks for items among complete children of a container with this role.
    /// If a container of kind `then` follows them, returns the role of that.
    fn children(
        &mut self,
        doc: &Document,
        role: Role,
        range: Range<usize>,
        then: Option<Kind>,
        items: &mut Vec<Range<usize>>,
    ) -> Role {
        match role {
            Role::List => {
                if !range.is_empty() {
                    items.push(range);
                }
                Role::Item
            }
            Role::Item | Role::Other => Role::Other,
            Role::Document => {
                doc.walk(range, |value| self.value(value, 0, items));
                then.map_or(Role::Other, |kind| self.role(kind, 0))
            }
            Role::OnPath(depth) => {
                // Keys and values alternate. The last key may be that of the
                // container that follows.
                let mut key = None;
                doc.walk(range, |value| match (key.take(), value) {
                    (None, Value::String(text)) => key = Some(text == self.keys[depth]),
                    (Some(true), value) => self.value(value, depth + 1, items),
                    _ => {}
                });
                match (then, key) {
                    (Some(kind), Some(true)) => self.role(kind, depth + 1),
                    _ => Role::Other,
                }
            }
        }
    }

    /// The role of a container that the first `depth` keys lead to.
    fn role(&mut self, kind: Kind, depth: usize) -> Role {
        match kind {
            Kind::Array if depth == self.keys.len() => {
                self.found = true;
                Role::List
            }
            Kind::Object if depth < self.keys.len() => Role::OnPath(depth),
            _ => Role::Other,
        }
    }

    /// Looks for the list in a complete value that `depth` keys lead to.
    fn value(&mut self, value: Value, depth: usize, items: &mut Vec<Range<usize>>) {
        match value {
            Value::Array(array) if self.role(Kind::Array, depth) == Role::List => {
                items.push(array.range());
            }
            Value::Object(object) if depth < self.keys.len() => {
                for (key, value) in object.iter() {
                    if key == self.keys[depth] {
                        self.value(value, depth + 1, items);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The items that end in one block.
struct Items {
    doc: Document<'static>,
    /// Where complete items are on the tape.
    ranges: Vec<Range<usize>>,
    /// The text of the item that started in an earlier block.
    crossing: Option<String>,
}

impl Items {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.crossing.is_none()
    }

    fn for_each(&self, threads: usize, f: &impl Fn(Value<'_>)) -> u64 {
        let mut count = 0;
        if let Some(text) = &self.crossing {
            let parsed = if text.len() > BIG_ITEM {
                parse_with_threads(text, threads)
            } else {
                parse_sequential(text)
            };
            f(parsed.expect("its blocks were valid").root());
            count += 1;
        }
        for range in &self.ranges {
            self.doc.walk(range.clone(), |item| {
                f(item);
                count += 1;
            });
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn read_from(bytes: &[u8]) -> impl Fn(usize, &mut [u8]) -> io::Result<()> + Sync {
        |at, into| {
            into.copy_from_slice(&bytes[at..at + into.len()]);
            Ok(())
        }
    }

    fn found(
        text: &str,
        keys: &[&str],
        block: usize,
        threads: usize,
    ) -> Result<Vec<String>, String> {
        let read = read_from(text.as_bytes());
        let source = Source {
            read: &read,
            len: text.len(),
            block,
            look_ahead: 3,
        };
        let items = Mutex::new(Vec::new());
        let result = stream(&source, keys, threads, &|item| {
            items.lock().unwrap().push(format!("{item:?}"));
        });
        let items = items.into_inner().unwrap();
        match result {
            Ok(count) => {
                assert_eq!(count, items.len() as u64);
                Ok(items)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// The same, from the whole document at once.
    fn expected(text: &str, keys: &[&str]) -> Result<Vec<String>, String> {
        fn lists(value: Value, keys: &[&str], items: &mut Option<Vec<String>>) {
            match (value, keys) {
                (Value::Array(array), []) => items
                    .get_or_insert_default()
                    .extend(array.iter().map(|item| format!("{item:?}"))),
                (Value::Object(object), [key, rest @ ..]) => object
                    .iter()
                    .filter(|(k, _)| k == key)
                    .for_each(|(_, value)| lists(value, rest, items)),
                _ => {}
            }
        }
        let doc = parse_sequential(text).map_err(|e| e.to_string())?;
        let mut items = None;
        lists(doc.root(), keys, &mut items);
        items.ok_or_else(|| FileError::NoList.to_string())
    }

    fn check(text: &str, keys: &[&str], block: usize) {
        let expected = expected(text, keys);
        assert_eq!(
            found(text, keys, block, 1),
            expected,
            "{text:.200} at {keys:?} in blocks of {block}"
        );
    }

    const PATHS: &[&[&str]] = &[&[], &["a"], &["a", "b"], &["c"], &["x\"y"]];

    const DOCS: &[&str] = &[
        r#"[1,"two, \"2\"",[3,[4,5],{}],{"a":[6,7]},null,-8.25,"9",[],{"b":{"c":[1,2]}}]"#,
        r#"{"a":[{"id":1,"n":"x, y"},{"id":2,"l":[1,[2,{"z":[3]}],4]},3,"é€😀",[]],"c":[1,2,3]}"#,
        r#"{"z":{"a":[0]},"a":{"a":[1],"b":[[1,2],[3,[4,5]],{"b":[9]},6],"c":0},"c":{"a":1}}"#,
        r#"{"a":[1,2],"c":5,"a":[3,{"q":[4]}],"x\"y":[1,"\\",{"a":"]"}], "a" : [ ] }  "#,
        r#"{"a":{"b":1,"b":[1,{"a":{"b":[2]}}]},"c":[[[[1,2],3],4],5],"a":[]}"#,
        r#"[[[1,2],[3,4]],[[5,6],[7,8]],"a,b,c,d","1,2,3",{"k":"v,w"},",\",",[",",","]]"#,
        "[]",
        "{}",
        "5",
        "\"a, b\"",
        " [ 1 , 2 ] ",
    ];

    #[test]
    fn finds_the_same_items() {
        for doc in DOCS {
            for keys in PATHS {
                for block in 1..=doc.len() + 1 {
                    check(doc, keys, block);
                }
            }
        }
    }

    /// Cutting documents short and changing bytes gives the same errors.
    #[test]
    fn finds_the_same_errors() {
        for doc in DOCS {
            for at in 0..doc.len() {
                let mut texts = vec![doc.as_bytes()[..at].to_vec()];
                for byte in *b"\",:[]{}1a\\ \n" {
                    let mut changed = doc.as_bytes().to_vec();
                    changed[at] = byte;
                    texts.push(changed);
                    let mut longer = doc.as_bytes().to_vec();
                    longer.insert(at, byte);
                    texts.push(longer);
                }
                for text in texts {
                    let Ok(text) = String::from_utf8(text) else {
                        continue;
                    };
                    for block in [1, 2, 7, 16] {
                        check(&text, &["a"], block);
                        check(&text, &[], block);
                    }
                }
            }
        }
    }

    #[test]
    fn deep_nesting() {
        for depth in [MAX_DEPTH - 1, MAX_DEPTH, MAX_DEPTH + 1] {
            let text = format!("{}1,2{}", "[1,".repeat(depth), "]".repeat(depth));
            for block in [5, 100, 10_000] {
                check(&text, &[], block);
            }
        }
    }

    #[test]
    fn threads_find_the_same_items() {
        let item = r#"{"id":1,"text":"a, \"b\", c","list":[1.5,[2,{"x":null}]]},7,"#;
        let text = format!("{{\"m\":{{\"a\":1}},\"a\":[{}0]}}", item.repeat(500));
        let mut expected = expected(&text, &["a"]).unwrap();
        expected.sort();
        for block in [10, 100, 1000] {
            let mut found = found(&text, &["a"], block, 8).unwrap();
            found.sort();
            assert!(found == expected, "blocks of {block}");
        }
    }

    #[test]
    #[should_panic]
    fn a_panic_does_not_block_the_others() {
        let text = format!("[{}1]", "[1,2],".repeat(1000));
        let read = read_from(text.as_bytes());
        let source = Source {
            read: &read,
            len: text.len(),
            block: 50,
            look_ahead: 64,
        };
        let _ = stream(&source, &[], 4, &|item| {
            assert!(matches!(item, Value::Array(_)), "the last item");
        });
    }
}
