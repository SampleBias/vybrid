//! Exercise the real worker executable with an argv-preserving test terminal.
//! Actual window count and keyboard behavior are checked separately on Wayland.
use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Child;
use std::time::{Duration, Instant};

struct Primary<'a> {
    sandbox: &'a Sandbox,
    process: Child,
}

impl Drop for Primary<'_> {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl<'a> Primary<'a> {
    fn adapter(sandbox: &Sandbox) -> PathBuf {
        let adapter = sandbox.root.join("terminal adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
if [ -n "$GROQ_API_KEY$OPENROUTER_API_KEY$LM_STUDIO_API_KEY$SERPAPI_KEY" ]; then exit 48; fi
if [ "$5" = 3 ] && [ -e "$HOME/hold-third" ]; then exit 19; fi
printf '%s\t%s\t%s\n' "$5" "$$" "$PWD" >> "$HOME/windows"
exec "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        adapter
    }

    fn start(sandbox: &'a Sandbox, provider: &Provider) -> Self {
        Self::with_rounds(sandbox, provider, 48)
    }

    fn with_rounds(sandbox: &'a Sandbox, provider: &Provider, rounds: u32) -> Self {
        let adapter = Self::adapter(sandbox);
        let cwd = sandbox.project.join("nested dir");
        fs::create_dir_all(&cwd).unwrap();
        let log = fs::File::create(sandbox.root.join("primary.log")).unwrap();
        let process = sandbox
            .command(Some(provider))
            .current_dir(cwd)
            .env("VYBRID_MESH_TERMINAL", adapter)
            .env("VYBRID_MAX_TOOL_ROUNDS", rounds.to_string())
            .env("VYBRID_MESH_CONCURRENCY", "3")
            .env("VYBRID_RUST_LSP_COMMAND", "missing-mesh-test-analyzer")
            .env("VYBRID_VERIFIER_MODEL", "must-not-switch")
            .env("LM_STUDIO_API_KEY", "secret-mesh-test")
            .env("OPENROUTER_API_KEY", "secret-mesh-test")
            .env("GROQ_API_KEY", "secret-mesh-test")
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Self { sandbox, process }
    }

    fn enter(&mut self, line: &str) {
        writeln!(self.process.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.sandbox.root.join("primary.log")).unwrap()
    }

    fn report(&self) -> Option<Value> {
        self.report_for("")
    }

    fn report_for(&self, goal: &str) -> Option<Value> {
        let path = self.sandbox.home.join(".vybrid/evidence");
        fs::read_dir(path)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|e| {
                serde_json::from_slice::<Value>(&fs::read(e.path().join("mesh.json")).ok()?).ok()
            })
            .find(|r| r["goal"].as_str().is_some_and(|s| s.contains(goal)))
    }

    fn wait(&mut self, condition: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !condition(self) {
            if self.process.try_wait().unwrap().is_some()
                || started.elapsed() > Duration::from_secs(50)
            {
                panic!(
                    "mesh did not reach expected state\n{}\n{:?}",
                    self.log(),
                    self.report()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn finish(&mut self) {
        self.enter("/mesh stop");
        self.enter("exit");
        self.wait(|p| p.log().contains("Mesh stopped"));
        assert!(self.process.wait().unwrap().success());
        assert!(!self.log().contains("secret-mesh-test"));
    }
}

fn plan() -> Reply {
    let assignments:Vec<_>=(1..=5).map(|id|json!({
        "id":id,"title":format!("Role {id}"),"instructions":format!("Deliver item {id}"),
        "files":match id {1=>vec!["src/lib.rs"],2=>vec!["notes.md"],_=>vec![]},
        "depends_on":if id==5 {vec![1]} else {vec![]},"evidence":"show results","done_when":"reported"
    })).collect();
    Reply::Text(json!({"assignments":assignments}).to_string().leak())
}

fn count_calls(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .count()
}

fn response(agent: Agent, request: &Value) -> Option<Reply> {
    let text = user_text(request);
    let count = count_calls(request);
    Some(if agent == Agent::Verifier {
        if count == 0 {
            Reply::Tool("read_file", json!({"file_path":"src/lib.rs"}))
        } else {
            Reply::Text("VERDICT: PASS\nSUMMARY: The implementation meets the requirements.")
        }
    } else if text.contains("MESH DELEGATION") {
        if count == 0 {
            Reply::Tool("list_project_files", json!({}))
        } else if text.contains("Original assignments:") {
            Reply::Text(
                r#"{"repairs":[{"id":1,"instructions":"Change the wrong upper bound to 100"}]}"#,
            )
        } else {
            plan()
        }
    } else if text.contains("MESH INTEGRATION") {
        Reply::Text("INTEGRATED The five handoffs cover the goal. Test manually with cargo test.")
    } else if text.contains("MESH ASSIGNMENT 1") {
        match count {
            0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
            1 if text.contains("Change the wrong upper bound") => Reply::Tool(
                "edit_file",
                json!({"path":"src/lib.rs","original_snippet":"value.clamp(0, 10)","new_snippet":"value.clamp(0, 100)"}),
            ),
            1 => Reply::Tool(
                "edit_file",
                json!({"path":"src/lib.rs","original_snippet":BASELINE_LIB,"new_snippet":BUGGY_LIB}),
            ),
            _ => Reply::Text("READY source-handoff with unit tests"),
        }
    } else if text.contains("MESH ASSIGNMENT 2") && count == 0 {
        Reply::Tool(
            "create_file",
            json!({"path":"notes.md","content":"Updated documentation.\n"}),
        )
    } else if text.contains("MESH ASSIGNMENT 3") && count == 0 {
        Reply::Tool("execute_bash_command", json!({"command":"touch bypass"}))
    } else {
        Reply::Text("READY evidence and risks reported")
    })
}

#[test]
fn mesh_runs_five_isolated_turns_and_repairs_one_owner_before_a_fresh_review() {
    let sandbox = Sandbox::with_crate(true);
    let user_file = sandbox.project.join("user.txt");
    fs::write(&user_file, "preserve me").unwrap();
    let index = fs::read(sandbox.project.join(".git/index")).unwrap();
    let provider = Provider::scripted(response);
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Add clamp_percent with tests and notes.");
    primary.enter("/mesh");
    primary.enter("/dashboard");
    primary.wait(|p| p.report().is_some_and(|v| v["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report:#}");
    primary.finish();
    let windows = fs::read_to_string(sandbox.home.join("windows")).unwrap();
    assert_eq!(windows.lines().count(), 5);
    for slot in 1..=5 {
        assert!(
            windows
                .lines()
                .any(|s| s.starts_with(&format!("{slot}\t")) && s.ends_with("/nested dir")),
            "{windows}"
        );
    }
    assert_eq!(sandbox.lib(), fixed_lib());
    assert!(sandbox.project.join("notes.md").exists());
    assert!(!sandbox.project.join("bypass").exists());
    assert!(!sandbox.project.join("nested dir/bypass").exists());
    assert_eq!(fs::read(sandbox.project.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read_to_string(user_file).unwrap(), "preserve me");
    let review = provider.requests(Agent::Verifier);
    assert_eq!(review.len(), 2);
    assert!(!user_text(&review[0]).contains("source-handoff"));
    let calls = provider.requests(Agent::Implementer);
    let payload = |req: &Value| req["messages"].to_string().len() + req["tools"].to_string().len();
    let core: Vec<_> = calls
        .iter()
        .filter(|req| !user_text(req).starts_with("MESH SUPPORT"))
        .collect();
    assert_eq!(
        calls.len() - core.len(),
        1,
        "one advisory review across both cycles"
    );
    for request in &core {
        let text = user_text(request);
        assert_eq!(
            text.matches("Add clamp_percent with tests and notes.")
                .count(),
            1
        );
        if text.starts_with("MESH ASSIGNMENT") {
            assert!(!text.contains("[Vybrid lifecycle:"));
        }
    }
    eprintln!(
        "Core requests {} bytes {}, total implementer {} bytes {}, reviewer {} bytes {}",
        core.len(),
        core.into_iter().map(payload).sum::<usize>(),
        calls.len(),
        calls.iter().map(payload).sum::<usize>(),
        review.len(),
        review.iter().map(payload).sum::<usize>()
    );
    assert!(calls
        .iter()
        .chain(review.iter())
        .all(|r| r["model"] == "scripted-model"));
    let integrations: Vec<_> = calls
        .iter()
        .map(user_text)
        .filter(|text| text.contains("MESH INTEGRATION"))
        .collect();
    assert_eq!(integrations.len(), 2);
    for integration in integrations {
        for id in 1..=5 {
            assert!(integration.contains(&format!("Role {id}")), "{integration}");
        }
    }
    let fifth = calls
        .iter()
        .find(|req| user_text(req).contains("MESH ASSIGNMENT 5"))
        .unwrap();
    assert!(user_text(fifth).contains("source-handoff"));
    assert!(!tool_names(fifth).contains(&"edit_file"));
    assert_eq!(report["repairs"], 1);
    let attempts = report["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 6);
    assert_eq!(attempts.last().unwrap()["assignment"], 1);
    assert_eq!(attempts.last().unwrap()["repair"], 1);
    let evidence_path = report["lifecycle_evidence"].as_str().unwrap();
    let lifecycle: Value = serde_json::from_slice(&fs::read(evidence_path).unwrap()).unwrap();
    assert_eq!(report["candidate"], lifecycle["candidate"]);
    assert_eq!(report["baseline"], lifecycle["baseline"]);
    assert_ne!(report["candidate"], report["baseline"]);
    assert!(report["initial_workspace"]
        .as_str()
        .unwrap()
        .contains("user.txt"));
    assert_eq!(report["workers"][2]["ledger"]["tool_failures"], 1);
    let worker_calls: u64 = report["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["ledger"]["tool_calls"].as_u64().unwrap())
        .sum();
    // Two Primary listings (original and repair) plus a verifier read.
    assert_eq!(report["ledger"]["tool_calls"], worker_calls + 3);
    assert_eq!(report["ledger"]["tools"]["list_project_files"]["calls"], 2);
    assert_eq!(report["ledger"]["tools"]["read_file"]["calls"], 3);
    assert_eq!(
        report["ledger"]["total_tokens"],
        (calls.len() + review.len()) as u64 * USAGE_PER_REQUEST
    );
    assert_eq!(report["verifier_tokens"], 2 * USAGE_PER_REQUEST);
    assert!(!report.to_string().contains("secret-mesh-test"));
}

fn simple_response(agent: Agent, request: &Value) -> Option<Reply> {
    let text = user_text(request);
    Some(if agent == Agent::Verifier {
        Reply::Text("VERDICT: PASS\nSUMMARY: Change verified.")
    } else if text.contains("MESH DELEGATION") {
        plan()
    } else if text.contains("MESH INTEGRATION") {
        Reply::Text("INTEGRATED Run cargo test. All work is covered.")
    } else if text.contains("MESH ASSIGNMENT 2") && count_calls(request) == 0 {
        Reply::Tool(
            "create_file",
            json!({"path":"notes.md","content":"Documented.\n"}),
        )
    } else {
        Reply::Text("READY I checked the scoped files.")
    })
}

fn broken_project() -> Sandbox {
    let sandbox = Sandbox::with_crate(false);
    fs::write(sandbox.project.join("src/lib.rs"), "pub mod game;\n").unwrap();
    fs::write(
        sandbox.project.join("src/main.rs"),
        "fn main() {\n    fixture::greet();\n}\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&sandbox.project)
        .status()
        .unwrap()
        .success());
    sandbox
}

fn baseline_plan(path: &str) -> Reply {
    Reply::Text(
        json!({"assignments":[{
            "id":1, "title":"Unblock compilation", "instructions":format!("Fix {path}"),
            "files":[path], "depends_on":[], "evidence":"changed path", "done_when":"builds"
        }]})
        .to_string()
        .leak(),
    )
}

#[test]
fn missing_module_and_hidden_entry_point_error_are_fixed_before_fanout() {
    let sandbox = broken_project();
    assert!(Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&sandbox.project)
        .status()
        .unwrap()
        .success());
    let provider = Provider::scripted(|agent, request| {
        let text = user_text(request);
        if text.starts_with("MESH DELEGATION") && text.contains("BASELINE REPAIR") {
            return Some(baseline_plan(if text.contains("E0583") {
                "src/game.rs"
            } else {
                "src/main.rs"
            }));
        }
        if text.starts_with("MESH ASSIGNMENT 1") && text.contains("Fix src/game.rs") {
            return Some(match count_calls(request) {
                0 => Reply::Tool(
                    "create_file",
                    json!({"path":"src/game.rs","content":"pub struct Game;\n"}),
                ),
                1 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/game.rs","original_snippet":"pub struct Game;","new_snippet":"#[derive(Default)]\npub struct Game;"}),
                ),
                _ => Reply::Text("READY Created Game with Default."),
            });
        }
        if text.starts_with("MESH ASSIGNMENT 1") && text.contains("Fix src/main.rs") {
            return Some(match count_calls(request) {
                0 => Reply::Tool("read_file", json!({"file_path":"src/main.rs"})),
                1 => Reply::Tool("read_file", json!({"file_path":"src/game.rs"})),
                2 => Reply::Tool("list_project_files", json!({})),
                3 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/main.rs","original_snippet":"fixture::greet();","new_snippet":"let _game = fixture::game::Game;"}),
                ),
                _ => Reply::Text("READY Wired game to main."),
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Wire up the game and document it.");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    primary.finish();
    let checks = report["checkpoints"].as_array().unwrap();
    assert_eq!(
        report["phase"], "READY_FOR_HUMAN_TESTING",
        "{} {checks:?}",
        report["result"]
    );
    assert!(checks[0]["failure"].to_string().contains("E0583"));
    assert!(checks[1]["failure"].to_string().contains("E0425"));
    assert_eq!(checks[2]["status"], "check pass, fmt pass");
    assert_eq!(report["repairs"], 0);
    let calls = provider.requests(Agent::Implementer);
    assert!(calls
        .iter()
        .any(|r| user_text(r).contains("Three tool rounds without a write")));
    let plan = calls
        .iter()
        .position(|r| {
            user_text(r).starts_with("MESH DELEGATION") && !user_text(r).contains("BASELINE REPAIR")
        })
        .unwrap();
    assert!(calls[..plan].iter().all(|r| {
        let text = user_text(r);
        text.starts_with("MESH DELEGATION") || text.starts_with("MESH ASSIGNMENT 1")
    }));
    assert!(user_text(&calls[plan]).contains("Wired game to main"));
    assert!(calls[plan..]
        .iter()
        .all(|r| !user_text(r).contains("E0583")));
    assert_eq!(provider.requests(Agent::Verifier).len(), 1);
    assert!(fs::read_to_string(sandbox.project.join("src/game.rs"))
        .unwrap()
        .contains("derive(Default)"));
    assert!(!sandbox.project.join(".git/index").exists());
}

#[test]
fn prose_only_baseline_repair_stops_without_rechecking_or_dispatching_others() {
    let sandbox = broken_project();
    let provider = Provider::start(
        vec![
            baseline_plan("src/game.rs"),
            Reply::Text("READY I analyzed the game."),
        ],
        vec![],
    );
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Build the game.");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    primary.finish();
    assert_eq!(report["phase"], "BLOCKED");
    assert!(report["result"]
        .to_string()
        .contains("No baseline edit applied"));
    assert_eq!(report["checkpoints"].as_array().unwrap().len(), 1);
    assert_eq!(provider.requests(Agent::Implementer).len(), 2);
    assert!(provider.requests(Agent::Verifier).is_empty());
    assert!(!sandbox.project.join("Cargo.lock").exists());
}

#[test]
fn failed_handoff_routes_one_repair_before_releasing_the_dependent() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        let text = user_text(request);
        if text.starts_with("MESH DELEGATION") && text.contains("Original assignments:") {
            return Some(Reply::Text(
                r#"{"repairs":[{"id":1,"instructions":"Replace missing with max"}]}"#,
            ));
        }
        if text.starts_with("MESH ASSIGNMENT 1") {
            return Some(match count_calls(request) {
                0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
                1 if text.contains("Replace missing") => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/lib.rs","original_snippet":"a.missing(b)","new_snippet":"b.max(a)"}),
                ),
                1 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/lib.rs","original_snippet":"a.max(b)","new_snippet":"a.missing(b)"}),
                ),
                _ if text.contains("Replace missing") => Reply::Text("READY Repaired method."),
                _ => Reply::Text("READY Method changed."),
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Update the method and notes.");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    primary.finish();
    assert_eq!(
        report["phase"], "READY_FOR_HUMAN_TESTING",
        "{}",
        report["result"]
    );
    let checks = &report["checkpoints"];
    assert!(
        checks[1]["failure"].to_string().contains("E0599"),
        "{checks}"
    );
    assert_eq!(checks[2]["status"], "check pass, fmt pass");
    let calls = provider.requests(Agent::Implementer);
    let attempts = |prefix: &str| {
        calls
            .iter()
            .map(user_text)
            .filter(|s| s.starts_with(prefix))
            .collect::<Vec<_>>()
    };
    assert_eq!(attempts("MESH ASSIGNMENT 2").len(), 2);
    let dependent = attempts("MESH ASSIGNMENT 5");
    assert_eq!(dependent.len(), 1);
    assert!(dependent[0].contains("Repaired method"));
    assert_eq!(attempts("MESH INTEGRATION").len(), 1);
    assert_eq!(provider.requests(Agent::Verifier).len(), 1);
}

#[test]
fn gitinit_then_mesh_uses_the_new_uncommitted_repository() {
    let sandbox = Sandbox::with_crate(false);
    let provider = Provider::scripted(|agent, request| {
        if user_text(request).contains("MESH ASSIGNMENT 1") {
            return Some(match count_calls(request) {
                0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
                1 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/lib.rs","original_snippet":"Returns","new_snippet":"Computes"}),
                ),
                _ => Reply::Text("READY Updated the initial source."),
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("!cd ..");
    primary.enter("/gitinit");
    primary.enter("/mesh Document the new project.");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report:#}");
    primary.finish();
    assert!(sandbox.project.join(".git/HEAD").is_file());
    assert!(!sandbox.project.join(".git/index").exists());
    assert!(sandbox.project.join("notes.md").is_file());
    assert!(sandbox.lib().contains("Computes the larger"));
}

#[test]
fn primary_chats_during_a_blocked_task_and_keeps_controls_responsive() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let sandbox = Sandbox::with_crate(false);
    for args in [["init", "-q"], ["add", "src/lib.rs"]] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&sandbox.project)
            .status()
            .unwrap()
            .success());
    }
    let original = sandbox.lib();
    let index = fs::read(sandbox.project.join(".git/index")).unwrap();
    let release_chat = Arc::new(AtomicBool::new(false));
    let release = release_chat.clone();
    let provider = Provider::scripted(move |agent, request| {
        let text = user_text(request);
        if text.contains("MESH CHAT") {
            if text.contains("Can I retry now?") {
                assert!(request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["role"] == "assistant"
                        && message["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("staged source"))));
                return Some(Reply::Text("Resume after approving the staged source."));
            }
            return Some(Reply::Deferred(
                release.clone(),
                "Worker one needs permission for the staged source. Use /mesh allow src/lib.rs.",
            ));
        }
        if text.contains("MESH ASSIGNMENT 1") {
            return Some(match count_calls(request) {
                0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
                1 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/lib.rs","original_snippet":"Returns","new_snippet":"Computes"}),
                ),
                _ => Reply::Text("READY Ignored failed write."),
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Document the staged crate.");
    primary.wait(|p| {
        p.report()
            .is_some_and(|r| r["workers"][0]["status"] == "Blocked")
    });
    primary.enter("Why is worker one blocked?");
    primary.wait(|p| p.log().contains("Primary is preparing a reply"));
    primary.enter("/mesh pause");
    primary.enter("/dash");
    primary.wait(|p| p.log().contains("Pause requested") && p.log().contains("Primary • Paused"));
    assert!(!primary
        .log()
        .contains("Primary> Worker one needs permission"));
    release_chat.store(true, Ordering::Relaxed);
    primary.wait(|p| p.log().contains("Primary> Worker one needs permission"));
    primary.enter("Can I retry now?");
    primary.wait(|p| p.log().contains("Primary> Resume after approving"));
    primary.enter("/mesh cancel");
    primary.wait(|p| p.report().is_some_and(|r| r["phase"] == "Cancelled"));
    primary.finish();
    assert_eq!(sandbox.lib(), original);
    assert_eq!(fs::read(sandbox.project.join(".git/index")).unwrap(), index);
    let report = primary.report().unwrap();
    assert!(report["workers"][0]["handoff"]
        .as_str()
        .unwrap()
        .contains("/mesh allow src/lib.rs"));
    let calls = provider.requests(Agent::Implementer);
    let chat: Vec<_> = calls
        .iter()
        .filter(|request| user_text(request).contains("MESH CHAT"))
        .collect();
    assert_eq!(chat.len(), 2);
    assert!(chat.iter().all(|request| tool_names(request).is_empty()));
    assert!(user_text(chat[0]).contains("Existing edits need approval"));
    assert!(calls
        .iter()
        .filter(|request| !user_text(request).contains("MESH CHAT"))
        .all(|request| !user_text(request).contains("Why is worker one blocked?")));
}

#[test]
fn control_follows_the_worktree_and_unblocks_a_dependency_without_replaying_edits() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        let text = user_text(request);
        if text.contains("MESH CHAT") {
            assert!(text.contains("Recent mesh events"));
            assert!(text.contains("Need a smaller step"));
            assert!(tool_names(request).is_empty());
            return Some(Reply::Text("Worker one needs a smaller step."));
        }
        if text.contains("MESH ASSIGNMENT 1") && !text.contains("Small steps please") {
            return Some(Reply::Text(
                "BLOCKED INPUT Need a smaller step. secret-mesh-test",
            ));
        }
        if text.contains("MESH ASSIGNMENT 2") && count_calls(request) > 0 {
            if text.contains("MESH HANDOFF CORRECTION") {
                assert!(tool_names(request).is_empty());
                assert_eq!(count_calls(request), 1);
                return Some(Reply::Text("READY Wrote notes.md once."));
            }
            return Some(Reply::Text("Wrote notes.md."));
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Document without interruptions.");
    primary.wait(|p| {
        p.report()
            .is_some_and(|r| r["phase"] == "Waiting for guidance, retry or reassignment")
    });
    let report = primary.report().unwrap();
    assert_eq!(report["workers"][1]["status"], "Ready", "{report}");
    assert_eq!(report["workers"][4]["status"], "Waiting");
    assert!(report["events"]
        .to_string()
        .contains("Correcting a malformed handoff"));
    assert!(!report.to_string().contains("secret-mesh-test"));
    let other = Sandbox::with_crate(true);
    let wrong = run_with_input(&mut other.command(Some(&provider)), "/control\nexit\n");
    assert!(format!(
        "{}{}",
        String::from_utf8_lossy(&wrong.stdout),
        String::from_utf8_lossy(&wrong.stderr)
    )
    .contains("no active mesh for this checkout"));

    primary.enter("/mesh pause");
    primary.wait(|p| p.report().is_some_and(|r| r["paused"] == true));
    primary.enter("/mesh retry 5");
    primary.wait(|p| p.report().is_some_and(|r| r["paused"] == false));
    primary.enter("/mesh pause");
    primary.wait(|p| p.report().is_some_and(|r| r["paused"] == true));
    let log = sandbox.root.join("operator.log");
    let mut operator = sandbox
        .command(Some(&provider))
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let input = operator.stdin.as_mut().unwrap();
    writeln!(input, "/control\n/logs primary\n/logs 1\n/mesh allow src/lib.rs\n/mesh cancel\n!touch forbidden\nHow do I help?").unwrap();
    primary.wait(|_| {
        fs::read_to_string(&log)
            .unwrap()
            .contains("Primary> Worker one needs a smaller step.")
    });
    let transcript = fs::read_to_string(&log).unwrap();
    assert!(transcript.contains("Worker 01 • generation"));
    assert!(transcript.contains("Primary • Primary planning"));
    assert!(transcript.contains("No change made."));
    assert!(!transcript.contains("secret-mesh-test"));
    assert!(!sandbox.project.join("forbidden").exists());
    writeln!(
        input,
        "/mesh guide 1 Small steps please\n/mesh retry 1\n/detach\nexit"
    )
    .unwrap();
    assert!(operator.wait().unwrap().success());
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report}");
    assert_eq!(report["attempts"].as_array().unwrap().len(), 6);
    assert!(report["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["detail"]
            .as_str()
            .unwrap()
            .contains("Control applied • retry 1")));
    assert!(!report["events"].to_string().contains("Small steps please"));
    primary.finish();
}

#[test]
fn malformed_worker_handoff_gets_only_one_correction_and_remains_blocked() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        if user_text(request).contains("MESH ASSIGNMENT 1") {
            return Some(Reply::Text("Missing evidence."));
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Check the handoff.");
    primary.wait(|p| {
        p.report()
            .is_some_and(|r| r["phase"] == "Waiting for guidance, retry or reassignment")
    });
    assert_eq!(
        provider
            .requests(Agent::Implementer)
            .iter()
            .filter(|r| user_text(r).contains("MESH ASSIGNMENT 1"))
            .count(),
        2
    );
    assert_eq!(primary.report().unwrap()["workers"][0]["status"], "Blocked");
    primary.enter("/mesh cancel");
    primary.wait(|p| p.report().is_some_and(|r| r["phase"] == "Cancelled"));
    primary.finish();
}

#[test]
fn mesh_resolves_saved_analyzer_roots_in_the_current_checkout() {
    for (saved_path, exists, expected_path) in [
        ("previous checkout", true, "project"),
        ("deleted checkout", false, "project"),
        ("", true, "project"),
        ("project/nested dir", true, "project/nested dir"),
    ] {
        let sandbox = Sandbox::with_crate(false);
        let saved_root = sandbox.root.join(saved_path);
        if exists {
            fs::create_dir_all(&saved_root).unwrap();
        }
        let settings = sandbox.home.join(".vybrid");
        fs::create_dir_all(&settings).unwrap();
        fs::write(
            settings.join(".env"),
            format!("VYBRID_RUST_LSP_ROOT=\"{}\"\n", saved_root.display()),
        )
        .unwrap();
        let provider = Provider::scripted(|agent, request| {
            if agent == Agent::Implementer
                && user_text(request).contains("MESH DELEGATION")
                && count_calls(request) == 0
            {
                return Some(Reply::Tool("rust_lsp_query", json!({"operation":"status"})));
            }
            simple_response(agent, request)
        });
        let mut primary = Primary::start(&sandbox, &provider);
        primary.enter("!cd ..");
        primary.enter("/gitinit");
        primary.enter("!cd nested dir");
        primary.enter("/mesh Document the new project.");
        primary.wait(|p| {
            p.report().is_some_and(|r| r["busy"] == false) || p.log().contains("Error: Mesh:")
        });
        assert!(!primary.log().contains("Error: Mesh:"), "{}", primary.log());
        let report = primary.report().unwrap();
        assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report:#}");
        primary.finish();
        let root = sandbox.root.join(expected_path).canonicalize().unwrap();
        let expected_status = format!("root: {}", root.display());
        assert!(provider.requests(Agent::Implementer).iter().any(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "tool"
                        && message["content"].as_str().is_some_and(|content| {
                            content.lines().any(|line| line == expected_status)
                        })
                })
        }));
    }
}

#[test]
fn second_goal_reuses_all_windows_and_runs_its_own_fresh_verifier() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        let text = user_text(request);
        if text.contains("second task") {
            if text.contains("MESH ASSIGNMENT 1") {
                return Some(match count_calls(request) {
                    0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
                    1 => Reply::Tool(
                        "edit_file",
                        json!({"path":"src/lib.rs","original_snippet":"Returns","new_snippet":"Computes"}),
                    ),
                    _ => Reply::Text("READY Source documentation changed."),
                });
            }
            if text.contains("MESH ASSIGNMENT 2") {
                return Some(Reply::Text("READY Existing notes retained."));
            }
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh");
    primary.enter("first task");
    primary.wait(|p| {
        p.report_for("first task")
            .is_some_and(|r| r["busy"] == false)
    });
    primary.enter("/mesh second task");
    primary.wait(|p| {
        p.report_for("second task")
            .is_some_and(|r| r["busy"] == false)
    });
    primary.finish();
    for goal in ["first task", "second task"] {
        let report = primary.report_for(goal).unwrap();
        assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report:#}");
    }
    assert!(sandbox.lib().contains("Computes"));
    assert_eq!(provider.requests(Agent::Verifier).len(), 2);
    assert_eq!(
        fs::read_to_string(sandbox.home.join("windows"))
            .unwrap()
            .lines()
            .count(),
        5
    );
}

#[test]
fn invalid_plan_stops_after_one_correction_without_dispatching() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![Reply::Text("no plan"), Reply::Text(r#"{"assignments":[]}"#)],
        vec![],
    );
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh invalid");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    primary.finish();
    assert_eq!(primary.report().unwrap()["phase"], "BLOCKED");
    assert_eq!(provider.requests(Agent::Implementer).len(), 2);
    assert!(provider.requests(Agent::Verifier).is_empty());
    assert_eq!(sandbox.lib(), BASELINE_LIB);
}

#[test]
fn invalid_review_and_edits_during_review_cannot_accept_the_integrated_change() {
    for change_candidate in [false, true] {
        let sandbox = Sandbox::with_crate(true);
        let changed = sandbox.project.join("notes.md");
        let provider = Provider::scripted(move |agent, request| {
            if agent == Agent::Verifier {
                if change_candidate {
                    fs::write(&changed, "User save during review.\n").unwrap();
                } else {
                    return Some(Reply::Text(
                        "VERDICT: PASS\nFINDING: high | unknown | notes.md:1 | Invalid.\nSUMMARY: Looks good.",
                    ));
                }
            }
            simple_response(agent, request)
        });
        let mut primary = Primary::start(&sandbox, &provider);
        primary.enter("/mesh Check review");
        primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
        let report = primary.report().unwrap();
        assert_eq!(report["phase"], "BLOCKED", "{report}");
        assert_eq!(provider.requests(Agent::Verifier).len(), 1);
        if change_candidate {
            assert_eq!(
                fs::read_to_string(sandbox.project.join("notes.md")).unwrap(),
                "User save during review.\n"
            );
            assert!(report["result"]
                .as_str()
                .unwrap()
                .contains("changed while the verifier ran"));
        } else {
            assert!(report["result"]
                .as_str()
                .unwrap()
                .contains("required format"));
            assert!(report["events"]
                .to_string()
                .contains("Advisory self-review"));
        }
        primary.finish();
    }
}

#[test]
fn dirty_files_and_out_of_scope_edits_remain_untouched() {
    let sandbox = Sandbox::with_crate(true);
    let original = format!("// user changes\n{BASELINE_LIB}");
    fs::write(sandbox.project.join("src/lib.rs"), &original).unwrap();
    let provider = Provider::scripted(|agent, request| {
        let text = user_text(request);
        if text.contains("MESH ASSIGNMENT 1") {
            return Some(match count_calls(request) {
                0 => Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
                1 => Reply::Tool(
                    "edit_file",
                    json!({"path":"src/lib.rs","original_snippet":"user changes","new_snippet":"clobbered"}),
                ),
                2 => Reply::Tool(
                    "create_file",
                    json!({"path":"outside.md","content":"wrong"}),
                ),
                _ => Reply::Text("BLOCKED Need approval for existing changes."),
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Check existing files");
    primary.wait(|p| p.log().contains("Need approval for existing changes"));
    primary.enter("/mesh cancel");
    primary.wait(|p| p.report().is_some_and(|r| r["phase"] == "Cancelled"));
    primary.finish();
    assert_eq!(sandbox.lib(), original);
    assert!(!sandbox.project.join("outside.md").exists());
    assert_eq!(
        primary.report().unwrap()["workers"][0]["ledger"]["tool_failures"],
        2
    );
    assert!(provider.requests(Agent::Verifier).is_empty());
}

#[test]
fn an_unavailable_analyzer_blocks_dependent_work_even_if_the_worker_claims_ready() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        if user_text(request).contains("MESH ASSIGNMENT 3") {
            return Some(if count_calls(request) == 0 {
                Reply::Tool(
                    "rust_lsp_query",
                    json!({"operation":"document_symbols", "file_path":"src/lib.rs"}),
                )
            } else {
                Reply::Text("READY All symbols look good.")
            });
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Review symbols");
    // Assignment 5 depends only on 1. An unrelated blocked worker must not stall it.
    primary.wait(|p| {
        p.report().is_some_and(|r| {
            r["workers"][2]["status"] == "Blocked" && r["workers"][4]["status"] == "Ready"
        })
    });
    let report = primary.report().unwrap();
    assert!(report["workers"][2]["handoff"]
        .as_str()
        .unwrap()
        .contains("Rust Analyzer"));
    assert!(provider.requests(Agent::Verifier).is_empty());
    primary.enter("/mesh cancel");
    primary.wait(|p| p.report().is_some_and(|r| r["phase"] == "Cancelled"));
    primary.finish();
}

#[test]
fn partial_launch_waits_for_the_missing_slot_before_planning_or_writing() {
    let sandbox = Sandbox::with_crate(true);
    let hold = sandbox.home.join("hold-third");
    fs::write(&hold, "disabled").unwrap();
    let provider = Provider::scripted(simple_response);
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Handle initial launch failure");
    primary.wait(|p| p.log().contains("Agent 03 Disconnected"));
    primary.wait(|p| {
        fs::read_to_string(p.sandbox.home.join("windows")).is_ok_and(|s| s.lines().count() == 4)
    });
    assert!(provider.requests(Agent::Implementer).is_empty());
    assert!(!sandbox.project.join("notes.md").exists());
    fs::remove_file(hold).unwrap();
    primary.enter("/mesh retry");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(report["phase"], "READY_FOR_HUMAN_TESTING", "{report}");
    for worker in report["workers"].as_array().unwrap() {
        assert_eq!(
            worker["generation"],
            if worker["slot"] == 3 { 2 } else { 1 }
        );
    }
    assert_eq!(
        fs::read_to_string(sandbox.home.join("windows"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    primary.finish();
}

#[test]
fn two_primaries_cannot_claim_the_same_checkout_from_different_directories() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(simple_response);
    let mut first = Primary::start(&sandbox, &provider);
    first.enter("/mesh");
    first.wait(|p| p.log().contains("5/5 online"));
    let mut second = sandbox
        .command(Some(&provider))
        .env(
            "VYBRID_MESH_TERMINAL",
            sandbox.root.join("terminal adapter"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    second
        .stdin
        .take()
        .unwrap()
        .write_all(b"/mesh\nexit\n")
        .unwrap();
    let output = second.wait_with_output().unwrap();
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        message.contains("a Primary already owns this checkout"),
        "{message}"
    );
    first.finish();
    assert_eq!(
        fs::read_to_string(sandbox.home.join("windows"))
            .unwrap()
            .lines()
            .count(),
        5
    );
}

#[test]
fn killing_primary_during_a_gate_stops_cargo_descendants_and_workers() {
    let sandbox = Sandbox::with_crate(true);
    let marker = sandbox.home.join("running");
    let content = r#"
#[test]
fn waits_for_primary() {
    if !std::path::Path::new(".git").is_dir() { return; }
    for key in ["GROQ_API_KEY", "OPENROUTER_API_KEY", "LM_STUDIO_API_KEY", "VYBRID_MESH_TICKET"] {
        assert!(std::env::var_os(key).is_none());
    }
    let home=std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    std::fs::write(home.join("running"), std::process::id().to_string()).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}
"#;
    fs::write(
        sandbox.project.join("src/lib.rs"),
        format!("{BASELINE_LIB}{content}"),
    )
    .unwrap();
    assert!(Command::new("cargo")
        .arg("fmt")
        .current_dir(&sandbox.project)
        .status()
        .unwrap()
        .success());
    let provider = Provider::scripted(simple_response);
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Document.");
    primary.wait(|_| fs::read_to_string(&marker).is_ok_and(|s| !s.is_empty()));
    let mut pids: Vec<u32> = fs::read_to_string(sandbox.home.join("windows"))
        .unwrap()
        .lines()
        .map(|s| s.split('\t').nth(1).unwrap().parse().unwrap())
        .collect();
    pids.push(fs::read_to_string(marker).unwrap().parse().unwrap());
    assert_eq!(pids.len(), 6);
    primary.process.kill().unwrap();
    primary.process.wait().unwrap();
    let start = Instant::now();
    while pids.iter().any(|pid| is_running(*pid)) {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "left child: {pids:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let report = primary.report().unwrap();
    assert!(report["result"].as_str().unwrap().contains("Interrupted"));
    assert!(sandbox.project.join("notes.md").is_file());
}

#[test]
fn cancelling_during_planning_retains_completed_usage_and_counts_the_interruption() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            Reply::Tool("list_project_files", json!({})),
            Reply::Stall(Duration::from_secs(5)),
        ],
        vec![],
    );
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Inspect this workspace");
    primary.wait(|_| provider.requests(Agent::Implementer).len() == 2);
    primary.enter("/mesh cancel");
    primary.wait(|p| p.report().is_some_and(|r| r["phase"] == "Cancelled"));
    let ledger = &primary.report().unwrap()["ledger"];
    assert_eq!(ledger["total_tokens"], USAGE_PER_REQUEST);
    assert_eq!(ledger["requests"], 2);
    assert_eq!(ledger["usage_missing_requests"], 1);
    assert_eq!(ledger["tool_calls"], 1);
    primary.finish();
}

fn interactive_pty<'a>(
    sandbox: &'a Sandbox,
    provider: &Provider,
) -> (Primary<'a>, fs::File, impl FnMut(&[u8]) -> String) {
    use rustix::pty::{self, OpenptFlags};
    use rustix::termios::{tcsetwinsize, Winsize};
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = fs::File::from(pty::openpt(flags).unwrap());
    pty::grantpt(&master).unwrap();
    pty::unlockpt(&master).unwrap();
    let slave = fs::File::from(pty::ioctl_tiocgptpeer(&master, flags).unwrap());
    tcsetwinsize(
        &slave,
        Winsize {
            ws_row: 32,
            ws_col: 110,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();

    let binary = sandbox.command(Some(provider));
    // Claim only the new PTY, never the terminal running cargo test.
    let mut command = Command::new("setsid");
    command
        .arg("--ctty")
        .arg(binary.get_program())
        .current_dir(&sandbox.project);
    for (key, value) in binary.get_envs() {
        match value {
            Some(v) => command.env(key, v),
            None => command.env_remove(key),
        };
    }
    let process = command
        .env("TERM", "xterm-256color")
        .env("VYBRID_MESH_TERMINAL", Primary::adapter(sandbox))
        .env("VYBRID_RUST_LSP_COMMAND", "missing-mesh-test-analyzer")
        .env("TOKIO_WORKER_THREADS", "2")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    drop(command);
    let mut reader = master.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut pending = Vec::new();
    let expect = move |needle: &[u8]| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(n) = pending
                .windows(needle.len())
                .position(|part| part == needle)
            {
                let received = String::from_utf8_lossy(&pending[..n + needle.len()]).into_owned();
                pending.drain(..n + needle.len());
                return received;
            }
            pending.extend(
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|_| {
                        panic!(
                            "missing {:?} in {:?}",
                            String::from_utf8_lossy(needle),
                            String::from_utf8_lossy(&pending)
                        )
                    }),
            );
        }
    };
    (Primary { process, sandbox }, master, expect)
}

#[test]
fn chat_enter_submits_one_multiline_draft_and_markdown_is_display_only() {
    let sandbox = Sandbox::with_crate(true);
    let reply = "## Results\n**Ready** to run `cargo test`.\n```sh\n## literal\n```";
    let provider = Provider::start(vec![Reply::Text(reply), Reply::Text("Received.")], vec![]);
    let (_session, mut master, mut expect) = interactive_pty(&sandbox, &provider);
    expect(b"You>");
    master
        .write_all(b"First line\x1b[13;2uSecond line")
        .unwrap();
    let drawing = expect(b"Second line");
    assert!(drawing.contains('│'));
    assert!(provider.requests(Agent::Implementer).is_empty());
    master.write_all(b"\r").unwrap();
    let output = expect(b"## literal");
    let output = console::strip_ansi_codes(&output);
    assert!(output.contains("Results"));
    assert!(output.contains("Ready to run cargo test."));
    assert!(!output.contains("## Results") && !output.contains("**") && !output.contains('`'));
    expect(b"You>");
    master
        .write_all(b"Another\nline\x1b[200~\r\npasted\x1b[201~\r")
        .unwrap();
    expect(b"Received.");
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 2);
    assert_eq!(
        last_message(&requests[0])["content"],
        "First line\nSecond line"
    );
    assert_eq!(
        last_message(&requests[1])["content"],
        "Another\nline\npasted"
    );
    assert!(requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "assistant" && m["content"] == reply));
}

#[test]
fn primary_reasoning_panel_preserves_drafts_and_never_sends_display_text() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            Reply::Delta(json!({
                "reasoning_content":"alternate trace",
                "reasoning_details":[
                    {"type":"reasoning.encrypted","data":"opaque payload"},
                    {"type":"reasoning.summary","summary":"Checked the target."}
                ],
                "content":"Ready now."
            })),
            Reply::Delta(
                json!({"reasoning_content":"Visible thinking.", "content":"Second answer."}),
            ),
            Reply::Text("Plain answer."),
        ],
        vec![],
    );
    let (_session, mut master, mut expect) = interactive_pty(&sandbox, &provider);
    expect(b"You>");
    master.write_all(b"Inspect.\r").unwrap();
    let folded = expect(b"Ctrl+O expand");
    assert!(folded.contains("Ready now.") && folded.contains("▸ Reasoning summary"));
    assert!(!folded.contains("Checked the target.") && !folded.contains("alternate trace"));
    expect(b"You>");
    master.write_all(b"/reasoning\r").unwrap();
    expect(b"Ctrl+O collapse");
    expect(b"Checked the target.");
    expect(b"You>");
    master.write_all(b"Next tas.\x1b[D\x0f").unwrap();
    expect(b"Ctrl+O expand");
    master.write_all(b"\x0f").unwrap();
    expect(b"Checked the target.");
    master.write_all(b"k\r").unwrap();
    let next = expect(b"Ctrl+O expand");
    assert!(next.contains("Second answer.") && next.contains("▸ Thinking"));
    assert!(!next.contains("Visible thinking."));
    expect(b"You>");
    master.write_all(b"\x0f").unwrap();
    expect(b"Visible thinking.");
    master.write_all(b"Finish.\r").unwrap();
    expect(b"Plain answer.");
    assert!(!expect(b"You>").contains("Ctrl+O"));
    master.write_all(b"/reasoning\r").unwrap();
    expect(b"No reasoning summary is available");
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 3);
    assert_eq!(last_message(&requests[1])["content"], "Next task.");
    let history = requests[2]["messages"].to_string();
    for hidden in [
        "/reasoning",
        "Checked the target.",
        "alternate trace",
        "opaque payload",
        "Visible thinking.",
    ] {
        assert!(!history.contains(hidden));
    }
}

#[test]
fn primary_reasoning_panel_pages_and_resets_on_new_conversation() {
    let sandbox = Sandbox::with_crate(true);
    let summary = (1..=30)
        .map(|n| format!("Result {n} verified."))
        .collect::<Vec<_>>()
        .join("\n");
    let provider = Provider::start(
        vec![Reply::Delta(
            json!({"reasoning_summary": summary, "content":"Finished."}),
        )],
        vec![],
    );
    let (_session, mut master, mut expect) = interactive_pty(&sandbox, &provider);
    expect(b"You>");
    master.write_all(b"Check results.\r").unwrap();
    expect(b"Ctrl+O expand");
    expect(b"You>");
    master.write_all(b"\x0f").unwrap();
    let first = expect(b"1/2  PgUp/PgDn");
    assert!(first.contains("Result 1 verified."));
    assert!(!first.contains("Result 30 verified."));
    master.write_all(b"\x1b[6~").unwrap();
    expect(b"Result 30 verified.");
    expect(b"2/2  PgUp/PgDn");
    master.write_all(b"\x1b[5~").unwrap();
    expect(b"Result 1 verified.");
    expect(b"You>");
    master.write_all(b"/new\r").unwrap();
    expect(b"Started new conversation");
    assert!(!expect(b"You>").contains("Reasoning summary"));
    master.write_all(b"/reasoning\r").unwrap();
    expect(b"No reasoning summary is available");
    assert_eq!(provider.requests(Agent::Implementer).len(), 1);
}

#[test]
fn interactive_completion_limit_switches_only_this_turn_or_stops() {
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::start(
        vec![
            Reply::Tool("read_file", json!({"file_path":"src/lib.rs"})),
            Reply::Length("unfinished answer"),
            Reply::Tool("read_file", json!({"file_path":"Cargo.toml"})),
            Reply::Text("Recovered."),
            Reply::Length("cancel me"),
            Reply::Length("cut off again"),
            Reply::Length("even the alternative hit its limit"),
        ],
        vec![],
    );
    let (_session, mut master, mut expect) = interactive_pty(&sandbox, &provider);
    expect(b"You>");
    master.write_all(b"Inspect the library.\r").unwrap();
    expect(b"Different loaded LM Studio model ID");
    master.write_all(b"alternate\r").unwrap();
    expect(b"Recovered.");
    expect(b"You>");
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2]["model"], "alternate");
    assert_eq!(requests[3]["model"], "alternate");
    assert_eq!(requests[2]["tools"], requests[1]["tools"]);
    assert!(requests[2]["messages"]
        .as_array()
        .unwrap()
        .starts_with(requests[1]["messages"].as_array().unwrap()));
    assert!(!requests[2]["messages"]
        .to_string()
        .contains("unfinished answer"));

    master.write_all(b"Stop this turn.\r").unwrap();
    expect(b"Different loaded LM Studio model ID");
    master.write_all(b"\r").unwrap();
    expect(b"You>");
    let requests = provider.requests(Agent::Implementer);
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[4]["model"], "scripted-model");

    master.write_all(b"Try another task.\r").unwrap();
    expect(b"Different loaded LM Studio model ID");
    master.write_all(b"alternate\r").unwrap();
    expect(b"VYBRID_MAX_COMPLETION_TOKENS");
    expect(b"You>");
    assert_eq!(provider.requests(Agent::Implementer).len(), 7);
}

#[test]
fn primary_pty_accepts_a_command_and_enter_in_one_write_between_notifications() {
    use rustix::termios::{tcsetwinsize, Winsize};
    let sandbox = Sandbox::with_crate(true);
    let provider = Provider::scripted(|agent, request| {
        if user_text(request).contains("MESH CHAT") {
            std::thread::sleep(Duration::from_millis(500));
            return Some(Reply::Text("All five workers are ready."));
        }
        if user_text(request).contains("MESH ASSIGNMENT 1")
            && !user_text(request).contains("Resume from control")
        {
            return Some(Reply::Text("BLOCKED INPUT Waiting for guidance."));
        }
        simple_response(agent, request)
    });
    let (mut primary, mut master, mut expect) = interactive_pty(&sandbox, &provider);
    expect(b"You>");
    master.write_all(b"/mesh\r").unwrap();
    expect(b"5/5 online");
    expect(b"You>");
    master.write_all(b"/mesh\r").unwrap();
    expect(b"5/5 online");
    expect(b"You>");
    master.write_all(b"/chat Are the workers ready?\r").unwrap();
    expect(b"Primary is preparing a reply");
    expect(b"You>");
    master.write_all(b"/da").unwrap();
    expect(b"Primary> All five workers are ready.");
    expect(b"/da");
    master.write_all(b"sh\r").unwrap();
    expect(b"\x1b[?1049h");
    expect("━┓ ┏━       ━┓       •  ━┓   ┳┳┓   ┓".as_bytes());
    expect(" ┃ ┃  ━┓ ┏━  ┣━┓ ┏━┓ ┃ ┏━┫   ┃┃┃┏┓┏┣┓   Primary    5/5 online".as_bytes());
    expect(" ┃ ┃   ┃ ┃   ┃ ┃ ┃   ┃ ┃ ┃   ┛ ┗┗ ┛┛┗".as_bytes());
    expect(" ┗━┛   ┗━┫   ┗━┛ ┛   ┃ ┗━┛".as_bytes());
    expect("        ━┛".as_bytes());
    master.write_all(b"q").unwrap();
    expect(b"\x1b[?1049l");
    expect(b"You>");
    // Resize and press a key together, then re-enter before the prompt redraw.
    for (rows, cols, key) in [(10, 34, b'q'), (36, 112, b'\x1b')]
        .into_iter()
        .cycle()
        .take(8)
    {
        master.write_all(b"/dash\r").unwrap();
        expect(b"\x1b[?1049h");
        tcsetwinsize(
            &master,
            Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        master.write_all(&[key]).unwrap();
        expect(b"\x1b[?1049l");
    }
    // A line queued in canonical mode can arrive with Enter translated to LF.
    expect(b"You>");
    master.write_all(b"/mesh Document the project.\r").unwrap();
    expect(b"Primary");
    primary.wait(|p| {
        p.report()
            .is_some_and(|r| r["workers"][0]["status"] == "Blocked")
    });
    master.write_all(b"/dashboard\n").unwrap();
    expect(b"\x1b[?1049h");
    let attached = run_with_input(
        &mut sandbox.command(Some(&provider)),
        "/control\n/status\n/mesh guide 1 Resume from control\n/mesh retry 1\n/detach\nexit\n",
    );
    assert!(String::from_utf8_lossy(&attached.stdout).contains("Retry requested"));
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    assert_eq!(
        primary.report().unwrap()["phase"],
        "READY_FOR_HUMAN_TESTING"
    );
    master.write_all(b"q").unwrap();
    expect(b"\x1b[?1049l");
    expect(b"You>");
    master.write_all(b"\x1b[200~/mesh stop\x1b[201~\r").unwrap();
    expect(b"Mesh stopped");
    expect(b"You>");
    master.write_all(b"exit\r").unwrap();
    expect(b"Goodbye!");
    assert!(primary.process.wait().unwrap().success());
}

#[test]
fn capped_workers_retain_drafts_without_replaying_the_assignment() {
    let draft: &str = format!("Draft for a small edit {} end of draft", "λ".repeat(6000)).leak();
    for length in [true, false] {
        let sandbox = Sandbox::with_crate(true);
        let provider = Provider::scripted(move |agent, request| {
            if user_text(request).contains("MESH ASSIGNMENT 1") {
                return Some(if length {
                    Reply::Length(draft)
                } else {
                    Reply::Tool("read_file", json!({"file_path":"src/lib.rs"}))
                });
            }
            simple_response(agent, request)
        });
        let mut primary = Primary::with_rounds(&sandbox, &provider, 2);
        primary.enter("/mesh Preserve unfinished work");
        primary.wait(|p| {
            p.report()
                .is_some_and(|r| r["phase"] == "Waiting for guidance, retry or reassignment")
        });
        let report = primary.report().unwrap();
        let worker = &report["workers"][0];
        assert_eq!(worker["status"], "Blocked");
        let calls: Vec<_> = provider
            .requests(Agent::Implementer)
            .into_iter()
            .filter(|r| user_text(r).contains("MESH ASSIGNMENT 1"))
            .collect();
        if length {
            assert_eq!(calls.len(), 3);
            assert!(calls[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "assistant"
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("Draft for a small edit")
                            && s.ends_with("end of draft")
                            && s.len() < 2200)
                    && m["tool_calls"].is_null()));
            assert!(worker["handoff"]
                .to_string()
                .contains("Three completion limits"));
        } else {
            assert_eq!(calls.len(), 2);
            assert!(worker["handoff"]
                .to_string()
                .contains("Reached 2 tool rounds"));
        }
        primary.enter("/mesh cancel");
        primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
        primary.finish();
    }
}

#[test]
fn operational_blocker_and_integration_gap_are_repaired_without_operator_input() {
    let sandbox = Sandbox::with_crate(true);
    let integrations = std::sync::atomic::AtomicUsize::new(0);
    let provider = Provider::scripted(move |agent, request| {
        let text = user_text(request);
        if text.contains("MESH DELEGATION") && text.contains("Original assignments:") {
            return Some(Reply::Text(
                r#"{"repairs":[{"id":1,"instructions":"Verify the missing edge case"}]}"#,
            ));
        }
        if text.contains("MESH ASSIGNMENT 1")
            && !text.contains("ADJUST:")
            && !text.contains("missing edge case")
        {
            return Some(Reply::Text("BLOCKED Need to work in smaller steps."));
        }
        if text.contains("MESH INTEGRATION")
            && integrations.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
        {
            return Some(Reply::Text("BLOCKED Missing evidence for a boundary case."));
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Handle a temporary blocker");
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(
        report["phase"], "READY_FOR_HUMAN_TESTING",
        "{}",
        report["result"]
    );
    assert_eq!(report["repairs"], 1);
    assert!(report["events"]
        .to_string()
        .contains("Retrying assignment 1"));
    assert!(
        report["events"].to_string().contains("unit tests passed"),
        "{}",
        report["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e.to_string().contains("Preview"))
            .map(Value::to_string)
            .collect::<String>()
    );
    let calls = provider.requests(Agent::Implementer);
    let reviews: Vec<_> = calls
        .iter()
        .filter(|r| user_text(r).starts_with("MESH SUPPORT"))
        .collect();
    assert_eq!(reviews.len(), 1);
    assert!(user_text(reviews[0]).starts_with("MESH SUPPORT 5"));
    let tools = tool_names(reviews[0]);
    assert!(
        tools.contains(&"run_targeted_test")
            && !tools.contains(&"edit_file")
            && !tools.contains(&"create_file")
    );
    assert_eq!(provider.requests(Agent::Verifier).len(), 1);
    primary.finish();
}

#[test]
fn slow_review_yields_to_a_runnable_owner_after_automatic_reconnect() {
    let sandbox = Sandbox::with_crate(true);
    let hold = sandbox.home.join("hold-third");
    fs::write(&hold, "disabled").unwrap();
    let provider = Provider::scripted(|agent, request| {
        if user_text(request).contains("MESH SUPPORT 5") {
            return Some(Reply::Stall(Duration::from_secs(60)));
        }
        if user_text(request).contains("MESH ASSIGNMENT 3") && count_calls(request) == 0 {
            return Some(Reply::Tool("run_targeted_test", json!({"filter":"test"})));
        }
        simple_response(agent, request)
    });
    let mut primary = Primary::start(&sandbox, &provider);
    primary.enter("/mesh Reconnect and prioritize implementation");
    primary.wait(|p| p.log().contains("Agent 03 Disconnected"));
    fs::remove_file(hold).unwrap();
    primary.wait(|p| p.report().is_some_and(|r| r["busy"] == false));
    let report = primary.report().unwrap();
    assert_eq!(
        report["phase"], "READY_FOR_HUMAN_TESTING",
        "{}",
        report["result"]
    );
    assert_eq!(report["workers"][2]["generation"], 2);
    assert_eq!(report["workers"][4]["generation"], 1);
    assert!(report["events"]
        .to_string()
        .contains("run_targeted_test • ok"));
    assert!(report["reviews"]
        .to_string()
        .contains("Advisory review time limit reached"));
    primary.finish();
}
