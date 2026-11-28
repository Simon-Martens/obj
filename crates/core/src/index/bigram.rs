//! Whole-record FTS keys for a single span of folded Unicode scalars.

const SCALAR_BITS: u32 = 21;
// Both scalars fit below bit 42, leaving this bit free to distinguish skip-1 keys.
const SKIP_ONE: u64 = 1 << (2 * SCALAR_BITS);

pub(crate) fn keys(scalars: impl Iterator<Item = char>) -> impl Iterator<Item = u64> {
    let mut previous = None;
    let mut before_previous = None;
    scalars.flat_map(move |scalar| {
        let pair = |left: char| (u64::from(left) << SCALAR_BITS) | u64::from(scalar);
        let adjacent = previous.map(pair);
        let skip_one = before_previous.map(|left| SKIP_ONE | pair(left));
        before_previous = previous.replace(scalar);
        adjacent.into_iter().chain(skip_one)
    })
}
