//! Ingest tasks and the totals they share.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::executor;
use crate::feed::Feed;

/// Running totals across every feed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// Chunks whose checksum matched.
    pub accepted: usize,
    /// Payload bytes of the accepted chunks, without the checksum byte.
    pub bytes: usize,
    /// Chunks that were empty or failed the checksum.
    pub rejected: usize,
}

pub type SharedTotals = Arc<Mutex<Totals>>;

/// A chunk is valid when its last byte is the wrapping sum of the bytes before it.
fn payload_len(chunk: &[u8]) -> Option<usize> {
    let (checksum, payload) = chunk.split_last()?;
    let sum = payload
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    (sum == *checksum).then_some(payload.len())
}

/// Drains `feed` into the shared totals and returns how many chunks it saw.
pub async fn ingest(mut feed: Feed, totals: SharedTotals) -> usize {
    let mut seen = 0;
    while let Some(chunk) = feed.next_chunk().await {
        seen += 1;
        // Lock per chunk. The guard is dropped at the end of this block, before
        // the next `.await`: a `MutexGuard` is not `Send`, and holding it while
        // waiting for data would also block every other task.
        let mut totals = totals.lock().unwrap();
        match payload_len(&chunk) {
            Some(bytes) => {
                totals.accepted += 1;
                totals.bytes += bytes;
            }
            None => totals.rejected += 1,
        }
    }
    seen
}

/// Starts one ingest task per feed. Each handle yields that feed's chunk count.
pub fn ingest_all(feeds: Vec<Feed>, totals: &SharedTotals) -> Vec<JoinHandle<usize>> {
    feeds
        .into_iter()
        .map(|feed| executor::spawn(ingest(feed, Arc::clone(totals))))
        .collect()
}
