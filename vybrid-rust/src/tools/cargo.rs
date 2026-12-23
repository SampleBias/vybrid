//! Structured `cargo` invocation for the agent (argv only; no shell).

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

use super::file_ops::normalize_path;

/// How `run_cargo` should ask Cargo/rustc to format compiler diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticFormat {
    Human,
    Json,
}

impl DiagnosticFormat {
    pub fn parse(value: Option<&str>) -> Self {
        match value
            .unwrap_or("human")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "json" | "json-diagnostic" | "json-diagnostics" => Self::Json,
            _ => Self::Human,
        }
    }
}

/// `check`, `test`, and `clippy` use the JSON summary unless the caller asks
/// for a format. Other subcommands stay on the human log.
pub fn default_diagnostic_format(subcommand: &str, requested: Option<&str>) -> DiagnosticFormat {
    if let Some(value) = requested {
        return DiagnosticFormat::parse(Some(value));
    }
    match subcommand {
        "check" | "test" | "clippy" => DiagnosticFormat::Json,
        _ => DiagnosticFormat::Human,
    }
}

fn subcommand_accepts_release(subcommand: &str) -> bool {
    matches!(
        subcommand,
        "build" | "check" | "test" | "run" | "bench" | "install" | "rustdoc"
    )
}

fn subcommand_accepts_json_diagnostics(subcommand: &str) -> bool {
    matches!(
        subcommand,
        "build" | "check" | "clippy" | "doc" | "rustdoc" | "test"
    )
}

/// Build argv passed to the `cargo` executable (everything after `cargo` on the command line).
/// Used by tests and [`run_cargo`].
#[allow(dead_code)]
pub fn cargo_executable_args(
    subcommand: &str,
    release: bool,
    package: Option<&str>,
    manifest_path: Option<&str>,
    extra_args: &[String],
) -> Vec<String> {
    cargo_executable_args_with_diagnostics(
        subcommand,
        release,
        package,
        manifest_path,
        extra_args,
        DiagnosticFormat::Human,
    )
}

/// Build argv with optional machine-readable compiler diagnostics.
pub fn cargo_executable_args_with_diagnostics(
    subcommand: &str,
    release: bool,
    package: Option<&str>,
    manifest_path: Option<&str>,
    extra_args: &[String],
    diagnostic_format: DiagnosticFormat,
) -> Vec<String> {
    let mut args = vec!["--color".to_string(), "never".to_string()];
    args.push(subcommand.to_string());
    if diagnostic_format == DiagnosticFormat::Json
        && subcommand_accepts_json_diagnostics(subcommand)
    {
        args.push("--message-format=json".to_string());
    }
    if release && subcommand_accepts_release(subcommand) {
        args.push("--release".to_string());
    }
    if let Some(p) = package {
        if !p.is_empty() {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
    }
    if let Some(m) = manifest_path {
        if !m.is_empty() {
            args.push("--manifest-path".to_string());
            args.push(m.to_string());
        }
    }
    args.extend(extra_args.iter().cloned());
    args
}

fn default_timeout(subcommand: &str) -> Duration {
    match subcommand {
        "check" | "metadata" => Duration::from_secs(300),
        "test" | "bench" => Duration::from_secs(900),
        _ => Duration::from_secs(600),
    }
}

#[cfg(test)]
fn truncate_combined_output(combined: &str, max_bytes: usize) -> String {
    super::output::truncate_utf8_middle(combined, max_bytes, "Output")
}

fn summarize_json_diagnostics(json_lines: &str) -> Option<String> {
    let mut primary = Vec::new();
    let mut notes = Vec::new();
    let mut seen_codes = BTreeSet::new();
    let mut seen_entries = BTreeSet::new();

    for line in json_lines.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(message) = v.get("message") else {
            continue;
        };
        let level = message
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("diagnostic");
        if !matches!(level, "error" | "warning") {
            continue;
        }

        let code = message
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str);
        if let Some(code) = code {
            seen_codes.insert(code.to_string());
        }
        let text = message
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("compiler diagnostic");

        let mut location = None;
        let mut own_notes = Vec::new();
        if let Some(spans) = message.get("spans").and_then(Value::as_array) {
            for span in spans {
                if span
                    .get("is_primary")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    let file = span.get("file_name").and_then(Value::as_str).unwrap_or("");
                    let line = span.get("line_start").and_then(Value::as_u64).unwrap_or(0);
                    let col = span
                        .get("column_start")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if !file.is_empty() {
                        location = Some(format!("{file}:{line}:{col}"));
                    }
                    if let Some(label) = span.get("label").and_then(Value::as_str) {
                        if !label.is_empty() {
                            own_notes.push(format!("- span note: {label}"));
                        }
                    }
                    if let Some(replacement) =
                        span.get("suggested_replacement").and_then(Value::as_str)
                    {
                        own_notes.push(format!("- suggested replacement: `{replacement}`"));
                    }
                    break;
                }
            }
        }

        let code_text = code.map(|c| format!(" [{c}]")).unwrap_or_default();
        let loc_text = location.map(|l| format!(" at {l}")).unwrap_or_default();
        let entry = format!("- {level}{code_text}{loc_text}: {text}");
        // `--all-targets` compiles a library once per target, and every build
        // reports the same diagnostic.
        if !seen_entries.insert(entry.clone()) {
            continue;
        }
        primary.push(entry);

        if let Some(children) = message.get("children").and_then(Value::as_array) {
            for child in children.iter().take(4) {
                let child_level = child.get("level").and_then(Value::as_str).unwrap_or("note");
                let child_text = child
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !child_text.is_empty() {
                    own_notes.push(format!("- {child_level}: {child_text}"));
                }
            }
        }
        notes.extend(own_notes);
    }

    if primary.is_empty() && notes.is_empty() {
        return None;
    }

    primary.truncate(12);
    notes.truncate(20);

    let mut summary = String::from("Rust diagnostic summary:\n");
    if !seen_codes.is_empty() {
        summary.push_str(&format!(
            "Error/warning codes: {}\n\n",
            seen_codes.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !primary.is_empty() {
        summary.push_str("Primary errors and warnings:\n");
        summary.push_str(&primary.join("\n"));
        summary.push_str("\n\n");
    }
    if !notes.is_empty() {
        summary.push_str("Helpful notes and suggestions:\n");
        summary.push_str(&notes.join("\n"));
        summary.push('\n');
    }
    Some(summary)
}

/// Run `cargo` with structured arguments; captures stdout and stderr, waits for exit.
#[allow(dead_code)] // Public library convenience API; CLI supplies its configured output store.
pub async fn run_cargo(
    subcommand: &str,
    release: bool,
    package: Option<&str>,
    manifest_path: Option<&str>,
    extra_args: &[String],
    working_directory: Option<&str>,
    diagnostic_format: DiagnosticFormat,
) -> Result<String> {
    run_cargo_with_store(
        subcommand,
        release,
        package,
        manifest_path,
        extra_args,
        working_directory,
        diagnostic_format,
        &super::output::ToolOutputStore::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_cargo_with_store(
    subcommand: &str,
    release: bool,
    package: Option<&str>,
    manifest_path: Option<&str>,
    extra_args: &[String],
    working_directory: Option<&str>,
    diagnostic_format: DiagnosticFormat,
    store: &super::output::ToolOutputStore,
) -> Result<String> {
    run_cargo_report(
        subcommand,
        release,
        package,
        manifest_path,
        extra_args,
        working_directory,
        diagnostic_format,
        store,
    )
    .await
    .map(|(output, _)| output)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_cargo_report(
    subcommand: &str,
    release: bool,
    package: Option<&str>,
    manifest_path: Option<&str>,
    extra_args: &[String],
    working_directory: Option<&str>,
    diagnostic_format: DiagnosticFormat,
    store: &super::output::ToolOutputStore,
) -> Result<(String, std::process::ExitStatus)> {
    if subcommand.trim().is_empty() {
        return Err(anyhow!(
            "run_cargo: subcommand is required (e.g. check, build, test)"
        ));
    }

    let argv = cargo_executable_args_with_diagnostics(
        subcommand,
        release,
        package,
        manifest_path,
        extra_args,
        diagnostic_format,
    );
    let dur = default_timeout(subcommand);

    #[cfg(unix)]
    let guarded = crate::process_tree::CANCELLATION.try_with(|_| ()).is_ok();
    #[cfg(not(unix))]
    let guarded = false;
    let mut cmd = if guarded {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--mesh-cargo")
            .env("TOKIO_WORKER_THREADS", "1")
            .stdin(std::process::Stdio::piped());
        crate::process_tree::strip_credentials(&mut cmd);
        cmd
    } else {
        let mut cmd = Command::new("cargo");
        cmd.stdin(super::child_stdin());
        cmd
    };
    cmd.args(&argv);
    cmd.env("CARGO_TERM_COLOR", "never");
    cmd.env("TERM", "dumb");
    cmd.kill_on_drop(true);

    if let Some(dir) = working_directory {
        let normalized = normalize_path(dir);
        if !Path::new(&normalized).exists() {
            return Err(anyhow!(
                "run_cargo: working_directory does not exist: {}",
                normalized
            ));
        }
        cmd.current_dir(&normalized);
    }

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("run_cargo: failed to spawn cargo: {}", e))?;
    // Child::wait closes stdin. Keep our end alive until this call returns.
    let _guard_pipe = child.stdin.take();
    let run = async {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("run_cargo: stdout was not piped"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("run_cargo: stderr was not piped"))?;

        let (out, err, status) = tokio::try_join!(
            super::output::capture_pipe(
                stdout,
                store.clone(),
                "cargo-stdout",
                diagnostic_format == DiagnosticFormat::Json
            ),
            super::output::capture_pipe(stderr, store.clone(), "cargo-stderr", false),
            async { child.wait().await.map_err(anyhow::Error::from) }
        )?;

        Ok::<_, anyhow::Error>((out, err, status))
    };

    let result = tokio::select! {
        task = timeout(dur, run) => task.map_err(|_|anyhow!("run_cargo: timed out after {:?} (subcommand: {})",dur,subcommand)).and_then(|r|r),
        _ = crate::process_tree::cancelled() => Err(anyhow!("cargo {subcommand} cancelled")),
    };
    let (output, error_output, status) = match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(pid) = child.id() {
                crate::process_tree::kill(pid).await;
            }
            let _ = child.kill().await;
            return Err(error);
        }
    };

    let exit_code = status.code().unwrap_or(-1);
    let mut combined = String::new();
    let diagnostic_summary = if diagnostic_format == DiagnosticFormat::Json {
        summarize_json_diagnostics(&output.diagnostic_lines)
    } else {
        None
    };
    if let Some(summary) = diagnostic_summary {
        combined.push_str(&summary);
        combined.push('\n');
    }
    let stdout_text = if diagnostic_format == DiagnosticFormat::Json {
        let mut text = output.plain_text;
        if let Some(path) = &output.artifact {
            text.push_str(&format!(
                "\nRaw Cargo output: `{}` ({} bytes; use read_file ranges)\n",
                path.display(),
                output.bytes
            ));
        }
        if output.diagnostics_omitted {
            text.push_str("[Diagnostic collection was bounded; inspect the raw Cargo output for omitted diagnostics.]\n");
        }
        text
    } else {
        output.text
    };
    if !stdout_text.is_empty() {
        combined.push_str("Stdout:\n");
        combined.push_str(&stdout_text);
    }
    if !error_output.text.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str("Stderr:\n");
        combined.push_str(&error_output.text);
    }
    if combined.is_empty() {
        combined = format!("Command completed with exit code {}", exit_code);
    } else {
        combined.push_str(&format!("\nExit code: {}", exit_code));
    }

    if !status.success() {
        combined = format!("Command failed (exit code {})\n{}", exit_code, combined);
    }

    Ok((combined, status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_argv_check_minimal() {
        let a = cargo_executable_args("check", false, None, None, &[]);
        assert_eq!(
            a,
            vec!["--color", "never", "check"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn cargo_argv_release_and_package() {
        let a = cargo_executable_args("test", true, Some("my-crate"), None, &[]);
        assert_eq!(
            a,
            vec!["--color", "never", "test", "--release", "-p", "my-crate",]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn cargo_argv_manifest_and_extra() {
        let extra = vec!["--no-run".into(), "--".into(), "nocapture".into()];
        let a = cargo_executable_args("test", false, None, Some("/tmp/proj/Cargo.toml"), &extra);
        assert!(a.iter().any(|s| s == "--manifest-path"));
        assert!(a.iter().any(|s| s == "/tmp/proj/Cargo.toml"));
        let n = a.len();
        assert_eq!(&a[n - 3..], &extra[..]);
    }

    #[test]
    fn fmt_skips_release() {
        let a = cargo_executable_args("fmt", true, None, None, &[]);
        assert_eq!(
            a,
            vec!["--color", "never", "fmt"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compiler_subcommands_default_to_the_json_summary() {
        for subcommand in ["check", "test", "clippy"] {
            let format = default_diagnostic_format(subcommand, None);
            let args =
                cargo_executable_args_with_diagnostics(subcommand, false, None, None, &[], format);
            assert!(
                args.iter().any(|arg| arg == "--message-format=json"),
                "{subcommand}"
            );
        }
        for subcommand in ["fmt", "build"] {
            let format = default_diagnostic_format(subcommand, None);
            let args =
                cargo_executable_args_with_diagnostics(subcommand, false, None, None, &[], format);
            assert!(
                args.iter().all(|arg| arg != "--message-format=json"),
                "{subcommand}"
            );
        }
        let human = cargo_executable_args_with_diagnostics(
            "check",
            false,
            None,
            None,
            &[],
            default_diagnostic_format("check", Some("human")),
        );
        assert!(human.iter().all(|arg| arg != "--message-format=json"));
        let json = cargo_executable_args_with_diagnostics(
            "check",
            false,
            None,
            None,
            &[],
            default_diagnostic_format("check", Some("json")),
        );
        assert!(json.iter().any(|arg| arg == "--message-format=json"));
    }

    #[test]
    fn json_summary_keeps_the_primary_span() {
        let line = r#"{"reason":"compiler-message","message":{"level":"error","message":"borrow","code":{"code":"E0502"},"spans":[{"file_name":"src/lib.rs","line_start":4,"column_start":5,"is_primary":true,"label":"here"}]}}"#;
        let summary = summarize_json_diagnostics(line).unwrap();
        assert!(summary.contains("Rust diagnostic summary"));
        assert!(summary.contains("src/lib.rs:4:5"));
        assert!(summary.contains("E0502"));
    }

    fn diagnostic(target: &str, line: u32, message: &str) -> String {
        format!(
            r#"{{"reason":"compiler-message","target":{{"kind":["{target}"]}},"message":{{"level":"error","message":"{message}","code":{{"code":"E0502"}},"spans":[{{"file_name":"src/lib.rs","line_start":{line},"column_start":5,"is_primary":true,"label":"here"}}],"children":[{{"level":"help","message":"clone it"}}]}}}}"#
        )
    }

    #[test]
    fn json_summary_reports_a_diagnostic_once_across_targets() {
        let lines = [
            diagnostic("lib", 4, "borrow"),
            diagnostic("test", 4, "borrow"),
            diagnostic("lib", 9, "borrow"),
        ]
        .join("\n");
        let summary = summarize_json_diagnostics(&lines).unwrap();
        let count = |needle: &str| summary.matches(needle).count();
        assert_eq!(count("- error [E0502] at src/lib.rs:4:5: borrow"), 1);
        assert_eq!(count("- error [E0502] at src/lib.rs:9:5: borrow"), 1);
        assert_eq!(count("- span note: here"), 2);
        assert_eq!(count("- help: clone it"), 2);
    }

    #[test]
    fn repeated_diagnostics_do_not_use_up_the_summary_limit() {
        let shared = (1..=8).map(|line| diagnostic("lib", line, "shared"));
        let repeated = (1..=8).map(|line| diagnostic("test", line, "shared"));
        let test_only = (1..=6).map(|line| diagnostic("test", line, "test only"));
        let lines = shared
            .chain(repeated)
            .chain(test_only)
            .collect::<Vec<_>>()
            .join("\n");
        let summary = summarize_json_diagnostics(&lines).unwrap();
        assert_eq!(summary.matches(": shared").count(), 8);
        assert_eq!(summary.matches(": test only").count(), 4);
    }

    #[test]
    fn run_cargo_schema_requires_subcommand() {
        let tool = crate::tools::definitions::get_all_tools()
            .iter()
            .find(|tool| tool.function.name == "run_cargo")
            .unwrap();
        let required = tool.function.parameters["required"].as_array().unwrap();
        assert!(required.iter().any(|value| value == "subcommand"));
    }

    #[test]
    fn json_diagnostics_adds_message_format_for_check() {
        let a = cargo_executable_args_with_diagnostics(
            "check",
            false,
            None,
            None,
            &[],
            DiagnosticFormat::Json,
        );
        assert!(a.iter().any(|arg| arg == "--message-format=json"));
    }

    #[test]
    fn truncate_keeps_tail() {
        let s: String = (0..1000).map(|_| 'x').collect();
        let t = truncate_combined_output(&s, 100);
        assert!(t.contains("truncated"));
        assert!(t.len() <= s.len());
        assert!(t.ends_with('x'));
    }

    #[tokio::test]
    async fn run_cargo_json_reports_moved_value_error() {
        let root =
            std::env::temp_dir().join(format!("vybrid-run-cargo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"vybrid_cargo_test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn moved_value() { let s = String::from(\"x\"); let _a = s; let _b = s; }\n",
        )
        .unwrap();

        let output = run_cargo_with_store(
            "check",
            false,
            None,
            None,
            &[],
            Some(root.to_str().unwrap()),
            DiagnosticFormat::Json,
            &super::super::output::ToolOutputStore::new(&root),
        )
        .await
        .unwrap();

        let _ = std::fs::remove_dir_all(&root);
        assert!(output.contains("Rust diagnostic summary"));
        assert!(output.contains("E0382"));
    }
}
