//! Ending a process together with everything it started.
//!
//! Killing a child process ends that one process. What it started keeps
//! running: a verifier killed at its time limit left its `cargo`, `rustc` and
//! test processes behind, holding the build lock.
//!
//! The descendants are found through their parent IDs, not through a process
//! group. A group of its own would take the child out of the terminal's
//! foreground group and out of the group a supervising program kills, so
//! Ctrl+C and such a kill would no longer reach it.

/// Provider keys and mesh credentials have no place in project tools.
pub fn strip_credentials(cmd: &mut tokio::process::Command) {
    for key in [
        "GROQ_API_KEY",
        "LM_STUDIO_API_KEY",
        "OPENROUTER_API_KEY",
        "SERPAPI_KEY",
        "VYBRID_MESH_TICKET",
        "VYBRID_MESH_VERIFIER",
    ] {
        cmd.env_remove(key);
    }
}

#[cfg(unix)]
tokio::task_local! {
    pub static CANCELLATION: tokio_util::sync::CancellationToken;
}

pub async fn cancelled() {
    #[cfg(unix)]
    if let Ok(token) = CANCELLATION.try_with(Clone::clone) {
        return token.cancelled().await;
    }
    std::future::pending().await
}

/// Kill `root` and every process descended from it.
///
/// `root` must be a child of this process that has not been waited for, so
/// that its ID cannot have passed to another process. Descendants that were
/// handed to another parent before the call are not found. Where processes
/// cannot be listed this ends `root` alone, and outside Unix it does nothing,
/// so the caller still has to kill and wait for its child.
///
/// The processes are stopped first and killed last. If this process ends in
/// between, they stay stopped.
#[cfg(unix)]
pub async fn kill(root: u32) {
    // Signals to 0 and 1 would go to this process's own group and to init.
    if root <= 1 {
        return;
    }
    let mut tree = vec![root];
    let mut level = vec![root];
    while !level.is_empty() {
        // A stopped process can neither start a child nor wait for one. The
        // children listed next are therefore all it has, and their IDs stay
        // theirs even if they exit before the signal reaches them.
        signal("STOP", &level).await;
        let table = process_table().await;
        level = children(&table, &level);
        tree.extend(&level);
    }
    // Children before parents, for the same reason: an ended child keeps its
    // ID for as long as its stopped parent lives.
    tree.reverse();
    signal("KILL", &tree).await;
}

#[cfg(not(unix))]
pub async fn kill(_root: u32) {}

/// The processes in `table` whose parent is one of `parents`.
#[cfg(unix)]
fn children(table: &[(u32, u32)], parents: &[u32]) -> Vec<u32> {
    table
        .iter()
        .filter(|(_, parent)| parents.contains(parent))
        .map(|(process, _)| *process)
        .collect()
}

/// Send the signal `name` to each process. The standard library can signal
/// only its own direct child, and only to kill it, so the shell does it.
#[cfg(unix)]
async fn signal(name: &str, processes: &[u32]) {
    let _ = tokio::process::Command::new("sh")
        .args(["-c", "kill -s \"$0\" \"$@\"", name])
        .args(processes.iter().map(u32::to_string))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// Every process this one can see, as (process ID, parent ID). Empty when
/// neither `/proc` nor `ps` is available.
#[cfg(unix)]
async fn process_table() -> Vec<(u32, u32)> {
    if std::path::Path::new("/proc/self/stat").exists() {
        tokio::task::spawn_blocking(proc_table)
            .await
            .unwrap_or_default()
    } else {
        ps_table().await
    }
}

#[cfg(unix)]
async fn ps_table() -> Vec<(u32, u32)> {
    let listing = tokio::process::Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    listing.map_or_else(
        |_| Vec::new(),
        |listing| parse_ps(&String::from_utf8_lossy(&listing.stdout)),
    )
}

#[cfg(unix)]
fn proc_table() -> Vec<(u32, u32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let process = entry.file_name().to_str()?.parse().ok()?;
            // A process that ended since the listing has no `stat` left.
            let stat = std::fs::read(entry.path().join("stat")).ok()?;
            Some((process, parse_stat(&String::from_utf8_lossy(&stat))?))
        })
        .collect()
}

/// The parent ID in one `/proc/<pid>/stat` line: `pid (name) state ppid ...`.
/// The name may itself hold spaces and parentheses, so the fields are counted
/// from the last closing parenthesis.
#[cfg(unix)]
fn parse_stat(stat: &str) -> Option<u32> {
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(1)?.parse().ok()
}

/// The (process ID, parent ID) pairs in the output of `ps -o pid= -o ppid=`.
#[cfg(unix)]
fn parse_ps(listing: &str) -> Vec<(u32, u32)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect()
}

/// Whether `process` is still running. One that was killed but not yet waited
/// for by its parent stays listed as a zombie, and counts as ended.
#[cfg(all(test, unix))]
pub(crate) async fn is_running(process: u32) -> bool {
    if std::path::Path::new("/proc/self/stat").exists() {
        return std::fs::read_to_string(format!("/proc/{process}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
        });
    }
    let state = tokio::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &process.to_string()])
        .output()
        .await
        .map(|listing| String::from_utf8_lossy(&listing.stdout).trim().to_owned())
        .unwrap_or_default();
    !state.is_empty() && !state.starts_with('Z')
}

/// Wait up to five seconds for every process to end, and report whether they did.
#[cfg(all(test, unix))]
pub(crate) async fn all_ended(processes: &[u32]) -> bool {
    for _ in 0..100 {
        let mut running = false;
        for process in processes {
            running |= is_running(*process).await;
        }
        if !running {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn parent_ids_are_read_past_names_with_spaces_and_parentheses() {
        assert_eq!(parse_stat("42 (cargo) S 7 42 42 0 -1"), Some(7));
        assert_eq!(parse_stat("42 (a b) c) R 1234 42 42"), Some(1234));
        assert_eq!(parse_stat("42 (truncated"), None);
        assert_eq!(parse_stat("42 (name) S"), None);

        assert_eq!(
            parse_ps("    1     0\n  812     1\nnot a row\n  900   812\n"),
            vec![(1, 0), (812, 1), (900, 812)]
        );
    }

    #[test]
    fn children_are_the_processes_whose_parent_is_listed() {
        let table = [(10, 1), (11, 10), (12, 10), (13, 11), (20, 1)];
        assert_eq!(children(&table, &[10]), vec![11, 12]);
        assert_eq!(children(&table, &[11, 12]), vec![13]);
        assert!(children(&table, &[13]).is_empty());
    }

    #[tokio::test]
    async fn the_process_table_lists_this_process_under_its_parent() {
        let me = std::process::id();
        let table = process_table().await;
        let parent = table.iter().find(|(process, _)| *process == me);
        assert!(parent.is_some_and(|(_, parent)| *parent > 0), "{parent:?}");
    }

    /// `ps` is what a system without `/proc` is left with. Where one of the
    /// two is missing there is nothing to compare.
    #[tokio::test]
    async fn ps_and_proc_name_the_same_parent_for_this_process() {
        let me = std::process::id();
        let parent = |table: Vec<(u32, u32)>| {
            table
                .into_iter()
                .find_map(|(process, parent)| (process == me).then_some(parent))
        };
        if let (Some(from_ps), Some(from_proc)) = (parent(ps_table().await), parent(proc_table())) {
            assert_eq!(from_ps, from_proc);
        }
    }

    /// A shell that starts a second shell, which starts `sleep`. Each prints
    /// its own ID, so the test knows all three.
    #[tokio::test]
    async fn a_kill_reaches_the_children_of_children() {
        let mut root = tokio::process::Command::new("sh")
            .args([
                "-c",
                "echo $$; sh -c 'echo $$; sleep 60 & echo $!; wait' & wait",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(root.stdout.take().unwrap()).lines();
        let mut tree = Vec::new();
        for _ in 0..3 {
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("the shells did not report their IDs")
                .unwrap()
                .unwrap();
            tree.push(line.trim().parse::<u32>().unwrap());
        }
        assert_eq!(Some(tree[0]), root.id());
        for process in &tree {
            assert!(is_running(*process).await, "{process} is not running");
        }

        kill(tree[0]).await;
        let _ = root.wait().await;

        assert!(all_ended(&tree).await, "{tree:?} outlived the kill");
    }

    #[tokio::test]
    async fn the_init_process_and_the_own_group_are_never_signalled() {
        kill(0).await;
        kill(1).await;
    }
}
