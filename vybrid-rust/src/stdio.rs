//! Terminal output that cannot end the program.
//!
//! Standard output and standard error carry progress for a person. The
//! standard `println!` family panics when its stream is closed, which ended a
//! headless run with exit code 101 and no report as soon as the reader of a
//! pipe went away. The macros here replace those four for every module declared
//! after this one, and drop what cannot be written.

use std::fmt::Arguments;
use std::io::Write;

tokio::task_local! {
    pub static QUIET: ();
}

pub fn quiet() -> bool {
    QUIET.try_with(|_| ()).is_ok()
}

fn write(mut stream: impl Write, text: Arguments<'_>, newline: bool) {
    if quiet() {
        return;
    }
    let written = stream.write_fmt(text);
    if newline && written.is_ok() {
        let _ = stream.write_all(b"\n");
    }
}

pub fn write_stdout(text: Arguments<'_>, newline: bool) {
    write(std::io::stdout().lock(), text, newline);
}

pub fn write_stderr(text: Arguments<'_>, newline: bool) {
    write(std::io::stderr().lock(), text, newline);
}

/// Send buffered standard output on its way, such as a prompt or a streamed
/// reply without a line end.
pub fn flush_stdout() {
    let _ = std::io::stdout().flush();
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::stdio::write_stdout(format_args!($($arg)*), false)
    };
}

macro_rules! println {
    () => {
        $crate::stdio::write_stdout(format_args!(""), true)
    };
    ($($arg:tt)*) => {
        $crate::stdio::write_stdout(format_args!($($arg)*), true)
    };
}

macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::stdio::write_stderr(format_args!($($arg)*), false)
    };
}

macro_rules! eprintln {
    () => {
        $crate::stdio::write_stderr(format_args!(""), true)
    };
    ($($arg:tt)*) => {
        $crate::stdio::write_stderr(format_args!($($arg)*), true)
    };
}

#[cfg(test)]
mod tests {
    use super::write;

    /// Accepts `budget` bytes, then fails like a pipe whose reader is gone.
    struct Closing {
        written: Vec<u8>,
        budget: usize,
    }

    impl std::io::Write for Closing {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.budget == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let count = bytes.len().min(self.budget);
            self.budget -= count;
            self.written.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_stream_drops_the_text_without_a_panic() {
        let mut open = Closing {
            written: Vec::new(),
            budget: usize::MAX,
        };
        write(&mut open, format_args!("{} and {}", "one", 2), true);
        write(&mut open, format_args!("three"), false);
        assert_eq!(open.written, b"one and 2\nthree");

        let mut closing = Closing {
            written: Vec::new(),
            budget: 3,
        };
        write(&mut closing, format_args!("one and {}", 2), true);
        write(&mut closing, format_args!("three"), true);
        assert_eq!(closing.written, b"one");
    }

    /// The macros reach only the modules declared after `stdio`. A module
    /// declared before it would keep the standard macros and their panic.
    #[test]
    fn stdio_is_the_first_module_of_both_crate_roots() {
        for (root, source) in [
            ("lib.rs", include_str!("lib.rs")),
            ("main.rs", include_str!("main.rs")),
        ] {
            let first = source
                .lines()
                .find(|line| line.starts_with("mod ") || line.starts_with("pub mod "))
                .unwrap_or_default();
            assert!(
                first.ends_with("mod stdio;"),
                "{root} declares `{first}` first"
            );
        }
    }
}
