use std::num::ParseIntError;
use std::str::FromStr;

use crate::error::ConfigError;

/// Limits applied to every client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: u32,
    pub timeout_ms: u64,
    pub retries: u8,
}

/// Parses one numeric value. This is the boundary where the bare
/// `ParseIntError` gains the line and key the operator needs.
fn number<T>(line: usize, key: &str, value: &str) -> Result<T, ConfigError>
where
    T: FromStr<Err = ParseIntError>,
{
    value.parse().map_err(|source| ConfigError::InvalidNumber {
        line,
        key: key.to_string(),
        source,
    })
}

/// Parses the text of a limits file. Blank lines and `#` comments are
/// skipped, a repeated key keeps its last value, and all three keys are required.
pub fn parse(text: &str) -> Result<Limits, ConfigError> {
    let mut max_connections: Option<u32> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut retries: Option<u8> = None;

    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = trimmed
            .split_once('=')
            .ok_or(ConfigError::Syntax { line })?;
        let (key, value) = (key.trim(), value.trim());
        match key {
            "max_connections" => max_connections = Some(number(line, key, value)?),
            "timeout_ms" => timeout_ms = Some(number(line, key, value)?),
            "retries" => retries = Some(number(line, key, value)?),
            _ => {
                return Err(ConfigError::UnknownKey {
                    line,
                    key: key.to_string(),
                })
            }
        }
    }

    Ok(Limits {
        max_connections: max_connections.ok_or(ConfigError::MissingKey("max_connections"))?,
        timeout_ms: timeout_ms.ok_or(ConfigError::MissingKey("timeout_ms"))?,
        retries: retries.ok_or(ConfigError::MissingKey("retries"))?,
    })
}
