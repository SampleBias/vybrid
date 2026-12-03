// Declared first: its macros replace `println!` and its siblings in every module below.
#[macro_use]
pub mod stdio;

pub mod cli;
pub mod client;
pub mod compaction;
pub mod config;
pub mod conversation;
pub mod lifecycle;
pub mod lsp;
pub mod memory;
pub mod metrics;
pub mod process_tree;
pub mod project_context;
pub mod project_docs;
pub mod project_index;
pub mod role;
pub mod rust_agent_reference;
pub mod shell;
pub mod skills;
pub mod tools;
pub mod ui;
