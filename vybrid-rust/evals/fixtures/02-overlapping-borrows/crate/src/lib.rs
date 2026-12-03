//! Bin-level stock keeping for a small warehouse.

mod bin;
mod error;
mod warehouse;

pub use bin::Bin;
pub use error::TransferError;
pub use warehouse::{Receipt, Warehouse};
