use std::fs;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use feed_ingest::executor::{block_on, spawn};
use feed_ingest::{ingest, ingest_all, Feed, Gate, SharedTotals, Totals};

const PATIENCE: Duration = Duration::from_secs(10);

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

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Calls `ingest_all` on a helper thread, so a version that waits for the
/// feeds instead of spawning tasks fails the test instead of hanging it.
fn start(feeds: Vec<Feed>, totals: &SharedTotals) -> Vec<JoinHandle<usize>> {
    let (sender, receiver) = mpsc::channel();
    let totals = Arc::clone(totals);
    thread::spawn(move || sender.send(ingest_all(feeds, &totals)));
    receiver
        .recv_timeout(PATIENCE)
        .expect("ingest_all must return without waiting for the feeds")
}

fn rust_sources(dir: &Path, sources: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, sources);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn the_ingest_future_can_be_spawned() {
    fn assert_send<T: Send>(value: T) -> T {
        value
    }
    let gate = Gate::new();
    gate.open();
    let totals = SharedTotals::default();

    let future = assert_send(ingest(
        Feed::new(vec![chunk(b"abc")], gate),
        Arc::clone(&totals),
    ));

    assert_eq!(spawn(future).join().unwrap(), 1);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 1,
            bytes: 3,
            rejected: 0
        }
    );
}

#[test]
fn a_feed_can_still_be_ingested_on_the_current_thread() {
    let gate = Gate::new();
    gate.open();
    let feed = Feed::new(
        vec![chunk(b"hello"), vec![1, 2, 9], Vec::new(), chunk(b"")],
        gate,
    );
    let totals = SharedTotals::default();

    assert_eq!(block_on(ingest(feed, Arc::clone(&totals))), 4);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 2,
            bytes: 5,
            rejected: 2
        }
    );
}

#[test]
fn tasks_waiting_for_data_do_not_hold_the_totals_lock() {
    let gate = Gate::new();
    let feeds: Vec<Feed> = (0..4)
        .map(|_| Feed::new(vec![chunk(b"abcd"), vec![7, 7, 7]], Arc::clone(&gate)))
        .collect();
    let totals = SharedTotals::default();

    let handles = start(feeds, &totals);
    wait_until("all four tasks are parked on the gate", || {
        gate.waiting() == 4
    });
    let idle = *totals
        .try_lock()
        .expect("the totals are locked while every task is waiting");
    gate.open();
    let seen: Vec<usize> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    assert_eq!(idle, Totals::default());
    assert_eq!(seen, [2, 2, 2, 2]);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 4,
            bytes: 16,
            rejected: 4
        }
    );
}

#[test]
fn many_feeds_add_up_to_one_total() {
    let gate = Gate::new();
    let feeds: Vec<Feed> = (1..=8usize)
        .map(|size| {
            Feed::new(
                vec![chunk(&vec![size as u8; size]); size],
                Arc::clone(&gate),
            )
        })
        .collect();
    let totals = SharedTotals::default();

    let handles = start(feeds, &totals);
    gate.open();
    let seen: Vec<usize> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(
        *totals.lock().unwrap(),
        Totals {
            accepted: 36,
            bytes: 204,
            rejected: 0
        }
    );
}

#[test]
fn the_crate_stays_free_of_unsafe_code() {
    let mut sources = Vec::new();
    rust_sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut sources,
    );
    assert!(!sources.is_empty());

    for line in sources
        .iter()
        .flat_map(|source| source.lines())
        .map(str::trim)
    {
        let code = line.split("//").next().unwrap_or("");
        let uses_unsafe = code
            .split(|character: char| !character.is_alphanumeric() && character != '_')
            .any(|word| word == "unsafe");
        assert!(!uses_unsafe, "unsafe code is not allowed here: {line}");
    }
}
