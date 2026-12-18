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

pub(super) struct Session {
    child: Option<Box<dyn Child + Send + Sync>>,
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
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .spawn(move || {
                let mut parser = claude_cli_compat::Parser::new(40, 120, 0);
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
                        parser.process(&initial);
                    }
                }
                let mut pending = Some(writer);
                let mut block = [0; 8192];
                while let Ok(n) = reader.read(&mut block) {
                    if n == 0 {
                        break;
                    }
                    if pending.is_none() {
                        continue;
                    }
                    parser.process(&block[..n]);
                    if claude_cli_compat::composer(parser.screen(), "") {
                        if let Some(writer) = pending.take() {
                            let _ = tx.send(writer);
                        }
                    }
                }
            })
            .map_err(|_| ())?;
        let expected = input.trim().to_owned();
        let paste = claude_cli_compat::paste(&expected).map_err(|_| ())?;
        std::thread::Builder::new()
            .spawn(move || {
                if let Ok(mut writer) = rx.recv_timeout(Duration::from_secs(25)) {
                    // The prompt can appear before the CLI connects to our MCP server.
                    if let Some(tools) = tool_ready {
                        if tools.recv_timeout(Duration::from_secs(10)).is_err() {
                            return;
                        }
                    }
                    if writer.write_all(paste.as_bytes()).and_then(|_| writer.flush()).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = writer.write_all(b"\r");
                    let _ = writer.flush();
                    // Dropping a Unix PTY writer sends EOF. Keep it until the reader exits.
                    let _ = rx.recv();
                }
            })
            .map_err(|_| ())?;
        let child = pair.slave.spawn_command(cmd).map_err(|_| ())?;
        Ok(Self {
            child: Some(child),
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
            match self.child.as_mut().map(|c| c.try_wait()) {
                Some(Ok(None)) => (),
                Some(Ok(Some(_))) => {
                    self.child = None;
                    return Line::End;
                }
                _ => return Line::End,
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(super) fn events(&mut self, line: &str) -> Vec<CliEvent> {
        self.turn.events(line).unwrap_or_else(|| vec![failed()])
    }

    pub(super) async fn stop(&mut self) {
        self.file = None;
        let child = self.child.take();
        let master = self.master.take();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(mut child) = child {
                #[cfg(unix)]
                if let Some(pid) = child.process_id() {
                    let _ = super::kill_group(pid);
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            drop(master);
        })
        .await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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
                if msg["content"].as_str()? != expected {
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
            events.push(CliEvent::MessageStart { usage });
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
                "thinking" | "redacted_thinking" => (),
                _ => return None,
            }
        }
        if let Some(reason) = msg["stop_reason"].as_str() {
            self.finished = matches!(reason, "end_turn" | "refusal" | "stop_sequence");
            events.push(CliEvent::MessageEnd { stop_reason: reason.into(), usage });
        }
        Some(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_sensitive_input_uses_print() {
        assert!(eligible("hello\nworld"));
        for text in ["  /quit", "!command", "@file", "text\n@path", "a\x1b[201~", "a\tb", "x\ry", ""] {
            assert!(!eligible(text));
        }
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
            json!({"id":"b","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"output_tokens":7}}),
        );
        assert!(
            matches!(t.events(&reply).unwrap().as_slice(),[CliEvent::MessageStart{..},CliEvent::Text(text),CliEvent::MessageEnd{usage,..}] if text=="ok" && usage.output==7)
        );
        assert!(matches!(t.events(&done).unwrap().as_slice(), [CliEvent::Result { is_error: false, .. }]));
    }

    #[tokio::test]
    #[ignore = "requires a real Claude binary and loopback mock endpoint"]
    async fn installed_terminal() {
        let port = std::env::var("MOCK_PORT").unwrap().parse::<u16>().unwrap();
        let mut command = std::process::Command::new(std::env::var_os("MOCK_CLAUDE").unwrap());
        command
            .env_clear()
            .envs(crate::cli::child_env(&|k| std::env::var_os(k), None, Duration::from_secs(60)))
            .env("ANTHROPIC_API_KEY", "only-a-test-key-for-local-probe")
            .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
            .args(crate::cli::common_arguments("haiku", None, crate::cli::SystemArg::None, None));
        let id = crate::secret::random_hex(16).unwrap();
        let dir = RunDir::create(&id).unwrap();
        assert!(dir.restrict().await);
        let cfg = dir.cfg.clone();
        let mut session = Session::spawn(&command, "hello\nworld".into(), &dir, &id, 1 << 20, None).unwrap();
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
                    };
                    let Continuation::Continue(handle, replies) =
                        run::continuation(&state.registry, &[out], "haiku", None)
                    else {
                        panic!("no continuation")
                    };
                    let (tx, rx) = mpsc::channel(16);
                    assert!(run::resume(&handle, replies, tx).await);
                    events = rx;
                }
                Event::Text(t) => text.push_str(&t),
                Event::Error(e) => panic!("{e}"),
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
