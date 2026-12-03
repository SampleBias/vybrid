use std::fmt;

/// Why a transfer between two bins was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    UnknownBin(String),
    SkuMismatch {
        from: String,
        to: String,
    },
    InsufficientStock {
        bin: String,
        available: u32,
        requested: u32,
    },
    NoSpace {
        bin: String,
        free: u32,
        requested: u32,
    },
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownBin(id) => write!(f, "unknown bin {id}"),
            Self::SkuMismatch { from, to } => {
                write!(f, "bins {from} and {to} hold different SKUs")
            }
            Self::InsufficientStock {
                bin,
                available,
                requested,
            } => {
                write!(
                    f,
                    "bin {bin} holds {available} units, {requested} requested"
                )
            }
            Self::NoSpace {
                bin,
                free,
                requested,
            } => {
                write!(
                    f,
                    "bin {bin} has room for {free} units, {requested} requested"
                )
            }
        }
    }
}

impl std::error::Error for TransferError {}
