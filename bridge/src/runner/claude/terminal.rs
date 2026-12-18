//! Interactive Claude Code. Follow-up input is gated on the rendered composer;
//! only the transcript can establish delivery or completion.
mod input;
use super::*;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Seek, SeekFrom};
use workers_core::identity::{kill_verified_tree, ChildJob};

pub(super) struct Launch {
    pub exe: String,
    pub cwd: PathBuf,
    pub env_vars: Vec<(String, String)>,
    pub args: Vec<String>,
    pub session: String,
    pub initial_text: String,
    pub log_file: Option<fs::File>,
    pub timeout_ms: u64,
    pub idle_ms: u64,
    pub tool_idle_ms: u64,
    pub max_reply: usize,
}

// Claude may file a job under a parent project, including on resume. Look up
// only the exact UUID, under the account selected by claude_env.
fn find(projects: &Path, sid: &str) -> Result<Option<fs::File>, String> {
    let dirs = match fs::read_dir(projects) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let name = format!("{sid}.jsonl");
    let mut found = None;
    for dir in dirs.flatten() {
        if !dir.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = dir.path().join(&name);
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        if found.is_some() {
            return Err("Ambiguous Claude session in multiple projects".into());
        }
        found = Some(fs::File::open(path).map_err(|e| e.to_string())?);
    }
    Ok(found)
}

#[derive(Default)]
struct Turn {
    queue: input::Queue,
    received: Option<String>,
    previous: Vec<String>,
    reader: claude_cli_compat::turn::Turn,
}

impl Turn {
    fn record(&mut self, ev: &Value, sid: &str, marker: &str) -> Result<Option<bool>, String> {
        use claude_cli_compat::turn::Event;
        match self.reader.read(ev, sid, marker, self.queue.expected())? {
            Event::Ignore => return Ok(None),
            Event::Delivered => self.received = self.queue.receipt(),
            Event::Complete => {
                if self.queue.pending() {
                    self.previous.push(std::mem::take(&mut self.reader.answer));
                }
                return Ok(Some(true));
            }
            Event::Progress => {}
        }
        Ok(Some(false))
    }

    #[cfg(test)]
    fn event(&mut self, ev: &Value, marker: &str) -> Result<bool, String> {
        let mut ev = ev.clone();
        ev["entrypoint"] = json!("cli");
        ev["sessionId"] = json!("fixture");
        Ok(self.record(&ev, "fixture", marker)?.unwrap_or(false))
    }
}

struct Transcript {
    projects: PathBuf,
    file: Option<fs::File>,
    partial: Vec<u8>,
    sid: String,
    marker: String,
    turn: Turn,
}

impl Transcript {
    fn prepare(spec: &Launch) -> Result<Self, String> {
        let projects = spec
            .env_vars
            .iter()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| spec.cwd.join(v))
            .unwrap_or_else(|| home_path().join(".claude"))
            .join("projects");
        let mut file = None;
        let sid = if spec.session.is_empty() {
            random_uuid()
        } else {
            if !crate::config::is_uuid(&spec.session) {
                return Err("CLI mode requires a Claude session UUID".into());
            }
            let mut f = find(&projects, &spec.session)?
                .ok_or("Claude session missing in selected account")?;
            f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
            file = Some(f);
            spec.session.clone()
        };
        Ok(Self {
            projects,
            file,
            sid,
            marker: format!("Worker request {}:", random_uuid()),
            partial: vec![],
            turn: Turn::default(),
        })
    }

    fn advance(
        &mut self,
        log: &mut Option<fs::File>,
        state: &mut JobState,
        acc: &mut ClaudeAcc,
    ) -> Result<bool, String> {
        if self.file.is_none() {
            self.file = find(&self.projects, &self.sid)?;
        }
        let Some(file) = self.file.as_mut() else {
            return Ok(false);
        };
        // Bound each read so that cancellation and deadlines keep getting scheduled.
        file.take(1024 * 1024)
            .read_to_end(&mut self.partial)
            .map_err(|e| e.to_string())?;
        let mut consumed = 0;
        let mut complete = false;
        for line in self.partial.split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            consumed += line.len();
            let ev: Value = serde_json::from_slice(line)
                .map_err(|e| format!("Invalid Claude transcript: {e}"))?;
            let Some(done) = self.turn.record(&ev, &self.sid, &self.marker)? else {
                continue;
            };
            if let Some(id) = self.turn.received.take() {
                complete = false;
                if let Some(message) = state.messages.iter_mut().flatten().find(|m| m.id == id) {
                    message.delivered = true;
                }
            }
            state.session.clone_from(&self.sid);
            let now = now_ms();
            acc.peak_idle = acc
                .peak_idle
                .max(now.saturating_sub(state.last_event.unwrap_or(now)));
            state.last_event = Some(now);
            absorb_claude(state, acc, &ev);
            if ev["type"] == "assistant" {
                if let Some(f) = log.as_mut() {
                    let _ = f.write_all(line);
                }
            }
            complete |= done;
        }
        self.partial.drain(..consumed);
        if self.partial.len() > 32 * 1024 * 1024 {
            return Err("Oversized Claude transcript record".into());
        }
        acc.background = (self.turn.reader.background_count() > 0).then(|| InFlight {
            label: "background shell".into(),
            since: acc.background.as_ref().map_or_else(now_ms, |b| b.since),
            background: Some(true),
            count: Some(self.turn.reader.background_count()),
            unknown: None,
        });
        state.in_flight = acc.flight_now().cloned();
        Ok(complete)
    }
}

pub(super) async fn run(
    state: Arc<Mutex<ServerState>>,
    id: String,
    mut spec: Launch,
    mut cancel: mpsc::UnboundedReceiver<JobCancel>,
    mut steer: mpsc::UnboundedReceiver<SteerRequest>,
) {
    let start = || -> Result<_, String> {
        let transcript = Transcript::prepare(&spec)?;
        #[cfg(windows)]
        if Path::new(&spec.exe)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
        {
            return Err(
                "Interactive Claude requires a native executable, not a batch script.".into(),
            );
        }
        let mut cmd = CommandBuilder::new(&spec.exe);
        cmd.cwd(&spec.cwd);
        cmd.env_clear();
        for (k, v) in &spec.env_vars {
            cmd.env(k, v);
        }
        cmd.env("TERM", "xterm-256color");
        if env::var("FAKE_CLAUDE_NODE").ok().as_deref() == Some(&spec.exe) {
            cmd.arg("--");
        }
        cmd.args(&spec.args);
        if spec.session.is_empty() {
            cmd.args(["--session-id", &transcript.sid]);
            // A named session avoids Claude's extra Haiku requests for a title.
            cmd.arg("--name");
            cmd.arg(format!("Worker {id}"));
        }
        cmd.arg("--");
        cmd.arg(format!("{}\n{}", transcript.marker, spec.initial_text));
        let size = PtySize {
            rows: 40,
            cols: 120,
            ..Default::default()
        };
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| e.to_string())?;
        let reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let input = input::Input::start(reader, writer, size)?;
        let child = pair.slave.spawn_command(cmd).map_err(|_| {
            "Could not launch Claude in a terminal; check executable and command length"
        })?;
        Ok((transcript, pair.master, child, input))
    };
    let (mut transcript, terminal, mut child, input) = match start() {
        Ok(v) => v,
        Err(e) => {
            let mut st = state.lock().await;
            finish_job(&mut st, &id, "failed", e, false);
            return;
        }
    };
    #[cfg(windows)]
    let job = child.as_raw_handle().and_then(ChildJob::attach_raw_handle);
    #[cfg(not(windows))]
    let job: Option<ChildJob> = None;
    let pid = child.process_id().unwrap_or_default();
    let birth = process_birth(pid).ok().flatten();
    let running = mark_running(&state, &id, pid, birth.clone(), true).await;
    let mut relayed: HashMap<String, (u64, String, bool)> = HashMap::new();
    let mut acc = ClaudeAcc::new();
    let start = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let (status, reason) = loop {
        if !running {
            break ("cancelled", String::new());
        }
        let request = tokio::select! {
            why = cancel.recv() => break ("cancelled", match why {
                Some(JobCancel::User) => "stopped by `cancel`",
                _ => "its Claude session closed",
            }.into()),
            Some(req) = steer.recv() => Some(req),
            _ = tick.tick() => None
        };
        let mut st = state.lock().await;
        if st.store.cancel_asked(&id) || st.jobs.get(&id).is_some_and(|j| j.cancelled) {
            break ("cancelled", "cancelled by another session".into());
        }
        let now = now_ms();
        let mut changed = request.is_some();
        relayed.retain(|_, (deadline, _, _)| *deadline > now);
        for (key, path, deadline, text) in scan_message_relays(&st, &id, now) {
            if !path.exists() {
                continue;
            }
            let (_, reply, error) = relayed.entry(key.clone()).or_insert_with(|| {
                changed = true;
                let Some(j) = st.jobs.get_mut(&id) else {
                    return (deadline, "Job ended".to_string(), true);
                };
                match transcript.turn.queue.push(&mut j.state, key, &text) {
                    Ok(msg) => (deadline, msg, false),
                    Err(msg) => (deadline, msg, true),
                }
            });
            st.store.write_message_reply(&path, reply, *error);
        }
        let Some(j) = st.jobs.get_mut(&id) else {
            break ("cancelled", "job removed".into());
        };
        let s = &mut j.state;
        if let Some(req) = request {
            let _ = req
                .reply
                .send(transcript.turn.queue.push(s, req.id, &req.text));
        }
        let elapsed = start.elapsed().as_millis() as u64;
        if elapsed >= spec.timeout_ms {
            break ("timeout", "wall-clock limit".into());
        }
        let last = s.last_event;
        let done = match transcript.advance(&mut spec.log_file, s, &mut acc) {
            Ok(done) => done,
            Err(e) => break ("failed", e),
        };
        match transcript
            .turn
            .queue
            .tick(&input, transcript.turn.reader.started, done)
        {
            Ok(true) => break ("done", String::new()),
            Err(e)
                if transcript.turn.queue.completed_before_delivery()
                    && !transcript.turn.previous.is_empty() =>
            {
                for m in s.messages.iter_mut().flatten().filter(|m| !m.delivered) {
                    m.unconfirmed = Some(true);
                }
                break (
                    "done",
                    format!("Follow-up unconfirmed: {e}. The answer covers only completed turns."),
                );
            }
            Err(e) => break ("failed", e),
            _ => {}
        }
        if !matches!(child.try_wait(), Ok(None)) {
            break (
                "failed",
                "Claude CLI closed before completing its turn".into(),
            );
        }
        if !transcript.turn.reader.started && elapsed >= 30000 {
            break ("failed", "No Claude CLI prompt recorded. Check login, folder trust and transcript settings interactively.".into());
        }
        let now = now_ms();
        let (limit, expired) = idle_verdict(
            now.saturating_sub(s.last_event.unwrap_or(now)),
            spec.idle_ms,
            spec.tool_idle_ms,
            s.in_flight.is_some(),
        );
        if expired {
            break ("timeout", idle_reason(limit, s.in_flight.as_ref(), now));
        }
        if changed || s.last_event != last {
            let snap = s.clone();
            st.store.save_state(&snap);
        }
    };
    drop(input);
    let killed = job.is_some_and(|j| j.terminate())
        || birth.as_deref().is_some_and(|b| kill_verified_tree(pid, b));
    if !killed {
        let _ = child.kill();
    }
    let _ = tokio::task::spawn_blocking(move || {
        let _ = child.wait();
        drop(terminal);
    })
    .await;
    if !running {
        return;
    }
    let mut st = state.lock().await;
    if status == "done" {
        transcript.turn.previous.push(transcript.turn.reader.answer);
        if !reason.is_empty() {
            transcript.turn.previous.insert(0, reason);
        }
        complete(
            &mut st,
            &id,
            &acc,
            &clean_text(&transcript.turn.previous.join("\n\n")),
            spec.max_reply,
            None,
        );
    } else if let Some(j) = st.jobs.get_mut(&id) {
        for m in j
            .state
            .messages
            .iter_mut()
            .flatten()
            .filter(|m| !m.delivered)
        {
            m.unconfirmed = Some(true);
        }
        j.tree_kill_requested = killed;
        j.state.in_flight = None;
        let note = resume_note(true, &j.state.session, None, None);
        let reply = build_summary(&mut j.state, &acc, status, &reason, &note, now_ms());
        finish_job(&mut st, &id, status, reply, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_ignores_prior_answer_and_waits_for_end_of_current_turn() {
        let mut turn = Turn::default();
        let end = json!({"type":"system","subtype":"turn_duration"});
        let answer = |id: &str, text: &str| {
            json!({"type":"assistant","message":{
                "id":id,"stop_reason":"end_turn","content":[{"type":"text","text":text}]
            }})
        };
        for ev in [
            answer("old", "wrong"),
            end.clone(),
            json!({"type":"user","message":{"content":[{"type":"text","text":"marker\nprompt"}]}}),
            answer("first", "draft"),
            json!({"type":"user","message":{"content":"Stop hook feedback: retry"}}),
            answer("second", "final"),
        ] {
            assert!(!turn.event(&ev, "marker").unwrap());
        }
        assert!(turn.event(&end, "marker").unwrap());
        assert_eq!(turn.reader.answer, "final");
    }

    #[test]
    fn errors_and_truncated_replies_do_not_succeed() {
        let mut turn = Turn::default();
        turn.reader.started = true;
        let partial = json!({"type":"assistant","message":{"stop_reason":"max_tokens","content":[{"type":"text","text":"draft"}]}});
        assert!(!turn.event(&partial, "marker").unwrap());
        assert!(turn
            .event(
                &json!({"type":"system","subtype":"turn_duration"}),
                "marker"
            )
            .is_err());
        assert!(turn
            .event(
                &json!({"type":"assistant","isApiErrorMessage":true}),
                "marker"
            )
            .is_err());
        assert!(turn.event(&json!({"type":"system","subtype":"stop_hook_summary","preventedContinuation":true}),"marker").is_err());
    }

    #[test]
    fn switch_pin_matches_compiled_reader() {
        assert_eq!(
            claude_cli_compat::MARKER,
            format!(
                "workers-cli-v1:{}:end",
                include_str!("../../../claude-cli-reader.txt").trim()
            )
        );
    }

    #[test]
    fn mode_is_opt_in_and_malformed_values_never_select_print() {
        use crate::config::worker_settings;
        assert_eq!(worker_settings(&json!({})).claude_mode, "json");
        assert_eq!(
            worker_settings(&json!({"claudeMode":"cli"})).claude_mode,
            "cli"
        );
        assert_ne!(
            worker_settings(&json!({"claudeMode":true})).claude_mode,
            "json"
        );
    }
}
