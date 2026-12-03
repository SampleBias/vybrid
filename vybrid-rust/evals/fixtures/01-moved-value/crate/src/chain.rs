//! Rolling FNV-1a digest that links each entry to the one before it.

use crate::entry::Entry;

const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01b3;

/// Folds `line` into the digest of the previous entry.
pub(crate) fn extend(previous: u64, line: String) -> u64 {
    let mut hash = OFFSET_BASIS;
    for byte in previous.to_le_bytes().iter().chain(line.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Walks the chain and reports the first entry that does not fit it.
pub(crate) fn first_mismatch(entries: &[Entry]) -> Option<u64> {
    let mut previous = 0;
    for entry in entries {
        if extend(previous, entry.line.clone()) != entry.digest {
            return Some(entry.seq);
        }
        previous = entry.digest;
    }
    None
}
