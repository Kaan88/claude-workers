//! Background SSH runs. The worker owns and polls its pipes and filters output before publishing it.

use std::collections::VecDeque;
#[cfg(any(windows, test))]
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use model_gateway::remote::Remote;
use model_gateway::secret::Secret;

use super::pipes::read_available;
use super::unit::{Unit, UnitReview};
use super::{shell_word, Check, CommandId};

pub(super) const OUTPUT_LINES: usize = 200;
const LINE_LIMIT: usize = 2048;
const POLL: Duration = Duration::from_millis(15);
const POST_INTERVAL: Duration = Duration::from_millis(50);
const STOP_WAIT: Duration = Duration::from_secs(5);
const READY: &str = "model-gateway-setup-ready";

// The remote supervisor waits before starting any command. EOF after start stops the
// whole Linux process group, including cargo's compiler processes.
const SUPERVISOR: &str = r#"command -v setsid >/dev/null || { echo 'This server needs setsid (util-linux) to run commands.' >&2; exit 127; }
printf '%s\n' model-gateway-setup-ready
IFS= read -r start && [ "$start" = start ] || exit 130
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
    pub(super) unit: Option<Unit>,
    pub review: Option<UnitReview>,
}

/// Serializes the start write with Stop. The write is just six bytes on a fresh local pipe.
#[derive(Default)]
pub(super) struct StartGate(Mutex<bool>);

impl StartGate {
    pub fn stop(&self) {
        *self.0.lock().unwrap() = true;
    }

    pub fn stopped(&self) -> bool {
        *self.0.lock().unwrap()
    }

    fn start(&self, pipe: &mut impl Write) -> io::Result<bool> {
        let stopped = self.0.lock().unwrap();
        if *stopped {
            return Ok(false);
        }
        pipe.write_all(b"start\n")?;
        Ok(true)
    }
}

pub struct Task {
    pub serial: u64,
    pub(super) request: Request,
    pub(super) cancel: Arc<StartGate>,
}

pub enum RunEvent {
    Lines(Vec<String>),
    Prepared(Result<UnitReview, String>),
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

pub(super) fn ssh_invocation(remote: &Remote, tty: bool) -> Result<(PathBuf, Vec<String>), String> {
    let mut args = remote.ssh_args()?;
    let target = args.iter().position(|arg| arg == "--").ok_or("SSH arguments have no target.")?;
    args.truncate(target + 2);
    if tty {
        args[0] = "-t".into();
    }
    Ok((remote.program.clone().unwrap_or_else(|| PathBuf::from("ssh")), args))
}

fn locked_command(command: &str) -> String {
    // The server-side lock also covers terminal commands, whose launcher may exit early.
    format!("mkdir -p -m 0755 /tmp/model-gateway-setup.lock && test ! -L /tmp/model-gateway-setup.lock && exec flock --verbose -n -E 75 /tmp/model-gateway-setup.lock sh -c {}", shell_word(command))
}

impl Task {
    pub fn run(self, mut emit: impl FnMut(RunEvent)) {
        if let Some(unit) = self.request.unit.as_ref().filter(|_| self.request.review.is_none()) {
            emit(RunEvent::Prepared(unit.preview(&self.request.remote)));
            return;
        }
        let started = Instant::now();
        let mut capture = Capture::new(self.request.id == CommandId::Key);
        let outcome = if self.cancel.stopped() { Ok(Outcome::Stopped) } else { self.execute(&mut capture, &mut emit) };
        let outcome = match outcome {
            Ok(Outcome::Exit(0)) if capture.is_key && capture.key.is_none() => Outcome::Error(
                "The server did not return a one-time key. Check whether opencode exists before retrying.".into(),
            ),
            Ok(Outcome::Exit(75)) if self.request.id.requires_confirmation() => {
                Outcome::Error("Another setup change is already running on this server.".into())
            }
            Ok(result) => result,
            Err(error) => Outcome::Error(error),
        };
        emit(RunEvent::Finished(Completion { outcome, elapsed: started.elapsed(), key: capture.key }));
    }

    fn execute(&self, capture: &mut Capture, emit: &mut impl FnMut(RunEvent)) -> Result<Outcome, String> {
        let tty = self.request.id.interactive();
        let (program, mut args) = ssh_invocation(&self.request.remote, tty)?;
        let command = if self.request.id.requires_confirmation() {
            locked_command(&self.request.command)
        } else {
            self.request.command.clone()
        };
        if tty {
            args.push(command);
            open_terminal(&program, &args)?;
            return Ok(Outcome::Terminal);
        }
        args.push(format!("sh -c {} setup-run {}", shell_word(SUPERVISOR), shell_word(&command)));
        let mut process = Command::new(program);
        process.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            process.creation_flags(0x0800_0000);
        }
        let mut child = SshChild(process.spawn().map_err(|e| format!("Could not start SSH: {e}"))?);
        let mut input = child.0.stdin.take();
        let mut stdout = child.0.stdout.take();
        let mut stderr = child.0.stderr.take();
        let mut out_lines = Lines::default();
        let mut err_lines = Lines::default();
        let mut buffer = [0; 16384];
        let mut pending = OutputBatch::new();
        let mut started = false;
        let mut stopped_at = None;
        let mut exited = None;
        loop {
            if stopped_at.is_none() && exited.is_none() && self.cancel.stopped() {
                stopped_at = Some(Instant::now());
                drop(input.take());
            }
            let mut ready = false;
            if let Some(pipe) = &mut stdout {
                match read_available(pipe, &mut buffer).map_err(|e| format!("Could not read SSH output: {e}"))? {
                    Some(0) => {
                        stdout = None;
                        out_lines.finish(|line| capture.accept(true, line, &mut pending));
                    }
                    Some(n) => out_lines.feed(&buffer[..n], |line| {
                        if line == READY {
                            ready = true;
                        } else {
                            capture.accept(true, line, &mut pending);
                        }
                    }),
                    None => {}
                }
            }
            if ready && !started {
                if let Some(pipe) = &mut input {
                    started =
                        self.cancel.start(pipe).map_err(|e| format!("Could not start the remote command: {e}"))?;
                }
            }
            if let Some(pipe) = &mut stderr {
                match read_available(pipe, &mut buffer).map_err(|e| format!("Could not read SSH errors: {e}"))? {
                    Some(0) => {
                        stderr = None;
                        err_lines.finish(|line| capture.accept(false, line, &mut pending));
                    }
                    Some(n) => err_lines.feed(&buffer[..n], |line| capture.accept(false, line, &mut pending)),
                    None => {}
                }
            }
            pending.post(Instant::now(), false, emit);
            if exited.is_none() {
                if let Some(status) =
                    child.0.try_wait().map_err(|e| format!("Could not read SSH's exit status: {e}"))?
                {
                    exited = Some((status.code().unwrap_or(-1), Instant::now()));
                }
            }
            if let Some((code, at)) = exited {
                if stdout.is_none() && stderr.is_none() {
                    pending.post(Instant::now(), true, emit);
                    return if stopped_at.is_some() && code == 130 {
                        Ok(Outcome::Stopped)
                    } else if code == 0 && !started {
                        Err("SSH closed before acknowledging the command.".into())
                    } else {
                        Ok(Outcome::Exit(code))
                    };
                }
                if at.elapsed() >= Duration::from_secs(2) {
                    pending.post(Instant::now(), true, emit);
                    return Err(format!("SSH exited with code {code}, but its output did not close."));
                }
            } else if stopped_at.is_some_and(|at| at.elapsed() >= STOP_WAIT) {
                pending.post(Instant::now(), true, emit);
                return Err("Stop sent. SSH closed before the server confirmed the command ended.".into());
            }
            std::thread::sleep(POLL);
        }
    }
}

pub(super) struct SshChild(pub Child);

impl Drop for SshChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
    clipped: bool,
}

impl Lines {
    fn feed(&mut self, bytes: &[u8], mut line: impl FnMut(String)) {
        for chunk in bytes.split_inclusive(|&byte| byte == b'\n') {
            let (chunk, ended) = chunk.strip_suffix(b"\n").map_or((chunk, false), |chunk| (chunk, true));
            let count = chunk.len().min(LINE_LIMIT - self.partial.len());
            self.clipped |= count < chunk.len();
            self.partial.extend_from_slice(&chunk[..count]);
            if ended {
                line(self.take());
            }
        }
    }

    fn finish(&mut self, line: impl FnOnce(String)) {
        if !self.partial.is_empty() || self.clipped {
            line(self.take());
        }
    }

    fn take(&mut self) -> String {
        let mut text = String::from_utf8_lossy(&self.partial).into_owned();
        self.partial.clear();
        if std::mem::take(&mut self.clipped) {
            text.push('…');
        }
        text
    }
}

struct OutputBatch {
    lines: VecDeque<String>,
    next: Instant,
}

impl OutputBatch {
    fn new() -> Self {
        Self { lines: VecDeque::new(), next: Instant::now() }
    }

    fn push(&mut self, line: String) {
        if self.lines.len() == OUTPUT_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    fn post(&mut self, now: Instant, final_batch: bool, emit: &mut impl FnMut(RunEvent)) {
        if !self.lines.is_empty() && (final_batch || now >= self.next) {
            emit(RunEvent::Lines(self.lines.drain(..).collect()));
            self.next = now + POST_INTERVAL;
        }
    }
}

struct Capture {
    is_key: bool,
    key: Option<Secret>,
}

impl Capture {
    fn new(is_key: bool) -> Self {
        Self { is_key, key: None }
    }

    fn accept(&mut self, stdout: bool, text: String, lines: &mut OutputBatch) {
        if self.is_key {
            if stdout && self.key.is_none() && valid_key(text.trim()) {
                self.key = Some(Secret::new(text.trim().to_string()));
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

#[cfg(any(windows, test))]
fn terminal_argv(program: &Path, args: &[String]) -> Option<Vec<OsString>> {
    // Windows Terminal reparses its command line, including quoted words and semicolon delimiters.
    let unsupported = |arg: &str| arg.contains(['"', ';']);
    if unsupported(&program.to_string_lossy()) || args.iter().any(|arg| unsupported(arg)) {
        return None;
    }
    Some(
        ["-w", "new", "new-tab"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(program.as_os_str().into()))
            .chain(args.iter().map(OsString::from))
            .collect(),
    )
}

#[cfg(windows)]
fn open_terminal(program: &Path, args: &[String]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if terminal_argv(program, args).is_some_and(|argv| Command::new("wt.exe").args(argv).spawn().is_ok()) {
        return Ok(());
    }
    Command::new(program)
        .args(args)
        .creation_flags(0x0000_0010)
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
    fn windows_terminal_receives_exact_ssh_argv_or_uses_the_console() {
        let remote = Remote {
            host: "operator@gateway.lan".into(),
            command: None,
            state_dir: None,
            options: vec!["Port=2222".into(), "IdentityFile=C:\\SSH keys\\gateway".into()],
            program: Some(PathBuf::from("custom-ssh.exe")),
        };
        let (program, mut args) = ssh_invocation(&remote, true).unwrap();
        let command =
            "mkdir -p -m 0755 /tmp/model-gateway-setup.lock && test ! -L /tmp/model-gateway-setup.lock && exec flock --verbose -n -E 75 /tmp/model-gateway-setup.lock sh -c 'PATH=$HOME/.local/bin:$PATH exec claude'";
        args.push(locked_command("PATH=$HOME/.local/bin:$PATH exec claude"));
        assert_eq!(
            terminal_argv(&program, &args).unwrap(),
            [
                "-w",
                "new",
                "new-tab",
                "custom-ssh.exe",
                "-t",
                "-o",
                "BatchMode=yes",
                "-o",
                "Port=2222",
                "-i",
                "C:\\SSH keys\\gateway",
                "-o",
                "ConnectTimeout=15",
                "--",
                "operator@gateway.lan",
                command
            ]
            .map(OsString::from)
        );
        args.push("with \"quotes\"".into());
        assert!(terminal_argv(&program, &args).is_none());
    }

    #[test]
    fn stop_before_ready_prevents_the_start_write() {
        let gate = StartGate::default();
        let mut sent = Vec::new();
        gate.stop();
        assert!(!gate.start(&mut sent).unwrap());
        assert!(sent.is_empty());
        assert!(StartGate::default().start(&mut sent).unwrap());
        assert_eq!(sent, b"start\n");
    }

    #[test]
    fn a_new_key_stays_in_the_secret_result_and_both_output_streams_stay_private() {
        let key = format!("kweb_1234abcd_{}", "d".repeat(64));
        let mut capture = Capture::new(true);
        let mut batch = OutputBatch::new();
        capture.accept(false, format!("diagnostic {key}"), &mut batch);
        assert!(capture.key.is_none());
        capture.accept(true, format!("{key}\r"), &mut batch);
        capture.accept(true, format!("Any associated output {key}"), &mut batch);
        assert!(batch.lines.is_empty());
        assert!(capture.key.unwrap().matches(key.as_bytes()));
    }

    #[test]
    fn output_is_bounded_redacted_and_coalesced() {
        let key = format!("kweb_1234abcd_{}", "d".repeat(64));
        let mut capture = Capture::new(false);
        let mut batch = OutputBatch::new();
        let now = Instant::now();
        for n in 0..1000 {
            batch.push(n.to_string());
        }
        capture.accept(true, format!("unexpected {key}"), &mut batch);
        let mut posted = Vec::new();
        let mut save = |event| {
            if let RunEvent::Lines(lines) = event {
                posted.push(lines)
            }
        };
        batch.post(now, false, &mut save);
        batch.push("next".into());
        batch.post(now + Duration::from_millis(10), false, &mut save);
        batch.post(now + POST_INTERVAL, false, &mut save);
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[0].len(), OUTPUT_LINES);
        assert_eq!(posted[0].last().unwrap(), "[Gateway key redacted]");
        assert_eq!(posted[1], ["next"]);

        let text = format!("{}{}\nend\n", "x".repeat(LINE_LIMIT), key);
        let mut lines = Lines::default();
        let mut output = Vec::new();
        lines.feed(text.as_bytes(), |line| output.push(line));
        assert!(output[0].ends_with('…'));
        assert_eq!(output[1], "end");
    }
}
