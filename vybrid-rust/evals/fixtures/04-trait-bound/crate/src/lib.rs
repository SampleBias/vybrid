//! Fixed-width text tables for command line reports.

mod column;
mod render;

pub use column::{Align, Column};
pub use render::side_by_side;
