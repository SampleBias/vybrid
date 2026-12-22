//! Fold an explicit, bounded read into the user's first ordinary chat request.
//! On any ambiguity, keep the ordinary model-directed tool path.
use crate::client::groq::{FunctionCall, Message, ToolCall};
use crate::conversation::{estimate_message_tokens, Conversation};
use crate::{lifecycle, metrics::TaskMetrics, project_context, role::AgentRole};
use console::style;
use regex::Regex;
use rustix::fs::{self, Mode, OFlags};
use serde_json::json;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::LazyLock;

const MAX_FILES: usize = 4;
const MAX_BYTES: usize = 6 * 1024;

#[derive(Debug, PartialEq)]
struct FileRequest<'a> {
    paths: Vec<&'a str>,
    edit: bool,
}

/// Only a leading whole-file read or a direct edit target. Never search prose,
/// quoted examples or pasted logs for path-like strings.
fn requested_files(input: &str) -> Option<FileRequest<'_>> {
    static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
        let start = r"(?i-u)^(?:(?:can|could|would) you )?(?:please )?";
        let path = r"(?:\./)?(?:[a-z0-9_-]+/)*(?:[a-z0-9_-]+\.rs|Cargo\.toml)";
        let file = format!("(?:{path}|`{path}`)");
        let list = format!(r"{file}(?:(?:, *(?:and )?| and ){file})*");
        let end = r"(?:$|\.(?:\s|$)| and (?:change|edit|update|replace|explain|summarize|compare|report|tell) )";
        let read = format!(r"read (?:the )?(?:files? )?(?P<read>{list}){end}");
        let edit = format!(
            r"(?:edit|(?:change|update|rename) [a-z0-9_ -]{{1,64}} in) (?P<edit>{file}) (?:from|to) "
        );
        Regex::new(&format!(r"{start}(?:{read}|{edit})")).expect("valid explicit file request")
    });
    let request = REQUEST.captures(input.trim())?;
    let list = request
        .name("read")
        .or_else(|| request.name("edit"))?
        .as_str();
    let mut paths = Vec::new();
    for word in list.split([',', ' ']) {
        if word.is_empty() || word.eq_ignore_ascii_case("and") {
            continue;
        }
        let path = word.trim_matches('`').trim_start_matches("./");
        if path.len() > 256
            || path.split('/').any(|part| {
                matches!(
                    part.to_ascii_lowercase().trim_end_matches(".rs"),
                    "target" | "credentials" | "secrets" | "private_key"
                )
            })
        {
            return None;
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() > MAX_FILES {
            return None;
        }
    }
    Some(FileRequest {
        paths,
        edit: request.name("edit").is_some(),
    })
}

// Walk from an open project directory. Never follow a symlink, even if a
// parent is replaced between the Git check and the open.
fn read_source(root: &Path, path: &str, remaining: usize) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = fs::open(root, flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let mut parts = path.split('/');
    let name = parts.next_back()?;
    for part in parts {
        dir = fs::openat(&dir, part, flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    }
    let file = File::from(fs::openat(&dir, name, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > remaining as u64 {
        return None;
    }
    let mut text = String::new();
    file.take(remaining as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 == meta.len() && !text.contains('\0')).then_some(text)
}

async fn snapshot(paths: &[&str]) -> Option<String> {
    let root = project_context::current_project_root();
    // Match literal tracked paths. Read the working files, never staged copies.
    let mut args = vec![
        "--no-optional-locks",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "ls-files",
        "-z",
        "--cached",
        "--",
    ];
    args.extend_from_slice(paths);
    let tracked = lifecycle::git(&root, &args, None).await.ok()?;
    if !paths
        .iter()
        .all(|path| tracked.split_terminator('\0').any(|p| p == *path))
    {
        return None;
    }
    let names: Vec<_> = paths.iter().map(|path| path.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let mut files = Vec::with_capacity(names.len());
        let mut remaining = MAX_BYTES;
        for path in names {
            let text = read_source(&root, &path, remaining)?;
            remaining -= text.len();
            files.push(format!(
                "Content of '{path}' (complete, {} bytes):\n\n{text}",
                text.len()
            ));
        }
        Some(files.join("\n\n---\n\n"))
    })
    .await
    .ok()?
}

pub async fn attach(
    input: &str,
    conversation: &mut Conversation,
    role: AgentRole,
    budget: u32,
    metrics: &TaskMetrics,
) {
    let Some(FileRequest { paths, edit }) = requested_files(input) else {
        return;
    };
    let (name, args) = match paths.as_slice() {
        [path] => ("read_file", json!({"file_path": path})),
        _ => ("read_multiple_files", json!({"file_paths": paths})),
    };
    let arguments = args.to_string();
    if role != AgentRole::Implementer || role.check_call(name, &arguments).is_err() {
        return;
    }
    let Some(files) = snapshot(&paths).await else {
        return;
    };
    // A follow-up edit often targets a file read in the preceding turn.
    // Compare a fresh, path-labelled read against the still-visible result.
    // Never rely on a timestamp, an earlier directory or a compacted summary.
    if edit && already_visible(conversation, &files) {
        return;
    }
    // The harness performed this read locally. Represent the action as a
    // complete tool group so source text never carries user authority.
    let id = format!("local_{}", metrics.id);
    let call = Message {
        role: "assistant".into(),
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.clone(),
            call_type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments,
            },
        }]),
        tool_call_id: None,
    };
    // Avoid triggering a summary request to save a read.
    let room = budget.saturating_sub(conversation.estimate_active_tokens());
    let cost = estimate_message_tokens(&call) + (files.len() + id.len()).div_ceil(4) as u32;
    if cost > room {
        return;
    }
    conversation.add_assistant_message(call);
    conversation.add_tool_result(&id, &files);
    metrics.file_context(paths.len(), files.len());
    println!(
        "{}",
        style(format!("Read {} for this request", paths.join(", "))).dim()
    );
}

fn already_visible(conversation: &Conversation, files: &str) -> bool {
    let [.., result, answer, task] = conversation.active_tail() else {
        return false;
    };
    task.role == "user"
        && answer.role == "assistant"
        && result.role == "tool"
        && result
            .tool_call_id
            .as_deref()
            .is_some_and(|id| id.starts_with("local_"))
        && result
            .content
            .as_deref()
            .is_some_and(|text| text.contains(files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn requested_paths(input: &str) -> Option<Vec<&str>> {
        requested_files(input).map(|request| request.paths)
    }

    #[test]
    fn takes_only_a_direct_read_and_preserves_the_requested_order() {
        assert_eq!(
            requested_paths(
                "Please read `src/lib.rs`, src/fees.rs and ./src/limits.rs. What is the fee?"
            )
            .unwrap(),
            ["src/lib.rs", "src/fees.rs", "src/limits.rs"]
        );
        assert_eq!(
            requested_paths("Can you read src/lib.rs and update the base fee?").unwrap(),
            ["src/lib.rs"]
        );
        assert_eq!(
            requested_paths("Read Cargo.toml, a.rs, and `a.rs`").unwrap(),
            ["Cargo.toml", "a.rs"]
        );
        assert_eq!(
            requested_paths("Change the base fee in src/fees.rs from 12 to 14.").unwrap(),
            ["src/fees.rs"]
        );
        assert_eq!(
            requested_paths("Edit `src/lib.rs` to use a new type").unwrap(),
            ["src/lib.rs"]
        );
    }

    #[test]
    fn skips_mentions_indirect_requests_restricted_paths_and_partial_reads() {
        for input in [
            "What is in src/lib.rs?",
            "Don't read src/lib.rs",
            "Read src/lib.rs if needed",
            "Read src/lib.rs lines 8-12",
            "Explain how to change BASE in src/lib.rs from 1 to 2.",
            "Change the path in ../outside.rs to another file.",
            "Change the path in src/fees.rs only if the tests fail.",
            "Read src/lib.rs:10",
            "Read foo.rs and bar.rs:1",
            "Read only the first line of src/lib.rs",
            "Read foo.rs and .env",
            "Read .env",
            "Read .env.rs",
            "Read ~/.cargo/credentials.toml",
            "Read .vybrid/docs.rs",
            "Read ../private.rs",
            "Read nested/../lib.rs",
            "Read /etc/index.rs",
            "Read .git/config.rs",
            "Read src/*.rs",
            "Read target/source.rs",
            "Read src/secrets.rs",
            "Read a.rs, b.rs, c.rs, d.rs, e.rs",
            "Read `src/lib.rs",
            "Read src/main.rs.bak",
        ] {
            assert_eq!(requested_paths(input), None, "{input}");
        }
    }

    #[test]
    fn reads_only_complete_bounded_regular_utf8_files_without_following_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let read = |name| read_source(root, name, 4);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "🦀").unwrap();
        assert_eq!(read("src/a.rs").as_deref(), Some("🦀"));
        assert_eq!(read_source(root, "src/a.rs", 3), None);
        assert_eq!(read("missing.rs"), None);
        assert_eq!(read("src"), None);
        symlink("src", root.join("linked")).unwrap();
        symlink("src/a.rs", root.join("b.rs")).unwrap();
        assert_eq!(read("linked/a.rs"), None);
        assert_eq!(read("b.rs"), None);
        std::fs::hard_link(root.join("src/a.rs"), root.join("copy.rs")).unwrap();
        assert_eq!(read("copy.rs"), None);
        for bytes in [&b"a\0b"[..], &[0xff]] {
            std::fs::write(root.join("binary.rs"), bytes).unwrap();
            assert_eq!(read("binary.rs"), None);
        }
    }
}
