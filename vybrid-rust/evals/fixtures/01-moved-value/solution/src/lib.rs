//! Append-only audit trail whose entries are chained by a rolling digest.

mod chain;
mod entry;

pub use entry::Entry;

/// An append-only log. Every entry stores a digest that covers its own text
/// and the digest of the entry before it, so edits to history are detectable.
#[derive(Debug, Default)]
pub struct AuditTrail {
    entries: Vec<Entry>,
    head: u64,
}

impl AuditTrail {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds a trail from stored entries without checking them.
    /// Call [`AuditTrail::first_corrupt`] to verify what was loaded.
    pub fn from_entries(entries: Vec<Entry>) -> Self {
        let head = entries.last().map_or(0, |entry| entry.digest);
        Self { entries, head }
    }

    /// Appends an entry and returns the new head digest.
    pub fn record(&mut self, actor: &str, action: &str) -> u64 {
        let seq = self.entries.len() as u64 + 1;
        let line = entry::render(seq, actor, action);
        let digest = chain::extend(self.head, &line);
        self.entries.push(Entry { seq, line, digest });
        self.head = digest;
        digest
    }

    /// Digest of the newest entry, or zero for an empty trail.
    pub fn head(&self) -> u64 {
        self.head
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Sequence number of the first entry whose digest does not match the
    /// chain, or `None` when the whole trail is intact.
    pub fn first_corrupt(&self) -> Option<u64> {
        chain::first_mismatch(&self.entries)
    }
}
