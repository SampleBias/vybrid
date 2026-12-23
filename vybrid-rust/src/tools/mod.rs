pub mod cargo;
pub mod definitions;
pub mod executor;
pub mod file_ops;
pub mod grep;
pub mod memory;
pub mod output;
pub mod project;
pub mod review;
pub mod rust;
pub mod search;
pub mod shell;

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

static CHILD_STDIN_DETACHED: AtomicBool = AtomicBool::new(false);

/// Give every process a tool starts an empty standard input from now on. A
/// headless run calls this so that no command can wait on input nobody will type.
pub fn detach_child_stdin() {
    CHILD_STDIN_DETACHED.store(true, Ordering::Relaxed);
}

/// Standard input for a process started by a tool.
pub(crate) fn child_stdin() -> Stdio {
    if CHILD_STDIN_DETACHED.load(Ordering::Relaxed) || crate::stdio::quiet() {
        Stdio::null()
    } else {
        Stdio::inherit()
    }
}
