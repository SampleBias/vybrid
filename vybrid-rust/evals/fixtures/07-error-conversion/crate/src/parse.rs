use crate::error::ConfigError;

/// Limits applied to every client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: u32,
    pub timeout_ms: u64,
    pub retries: u8,
}

/// Parses the text of a limits file. Blank lines and `#` comments are
/// skipped, a repeated key keeps its last value, and all three keys are required.
pub fn parse(text: &str) -> Result<Limits, ConfigError> {
    let mut max_connections = None;
    let mut timeout_ms = None;
    let mut retries = None;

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
            "max_connections" => max_connections = Some(value.parse::<u32>()?),
            "timeout_ms" => timeout_ms = Some(value.parse::<u64>()?),
            "retries" => retries = Some(value.parse::<u8>()?),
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
