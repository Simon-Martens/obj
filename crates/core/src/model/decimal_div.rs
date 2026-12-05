//! Exact remainder using little-endian base-billion limbs. Coefficients have at most 4096 digits.
use super::COEFFICIENT_DIGITS_MAX;
use std::cmp::Ordering;

const BASE: u64 = 1_000_000_000;

pub(super) fn divisible(digits: &str, divisor: &str, scale: u128) -> bool {
    if divisor.len() <= 19 {
        let mut d: u64 = divisor.parse().expect("bounded decimal coefficient");
        d >>= scale.min(u128::from(d.trailing_zeros())) as u32;
        for _ in 0..scale.min(27) {
            if !d.is_multiple_of(5) {
                break;
            }
            d /= 5;
        }
        let d = u128::from(d);
        return d == 1
            || digits
                .bytes()
                .fold(0, |r, b| (r * 10 + u128::from(b - b'0')) % d)
                == 0;
    }
    let mut d = limbs(divisor);
    strip_decimal_factors(&mut d, scale);
    big_is_divisible(&limbs(digits), &d)
}

// Each division removes at least one bit. Four bits per decimal digit bounds both loops
// independently of the exponent, even at the opposite extremes of the i64 exponent range.
fn strip_decimal_factors(d: &mut Vec<u32>, scale: u128) {
    for factor in [2, 5] {
        for _ in 0..scale.min((COEFFICIENT_DIGITS_MAX * 4) as u128) {
            if !d[0].is_multiple_of(factor) {
                break;
            }
            let mut carry = 0;
            for limb in d.iter_mut().rev() {
                let v = carry * BASE + u64::from(*limb);
                *limb = (v / u64::from(factor)) as u32;
                carry = v % u64::from(factor);
            }
            if d.last() == Some(&0) {
                d.pop();
            }
        }
    }
}

fn limbs(digits: &str) -> Vec<u32> {
    digits
        .as_bytes()
        .rchunks(9)
        .map(|chunk| chunk.iter().fold(0, |n, b| n * 10 + u32::from(b - b'0')))
        .collect()
}

fn compare(a: &[u32], b: &[u32]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn multiply(d: &[u32], q: u64, product: &mut Vec<u32>) {
    product.clear();
    let mut carry = 0;
    for &limb in d {
        let n = u64::from(limb) * q + carry;
        product.push((n % BASE) as u32);
        carry = n / BASE;
    }
    if carry != 0 {
        product.push(carry as u32);
    }
}

fn subtract(rem: &mut Vec<u32>, product: &[u32]) {
    let mut borrow = 0;
    for (i, limb) in rem.iter_mut().enumerate() {
        let n = BASE + u64::from(*limb) - u64::from(*product.get(i).unwrap_or(&0)) - borrow;
        borrow = u64::from(n < BASE);
        *limb = (n % BASE) as u32;
    }
    debug_assert_eq!(borrow, 0);
    while rem.last() == Some(&0) {
        rem.pop();
    }
}

fn big_is_divisible(a: &[u32], d: &[u32]) -> bool {
    if let [d] = d {
        return a
            .iter()
            .rev()
            .fold(0, |r, x| (r * BASE + u64::from(*x)) % u64::from(*d))
            == 0;
    }
    let mut rem = Vec::with_capacity(d.len() + 1);
    let mut product = Vec::with_capacity(d.len() + 1);
    for &limb in a.iter().rev() {
        if limb != 0 || !rem.is_empty() {
            rem.insert(0, limb);
        }
        if compare(&rem, d).is_lt() {
            continue;
        }
        // The previous remainder was smaller than d, so the quotient fits in one limb.
        let (mut lo, mut hi) = (1, BASE);
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            multiply(d, mid, &mut product);
            if compare(&product, &rem).is_gt() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        multiply(d, lo, &mut product);
        subtract(&mut rem, &product);
    }
    rem.is_empty()
}
