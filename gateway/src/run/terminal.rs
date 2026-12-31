//! One isolated, non-resumable Claude terminal per gateway run. Only the
//! transcript feeds the protocol; terminal output (including echoes) is private.
use super::{CliEvent, Line, RunDir, Usage};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

pub(super) fn eligible(input: &str) -> bool {
    // Interactive Claude expands @paths even with --tools "" and Read denied.
    // Never send a terminal escape, command, or special key from a client.
    !input.trim().is_empty()
        && !input.trim_start().starts_with(['!', '/', '#', '?'])
        && !input.contains('@')
        && !input.chars().any(|c| c.is_control() && c != '\n')
}

// A fresh terminal collapses a large paste to a numbered chip and changes
// the footer. Only accept that exact first paste in our own named editor.
// Transcript::events still requires the entire submitted text before use.
fn collapsed_echo(parser: &claude_cli_compat::Parser, expected: &str) -> bool {
    let screen = parser.screen();
    if !screen.bracketed_paste() {
        return false;
    }
    let (height, width) = screen.size();
    let rows: Vec<_> = screen.rows(0, width).skip(usize::from(height.saturating_sub(4))).collect();
    let [top, input, bottom, footer] = rows.as_slice() else { return false };
    let lines = expected.matches('\n').count();
    let chip = match lines {
        0 => "[Pasted text #1]".to_owned(),
        1 => "[Pasted text #1 +1 line]".to_owned(),
        n => format!("[Pasted text #1 +{n} lines]"),
    };
    claude_cli_compat::named_rule(top)
        && top.ends_with(" Gateway ─")
        && claude_cli_compat::rule(bottom)
        && footer.trim() == "paste again to expand"
        && input.strip_prefix('❯').is_some_and(|value| value.trim() == chip)
}

fn submit(
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    mut writer: impl Write,
    mut tools: Option<std::sync::mpsc::Receiver<()>>,
    expected: &str,
) {
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
    let Ok(paste) = claude_cli_compat::paste(expected) else { return };
    let mut parser = claude_cli_compat::Parser::new(40, 120, 0);
    let mut pasted = false;
    let deadline = Instant::now() + Duration::from_secs(34);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(data) => {
                parser.process(&data);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(ready) = &tools {
            match ready.try_recv() {
                Ok(()) => tools = None,
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if !(claude_cli_compat::composer(parser.screen(), if pasted { expected } else { "" })
            || pasted && collapsed_echo(&parser, expected))
        {
            continue;
        }
        let bytes = if pasted { b"\r".as_slice() } else { paste.as_bytes() };
        if writer.write_all(bytes).and_then(|_| writer.flush()).is_err() {
            return;
        }
        if pasted {
            // Keep the Unix PTY writer alive until the reader exits.
            while rx.recv().is_ok() {}
            return;
        }
        pasted = true;
    }
}

// Resolve the login before redirecting HOME and CLAUDE_CONFIG_DIR. Claude owns
// the secure store (including refresh); never copy credentials into a run.
fn login_dir(command: &std::process::Command) -> Option<PathBuf> {
    let env = |key: &str| command.get_envs().find(|(name, _)| *name == key)?.1.filter(|v| !v.is_empty());
    if env("ANTHROPIC_API_KEY").is_some() || env("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
        return None;
    }
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let dir =
        env("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| env(home).map(|p| PathBuf::from(p).join(".claude")))?;
    std::path::absolute(dir).ok()
}

pub(super) struct Session {
    #[cfg(windows)]
    job: workers_core::identity::ChildJob,
    child: Option<Box<dyn Child + Send + Sync>>,
    closed: std::sync::mpsc::Receiver<()>,
    master: Option<Box<dyn MasterPty + Send>>,
    projects: PathBuf,
    file: Option<File>,
    buf: Vec<u8>,
    max: usize,
    startup: Instant,
    turn: Transcript,
}

impl Session {
    pub(super) fn spawn(
        command: &std::process::Command,
        input: String,
        dir: &RunDir,
        id: &str,
        max: usize,
        tool_ready: Option<std::sync::mpsc::Receiver<()>>,
    ) -> Result<Self, ()> {
        let sid = format!("{}-{}-4{}-8{}-{}", &id[..8], &id[8..12], &id[13..16], &id[17..20], &id[20..]);
        let mut cmd = CommandBuilder::new(command.get_program());
        cmd.cwd(&dir.work);
        cmd.env_clear();
        let mut approved = Vec::new();
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                if name == "ANTHROPIC_API_KEY" {
                    let key = value.to_str().ok_or(())?;
                    approved.push(key.get(key.len().saturating_sub(20)..).ok_or(())?);
                }
                cmd.env(name, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "TMP",
            "TEMP",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "CLAUDE_CONFIG_DIR",
        ] {
            cmd.env(key, &dir.cfg);
        }
        if let Some(login) = login_dir(command) {
            cmd.env("CLAUDE_SECURESTORAGE_CONFIG_DIR", login);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("DISABLE_AUTOUPDATER", "1");
        cmd.env("ENABLE_TOOL_SEARCH", "false");
        let cwd = dir.work.to_str().ok_or(())?;
        let mut projects = json!({});
        for path in [cwd.to_string(), cwd.replace('\\', "/"), cwd.replace('\\', "/").to_lowercase()] {
            projects[path] = json!({"hasTrustDialogAccepted":true});
        }
        let prefs = json!({"hasCompletedOnboarding":true,"theme":"dark","projects":projects,
            "customApiKeyResponses":{"approved":approved,"rejected":[]}});
        dir.write_private(".claude.json", prefs.to_string().as_bytes()).map_err(|_| ())?;
        cmd.args(command.get_args());
        cmd.args([
            "--restricted",
            "--disable-slash-commands",
            "--permission-mode",
            "dontAsk",
            "--session-id",
            &sid,
            "--name",
            "Gateway",
        ]);
        let pair =
            native_pty_system().openpty(PtySize { rows: 40, cols: 120, ..Default::default() }).map_err(|_| ())?;
        let mut reader = pair.master.try_clone_reader().map_err(|_| ())?;
        let writer = pair.master.take_writer().map_err(|_| ())?;
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let (writer_tx, writer_rx) = std::sync::mpsc::channel();
        let (closed_tx, closed) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .spawn(move || {
                let _lifetime = closed_tx;
                #[cfg(windows)]
                let mut writer = writer;
                #[cfg(windows)]
                {
                    // ConPTY requests a cursor position before the first frame.
                    let mut initial = [0; 4];
                    if reader.read_exact(&mut initial).is_err() {
                        return;
                    }
                    if &initial == b"\x1b[6n" {
                        if writer.write_all(b"\x1b[1;1R").is_err() {
                            return;
                        }
                    } else {
                        let _ = tx.send(initial.to_vec());
                    }
                }
                if writer_tx.send(writer).is_err() {
                    return;
                }
                let mut block = [0; 8192];
                while let Ok(n) = reader.read(&mut block) {
                    if n == 0 || tx.send(block[..n].to_vec()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| ())?;
        let expected = input.trim().to_owned();
        let echo = expected.clone();
        std::thread::Builder::new()
            .spawn(move || {
                if let Ok(writer) = writer_rx.recv() {
                    submit(rx, writer, tool_ready, &echo);
                }
            })
            .map_err(|_| ())?;
        let child = pair.slave.spawn_command(cmd).map_err(|_| ())?;
        #[cfg(windows)]
        let job = match child.as_raw_handle().and_then(workers_core::identity::ChildJob::attach_raw_handle) {
            Some(job) => job,
            None => {
                let mut child = child;
                let _ = child.kill();
                return Err(());
            }
        };
        Ok(Self {
            #[cfg(windows)]
            job,
            child: Some(child),
            closed,
            master: Some(pair.master),
            projects: dir.cfg.join("projects"),
            file: None,
            buf: Vec::new(),
            max,
            startup: Instant::now() + Duration::from_secs(35),
            turn: Transcript { sid, expected: Some(expected), ..Default::default() },
        })
    }

    pub(super) async fn next_line(&mut self) -> Line {
        loop {
            if let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
                if end > self.max {
                    return Line::TooLong;
                }
                let line = self.buf.drain(..=end).collect::<Vec<_>>();
                return String::from_utf8(line).map_or(Line::End, Line::Text);
            }
            if self.buf.len() > self.max {
                return Line::TooLong;
            }
            if self.turn.expected.is_some() && Instant::now() > self.startup {
                return Line::End;
            }
            if self.file.is_none() {
                if let Ok(dirs) = fs::read_dir(&self.projects) {
                    for dir in dirs.flatten().filter(|d| d.file_type().is_ok_and(|t| t.is_dir())) {
                        let path = dir.path().join(format!("{}.jsonl", self.turn.sid));
                        if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                            if self.file.is_some() {
                                return Line::End;
                            }
                            self.file = File::open(path).ok();
                        }
                    }
                }
            }
            if let Some(file) = self.file.as_mut() {
                match file.take(65536).read_to_end(&mut self.buf) {
                    Ok(0) => (),
                    Ok(_) => continue,
                    Err(_) => return Line::End,
                }
            }
            // Do not reap the leader before stop() can kill its process group.
            #[cfg(target_os = "linux")]
            if let Some(pid) = self.child.as_ref().and_then(|child| child.process_id()) {
                use rustix::process::{waitid, Pid, WaitId, WaitIdOptions as Options};
                let Some(pid) = Pid::from_raw(pid as i32) else { return Line::End };
                if matches!(waitid(WaitId::Pid(pid), Options::NOHANG | Options::NOWAIT | Options::EXITED), Ok(Some(_)))
                {
                    return Line::End;
                }
            }
            #[cfg(windows)]
            if !matches!(self.child.as_mut().map(|child| child.try_wait()), Some(Ok(None))) {
                return Line::End;
            }
            if self.closed.try_recv() != Err(std::sync::mpsc::TryRecvError::Empty) {
                return Line::End;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(super) fn events(&mut self, line: &str) -> Vec<CliEvent> {
        self.turn.events(line).unwrap_or_else(|| vec![failed()])
    }

    pub(super) async fn stop(&mut self) {
        self.file = None;
        #[cfg(windows)]
        self.job.terminate();
        let child = self.child.take();
        let master = self.master.take();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(mut child) = child {
                #[cfg(unix)]
                if let Some(pid) = child.process_id() {
                    let _ = super::kill_group(pid);
                }
                let _ = child.kill();
                reap(child.as_mut());
            }
            drop(master);
        })
        .await;
    }
}

fn reap(child: &mut (dyn Child + Send + Sync)) {
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(windows)]
            self.job.terminate();
            #[cfg(unix)]
            if let Some(pid) = child.process_id() {
                let _ = super::kill_group(pid);
            }
            let _ = child.kill();
            let _ = std::thread::Builder::new().spawn(move || reap(child.as_mut()));
        }
    }
}

fn failed() -> CliEvent {
    CliEvent::Result { is_error: true, text: None }
}

#[derive(Default)]
struct Transcript {
    sid: String,
    expected: Option<String>,
    message: String,
    index: u64,
    finished: bool,
    refused: bool,
}

// Claude 2.1.346 wraps a collapsed paste in a single pair of matching tags.
// Match the complete payload, including any embedded newlines or tags.
fn prompt_matches(content: &str, expected: &str) -> bool {
    if content == expected {
        return true;
    }
    let Some((id, body)) = content.strip_prefix("\n\n<pasted_content id=\"").and_then(|s| s.split_once("\">\n")) else {
        return false;
    };
    id.len() == 4
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && body.strip_prefix(expected).is_some_and(|tail| tail == format!("\n</pasted_content id=\"{id}\">\n"))
}

impl Transcript {
    fn events(&mut self, line: &str) -> Option<Vec<CliEvent>> {
        let v: Value = serde_json::from_str(line).ok()?;
        let mut events = Vec::new();
        if v["sessionId"] != self.sid || v["isSidechain"] == true {
            return Some(events);
        }
        let msg = &v["message"];
        let kind = v["type"].as_str()?;
        if !matches!(kind, "user" | "assistant" | "system") {
            return Some(events);
        }
        if v["entrypoint"] != "cli" {
            return None;
        }
        if let Some(expected) = &self.expected {
            if kind == "user" {
                if !prompt_matches(msg["content"].as_str()?, expected) {
                    return None;
                }
                self.expected = None;
            }
            return Some(events);
        }
        if kind == "system" && v["subtype"] == "turn_duration" {
            return self.finished.then_some(vec![CliEvent::Result { is_error: false, text: None }]);
        }
        if kind != "assistant" {
            return Some(events);
        }
        if v["isApiErrorMessage"] == true || !v["error"].is_null() || msg["model"] == "<synthetic>" {
            return Some(vec![crate::stream::parse_line(line), failed()]);
        }
        let id = msg["id"].as_str()?;
        let usage = Usage::of(msg.get("usage"));
        if self.message != id {
            self.message = id.into();
            self.index = 0;
            self.finished = false;
            self.refused = false;
            events.push(CliEvent::MessageStart {
                usage,
                model: msg["model"].as_str().and_then(crate::stream::safety_word),
            });
        } else if self.refused {
            // The transcript can repeat the refusal on more blocks of this same message.
            // They do not start another attempt or supply any more calls to run.
            return Some(events);
        }
        for block in msg["content"].as_array()? {
            let index = self.index;
            self.index += 1;
            match block["type"].as_str()? {
                "text" => events.push(CliEvent::Text(block["text"].as_str()?.into())),
                "tool_use" => {
                    let name = block["name"].as_str()?;
                    if !name.starts_with(crate::stream::TOOL_PREFIX) {
                        return None;
                    }
                    events.push(CliEvent::ToolStart { index, id: block["id"].as_str()?.into(), name: name.into() });
                    events.push(CliEvent::ToolInput { index, partial: block["input"].to_string() });
                    events.push(CliEvent::BlockStop { index });
                }
                "thinking" => {
                    if let Some(t) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                        events.push(CliEvent::Thinking { index, text: t.into() });
                        events.push(CliEvent::BlockStop { index });
                    }
                }
                "redacted_thinking" => (),
                _ => return None,
            }
        }
        if let Some(reason) = msg["stop_reason"].as_str() {
            self.refused = reason == "refusal";
            self.finished = self.refused || matches!(reason, "end_turn" | "stop_sequence");
            events.push(CliEvent::MessageEnd { stop_reason: reason.into(), usage, safety_category: None });
        }
        Some(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_uses_original_profile_unless_credentials_are_explicit() {
        let home = std::env::temp_dir().join("gateway-test-home");
        let mut command = std::process::Command::new("claude");
        command.env_clear().env("HOME", &home).env("USERPROFILE", &home);
        assert_eq!(login_dir(&command), Some(home.join(".claude")));
        command.env("CLAUDE_CONFIG_DIR", home.join("account-b"));
        assert_eq!(login_dir(&command), Some(home.join("account-b")));
        for key in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
            command.env(key, "explicit");
            assert_eq!(login_dir(&command), None);
            command.env_remove(key);
        }
    }

    #[test]
    fn terminal_sensitive_input_uses_print() {
        assert!(eligible(&"a".repeat(5000)));
        assert!(eligible("hello\nworld"));
        for text in ["  /quit", "!command", "@file", "text\n@path", "a\x1b[201~", "a\tb", "x\ry", ""] {
            assert!(!eligible(text));
        }
    }

    #[test]
    fn collapsed_receipt_requires_the_entire_prompt_and_matching_tags() {
        let wrapped = "\n\n<pasted_content id=\"12e1\">\nhello\nworld\n</pasted_content id=\"12e1\">\n";
        assert!(prompt_matches(wrapped, "hello\nworld"));
        assert!(!prompt_matches(wrapped, "hello"));
        assert!(!prompt_matches(wrapped, "world"));
        assert!(!prompt_matches(&wrapped.replacen("12e1", "1234", 1), "hello\nworld"));
        assert!(!prompt_matches(&format!("{wrapped}extra"), "hello\nworld"));
    }

    #[test]
    fn collapsed_paste_needs_the_named_editor_matching_count_and_footer() {
        let mut p = claude_cli_compat::Parser::new(40, 120, 0);
        let draw = |name, number| {
            format!("\x1b[2J\x1b[?2004h\x1b[37;1H──────── {name} ─\r\n❯ [Pasted text #{number} +200 lines]\r\n────────────\r\n  paste again to expand")
        };
        let input = "hello\n".repeat(200);
        p.process(draw("Gateway", 1).as_bytes());
        assert!(collapsed_echo(&p, &input));
        assert!(!collapsed_echo(&p, "hello"));
        p.process(b"\x1b[40;1H\x1b[2KApprove?");
        assert!(!collapsed_echo(&p, &input));
        p.process(draw("Gateway", 2).as_bytes());
        assert!(!collapsed_echo(&p, &input));
        p.process(draw("Other", 1).as_bytes());
        assert!(!collapsed_echo(&p, &input));
    }

    #[test]
    fn tool_readiness_does_not_submit_to_a_dialog_and_enter_requires_echo() {
        use std::sync::mpsc::channel;
        struct Output(std::sync::mpsc::Sender<Vec<u8>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = channel();
        let (ready, tools) = channel();
        let (out, writes) = channel();
        let thread = std::thread::spawn(move || submit(rx, Output(out), Some(tools), "hello"));
        let editor = |text| {
            format!(
                "\x1b[2J\x1b[H\x1b[?2004h──────── Gateway ─\r\n❯ {text}\r\n────────────\r\n  ⏵⏵ don't ask on\x1b[2;3H"
            )
            .into_bytes()
        };
        tx.send(editor("")).unwrap();
        tx.send(b"\x1b[2JApprove?".to_vec()).unwrap();
        ready.send(()).unwrap();
        assert!(writes.recv_timeout(Duration::from_millis(250)).is_err());
        tx.send(editor("")).unwrap();
        assert_eq!(writes.recv_timeout(Duration::from_secs(2)).unwrap(), b"\x1b[200~hello\x1b[201~");
        tx.send(editor("other")).unwrap();
        assert!(writes.recv_timeout(Duration::from_millis(400)).is_err());
        tx.send(editor("hello")).unwrap();
        assert_eq!(writes.recv_timeout(Duration::from_secs(2)).unwrap(), b"\r");
        drop(tx);
        thread.join().unwrap();
    }

    #[test]
    fn transcript_requires_matching_prompt_and_complete_turn() {
        let mut t = Transcript { sid: "id".into(), expected: Some("hello".into()), ..Default::default() };
        let line = |kind: &str, msg: Value| {
            json!({"sessionId":"id","entrypoint":"cli","type":kind,"message":msg,"subtype":"turn_duration"}).to_string()
        };
        assert!(t.events(&line("user", json!({"content":"wrong"}))).is_none());
        t.events(&line("user", json!({"content":"hello"}))).unwrap();
        let done = line("system", Value::Null);
        assert!(t.events(&done).is_none());
        let tool = line(
            "assistant",
            json!({"id":"a","content":[{"type":"tool_use","name":"mcp__app__lookup","id":"t","input":{"x":1}}],"stop_reason":"tool_use"}),
        );
        assert!(matches!(
            t.events(&tool).unwrap().as_slice(),
            [
                CliEvent::MessageStart { .. },
                CliEvent::ToolStart { .. },
                CliEvent::ToolInput { .. },
                CliEvent::BlockStop { .. },
                CliEvent::MessageEnd { .. }
            ]
        ));
        assert!(t.events(&done).is_none());
        let reply = line(
            "assistant",
            json!({"id":"b","content":[
                {"type":"thinking","thinking":"step 1","signature":"sig_1"},
                {"type":"redacted_thinking","data":"ENC"},
                {"type":"text","text":"ok"}
            ],"stop_reason":"end_turn","usage":{"output_tokens":7}}),
        );
        assert!(matches!(
            t.events(&reply).unwrap().as_slice(),
            [
                CliEvent::MessageStart { .. },
                CliEvent::Thinking { index: 0, text: thought },
                CliEvent::BlockStop { index: 0 },
                CliEvent::Text(text),
                CliEvent::MessageEnd { usage, .. }
            ] if thought == "step 1" && text == "ok" && usage.output == 7
        ));
        assert!(matches!(t.events(&done).unwrap().as_slice(), [CliEvent::Result { is_error: false, .. }]));
    }

    #[test]
    fn repeated_refusal_records_do_not_start_another_attempt() {
        let mut transcript = Transcript { sid: "id".into(), ..Default::default() };
        let line = |id: &str, reason: &str| {
            json!({"sessionId":"id","entrypoint":"cli","type":"assistant","message":{
                "id":id,"content":[{"type":"text","text":"partial"}],"stop_reason":reason
            }})
            .to_string()
        };
        let refused = line("msg_a", "refusal");
        assert!(matches!(
            transcript.events(&refused).unwrap().as_slice(),
            [CliEvent::MessageStart { .. }, CliEvent::Text(_), CliEvent::MessageEnd { stop_reason, .. }]
                if stop_reason == "refusal"
        ));
        assert!(transcript.events(&refused).unwrap().is_empty());
        assert!(matches!(
            transcript.events(&line("msg_b", "end_turn")).unwrap().as_slice(),
            [CliEvent::MessageStart { .. }, CliEvent::Text(_), CliEvent::MessageEnd { stop_reason, .. }]
                if stop_reason == "end_turn"
        ));
    }

    #[tokio::test]
    #[ignore = "requires a real Claude binary and loopback mock endpoint"]
    async fn installed_terminal() {
        check_terminal("hello\nworld".into()).await;
    }

    #[tokio::test]
    #[ignore = "requires a real Claude binary and loopback mock endpoint"]
    async fn installed_terminal_large_paste() {
        check_terminal(format!("{}end", "hello world\n".repeat(200))).await;
    }

    async fn check_terminal(input: String) {
        let port = std::env::var("MOCK_PORT").unwrap().parse::<u16>().unwrap();
        let mut command = std::process::Command::new(std::env::var_os("MOCK_CLAUDE").unwrap());
        command
            .env_clear()
            .envs(crate::cli::child_env(&|k| std::env::var_os(k), None, Duration::from_secs(60)))
            .env("ANTHROPIC_API_KEY", "only-a-test-key-for-local-probe")
            .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
            .args(crate::cli::common_arguments("haiku", None, crate::cli::SystemArg::None, None, true));
        let id = crate::secret::random_hex(16).unwrap();
        let dir = RunDir::create(&id).unwrap();
        assert!(dir.restrict().await);
        let cfg = dir.cfg.clone();
        let mut session = Session::spawn(&command, input, &dir, &id, 1 << 20, None).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(45), async {
            let mut text = String::new();
            while let Line::Text(line) = session.next_line().await {
                for ev in session.events(&line) {
                    match ev {
                        CliEvent::Text(t) => text.push_str(&t),
                        CliEvent::Result { is_error, .. } => return Some((text, is_error)),
                        _ => (),
                    }
                }
            }
            None
        })
        .await;
        session.stop().await;
        dir.remove().await;
        assert!(!cfg.exists());
        assert_eq!(result.unwrap(), Some(("FINAL".into(), false)));
    }

    #[tokio::test]
    #[ignore = "requires installed Claude and a mock model calling lookup once"]
    async fn installed_terminal_tool_round_trip() {
        use crate::run::{self, Continuation, Event};
        use tokio::sync::{mpsc, watch};
        let port = std::env::var("MOCK_PORT").unwrap().parse::<u16>().unwrap();
        let mut cfg = crate::state::tests::config();
        cfg.claude = std::env::var_os("MOCK_CLAUDE").unwrap().into();
        cfg.limits.claude_mode = crate::config::ClaudeMode::Cli;
        cfg.limits.run_timeout = Duration::from_secs(45);
        let mut state = crate::state::tests::state_with(cfg);
        state.child_env = crate::cli::child_env(&|k| std::env::var_os(k), None, Duration::from_secs(60));
        state.child_env.push(("ANTHROPIC_API_KEY".into(), "only-a-test-key-for-local-probe".into()));
        state.child_env.push(("ANTHROPIC_BASE_URL".into(), format!("http://127.0.0.1:{port}").into()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.mcp_port = listener.local_addr().unwrap().port();
        let (_stop, rx) = watch::channel(false);
        state.shutdown = rx.clone();
        let state = std::sync::Arc::new(state);
        let s = state.clone();
        let server = tokio::spawn(crate::http::serve(
            listener,
            rx,
            |_| (16, 16),
            move |peer, req| crate::mcp::handle(s.clone(), peer, req),
        ));
        let body = json!({"model":"haiku","messages":[{"role":"user","content":"Use lookup"}],
            "tools":[{"type":"function","function":{"name":"lookup","description":"fixture","parameters":{"type":"object","properties":{}}}}]});
        let req =
            crate::openai::parse_request(body.to_string().as_bytes(), &state.limits(), &["haiku".into()]).unwrap();
        let (tx, mut events) = mpsc::channel(16);
        let task = run::start(&state, &req, None, tx, Default::default(), None, Default::default()).await.unwrap();
        let mut text = String::new();
        let mut called = false;
        while let Some(event) = events.recv().await {
            match event {
                Event::ToolCalls(calls, _) => {
                    assert_eq!(calls.len(), 1);
                    assert_eq!(calls[0].name, "lookup");
                    assert!(!called);
                    called = true;
                    let out = crate::openai::ToolOut {
                        id: calls[0].id.clone(),
                        text: "fixture-verified".into(),
                        is_error: false,
                        images: vec![],
                        notes: None,
                    };
                    let Continuation::Continue(handle, replies) =
                        run::continuation(&state.registry, &[out], "haiku", None)
                    else {
                        panic!("no continuation")
                    };
                    let (tx, rx) = mpsc::channel(16);
                    assert!(
                        run::resume(&handle, replies, None, &req, run::Payer::new(&state, &handle.meta, "haiku"), tx)
                            .await
                    );
                    events = rx;
                }
                Event::Text(t) => text.push_str(&t),
                Event::Error(e) => panic!("{}", e.message),
                Event::Done(..) => break,
                _ => (),
            }
        }
        task.await.unwrap();
        server.abort();
        assert!(called);
        assert_eq!(text, "FINAL");
    }
}
