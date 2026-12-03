//! Command-line arguments. With no arguments, or a first argument that is
//! neither an option nor `run`, Vybrid starts the interactive session.

use crate::role::AgentRole;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage:
  vybrid                       Start the interactive session
  vybrid run [OPTIONS] [TASK]  Run one task without prompts
  vybrid --version | --help

Run options:
  TASK              Task text; read from stdin when omitted or \"-\"
  --ut              Run through the lifecycle: gates, independent verifier, QC decision
  --role <ROLE>     implementer (default) or verifier
  --model <ID>      Override the active provider's model for this run
  --max-rounds <N>  Tool-round limit for each turn
  --report <PATH>   Write a JSON run report

Run exit codes: 0 finished (with --ut: accepted), 1 agent error (with --ut: rejected),
2 usage or configuration error, 3 blocked (--ut only)";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Interactive,
    Version,
    Help,
    Run(RunArgs),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunArgs {
    /// `None` means the task comes from stdin.
    pub task: Option<String>,
    pub ut: bool,
    pub role: AgentRole,
    pub model: Option<String>,
    pub max_rounds: Option<u32>,
    pub report: Option<PathBuf>,
}

/// Parse the arguments after the program name.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("--version" | "-V") => Ok(Command::Version),
        Some("--help" | "-h") => Ok(Command::Help),
        Some("run") => parse_run(args),
        // Starting a session here would leave `vybrid --ut run task` waiting for input.
        Some(option) if option.starts_with('-') => Err(format!("unknown option `{option}`")),
        _ => Ok(Command::Interactive),
    }
}

fn parse_run(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut run = RunArgs::default();
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        // A following option is a forgotten value, not the value.
        let mut value = |flag: &str| {
            args.next()
                .filter(|value| !value.starts_with("--"))
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
            _ if positional_only => set_task(&mut run, arg)?,
            "--" => positional_only = true,
            "--help" | "-h" => return Ok(Command::Help),
            "--ut" => run.ut = true,
            "--role" => {
                let name = value("--role")?;
                run.role = AgentRole::parse(&name)
                    .ok_or_else(|| format!("unknown role `{name}`; use implementer or verifier"))?;
            }
            "--model" => {
                let model = value("--model")?;
                if model.trim().is_empty() {
                    return Err("--model requires a model ID".into());
                }
                run.model = Some(model);
            }
            "--max-rounds" => {
                let rounds = value("--max-rounds")?;
                run.max_rounds = Some(
                    rounds
                        .parse::<u32>()
                        .ok()
                        .filter(|rounds| *rounds > 0)
                        .ok_or_else(|| {
                            format!("--max-rounds needs a positive integer, got `{rounds}`")
                        })?,
                );
            }
            "--report" => run.report = Some(PathBuf::from(value("--report")?)),
            "-" => {}
            flag if flag.starts_with('-') => return Err(format!("unknown option `{flag}`")),
            _ => set_task(&mut run, arg)?,
        }
    }
    if run.ut && run.role != AgentRole::Implementer {
        return Err("--ut runs the implementer; it cannot be combined with --role verifier".into());
    }
    Ok(Command::Run(run))
}

fn set_task(run: &mut RunArgs, task: String) -> Result<(), String> {
    if run.task.is_some() {
        return Err("give the task as one argument (quote it) or on stdin".into());
    }
    run.task = Some(task);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Command, String> {
        parse(words.iter().map(|word| word.to_string()))
    }

    #[test]
    fn only_known_entry_points_leave_the_interactive_session() {
        assert_eq!(parse_words(&[]), Ok(Command::Interactive));
        assert_eq!(parse_words(&["unexpected"]), Ok(Command::Interactive));
        assert_eq!(parse_words(&["-V"]), Ok(Command::Version));
        assert_eq!(parse_words(&["--help"]), Ok(Command::Help));
        assert_eq!(parse_words(&["run", "--ut", "-h"]), Ok(Command::Help));
        assert!(parse_words(&["--ut", "run", "task"]).is_err());
        assert_eq!(parse_words(&["run"]), Ok(Command::Run(RunArgs::default())));
        assert_eq!(
            parse_words(&["run", "-"]),
            Ok(Command::Run(RunArgs::default()))
        );
    }

    #[test]
    fn run_accepts_every_documented_option() {
        let parsed = parse_words(&[
            "run",
            "--ut",
            "--model",
            "m/1",
            "--max-rounds",
            "7",
            "--report",
            "out/r.json",
            "fix the build",
        ]);
        assert_eq!(
            parsed,
            Ok(Command::Run(RunArgs {
                task: Some("fix the build".into()),
                ut: true,
                role: AgentRole::Implementer,
                model: Some("m/1".into()),
                max_rounds: Some(7),
                report: Some(PathBuf::from("out/r.json")),
            }))
        );
        let Ok(Command::Run(verifier)) =
            parse_words(&["run", "--role", "verifier", "--", "--odd task"])
        else {
            panic!("verifier run should parse");
        };
        assert_eq!(verifier.role, AgentRole::Verifier);
        assert_eq!(verifier.task.as_deref(), Some("--odd task"));
    }

    #[test]
    fn run_rejects_malformed_arguments() {
        for words in [
            &["run", "--role"][..],
            &["run", "--role", "explorer"],
            &["run", "--model", " "],
            &["run", "--max-rounds", "0"],
            &["run", "--max-rounds", "many"],
            &["run", "--report"],
            &["run", "--report", "--ut", "task"],
            &["run", "--model", "--max-rounds", "3"],
            &["run", "--unknown"],
            &["run", "one", "two"],
            &["run", "--ut", "--role", "verifier"],
        ] {
            assert!(parse_words(words).is_err(), "{words:?}");
        }
    }
}
