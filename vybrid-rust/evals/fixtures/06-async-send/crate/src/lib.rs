//! Concurrent ingestion of chunked feeds into shared running totals.
#![forbid(unsafe_code)]

pub mod executor;
mod feed;
mod worker;

pub use feed::{Feed, Gate};
pub use worker::{ingest, ingest_all, SharedTotals, Totals};
