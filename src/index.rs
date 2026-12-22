//! Finds the bytes that matter, 64 at a time, with one bit per byte.

const CHUNK: usize = 64;
/// How much to index at once. Small enough to stay in the fastest cache.
const BATCH: usize = 64 * CHUNK;

/// Which bytes of a chunk belong to each class, lowest bit first.
#[derive(Debug, PartialEq)]
struct Masks {
    quote: u64,
    backslash: u64,
    /// Any of `,:[]{}`.
    operator: u64,
    space: u64,
    /// Below 0x20.
    control: u64,
}

/// The parts that depend on the processor. Having a value of a type that
/// implements this proves that the processor can run it.
trait Cpu: Copy {
    fn classify(self, chunk: &[u8; CHUNK]) -> Masks;
    /// Bit `i` of the result is the parity of bits `0..=i`.
    fn prefix_xor(self, bits: u64) -> u64;

    /// Writes the places of the bits, plus `offset`, and returns how many
    /// there are. What it writes after them does not matter.
    ///
    /// Does the same work however many there are, as branches that depend on
    /// that are hard to predict.
    #[inline(always)]
    fn list(self, bits: u64, offset: u16, room: &mut [u16; SPARE]) -> usize {
        let ends = running_counts(bits);
        for (i, byte) in bits.to_le_bytes().into_iter().enumerate() {
            // At most 56; the mask spares a check.
            let start = (ends << 8 >> (8 * i)) as usize & 63;
            let slots = room[start..].first_chunk_mut::<8>().expect("in range");
            // Extras are overwritten by the next byte.
            *slots = PLACES[byte as usize].map(|place| offset + 8 * i as u16 + place);
        }
        (ends >> 56) as usize
    }
}

/// Works anywhere.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[derive(Clone, Copy)]
struct Plain;

impl Cpu for Plain {
    #[inline(always)]
    fn classify(self, chunk: &[u8; CHUNK]) -> Masks {
        classify_plain(chunk)
    }

    #[inline(always)]
    fn prefix_xor(self, bits: u64) -> u64 {
        prefix_xor_plain(bits)
    }
}

/// What every processor of this architecture can run.
#[cfg(not(target_arch = "aarch64"))]
const BASELINE: Plain = Plain;
#[cfg(target_arch = "aarch64")]
const BASELINE: Neon = Neon;

// A byte is in a class if the entries for its two halves share a bit: 1, 2 and
// 4 are operators, 8 and 16 are spaces.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const LOW: [u8; 16] = [16, 0, 0, 0, 0, 0, 0, 0, 0, 8, 12, 1, 2, 9, 0, 0];
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const HIGH: [u8; 16] = [8, 0, 18, 4, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
fn classify_plain(chunk: &[u8; CHUNK]) -> Masks {
    let mask = |test: fn(u8) -> bool| {
        chunk
            .iter()
            .rev()
            .fold(0, |mask, &b| mask << 1 | test(b) as u64)
    };
    Masks {
        quote: mask(|b| b == b'"'),
        backslash: mask(|b| b == b'\\'),
        operator: mask(|b| matches!(b, b',' | b':' | b'[' | b']' | b'{' | b'}')),
        space: mask(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')),
        control: mask(|b| b < 0x20),
    }
}

#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
struct Neon;

#[cfg(target_arch = "aarch64")]
impl Cpu for Neon {
    #[inline(always)]
    fn classify(self, chunk: &[u8; CHUNK]) -> Masks {
        classify_neon(chunk)
    }

    #[inline(always)]
    fn prefix_xor(self, bits: u64) -> u64 {
        #[cfg(target_feature = "aes")]
        // SAFETY: the target has the feature. A product without carries with
        // all ones is the sum, without carries, of every shift.
        return unsafe { std::arch::aarch64::vmull_p64(bits, !0) as u64 };
        #[cfg(not(target_feature = "aes"))]
        prefix_xor_plain(bits)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn classify_neon(chunk: &[u8; CHUNK]) -> Masks {
    use std::arch::aarch64::*;

    /// Shifts each byte of `$from` right by `$n`, and keeps the top `$n` bits
    /// of `$into`. The compiler replaces the intrinsic for this, `vsriq_n_u8`,
    /// with several instructions that are slower together.
    macro_rules! shift_in {
        ($into:expr, $from:expr, $n:literal) => {{
            let mut into: uint8x16_t = $into;
            std::arch::asm!(
                concat!("sri {0:v}.16b, {1:v}.16b, #", $n),
                inout(vreg) into,
                in(vreg) $from,
                options(pure, nomem, nostack, preserves_flags),
            );
            into
        }};
    }
    // SAFETY: every aarch64 target that has `std` has NEON, and each load
    // reads as many bytes as the array has.
    unsafe {
        let (low, high) = (vld1q_u8(LOW.as_ptr()), vld1q_u8(HIGH.as_ptr()));
        // Deals the bytes out to four vectors in turn: 0, 4, 8... and so on.
        let uint8x16x4_t(a, b, c, d) = vld4q_u8(chunk.as_ptr());
        let parts = [a, b, c, d];
        // Packs vectors of 0x00 or 0xFF bytes into one bit per byte. Each
        // shift makes room at the top for the bits of the vector after it, so
        // each byte ends up with the bits of 4 neighbours, twice.
        let pack = |[a, b, c, d]: [uint8x16_t; 4]| {
            let (ab, cd) = (shift_in!(b, a, 1), shift_in!(d, c, 1));
            let abcd = shift_in!(cd, ab, 2);
            let twice = shift_in!(abcd, abcd, 4);
            let packed = vshrn_n_u16::<4>(vreinterpretq_u16_u8(twice));
            vget_lane_u64::<0>(vreinterpret_u64_u8(packed))
        };
        let classes = parts.map(|v| {
            vandq_u8(
                vqtbl1q_u8(low, vandq_u8(v, vdupq_n_u8(0x0F))),
                vqtbl1q_u8(high, vshrq_n_u8::<4>(v)),
            )
        });
        Masks {
            quote: pack(parts.map(|v| vceqq_u8(v, vdupq_n_u8(b'"')))),
            backslash: pack(parts.map(|v| vceqq_u8(v, vdupq_n_u8(b'\\')))),
            operator: pack(classes.map(|v| vtstq_u8(v, vdupq_n_u8(0b00111)))),
            space: pack(classes.map(|v| vtstq_u8(v, vdupq_n_u8(0b11000)))),
            control: pack(parts.map(|v| vcltq_u8(v, vdupq_n_u8(0x20)))),
        }
    }
}

/// Most x86 processors since 2013. `detect` is the only way to get one.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct Avx2(());

#[cfg(target_arch = "x86_64")]
impl Avx2 {
    /// The standard library remembers the answer, so asking again is cheap.
    #[inline]
    fn detect() -> Option<Self> {
        // Must cover all that the functions with `target_feature` enable.
        (is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("pclmulqdq")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("popcnt"))
        .then_some(Avx2(()))
    }
}

#[cfg(target_arch = "x86_64")]
impl Cpu for Avx2 {
    #[inline(always)]
    fn classify(self, chunk: &[u8; CHUNK]) -> Masks {
        // SAFETY: `detect` found AVX2.
        unsafe { classify_avx2(chunk) }
    }

    #[inline(always)]
    fn prefix_xor(self, bits: u64) -> u64 {
        // SAFETY: `detect` found PCLMULQDQ.
        unsafe { prefix_xor_clmul(bits) }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
fn classify_avx2(chunk: &[u8; CHUNK]) -> Masks {
    use std::arch::x86_64::*;

    let (halves, _) = chunk.as_chunks::<32>();
    // SAFETY: each load reads as many bytes as the array has.
    let (low, high, a, b) = unsafe {
        (
            _mm256_broadcastsi128_si256(_mm_loadu_si128(LOW.as_ptr().cast())),
            _mm256_broadcastsi128_si256(_mm_loadu_si128(HIGH.as_ptr().cast())),
            _mm256_loadu_si256(halves[0].as_ptr().cast()),
            _mm256_loadu_si256(halves[1].as_ptr().cast()),
        )
    };
    // Packs vectors of 0x00 or 0xFF bytes into one bit per byte.
    let pack = |a, b| {
        let (a, b) = (_mm256_movemask_epi8(a), _mm256_movemask_epi8(b));
        a as u32 as u64 | (b as u32 as u64) << 32
    };
    let equal = |byte: u8| {
        let byte = _mm256_set1_epi8(byte as i8);
        pack(_mm256_cmpeq_epi8(a, byte), _mm256_cmpeq_epi8(b, byte))
    };
    let nibble = _mm256_set1_epi8(0x0F);
    let classes = |v| {
        // There is no shift of single bytes. The mask drops what the wider one
        // brings in from the byte next to it.
        let top = _mm256_and_si256(_mm256_srli_epi16::<4>(v), nibble);
        _mm256_and_si256(
            _mm256_shuffle_epi8(low, _mm256_and_si256(v, nibble)),
            _mm256_shuffle_epi8(high, top),
        )
    };
    let (class_a, class_b) = (classes(a), classes(b));
    let any = |bits: i8| {
        let (bits, zero) = (_mm256_set1_epi8(bits), _mm256_setzero_si256());
        !pack(
            _mm256_cmpeq_epi8(_mm256_and_si256(class_a, bits), zero),
            _mm256_cmpeq_epi8(_mm256_and_si256(class_b, bits), zero),
        )
    };
    // Comparisons are signed, so this checks which bytes a minimum keeps.
    let last = _mm256_set1_epi8(0x1F);
    Masks {
        quote: equal(b'"'),
        backslash: equal(b'\\'),
        operator: any(0b00111),
        space: any(0b11000),
        control: pack(
            _mm256_cmpeq_epi8(_mm256_min_epu8(a, last), a),
            _mm256_cmpeq_epi8(_mm256_min_epu8(b, last), b),
        ),
    }
}

/// A product without carries with all ones is the sum, without carries, of
/// every shift.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "pclmulqdq")]
fn prefix_xor_clmul(bits: u64) -> u64 {
    use std::arch::x86_64::*;

    let bits = _mm_set_epi64x(0, bits as i64);
    _mm_cvtsi128_si64(_mm_clmulepi64_si128::<0>(bits, _mm_set1_epi8(-1))) as u64
}

/// Servers from Intel since 2021 and AMD since 2022. `detect` is the only way
/// to get one.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct Avx512(());

#[cfg(target_arch = "x86_64")]
impl Avx512 {
    #[inline]
    fn detect() -> Option<Self> {
        // Must cover all that the functions with `target_feature` enable.
        (is_x86_feature_detected!("avx512bw")
            && is_x86_feature_detected!("avx512vbmi2")
            && is_x86_feature_detected!("pclmulqdq")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("popcnt"))
        .then_some(Avx512(()))
    }
}

#[cfg(target_arch = "x86_64")]
impl Cpu for Avx512 {
    #[inline(always)]
    fn classify(self, chunk: &[u8; CHUNK]) -> Masks {
        // SAFETY: `detect` found AVX-512BW.
        unsafe { classify_avx512(chunk) }
    }

    #[inline(always)]
    fn prefix_xor(self, bits: u64) -> u64 {
        // SAFETY: `detect` found PCLMULQDQ.
        unsafe { prefix_xor_clmul(bits) }
    }

    #[inline(always)]
    fn list(self, bits: u64, offset: u16, room: &mut [u16; SPARE]) -> usize {
        // SAFETY: `detect` found AVX-512BW and VBMI2.
        unsafe { list_avx512(bits, offset, room) };
        bits.count_ones() as usize
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512bw")]
fn classify_avx512(chunk: &[u8; CHUNK]) -> Masks {
    use std::arch::x86_64::*;

    // SAFETY: each load reads as many bytes as the array has.
    let (low, high, bytes) = unsafe {
        (
            _mm512_broadcast_i32x4(_mm_loadu_si128(LOW.as_ptr().cast())),
            _mm512_broadcast_i32x4(_mm_loadu_si128(HIGH.as_ptr().cast())),
            _mm512_loadu_si512(chunk.as_ptr().cast()),
        )
    };
    let nibble = _mm512_set1_epi8(0x0F);
    // See `classify_avx2`.
    let top = _mm512_and_si512(_mm512_srli_epi16::<4>(bytes), nibble);
    let classes = _mm512_and_si512(
        _mm512_shuffle_epi8(low, _mm512_and_si512(bytes, nibble)),
        _mm512_shuffle_epi8(high, top),
    );
    Masks {
        quote: _mm512_cmpeq_epi8_mask(bytes, _mm512_set1_epi8(b'"' as i8)),
        backslash: _mm512_cmpeq_epi8_mask(bytes, _mm512_set1_epi8(b'\\' as i8)),
        operator: _mm512_test_epi8_mask(classes, _mm512_set1_epi8(0b00111)),
        space: _mm512_test_epi8_mask(classes, _mm512_set1_epi8(0b11000)),
        control: _mm512_cmplt_epu8_mask(bytes, _mm512_set1_epi8(0x20)),
    }
}

/// Moves the numbers whose bit is set to the front of 0, 1, 2... 63.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512bw,avx512vbmi2")]
fn list_avx512(bits: u64, offset: u16, room: &mut [u16; SPARE]) {
    use std::arch::x86_64::*;

    const ALL: [u8; CHUNK] = {
        let mut all = [0; CHUNK];
        let mut i = 0;
        while i < CHUNK {
            all[i] = i as u8;
            i += 1;
        }
        all
    };
    let offset = _mm512_set1_epi16(offset as i16);
    let (halves, _) = room.as_chunks_mut::<32>();
    // SAFETY: the load reads as many bytes as the array has, and each store
    // writes as many as a half has.
    unsafe {
        let all = _mm512_loadu_si512(ALL.as_ptr().cast());
        let places = _mm512_maskz_compress_epi8(bits, all);
        let first = _mm512_cvtepu8_epi16(_mm512_castsi512_si256(places));
        let second = _mm512_cvtepu8_epi16(_mm512_extracti64x4_epi64::<1>(places));
        _mm512_storeu_si512(
            halves[0].as_mut_ptr().cast(),
            _mm512_add_epi16(first, offset),
        );
        _mm512_storeu_si512(
            halves[1].as_mut_ptr().cast(),
            _mm512_add_epi16(second, offset),
        );
    }
}

/// The chunk at `at`, filled up with spaces if `bytes` ends within it.
#[inline]
fn chunk_at(bytes: &[u8], at: usize) -> [u8; CHUNK] {
    let rest = &bytes[at..];
    match rest.first_chunk() {
        Some(chunk) => *chunk,
        None => {
            let mut chunk = [b' '; CHUNK];
            chunk[..rest.len()].copy_from_slice(rest);
            chunk
        }
    }
}

/// Splits backslashes into those that escape and those that are escaped.
#[derive(Default)]
struct Escapes {
    /// 1 if the first byte of the next chunk is escaped.
    carry: u64,
}

impl Escapes {
    /// Returns the backslashes that escape something, and the escaped bytes.
    #[inline]
    fn next(&mut self, backslash: u64) -> (u64, u64) {
        if backslash == 0 {
            return (0, std::mem::take(&mut self.carry));
        }
        // The subtraction runs through each series of backslashes, and leaves
        // every other bit of it set. From simdjson.
        const ODD: u64 = 0xAAAA_AAAA_AAAA_AAAA;
        let starts = backslash & !self.carry;
        let series = ((starts << 1) | ODD).wrapping_sub(starts) ^ ODD;
        let escaped = series ^ (backslash | self.carry);
        let escaping = series & backslash;
        self.carry = escaping >> 63;
        (escaping, escaped)
    }
}

#[cfg_attr(all(target_arch = "aarch64", target_feature = "aes"), allow(dead_code))]
#[inline]
fn prefix_xor_plain(mut bits: u64) -> u64 {
    for shift in [1, 2, 4, 8, 16, 32] {
        bits ^= bits << shift;
    }
    bits
}

/// Whether `bytes[from..to]` holds an odd number of unescaped quotes.
pub fn odd_quotes(bytes: &[u8], from: usize, to: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(cpu) = Avx512::detect() {
        #[target_feature(enable = "avx512bw,avx512vbmi2,pclmulqdq,bmi1,popcnt")]
        fn with_avx512(cpu: Avx512, bytes: &[u8], from: usize, to: usize) -> bool {
            odd_quotes_with(cpu, bytes, from, to)
        }
        // SAFETY: `detect` found all of these.
        return unsafe { with_avx512(cpu, bytes, from, to) };
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(cpu) = Avx2::detect() {
        #[target_feature(enable = "avx2,pclmulqdq,bmi1,popcnt")]
        fn with_avx2(cpu: Avx2, bytes: &[u8], from: usize, to: usize) -> bool {
            odd_quotes_with(cpu, bytes, from, to)
        }
        // SAFETY: `detect` found all of these.
        return unsafe { with_avx2(cpu, bytes, from, to) };
    }
    odd_quotes_with(BASELINE, bytes, from, to)
}

/// Always inlined, so that it is compiled for the processor of its caller.
#[inline(always)]
fn odd_quotes_with(cpu: impl Cpu, bytes: &[u8], from: usize, to: usize) -> bool {
    let slashes = bytes[..from]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    let mut escapes = Escapes {
        carry: slashes as u64 % 2,
    };
    let mut quotes = 0;
    for at in (from..to).step_by(CHUNK) {
        let masks = cpu.classify(&chunk_at(&bytes[..to], at));
        let (_, escaped) = escapes.next(masks.backslash);
        quotes ^= masks.quote & !escaped;
    }
    quotes.count_ones() % 2 == 1
}

/// Walks over the bytes where something starts or ends:
///
/// - operators outside strings;
/// - the first byte of numbers, literals and anything invalid;
/// - both quotes of a string;
/// - in between, backslashes that escape and control characters, so that the
///   entry after an opening quote closes it if the string is plain.
pub struct Index<'a> {
    bytes: &'a [u8],
    /// Where the batch in `found` starts, and where the next one will.
    base: usize,
    next_base: usize,
    /// Offsets from `base`. The extra room is for writes past the last one.
    found: Box<[u16; BATCH + SPARE]>,
    at: usize,
    len: usize,
    escapes: Escapes,
    /// All ones if the next chunk starts inside a string.
    in_string: u64,
    /// 1 if the last byte was part of a number, literal or anything invalid.
    in_scalar: u64,
}

impl<'a> Index<'a> {
    /// `start` must be outside any string.
    pub fn new(bytes: &'a [u8], start: usize) -> Self {
        Index {
            bytes,
            base: start,
            next_base: start,
            found: Box::new([0; BATCH + SPARE]),
            at: 0,
            len: 0,
            escapes: Escapes::default(),
            in_string: 0,
            in_scalar: 0,
        }
    }

    #[inline]
    pub fn next(&mut self) -> Option<usize> {
        if self.at == self.len && !self.refill() {
            return None;
        }
        let found = self.base + self.found[self.at] as usize;
        self.at += 1;
        Some(found)
    }

    /// Makes `next` return the same position again. Only once per `next`.
    #[inline]
    pub fn back(&mut self) {
        self.at -= 1;
    }

    #[inline(never)]
    fn refill(&mut self) -> bool {
        #[cfg(target_arch = "x86_64")]
        if let Some(cpu) = Avx512::detect() {
            #[target_feature(enable = "avx512bw,avx512vbmi2,pclmulqdq,bmi1,popcnt")]
            fn with_avx512(index: &mut Index, cpu: Avx512) -> bool {
                index.refill_with(cpu)
            }
            // SAFETY: `detect` found all of these.
            return unsafe { with_avx512(self, cpu) };
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(cpu) = Avx2::detect() {
            #[target_feature(enable = "avx2,pclmulqdq,bmi1,popcnt")]
            fn with_avx2(index: &mut Index, cpu: Avx2) -> bool {
                index.refill_with(cpu)
            }
            // SAFETY: `detect` found all of these.
            return unsafe { with_avx2(self, cpu) };
        }
        self.refill_with(BASELINE)
    }

    /// Always inlined, so that it is compiled for the processor of its caller.
    #[inline(always)]
    fn refill_with(&mut self, cpu: impl Cpu) -> bool {
        self.at = 0;
        self.len = 0;
        while self.len == 0 && self.next_base < self.bytes.len() {
            self.base = self.next_base;
            self.next_base = (self.base + BATCH).min(self.bytes.len());
            // Full chunks are read in place: a copy keeps the compiler from
            // using instructions that load and rearrange at once.
            let batch = &self.bytes[self.base..self.next_base];
            let (chunks, rest) = batch.as_chunks::<CHUNK>();
            for (i, chunk) in chunks.iter().enumerate() {
                let bits = self.interesting(cpu, chunk);
                self.record(cpu, (i * CHUNK) as u16, bits);
            }
            if !rest.is_empty() {
                let bits = self.interesting(cpu, &chunk_at(rest, 0));
                self.record(cpu, (chunks.len() * CHUNK) as u16, bits);
            }
        }
        self.len > 0
    }

    #[inline(always)]
    fn interesting(&mut self, cpu: impl Cpu, chunk: &[u8; CHUNK]) -> u64 {
        let masks = cpu.classify(chunk);
        let (escaping, escaped) = self.escapes.next(masks.backslash);
        let quote = masks.quote & !escaped;
        // Includes opening quotes, but not closing ones.
        let in_string = cpu.prefix_xor(quote) ^ self.in_string;
        self.in_string = (in_string as i64 >> 63) as u64;
        let scalar = !(masks.operator | masks.space | quote);
        let scalar_start = scalar & !(scalar << 1 | self.in_scalar);
        self.in_scalar = scalar >> 63;
        ((masks.operator | scalar_start) & !in_string)
            | quote
            | escaping
            | (masks.control & in_string)
    }

    /// Adds the places of the bits.
    #[inline(always)]
    fn record(&mut self, cpu: impl Cpu, offset: u16, bits: u64) {
        let room = self.found[self.len..]
            .first_chunk_mut::<SPARE>()
            .expect("room for a chunk");
        self.len += cpu.list(bits, offset, room);
    }
}

/// A chunk writes up to 8 past its last place, and starts at most 63 in.
const SPARE: usize = 72;

/// Where the bits of each byte are, lowest first, then zeros. As wide as the
/// places they become, so that 8 take one load, one addition and one store.
static PLACES: [[u16; 8]; 256] = {
    let mut table = [[0; 8]; 256];
    let mut byte = 0;
    while byte < 256 {
        let (mut bit, mut len) = (0, 0);
        while bit < 8 {
            if byte >> bit & 1 == 1 {
                table[byte][len] = bit;
                len += 1;
            }
            bit += 1;
        }
        byte += 1;
    }
    table
};

/// Byte `i` of the result is how many bits are set in bytes `0..=i`.
#[inline(always)]
fn running_counts(bits: u64) -> u64 {
    const fn each(byte: u8) -> u64 {
        u64::from_ne_bytes([byte; 8])
    }
    let pairs = bits - (bits >> 1 & each(0x55));
    let fours = (pairs & each(0x33)) + (pairs >> 2 & each(0x33));
    let bytes = (fours + (fours >> 4)) & each(0x0F);
    bytes.wrapping_mul(each(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn pick(&mut self, from: &[u8]) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            from[(self.0 >> 33) as usize % from.len()]
        }
    }

    fn matches_plain(cpu: impl Cpu) {
        for byte in 0..=255 {
            for at in 0..CHUNK {
                for fill in [b'x', b' ', b'"', 0xFF] {
                    let mut chunk = [fill; CHUNK];
                    chunk[at] = byte;
                    assert_eq!(
                        cpu.classify(&chunk),
                        classify_plain(&chunk),
                        "byte {byte:#x} at {at} among {fill:#x}"
                    );
                }
            }
        }
        for i in 0..10_000u64 {
            let bits = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i;
            assert_eq!(cpu.prefix_xor(bits), prefix_xor_plain(bits));
            // From nearly empty to nearly full.
            for bits in [bits, bits & bits << 7 & bits << 23, bits | bits << 9, 0, !0] {
                let expected: Vec<u16> = (0..64).filter(|i| bits >> i & 1 == 1).collect();
                let mut room = [0; SPARE];
                let count = cpu.list(bits, 4032, &mut room);
                let found: Vec<u16> = room[..count].iter().map(|at| at - 4032).collect();
                assert_eq!(found, expected, "{bits:#x}");
            }
        }
    }

    #[test]
    fn baseline_matches_plain() {
        matches_plain(BASELINE);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_matches_plain() {
        match Avx2::detect() {
            Some(cpu) => matches_plain(cpu),
            None => eprintln!("skipped: this processor has no AVX2"),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx512_matches_plain() {
        match Avx512::detect() {
            Some(cpu) => matches_plain(cpu),
            None => eprintln!("skipped: this processor has no AVX-512 with VBMI2"),
        }
    }

    /// Compares with a walk over single bytes, on noise full of escapes.
    #[test]
    fn index_matches_plain_walk() {
        let mut rng = Rng(1);
        for round in 0..3000 {
            let alphabet: &[u8] = if round % 2 == 0 {
                b"\\\\\\\"a"
            } else {
                b"\\\",:[]{} \n\x01ab1  "
            };
            let len = if round % 50 == 0 {
                3 * BATCH + round
            } else {
                round % 300
            };
            let bytes: Vec<u8> = (0..len).map(|_| rng.pick(alphabet)).collect();

            let mut expected = Vec::new();
            let (mut in_string, mut escaped, mut in_scalar) = (false, false, false);
            let mut quotes = vec![false];
            for (i, &b) in bytes.iter().enumerate() {
                let quote = b == b'"' && !escaped;
                let escaping = b == b'\\' && !escaped;
                let operator = b",:[]{}".contains(&b);
                let scalar = !quote && !operator && !b" \t\r\n".contains(&b);
                let starts = operator || scalar && !in_scalar;
                if quote || escaping || (in_string && b < 0x20) || (!in_string && starts) {
                    expected.push(i);
                }
                in_string ^= quote;
                escaped = escaping;
                in_scalar = scalar;
                quotes.push(in_string);
            }

            let mut index = Index::new(&bytes, 0);
            let found: Vec<usize> = std::iter::from_fn(|| index.next()).collect();
            assert_eq!(found, expected, "{:?}", String::from_utf8_lossy(&bytes));
            for from in [0, len / 3, len / 2] {
                for to in [from, len * 2 / 3, len] {
                    if from <= to {
                        assert_eq!(odd_quotes(&bytes, from, to), quotes[from] != quotes[to]);
                    }
                }
            }
        }
    }
}
