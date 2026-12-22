//! Parses one block into a [`Partial`]. Iterative, so nesting uses no stack.

use crate::index::Index;
use crate::number;
use crate::tape::{self, Tape};
use crate::{Error, ErrorKind, Kind, MAX_DEPTH};

/// What a block says about the tree: `tail } tail ] middle [ head { head`.
pub struct Partial {
    pub tape: Tape,
    /// Containers closed here but opened earlier, innermost first, and where
    /// their children end on the tape, and the bracket in the text.
    pub closes: Vec<(Kind, usize, usize)>,
    /// The container around `middle`, if the block has a child of it to tell.
    pub middle: Option<Kind>,
    /// Containers opened here but closed later, outermost first, and their
    /// place on the tape. Until the end is known, the word there is where they
    /// start in the text.
    pub opens: Vec<(Kind, usize)>,
    /// Deepest nesting reached, relative to the start of the block.
    pub rise: isize,
}

/// Parses from `start`, which must be 0 or just after a comma, up to the first
/// comma outside any string at or after `soft_end`.
///
/// Returns where the next block starts, or `None` at the end of the document.
pub fn parse(text: &str, start: usize, soft_end: usize) -> Result<(Partial, Option<usize>), Error> {
    let first: &[Kind] = &[];
    parse_within(text, start, soft_end, (start == 0).then_some(first))
}

/// Like `parse`. `around` is the containers that are open at the start, if
/// they are known: then errors are the same as in one parse from start to end.
pub fn parse_within(
    text: &str,
    start: usize,
    soft_end: usize,
    around: Option<&[Kind]>,
) -> Result<(Partial, Option<usize>), Error> {
    // How many of the containers around are still open, if they are known.
    let mut left = around.map(<[Kind]>::len);
    let innermost = |left: Option<usize>| match (around, left) {
        // The document level holds one value, like an array of length 1.
        (Some(around), Some(left)) => Some(left.checked_sub(1).map_or(Kind::Array, |i| around[i])),
        _ => None,
    };
    let mut next = None;
    let bytes = text.as_bytes();
    let mut lexer = Lexer {
        text,
        bytes,
        pos: start,
        index: Index::new(bytes, start),
    };
    let mut tape = Tape::default();
    // A guess: as many bytes as the text. Unused pages are never touched.
    tape.words.reserve(soft_end.saturating_sub(start) / 8 + 16);
    let mut closes = Vec::new();
    let mut opens: Vec<(Kind, usize)> = Vec::new();
    let mut middle = innermost(left);
    // The innermost container: that of `opens`, or else `middle`.
    let mut current = middle;
    let mut rise = 0;

    // Each turn reads one item, then the closers and the comma after it.
    'items: loop {
        let mut byte = lexer.token()?;
        // The first item tells what the container is: only object members
        // have a colon after a leading string.
        let mut done = false;
        match current {
            Some(Kind::Array) => {}
            Some(Kind::Object) => {
                if byte != b'"' {
                    return Err(lexer.error(ErrorKind::Unexpected));
                }
                lexer.string(&mut tape)?;
                if lexer.token()? != b':' {
                    return Err(lexer.error(ErrorKind::Unexpected));
                }
                byte = lexer.token()?;
            }
            None => {
                middle = Some(Kind::Array);
                if byte == b'"' {
                    lexer.string(&mut tape)?;
                    match lexer.try_token() {
                        Some(b':') => {
                            middle = Some(Kind::Object);
                            byte = lexer.token()?;
                        }
                        Some(_) => {
                            lexer.index.back();
                            done = true;
                        }
                        None => done = true,
                    }
                }
                current = middle;
            }
        }

        match byte {
            _ if done => {}
            b'"' => lexer.string(&mut tape)?,
            b'-' | b'0'..=b'9' => lexer.number(&mut tape)?,
            b'[' | b'{' => {
                if opens.len() + left.unwrap_or(0) >= MAX_DEPTH {
                    return Err(lexer.error(ErrorKind::TooDeep));
                }
                let kind = if byte == b'[' {
                    Kind::Array
                } else {
                    Kind::Object
                };
                opens.push((kind, tape.words.len()));
                // Replaced once the end is known.
                tape.words.push(lexer.pos as u64);
                current = Some(kind);
                rise = rise.max(opens.len() as isize - closes.len() as isize);
                let empty = matches!(lexer.token()?, b']' | b'}');
                lexer.index.back();
                if !empty {
                    continue 'items;
                }
            }
            b't' => lexer.literal("true", tape::TRUE, &mut tape)?,
            b'f' => lexer.literal("false", tape::FALSE, &mut tape)?,
            b'n' => lexer.literal("null", tape::NULL, &mut tape)?,
            _ => return Err(lexer.error(ErrorKind::Unexpected)),
        }

        loop {
            let Some(byte) = lexer.try_token() else {
                break 'items;
            };
            if left == Some(0) && opens.is_empty() {
                return Err(lexer.error(ErrorKind::Trailing));
            }
            let kind = match byte {
                b',' => {
                    if lexer.pos >= soft_end {
                        next = Some(lexer.pos + 1);
                        break 'items;
                    }
                    continue 'items;
                }
                b']' => Kind::Array,
                b'}' => Kind::Object,
                _ => return Err(lexer.error(ErrorKind::Unexpected)),
            };
            if current.is_some_and(|current| current != kind) {
                return Err(lexer.error(ErrorKind::Mismatch));
            }
            let end = tape.words.len();
            if let Some((_, open)) = opens.pop() {
                let word = tape::container(kind, 0, end);
                tape.words[open] = word.ok_or_else(|| lexer.error(ErrorKind::TooBig))?;
                current = opens.last().map_or(middle, |(kind, _)| Some(*kind));
            } else {
                closes.push((kind, end, lexer.pos));
                left = left.map(|left| left - 1);
                // Nothing can follow the end of the document.
                middle = innermost(left).filter(|_| left != Some(0));
                current = middle;
            }
        }
    }

    if next.is_none() && left.is_some_and(|left| left + opens.len() > 0) {
        return Err(lexer.error(ErrorKind::Eof));
    }
    Ok((
        Partial {
            tape,
            closes,
            middle,
            opens,
            rise,
        },
        next,
    ))
}

/// Above any value of 4 digits, also after shifting it.
const NOT_HEX: u32 = 1 << 16;

/// The value of each hexadecimal digit.
static HEX: [u32; 256] = {
    let mut table = [NOT_HEX; 256];
    let mut value = 0;
    while value < 16 {
        table[b"0123456789abcdef"[value] as usize] = value as u32;
        table[b"0123456789ABCDEF"[value] as usize] = value as u32;
        value += 1;
    }
    table
};

struct Lexer<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    index: Index<'a>,
}

impl<'a> Lexer<'a> {
    #[cold]
    fn error(&self, kind: ErrorKind) -> Error {
        Error {
            kind,
            offset: self.pos,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Moves to the next token and returns its first byte.
    #[inline]
    fn try_token(&mut self) -> Option<u8> {
        self.pos = self.index.next().unwrap_or(self.bytes.len());
        self.peek()
    }

    #[inline]
    fn token(&mut self) -> Result<u8, Error> {
        self.try_token().ok_or_else(|| self.error(ErrorKind::Eof))
    }

    /// Checks that a number or literal ends at `pos`. The index has no entry
    /// for what is stuck to it.
    #[inline]
    fn end_scalar(&self) -> Result<(), Error> {
        match self.peek() {
            None | Some(b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t') => Ok(()),
            Some(_) => Err(self.error(ErrorKind::Unexpected)),
        }
    }

    #[inline]
    fn literal(&mut self, word: &str, tag: u64, tape: &mut Tape) -> Result<(), Error> {
        if !self.bytes[self.pos..].starts_with(word.as_bytes()) {
            return Err(self.error(ErrorKind::Unexpected));
        }
        self.pos += word.len();
        tape.words.push(tag);
        self.end_scalar()
    }

    /// Reads a string; its opening quote must be the current token.
    #[inline]
    fn string(&mut self, tape: &mut Tape) -> Result<(), Error> {
        let start = self.pos + 1;
        if self.try_token() == Some(b'"') {
            tape.plain(start, self.pos - start);
            return Ok(());
        }
        // `pos` is on an escape, a control character or the end.
        self.escaped_string(start, tape)
    }

    /// The index has every escape, so this goes from one to the next, and
    /// copies what is in between.
    fn escaped_string(&mut self, start: usize, tape: &mut Tape) -> Result<(), Error> {
        let offset = tape.unescaped.len();
        let mut from = start;
        loop {
            if from < self.pos {
                tape.unescaped.push_str(&self.text[from..self.pos]);
            }
            match self.peek() {
                Some(b'"') => {
                    tape.unescaped_from(offset);
                    return Ok(());
                }
                Some(b'\\') => {
                    self.pos += 1;
                    tape.unescaped.push(self.escape()?);
                }
                Some(_) => return Err(self.error(ErrorKind::ControlCharacter)),
                None => return Err(self.error(ErrorKind::Eof)),
            }
            from = self.pos;
            self.try_token();
        }
    }

    fn escape(&mut self) -> Result<char, Error> {
        let Some(byte) = self.peek() else {
            return Err(self.error(ErrorKind::Eof));
        };
        let plain = match byte {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                self.pos += 1;
                return self.unicode_escape();
            }
            _ => return Err(self.error(ErrorKind::BadEscape)),
        };
        self.pos += 1;
        Ok(plain)
    }

    fn unicode_escape(&mut self) -> Result<char, Error> {
        let mut code = self.hex4()?;
        if (0xD800..0xDC00).contains(&code) {
            if !self.bytes[self.pos..].starts_with(b"\\u") {
                return Err(self.error(ErrorKind::BadEscape));
            }
            // The index has this one too.
            self.index.next();
            self.pos += 2;
            let low = self.hex4()?;
            if !(0xDC00..0xE000).contains(&low) {
                return Err(self.error(ErrorKind::BadEscape));
            }
            code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
        }
        char::from_u32(code).ok_or_else(|| self.error(ErrorKind::BadEscape))
    }

    #[inline]
    fn hex4(&mut self) -> Result<u32, Error> {
        if let Some(digits) = self.bytes[self.pos..].first_chunk::<4>() {
            let [a, b, c, d] = digits.map(|digit| HEX[digit as usize]);
            let code = a << 12 | b << 8 | c << 4 | d;
            if code < NOT_HEX {
                self.pos += 4;
                return Ok(code);
            }
        }
        while self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
            self.pos += 1;
        }
        Err(self.error(ErrorKind::BadEscape))
    }

    /// Reads digits into `mantissa` (which may wrap) and returns their count.
    #[inline]
    fn digits(&mut self, mantissa: &mut u64) -> Result<usize, Error> {
        let start = self.pos;
        while let Some(value) = self.bytes[self.pos..]
            .first_chunk()
            .and_then(number::eight_digits)
        {
            *mantissa = mantissa.wrapping_mul(100_000_000).wrapping_add(value);
            self.pos += 8;
        }
        // Finding the length without a loop is slower: lengths are usually
        // alike, so the branches are predicted well.
        while let Some(b @ b'0'..=b'9') = self.peek() {
            *mantissa = mantissa.wrapping_mul(10).wrapping_add((b - b'0') as u64);
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.error(ErrorKind::BadNumber));
        }
        Ok(self.pos - start)
    }

    #[inline]
    fn number(&mut self, tape: &mut Tape) -> Result<(), Error> {
        self.number_body(tape)?;
        self.end_scalar()
    }

    #[inline]
    fn number_body(&mut self, tape: &mut Tape) -> Result<(), Error> {
        let start = self.pos;
        let negative = self.peek() == Some(b'-');
        self.pos += negative as usize;
        let leading_zero = self.peek() == Some(b'0');
        let mut mantissa = 0;
        let int_digits = self.digits(&mut mantissa)?;
        if leading_zero && int_digits > 1 {
            return Err(self.error(ErrorKind::BadNumber));
        }

        let mut fraction_digits = 0;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            fraction_digits = self.digits(&mut mantissa)?;
        }
        let has_exponent = matches!(self.peek(), Some(b'e' | b'E'));
        if has_exponent {
            self.pos += 1;
            self.pos += matches!(self.peek(), Some(b'+' | b'-')) as usize;
            self.digits(&mut 0)?;
        }

        let end = self.pos;
        if fraction_digits == 0 && !has_exponent {
            // 19 digits always fit in a u64; "-0" must stay a float.
            let magnitude = if int_digits <= 19 {
                Some(mantissa)
            } else {
                self.text[start..end].parse().ok()
            };
            match magnitude {
                Some(m) if !negative => {
                    match i64::try_from(m) {
                        Ok(n) => tape.int(n),
                        Err(_) => tape.uint(m),
                    }
                    return Ok(());
                }
                Some(m) if m != 0 && m <= i64::MIN.unsigned_abs() => {
                    tape.int((m as i64).wrapping_neg());
                    return Ok(());
                }
                _ => {}
            }
        } else if !has_exponent && int_digits + fraction_digits <= 19 {
            // The mantissa did not wrap, and there are at most 19 places.
            tape.decimal(negative, mantissa, fraction_digits);
            return Ok(());
        }
        match self.text[start..end].parse::<f64>() {
            Ok(value) if value.is_finite() => {
                tape.float(value);
                Ok(())
            }
            _ => Err(self.error(ErrorKind::BadNumber)),
        }
    }
}
