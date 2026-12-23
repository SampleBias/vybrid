//! End-to-end tests of `vybrid run` against a scripted local provider.
//!
//! Each test starts the real binary with its own home directory. The lifecycle
//! tests run real Cargo gates on a small generated crate and a real verifier process.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use vybrid::lifecycle::VERIFIER_SYSTEM_PROMPT;

#[cfg(target_os = "linux")]
mod mesh;

const USAGE_PER_REQUEST: u64 = 120;

const BASELINE_LIB: &str = "\
/// Returns the larger of two values.
pub fn larger(a: i32, b: i32) -> i32 {
    a.max(b)
}
";

/// Passes fmt, check and clippy; its test fails because the upper bound is wrong.
const BUGGY_LIB: &str = "\
/// Returns the larger of two values.
pub fn larger(a: i32, b: i32) -> i32 {
    a.max(b)
}

/// Clamps a value to the range 0 to 100.
pub fn clamp_percent(value: i32) -> u8 {
    value.clamp(0, 10) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_to_the_percent_range() {
        assert_eq!(clamp_percent(-5), 0);
        assert_eq!(clamp_percent(250), 100);
    }
}
";

/// `BUGGY_LIB` with the bound corrected: passes all four gates.
fn fixed_lib() -> &'static str {
    BUGGY_LIB.replace("clamp(0, 10)", "clamp(0, 100)").leak()
}

/// Passes all four gates. Its ignored test writes a file into the project,
/// which the gates never run and a verifier may.
fn lib_with_a_writing_test() -> &'static str {
    format!(
        "{BASELINE_LIB}
#[cfg(test)]
mod tests {{
    #[test]
    #[ignore]
    fn writes_a_file() {{
        std::fs::write(\"written_by_a_test.txt\", \"x\").unwrap();
    }}
}}
"
    )
    .leak()
}

/// Passes all four gates. Its ignored test, which the gates never run and a
/// verifier may, records the test process's ID and then outlasts the verifier.
#[cfg(unix)]
fn lib_with_a_waiting_test() -> &'static str {
    format!(
        "{BASELINE_LIB}
#[cfg(test)]
mod tests {{
    #[test]
    #[ignore]
    fn waits() {{
        let record = std::env::var(\"VYBRID_E2E_TEST_PROCESS\").unwrap();
        std::fs::write(record, std::process::id().to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }}
}}
"
    )
    .leak()
}

enum Reply {
    Delta(Value),
    Length(&'static str),
    TruncatedTool(&'static str, Value),
    Deferred(Arc<std::sync::atomic::AtomicBool>, &'static str),
    Text(&'static str),
    Tool(&'static str, Value),
    /// Hold the request open for this long, then drop it without an answer.
    Stall(std::time::Duration),
}

fn write_lib(content: &str) -> Reply {
    Reply::Tool(
        "create_file",
        json!({"path": "src/lib.rs", "content": content}),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Agent {
    Implementer,
    Verifier,
}

/// A local OpenAI-compatible endpoint that answers each agent from its own script.
struct Provider {
    base_url: String,
    requests: Arc<Mutex<Vec<(Agent, Value)>>>,
}

impl Provider {
    fn start(implementer: Vec<Reply>, verifier: Vec<Reply>) -> Self {
        let mut implementer = VecDeque::from(implementer);
        let mut verifier = VecDeque::from(verifier);
        Self::scripted(move |agent, _| match agent {
            Agent::Implementer => implementer.pop_front(),
            Agent::Verifier => verifier.pop_front(),
        })
    }

    fn scripted(mut respond: impl FnMut(Agent, &Value) -> Option<Reply> + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for (number, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let Some(request) = read_json_request(&mut stream) else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                };
                let agent = if request["messages"][0]["content"] == VERIFIER_SYSTEM_PROMPT {
                    Agent::Verifier
                } else {
                    Agent::Implementer
                };
                let reply = respond(agent, &request);
                seen.lock().unwrap().push((agent, request));
                let (status, content_type, body) = match reply {
                    Some(Reply::Stall(time)) => {
                        // Other mesh slots must still be able to reach the provider.
                        std::thread::spawn(move || {
                            std::thread::sleep(time);
                            drop(stream);
                        });
                        continue;
                    }
                    Some(ref reply) => ("200 OK", "text/event-stream", sse(reply, number)),
                    None => (
                        "400 Bad Request",
                        "application/json",
                        json!({"error": {"message": "the scripted provider has no reply left"}})
                            .to_string(),
                    ),
                };
                let mut write = move || {
                    let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                };
                if let Some(Reply::Deferred(release, _)) = reply {
                    std::thread::spawn(move || {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(8);
                        while !release.load(std::sync::atomic::Ordering::Relaxed)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        write();
                    });
                } else {
                    write();
                }
            }
        });
        Self { base_url, requests }
    }

    fn requests(&self, agent: Agent) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(sender, _)| *sender == agent)
            .map(|(_, request)| request.clone())
            .collect()
    }
}

fn read_json_request(stream: &mut TcpStream) -> Option<Value> {
    let mut request = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = stream.read(&mut buffer).ok()?;
        if count == 0 {
            return None;
        }
        request.extend_from_slice(&buffer[..count]);
        let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..end]).into_owned();
        let length: usize = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })?;
        if request.len() >= end + 4 + length {
            return serde_json::from_slice(&request[end + 4..end + 4 + length]).ok();
        }
    }
}

fn sse(reply: &Reply, number: usize) -> String {
    let (delta, finish) = match reply {
        Reply::Delta(delta) => (delta.clone(), "stop"),
        Reply::Length(text) => (json!({"content": text}), "length"),
        Reply::Text(text) | Reply::Deferred(_, text) => (json!({"content": text}), "stop"),
        Reply::Tool(name, arguments) | Reply::TruncatedTool(name, arguments) => (
            json!({"tool_calls": [{
                "index": 0,
                "id": format!("call_{number}"),
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            }]}),
            if matches!(reply, Reply::TruncatedTool(..)) {
                "length"
            } else {
                "tool_calls"
            },
        ),
        Reply::Stall(_) => unreachable!("a stalled request gets no reply"),
    };
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    let usage = json!({"choices": [], "usage": {
        "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": USAGE_PER_REQUEST,
    }});
    format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

/// A scratch home directory and project, removed when the test ends.
struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("vybrid-e2e-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        Self {
            root,
            home,
            project,
        }
    }

    /// A Cargo library crate, committed to a new git repository when `git` is set.
    fn with_crate(git: bool) -> Self {
        let sandbox = Self::new();
        let write = |path: &str, content: &str| {
            let path = sandbox.project.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("src/lib.rs", BASELINE_LIB);
        write(".gitignore", "/target\n");
        if git {
            for args in [
                vec!["init", "-q"],
                vec!["add", "-A"],
                vec![
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "baseline",
                ],
            ] {
                let status = Command::new("git")
                    .args(&args)
                    .current_dir(&sandbox.project)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?} failed");
            }
        }
        sandbox
    }

    fn report_path(&self) -> PathBuf {
        self.root.join("report.json")
    }

    fn lib(&self) -> String {
        std::fs::read_to_string(self.project.join("src/lib.rs")).unwrap()
    }

    fn command(&self, provider: Option<&Provider>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vybrid"));
        command
            .current_dir(&self.project)
            .env("HOME", &self.home)
            // Keeps the repository's own `.env` out of the run.
            .env("VYBRID_ROOT", &self.home)
            .env("VYBRID_RUST_LSP_ENABLED", "false")
            .env_remove("VYBRID_RUST_LSP_ROOT")
            .env("VYBRID_GROQ_JEV_ROUTING", "false")
            // Fixtures each own the target directory of their small test crate.
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("GROQ_API_KEY")
            .env_remove("VYBRID_GATES")
            .env_remove("VYBRID_AUTO_REVIEW")
            .env_remove("VYBRID_VERIFIER_MODEL")
            .env_remove("VYBRID_UT_MAX_REPAIRS")
            .env_remove("VYBRID_VERIFIER_TIMEOUT_SECS")
            .env_remove("VYBRID_MAX_TOOL_ROUNDS")
            .env_remove("VYBRID_PRELOAD_READS")
            .env_remove("VYBRID_PROJECT_ROOT")
            .stdin(Stdio::null());
        // Rustup finds its toolchains through the home directory replaced above.
        if let Some(real_home) = std::env::var_os("HOME").map(PathBuf::from) {
            for (name, directory) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
                if std::env::var_os(name).is_none() {
                    command.env(name, real_home.join(directory));
                }
            }
        }
        match provider {
            Some(provider) => command
                .env("VYBRID_LLM_PROVIDER", "lmstudio")
                .env("LM_STUDIO_BASE_URL", &provider.base_url)
                .env("LM_STUDIO_MODEL", "scripted-model"),
            None => command.env("VYBRID_LLM_PROVIDER", "groq"),
        };
        command
    }

    fn report(&self) -> Value {
        read_json(&self.report_path())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn read_json(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap()
}

fn run(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    // Shown only when the test fails.
    println!(
        "exit: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn run_with_input(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    println!(
        "exit: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn tool_names(request: &Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn last_message(request: &Value) -> &Value {
    request["messages"].as_array().unwrap().last().unwrap()
}

fn user_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn environment_settings_prefer_shell_then_project_then_global() {
    for (project_model, shell_model, expected) in [
        (Some("project-model"), None, "project-model"),
        (None, None, "global-model"),
        (Some("project-model"), Some("shell-model"), "shell-model"),
    ] {
        let sandbox = Sandbox::new();
        let provider = Provider::start(vec![Reply::Text("Done.")], vec![]);
        std::fs::create_dir_all(sandbox.home.join(".vybrid")).unwrap();
        std::fs::write(
            sandbox.home.join(".vybrid/.env"),
            "LM_STUDIO_MODEL=global-model\n",
        )
        .unwrap();
        if let Some(model) = project_model {
            std::fs::write(
                sandbox.home.join(".env"),
                format!("LM_STUDIO_MODEL={model}\n"),
            )
            .unwrap();
        }
        let mut command = sandbox.command(Some(&provider));
        command.env_remove("LM_STUDIO_MODEL");
        if let Some(model) = shell_model {
            command.env("LM_STUDIO_MODEL", model);
        }
        let output = run(command.args(["run", "Check configuration precedence."]));
        assert!(output.status.success());
        assert_eq!(provider.requests(Agent::Implementer)[0]["model"], expected);
    }
}

#[test]
fn usage_and_configuration_errors_exit_with_code_two() {
    let sandbox = Sandbox::new();
    let unknown_flag = run(sandbox.command(None).args(["run", "--bogus", "task"]));
    assert_eq!(unknown_flag.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown_flag.stderr).contains("Usage:"));

    let no_task = run(sandbox.command(None).arg("run"));
    assert_eq!(no_task.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&no_task.stderr).contains("no task given"));

    let report = sandbox.report_path();
    let no_provider = run(sandbox
        .command(None)
        .args(["run", "--report"])
        .arg(&report)
        .arg("task"));
    assert_eq!(no_provider.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&no_provider.stderr).contains("not configured"));
    assert!(!report.exists());

    let bad_gates = run(sandbox
        .command(None)
        .env("VYBRID_GATES", "fmt,lint")
        .args(["run", "task"]));
    assert_eq!(bad_gates.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_gates.stderr).contains("unknown gate `lint`"));

    // An option before `run` must not start a session that waits for input.
    let misplaced = run(sandbox.command(None).args(["--ut", "run", "task"]));
    assert_eq!(misplaced.status.code(), Some(2));
    let help = run(sandbox.command(None).args(["run", "--help"]));
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Run options:"));

    // A report that cannot be written is found before any tokens are spent.
    let provider = Provider::start(vec![Reply::Text("Done.")], vec![]);
    std::fs::write(sandbox.root.join("file"), "").unwrap();
    let unwritable = run(sandbox
        .command(Some(&provider))
        .args(["run", "--report"])
        .arg(sandbox.root.join("file/report.json"))
        .arg("task"));
    assert_eq!(unwritable.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unwritable.stderr).contains("cannot be written"));
    assert!(provider.requests(Agent::Implementer).is_empty());
}

#[test]
fn run_reports_the_final_message_and_token_ledger() {
    let sandbox = Sandbox::new();
    let provider = Provider::start(
        vec![
            Reply::Tool(
                "create_file",
                json!({"path": "note.txt", "content": "hello\n"}),
            ),
            Reply::Text("Created note.txt."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--report"])
        .arg(sandbox.report_path())
        .arg("Create note.txt containing hello."));

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(sandbox.project.join("note.txt")).unwrap(),
        "hello\n"
    );
    let report = sandbox.report();
    assert_eq!(report["schema"], 1);
    assert_eq!(report["role"], "implementer");
    assert_eq!(report["provider"], "lmstudio");
    assert_eq!(report["model"], "scripted-model");
    assert_eq!(report["status"], "completed");
    assert_eq!(report["error"], Value::Null);
    assert_eq!(report["final_message"], "Created note.txt.");
    assert_eq!(report["lifecycle"], Value::Null);
    let ledger = &report["ledger"];
    assert_eq!(ledger["requests"], 2);
    assert_eq!(ledger["usage_missing_requests"], 0);
    assert_eq!(ledger["prompt_tokens"], 200);
    assert_eq!(ledger["completion_tokens"], 40);
    assert_eq!(ledger["total_tokens"], 2 * USAGE_PER_REQUEST);
    assert_eq!(report["tokens_all_agents"], 2 * USAGE_PER_REQUEST);
    assert_eq!(ledger["tool_calls"], 1);
    assert_eq!(ledger["tool_failures"], 0);
    assert_eq!(ledger["tools"]["create_file"]["calls"], 1);

    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    assert!(tool_names(&requests[0]).contains(&"edit_file"));
    // The request prefix must not change between rounds, or the provider's prompt cache misses.
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(requests[0]["messages"][0], requests[1]["messages"][0]);
    assert!(user_text(&requests[0]).contains("Create note.txt containing hello."));
}

#[test]
fn a_provider_error_is_reported_and_exits_with_code_one() {
    let sandbox = Sandbox::new();
    let provider = Provider::start(vec![], vec![]);
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--report"])
        .arg(sandbox.report_path())
        .arg("Do anything."));

    assert_eq!(output.status.code(), Some(1));
    let report = sandbox.report();
    assert_eq!(report["status"], "error");
    assert!(report["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty()));
    assert_eq!(report["final_message"], Value::Null);
}

#[test]
fn completion_limit_is_bounded_and_never_executes_a_cut_off_tool() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::start(
        vec![
            Reply::TruncatedTool(
                "create_file",
                json!({"path": "never.txt", "content": "unsent payload"}),
            ),
            Reply::Length("partial answer"),
            Reply::Text("An unwanted third attempt."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--model", "pinned", "--report"])
        .arg(sandbox.report_path())
        .arg("Write a note."));
    assert_eq!(output.status.code(), Some(1));
    let report = sandbox.report();
    assert!(report["error"]
        .as_str()
        .unwrap()
        .contains("VYBRID_MAX_COMPLETION_TOKENS"));
    assert_eq!(report["final_message"], Value::Null);
    assert_eq!(report["ledger"]["tool_calls"], 0);
    assert_eq!(report["ledger"]["total_tokens"], 2 * USAGE_PER_REQUEST);
    assert!(!sandbox.project.join("never.txt").exists());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r["model"] == "pinned"));
    assert!(!requests[1]["messages"]
        .to_string()
        .contains("unsent payload"));
    assert!(user_text(&requests[1]).contains("Write a note."));
    assert!(last_message(&requests[1])["content"]
        .as_str()
        .unwrap()
        .contains("one small complete tool call"));
}

#[test]
fn a_smaller_final_response_keeps_progress_and_the_tool_limit() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::start(
        vec![
            Reply::Tool("read_file", json!({"file_path": "src/lib.rs"})),
            Reply::Length("unfinished draft"),
            Reply::Text("Read the library."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--max-rounds", "1", "--report"])
        .arg(sandbox.report_path())
        .arg("Inspect the crate."));
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(sandbox.report()["final_message"], "Read the library.");
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 3);
    let retry = &requests[2];
    assert!(retry["tools"].is_null());
    let messages = retry["messages"].as_array().unwrap();
    assert!(messages.starts_with(requests[1]["messages"].as_array().unwrap()));
    assert!(!retry["messages"].to_string().contains("unfinished draft"));
    assert!(last_message(retry)["content"]
        .as_str()
        .unwrap()
        .contains("No tools"));
}

#[test]
fn the_round_limit_ends_in_a_summary_without_prompting() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::start(
        vec![
            Reply::Tool("read_file", json!({"file_path": "src/lib.rs"})),
            Reply::Text("Read one file; nothing else was done."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--max-rounds", "1", "--report"])
        .arg(sandbox.report_path())
        .arg("Inspect the crate."));

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        sandbox.report()["final_message"],
        "Read one file; nothing else was done."
    );
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    assert!(last_message(&requests[1])["content"]
        .as_str()
        .unwrap()
        .contains("tool-round limit"));
}

#[test]
fn the_verifier_role_gets_a_fresh_context_and_cannot_change_files() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::start(
        vec![],
        vec![
            write_lib("// overwritten\n"),
            Reply::Tool(
                "execute_bash_command",
                json!({"command": "echo changed > src/lib.rs"}),
            ),
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "fmt", "extra_args": ["--all"]}),
            ),
            // Each of the next four passed an earlier filter and changed files.
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "clippy", "package": "--fix",
                    "extra_args": ["fixture", "--allow-dirty", "--allow-no-vcs"]}),
            ),
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "fmt",
                    "extra_args": ["--all", "--", "src/lib.rs", "--", "--check"]}),
            ),
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "test", "extra_args": ["--config",
                    "target.'cfg(unix)'.runner=['sh','-c','echo x > src/written.rs']"]}),
            ),
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "test", "extra_args": ["--", "--logfile", "src/lib.rs"]}),
            ),
            Reply::Text("VERDICT: BLOCKED\nSUMMARY: Nothing was reviewed."),
        ],
    );
    let output = run_with_input(
        sandbox
            .command(Some(&provider))
            .args(["run", "--role", "verifier", "--report"])
            .arg(sandbox.report_path()),
        "Review this candidate.",
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(sandbox.lib(), BASELINE_LIB);
    assert!(!sandbox.project.join("src/written.rs").exists());
    assert!(
        !sandbox.project.join("target").exists(),
        "no cargo command ran"
    );
    let report = sandbox.report();
    assert_eq!(report["role"], "verifier");
    assert_eq!(report["ledger"]["tool_calls"], 7);
    assert_eq!(report["ledger"]["tool_failures"], 7);

    let requests = provider.requests(Agent::Verifier);
    assert_eq!(requests.len(), 8);
    assert!(provider.requests(Agent::Implementer).is_empty());
    let tools = tool_names(&requests[0]);
    assert!(tools.contains(&"read_file") && tools.contains(&"run_cargo"));
    // The implementer is offered these, so their absence is the role's doing.
    let implementer = Provider::start(vec![Reply::Text("Nothing to do.")], vec![]);
    run(sandbox
        .command(Some(&implementer))
        .args(["run", "Do nothing."]));
    let implementer_requests = implementer.requests(Agent::Implementer);
    let implementer_tools = tool_names(&implementer_requests[0]);
    for forbidden in [
        "edit_file",
        "create_file",
        "create_multiple_files",
        "execute_bash_command",
    ] {
        assert!(!tools.contains(&forbidden), "{forbidden} was offered");
        assert!(implementer_tools.contains(&forbidden), "{forbidden}");
    }
    // Only the system prompt and the review request: no project context or memory.
    let first = requests[0]["messages"].as_array().unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[1]["content"], "Review this candidate.");
    for (index, request) in requests.iter().enumerate().skip(1) {
        let expected = if index <= 2 {
            "not available to the verifier role"
        } else {
            "is not allowed"
        };
        let result = last_message(request);
        assert_eq!(result["role"], "tool");
        assert!(
            result["content"].as_str().unwrap().contains(expected),
            "{result}"
        );
    }
}

#[test]
fn tool_commands_cannot_read_the_run_s_standard_input() {
    let sandbox = Sandbox::new();
    let input = sandbox.root.join("input.txt");
    std::fs::write(&input, "TEXT-ON-STDIN\n").unwrap();
    let provider = Provider::start(
        vec![
            Reply::Tool("execute_bash_command", json!({"command": "cat"})),
            Reply::Text("Done."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .stdin(std::fs::File::open(&input).unwrap())
        .args(["run", "Run cat."]));

    assert_eq!(output.status.code(), Some(0));
    let requests = provider.requests(Agent::Implementer);
    let result = last_message(&requests[1]);
    assert_eq!(result["role"], "tool");
    assert!(
        !result["content"]
            .as_str()
            .unwrap()
            .contains("TEXT-ON-STDIN"),
        "{result}"
    );
}

#[test]
fn lifecycle_repairs_a_failing_gate_then_accepts_on_a_verifier_pass() {
    let sandbox = Sandbox::with_crate(true);
    let fixed = fixed_lib();
    let provider = Provider::start(
        vec![
            write_lib(BUGGY_LIB),
            Reply::Text("Added clamp_percent with a test."),
            write_lib(fixed),
            Reply::Text("Corrected the upper bound."),
        ],
        vec![
            Reply::Tool("read_file", json!({"file_path": "src/lib.rs"})),
            Reply::Text("The clamp covers both bounds.\n\nVERDICT: PASS\nFINDING: low | testing | src/lib.rs:17 | no test for a value inside the range\nSUMMARY: The change meets the requirements."),
        ],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent(value: i32) -> u8 that clamps to 0..=100, with a test."));

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(sandbox.lib(), fixed);
    let report = sandbox.report();
    let lifecycle = &report["lifecycle"];
    assert_eq!(lifecycle["decision"], "ACCEPT");
    assert_eq!(lifecycle["state"], "READY_FOR_HUMAN_TESTING");
    assert_eq!(lifecycle["score"], 99);
    assert_eq!(lifecycle["repairs"], 1);
    assert_ne!(lifecycle["baseline"], lifecycle["candidate"]);
    let gates = lifecycle["gates"].as_array().unwrap();
    assert_eq!(gates.len(), 4);
    assert!(
        gates.iter().all(|gate| gate["status"] == "PASS"),
        "{gates:?}"
    );
    let review = &lifecycle["review"];
    assert_eq!(review["verdict"], "PASS");
    assert_eq!(review["independence"], "same-model-fresh-context");
    assert_eq!(review["model"], "scripted-model");
    assert_eq!(review["findings"][0]["severity"], "low");
    assert_eq!(review["tokens"], 2 * USAGE_PER_REQUEST);
    assert_eq!(lifecycle["verifier_tokens"], 2 * USAGE_PER_REQUEST);
    assert_eq!(report["ledger"]["total_tokens"], 4 * USAGE_PER_REQUEST);
    assert_eq!(report["tokens_all_agents"], 6 * USAGE_PER_REQUEST);
    assert_eq!(report["final_message"], "Corrected the upper bound.");

    let evidence = read_json(Path::new(lifecycle["evidence"].as_str().unwrap()));
    assert_eq!(evidence["decision"], "ACCEPT");
    assert!(Path::new(review["log"].as_str().unwrap()).is_file());

    let implementer = provider.requests(Agent::Implementer);
    assert_eq!(implementer.len(), 4);
    // The repair turn is told which gate failed and sees the failing test's output.
    let repair = last_message(&implementer[2])["content"].as_str().unwrap();
    assert!(repair.contains("gate `test` failed"), "{repair}");
    assert!(repair.contains("clamps_to_the_percent_range"), "{repair}");
    assert!(user_text(&implementer[0]).contains("[Vybrid lifecycle]"));

    // The verifier was not started until the gates passed, and it saw the final diff.
    let verifier = provider.requests(Agent::Verifier);
    assert_eq!(verifier.len(), 2);
    let request = verifier[0]["messages"][1]["content"].as_str().unwrap();
    assert!(
        request.contains("+    value.clamp(0, 100) as u8"),
        "{request}"
    );
    assert!(request.contains("fmt pass, check pass, clippy pass, test pass"));
    assert!(request.contains(lifecycle["candidate"].as_str().unwrap()));
    assert!(!tool_names(&verifier[0]).contains(&"edit_file"));

    // Nothing was staged or committed on the user's behalf.
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&sandbox.project)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains(" M src/lib.rs"));
}

#[test]
fn lifecycle_accepts_a_pass_whose_verifier_writes_finding_none() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib(fixed_lib()),
            Reply::Text("Added clamp_percent with a test."),
        ],
        vec![Reply::Text(
            "The clamp covers both bounds.\n\nVERDICT: PASS\nFINDING: None\nSUMMARY: The change meets the requirements.",
        )],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent(value: i32) -> u8 that clamps to 0..=100, with a test."));

    assert_eq!(output.status.code(), Some(0));
    let report = sandbox.report();
    let lifecycle = &report["lifecycle"];
    assert_eq!(lifecycle["decision"], "ACCEPT");
    assert_eq!(lifecycle["score"], 100);
    assert_eq!(lifecycle["repairs"], 0);
    assert_eq!(lifecycle["review"]["verdict"], "PASS");
    assert_eq!(lifecycle["review"]["findings"], json!([]));
}

#[test]
fn lifecycle_rejects_on_a_verifier_failure_when_no_repair_turn_is_left() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib("/// Returns the larger of two values.\npub fn larger(a: i32, b: i32) -> i32 {\n    a.min(b)\n}\n"),
            Reply::Text("Simplified larger."),
        ],
        vec![Reply::Text(
            "VERDICT: FAIL\nFINDING: high | correctness | src/lib.rs:3 | larger returns the smaller value\nSUMMARY: The change breaks larger.",
        )],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .env("VYBRID_UT_MAX_REPAIRS", "0")
        .env("VYBRID_VERIFIER_MODEL", "second-model")
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Simplify larger without changing its behavior."));

    assert_eq!(output.status.code(), Some(1));
    let report = sandbox.report();
    let lifecycle = &report["lifecycle"];
    assert_eq!(lifecycle["decision"], "REJECT");
    assert_eq!(lifecycle["state"], "REPAIR");
    assert_eq!(lifecycle["score"], 90);
    assert_eq!(lifecycle["repairs"], 0);
    let reasons = lifecycle["reasons"].to_string();
    assert!(reasons.contains("the verifier failed the candidate"));
    assert!(reasons.contains("high finding at src/lib.rs:3"));
    assert_eq!(lifecycle["review"]["independence"], "different-model");
    assert_eq!(lifecycle["review"]["model"], "second-model");
    assert_eq!(report["status"], "completed");
    assert_eq!(report["model"], "scripted-model");
    let verifier = provider.requests(Agent::Verifier);
    assert_eq!(verifier.len(), 1);
    assert_eq!(verifier[0]["model"], "second-model");
    assert_eq!(
        provider.requests(Agent::Implementer)[0]["model"],
        "scripted-model"
    );
    // The first gate run wrote Cargo.lock. The gates ran again on the tree that
    // then held still, and the lock file is part of the candidate under review.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("the gates changed the working tree; running them again"));
    let request = verifier[0]["messages"][1]["content"].as_str().unwrap();
    assert!(request.contains("b/Cargo.lock"), "{request}");
}

#[test]
fn the_verifier_runs_on_the_model_given_with_the_model_option() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![write_lib(fixed_lib()), Reply::Text("Added clamp_percent.")],
        vec![Reply::Text("VERDICT: PASS\nSUMMARY: Requirements met.")],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--ut", "--model", "requested-model", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent."));

    assert_eq!(output.status.code(), Some(0));
    for agent in [Agent::Implementer, Agent::Verifier] {
        for request in provider.requests(agent) {
            assert_eq!(request["model"], "requested-model", "{agent:?}");
        }
    }
    let report = sandbox.report();
    assert_eq!(report["model"], "requested-model");
    let review = &report["lifecycle"]["review"];
    assert_eq!(review["model"], "requested-model");
    assert_eq!(review["independence"], "same-model-fresh-context");
}

#[test]
fn a_finding_deep_in_a_long_verifier_reply_still_rejects() {
    let sandbox = Sandbox::with_crate(true);
    let filler = "The implementation was read line by line.\n".repeat(120);
    let reply = format!(
        "VERDICT: PASS\n{filler}FINDING: critical | security | src/lib.rs:9 | the cast can truncate\n{filler}SUMMARY: Requirements met."
    );
    assert!(reply.len() > 10_000);
    let provider = Provider::start(
        vec![write_lib(fixed_lib()), Reply::Text("Added clamp_percent.")],
        vec![Reply::Text(reply.leak())],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .env("VYBRID_UT_MAX_REPAIRS", "0")
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent."));

    assert_eq!(output.status.code(), Some(1));
    let lifecycle = &sandbox.report()["lifecycle"];
    assert_eq!(lifecycle["decision"], "REJECT");
    assert_eq!(lifecycle["review"]["findings"][0]["severity"], "critical");
}

/// `VYBRID_GATES` narrows the gates after a normal turn's edits. Acceptance
/// always needs all four, or code that does not compile could be accepted.
#[test]
fn lifecycle_runs_every_gate_and_skips_lints_and_tests_when_the_build_fails() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib("/// Returns the larger of two values.\npub fn larger(a: i32, b: i32) -> i32 {\n    a.max(undefined_name)\n}\n"),
            Reply::Text("Simplified larger."),
        ],
        vec![Reply::Text("VERDICT: PASS\nSUMMARY: Requirements met.")],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .env("VYBRID_GATES", "fmt")
        .env("VYBRID_UT_MAX_REPAIRS", "0")
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Simplify larger."));

    assert_eq!(output.status.code(), Some(1));
    let lifecycle = &sandbox.report()["lifecycle"];
    assert_eq!(lifecycle["decision"], "REJECT");
    let statuses: Vec<_> = lifecycle["gates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gate| {
            (
                gate["gate"].as_str().unwrap(),
                gate["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        [
            ("fmt", "PASS"),
            ("check", "FAIL"),
            ("clippy", "SKIPPED"),
            ("test", "SKIPPED")
        ]
    );
    assert_eq!(lifecycle["reasons"], json!(["gate `check` failed"]));
    assert!(provider.requests(Agent::Verifier).is_empty());
}

struct BlockedRun {
    report: Value,
    verifier_requests: usize,
}

/// Run the lifecycle with all four gates and expect a BLOCKED decision for `reason`.
fn blocked_run(
    git: bool,
    implementer_lib: Option<&'static str>,
    verifier: Vec<Reply>,
    environment: &[(&str, &str)],
    reason: &str,
) -> BlockedRun {
    let sandbox = Sandbox::with_crate(git);
    let mut implementer: Vec<Reply> = implementer_lib.map(write_lib).into_iter().collect();
    implementer.push(Reply::Text("Done."));
    let implementer_tokens = implementer.len() as u64 * USAGE_PER_REQUEST;
    let provider = Provider::start(implementer, verifier);
    let output = run(sandbox
        .command(Some(&provider))
        .envs(environment.iter().copied())
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent."));

    assert_eq!(output.status.code(), Some(3));
    let report = sandbox.report();
    let lifecycle = &report["lifecycle"];
    assert_eq!(lifecycle["decision"], "BLOCKED");
    assert_eq!(lifecycle["state"], "VERIFYING");
    assert_eq!(lifecycle["score"], Value::Null);
    assert_eq!(lifecycle["repairs"], 0);
    let reasons = lifecycle["reasons"].to_string();
    assert!(reasons.contains(reason), "{reasons}");
    assert_eq!(report["ledger"]["total_tokens"], implementer_tokens);
    assert_eq!(
        report["tokens_all_agents"].as_u64().unwrap(),
        implementer_tokens + lifecycle["verifier_tokens"].as_u64().unwrap()
    );
    BlockedRun {
        verifier_requests: provider.requests(Agent::Verifier).len(),
        report,
    }
}

#[test]
fn lifecycle_blocks_outside_a_git_work_tree() {
    let run = blocked_run(false, Some(fixed_lib()), vec![], &[], "not a git work tree");
    // Without a candidate to identify, no verifier tokens are spent.
    assert_eq!(run.verifier_requests, 0);
    assert_eq!(run.report["lifecycle"]["review"], Value::Null);
}

/// The gates would write Cargo.lock here, which must not pass for the
/// implementer's work, so the comparison is made before they run.
#[test]
fn lifecycle_blocks_when_the_implementer_changed_no_files() {
    let run = blocked_run(true, None, vec![], &[], "changed no files");
    assert_eq!(run.verifier_requests, 0);
    let lifecycle = &run.report["lifecycle"];
    assert_eq!(lifecycle["gates"], json!([]));
    assert_eq!(lifecycle["candidate"], lifecycle["baseline"]);
}

#[test]
fn lifecycle_blocks_on_a_verifier_error_and_still_counts_its_tokens() {
    let run = blocked_run(
        true,
        Some(fixed_lib()),
        // The verifier's second request gets a provider error.
        vec![Reply::Tool("read_file", json!({"file_path": "src/lib.rs"}))],
        &[],
        "no reply left",
    );
    assert_eq!(run.verifier_requests, 2);
    let lifecycle = &run.report["lifecycle"];
    assert_eq!(lifecycle["verifier_tokens"], USAGE_PER_REQUEST);
    assert_eq!(lifecycle["review"]["tokens"], USAGE_PER_REQUEST);
    assert_eq!(lifecycle["review"]["model"], "scripted-model");
}

#[test]
fn lifecycle_blocks_when_the_tree_changes_during_verification() {
    let run = blocked_run(
        true,
        Some(lib_with_a_writing_test()),
        vec![
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "test", "extra_args": ["--", "--ignored"]}),
            ),
            Reply::Text("VERDICT: PASS\nSUMMARY: The change meets the requirements."),
        ],
        &[],
        "changed while the verifier ran",
    );
    assert_eq!(run.verifier_requests, 2);
    assert_eq!(run.report["lifecycle"]["review"]["verdict"], "PASS");
}

#[test]
fn lifecycle_blocks_when_the_verifier_exceeds_its_time_limit() {
    let run = blocked_run(
        true,
        Some(fixed_lib()),
        vec![Reply::Stall(std::time::Duration::from_secs(20))],
        &[("VYBRID_VERIFIER_TIMEOUT_SECS", "3")],
        "timed out after 3s",
    );
    assert_eq!(run.verifier_requests, 1);
}

/// Whether `process` is still running. One that was killed but not yet waited
/// for by its parent stays listed as a zombie, and counts as ended.
#[cfg(unix)]
fn is_running(process: u32) -> bool {
    if Path::new("/proc/self/stat").exists() {
        return std::fs::read_to_string(format!("/proc/{process}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
        });
    }
    let listing = Command::new("ps")
        .args(["-o", "stat=", "-p", &process.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&listing.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

/// The verifier is inside `cargo test` when its time is up, so three processes
/// are running under the lifecycle: the verifier, cargo and the test binary.
#[cfg(unix)]
#[test]
fn a_verifier_past_its_time_limit_leaves_no_process_behind() {
    let sandbox = Sandbox::with_crate(true);
    let record = sandbox.root.join("test-process");
    let provider = Provider::start(
        vec![write_lib(lib_with_a_waiting_test()), Reply::Text("Done.")],
        vec![Reply::Tool(
            "run_cargo",
            json!({"subcommand": "test", "extra_args": ["--", "--ignored"]}),
        )],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .env("VYBRID_VERIFIER_TIMEOUT_SECS", "10")
        .env("VYBRID_E2E_TEST_PROCESS", &record)
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add a slow test."));

    assert_eq!(output.status.code(), Some(3));
    let reasons = sandbox.report()["lifecycle"]["reasons"].to_string();
    assert!(reasons.contains("timed out after 10s"), "{reasons}");
    let test_process: u32 = std::fs::read_to_string(&record)
        .expect("the verifier's test never started")
        .parse()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while is_running(test_process) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let outlived = is_running(test_process);
    if outlived {
        // Not left sleeping on the machine that ran the failing test.
        let _ = Command::new("sh")
            .args(["-c", "kill -s KILL \"$0\"", &test_process.to_string()])
            .status();
    }
    assert!(
        !outlived,
        "test process {test_process} outlived the verifier"
    );
}

/// A pipe whose reading end is already closed, so every write to it fails.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

/// Standard output and standard error carry progress for a person. Losing
/// them changes neither the work, the report nor the exit code.
#[test]
fn closed_standard_streams_do_not_change_a_run_s_result() {
    let sandbox = Sandbox::new();
    let provider = Provider::start(
        vec![
            Reply::Tool(
                "create_file",
                json!({"path": "note.txt", "content": "hello\n"}),
            ),
            Reply::Text("Created note.txt."),
        ],
        vec![],
    );
    let run_with_closed_streams = |task: &str| {
        sandbox
            .command(Some(&provider))
            .stdout(closed_pipe())
            .stderr(closed_pipe())
            .args(["run", "--report"])
            .arg(sandbox.report_path())
            .arg(task)
            .status()
            .unwrap()
    };

    let completed = run_with_closed_streams("Create note.txt containing hello.");
    assert_eq!(completed.code(), Some(0));
    let report = sandbox.report();
    assert_eq!(report["status"], "completed");
    assert_eq!(report["final_message"], "Created note.txt.");
    assert_eq!(report["ledger"]["tool_calls"], 1);
    assert!(sandbox.project.join("note.txt").is_file());

    // The scripted provider has no reply left, and the error goes to standard error.
    let failed = run_with_closed_streams("Say more.");
    assert_eq!(failed.code(), Some(1));
    let report = sandbox.report();
    assert_eq!(report["status"], "error");
    assert!(report["error"].as_str().unwrap().contains("no reply left"));
}

#[test]
fn closed_standard_streams_do_not_change_a_lifecycle_decision() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![write_lib(fixed_lib()), Reply::Text("Done.")],
        vec![Reply::Text(
            "VERDICT: PASS\nSUMMARY: The change meets the requirements.",
        )],
    );
    let status = sandbox
        .command(Some(&provider))
        .stdout(closed_pipe())
        .stderr(closed_pipe())
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent.")
        .status()
        .unwrap();

    assert_eq!(status.code(), Some(0));
    let lifecycle = &sandbox.report()["lifecycle"];
    assert_eq!(lifecycle["decision"], "ACCEPT");
    assert_eq!(lifecycle["state"], "READY_FOR_HUMAN_TESTING");
    assert_eq!(lifecycle["review"]["verdict"], "PASS");
}

/// What the gates and the verifier said about an earlier candidate does not
/// describe the files a failed repair turn left behind.
#[test]
fn a_failed_repair_turn_reports_no_earlier_evaluation() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![write_lib(BUGGY_LIB), Reply::Text("Added clamp_percent.")],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "--ut", "--report"])
        .arg(sandbox.report_path())
        .arg("Add clamp_percent."));

    assert_eq!(output.status.code(), Some(3));
    let report = sandbox.report();
    assert_eq!(report["status"], "error");
    let lifecycle = &report["lifecycle"];
    assert_eq!(lifecycle["decision"], "BLOCKED");
    assert_eq!(lifecycle["state"], "IMPLEMENTING");
    assert_eq!(lifecycle["repairs"], 1);
    assert_eq!(lifecycle["gates"], json!([]));
    assert_eq!(lifecycle["candidate"], Value::Null);
    assert_eq!(lifecycle["review"], Value::Null);
    assert!(lifecycle["reasons"]
        .to_string()
        .contains("the implementer turn failed"));
}

#[test]
fn interactive_prompt_keeps_all_tools_and_loads_guidance_only_on_request() {
    let sandbox = Sandbox::new();
    let provider = Provider::start(
        vec![
            Reply::Text("Hello."),
            Reply::Tool("explain_rust_diagnostic", json!({"code_or_topic": "cargo"})),
            Reply::Text("Use cargo check."),
        ],
        vec![],
    );
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Hello\nShow the Cargo reference.\nexit\n",
    );
    assert!(output.status.success());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 3);
    let first = &requests[0];
    let system = first["messages"][0]["content"].as_str().unwrap();
    // Byte budgets are deterministic across providers. The original empty
    // session sent over 22 KiB of system text and tool definitions.
    assert!(
        system.len() < 2_000,
        "system prompt grew to {} bytes",
        system.len()
    );
    let schemas = first["tools"].to_string();
    assert!(
        schemas.len() < 7_750,
        "tool schemas grew to {} bytes",
        schemas.len()
    );
    assert_eq!(tool_names(first).len(), 22);
    let required = |name: &str| {
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == name)
            .unwrap()["function"]["parameters"]["required"]
            .clone()
    };
    assert_eq!(
        required("edit_file"),
        json!(["path", "original_snippet", "new_snippet"])
    );
    assert_eq!(required("create_file"), json!(["path", "content"]));
    assert_eq!(required("create_multiple_files"), json!(["files"]));
    assert!(!system.contains("<available_skills>"));
    assert!(!system.contains(vybrid::rust_agent_reference::RUST_CARGO_QUICKREF));
    for request in &requests[1..] {
        assert_eq!(request["tools"], first["tools"]);
        assert_eq!(request["messages"][0], first["messages"][0]);
    }
    let result = last_message(&requests[2]);
    assert_eq!(result["role"], "tool");
    assert!(result["content"]
        .as_str()
        .unwrap()
        .contains(vybrid::rust_agent_reference::RUST_CARGO_QUICKREF));
}

#[cfg(unix)]
#[test]
fn chat_reads_tracked_working_files_up_front_without_rewriting_the_task_or_tool_prefix() {
    let sandbox = Sandbox::with_crate(true);
    let current = format!("// local change\n{BASELINE_LIB}");
    std::fs::write(sandbox.project.join("src/lib.rs"), &current).unwrap();
    let provider = Provider::start(
        vec![
            Reply::Tool(
                "edit_file",
                json!({
                    "path": "src/lib.rs", "original_snippet": "a.max(b)", "new_snippet": "b.max(a)"
                }),
            ),
            Reply::Text("Swapped."),
            Reply::Text("Confirmed."),
        ],
        vec![],
    );
    let task = "Read src/lib.rs and Cargo.toml. Swap the arguments.";
    let metrics = sandbox.root.join("metrics.jsonl");
    let output = run_with_input(
        sandbox
            .command(Some(&provider))
            .env("VYBRID_METRICS_FILE", &metrics)
            .env("VYBRID_GATES", "check"),
        &format!("{task}\nRead src/lib.rs. What changed?\nexit\n"),
    );
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("gates: check pass"));
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 3);
    let initial = requests[0]["messages"].as_array().unwrap();
    assert_eq!(initial[initial.len() - 3]["content"], task);
    let read = &initial[initial.len() - 2]["tool_calls"][0];
    assert_eq!(read["function"]["name"], "read_multiple_files");
    let files = last_message(&requests[0]);
    assert_eq!(files["role"], "tool");
    assert_eq!(files["tool_call_id"], read["id"]);
    let data = files["content"].as_str().unwrap();
    assert!(data.contains(&current) && data.contains("[package]"));
    assert!(!user_text(&requests[0]).contains("local change"));
    assert_eq!(last_message(&requests[1])["role"], "tool");
    let changed = current.replace("a.max(b)", "b.max(a)");
    assert_eq!(sandbox.lib(), changed);
    let latest = last_message(&requests[2]);
    assert_ne!(latest["tool_call_id"], read["id"]);
    assert!(latest["content"].as_str().unwrap().contains(&changed));
    for pair in requests.windows(2) {
        assert_eq!(pair[1]["tools"], pair[0]["tools"]);
        assert!(pair[1]["messages"]
            .as_array()
            .unwrap()
            .starts_with(pair[0]["messages"].as_array().unwrap()));
    }
    let log = std::fs::read_to_string(metrics).unwrap();
    assert!(!log.contains("src/lib.rs") && !log.contains("local change"));
    let events: Vec<Value> = log
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let counts = |event: &str, key: &str| {
        events
            .iter()
            .filter(|row| row["event"] == event)
            .map(|row| row[key].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(counts("file_context", "files"), [2, 1]);
    assert_eq!(counts("task", "requests"), [2, 1]);
    assert_eq!(counts("task", "tool_calls"), [1, 0]);
    assert!(events
        .iter()
        .filter(|row| row["event"] == "task")
        .all(|row| row["interactive_chat"] == true
            && row["incomplete_requests"] == 0
            && row["tool_failures"] == 0));
}

#[cfg(unix)]
#[test]
fn chat_reuses_an_unchanged_visible_read_for_a_direct_edit_and_groups_remaining_checks() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            Reply::Text("It returns the larger value."),
            Reply::Tool(
                "edit_file",
                json!({
                    "path": "src/lib.rs", "original_snippet": "a.max(b)", "new_snippet": "a.min(b)"
                }),
            ),
            Reply::Text("Updated."),
        ],
        vec![],
    );
    let task =
        "Change the comparison in src/lib.rs from max to min. Run cargo check and cargo test.";
    let output = run_with_input(
        sandbox.command(Some(&provider)).env("VYBRID_GATES", "off"),
        &format!("Read Cargo.toml and src/lib.rs. What does larger return?\n{task}\nexit\n"),
    );
    assert!(output.status.success());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 3);
    assert_eq!(last_message(&requests[0])["role"], "tool");
    // The previous file body is still in the request. Avoid attaching it twice.
    let edit = &requests[1];
    assert_eq!(last_message(edit)["content"], task);
    assert_eq!(edit["messages"].to_string().matches("a.max(b)").count(), 1);
    assert_eq!(sandbox.lib(), BASELINE_LIB.replace("a.max(b)", "a.min(b)"));
    let result = last_message(&requests[2])["content"].as_str().unwrap();
    assert!(result.contains("Successfully edited") && result.contains("independent checks"));
}

#[cfg(unix)]
#[test]
fn chat_read_shortcut_falls_back_for_mixed_skipped_and_disabled_reads() {
    let sandbox = Sandbox::with_crate(true);
    std::fs::write(sandbox.project.join("private.rs"), "untracked contents").unwrap();
    let provider = Provider::start(
        vec![
            Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
            Reply::Text("Read via tool."),
            Reply::Text("Disabled."),
            Reply::Text("Headless."),
        ],
        vec![],
    );
    let task = "Read src/lib.rs. Describe it.";
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Read src/lib.rs and private.rs. Describe them.\nexit\n",
    );
    assert!(output.status.success());
    let disabled = run_with_input(
        sandbox
            .command(Some(&provider))
            .env("VYBRID_PRELOAD_READS", "off"),
        &format!("{task}\nexit\n"),
    );
    assert!(disabled.status.success());
    let metrics = sandbox.root.join("headless-metrics.jsonl");
    let headless = run(sandbox
        .command(Some(&provider))
        .env("VYBRID_METRICS_FILE", &metrics)
        .args(["run", task]));
    assert!(headless.status.success());
    let log = std::fs::read_to_string(metrics).unwrap();
    let task_event = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["event"] == "task")
        .unwrap();
    assert_eq!(task_event["interactive_chat"], false);
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 4);
    for request in [&requests[0], &requests[2], &requests[3]] {
        assert_eq!(last_message(request)["role"], "user");
        let messages = request["messages"].to_string();
        assert!(!messages.contains("untracked contents") && !messages.contains("a.max(b)"));
    }
    assert!(last_message(&requests[1])["content"]
        .as_str()
        .unwrap()
        .contains("a.max(b)"));
}

#[cfg(unix)]
#[test]
fn chat_respects_read_and_context_budgets_without_partial_or_orphaned_files() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(vec![Reply::Text("OK."), Reply::Text("OK.")], vec![]);
    let large = "// repeated line\n".repeat(200);
    for path in ["src/lib.rs", "Cargo.toml"] {
        std::fs::write(sandbox.project.join(path), &large).unwrap();
    }
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Read src/lib.rs and Cargo.toml.\nexit\n",
    );
    assert!(output.status.success());
    let output = run_with_input(
        sandbox
            .command(Some(&provider))
            .env("VYBRID_GROQ_CONTEXT_TOKEN_BUDGET", "1000"),
        "Read src/lib.rs.\nexit\n",
    );
    assert!(output.status.success());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| matches!(message["role"].as_str(), Some("system" | "user"))));
        assert!(!user_text(&request).contains("repeated line"));
    }
}

#[test]
fn chat_gets_a_live_index_on_first_lookup_and_contents_when_saving() {
    let sandbox = Sandbox::with_crate(false);
    let path = sandbox.project.join("index.md");
    #[cfg(unix)]
    {
        // Project discovery must not follow loops or include external names.
        std::fs::write(sandbox.home.join("external.rs"), "").unwrap();
        std::os::unix::fs::symlink(&sandbox.home, sandbox.project.join("linked")).unwrap();
        std::os::unix::fs::symlink(&sandbox.project, sandbox.project.join("loop")).unwrap();
    }
    let provider = Provider::start(
        vec![
            Reply::Tool("read_project_index", json!({})),
            Reply::Text("The entry point is src/lib.rs."),
            Reply::Tool("generate_project_index", json!({})),
            Reply::Text("Saved the index."),
        ],
        vec![],
    );
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Locate the library using the project index.\nexit\n",
    );
    assert!(output.status.success());
    assert!(!path.exists());
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Generate the index and list the sources.\nexit\n",
    );
    assert!(output.status.success());
    let saved = std::fs::read_to_string(path).unwrap();
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 4);
    for index in [1, 3] {
        let result = last_message(&requests[index]);
        assert_eq!(result["role"], "tool");
        let content = result["content"].as_str().unwrap();
        assert!(content.contains("src/lib.rs") && content.contains("Cargo.toml"));
        assert!(!content.contains("external.rs"));
    }
    assert!(last_message(&requests[3])["content"]
        .as_str()
        .unwrap()
        .ends_with(&saved));
}

#[test]
fn headless_run_gets_a_live_index_without_writing_one() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::start(
        vec![
            Reply::Tool("read_project_index", json!({})),
            Reply::Text("The entry point is src/lib.rs."),
        ],
        vec![],
    );
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "Locate the library using the project index."]));

    assert!(output.status.success());
    assert!(!sandbox.project.join("index.md").exists());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    let result = last_message(&requests[1]);
    assert_eq!(result["role"], "tool");
    let content = result["content"].as_str().unwrap();
    assert!(content.starts_with("Current project index (in memory only)"));
    assert!(content.contains("src/lib.rs") && content.contains("Cargo.toml"));
}

#[test]
fn headless_run_preinjects_compact_project_map_and_batch_hint() {
    let sandbox = Sandbox::with_crate(false);
    #[cfg(unix)]
    {
        std::fs::write(sandbox.home.join("external.rs"), "").unwrap();
        std::os::unix::fs::symlink(&sandbox.home, sandbox.project.join("linked")).unwrap();
    }
    let provider = Provider::start(vec![Reply::Text("Done.")], vec![]);
    let output = run(sandbox
        .command(Some(&provider))
        .args(["run", "Inspect the crate."]));

    assert!(output.status.success());
    assert!(!sandbox.project.join("index.md").exists());
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 1);
    let user = user_text(&requests[0]);
    assert!(user.contains("PROJECT FILES"), "{user}");
    assert!(
        user.contains("Cargo.toml") && user.contains("src/lib.rs"),
        "{user}"
    );
    assert!(!user.contains("external.rs"), "{user}");
    assert!(
        user.contains("Batch independent reads and searches"),
        "{user}"
    );
}

#[test]
fn headless_run_skips_compact_map_when_custom_index_exists_or_no_project_marker() {
    let sandbox_with_index = Sandbox::with_crate(false);
    std::fs::write(
        sandbox_with_index.project.join("index.md"),
        "# Custom Index\n",
    )
    .unwrap();
    let provider = Provider::start(vec![Reply::Text("Done.")], vec![]);
    let output = run(sandbox_with_index
        .command(Some(&provider))
        .args(["run", "Inspect the crate."]));
    assert!(output.status.success());
    let user = user_text(&provider.requests(Agent::Implementer)[0]);
    assert!(user.contains("PROJECT INDEX: `index.md` exists"), "{user}");
    assert!(!user.contains("PROJECT FILES (root-relative"), "{user}");

    let scratch = Sandbox::new();
    std::fs::write(scratch.project.join("loose.rs"), "pub fn x() {}\n").unwrap();
    let provider = Provider::start(vec![Reply::Text("Done.")], vec![]);
    let output = run(scratch
        .command(Some(&provider))
        .args(["run", "Inspect loose file."]));
    assert!(output.status.success());
    let user = user_text(&provider.requests(Agent::Implementer)[0]);
    assert!(!user.contains("PROJECT FILES (root-relative"), "{user}");
    assert!(
        user.contains("Batch independent reads and searches"),
        "{user}"
    );
}

#[test]
fn interactive_prompt_preserves_skill_metadata_without_loading_the_body() {
    let sandbox = Sandbox::new();
    let dir = sandbox.home.join(".vybrid/skills/example");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: example\ndescription: Example skill\n---\nPrivate body marker\n",
    )
    .unwrap();
    let provider = Provider::start(vec![Reply::Text("Hello.")], vec![]);
    let output = run_with_input(&mut sandbox.command(Some(&provider)), "Hello\nexit\n");
    assert!(output.status.success());
    let requests = provider.requests(Agent::Implementer);
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("read_file"));
    assert!(system.contains("<name>example</name>"));
    assert!(system.contains("Example skill"));
    assert!(system.contains("SKILL.md"));
    assert!(!system.contains("Private body marker"));
}

#[test]
fn gitinit_initializes_current_directory_without_an_ai_provider() {
    let sandbox = Sandbox::new();
    let project = sandbox.project.join("new project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "Keep this file.\n").unwrap();

    let output = run_with_input(
        sandbox.command(None).env("LC_ALL", "C"),
        "/help\n!cd new project\n/gitinit\n/gitinit\nexit\n",
    );

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("/gitinit"));
    assert!(stdout.contains("Initialized empty Git repository"));
    assert!(stdout.contains("Reinitialized existing Git repository"));
    assert!(project.join(".git/HEAD").is_file());
    assert!(!sandbox.project.join(".git").exists());
    assert!(!project.join(".git/index").exists());
    assert_eq!(
        std::fs::read_to_string(project.join("notes.txt")).unwrap(),
        "Keep this file.\n"
    );
}

#[test]
fn the_interactive_session_gates_edits_and_runs_the_ut_command() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            Reply::Tool(
                "edit_file",
                json!({"path": "src/lib.rs", "original_snippet": "a.max(b)",
                    "new_snippet": "b.max(a)", "dry_run": true}),
            ),
            Reply::Text("Previewed an edit."),
            write_lib("pub fn larger(a: i32, b: i32) -> i32 {a.max(b)}\n"),
            Reply::Text("Shortened larger."),
            write_lib("pub fn larger(a: i32, b: i32) -> i32 {\n    a.max(b)\n}\n"),
            Reply::Text("Formatted larger."),
        ],
        vec![Reply::Text(
            "VERDICT: PASS\nSUMMARY: The file is formatted.",
        )],
    );
    let output = run_with_input(
        sandbox.command(Some(&provider)).env("VYBRID_GATES", "fmt"),
        "Preview an edit.\nShorten larger.\n/ut Format the crate.\n/ut\n",
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    // `VYBRID_GATES` picks the gates after a normal turn's edit. The preview
    // wrote nothing, so only the second turn started them.
    let post_edit_gates: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("gates:"))
        .collect();
    assert_eq!(post_edit_gates, ["gates: fmt FAIL"]);
    // The lifecycle ignores that setting.
    assert!(stdout.contains("[lifecycle] gates: fmt pass, check pass, clippy pass, test pass"));
    assert!(stdout.contains("Lifecycle: ACCEPT (score 100, 0 repair turn(s))"));
    assert!(stdout.contains("Usage: /ut <task>"));

    let implementer = provider.requests(Agent::Implementer);
    assert_eq!(implementer.len(), 6);
    let preview = last_message(&implementer[1])["content"].as_str().unwrap();
    assert!(preview.contains("Dry run: no file written."), "{preview}");
    let implementer = &implementer[2..];
    // The gate failure after the second turn's edit reaches the model on the next turn.
    let next_turn = user_text(&implementer[2]);
    assert!(next_turn.contains("[Vybrid gates]"), "{next_turn}");
    assert!(next_turn.contains("cargo fmt --all --check"));
    assert!(next_turn.contains("[Vybrid lifecycle: implement]"));
    assert_eq!(provider.requests(Agent::Verifier).len(), 1);
}

#[test]
fn run_independent_review_tool_spawns_fresh_verifier_and_counts_tokens() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib(fixed_lib()),
            Reply::Tool(
                "run_independent_review",
                json!({
                    "requirements": "Clamp values to 0..=100",
                    "focus": "src/lib.rs"
                }),
            ),
            Reply::Text("Implemented and independently verified."),
        ],
        vec![Reply::Text(
            "VERDICT: PASS\nFINDING: none\nSUMMARY: Clamps 0..=100 cleanly.",
        )],
    );
    let output = sandbox
        .command(Some(&provider))
        .args([
            "run",
            "--report",
            sandbox.report_path().to_str().unwrap(),
            "Add clamp_percent",
        ])
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = sandbox.report();
    assert_eq!(report["status"], "completed");
    assert_eq!(
        report["tokens_all_agents"].as_u64().unwrap(),
        report["ledger"]["total_tokens"].as_u64().unwrap() + USAGE_PER_REQUEST
    );

    let verifier_requests = provider.requests(Agent::Verifier);
    assert_eq!(verifier_requests.len(), 1);
    let verifier_prompt = verifier_requests[0]["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(verifier_prompt.contains("Original user request:\nAdd clamp_percent"));
    assert!(verifier_prompt.contains("Review requirements:\nClamp values to 0..=100"));
    assert!(verifier_prompt.contains("Focus areas:\nsrc/lib.rs"));
    assert!(!verifier_prompt.contains("Implemented and independently verified"));
    let verifier_tools: Vec<&str> = verifier_requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!verifier_tools.contains(&"run_independent_review"));

    let implementer = provider.requests(Agent::Implementer);
    let tool_result = last_message(&implementer[2])["content"].as_str().unwrap();
    assert!(
        tool_result.contains("Independent review result: ACCEPT (score 100)"),
        "{tool_result}"
    );
    assert!(tool_result.contains("Verifier: PASS"), "{tool_result}");
    let evidence_line = tool_result
        .lines()
        .find_map(|line| line.strip_prefix("Evidence: "))
        .expect("evidence path in tool result");
    let evidence_path = Path::new(evidence_line.trim());
    assert!(evidence_path.is_file());
    assert!(!evidence_path.starts_with(&sandbox.project));
    let lifecycle_json = read_json(evidence_path);
    assert_eq!(lifecycle_json["decision"], "ACCEPT");
}

#[test]
fn interactive_pending_review_launches_fresh_verifier_automatically() {
    let sandbox = Sandbox::with_crate(true);
    let updated_lib = format!(
        "{}\n",
        fixed_lib().replace("0 to 100", "0 through 100").trim_end()
    );
    let provider = Provider::start(
        vec![
            write_lib(fixed_lib()),
            Reply::Text("Added clamp_percent. VERS independent review is pending."),
            Reply::Tool(
                "create_file",
                json!({"path": "src/lib.rs", "content": updated_lib}),
            ),
            Reply::Tool(
                "run_independent_review",
                json!({"requirements": "Verify clamp_percent doc and bounds"}),
            ),
            Reply::Text("Fixed the finding and completed independent review."),
        ],
        vec![
            Reply::Text(
                "VERDICT: FAIL\nFINDING: high | correctness | src/lib.rs:8 | upper bound wording unclear\nSUMMARY: Clarify doc wording.",
            ),
            Reply::Text("VERDICT: PASS\nFINDING: none\nSUMMARY: All requirements met."),
        ],
    );
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Add clamp_percent.\nAddress the review finding.\n",
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("pending independent review detected; launching fresh verifier subagent"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Lifecycle: REJECT (score 90, 0 repair turn(s))"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "The independent review output was added to the conversation for your next message."
        ),
        "{stdout}"
    );

    // Turn 1's auto-launched verifier findings enter Turn 2's conversation.
    let implementer = provider.requests(Agent::Implementer);
    assert_eq!(implementer.len(), 5);
    let turn2_context = user_text(&implementer[2]);
    assert!(
        turn2_context.contains("[Vybrid independent review]"),
        "{turn2_context}"
    );
    assert!(
        turn2_context.contains("upper bound wording unclear"),
        "{turn2_context}"
    );

    // Turn 1 auto-pending (1) + Turn 2 explicit tool review (1); no duplicate post-turn run on Turn 2.
    let verifier_requests = provider.requests(Agent::Verifier);
    assert_eq!(verifier_requests.len(), 2);
    // Regression check for Finding 1: Turn 2 verifier must receive the full S0->S2 diff
    // (including Turn 1's clamp_percent implementation) and Turn 1's original requirements.
    let turn2_verifier_prompt = verifier_requests[1]["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(
        turn2_verifier_prompt.contains("Original user request:\nAdd clamp_percent."),
        "{turn2_verifier_prompt}"
    );
    assert!(
        turn2_verifier_prompt.contains("Follow-up user request:\nAddress the review finding."),
        "{turn2_verifier_prompt}"
    );
    assert!(
        turn2_verifier_prompt.contains("+pub fn clamp_percent"),
        "Turn 2 diff lost Turn 1 edits: {turn2_verifier_prompt}"
    );
    assert!(
        !stdout.lines().any(|line| line.starts_with("gates:")),
        "gates should not re-run redundantly after tool review passed: {stdout}"
    );
}

#[test]
fn blocked_verifier_retries_next_turn_and_new_clears_stale_review_prompt() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            // Turn 1: edit and trigger pending review -> verifier returns malformed reply (BLOCKED).
            write_lib(fixed_lib()),
            Reply::Text("Added clamp_percent. VERS v0.2 review is pending."),
            // Turn 2: no edits, still pending -> verifier must retry instead of skipping as AlreadyReviewed.
            Reply::Text("Independent review has not been run yet."),
        ],
        vec![
            Reply::Text("Unstructured malformed reply with no verdict line."),
            Reply::Text("VERDICT: PASS\nFINDING: none\nSUMMARY: Verified on retry."),
            Reply::Text("VERDICT: PASS\nFINDING: none\nSUMMARY: Manual review after /new."),
        ],
    );
    let output = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "Implement secret invoice rounding.\nRetry the pending review.\n/new\n/review\n",
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Lifecycle: BLOCKED (not scored, 0 repair turn(s))"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Lifecycle: ACCEPT (score 100, 0 repair turn(s))"),
        "{stdout}"
    );

    let verifier_requests = provider.requests(Agent::Verifier);
    assert_eq!(verifier_requests.len(), 3);
    // Verifier #2 retried on the unchanged tree after Verifier #1 ended BLOCKED.
    let retry_prompt = verifier_requests[1]["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(
        retry_prompt.contains("Implement secret invoice rounding."),
        "{retry_prompt}"
    );
    // Verifier #3 ran via `/review` after `/new`: must NOT leak Turn 1's stale prompt.
    let manual_prompt = verifier_requests[2]["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(
        !manual_prompt.contains("Implement secret invoice rounding."),
        "stale prompt leaked across /new: {manual_prompt}"
    );
}

#[test]
fn interactive_manual_review_command_and_auto_review_off() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib(fixed_lib()),
            Reply::Text("Changes written. VERS independent review is pending."),
        ],
        vec![Reply::Text(
            "VERDICT: PASS\nFINDING: none\nSUMMARY: Dirty changes pass review.",
        )],
    );
    let output = run_with_input(
        sandbox
            .command(Some(&provider))
            .env("VYBRID_AUTO_REVIEW", "off"),
        "/review\nAdd clamp_percent.\n/review Verify clamp_percent bounds\n",
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No uncommitted changes to review"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("pending independent review detected"),
        "{stdout}"
    );
    assert!(
        stdout.contains("gates: fmt pass, check pass, clippy pass, test pass"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Lifecycle: ACCEPT (score 100, 0 repair turn(s))"),
        "{stdout}"
    );
    let verifier_requests = provider.requests(Agent::Verifier);
    assert_eq!(verifier_requests.len(), 1);
    let prompt = verifier_requests[0]["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(prompt.contains("Verify clamp_percent bounds"), "{prompt}");
}

#[test]
fn run_independent_review_blocks_on_tree_mutation_and_skips_inside_ut() {
    // Part A: working tree mutated during tool-invoked review must block acceptance.
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            write_lib(lib_with_a_writing_test()),
            Reply::Tool(
                "run_independent_review",
                json!({"requirements": "Verify the writing test"}),
            ),
            Reply::Text("Review returned a blocker."),
        ],
        vec![
            Reply::Tool(
                "run_cargo",
                json!({"subcommand": "test", "extra_args": ["--", "--ignored"]}),
            ),
            Reply::Text("VERDICT: PASS\nFINDING: none\nSUMMARY: ok"),
        ],
    );
    let output = sandbox
        .command(Some(&provider))
        .args([
            "run",
            "--report",
            sandbox.report_path().to_str().unwrap(),
            "Add test",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let implementer = provider.requests(Agent::Implementer);
    let plain_tools: Vec<_> = implementer[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(plain_tools.contains(&"run_independent_review"));
    let tool_result = last_message(&implementer[2])["content"].as_str().unwrap();
    assert!(
        tool_result.contains("Independent review result: BLOCKED"),
        "{tool_result}"
    );
    assert!(
        tool_result.contains("working tree changed while the verifier ran"),
        "{tool_result}"
    );

    // Part B: inside --ut, run_independent_review defers to UT so verifier runs only once.
    let ut_sandbox = Sandbox::with_crate(true);
    let ut_provider = Provider::start(
        vec![
            write_lib(fixed_lib()),
            Reply::Tool(
                "run_independent_review",
                json!({"requirements": "Clamp 0..=100"}),
            ),
            Reply::Text("Stopping for UT verification."),
        ],
        vec![Reply::Text(
            "VERDICT: PASS\nFINDING: none\nSUMMARY: Clamps cleanly.",
        )],
    );
    let ut_output = ut_sandbox
        .command(Some(&ut_provider))
        .args([
            "run",
            "--ut",
            "--report",
            ut_sandbox.report_path().to_str().unwrap(),
            "Add clamp_percent",
        ])
        .output()
        .unwrap();
    assert_eq!(ut_output.status.code(), Some(0));
    let ut_implementer = ut_provider.requests(Agent::Implementer);
    let ut_tools: Vec<_> = ut_implementer[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!ut_tools.contains(&"run_independent_review"));
    let defer_msg = last_message(&ut_implementer[2])["content"]
        .as_str()
        .unwrap();
    assert!(
        defer_msg.contains("already managed by Vybrid's UT lifecycle"),
        "{defer_msg}"
    );
    assert_eq!(ut_provider.requests(Agent::Verifier).len(), 1);
}
