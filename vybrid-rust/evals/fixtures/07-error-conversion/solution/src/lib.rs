//! Loads service limits from a small `key = value` file.

mod error;
mod parse;

use std::fs;
use std::path::Path;

pub use error::ConfigError;
pub use parse::{parse, Limits};

/// Reads and parses the limits file at `path`.
pub fn load(path: &Path) -> Result<Limits, ConfigError> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    parse(&text)
}
