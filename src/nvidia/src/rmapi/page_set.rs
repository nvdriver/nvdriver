//! A set of the 4 KiB pages of an address range, one bit each, in words that the caller allocates ahead: however the
//! pages lie, the set needs no more memory later.

/// Bytes of a page.
pub const PAGE: u64 = 0x1000;

/// The words for the pages of a range of `bytes`.
pub const fn words(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE).div_ceil(64)
}

/// Takes all pages out. [`super::backing_set`] empties its slots with it too.
pub fn clear(set: &mut [u64]) {
    for word in set {
        // opaque, as in `insert`
        *word = core::hint::black_box(0);
    }
}

/// Adds the pages `first..=last`. False when they are not all in the range.
#[must_use]
pub fn insert(set: &mut [u64], first: u64, last: u64) -> bool {
    if first > last || last / 64 >= set.len() as u64 {
        return false;
    }
    for w in first / 64..=last / 64 {
        let mut mask = u64::MAX;
        if w == first / 64 {
            mask &= u64::MAX << (first % 64);
        }
        if w == last / 64 {
            mask &= u64::MAX >> (63 - last % 64);
        }
        // opaque: a loop that stores the same word is a call of `memset` to the compiler
        set[w as usize] |= core::hint::black_box(mask);
    }
    true
}

/// How many pages the set has.
pub fn count(set: &[u64]) -> u64 {
    set.iter().map(|w| u64::from(w.count_ones())).sum()
}

/// How many words of the set one word of its index stands for.
const INDEX_WORDS: usize = 64;

/// Fills the index that [`rank`] needs: how many pages of the set lie before each [`INDEX_WORDS`] words. An index that
/// is too short covers the front of the set only.
pub fn fill_index(set: &[u64], index: &mut [u64]) {
    let mut before = 0;
    for (slot, words) in index.iter_mut().zip(set.chunks(INDEX_WORDS)) {
        *slot = before;
        before += count(words);
    }
}

/// How many pages of the set lie before `page`, by the index of [`fill_index`], in a time that does not grow with the
/// set. `None` when `page` is not in the set, or past the index.
pub fn rank(set: &[u64], index: &[u64], page: u64) -> Option<u64> {
    let at = usize::try_from(page / 64).ok()?;
    let (word, bit) = (*set.get(at)?, 1u64 << (page % 64));
    if word & bit == 0 {
        return None;
    }
    let group = at / INDEX_WORDS;
    let before = index.get(group)? + count(&set[group * INDEX_WORDS..at]);
    Some(before + u64::from((word & (bit - 1)).count_ones()))
}

/// The first page at or after `from` that is in the set (`member`), or that is not.
fn next(set: &[u64], from: u64, member: bool) -> Option<u64> {
    let mut mask = u64::MAX << (from % 64);
    for w in from / 64..set.len() as u64 {
        let mut bits = set[w as usize];
        if !member {
            bits = !bits;
        }
        bits &= mask;
        if bits != 0 {
            return Some(w * 64 + u64::from(bits.trailing_zeros()));
        }
        mask = u64::MAX;
    }
    None
}

/// The first and last page of the first run of pages of the set at or after `from`.
pub fn next_run(set: &[u64], from: u64) -> Option<(u64, u64)> {
    let first = next(set, from, true)?;
    let end = next(set, first, false).unwrap_or(set.len() as u64 * 64);
    Some((first, end - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::{vec, vec::Vec};

    fn runs(set: &[u64]) -> Vec<(u64, u64)> {
        let mut from = 0;
        core::iter::from_fn(|| {
            let run = next_run(set, from)?;
            from = run.1 + 1;
            Some(run)
        })
        .collect()
    }

    #[test]
    fn runs_come_back_as_they_were_added() {
        assert_eq!([0, 1, 64 * PAGE, 64 * PAGE + 1].map(words), [0, 1, 1, 2]);
        let mut set = vec![0u64; 4];
        assert!(runs(&set).is_empty());
        let added = [(0, 0), (2, 63), (65, 130), (192, 255)];
        for (first, last) in added {
            assert!(insert(&mut set, first, last));
        }
        assert_eq!(runs(&set), added);
        assert_eq!(count(&set), 1 + 62 + 66 + 64);
        // pages between two runs, and pages that are in the set already
        assert!(insert(&mut set, 1, 1) && insert(&mut set, 60, 64));
        assert_eq!(runs(&set), [(0, 130), (192, 255)]);
        assert_eq!(next_run(&set, 100), Some((100, 130)));
        assert_eq!(next_run(&set, 256), None);
        assert!(!insert(&mut set, 255, 256) && !insert(&mut set, 3, 2));
        assert_eq!(count(&set), 131 + 64, "a refused run adds nothing");
        clear(&mut set);
        assert_eq!((count(&set), next_run(&set, 0)), (0, None));
    }

    #[test]
    fn a_rank_counts_the_pages_before() {
        let mut set = vec![0u64; 3 * INDEX_WORDS + 1];
        let pages = set.len() as u64 * 64;
        for (first, last) in [
            (1, 3),
            (63, 64),
            (4000, 9000),
            (12_287, 12_288),
            (pages - 1, pages - 1),
        ] {
            assert!(insert(&mut set, first, last));
        }
        let mut index = vec![u64::MAX; 4];
        fill_index(&set, &mut index);
        let mut before = 0;
        for page in 0..pages {
            let member = set[(page / 64) as usize] >> (page % 64) & 1 != 0;
            assert_eq!(rank(&set, &index, page), member.then_some(before), "{page}");
            before += u64::from(member);
        }
        assert_eq!((before, rank(&set, &index, pages)), (count(&set), None));
        // without the last word of the index
        assert_eq!(rank(&set, &index[..3], pages - 1), None);
        assert_eq!(rank(&set, &index[..3], 12_287), Some(3 + 2 + 5001));
    }
}
