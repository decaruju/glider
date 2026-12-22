//! Finds places to cut the document: just after a comma outside any string.

/// What supposing that a range starts inside a string, or not, leads to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cut {
    At(usize),
    /// There is no comma to cut at.
    Nowhere,
    /// The supposition is wrong, or the document is invalid.
    Impossible,
}

/// The first cut in `bytes[from..to]`, supposing that `from` is inside a
/// string, or that it is not.
///
/// Gives up at the first byte that cannot be outside a string. A wrong
/// supposition swaps the inside and outside of strings, so on ordinary text
/// this rules it out within a few bytes.
pub fn find_cut(bytes: &[u8], from: usize, to: usize, in_string: bool) -> Cut {
    let mut at = from;
    let mut in_string = in_string;
    loop {
        if in_string {
            match closing_quote(bytes, at, to) {
                Some(quote) => at = quote + 1,
                None => return Cut::Nowhere,
            }
        }
        loop {
            if at >= to {
                return Cut::Nowhere;
            }
            at += 1;
            match bytes[at - 1] {
                b',' => return Cut::At(at),
                b'"' => break,
                b' ' | b'\t' | b'\r' | b'\n' | b':' | b'[' | b']' | b'{' | b'}' => {}
                b'0'..=b'9' | b'+' | b'-' | b'.' | b'E' => {}
                // The letters of true, false and null, and the exponent.
                b'a' | b'e' | b'f' | b'l' | b'n' | b'r' | b's' | b't' | b'u' => {}
                _ => return Cut::Impossible,
            }
        }
        in_string = true;
    }
}

fn closing_quote(bytes: &[u8], mut at: usize, to: usize) -> Option<usize> {
    loop {
        // No early exit inside a chunk, so that this vectorizes.
        while let Some(chunk) = bytes[at..to].first_chunk::<64>() {
            if chunk.iter().fold(false, |found, &b| found | (b == b'"')) {
                break;
            }
            at += 64;
        }
        at += bytes[at..to].iter().position(|&b| b == b'"')?;
        let slashes = bytes[..at]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        if slashes % 2 == 0 {
            return Some(at);
        }
        at += 1;
    }
}
