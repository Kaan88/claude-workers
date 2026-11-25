//! CLI runs: starting one, parking it while the app runs its tools, and continuing it.
//!
//! Each run is owned by one task (the "actor") that holds the child process, reads its output,
//! answers the MCP `tools/call` requests the CLI makes to the bridge, and sends [`Event`]s to the
//! HTTP response currently attached to it. When the model asks for tools, the actor hands the
//! calls to the app, drops the response (that HTTP exchange ends) and waits, with the CLI's
//! `tools/call` requests held open, for the app's follow-up request carrying the results.
//!
//! The run ends, and the child is killed and waited for, when the answer is complete, the CLI
//! fails or exits, the app does not come back in time, the run lives too long or uses too many
//! tool rounds or calls, the client goes away while attached, a follow-up does not match, or the
//! bridge shuts down. The child is also started with kill-on-drop, so no path can leave it alive.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit};
use tokio::time::{sleep_until, timeout, Duration, Instant};

use crate::cli::{self, RunDir, SystemArg};
use crate::config::Limits;
use crate::log;
use crate::openai::{self, ChatRequest, OutCall, ToolDef, ToolOut};
use crate::secret::{random_hex, Secret};
use crate::state::State;
use crate::stream::{self, CliEvent, ToolUse, Turn, Usage};

/// What a run sends to the HTTP response attached to it.
#[derive(Debug)]
pub enum Event {
    Text(String),
    /// The model wants these tools run; the response ends after them. With the usage of the
    /// model turns this response saw.
    ToolCalls(Vec<OutCall>, Usage),
    Done(Usage, Finish),
    /// A fixed sentence of the bridge's; never the CLI's own text.
    Error(&'static str),
}

/// How an answer without tool calls ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    /// The model ended its turn.
    Stop,
    /// A model turn reached the request's token limit.
    Length,
    /// The answer's text reached this stop sequence (left out of the text).
    StopSequence(String),
    /// The model declined to answer (its last turn ended with `refusal`).
    Refusal,
}

impl Finish {
    /// OpenAI's `finish_reason`.
    pub fn openai(&self) -> &'static str {
        match self {
            Finish::Length => "length",
            Finish::Stop | Finish::StopSequence(_) => "stop",
            Finish::Refusal => "content_filter",
        }
    }
}

/// Holds back the end of the answer's text while it could be the start of a stop sequence, and
/// cuts the text where one appears.
#[derive(Debug, Default)]
pub struct StopFilter {
    stops: Vec<String>,
    held: String,
}

impl StopFilter {
    pub fn new(stops: Vec<String>) -> Self {
        StopFilter { stops, held: String::new() }
    }

    /// The text that can go out now, and the stop sequence if one was reached (then nothing
    /// after it goes out).
    pub fn push(&mut self, text: &str) -> (String, Option<String>) {
        if self.stops.is_empty() {
            return (text.to_string(), None);
        }
        self.held.push_str(text);
        let hit =
            self.stops.iter().filter_map(|s| self.held.find(s.as_str()).map(|at| (at, s))).min_by_key(|(at, _)| *at);
        if let Some((at, stop)) = hit {
            let before = self.held[..at].to_string();
            self.held.clear();
            return (before, Some(stop.clone()));
        }
        let len = self.held.len();
        let keep = (1..len.min(self.longest()).saturating_add(1))
            .rev()
            .find(|&k| {
                self.held.is_char_boundary(len - k) && self.stops.iter().any(|s| s.starts_with(&self.held[len - k..]))
            })
            .unwrap_or(0);
        let rest = self.held.split_off(len - keep);
        (std::mem::replace(&mut self.held, rest), None)
    }

    /// What is held back, at the end of the text.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.held)
    }

    fn longest(&self) -> usize {
        self.stops.iter().map(String::len).max().unwrap_or(0)
    }
}

pub const CLI_ERROR: &str = "the Claude CLI reported an error";
pub const CLI_ENDED: &str = "the Claude CLI ended without an answer";
pub const TOO_MANY_CALLS: &str = "the model asked for too many tool calls at once";
pub const TOO_MANY_ROUNDS: &str = "the model used too many tool rounds";
pub const TOO_LONG: &str = "the run took too long";
pub const SHUTTING_DOWN: &str = "the bridge is shutting down";
pub const INTERNAL: &str = "the bridge failed";

/// The answer to a client's follow-up that left a call of the turn out.
pub const NO_RESULT: &str = "the client sent no result for this call";

/// The answer to the further calls of a turn when the client takes one call at a time.
pub const ONE_AT_A_TIME: &str =
    "the client takes one tool call at a time; make this call again after the first one's result";

/// What a held `tools/call` is answered with: the app's result text (an error if the app says
/// so), or one of the bridge's fixed sentences as an error.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolReply {
    pub text: String,
    pub is_error: bool,
}

impl ToolReply {
    pub fn error(text: &str) -> Self {
        ToolReply { text: text.to_string(), is_error: true }
    }
}

/// A `tools/call` request from the CLI, waiting for its result.
pub struct McpCall {
    pub tool_use_id: String,
    pub name: String,
    pub reply: oneshot::Sender<ToolReply>,
}

struct FollowUp {
    /// `(toolu id, reply)` in the parked turn's order.
    results: Vec<(String, ToolReply)>,
    sink: mpsc::Sender<Event>,
}

/// A turn waiting for the app's results.
struct Parked {
    calls: Vec<CallMap>,
    since: Instant,
}

/// One call of a parked turn: the id the app sees, the CLI's id and the tool's name.
#[derive(Debug, Clone, PartialEq)]
pub struct CallMap {
    pub bridge_id: String,
    pub tool_use_id: String,
    pub name: String,
}

/// What request handlers and the MCP endpoint know of a live run.
pub struct RunHandle {
    pub run_id: String,
    secret: Secret,
    pub model: String,
    key: Option<Secret>,
    pub tools: Vec<ToolDef>,
    mcp_tx: mpsc::Sender<McpCall>,
    follow_tx: mpsc::Sender<FollowUp>,
    parked: Mutex<Option<Parked>>,
    abort: Notify,
    /// Ended to make room for a new request.
    evict: Notify,
}

impl fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunHandle").field("model", &self.model).finish_non_exhaustive()
    }
}

impl RunHandle {
    /// Whether an `Authorization` header value carries this run's MCP secret (constant time).
    pub fn authorizes(&self, header: &[u8]) -> bool {
        Secret::new(format!("Bearer {}", self.secret.expose())).matches(header)
    }

    fn key_matches(&self, presented: Option<&Secret>) -> bool {
        match (&self.key, presented) {
            (None, None) => true,
            (Some(k), Some(p)) => k.matches(p.expose().as_bytes()),
            _ => false,
        }
    }

    fn parked(&self) -> MutexGuard<'_, Option<Parked>> {
        self.parked.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands a `tools/call` to the run; false if the run has ended.
    pub async fn call(&self, call: McpCall) -> bool {
        self.mcp_tx.send(call).await.is_ok()
    }

    /// Ends the run (a refused follow-up).
    pub fn abort(&self) {
        self.abort.notify_one();
    }
}

/// The live runs, by run id (for the MCP endpoint) and by the ids of their waiting tool calls.
#[derive(Debug, Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    runs: HashMap<String, Arc<RunHandle>>,
    calls: HashMap<String, Arc<RunHandle>>,
}

impl Registry {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn run(&self, run_id: &str) -> Option<Arc<RunHandle>> {
        self.inner().runs.get(run_id).cloned()
    }

    pub fn by_call(&self, call_id: &str) -> Option<Arc<RunHandle>> {
        self.inner().calls.get(call_id).cloned()
    }

    pub fn len(&self) -> usize {
        self.inner().runs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn insert_run(&self, handle: &Arc<RunHandle>) {
        self.inner().runs.insert(handle.run_id.clone(), handle.clone());
    }

    fn add_calls(&self, ids: &[CallMap], handle: &Arc<RunHandle>) {
        let mut inner = self.inner();
        for c in ids {
            inner.calls.insert(c.bridge_id.clone(), handle.clone());
        }
    }

    fn remove_calls(&self, ids: &[CallMap]) {
        let mut inner = self.inner();
        for c in ids {
            inner.calls.remove(&c.bridge_id);
        }
    }

    fn remove_run(&self, handle: &Arc<RunHandle>) {
        let mut inner = self.inner();
        inner.runs.remove(&handle.run_id);
        inner.calls.retain(|_, h| !Arc::ptr_eq(h, handle));
    }

    /// Ends the run with this key that has waited longest for tool results, to make room.
    /// False if there is none. (The app stops a chat by not sending the results, so a parked run
    /// may wait for a follow-up that never comes.)
    fn evict_longest_parked(&self, key: Option<&Secret>) -> bool {
        let runs: Vec<Arc<RunHandle>> = self.inner().runs.values().cloned().collect();
        let oldest = runs
            .into_iter()
            .filter(|h| h.key_matches(key))
            .filter_map(|h| {
                let since = h.parked().as_ref().map(|p| p.since)?;
                Some((since, h))
            })
            .min_by_key(|(since, _)| *since);
        match oldest {
            Some((_, handle)) => {
                handle.evict.notify_one();
                true
            }
            None => false,
        }
    }
}

/// The results of a follow-up, in the parked turn's order and keyed by the CLI's ids, if the
/// follow-up names only calls of the turn, each at most once, and at least one. A call it leaves
/// out is answered with [`NO_RESULT`] as an error (a client may take fewer calls of a turn than
/// the model made, as the app does beyond its own limit).
pub fn map_results(parked: &[CallMap], trailing: &[ToolOut]) -> Option<Vec<(String, ToolReply)>> {
    if trailing.is_empty() || trailing.len() > parked.len() {
        return None;
    }
    let mut by_id = HashMap::new();
    for out in trailing {
        if !parked.iter().any(|c| c.bridge_id == out.id) || by_id.insert(out.id.as_str(), out).is_some() {
            return None;
        }
    }
    let reply = |c: &CallMap| match by_id.get(c.bridge_id.as_str()) {
        Some(out) => ToolReply { text: out.text.clone(), is_error: out.is_error },
        None => ToolReply::error(NO_RESULT),
    };
    Some(parked.iter().map(|c| (c.tool_use_id.clone(), reply(c))).collect())
}

/// What to do with a request, judged by the tool results it ends with.
pub enum Continuation {
    /// Start a new run.
    Fresh,
    /// Hand these results to a parked run and attach the response to it.
    Continue(Arc<RunHandle>, Vec<(String, ToolReply)>),
    /// Refuse; the runs named have been ended.
    Refuse,
}

pub fn continuation(registry: &Registry, trailing: &[ToolOut], model: &str, key: Option<&Secret>) -> Continuation {
    let handles: Vec<Option<Arc<RunHandle>>> = trailing.iter().map(|t| registry.by_call(&t.id)).collect();
    let Some(handle) = handles.iter().flatten().next().cloned() else {
        // No id names a live run: nothing to continue (no tool results, or the run is gone
        // because the bridge restarted or the run timed out). See `start` for what happens.
        return Continuation::Fresh;
    };
    let same_run = handles.iter().all(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(h, &handle)));
    if !same_run {
        for h in handles.iter().flatten() {
            h.abort();
        }
        return Continuation::Refuse;
    }
    let Some(parked) = handle.parked().take() else {
        // Another follow-up got there first; leave that one be.
        return Continuation::Refuse;
    };
    registry.remove_calls(&parked.calls);
    if handle.model != model || !handle.key_matches(key) {
        handle.abort();
        return Continuation::Refuse;
    }
    match map_results(&parked.calls, trailing) {
        Some(results) => Continuation::Continue(handle, results),
        None => {
            handle.abort();
            Continuation::Refuse
        }
    }
}

/// Hands a follow-up's results to its run and attaches `sink`. False if the run has just ended.
pub async fn resume(handle: &RunHandle, results: Vec<(String, ToolReply)>, sink: mpsc::Sender<Event>) -> bool {
    handle.follow_tx.send(FollowUp { results, sink }).await.is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    Busy,
    Cli,
    Internal,
}

/// Starts a run for `req`, attached to `sink`.
///
/// A request that ends with tool results also comes here when no live run waits for them (the
/// bridge restarted, or the run timed out and was killed): a CLI process cannot be rebuilt from
/// the outside, so the whole conversation, earlier tool calls and results included, is flattened
/// into the new run's prompt as fenced data and the model carries on from there.
pub async fn start(
    state: &Arc<State>,
    req: &ChatRequest,
    key: Option<Secret>,
    sink: mpsc::Sender<Event>,
) -> Result<(), StartError> {
    if *state.shutdown.borrow() {
        return Err(StartError::Busy);
    }
    let permit = match state.slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) if state.registry.evict_longest_parked(key.as_ref()) => {
            // The evicted run gives its slot back once its process is gone.
            match timeout(Duration::from_secs(15), state.slots.clone().acquire_owned()).await {
                Ok(Ok(permit)) => permit,
                _ => return Err(StartError::Busy),
            }
        }
        Err(_) => return Err(StartError::Busy),
    };
    let run_id = random_hex(16).map_err(|_| StartError::Internal)?;
    let secret = Secret::random(32).map_err(|_| StartError::Internal)?;
    let nonce = random_hex(8).map_err(|_| StartError::Internal)?;
    let (mut system, prompt) = openai::flatten(&req.messages, &nonce);
    for note in req.notes() {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&note);
    }
    // Images need the CLI's stream-json input; a text-only conversation goes as plain text.
    let stream_json = prompt.images() > 0;
    let input = if stream_json { prompt.stream_json_line() } else { prompt.text() };
    drop(prompt);

    let dir = RunDir::create(&run_id).map_err(|_| StartError::Internal)?;
    let mcp_config = if req.tools.is_empty() {
        None
    } else {
        let config = cli::mcp_config_json(state.mcp_port, &run_id, &secret);
        Some(dir.write_private("mcp.json", config.as_bytes()).map_err(|_| StartError::Internal)?)
    };
    // Always in a private file: the system prompt is request content and must not show on the
    // CLI's command line, where other users of the machine could read it.
    let system_file;
    let system_arg = if system.is_empty() {
        SystemArg::None
    } else {
        system_file = dir.write_private("system-prompt.txt", system.as_bytes()).map_err(|_| StartError::Internal)?;
        SystemArg::File(&system_file)
    };

    let mut command = tokio::process::Command::new(&state.config.claude);
    command
        .args(cli::arguments(
            &req.model,
            req.effort.as_deref().or(state.config.effort.as_deref()),
            system_arg,
            mcp_config.as_deref(),
            stream_json,
        ))
        .env_clear()
        .envs(state.child_env.iter().cloned())
        .current_dir(&dir.work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // A small client limit is enforced: each model turn stops there and the bridge ends the answer
    // at the first such turn (the CLI would otherwise ask the model to go on). A large one is "as
    // much as you need": the turn gets the bridge's own budget and nothing ends the answer early.
    let limits = &state.config.limits;
    let enforced = req.max_tokens.filter(|n| *n < limits.ignore_max_tokens_from);
    command.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", enforced.unwrap_or(limits.output_tokens).to_string());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let (mcp_tx, mcp_rx) = mpsc::channel(16);
    let (follow_tx, follow_rx) = mpsc::channel(1);
    let handle = Arc::new(RunHandle {
        run_id,
        secret,
        model: req.model.clone(),
        key,
        tools: req.tools.clone(),
        mcp_tx,
        follow_tx,
        parked: Mutex::new(None),
        abort: Notify::new(),
        evict: Notify::new(),
    });
    state.registry.insert_run(&handle);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            state.registry.remove_run(&handle);
            dir.remove().await;
            return Err(StartError::Cli);
        }
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        state.registry.remove_run(&handle);
        let _ = child.start_kill();
        let _ = child.wait().await;
        dir.remove().await;
        return Err(StartError::Internal);
    };
    // Written from its own task, so a long prompt cannot block reading the answer.
    tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });

    let actor = Actor {
        state: state.clone(),
        limits: state.config.limits.clone(),
        handle: handle.clone(),
        child,
        dir: Some(dir),
        _permit: permit,
        lines: BufReader::new(stdout).lines(),
        mcp_rx,
        follow_rx,
        shutdown: state.shutdown.clone(),
        sink: Some(sink),
        streamed: false,
        turn: Turn::default(),
        tool_names: req.tools.iter().map(|t| t.name.clone()).collect(),
        stop: StopFilter::new(req.stop.clone()),
        cut_at_length: enforced.is_some(),
        one_call: !req.parallel_calls,
        expected: HashMap::new(),
        held: HashMap::new(),
        waiting: HashMap::new(),
        parked_until: None,
        rounds: 0,
        usage: Usage::default(),
        refused: false,
    };
    tokio::spawn(actor.run());
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Finished,
    CliFailed,
    CliGone,
    ClientGone,
    FollowUpTimeout,
    RunTimeout,
    Refused,
    Evicted,
    Limit,
    /// A stop sequence or the token limit was reached; the answer is complete.
    Cut,
    Shutdown,
    Internal,
}

impl End {
    fn describe(self) -> &'static str {
        match self {
            End::Finished => "finished",
            End::CliFailed => "the CLI reported an error",
            End::CliGone => "the CLI exited without an answer",
            End::ClientGone => "the client went away",
            End::FollowUpTimeout => "no tool results in time",
            End::RunTimeout => "the run took too long",
            End::Refused => "a follow-up did not match",
            End::Evicted => "it waited for tool results and a new request needed its slot",
            End::Limit => "a tool limit was exceeded",
            End::Cut => "the answer reached a stop sequence or its token limit",
            End::Shutdown => "the bridge is shutting down",
            End::Internal => "internal failure",
        }
    }
}

/// Most `tools/call` requests held at once: twice the calls a turn may have, and at least this.
const HELD_MIN: usize = 32;

struct Actor {
    state: Arc<State>,
    limits: Limits,
    handle: Arc<RunHandle>,
    child: Child,
    dir: Option<RunDir>,
    _permit: OwnedSemaphorePermit,
    lines: Lines<BufReader<ChildStdout>>,
    mcp_rx: mpsc::Receiver<McpCall>,
    follow_rx: mpsc::Receiver<FollowUp>,
    shutdown: watch::Receiver<bool>,
    /// The attached response; none while parked.
    sink: Option<mpsc::Sender<Event>>,
    /// Whether text went to the attached response (else the final `result` text is sent).
    streamed: bool,
    turn: Turn,
    tool_names: HashSet<String>,
    stop: StopFilter,
    /// The request set a token limit: a turn that reaches it ends the answer.
    cut_at_length: bool,
    /// The client takes one tool call per turn.
    one_call: bool,
    /// The calls of the parked (or just resumed) turn: CLI id to tool name.
    expected: HashMap<String, String>,
    /// `tools/call` requests waiting for their result, by CLI id.
    held: HashMap<String, oneshot::Sender<ToolReply>>,
    /// Results that came before their `tools/call`, by CLI id.
    waiting: HashMap<String, ToolReply>,
    parked_until: Option<Instant>,
    rounds: u32,
    /// Tokens of the model turns since the current response was attached.
    usage: Usage,
    /// The last model turn ended with `refusal`.
    refused: bool,
}

async fn closed(sink: &Option<mpsc::Sender<Event>>) {
    match sink {
        Some(s) => s.closed().await,
        None => std::future::pending().await,
    }
}

async fn sleep_opt(until: Option<Instant>) {
    match until {
        Some(t) => sleep_until(t).await,
        None => std::future::pending().await,
    }
}

impl Actor {
    async fn run(mut self) {
        let end = self.drive().await;
        self.finish(end).await;
    }

    async fn drive(&mut self) -> End {
        let deadline = Instant::now() + self.limits.run_timeout;
        loop {
            let parked_until = self.parked_until;
            tokio::select! {
                line = self.lines.next_line() => match line {
                    Ok(Some(line)) => {
                        if let Some(end) = self.on_line(&line).await {
                            return end;
                        }
                    }
                    _ => return End::CliGone,
                },
                Some(call) = self.mcp_rx.recv() => self.on_mcp(call),
                Some(follow) = self.follow_rx.recv(), if parked_until.is_some() => self.on_follow(follow),
                _ = closed(&self.sink) => return End::ClientGone,
                _ = sleep_opt(parked_until) => return End::FollowUpTimeout,
                _ = sleep_until(deadline) => return End::RunTimeout,
                _ = self.handle.abort.notified() => return End::Refused,
                _ = self.handle.evict.notified() => return End::Evicted,
                _ = self.shutdown.changed() => return End::Shutdown,
            }
        }
    }

    /// Sends to the attached response; false if it has gone away.
    async fn emit(&mut self, event: Event) -> bool {
        match &self.sink {
            Some(sink) => sink.send(event).await.is_ok(),
            None => true,
        }
    }

    async fn on_line(&mut self, line: &str) -> Option<End> {
        match stream::parse_line(line) {
            CliEvent::Text(text) => {
                self.streamed = true;
                return self.on_text(&text).await;
            }
            CliEvent::ToolStart { index, id, name } => self.turn.start(index, id, name),
            CliEvent::ToolInput { index, partial } => self.turn.input(index, &partial),
            CliEvent::BlockStop { index } => self.turn.stop(index),
            CliEvent::MessageEnd { stop_reason, usage } => {
                self.usage.add(&usage);
                self.refused = stop_reason == "refusal";
                let calls = self.turn.take();
                if stop_reason == "tool_use" {
                    return self.park(calls).await;
                }
                if stop_reason == "max_tokens" && self.cut_at_length {
                    return Some(self.done(Finish::Length).await);
                }
            }
            CliEvent::Result { is_error, text } => {
                if is_error {
                    self.emit(Event::Error(CLI_ERROR)).await;
                    return Some(End::CliFailed);
                }
                if !self.streamed {
                    if let Some(text) = text.filter(|t| !t.is_empty()) {
                        if let Some(end) = self.on_text(&text).await {
                            return Some(end);
                        }
                    }
                }
                let finish = if self.refused { Finish::Refusal } else { Finish::Stop };
                return Some(match self.done(finish).await {
                    End::Cut => End::Finished,
                    other => other,
                });
            }
            CliEvent::Other => {}
        }
        None
    }

    /// Text of the answer, through the stop sequences.
    async fn on_text(&mut self, text: &str) -> Option<End> {
        let (out, hit) = self.stop.push(text);
        if !out.is_empty() && !self.emit(Event::Text(out)).await {
            return Some(End::ClientGone);
        }
        match hit {
            Some(stop) => {
                let usage = std::mem::take(&mut self.usage);
                self.emit(Event::Done(usage, Finish::StopSequence(stop))).await;
                Some(End::Cut)
            }
            None => None,
        }
    }

    /// Sends what the stop filter held back; false if the response has gone away.
    async fn flush_text(&mut self) -> bool {
        let rest = self.stop.flush();
        rest.is_empty() || self.emit(Event::Text(rest)).await
    }

    /// Ends the answer (no tool calls).
    async fn done(&mut self, finish: Finish) -> End {
        if !self.flush_text().await {
            return End::ClientGone;
        }
        let usage = std::mem::take(&mut self.usage);
        self.emit(Event::Done(usage, finish)).await;
        End::Cut
    }

    /// The model asked for tools: hand them to the app and wait for its follow-up.
    async fn park(&mut self, calls: Vec<ToolUse>) -> Option<End> {
        let calls: Vec<ToolUse> = calls.into_iter().filter(|c| self.tool_names.contains(&c.name)).collect();
        if calls.is_empty() {
            return None;
        }
        if !self.flush_text().await {
            return Some(End::ClientGone);
        }
        if calls.len() > self.limits.max_calls {
            self.emit(Event::Error(TOO_MANY_CALLS)).await;
            return Some(End::Limit);
        }
        self.rounds += 1;
        if self.rounds > self.limits.max_rounds {
            self.emit(Event::Error(TOO_MANY_ROUNDS)).await;
            return Some(End::Limit);
        }
        self.expected = calls.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
        self.waiting.clear();
        let mut calls = calls;
        if self.one_call {
            // Only the first goes to the client; the model is told the others wait.
            for extra in calls.split_off(1) {
                let reply = ToolReply::error(ONE_AT_A_TIME);
                match self.held.remove(&extra.id) {
                    Some(held) => {
                        let _ = held.send(reply);
                    }
                    None => {
                        self.waiting.insert(extra.id, reply);
                    }
                }
            }
        }
        let mut map = Vec::with_capacity(calls.len());
        let mut out = Vec::with_capacity(calls.len());
        for call in calls {
            let Ok(id) = random_hex(16) else {
                self.emit(Event::Error(INTERNAL)).await;
                return Some(End::Internal);
            };
            let bridge_id = format!("call_{id}");
            map.push(CallMap { bridge_id: bridge_id.clone(), tool_use_id: call.id, name: call.name.clone() });
            out.push(OutCall { id: bridge_id, name: call.name, arguments: call.arguments });
        }
        // Registered before the app hears of the ids, so an immediate follow-up finds them.
        *self.handle.parked() = Some(Parked { calls: map.clone(), since: Instant::now() });
        self.state.registry.add_calls(&map, &self.handle);
        let usage = std::mem::take(&mut self.usage);
        let delivered = self.emit(Event::ToolCalls(out, usage)).await;
        self.sink = None;
        if !delivered {
            return Some(End::ClientGone);
        }
        self.parked_until = Some(Instant::now() + self.limits.followup_timeout);
        None
    }

    fn on_mcp(&mut self, call: McpCall) {
        if let Some(name) = self.expected.get(&call.tool_use_id) {
            if *name != call.name {
                let _ = call.reply.send(ToolReply::error("the call does not match the model's request"));
                return;
            }
        }
        if let Some(reply) = self.waiting.remove(&call.tool_use_id) {
            let _ = call.reply.send(reply);
            return;
        }
        if self.held.len() >= self.limits.max_calls.saturating_mul(2).max(HELD_MIN) {
            let _ = call.reply.send(ToolReply::error("too many calls are waiting"));
            return;
        }
        // Possibly before its tool_use block was read from the CLI's output: kept until the
        // app's results come.
        self.held.insert(call.tool_use_id, call.reply);
    }

    fn on_follow(&mut self, follow: FollowUp) {
        self.parked_until = None;
        self.sink = Some(follow.sink);
        self.streamed = false;
        self.usage = Usage::default();
        for (id, reply) in follow.results {
            match self.held.remove(&id) {
                Some(held) => {
                    let _ = held.send(reply);
                }
                None => {
                    self.waiting.insert(id, reply);
                }
            }
        }
    }

    async fn finish(mut self, end: End) {
        self.state.registry.remove_run(&self.handle);
        let message = match end {
            End::RunTimeout => Some(TOO_LONG),
            End::Shutdown => Some(SHUTTING_DOWN),
            End::CliGone => Some(CLI_ENDED),
            _ => None,
        };
        if let (Some(message), Some(sink)) = (message, &self.sink) {
            let _ = sink.try_send(Event::Error(message));
        }
        self.sink = None;
        // Held MCP calls get an error answer as their senders drop.
        self.held.clear();
        if end == End::Finished {
            let _ = timeout(Duration::from_secs(2), self.child.wait()).await;
        }
        let _ = self.child.start_kill();
        let _ = timeout(Duration::from_secs(10), self.child.wait()).await;
        if let Some(dir) = self.dir.take() {
            dir.remove().await;
        }
        log::line(format_args!("run ended: {}", end.describe()));
        // The slot is given back when `self` (with its permit) drops here.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parked() -> Vec<CallMap> {
        vec![
            CallMap { bridge_id: "call_a".into(), tool_use_id: "toolu_1".into(), name: "search_mail".into() },
            CallMap { bridge_id: "call_b".into(), tool_use_id: "toolu_2".into(), name: "list_folders".into() },
        ]
    }

    fn results(list: &[(&str, &str)]) -> Vec<ToolOut> {
        list.iter().map(|(a, b)| ToolOut { id: a.to_string(), text: b.to_string(), is_error: false }).collect()
    }

    fn replies(list: &[(&str, &str, bool)]) -> Vec<(String, ToolReply)> {
        list.iter().map(|(a, b, e)| (a.to_string(), ToolReply { text: b.to_string(), is_error: *e })).collect()
    }

    #[test]
    fn maps_results_in_any_order_and_keeps_errors() {
        let mut given = results(&[("call_b", "B"), ("call_a", "A")]);
        given[0].is_error = true;
        assert_eq!(map_results(&parked(), &given), Some(replies(&[("toolu_1", "A", false), ("toolu_2", "B", true)])));
    }

    #[test]
    fn answers_left_out_calls_and_refuses_extra_duplicate_or_unknown_ids() {
        assert_eq!(
            map_results(&parked(), &results(&[("call_a", "A")])),
            Some(replies(&[("toolu_1", "A", false), ("toolu_2", NO_RESULT, true)]))
        );
        assert_eq!(map_results(&parked(), &[]), None);
        assert_eq!(map_results(&parked(), &results(&[("call_a", "A"), ("call_b", "B"), ("call_c", "C")])), None);
        assert_eq!(map_results(&parked(), &results(&[("call_a", "A"), ("call_a", "B")])), None);
        assert_eq!(map_results(&parked(), &results(&[("call_a", "A"), ("call_x", "B")])), None);
    }

    fn handle(model: &str, key: Option<&str>) -> Arc<RunHandle> {
        let (mcp_tx, _) = mpsc::channel(1);
        let (follow_tx, _) = mpsc::channel(1);
        Arc::new(RunHandle {
            run_id: format!("r-{}", random_hex(8).unwrap()),
            secret: Secret::new("s".into()),
            model: model.into(),
            key: key.map(|k| Secret::new(k.into())),
            tools: vec![],
            mcp_tx,
            follow_tx,
            parked: Mutex::new(Some(Parked { calls: parked(), since: Instant::now() })),
            abort: Notify::new(),
            evict: Notify::new(),
        })
    }

    #[test]
    fn continuation_rules() {
        let registry = Registry::default();
        let ok = results(&[("call_a", "A"), ("call_b", "B")]);
        // Nothing known: a fresh run.
        assert!(matches!(continuation(&registry, &ok, "haiku", None), Continuation::Fresh));
        assert!(matches!(continuation(&registry, &[], "haiku", None), Continuation::Fresh));

        let h = handle("haiku", Some("k"));
        registry.insert_run(&h);
        registry.add_calls(&parked(), &h);
        let key = Secret::new("k".into());
        match continuation(&registry, &ok, "haiku", Some(&key)) {
            Continuation::Continue(_, r) => assert_eq!(r, replies(&[("toolu_1", "A", false), ("toolu_2", "B", false)])),
            _ => panic!("expected continue"),
        }
        // The ids are single-use.
        assert!(registry.by_call("call_a").is_none());

        // Wrong model: refused.
        let h = handle("haiku", Some("k"));
        registry.add_calls(&parked(), &h);
        assert!(matches!(continuation(&registry, &ok, "opus", Some(&key)), Continuation::Refuse));

        // Wrong key: refused.
        let h = handle("haiku", Some("k"));
        registry.add_calls(&parked(), &h);
        let other = Secret::new("other".into());
        assert!(matches!(continuation(&registry, &ok, "haiku", Some(&other)), Continuation::Refuse));

        // One id missing, one unknown: refused.
        let h = handle("haiku", None);
        registry.add_calls(&parked(), &h);
        let partial = results(&[("call_a", "A"), ("call_zzz", "B")]);
        assert!(matches!(continuation(&registry, &partial, "haiku", None), Continuation::Refuse));
    }

    #[test]
    fn evicts_the_longest_parked_run_of_the_same_key() {
        let registry = Registry::default();
        let mine = handle("haiku", Some("k"));
        let theirs = handle("haiku", Some("other"));
        registry.insert_run(&mine);
        registry.insert_run(&theirs);
        let key = Secret::new("k".into());
        assert!(registry.evict_longest_parked(Some(&key)));
        let stranger = Secret::new("nobody".into());
        assert!(!registry.evict_longest_parked(Some(&stranger)));
        // A run that is not waiting for results is never evicted.
        mine.parked().take();
        theirs.parked().take();
        assert!(!registry.evict_longest_parked(Some(&key)));
    }

    #[test]
    fn the_stop_filter_cuts_at_the_first_stop_and_holds_back_only_what_could_start_one() {
        let mut f = StopFilter::new(vec!["END".into(), "\n\n".into()]);
        assert_eq!(f.push("Hello E"), ("Hello ".to_string(), None));
        assert_eq!(f.push("x"), ("Ex".to_string(), None));
        assert_eq!(f.push("tra EN"), ("tra ".to_string(), None));
        assert_eq!(f.push("D and more"), (String::new(), Some("END".to_string())));
        let mut f = StopFilter::new(vec!["END".into()]);
        assert_eq!(f.push("ok E"), ("ok ".to_string(), None));
        assert_eq!(f.flush(), "E");
        // Several in one piece: the earliest wins; text that is not a stop passes at once.
        let mut f = StopFilter::new(vec!["b".into(), "a".into()]);
        assert_eq!(f.push("xxaxb"), ("xx".to_string(), Some("a".to_string())));
        let mut f = StopFilter::new(vec!["ü!".into()]);
        assert_eq!(f.push("grün ü"), ("grün ".to_string(), None));
        assert_eq!(f.push("x"), ("üx".to_string(), None));
        let mut none = StopFilter::new(vec![]);
        assert_eq!(none.push("END"), ("END".to_string(), None));
    }

    #[test]
    fn handle_debug_shows_no_secret() {
        let h = handle("haiku", Some("the-key"));
        let shown = format!("{h:?}");
        assert!(!shown.contains("the-key"));
        assert!(h.authorizes(b"Bearer s"));
        assert!(!h.authorizes(b"Bearer x"));
    }
}
