use crate::client::groq::{FunctionDef, Tool};
use serde_json::json;
use std::sync::LazyLock;

/// Tool definitions are part of the prompt-cache prefix on Groq, so the same
/// `Vec` is built once and reused for every request (identical bytes each time).
static ALL_TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(build_all_tools);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ToolProfile {
    Full,
    Navigate,
    Edit,
    Build,
    Verify,
    None,
}

#[allow(dead_code)]
pub fn get_tools_for_profile(profile: ToolProfile) -> Vec<Tool> {
    let names: &[&str] = match profile {
        ToolProfile::Full => return get_all_tools().to_vec(),
        ToolProfile::Navigate => &[
            "read_project_index",
            "generate_project_index",
            "list_memory_topics",
            "read_memory_topic",
            "search_memory_transcripts",
            "read_file",
            "read_multiple_files",
            "enhanced_grep",
            "rust_project_snapshot",
            "cargo_metadata",
            "run_cargo",
            "rust_lsp_query",
        ],
        ToolProfile::Edit => &[
            "read_project_index",
            "list_memory_topics",
            "read_memory_topic",
            "search_memory_transcripts",
            "read_file",
            "read_multiple_files",
            "enhanced_grep",
            "edit_file",
            "create_file",
            "run_cargo",
            "cargo_metadata",
            "rust_project_snapshot",
            "rust_lsp_query",
        ],
        ToolProfile::Build => &[
            "run_cargo",
            "cargo_metadata",
            "rust_project_snapshot",
            "rust_lsp_query",
            "read_file",
        ],
        ToolProfile::Verify => &[
            "read_project_index",
            "read_file",
            "read_multiple_files",
            "enhanced_grep",
            "run_cargo",
            "cargo_metadata",
            "rust_project_snapshot",
        ],
        ToolProfile::None => &[],
    };

    get_all_tools()
        .iter()
        .filter(|tool| names.contains(&tool.function.name.as_str()))
        .cloned()
        .collect()
}

/// All available tools for function calling (cached; stable across requests).
pub fn get_all_tools() -> &'static [Tool] {
    &ALL_TOOLS
}

// Advertise one spelling for each required write argument. The executor
// still accepts older aliases, including in already-started conversations.
fn build_all_tools() -> Vec<Tool> {
    vec![
        // File reading
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "read_file".to_string(),
                description: "Read a file or range. Lines start at 1. A file larger than the page, with no start_line, line_count, or symbol, returns an outline. symbol matches a top-level Rust item name exactly. Continue with start_byte=next_byte (overrides start_line). For 2+ files, prefer read_multiple_files or parallel read_file calls.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "start_byte": {"type": "integer", "minimum": 0},
                        "line_count": {"type": "integer"},
                        "max_bytes": {"type": "integer"},
                        "symbol": {"type": "string", "description": "Exact top-level item name, such as run_turn."}
                    },
                    "required": ["file_path"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "read_multiple_files".to_string(),
                description: "Read several files in one turn (preferred over sequential read_file calls). Continue partial files with read_file.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"file_paths": {"type": "array", "items": {"type": "string"}}},
                    "required": ["file_paths"]
                }),
            },
        },
        // File creation
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "create_file".to_string(),
                description: "Create or overwrite a file with content.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "create_multiple_files".to_string(),
                description: "Create or overwrite small files. Each needs path and content.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "files": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                                "required": ["path", "content"]
                            }
                        }
                    },
                    "required": ["files"]
                }),
            },
        },
        // File editing
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "edit_file".to_string(),
                description: r#"Replace one exact match. Send all three strings together, e.g. {"path":"src/lib.rs","original_snippet":"old","new_snippet":"new"}. Add adjacent context for duplicates. dry_run previews only."#.to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "original_snippet": {"type": "string", "description": "Exact existing text including whitespace."},
                        "new_snippet": {"type": "string", "description": "Required replacement text. Use an empty string to delete."},
                        "context_before": {"type": "string"},
                        "context_after": {"type": "string"},
                        "dry_run": {"type": "boolean"}
                    },
                    "required": ["path", "original_snippet", "new_snippet"]
                }),
            },
        },
        // Shell execution
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "execute_bash_command".to_string(),
                description: "Run a Bash command in working_directory (defaults to cwd).".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string"},
                        "description": {"type": "string"},
                        "working_directory": {"type": "string"}
                    },
                    "required": ["command"]
                }),
            },
        },
        // Cargo (structured; preferred over raw shell for Rust projects)
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "run_cargo".to_string(),
                description: "Run a Cargo subcommand. check, test, and clippy default to JSON diagnostics; pass diagnostic_format human for the compiler log. Use literal extra_args without shell syntax.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "subcommand": {"type": "string"},
                        "release": {"type": "boolean"},
                        "package": {"type": "string"},
                        "manifest_path": {"type": "string"},
                        "extra_args": {"type": "array", "items": {"type": "string"}},
                        "diagnostic_format": {"type": "string", "enum": ["human", "json"]},
                        "working_directory": {"type": "string"}
                    },
                    "required": ["subcommand"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "explain_rust_diagnostic".to_string(),
                description: "Explain rustc codes or Rust topics. Reference topics include cargo, compile, diagnostics and review.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"code_or_topic": {"type": "string"}},
                    "required": ["code_or_topic"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "cargo_metadata".to_string(),
                description: "Get workspace metadata JSON without dependencies.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "manifest_path": {"type": ["string", "null"]},
                        "working_directory": {"type": ["string", "null"]}
                    }
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "rust_project_snapshot".to_string(),
                description: "Summarize crates, targets, editions, features and dependencies.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "manifest_path": {"type": ["string", "null"]},
                        "working_directory": {"type": ["string", "null"]}
                    }
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "rust_lsp_query".to_string(),
                description: "Query rust-analyzer. Supply operation and file_path (alias path) except for status or global diagnostics. Positions are zero-based UTF-16.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": [
                                "status",
                                "diagnostics",
                                "hover",
                                "definition",
                                "references",
                                "document_symbols",
                                "completion",
                                "code_actions",
                                "formatting"
                            ]
                        },
                        "file_path": {"type": ["string", "null"]},
                        "path": {"type": ["string", "null"]},
                        "line": {"type": ["integer", "null"]},
                        "character": {"type": ["integer", "null"]}
                    }
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "read_project_index".to_string(),
                description: "Read the project file list. Interactive chat can preview a missing index.md without saving.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "generate_project_index".to_string(),
                description: "Save the project file list to index.md and return it in chat. Use force only with permission to replace a handwritten index.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"force": {"type": "boolean"}},
                    "required": []
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "list_memory_topics".to_string(),
                description: "List project memory topic names.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "read_memory_topic".to_string(),
                description: "Read one relative memory topic by name, with or without .md.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"topic": {"type": "string"}},
                    "required": ["topic"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "search_memory_transcripts".to_string(),
                description: "Find a specific identifier, path, symbol or error in past sessions. Use at least two characters.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "case_sensitive": {"type": "boolean"},
                        "max_matches": {"type": "integer"}
                    },
                    "required": ["query"]
                }),
            },
        },
        // Enhanced grep
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "enhanced_grep".to_string(),
                description: "Search file contents by regex in file_paths or file_path (alias path). Use files or globs like src/**/*.rs.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "file_paths": {"type": "array", "items": {"type": "string"}},
                        "file_path": {"type": "string"},
                        "path": {"type": "string"},
                        "context_lines": {"type": "integer"},
                        "case_sensitive": {"type": "boolean"},
                        "max_matches": {"type": "integer"}
                    }
                }),
            },
        },
        // Google search
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "google_search".to_string(),
                description: "Search Google via SerpAPI.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}, "num_results": {"type": "integer"}},
                    "required": ["query"]
                }),
            },
        },
        // Project structure
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "create_project_structure".to_string(),
                description: "Create tasks/todo.md, docs/activity.md and docs/PROJECT_README.md. Existing files are preserved unless overwrite_existing is true.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "project_name": {"type": "string"},
                        "overwrite_existing": {"type": "boolean"}
                    },
                    "required": []
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "get_current_todo_items".to_string(),
                description: "List incomplete tasks in todo.md.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "mark_todo_complete".to_string(),
                description: "Check off a task by its text in todo.md.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"task_description": {"type": "string"}},
                    "required": ["task_description"]
                }),
            },
        },
        Tool {
            tool_type: "function".to_string(),
            function: FunctionDef {
                name: "run_independent_review".to_string(),
                description: "Run gates and a fresh read-only verifier on current changes."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "requirements": {"type": "string"},
                        "focus": {"type": "string"}
                    },
                    "required": ["requirements"]
                }),
            },
        },
    ]
}
