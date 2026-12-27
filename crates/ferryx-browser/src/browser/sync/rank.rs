//! Lexicographic base-62 fractional indexing for synced ordering (`rank`).
//!
//! Ranks are non-empty ASCII strings over `0-9`, `A-Z`, `a-z` (strictly increasing in UTF-8/ASCII
//! byte order) that never end with `'0'`. Because no valid rank ends with the minimum digit, a
//! fresh rank can always be generated strictly before any rank, strictly after any rank, or
//! strictly between any two distinct ranks without renumbering siblings. Concurrent equal ranks
//! break ties deterministically by record id via [`cmp_rank_and_id`].

use std::cmp::Ordering;

/// Strict ASCII-ordered base-62 alphabet (`0` < `9` < `A` < `Z` < `a` < `z`).
const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BASE: usize = ALPHABET.len();
const MID_DIGIT: usize = BASE / 2; // 31 -> 'V'
const MID_CHAR: char = ALPHABET[MID_DIGIT] as char;

/// Maximum length of an accepted fractional index rank string.
pub const MAX_RANK_LEN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RankError {
    #[error("rank must be a non-empty base-62 string that does not end with '0'")]
    InvalidRank,
    #[error("left rank must be strictly less than right rank")]
    OutOfOrder,
}

fn digit_of(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some(usize::from(byte - b'0')),
        b'A'..=b'Z' => Some(10 + usize::from(byte - b'A')),
        b'a'..=b'z' => Some(36 + usize::from(byte - b'a')),
        _ => None,
    }
}

/// Whether `rank` is a valid canonical base-62 fractional index.
#[must_use]
pub fn is_valid_rank(rank: &str) -> bool {
    let bytes = rank.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_RANK_LEN {
        return false;
    }
    if bytes[bytes.len() - 1] == ALPHABET[0] {
        return false;
    }
    bytes.iter().all(|byte| digit_of(*byte).is_some())
}

/// Midpoint rank for the first item inserted into an empty ordered group.
#[must_use]
pub fn rank_initial() -> String {
    MID_CHAR.to_string()
}

/// Generates a valid rank strictly less than `rank`.
///
/// # Errors
/// [`RankError::InvalidRank`] if `rank` is not a valid base-62 fractional index.
pub fn rank_before(rank: &str) -> Result<String, RankError> {
    if !is_valid_rank(rank) {
        return Err(RankError::InvalidRank);
    }
    let bytes = rank.as_bytes();
    let mut k = 0;
    while k < bytes.len() && bytes[k] == ALPHABET[0] {
        k += 1;
    }
    // `is_valid_rank` guarantees the last byte is not `'0'`, so `k < bytes.len()`.
    let digit = digit_of(bytes[k]).ok_or(RankError::InvalidRank)?;
    let mut out = String::with_capacity(k + 2);
    out.push_str(&rank[..k]);
    if digit > 1 {
        out.push(ALPHABET[digit - 1] as char);
    } else {
        // `digit == 1`: step down into `0z` so repeated prepends stay compact (`0z`, `0y`, ...).
        out.push(ALPHABET[0] as char);
        out.push(ALPHABET[BASE - 1] as char);
    }
    Ok(out)
}

/// Generates a valid rank strictly greater than `rank`.
///
/// # Errors
/// [`RankError::InvalidRank`] if `rank` is not a valid base-62 fractional index.
pub fn rank_after(rank: &str) -> Result<String, RankError> {
    if !is_valid_rank(rank) {
        return Err(RankError::InvalidRank);
    }
    let bytes = rank.as_bytes();
    let mut k = 0;
    while k < bytes.len() && bytes[k] == ALPHABET[BASE - 1] {
        k += 1;
    }
    if k == bytes.len() {
        let mut out = String::with_capacity(rank.len() + 1);
        out.push_str(rank);
        out.push(ALPHABET[1] as char);
        return Ok(out);
    }
    let digit = digit_of(bytes[k]).ok_or(RankError::InvalidRank)?;
    let mut out = String::with_capacity(k + 1);
    out.push_str(&rank[..k]);
    out.push(ALPHABET[digit + 1] as char);
    Ok(out)
}

/// Generates a valid rank strictly between `left` and `right` (`left < mid < right`).
///
/// # Errors
/// [`RankError::InvalidRank`] if either argument is invalid, or [`RankError::OutOfOrder`] if
/// `left >= right`.
pub fn rank_between(left: &str, right: &str) -> Result<String, RankError> {
    if !is_valid_rank(left) || !is_valid_rank(right) {
        return Err(RankError::InvalidRank);
    }
    if left >= right {
        return Err(RankError::OutOfOrder);
    }
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    let common_max = left_bytes.len().min(right_bytes.len());
    let mut i = 0;
    while i < common_max && left_bytes[i] == right_bytes[i] {
        i += 1;
    }

    // Case 1: `left` is a proper prefix of `right`.
    if i == left_bytes.len() {
        let mut k = i;
        while k < right_bytes.len() && right_bytes[k] == ALPHABET[0] {
            k += 1;
        }
        // `right` is a valid rank and does not end with `'0'`, so `k < right_bytes.len()`.
        let db = digit_of(right_bytes[k]).ok_or(RankError::InvalidRank)?;
        let mut out = String::with_capacity(k + 2);
        out.push_str(&right[..k]);
        if db > 1 {
            out.push(ALPHABET[db / 2] as char);
        } else {
            out.push(ALPHABET[0] as char);
            out.push(MID_CHAR);
        }
        return Ok(out);
    }

    // Case 2: `left` and `right` first differ at index `i`, with `left_bytes[i] < right_bytes[i]`.
    let da = digit_of(left_bytes[i]).ok_or(RankError::InvalidRank)?;
    let db = digit_of(right_bytes[i]).ok_or(RankError::InvalidRank)?;
    if db - da > 1 {
        let mid = (da + db) / 2;
        let mut out = String::with_capacity(i + 1);
        out.push_str(&left[..i]);
        out.push(ALPHABET[mid] as char);
        return Ok(out);
    }

    // Subcase 2b: adjacent digits (`db - da == 1`). Any string starting with `left[..=i]` is
    // strictly `< right`, so we only need a valid string strictly `> left` with that prefix.
    let mut j = i + 1;
    while j < left_bytes.len() && left_bytes[j] == ALPHABET[BASE - 1] {
        j += 1;
    }
    if j == left_bytes.len() {
        let mut out = String::with_capacity(left.len() + 1);
        out.push_str(left);
        out.push(MID_CHAR);
        return Ok(out);
    }
    let dj = digit_of(left_bytes[j]).ok_or(RankError::InvalidRank)?;
    let mid = (dj + BASE) / 2;
    let mut out = String::with_capacity(j + 1);
    out.push_str(&left[..j]);
    out.push(ALPHABET[mid] as char);
    Ok(out)
}

/// Convenience wrapper for inserting at the start, end, middle, or into an empty list.
///
/// # Errors
/// Propagates [`RankError`] from [`rank_before`], [`rank_after`], or [`rank_between`].
pub fn rank_between_opt(left: Option<&str>, right: Option<&str>) -> Result<String, RankError> {
    match (left, right) {
        (None, None) => Ok(rank_initial()),
        (None, Some(right)) => rank_before(right),
        (Some(left), None) => rank_after(left),
        (Some(left), Some(right)) => rank_between(left, right),
    }
}

/// Deterministic sibling comparator: fractional rank first, record id breaks ties.
#[must_use]
pub fn cmp_rank_and_id(rank_a: &str, id_a: &str, rank_b: &str, id_b: &str) -> Ordering {
    rank_a.cmp(rank_b).then_with(|| id_a.cmp(id_b))
}
