//! Background SSH runs and the boundary where command output is filtered before it reaches the UI.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use model_gateway::remote::Remote;
use model_gateway::secret::Secret;

use super::{shell_word, Check, CommandId};

pub(super) const OUTPUT_LINES: usize = 200;
const LINE_LIMIT: usize = 2048;
const POLL: Duration = Duration::from_millis(40);
const STOP_WAIT: Duration = Duration::from_secs(5);

// A separate Linux process group lets Stop reach cargo and its compiler children.
// SSH's input stays open until Stop or until the app disconnects. The real command
// cannot read that input; an EOF or a line after "start" asks the supervisor to stop.
const SUPERVISOR: &str = r#"IFS= read -r start && [ "$start" = start ] || exit 130
command -v setsid >/dev/null || { echo 'This server needs setsid (util-linux) to run commands.' >&2; exit 127; }
owner=$$
exec 3<&0
stop() {
    trap '' HUP INT TERM USR1
    kill -TERM "-$group" 2>/dev/null || kill -TERM "$group" 2>/dev/null || :
    sleep 1
    kill -KILL "-$group" 2>/dev/null || :
    wait "$group" 2>/dev/null || :
    exit 130
}
trap stop HUP INT TERM USR1
setsid sh -c "$1" </dev/null 3<&- &
group=$!
( IFS= read -r stop <&3; kill -USR1 "$owner" 2>/dev/null ) &
watch=$!
wait "$group"
code=$?
kill "$watch" 2>/dev/null || :
wait "$watch" 2>/dev/null || :
exit "$code""#;

#[derive(Clone, Debug)]
pub struct Request {
    pub id: CommandId,
    pub remote: Remote,
    pub command: String,
    pub(super) check: Option<Check>,
    pub(super) keys_path: String,
}

pub struct Task {
    pub serial: u64,
    pub(super) request: Request,
    pub(super) cancel: Arc<AtomicBool>,
}

pub enum RunEvent {
    Lines(Vec<String>),
    Finished(Completion),
}

pub struct Completion {
    pub outcome: Outcome,
    pub elapsed: Duration,
    pub(super) key: Option<Secret>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Exit(i32),
    Stopped,
    Terminal,
    Error(String),
}

/// The same SSH executable, batch mode, identity, host and options as the admin relay.
pub(super) fn ssh_invocation(remote: &Remote, tty: bool) -> Result<(PathBuf, Vec<String>), String> {
    let mut args = remote.ssh_args()?;
    let target = args.iter().position(|arg| arg == "--").ok_or("SSH arguments have no target.")?;
    args.truncate(target + 2);
    if tty {
        args[0] = "-t".into();
    }
    Ok((remote.program.clone().unwrap_or_else(|| PathBuf::from("ssh")), args))
}

impl Task {
    pub fn run(self, mut emit: impl FnMut(RunEvent)) {
        let started = Instant::now();
        let mut capture = Capture::new(self.request.id == CommandId::Key);
        let outcome = if self.cancel.load(Ordering::Relaxed) {
            Ok(Outcome::Stopped)
        } else {
            self.execute(&mut capture, &mut emit)
        };
        let outcome = match outcome {
            Ok(Outcome::Exit(0)) if capture.is_key && capture.key.is_none() => Outcome::Error(
                "The server did not return a one-time key. Check whether opencode exists before retrying.".into(),
            ),
            Ok(result) => result,
            Err(error) => Outcome::Error(error),
        };
        emit(RunEvent::Finished(Completion { outcome, elapsed: started.elapsed(), key: capture.key }));
    }

    fn execute(&self, capture: &mut Capture, emit: &mut impl FnMut(RunEvent)) -> Result<Outcome, String> {
        let (program, mut args) = ssh_invocation(&self.request.remote, self.request.id.interactive())?;
        if self.request.id.interactive() {
            args.push(self.request.command.clone());
            open_terminal(&program, &args)?;
            return Ok(Outcome::Terminal);
        }
        args.push(format!("sh -c {} setup-run {}", shell_word(SUPERVISOR), shell_word(&self.request.command)));
        let mut process = Command::new(program);
        process.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            process.creation_flags(0x0800_0000);
        }
        let mut child = process.spawn().map_err(|e| format!("Could not start SSH: {e}"))?;
        let mut input = child.stdin.take();
        let (tx, rx) = mpsc::sync_channel(128);
        read_output(child.stdout.take().expect("piped stdout"), true, tx.clone());
        read_output(child.stderr.take().expect("piped stderr"), false, tx);
        if let Some(stdin) = &mut input {
            let _ = stdin.write_all(b"start\n");
        }
        let mut stopped_at = None;
        let mut exited = None;
        let mut closed = false;
        let mut read_error = false;
        loop {
            if stopped_at.is_none() && exited.is_none() && self.cancel.load(Ordering::Relaxed) {
                stopped_at = Some(Instant::now());
                // EOF reaches the supervisor even if it is still waiting to log in.
                drop(input.take());
            }
            if !closed {
                let mut batch = Vec::new();
                match rx.recv_timeout(POLL) {
                    Ok(it) => capture.accept(it, &mut batch, &mut read_error),
                    Err(mpsc::RecvTimeoutError::Disconnected) => closed = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                for _ in 0..127 {
                    match rx.try_recv() {
                        Ok(it) => capture.accept(it, &mut batch, &mut read_error),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            closed = true;
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                    }
                }
                if !batch.is_empty() {
                    emit(RunEvent::Lines(batch));
                }
            } else if exited.is_none() {
                std::thread::sleep(POLL);
            }
            if exited.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => exited = Some((status.code().unwrap_or(-1), Instant::now())),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("Could not read SSH's exit status: {e}"));
                    }
                }
            }
            if let Some((code, at)) = exited {
                if closed {
                    if stopped_at.is_some() && code == 130 {
                        return Ok(Outcome::Stopped);
                    }
                    if read_error && code == 0 {
                        return Err("SSH output could not be read completely.".into());
                    }
                    return Ok(Outcome::Exit(code));
                }
                if at.elapsed() >= Duration::from_secs(2) {
                    return Err(format!("SSH exited with code {code}, but its output did not close."));
                }
            } else if stopped_at.is_some_and(|at| at.elapsed() >= STOP_WAIT) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Stop sent. SSH closed before the server confirmed the command ended.".into());
            }
        }
    }
}

type Output = Result<(bool, String), ()>;

fn read_output(pipe: impl Read + Send + 'static, stdout: bool, tx: mpsc::SyncSender<Output>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        loop {
            match read_line(&mut reader) {
                Ok(Some(line)) => {
                    if tx.send(Ok((stdout, line))).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = tx.send(Err(()));
                    break;
                }
            }
        }
    });
}

fn read_line(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let mut clipped = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() && !clipped {
                return Ok(None);
            }
            break;
        }
        let end = available.iter().position(|&byte| byte == b'\n');
        let len = end.unwrap_or(available.len());
        let take = len.min(LINE_LIMIT - bytes.len());
        clipped |= take < len;
        bytes.extend_from_slice(&available[..take]);
        reader.consume(len + usize::from(end.is_some()));
        if end.is_some() {
            break;
        }
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if clipped {
        text.push('…');
    }
    Ok(Some(text))
}

struct Capture {
    is_key: bool,
    key: Option<Secret>,
}

impl Capture {
    fn new(is_key: bool) -> Self {
        Self { is_key, key: None }
    }

    fn accept(&mut self, item: Output, lines: &mut Vec<String>, read_error: &mut bool) {
        let Ok((stdout, text)) = item else {
            *read_error = true;
            return;
        };
        // None of either stream from "keys new" is published as command output.
        if self.is_key {
            if stdout && self.key.is_none() {
                let key = text.trim();
                if valid_key(key) {
                    self.key = Some(Secret::new(key.to_string()));
                }
            }
        } else if text.contains("kweb_") {
            lines.push("[Gateway key redacted]".into());
        } else {
            lines.push(text.chars().filter(|c| !c.is_control() || *c == '\t').collect());
        }
    }
}

fn valid_key(text: &str) -> bool {
    let Some((id, value)) = text.strip_prefix("kweb_").and_then(|s| s.split_once('_')) else { return false };
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    id.len() == 8 && value.len() == 64 && id.bytes().chain(value.bytes()).all(hex)
}

#[cfg(windows)]
fn open_terminal(program: &Path, args: &[String]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    // Windows Terminal treats semicolons as its own command delimiters. For such
    // SSH options use the console directly, where every argument reaches SSH intact.
    let terminal_arguments_supported =
        !program.to_string_lossy().contains(';') && !args.iter().any(|arg| arg.contains(';'));
    if terminal_arguments_supported
        && Command::new("wt.exe").args(["-w", "new", "new-tab"]).arg(program).args(args).spawn().is_ok()
    {
        return Ok(());
    }
    Command::new(program)
        .args(args)
        .creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open an SSH console: {e}"))
}

#[cfg(not(windows))]
fn open_terminal(_program: &Path, _args: &[String]) -> Result<(), String> {
    Err("Opening an SSH terminal is available on Windows.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_and_background_ssh_only_differ_in_tty_allocation() {
        let remote = Remote {
            host: "operator@gateway.lan".into(),
            command: Some("~/.local/bin/model-gateway".into()),
            state_dir: Some("~/state".into()),
            options: vec!["Port=2222".into(), "IdentityFile=C:\\SSH keys\\gateway".into()],
            program: Some(PathBuf::from("custom-ssh.exe")),
        };
        let (background_program, background) = ssh_invocation(&remote, false).unwrap();
        let (terminal_program, terminal) = ssh_invocation(&remote, true).unwrap();
        assert_eq!(background_program, terminal_program);
        assert_eq!(background[0], "-T");
        assert_eq!(terminal[0], "-t");
        assert_eq!(background[1..], terminal[1..]);
        assert!(background.contains(&"IdentityFile=C:\\SSH keys\\gateway".into()));
        assert!(background.contains(&"BatchMode=yes".into()));
        assert_eq!(background.last().unwrap(), &remote.host);
    }

    #[test]
    fn a_new_key_stays_in_the_secret_result_and_both_output_streams_stay_private() {
        let key = format!("kweb_1234abcd_{}", "d".repeat(64));
        let mut capture = Capture::new(true);
        let mut lines = Vec::new();
        let mut error = false;
        capture.accept(Ok((false, format!("diagnostic {key}"))), &mut lines, &mut error);
        assert!(capture.key.is_none());
        capture.accept(Ok((true, format!("{key}\r"))), &mut lines, &mut error);
        capture.accept(Ok((true, format!("Any associated output {key}"))), &mut lines, &mut error);
        assert!(lines.is_empty());
        assert!(capture.key.unwrap().matches(key.as_bytes()));
    }

    #[test]
    fn ordinary_output_redacts_keys_and_long_lines_do_not_split_into_unfiltered_chunks() {
        let key = format!("kweb_1234abcd_{}", "d".repeat(64));
        let mut capture = Capture::new(false);
        let mut lines = Vec::new();
        capture.accept(Ok((true, format!("unexpected {key}"))), &mut lines, &mut false);
        assert_eq!(lines, ["[Gateway key redacted]"]);
        let text = format!("{}{}\nend\n", "x".repeat(LINE_LIMIT), key);
        let mut reader = BufReader::with_capacity(32, text.as_bytes());
        assert!(read_line(&mut reader).unwrap().unwrap().ends_with('…'));
        assert_eq!(read_line(&mut reader).unwrap().unwrap(), "end");
    }
}
