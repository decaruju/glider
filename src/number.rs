//! Turns digits that were read already into the nearest `f64`.

/// 5^27 is the largest power of 5 below 2^63.
const MAX_PLACES: usize = 27;

const POWERS_OF_10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// The first 128 bits of 5^-n, rounded up.
const INVERSE_POWERS_OF_5: [u128; MAX_PLACES + 1] = {
    let mut table = [0; MAX_PLACES + 1];
    let mut power: u128 = 1;
    let mut n = 1;
    while n <= MAX_PLACES {
        power *= 5;
        // Long division of 2^bits, where bits makes the quotient 128 bits.
        let bits = 128 - power.leading_zeros() + 127;
        let (mut quotient, mut rest, mut i) = (0u128, 1u128, 0);
        while i < bits {
            rest *= 2;
            quotient <<= 1;
            if rest >= power {
                rest -= power;
                quotient |= 1;
            }
            i += 1;
        }
        table[n] = quotient + 1;
        n += 1;
    }
    table
};

/// The `f64` nearest to `digits / 10^places`, ties to even. `None` if there
/// are too many places.
#[inline]
pub fn decimal(digits: u64, places: usize) -> Option<f64> {
    if digits <= 1 << 53 && places < POWERS_OF_10.len() {
        // Both are exact, so the division rounds only once.
        return Some(digits as f64 / POWERS_OF_10[places]);
    }
    if places == 0 || places > MAX_PLACES {
        return None;
    }
    Some(eisel_lemire(digits, places))
}

/// See "Number Parsing at a Gigabyte per Second", Lemire, 2021. With so few
/// places and a nonzero `digits`, the result is never subnormal or infinite,
/// and the product always has enough bits to round.
fn eisel_lemire(digits: u64, places: usize) -> f64 {
    /// Bits of the product to drop: it keeps the mantissa, its hidden bit, a
    /// bit to round by, and one more in case the top bit is zero.
    const DROP: u32 = 64 - 52 - 3;

    let shift = digits.leading_zeros();
    let digits = digits << shift;
    let inverse = INVERSE_POWERS_OF_5[places];
    let product = digits as u128 * (inverse >> 64);
    let (mut high, mut low) = ((product >> 64) as u64, product as u64);
    if high.trailing_ones() >= DROP {
        // The rest of the inverse could carry into the bits that count.
        let more = ((digits as u128 * (inverse as u64) as u128) >> 64) as u64;
        let (sum, carry) = low.overflowing_add(more);
        low = sum;
        high += carry as u64;
    }

    let top = (high >> 63) as u32;
    let mut mantissa = high >> (top + DROP);
    // floor(log2(10^-places)) + 63, plus the bias of the exponent.
    let log = (-(places as i64) * (152_170 + 65_536)) >> 16;
    let mut exponent = log + 63 + top as i64 - shift as i64 + 1023;
    // Exactly half way is only possible if 5^places divides the digits.
    if low <= 1 && places <= 4 && mantissa & 3 == 1 && mantissa << (top + DROP) == high {
        mantissa &= !1;
    }
    mantissa += mantissa & 1;
    mantissa >>= 1;
    if mantissa >= 1 << 53 {
        mantissa = 1 << 52;
        exponent += 1;
    }
    f64::from_bits((mantissa & !(1 << 52)) | (exponent as u64) << 52)
}

/// The value of 8 ASCII digits, or `None` if any byte is not a digit.
#[inline]
pub fn eight_digits(chunk: &[u8; 8]) -> Option<u64> {
    const fn each(byte: u8) -> u64 {
        u64::from_ne_bytes([byte; 8])
    }
    // Digits become 0 to 9, and only they stay below 0x10 after adding 6.
    let digits = u64::from_le_bytes(*chunk) ^ each(b'0');
    if (digits | digits.wrapping_add(each(0x06))) & each(0xF0) != 0 {
        return None;
    }
    // Joins digits to pairs, then pairs to fours and eight at once.
    let pairs = digits * 10 + (digits >> 8);
    const MASK: u64 = 0x0000_00FF_0000_00FF;
    let odd = (pairs & MASK).wrapping_mul(100 + (1_000_000 << 32));
    let even = (pairs >> 16 & MASK).wrapping_mul(1 + (10_000 << 32));
    Some(odd.wrapping_add(even) >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(digits: u64, places: usize) {
        let expected: f64 = format!("{digits}e-{places}").parse().unwrap();
        let found = decimal(digits, places).unwrap();
        assert_eq!(
            found.to_bits(),
            expected.to_bits(),
            "{digits}e-{places}: {found} / {expected}"
        );
    }

    #[test]
    fn decimals_match_std() {
        let mut seed = 1u64;
        for i in 0..1_000_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let random = seed ^ seed >> 29;
            check((random >> (i % 60)).max(1), 1 + i % MAX_PLACES);
        }
        for places in 1..=MAX_PLACES {
            for digits in [
                1,
                2,
                9,
                (1 << 53) - 1,
                1 << 53,
                (1 << 53) + 1,
                10u64.pow(19),
                u64::MAX,
            ] {
                check(digits, places);
            }
        }
    }

    /// Values exactly between two floats, and their neighbours.
    #[test]
    fn ties_match_std() {
        let mut ties = 0;
        for places in 1..=4 {
            let five = 5u64.pow(places as u32);
            for i in 0..20_000u64 {
                // 54 significant bits: the last one is a tie.
                let odd = (1 << 53) + i * 0x1_2345_6789 * 2 % (1 << 53) + 1;
                let Some(digits) = odd.checked_mul(five) else {
                    continue;
                };
                ties += 1;
                for digits in [digits - 1, digits, digits + 1] {
                    check(digits, places);
                }
            }
        }
        assert!(ties > 50_000);
    }

    #[test]
    fn eight_digits_match_std() {
        for n in (0..100_000_000).step_by(7919) {
            let text = format!("{n:08}");
            assert_eq!(eight_digits(text.as_bytes().try_into().unwrap()), Some(n));
        }
        // Every byte that is not a digit, at every place, next to every byte.
        for other in (0..=255u8).filter(|b| !b.is_ascii_digit()) {
            for at in 0..8 {
                for beside in 0..=255 {
                    let mut chunk = *b"90817263";
                    chunk[(at + 1) % 8] = beside;
                    chunk[at] = other;
                    assert_eq!(eight_digits(&chunk), None, "{chunk:x?}");
                }
            }
        }
    }
}
