use std::sync::{Arc, Mutex};

use feed_ingest::executor::block_on;
use feed_ingest::{ingest, ingest_all, Feed, Gate, SharedTotals, Totals};

/// Appends the checksum byte to a payload.
fn chunk(payload: &[u8]) -> Vec<u8> {
    let mut chunk = payload.to_vec();
    chunk.push(
        payload
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte)),
    );
    chunk
}

#[test]
fn a_single_feed_is_tallied() {
    let gate = Gate::new();
    gate.open();
    let feed = Feed::new(vec![chunk(b"hello"), vec![1, 2, 9], chunk(b"rust")], gate);
    let totals = SharedTotals::default();

    let seen = block_on(ingest(feed, Arc::clone(&totals)));

    assert_eq!(seen, 3);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 2,
            bytes: 9,
            rejected: 1
        }
    );
}

#[test]
fn feeds_are_ingested_as_separate_tasks() {
    let gate = Gate::new();
    let feeds = vec![
        Feed::new(vec![chunk(b"ab"), chunk(b"cde")], Arc::clone(&gate)),
        Feed::new(vec![chunk(b"f")], Arc::clone(&gate)),
    ];
    let totals: SharedTotals = Arc::new(Mutex::new(Totals::default()));

    let handles = ingest_all(feeds, &totals);
    gate.open();
    let seen: Vec<usize> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    assert_eq!(seen, [2, 1]);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 3,
            bytes: 6,
            rejected: 0
        }
    );
}
