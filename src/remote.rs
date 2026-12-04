//! The operator's link to a gateway: the local admin channel, or the same channel of a gateway
//! on another machine, reached through ssh.
//!
//! The admin channel is never opened to the network. `--remote [user@]host` starts the system's
//! `ssh` with one fixed command, `model-gateway admin-stdio`, and speaks the admin protocol over
//! that process's pipes. On the far side `admin-stdio` is an ordinary operator command: it finds
//! the local channel through the state directory, reads the token there as `status` does, and
//! relays request after request for as long as the ssh session lasts. So the remote case adds no
//! listener and no credential: whoever may log in as the gateway's user over ssh could read the
//! admin token anyway.
//!
//! The relay is one JSON object per line each way, like the channel itself. The far side first
//! says `{"relay":1,"version":"..."}`. Each request carries an `id` that its answer carries
//! back, so a slow request (a self-test takes up to two minutes) does not hold up the others on
//! the one connection. The token never crosses: the far side adds it.
//!
//! Nothing here goes through a shell on this side: the host, the options and the far side's
//! command are separate arguments to `ssh`. The far side's shell does see the command line, so
//! what goes into it (the program's path, the state directory) is refused unless it is made of
//! characters no shell gives a meaning to.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::admin::Client;

/// The longest line read from either side.
const MAX_LINE: u64 = 16 << 20;
/// How long ssh has to connect, log in and start the far side.
const HELLO_WAIT: Duration = Duration::from_secs(40);
/// How long an answer may take (a self-test takes up to two minutes).
const ANSWER_WAIT: Duration = Duration::from_secs(150);
/// Requests the far side works on at once: as many as the admin channel has places.
const MAX_IN_FLIGHT: usize = 8;
/// The waits between tries to connect again, in seconds; the last one is kept.
const BACKOFF: [u64; 5] = [1, 2, 4, 8, 15];

/// Every error of the ssh connection itself (not of the gateway behind it) starts with this, so
/// the panel can tell "cannot reach the machine" from "the gateway there is not running".
pub const PREFIX: &str = "remote: ";

/// A gateway on another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    /// `[user@]host`, as ssh takes it.
    pub host: String,
    /// The gateway's program on the far side; `model-gateway` (on the PATH there) when none.
    pub command: Option<String>,
    /// The gateway's state directory on the far side, when it is not the default there.
    pub state_dir: Option<String>,
    /// Passed through as `-o <option>`, except IdentityFile which uses `-i <path>`.
    pub options: Vec<String>,
    /// The ssh program; `ssh` when none.
    pub program: Option<PathBuf>,
}

/// Whether a word may stand in the far side's command line as it is: only characters that no
/// shell gives a meaning to. A `~` is allowed only at the very start, where the far shell makes
/// it the home directory (`~/.local/bin/model-gateway`).
pub fn plain_word(word: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || "_./@%+=:,-".contains(c);
    let rest = word.strip_prefix("~/").unwrap_or(word);
    !word.is_empty() && !word.starts_with('-') && word.len() <= 512 && rest.chars().all(ok)
}

impl Remote {
    fn command(&self) -> &str {
        self.command.as_deref().unwrap_or("model-gateway")
    }

    /// The arguments for ssh, or why this remote cannot be used.
    pub fn ssh_args(&self) -> Result<Vec<String>, String> {
        let host_ok = |c: char| c.is_ascii_alphanumeric() || "._-@:[]%".contains(c);
        if self.host.is_empty() || self.host.starts_with('-') || !self.host.chars().all(host_ok) {
            return Err("--remote takes [user@]host".into());
        }
        if !plain_word(self.command()) {
            return Err("--remote-command must be a plain path (letters, digits and _ . / @ % + = : , -, \
                        with ~/ allowed in front): it is handed to the far side's shell as it is"
                .into());
        }
        if self.state_dir.as_deref().is_some_and(|dir| !plain_word(dir)) {
            return Err("--remote-state-dir must be a plain path (letters, digits and _ . / @ % + = : , -, \
                        with ~/ allowed in front): it is handed to the far side's shell as it is"
                .into());
        }
        if self.options.iter().any(|o| o.is_empty() || o.starts_with('-')) {
            return Err("--ssh-option takes an ssh option as `Name=value`".into());
        }
        // BatchMode first: of several values for one option ssh keeps the first, so nothing
        // given later can bring the prompts back. The operator's options come before the
        // gateway's own timeout for the same reason, the other way round.
        let mut args: Vec<String> = vec!["-T".into(), "-o".into(), "BatchMode=yes".into()];
        for option in &self.options {
            if let Some((name, path)) = option.split_once('=') {
                if name.trim().eq_ignore_ascii_case("IdentityFile") {
                    let path = path.trim().trim_matches('"');
                    if path.is_empty() {
                        return Err("IdentityFile needs a path".into());
                    }
                    args.extend(["-i".into(), path.into()]);
                    continue;
                }
            }
            args.extend(["-o".into(), option.clone()]);
        }
        args.extend(["-o".into(), "ConnectTimeout=15".into(), "--".into(), self.host.clone()]);
        args.push(self.command().to_string());
        args.push("admin-stdio".into());
        if let Some(dir) = &self.state_dir {
            args.push("--state-dir".into());
            args.push(dir.clone());
        }
        Ok(args)
    }

    /// Why ssh ended before the far side said hello, in plain words and with what to do.
    fn explain(&self, stderr: &str, code: Option<i32>) -> String {
        let host = &self.host;
        let lower = stderr.to_ascii_lowercase();
        let last = last_line(stderr);
        if lower.contains("host key verification failed") {
            format!(
                "{PREFIX}ssh does not know the host key of {host} (or it has changed), and the panel never \
                 answers ssh's questions. Connect once by hand, `ssh {host}`, check the fingerprint and \
                 accept it; then try again"
            )
        } else if lower.contains("permission denied") {
            format!(
                "{PREFIX}ssh could not log in to {host} without asking for a password (Permission denied), \
                 and the panel never asks for one. Set up an ssh key for this host (`ssh-copy-id {host}`) \
                 or load your key into the ssh agent, and check that `ssh {host} true` works by hand"
            )
        } else if code == Some(127)
            || lower.contains("command not found")
            || lower.contains("not recognized as")
            || (lower.contains("no such file or directory") && lower.contains(&self.command().to_ascii_lowercase()))
        {
            format!(
                "{PREFIX}{host} does not find `{}`: a command run over ssh has no login shell, so ~/.local/bin \
                 may not be on its PATH. Name the gateway's path on the far side, for example \
                 --remote-command ~/.local/bin/model-gateway",
                self.command()
            )
        } else if last.is_empty() {
            match code {
                Some(code) => format!("{PREFIX}ssh to {host} ended with status {code} before the gateway answered"),
                None => format!("{PREFIX}ssh to {host} ended before the gateway answered"),
            }
        } else {
            format!("{PREFIX}ssh to {host} failed: {last}")
        }
    }
}

/// The last line of what a program said, without control characters and of bounded length.
fn last_line(text: &str) -> String {
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    line.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// One ssh process and the requests that wait for its answers.
struct Session {
    child: Mutex<Child>,
    /// None once the session is being ended.
    stdin: Mutex<Option<ChildStdin>>,
    waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    /// False once the far side's output has ended. Changed only under the `waiting` lock, so a
    /// request is either answered or told that the connection is gone, never left waiting.
    alive: Arc<AtomicBool>,
    stderr: Arc<Mutex<String>>,
    version: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The input is closed first: ssh then ends by itself, and with it the far side, in
        // order. It is killed only when it does not.
        self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut String) -> bool {
    line.clear();
    matches!(reader.take(MAX_LINE).read_line(line), Ok(n) if n > 0 && line.ends_with('\n'))
}

fn connect(remote: &Remote) -> Result<Session, String> {
    let args = remote.ssh_args()?;
    let program = remote.program.clone().unwrap_or_else(|| PathBuf::from("ssh"));
    let mut command = Command::new(&program);
    command.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Without a console of its own ssh cannot ask anything on the operator's terminal, where
    // nobody would answer (BatchMode already forbids it; this is the second lock on that door).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!(
            "{PREFIX}the ssh program `{}` was not found. Install the OpenSSH client, or name it with \
             --ssh-program",
            program.display()
        ),
        _ => format!("{PREFIX}the ssh program `{}` cannot be started", program.display()),
    })?;
    let (Some(stdin), Some(stdout), Some(mut err)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        return Err(format!("{PREFIX}the ssh program gave no pipes"));
    };
    let stderr = Arc::new(Mutex::new(String::new()));
    let sink = stderr.clone();
    std::thread::spawn(move || {
        // Only its last few thousand characters are kept: enough for ssh's own last words.
        let mut buffer = [0u8; 1024];
        while let Ok(n) = err.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let mut text = sink.lock().unwrap_or_else(|e| e.into_inner());
            text.push_str(&String::from_utf8_lossy(&buffer[..n]));
            if text.len() > 8192 {
                let cut = text.len() - 4096;
                let cut = (cut..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(text.len());
                text.drain(..cut);
            }
        }
    });
    let waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> = Arc::default();
    let alive = Arc::new(AtomicBool::new(true));
    let (hello_tx, hello_rx) = mpsc::channel::<Option<String>>();
    {
        let (waiting, alive) = (waiting.clone(), alive.clone());
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let first = read_line(&mut reader, &mut line).then(|| line.clone());
            let go_on = first.is_some();
            let _ = hello_tx.send(first);
            while go_on && read_line(&mut reader, &mut line) {
                let Ok(mut answer) = serde_json::from_str::<Value>(&line) else { break };
                let id = answer.as_object_mut().and_then(|o| o.remove("id")).and_then(|id| id.as_u64());
                let to = id.and_then(|id| waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id));
                if let Some(to) = to {
                    let _ = to.send(answer);
                }
            }
            let mut waiting = waiting.lock().unwrap_or_else(|e| e.into_inner());
            alive.store(false, Ordering::SeqCst);
            // Dropping the senders tells every request that still waits.
            waiting.clear();
        });
    }
    let said = |stderr: &Arc<Mutex<String>>| stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let hello = match hello_rx.recv_timeout(HELLO_WAIT) {
        Ok(Some(line)) => line,
        Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            // ssh ended (or closed its output) without a word from the far side.
            let code = wait_briefly(&mut child);
            // Its last words may still be on their way through the pipe.
            std::thread::sleep(Duration::from_millis(50));
            return Err(remote.explain(&said(&stderr), code));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{PREFIX}{} did not answer within {} s", remote.host, HELLO_WAIT.as_secs()));
        }
    };
    let hello: Value = serde_json::from_str(&hello).unwrap_or(Value::Null);
    let Some(version) = hello["version"].as_str().filter(|_| hello["relay"] == 1) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "{PREFIX}{} answered, but not as `model-gateway admin-stdio` does (something on the far side \
             prints to standard output at login, or its model-gateway is another program)",
            remote.host
        ));
    };
    Ok(Session {
        child: Mutex::new(child),
        stdin: Mutex::new(Some(stdin)),
        waiting,
        alive,
        stderr,
        version: version.chars().take(40).collect(),
    })
}

/// The exit code of a child that is ending; it is killed if it does not end by itself.
fn wait_briefly(child: &mut Child) -> Option<i32> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if start.elapsed() < Duration::from_secs(3) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[derive(Default)]
struct RemoteState {
    session: Option<Arc<Session>>,
    /// After a failure: when to try again, what went wrong, and how many tries have failed.
    failed: Option<(Instant, String, usize)>,
}

enum Target {
    Local(PathBuf),
    Remote(Box<Remote>, Mutex<RemoteState>, AtomicU64),
}

/// A link to a gateway's admin channel, local or remote. Cheap to share between threads; a
/// remote link keeps one ssh session for all of them and connects again by itself, with a
/// growing wait between tries, when the session is lost.
pub struct Link {
    target: Target,
}

impl Link {
    pub fn local(state_dir: &Path) -> Link {
        Link { target: Target::Local(state_dir.to_path_buf()) }
    }

    pub fn remote(remote: Remote) -> Link {
        Link { target: Target::Remote(Box::new(remote), Mutex::default(), AtomicU64::new(0)) }
    }

    /// The far side's host, when the link is a remote one.
    pub fn host(&self) -> Option<&str> {
        match &self.target {
            Target::Local(_) => None,
            Target::Remote(remote, ..) => Some(&remote.host),
        }
    }

    /// Connects a remote link now (a local one has nothing to connect); the far side's version.
    /// For checking, before anything else is done, that ssh gets in at all.
    pub fn connect(&self) -> Result<Option<String>, String> {
        match &self.target {
            Target::Local(_) => Ok(None),
            Target::Remote(..) => self.session().map(|s| Some(s.version.clone())),
        }
    }

    /// Ends a remote link's ssh session (it is started again by the next call).
    pub fn close(&self) {
        if let Target::Remote(_, state, _) = &self.target {
            state.lock().unwrap_or_else(|e| e.into_inner()).session = None;
        }
    }

    fn session(&self) -> Result<Arc<Session>, String> {
        let Target::Remote(remote, state, _) = &self.target else { return Err("not a remote link".into()) };
        // Held while connecting: of several requests at once, one connects and the others wait
        // for it and then use its session.
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = state.session.as_ref().filter(|s| s.alive.load(Ordering::SeqCst)) {
            return Ok(session.clone());
        }
        let lost = state.session.take().map(|s| lost_text(remote, &s));
        let tries = match &state.failed {
            Some((next, why, _)) if Instant::now() < *next => {
                let wait = next.saturating_duration_since(Instant::now()).as_secs() + 1;
                return Err(format!("{why} (trying again in {wait} s)"));
            }
            Some((_, _, tries)) => *tries,
            None => 0,
        };
        // A session that was just lost is not replaced in the same breath: the request that
        // found it gone says so, and the next one connects.
        let result = match lost {
            Some(why) => Err(why),
            None => connect(remote),
        };
        match result {
            Ok(session) => {
                let session = Arc::new(session);
                state.session = Some(session.clone());
                state.failed = None;
                Ok(session)
            }
            Err(why) => {
                let wait = BACKOFF[tries.min(BACKOFF.len() - 1)];
                state.failed = Some((Instant::now() + Duration::from_secs(wait), why.clone(), tries + 1));
                Err(why)
            }
        }
    }

    /// Sends one request and waits for its answer.
    pub fn call(&self, request: Value) -> Result<Value, String> {
        let (remote, next) = match &self.target {
            Target::Local(dir) => return Client::new(dir)?.call(request),
            Target::Remote(remote, _, next) => (remote, next),
        };
        let session = self.session()?;
        let id = next.fetch_add(1, Ordering::SeqCst) + 1;
        let mut request = request;
        request["id"] = json!(id);
        let (tx, rx) = mpsc::channel();
        {
            let mut waiting = session.waiting.lock().unwrap_or_else(|e| e.into_inner());
            if !session.alive.load(Ordering::SeqCst) {
                drop(waiting);
                return Err(self.lost(&session));
            }
            waiting.insert(id, tx);
        }
        let sent = {
            let mut stdin = session.stdin.lock().unwrap_or_else(|e| e.into_inner());
            match stdin.as_mut() {
                Some(stdin) => stdin.write_all(format!("{request}\n").as_bytes()).and_then(|()| stdin.flush()),
                None => Err(std::io::ErrorKind::BrokenPipe.into()),
            }
        };
        if sent.is_err() {
            session.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(self.lost(&session));
        }
        match rx.recv_timeout(ANSWER_WAIT) {
            Ok(answer) => match answer.get("ok").and_then(Value::as_bool) {
                Some(true) => Ok(answer),
                _ => Err(answer.get("error").and_then(Value::as_str).unwrap_or("the gateway refused").to_string()),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                session.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(format!("{PREFIX}{} did not answer in time", remote.host))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.lost(&session)),
        }
    }

    /// A request found its session gone: the session is let go, and the next try to connect
    /// waits a moment, as after any failure. What the request is told.
    fn lost(&self, session: &Arc<Session>) -> String {
        let Target::Remote(remote, state, _) = &self.target else { return String::new() };
        let why = lost_text(remote, session);
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.session.as_ref().is_some_and(|current| Arc::ptr_eq(current, session)) {
            state.session = None;
            state.failed = Some((Instant::now() + Duration::from_secs(BACKOFF[0]), why.clone(), 1));
        }
        why
    }
}

fn lost_text(remote: &Remote, session: &Session) -> String {
    let said = last_line(&session.stderr.lock().unwrap_or_else(|e| e.into_inner()));
    let said = if said.is_empty() { String::new() } else { format!(": {said}") };
    format!("{PREFIX}the ssh connection to {} was lost{said}", remote.host)
}

/// `model-gateway admin-stdio`: the far end of `--remote`. Says hello, then answers each request
/// line with one answer line through the local admin channel, until the input ends. Requests
/// are worked on side by side (a few at once), so a slow one holds up no other. Nothing but
/// the protocol goes to `output`.
pub fn relay<W: Write + Send + 'static>(state_dir: &Path, input: impl BufRead, output: W) -> Result<(), String> {
    let output = Arc::new(Mutex::new(output));
    let say = |output: &Arc<Mutex<W>>, v: &Value| -> bool {
        let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
        out.write_all(format!("{v}\n").as_bytes()).and_then(|()| out.flush()).is_ok()
    };
    if !say(&output, &json!({"relay": 1, "version": env!("CARGO_PKG_VERSION")})) {
        return Ok(());
    }
    let in_flight = Arc::new(AtomicUsize::new(0));
    let mut input = input;
    let mut line = String::new();
    while read_line(&mut input, &mut line) {
        let Ok(mut request) = serde_json::from_str::<Value>(&line) else {
            return Err(
                "a line that is not JSON came in; this is the far end of `--remote`, not a command to type into".into(),
            );
        };
        let id = request.as_object_mut().and_then(|o| o.remove("id")).unwrap_or(Value::Null);
        // Never the token of whoever sent the line: the one in the state directory is used.
        if let Some(object) = request.as_object_mut() {
            object.remove("token");
        }
        if in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_IN_FLIGHT {
            in_flight.fetch_sub(1, Ordering::SeqCst);
            if !say(&output, &json!({"ok": false, "error": "too many requests at once on one connection", "id": id})) {
                break;
            }
            continue;
        }
        let (dir, output, in_flight) = (state_dir.to_path_buf(), output.clone(), in_flight.clone());
        std::thread::spawn(move || {
            let mut answer = match Client::new(&dir).and_then(|client| client.call(request)) {
                Ok(answer) => answer,
                Err(error) => json!({"ok": false, "error": error}),
            };
            answer["id"] = id;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
            let _ = out.write_all(format!("{answer}\n").as_bytes()).and_then(|()| out.flush());
        });
    }
    Ok(())
}

/// The relay on this process's standard input and output. Refused on a terminal: nobody types
/// the protocol, and a person who started it by mistake should be told what it is.
pub fn stdio(state_dir: &Path) -> Result<(), String> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Err("admin-stdio is the far end of `--remote` (started over ssh by `model-gateway status --remote \
                    <host>` and the other commands); it speaks the admin protocol on its standard input and \
                    output and is not run from a terminal"
            .into());
    }
    relay(state_dir, std::io::stdin().lock(), std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(host: &str) -> Remote {
        Remote { host: host.into(), command: None, state_dir: None, options: Vec::new(), program: None }
    }

    #[test]
    fn the_ssh_command_line_is_fixed_words_and_plain_paths() {
        assert_eq!(
            remote("me@server").ssh_args().unwrap(),
            ["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "--", "me@server", "model-gateway", "admin-stdio"]
        );
        let full = Remote {
            host: "server.example.org".into(),
            command: Some("~/.local/bin/model-gateway".into()),
            state_dir: Some("/home/me/.local/state/model-gateway".into()),
            options: vec!["Port=2222".into(), "IdentityFile=~/.ssh/my gateway".into()],
            program: None,
        };
        assert_eq!(
            full.ssh_args().unwrap(),
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "Port=2222",
                "-i",
                "~/.ssh/my gateway",
                "-o",
                "ConnectTimeout=15",
                "--",
                "server.example.org",
                "~/.local/bin/model-gateway",
                "admin-stdio",
                "--state-dir",
                "/home/me/.local/state/model-gateway"
            ]
        );
        // A host that would be read as an option, or holds anything a shell or ssh could take
        // for more than a name.
        for host in ["", "-oProxyCommand=calc", "host name", "host;id", "host$(id)", "a'b", "h\nx"] {
            assert!(remote(host).ssh_args().is_err(), "{host:?}");
        }
        for host in ["server", "me@192.168.1.3", "me@[2001:db8::1]", "me@fe80::1%eth0", "a_b-c.d"] {
            assert!(remote(host).ssh_args().is_ok(), "{host:?}");
        }
        // What the far side's shell would see is refused unless it is plain.
        for word in [
            "model-gateway; id",
            "$(id)",
            "`id`",
            "a b",
            "a\tb",
            "x|y",
            "x&y",
            "x>y",
            "'x'",
            "\"x\"",
            "x\\y",
            "x*",
            "x?",
            "~root/x",
            "a~/b",
            "-rf",
            "",
            "x\ny",
            "{a,b}",
            "x#y",
            "x!y",
            "(x)",
        ] {
            assert!(!plain_word(word), "{word:?}");
            let mut r = remote("server");
            r.command = Some(word.into());
            assert!(r.ssh_args().unwrap_err().contains("--remote-command"), "{word:?}");
            let mut r = remote("server");
            r.state_dir = Some(word.into());
            assert!(r.ssh_args().unwrap_err().contains("--remote-state-dir"), "{word:?}");
        }
        for word in ["model-gateway", "~/.local/bin/model-gateway", "/opt/gw/model-gateway", "C:/gw/model-gateway.exe"]
        {
            assert!(plain_word(word), "{word:?}");
        }
        let mut r = remote("server");
        r.options = vec!["-F/tmp/x".into()];
        assert!(r.ssh_args().is_err());
    }

    #[test]
    fn a_failed_login_is_explained_in_plain_words() {
        let r = remote("me@server");
        let denied = r.explain("me@server: Permission denied (publickey,password).\r\n", Some(255));
        assert!(denied.starts_with(PREFIX) && denied.contains("ssh key") && denied.contains("never asks"), "{denied}");
        let unknown = r.explain("No ED25519 host key is known for server.\nHost key verification failed.\n", Some(255));
        assert!(unknown.contains("Connect once by hand") && unknown.contains("`ssh me@server`"), "{unknown}");
        for said in [
            "bash: line 1: model-gateway: command not found\n",
            "zsh:1: command not found: model-gateway\n",
            "'model-gateway' is not recognized as an internal or external command,\r\n",
            "sh: 1: model-gateway: not found\n",
        ] {
            let missing = r.explain(said, Some(127));
            assert!(missing.contains("--remote-command ~/.local/bin/model-gateway"), "{missing}");
        }
        let other = r.explain("ssh: Could not resolve hostname server: Name or service not known\r\n", Some(255));
        assert_eq!(
            other,
            "remote: ssh to me@server failed: ssh: Could not resolve hostname server: Name or service not known"
        );
        assert_eq!(r.explain("", Some(3)), "remote: ssh to me@server ended with status 3 before the gateway answered");
        // Whatever the far side printed, no control character of it reaches the terminal.
        assert!(!r.explain("\x1b[31mbad\x1b[0m\x07\n", Some(1)).contains('\x1b'));
    }

    #[test]
    fn the_relay_says_hello_and_answers_each_request_with_its_id() {
        // No gateway runs with this directory: every request is answered with that, and the
        // relay itself goes on.
        let dir = std::env::temp_dir().join(format!("gateway-relay-{}", crate::secret::random_hex(6).unwrap()));
        #[derive(Clone, Default)]
        struct Out(Arc<Mutex<Vec<u8>>>);
        impl Write for Out {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let out = Out::default();
        let input = "{\"cmd\":\"status\",\"id\":7,\"token\":\"x\"}\n{\"cmd\":\"usage\",\"id\":8}\n";
        relay(&dir, input.as_bytes(), out.clone()).unwrap();
        let lines = || -> Vec<Value> {
            let bytes = out.0.lock().unwrap().clone();
            String::from_utf8(bytes).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let start = Instant::now();
        while lines().len() < 3 && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = lines();
        assert_eq!(lines[0], json!({"relay": 1, "version": env!("CARGO_PKG_VERSION")}));
        let mut ids: Vec<u64> = lines[1..].iter().map(|l| l["id"].as_u64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, [7, 8]);
        for answer in &lines[1..] {
            assert_eq!(answer["ok"], false);
            assert_eq!(answer["error"], "no gateway is running with this state directory");
        }
        // A line that is no JSON ends it with an error (for standard error), after the hello.
        let out = Out::default();
        assert!(relay(&dir, "hello?\n".as_bytes(), out.clone()).unwrap_err().contains("far end of `--remote`"));
        assert_eq!(out.0.lock().unwrap().iter().filter(|b| **b == b'\n').count(), 1);
    }
}
