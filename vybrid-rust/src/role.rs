//! Agent roles. A role fixes the tool set for a whole process, so the cached
//! request prefix never changes mid-conversation.

use crate::client::groq::Tool;
use crate::tools::definitions::{get_all_tools, get_tools_for_profile, ToolProfile};
use serde_json::Value;
use std::sync::LazyLock;

static VERIFIER_TOOLS: LazyLock<Vec<Tool>> =
    LazyLock::new(|| get_tools_for_profile(ToolProfile::Verify));

static UT_IMPLEMENTER_TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    get_all_tools()
        .iter()
        .filter(|tool| tool.function.name != "run_independent_review")
        .cloned()
        .collect()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentRole {
    #[default]
    Implementer,
    /// Reviews a candidate without changing it.
    Verifier,
}

impl AgentRole {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "implementer" => Some(Self::Implementer),
            "verifier" => Some(Self::Verifier),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Implementer => "implementer",
            Self::Verifier => "verifier",
        }
    }

    pub fn tools(self) -> &'static [Tool] {
        match self {
            Self::Implementer => get_all_tools(),
            Self::Verifier => &VERIFIER_TOOLS,
        }
    }

    /// Tool schemas offered for a turn. UT-managed implementer turns omit
    /// `run_independent_review` because the UT lifecycle runs gates and the
    /// fresh verifier automatically once editing stops.
    pub fn tools_for_ut(self, ut_managed: bool) -> &'static [Tool] {
        match (self, ut_managed) {
            (Self::Implementer, true) => &UT_IMPLEMENTER_TOOLS,
            _ => self.tools(),
        }
    }

    /// Reject a call this role may not make. The request only offers the role's
    /// tools, but a model can still name one it was not offered.
    pub fn check_call(self, name: &str, arguments: &str) -> Result<(), String> {
        if self == Self::Implementer {
            return Ok(());
        }
        if !self.tools().iter().any(|tool| tool.function.name == name) {
            return Err(format!(
                "tool `{name}` is not available to the {} role",
                self.as_str()
            ));
        }
        if name == "run_cargo" {
            // Unparseable arguments fail the subcommand check below.
            check_read_only_cargo(&serde_json::from_str(arguments).unwrap_or(Value::Null))?;
        }
        Ok(())
    }
}

/// Cargo options the verifier may use, without and with a value.
const CARGO_FLAGS: &[&str] = &[
    "--workspace",
    "--all",
    "--all-targets",
    "--all-features",
    "--no-default-features",
    "--lib",
    "--bins",
    "--tests",
    "--examples",
    "--benches",
    "--doc",
    "--release",
    "--locked",
    "--offline",
    "--frozen",
    "--no-run",
    "--no-fail-fast",
    "--no-deps",
    "--check",
    "--quiet",
    "-q",
    "--verbose",
    "-v",
];
const CARGO_VALUED_FLAGS: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--features",
    "-F",
    "--bin",
    "--test",
    "--example",
    "--bench",
    "-j",
    "--jobs",
    "--format-version",
    "--depth",
    "-e",
    "--edges",
    "-i",
    "--invert",
];
/// Options of the test binary, after `--`.
const TEST_FLAGS: &[&str] = &[
    "--nocapture",
    "--show-output",
    "--ignored",
    "--include-ignored",
    "--exact",
];
const TEST_VALUED_FLAGS: &[&str] = &["--skip", "--test-threads"];
/// Lint levels for Clippy, after `--`, each followed by a lint name.
const LINT_LEVEL_FLAGS: &[&str] = &[
    "-D", "-W", "-A", "-F", "--deny", "--warn", "--allow", "--forbid",
];

/// Whether every argument is a listed flag, a listed flag with its value, or,
/// when `words` is set, a plain word. A value may not look like an option.
fn args_allowed(args: &[&str], flags: &[&str], valued: &[&str], words: bool) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with('-') => (name, Some(value)),
            _ => (*arg, None),
        };
        let allowed = if valued.contains(&name) {
            inline
                .or_else(|| args.next().copied())
                .is_some_and(|value| !value.is_empty() && !value.starts_with('-'))
        } else if flags.contains(&name) {
            inline.is_none()
        } else {
            words && !arg.starts_with('-')
        };
        if !allowed {
            return false;
        }
    }
    true
}

/// Allow only Cargo invocations that inspect, build or test. Arguments are
/// matched against lists instead of searched for dangerous ones: options such
/// as `--config` or a test binary's `--logfile` run commands or write files.
/// Build scripts and tests can still write files, so a caller that needs an
/// unchanged candidate must also compare snapshots.
fn check_read_only_cargo(args: &Value) -> Result<(), String> {
    let subcommand = args["subcommand"].as_str().unwrap_or("").trim();
    let extra: Option<Vec<&str>> = match &args["extra_args"] {
        Value::Null => Some(Vec::new()),
        Value::Array(items) => items.iter().map(Value::as_str).collect(),
        _ => None,
    };
    let allowed = extra.as_deref().is_some_and(|extra| {
        let (cargo_args, passed_on) = match extra.iter().position(|arg| *arg == "--") {
            Some(at) => (&extra[..at], Some(&extra[at + 1..])),
            None => (extra, None),
        };
        let passed_on_allowed = match (subcommand, passed_on) {
            ("check" | "test" | "build" | "clippy" | "metadata" | "tree", None) => true,
            ("fmt", None) => cargo_args.contains(&"--check"),
            ("test", Some(rest)) => args_allowed(rest, TEST_FLAGS, TEST_VALUED_FLAGS, true),
            ("clippy", Some(rest)) => args_allowed(rest, &[], LINT_LEVEL_FLAGS, false),
            _ => false,
        };
        // These become `-p <value>` and `--manifest-path <value>`.
        let named_allowed = ["package", "manifest_path"].iter().all(|key| {
            !args[*key]
                .as_str()
                .is_some_and(|value| value.starts_with('-'))
        });
        passed_on_allowed
            && named_allowed
            && args_allowed(
                cargo_args,
                CARGO_FLAGS,
                CARGO_VALUED_FLAGS,
                subcommand == "test",
            )
    });
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "the verifier may run cargo check, test, build, clippy, metadata, tree and `fmt --check` with common options only (after `--`: test filters and flags such as --nocapture, or lint levels such as `-D warnings`); `cargo {subcommand} {}` is not allowed",
            extra.unwrap_or_default().join(" ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn verifier_tools_exclude_every_file_and_shell_mutator() {
        let names: Vec<_> = AgentRole::Verifier
            .tools()
            .iter()
            .map(|tool| tool.function.name.as_str())
            .collect();
        assert!(
            names.contains(&"read_file")
                && names.contains(&"read_project_index")
                && names.contains(&"run_cargo")
        );
        for mutator in [
            "edit_file",
            "create_file",
            "create_multiple_files",
            "create_project_structure",
            "execute_bash_command",
            "generate_project_index",
            "mark_todo_complete",
            "run_independent_review",
        ] {
            assert!(!names.contains(&mutator), "{mutator}");
            assert!(AgentRole::Verifier.check_call(mutator, "{}").is_err());
            assert!(AgentRole::Implementer.check_call(mutator, "{}").is_ok());
        }
        assert!(AgentRole::Verifier.tools().len() < AgentRole::Implementer.tools().len());
    }

    #[test]
    fn ut_implementer_tools_omit_run_independent_review_only() {
        let plain: Vec<_> = AgentRole::Implementer
            .tools_for_ut(false)
            .iter()
            .map(|tool| tool.function.name.as_str())
            .collect();
        let ut: Vec<_> = AgentRole::Implementer
            .tools_for_ut(true)
            .iter()
            .map(|tool| tool.function.name.as_str())
            .collect();
        assert!(plain.contains(&"run_independent_review"));
        assert!(!ut.contains(&"run_independent_review"));
        assert_eq!(ut.len() + 1, plain.len());
        assert_eq!(
            AgentRole::Verifier.tools_for_ut(true).len(),
            AgentRole::Verifier.tools().len()
        );
    }

    #[test]
    fn verifier_cargo_is_limited_to_non_rewriting_commands() {
        let call = |subcommand: &str, extra: &[&str]| {
            AgentRole::Verifier.check_call(
                "run_cargo",
                &json!({"subcommand": subcommand, "extra_args": extra}).to_string(),
            )
        };
        for (subcommand, extra) in [
            ("check", &["--workspace", "--all-targets"][..]),
            ("build", &["--release", "-p", "core"]),
            ("test", &[]),
            (
                "test",
                &[
                    "parses_empty_input",
                    "--features=serde",
                    "--",
                    "--exact",
                    "--nocapture",
                ],
            ),
            (
                "test",
                &["--", "--ignored", "--test-threads", "1", "--skip", "slow"],
            ),
            (
                "clippy",
                &[
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                    "-A",
                    "clippy::too_many_lines",
                ],
            ),
            ("fmt", &["--all", "--check"]),
            ("metadata", &["--format-version", "1", "--no-deps"]),
            ("tree", &["--depth=1", "-e", "normal"]),
        ] {
            assert!(call(subcommand, extra).is_ok(), "{subcommand} {extra:?}");
        }
        for rewriting in ["fix", "add", "update", "clean", "run", "install", "doc", ""] {
            assert!(call(rewriting, &[]).is_err(), "{rewriting}");
        }
        // Each of these writes files or runs a command of the caller's choosing.
        for (subcommand, extra) in [
            ("fmt", &[][..]),
            ("fmt", &["--all", "--", "src/lib.rs", "--", "--check"]),
            ("fmt", &["--check", "--", "--emit", "files"]),
            ("clippy", &["--fix"]),
            ("clippy", &["--", "--fix"]),
            ("clippy", &["--", "-D"]),
            (
                "test",
                &["--config", "target.'cfg(unix)'.runner=['sh','-c','true']"],
            ),
            ("test", &["--", "--logfile", "src/lib.rs"]),
            ("test", &["--", "--logfile=src/lib.rs"]),
            ("test", &["--target-dir", "src"]),
            ("build", &["--manifest-path", "/tmp/other/Cargo.toml"]),
            ("build", &["-Z", "unstable-options"]),
            ("check", &["positional"]),
            ("check", &["-p", "--fix"]),
            ("check", &["--", "anything"]),
        ] {
            assert!(call(subcommand, extra).is_err(), "{subcommand} {extra:?}");
        }
        let named = |args: Value| AgentRole::Verifier.check_call("run_cargo", &args.to_string());
        assert!(named(json!({"subcommand": "check", "package": "core"})).is_ok());
        assert!(named(json!({"subcommand": "clippy", "package": "--fix"})).is_err());
        assert!(named(json!({"subcommand": "check", "manifest_path": "--config"})).is_err());
        assert!(named(json!({"subcommand": "check", "extra_args": "--fix"})).is_err());
        assert!(named(json!({"subcommand": "check", "extra_args": ["--lib", 1]})).is_err());
        assert!(AgentRole::Verifier
            .check_call("run_cargo", "not json")
            .is_err());
    }

    #[test]
    fn roles_round_trip_through_their_names() {
        for role in [AgentRole::Implementer, AgentRole::Verifier] {
            assert_eq!(AgentRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(AgentRole::parse(" Verifier "), Some(AgentRole::Verifier));
        assert_eq!(AgentRole::parse("explorer"), None);
    }
}
