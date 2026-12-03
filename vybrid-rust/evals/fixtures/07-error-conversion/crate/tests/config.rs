use limits_config::{parse, ConfigError, Limits};

const VALID: &str =
    "# production limits\nmax_connections = 200\n\ntimeout_ms = 1500\nretries = 3\n";

#[test]
fn parses_a_complete_file() {
    let limits = parse(VALID).unwrap();

    assert_eq!(
        limits,
        Limits {
            max_connections: 200,
            timeout_ms: 1500,
            retries: 3
        }
    );
}

#[test]
fn reports_structural_problems_with_their_line() {
    assert!(matches!(
        parse("max_connections = 200\ntimeout_ms 1500\n"),
        Err(ConfigError::Syntax { line: 2 })
    ));
    assert!(matches!(
        parse("max_connections = 200\nburst = 9\n"),
        Err(ConfigError::UnknownKey { line: 2, .. })
    ));
    assert!(matches!(
        parse("max_connections = 200\n"),
        Err(ConfigError::MissingKey("timeout_ms"))
    ));
}

#[test]
fn rejects_values_that_are_not_numbers() {
    let error = parse("max_connections = many\ntimeout_ms = 1500\nretries = 3\n").unwrap_err();

    assert!(matches!(error, ConfigError::InvalidNumber { .. }));
}
