use std::error::Error;
use std::fmt;
use std::io;
use std::num::ParseIntError;
use std::path::PathBuf;

/// Everything that can go wrong while loading a limits file. Each variant
/// carries what an operator needs to find and fix the problem.
#[derive(Debug)]
pub enum ConfigError {
    /// The file could not be read.
    Read { path: PathBuf, source: io::Error },
    /// A line is not of the form `key = value`.
    Syntax { line: usize },
    /// A key this version does not know.
    UnknownKey { line: usize, key: String },
    /// A value that must be a whole number in range is not one.
    InvalidNumber {
        line: usize,
        key: String,
        source: ParseIntError,
    },
    /// A required key never appeared.
    MissingKey(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::Syntax { line } => write!(f, "line {line}: expected `key = value`"),
            Self::UnknownKey { line, key } => write!(f, "line {line}: unknown key `{key}`"),
            Self::InvalidNumber { line, key, source } => {
                write!(f, "line {line}: invalid number for `{key}`: {source}")
            }
            Self::MissingKey(key) => write!(f, "missing required key `{key}`"),
        }
    }
}

impl Error for ConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::InvalidNumber { source, .. } => Some(source),
            Self::Syntax { .. } | Self::UnknownKey { .. } | Self::MissingKey(_) => None,
        }
    }
}
