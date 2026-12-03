use std::error::Error;
use std::fs;
use std::io;
use std::num::{IntErrorKind, ParseIntError};
use std::path::PathBuf;

use limits_config::{load, parse, ConfigError, Limits};

const VALID: &str =
    "# production limits\nmax_connections = 200\n\ntimeout_ms = 1500\nretries = 3\n";

fn scratch_file(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("limits_config_{}_{name}", std::process::id()))
}

#[test]
fn parse_keeps_its_typed_result() {
    let result: Result<Limits, ConfigError> = parse(VALID);

    assert_eq!(
        result.unwrap(),
        Limits {
            max_connections: 200,
            timeout_ms: 1500,
            retries: 3
        }
    );
}

#[test]
fn a_repeated_key_keeps_its_last_value() {
    let limits = parse("retries = 1\nmax_connections=8\ntimeout_ms = 250\nretries = 5\n").unwrap();

    assert_eq!(
        limits,
        Limits {
            max_connections: 8,
            timeout_ms: 250,
            retries: 5
        }
    );
}

#[test]
fn a_bad_number_reports_its_line_and_key() {
    let error =
        parse("# limits\nmax_connections = 200\ntimeout_ms = 1500ms\nretries = 3\n").unwrap_err();

    match &error {
        ConfigError::InvalidNumber { line, key, source } => {
            assert_eq!(*line, 3);
            assert_eq!(key, "timeout_ms");
            assert_eq!(source.kind(), &IntErrorKind::InvalidDigit);
        }
        other => panic!("expected InvalidNumber, got {other:?}"),
    }
    assert_eq!(
        error.to_string(),
        "line 3: invalid number for `timeout_ms`: invalid digit found in string"
    );
}

#[test]
fn an_out_of_range_number_is_reported_for_the_right_key() {
    let error = parse("max_connections = 200\ntimeout_ms = 1500\n\nretries = 300\n").unwrap_err();

    match error {
        ConfigError::InvalidNumber { line, key, source } => {
            assert_eq!((line, key.as_str()), (4, "retries"));
            assert_eq!(source.kind(), &IntErrorKind::PosOverflow);
        }
        other => panic!("expected InvalidNumber, got {other:?}"),
    }
}

#[test]
fn a_negative_or_empty_number_is_reported_too() {
    for (text, key) in [
        ("max_connections = -1\n", "max_connections"),
        ("timeout_ms =\n", "timeout_ms"),
    ] {
        match parse(text).unwrap_err() {
            ConfigError::InvalidNumber {
                line: 1,
                key: reported,
                ..
            } => assert_eq!(reported, key),
            other => panic!("expected InvalidNumber on line 1, got {other:?}"),
        }
    }
}

#[test]
fn the_parse_error_stays_reachable_as_the_source() {
    let error = parse("max_connections = many\n").unwrap_err();

    let source = error
        .source()
        .expect("InvalidNumber must expose its source");

    assert!(source.downcast_ref::<ParseIntError>().is_some());
}

#[test]
fn structural_errors_are_unchanged() {
    assert!(matches!(
        parse("max_connections\n"),
        Err(ConfigError::Syntax { line: 1 })
    ));
    assert!(matches!(
        parse("\nburst = 9\n"),
        Err(ConfigError::UnknownKey { line: 2, key }) if key == "burst"
    ));
    assert!(matches!(
        parse(""),
        Err(ConfigError::MissingKey("max_connections"))
    ));
    assert!(matches!(
        parse("max_connections = 1\ntimeout_ms = 1\n"),
        Err(ConfigError::MissingKey("retries"))
    ));
}

#[test]
fn load_reads_a_file_from_disk() {
    let path = scratch_file("valid.conf");
    fs::write(&path, VALID).unwrap();

    let result: Result<Limits, ConfigError> = load(&path);
    fs::remove_file(&path).unwrap();

    assert_eq!(
        result.unwrap(),
        Limits {
            max_connections: 200,
            timeout_ms: 1500,
            retries: 3
        }
    );
}

#[test]
fn load_reports_parse_errors_from_the_file() {
    let path = scratch_file("invalid.conf");
    fs::write(&path, "max_connections = 200\ntimeout_ms = soon\n").unwrap();

    let result = load(&path);
    fs::remove_file(&path).unwrap();

    assert!(matches!(
        result,
        Err(ConfigError::InvalidNumber { line: 2, key, .. }) if key == "timeout_ms"
    ));
}

#[test]
fn an_unreadable_file_reports_its_path() {
    let path = scratch_file("does_not_exist.conf");

    let error = load(&path).unwrap_err();

    match &error {
        ConfigError::Read {
            path: reported,
            source,
        } => {
            assert_eq!(reported, &path);
            assert_eq!(source.kind(), io::ErrorKind::NotFound);
        }
        other => panic!("expected Read, got {other:?}"),
    }
    assert!(error
        .to_string()
        .starts_with(&format!("cannot read {}: ", path.display())));
    assert!(error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .is_some());
}
