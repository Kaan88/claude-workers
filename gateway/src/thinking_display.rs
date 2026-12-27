//! Whether the Claude CLI takes `--thinking-display`.
//!
//! A CLI ends at once over an option it does not know, and every run would fail with it. So the
//! CLI is asked first, once for each program file and beside the requests: with a value the
//! option does not have and `--version`. One that knows the option refuses the value, one that
//! does not says its version, and neither goes on to a run (seen with 2.0.76, 2.1.50 and 2.1.70,
//! which do not know it, and with 2.1.100, 2.1.200, 2.1.250, 2.1.300, 2.1.334 and 2.1.355 to
//! 2.1.358, which do). No login is used and no model is asked. `--help` does not name the option.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio::time::Instant;

use crate::log;

pub(crate) const OPTION: &str = "--thinking-display";

/// How long the CLI may take to answer. A run waits for [`WAIT`] of it at most.
const ANSWER: Duration = Duration::from_secs(20);
/// Counted from the check's start: the check begins with the gateway, so a run seldom waits at all.
const WAIT: Duration = Duration::from_secs(5);
/// When a CLI that gave no clear answer is asked again.
const AGAIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Takes,
    Refuses,
    Unclear,
}

/// The program file as it was when it was asked.
type File = (PathBuf, u64, SystemTime);

#[derive(Clone)]
struct Asked {
    file: Option<File>,
    since: Instant,
    answer: watch::Receiver<Option<Answer>>,
}

/// The answer of the CLI the gateway runs, kept until its program file changes.
#[derive(Default)]
pub(crate) struct ThinkingDisplay(Mutex<Option<Asked>>);

impl ThinkingDisplay {
    /// Whether a run may have the option. Without a clear answer in time it goes without.
    pub(crate) async fn taken(&self, program: &Path, env: &[(OsString, OsString)]) -> bool {
        let mut asked = self.ask(program, env);
        let left = WAIT.saturating_sub(asked.since.elapsed());
        let answer = tokio::time::timeout(left, asked.answer.wait_for(Option::is_some)).await;
        matches!(answer, Ok(Ok(answer)) if *answer == Some(Answer::Takes))
    }

    /// Starts the check when there is no answer for the program file as it is now.
    pub(crate) fn begin(&self, program: &Path, env: &[(OsString, OsString)]) {
        self.ask(program, env);
    }

    /// A run ended without an answer. Another program may be behind a file that did not change (a
    /// script that starts the CLI), so an answer that lets the option through is not kept.
    pub(crate) fn doubt(&self) {
        let mut asked = self.lock();
        if asked.as_ref().is_some_and(|asked| *asked.answer.borrow() == Some(Answer::Takes)) {
            *asked = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Asked>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ask(&self, program: &Path, env: &[(OsString, OsString)]) -> Asked {
        let file = file_of(program, env);
        let mut last = self.lock();
        if let Some(asked) = last.as_ref().filter(|asked| asked.file == file) {
            let unclear = *asked.answer.borrow() == Some(Answer::Unclear);
            if !unclear || asked.since.elapsed() < AGAIN {
                return asked.clone();
            }
        }
        let (tell, answer) = watch::channel(None);
        let (program, env) = (program.to_owned(), env.to_vec());
        tokio::spawn(async move {
            let _ = tell.send(Some(check(&program, &env).await));
        });
        let asked = Asked { file, since: Instant::now(), answer };
        *last = Some(asked.clone());
        asked
    }
}

/// The file a run starts, and what tells it from the one an update puts in its place.
fn file_of(program: &Path, env: &[(OsString, OsString)]) -> Option<File> {
    let path = if program.components().count() > 1 {
        program.to_owned()
    } else {
        let mut name = program.to_owned();
        if cfg!(windows) && name.extension().is_none() {
            name.set_extension("exe");
        }
        let (_, dirs) = env.iter().find(|(key, _)| key.eq_ignore_ascii_case("PATH"))?;
        std::env::split_paths(dirs).map(|dir| dir.join(&name)).find(|file| file.is_file())?
    };
    let path = std::fs::canonicalize(path).ok()?;
    let about = std::fs::metadata(&path).ok()?;
    Some((path, about.len(), about.modified().ok()?))
}

async fn check(program: &Path, env: &[(OsString, OsString)]) -> Answer {
    let mut command = tokio::process::Command::new(program);
    command
        .args([OPTION, "gateway-check", "--version"])
        .current_dir(std::env::temp_dir())
        .env_clear()
        .envs(env.iter().cloned())
        .env("DISABLE_AUTOUPDATER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let answer = match tokio::time::timeout(ANSWER, command.output()).await {
        // A CLI that cannot be started: its runs say so.
        Ok(Err(_)) => return Answer::Unclear,
        Ok(Ok(out)) => read(out.status.success(), &String::from_utf8_lossy(&out.stderr)),
        Err(_) => Answer::Unclear,
    };
    match answer {
        Answer::Takes => {}
        Answer::Refuses => log::line(format_args!(
            "WARNING: this Claude CLI does not know {OPTION}, so its runs go without it and clients may see no \
             thinking of Claude models. Seen to work with Claude Code 2.1.334; update the CLI to get it"
        )),
        Answer::Unclear => log::line(format_args!(
            "WARNING: the Claude CLI did not say whether it takes {OPTION}; its runs go without it, and clients may \
             see no thinking of Claude models, until it does"
        )),
    }
    answer
}

fn read(success: bool, said: &str) -> Answer {
    if success || said.contains("unknown option") {
        Answer::Refuses
    } else if said.contains(OPTION) {
        Answer::Takes
    } else {
        Answer::Unclear
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answers_of_real_versions_are_told_apart() {
        // 2.1.358, 2.1.200, 2.1.70 with `--version` and without.
        let known = "error: option '--thinking-display <display>' argument 'gateway-check' is invalid. Allowed choices are summarized, omitted, highlights.\n";
        assert_eq!(read(false, known), Answer::Takes);
        assert_eq!(read(false, &known.replace(", highlights", "")), Answer::Takes);
        assert_eq!(read(true, ""), Answer::Refuses);
        assert_eq!(read(false, "error: unknown option '--thinking-display'\n"), Answer::Refuses);
        // Any other failure says nothing about the option.
        for said in ["", "Segmentation fault", "error: cannot find module"] {
            assert_eq!(read(false, said), Answer::Unclear, "{said}");
        }
    }

    #[test]
    fn a_program_is_found_as_a_run_finds_it_and_known_by_its_file() {
        let dir = std::env::temp_dir().join(format!("gateway-option-{}", crate::secret::random_hex(6).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(if cfg!(windows) { "claude.exe" } else { "claude" });
        std::fs::write(&file, "one").unwrap();
        let env = [(OsString::from("PATH"), std::env::join_paths([dir.join("none"), dir.clone()]).unwrap())];
        let first = file_of(Path::new("claude"), &env).unwrap();
        assert_eq!(Some(&first), file_of(&file, &[]).as_ref());
        std::fs::write(&file, "another").unwrap();
        assert_ne!(Some(first), file_of(&file, &[]));
        assert_eq!(file_of(Path::new("not-there"), &env), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_program_that_is_not_there_gets_no_option_and_holds_nothing_up() {
        let asked = ThinkingDisplay::default();
        let since = Instant::now();
        assert!(!asked.taken(&std::env::temp_dir().join("model-gateway-no-such-cli"), &[]).await);
        assert!(since.elapsed() < WAIT);
    }
}
