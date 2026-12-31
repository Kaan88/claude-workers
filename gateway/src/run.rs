//! CLI runs: starting one, parking it while the client runs its tools, and continuing it.
//!
//! Each run is owned by one task (the "actor") that holds the child process, reads its output,
//! answers the MCP `tools/call` requests the CLI makes to the gateway, and sends [`Event`]s to the
//! HTTP response currently attached to it. When the model asks for tools, the actor hands the
//! calls to the client, drops the response (that HTTP exchange ends) and waits, with the CLI's
//! `tools/call` requests held open, for the client's follow-up request carrying the results.
//!
//! A run of the Codex CLI (see `codex`) differs in two ways. Its output has whole messages and
//! one usage at the end of the turn. And the model's tool call is the `tools/call` request
//! itself: the actor gathers the requests that come within a moment of each other, hands them
//! to the client as one turn's calls and holds them open as it does Claude's.
//!
//! The run ends, and the child is killed and waited for, when the answer is complete, the CLI
//! fails or exits, the client does not come back in time, the run lives too long or uses too many
//! tool rounds or calls, the client goes away while attached, a follow-up does not match, or the
//! gateway shuts down. The child is also started with kill-on-drop, so no path can leave it alive.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::{sleep_until, timeout, Duration, Instant};

use crate::agy;
pub(crate) mod agy_session;
mod conversation;
pub(crate) mod replay;
pub(crate) mod safety;
mod terminal;
use crate::cli::{self, RunDir, SystemArg};
use crate::codex;
use crate::codex_rollout;
use crate::config::{Config, Limits};
use crate::image::Image;
use crate::image_work;
use crate::log;
use crate::openai::{self, ChatRequest, OutCall, ToolDef, ToolOut};
use crate::secret::{random_alnum, random_hex, Secret};
use crate::state::{Slot, SlotQueue, State};
use crate::stream::{self, CliEvent, ToolUse, Turn, Usage};
pub(crate) use conversation::{followup_id, send_turn, session_id, Next, Restart};

/// What a run sends to the HTTP response attached to it.
#[derive(Debug)]
pub enum Event {
    /// A model turn began; the input usage the service gave at its start (Anthropic's
    /// `message_start` carries it).
    Started(Usage),
    /// Visible thinking text of the current thinking block (no signature, never redacted).
    Thinking(String),
    /// The current thinking block ended.
    ThinkingDone,
    Text(String),
    SafetyStop(Box<safety::SafetyStop>),
    /// The model wants these tools run; the response ends after them. With the usage of the
    /// model turns this response saw.
    ToolCalls(Vec<OutCall>, Tokens),
    /// Images the model generated (a Codex run), at the end of the answer's text and before
    /// `Done`. They are not text: no stop sequence and no token limit looks at them.
    Images(Vec<Image>),
    ImageReport(ImageReport),
    Done(Tokens, Finish),
    /// A sentence of the gateway's own; never the CLI's text.
    Error(RunError),
}

/// The tokens of a response on their way to it. Who takes them counts them; when the event is
/// dropped unread (the client left), they go into the usage history here.
#[derive(Debug)]
pub struct Tokens {
    usage: Usage,
    pub(crate) at: u64,
    payer: Option<Payer>,
}

impl Tokens {
    pub fn take(mut self) -> Usage {
        self.payer = None;
        self.usage
    }
}

impl Drop for Tokens {
    fn drop(&mut self) {
        if let Some(payer) = self.payer.take() {
            payer.count(&self.usage);
        }
    }
}

/// Where the tokens of the attached response are counted: under the request it answers, which
/// may have come on another route than the one that started the run.
#[derive(Debug, Clone)]
pub struct Payer {
    state: Arc<State>,
    label: String,
    model: String,
    route: &'static str,
}

impl Payer {
    pub(crate) fn new(state: &Arc<State>, meta: &RunMeta, model: &str) -> Self {
        Self { state: state.clone(), label: meta.label.clone(), model: model.into(), route: meta.route }
    }

    fn tokens(&self, usage: Usage) -> Tokens {
        Tokens { usage, at: crate::keys::now(), payer: Some(self.clone()) }
    }

    /// Counts tokens into the usage history that no response counts (its client had gone, or
    /// none was attached), so that what a key used is counted whether or not its answer arrived.
    fn count(&self, usage: &Usage) {
        if *usage == Usage::default() {
            return;
        }
        let mut counts = crate::usage::Counts::default();
        counts.tokens(usage);
        self.state.record_usage(&self.label, &self.model, self.route, &counts);
    }
}

#[derive(Debug, Default)]
pub struct ImageReport {
    pub(crate) rollout: codex_rollout::Report,
    pub(crate) stdout: codex::ImageTool,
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

/// One ordered block of a whole answer before tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerBlock {
    Thinking(String),
    Text(String),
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
/// The same two for a run of the Codex CLI.
pub const CODEX_ERROR: &str = "the Codex CLI reported an error";
pub const CODEX_ENDED: &str = "the Codex CLI ended without an answer";
/// The same two for a run of the Antigravity CLI (`agy`).
pub const AGY_ERROR: &str = "the Antigravity CLI reported an error";
pub const AGY_ENDED: &str = "the Antigravity CLI ended without an answer";
pub const IMAGE_CONTENT_POLICY: &str = "The image was refused by OpenAI's content filter. Try rewording the prompt.";
pub const TOO_MANY_CALLS: &str = "the model asked for too many tool calls at once";
pub const TOO_MANY_ROUNDS: &str = "the model used too many tool rounds";
/// Antigravity: the reads of long results by parts (see `agy::LongResults`).
pub const TOO_MANY_READS: &str = "the model read parts of long tool results too many times";
pub const BAD_CALL: &str = "the model made a tool call whose arguments are too large or not a JSON object";
pub const TOO_LONG: &str = "the run took too long";
pub const SHUTTING_DOWN: &str = "the gateway is shutting down";
pub const INTERNAL: &str = "the gateway failed";
/// The operator ended the run (the admin channel's cancel, or the tunnel switch): asking again
/// would only start it again, so it is not to be retried.
pub const CANCELLED: &str = "the run was cancelled by the operator";
/// The conversation does not fit the model. It begins with the words the Messages API uses,
/// which clients look for to shorten a conversation (Claude Code does).
pub const PROMPT_TOO_LONG: &str = "prompt is too long: the conversation is longer than the model's context window";
/// A provider refusal, separate from the gateway's own concurrency limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throttle {
    Usage { resets_at: Option<Duration> },
    Capacity,
}

impl Throttle {
    fn usage(reset: Option<u64>, now: Duration) -> Self {
        // Providers report either Unix seconds or milliseconds. Allow even annual plan resets,
        // but never turn an old timestamp or nonsensical value into a retry hint.
        const MAX_RESET_WAIT: Duration = Duration::from_secs(366 * 24 * 60 * 60);
        let resets_at = reset.and_then(|raw| {
            [Duration::from_secs(raw), Duration::from_millis(raw)]
                .into_iter()
                .find(|at| *at > now && *at <= now.saturating_add(MAX_RESET_WAIT))
        });
        Self::Usage { resets_at }
    }

    pub fn resets_at(self) -> Option<u64> {
        match self {
            Self::Usage { resets_at } => resets_at.map(|at| at.as_secs()),
            Self::Capacity => None,
        }
    }

    pub fn retry_after(self) -> u64 {
        self.retry_after_at(crate::keys::unix_time())
    }

    fn retry_after_at(self, now: Duration) -> u64 {
        match self {
            Self::Usage { resets_at: Some(at) } => {
                let wait = at.saturating_sub(now);
                wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
            }
            Self::Usage { resets_at: None } => 300,
            Self::Capacity => 5,
        }
    }
}

#[test]
fn review_reset_keeps_milliseconds_until_retry_after_is_written() {
    let ms = Duration::from_millis;
    let now = 1_800_000_000_200;
    let throttle = Throttle::usage(Some(now + 300), ms(now));
    assert_eq!(throttle.resets_at(), Some(now / 1_000));
    assert_eq!(throttle.retry_after_at(ms(now)), 1);
    assert_eq!(throttle.retry_after_at(ms(now + 301)), 0);
    assert_eq!(Throttle::usage(Some(now - 1), ms(now)).retry_after_at(ms(now)), 300);
    assert_eq!(Throttle::usage(Some(now + 1_001), ms(now)).retry_after_at(ms(now)), 2);
}

#[derive(Debug)]
pub struct RunError {
    pub message: Cow<'static, str>,
    pub throttle: Option<Throttle>,
    context_length: bool,
}

impl From<&'static str> for RunError {
    fn from(message: &'static str) -> Self {
        Self { message: message.into(), throttle: None, context_length: false }
    }
}

impl RunError {
    fn throttled(backend: Backend, throttle: Throttle) -> Self {
        let login = match backend {
            Backend::Claude => "Claude login",
            Backend::Codex => "Codex login",
            Backend::Agy => "Antigravity login",
        };
        let message = match throttle {
            Throttle::Usage { .. } => {
                let resets_at = throttle.resets_at();
                let end = resets_at.map_or_else(
                    || "the reset time is unknown".to_owned(),
                    |at| format!("it resets at {}", log::utc(at)),
                );
                format!("the usage limit of the gateway's {login} is reached; {end}")
            }
            Throttle::Capacity => format!("the gateway's {login} is temporarily short of capacity; try again later"),
        };
        Self { message: message.into(), throttle: Some(throttle), context_length: false }
    }

    fn codex_input_too_long(max: u64) -> Self {
        let message = format!(
            "prompt is too long: Codex accepts at most {max} characters of input text; compact the conversation and try again"
        );
        Self { message: message.into(), throttle: None, context_length: true }
    }

    pub(crate) fn annotate(&self, detail: &mut serde_json::Value, streamed: bool) {
        if let Some(throttle) = self.throttle {
            if let Some(at) = throttle.resets_at() {
                detail["resets_at"] = at.into();
            }
            if streamed {
                // HTTP headers are already out; keep the retry hint with the SSE error.
                detail["retry_after"] = throttle.retry_after().into();
            }
        }
    }

    pub fn failure(&self) -> Failure {
        match self.throttle {
            Some(Throttle::Usage { .. }) => Failure {
                status: 429,
                anthropic: "rate_limit_error",
                openai: "requests",
                code: "rate_limit_exceeded",
                param: None,
            },
            Some(Throttle::Capacity) => Failure {
                status: 429,
                anthropic: "rate_limit_error",
                openai: "requests",
                code: "capacity_unavailable",
                param: None,
            },
            None if self.context_length => failure(PROMPT_TOO_LONG),
            None => failure(&self.message),
        }
    }
}

/// Whether an answer that failed with this message may be asked for again: a failure of the CLI
/// or the gateway, not a limit the answer ran into.
pub fn retryable(message: &str) -> bool {
    [CLI_ERROR, CLI_ENDED, CODEX_ERROR, CODEX_ENDED, AGY_ERROR, AGY_ENDED, SHUTTING_DOWN, INTERNAL].contains(&message)
}

/// Which CLI runs a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Claude,
    Codex,
    Agy,
}

impl Backend {
    /// All of them do: AGY gets pictures through a tool of the gateway's (see `agy::VIEWER`).
    pub(crate) fn supports_image_input(self) -> bool {
        true
    }

    /// The CLI that serves `model`: Codex for `--codex-model`, Antigravity for `--agy-model`,
    /// Claude for the rest.
    pub fn of(config: &Config, model: &str) -> Backend {
        if config.is_codex(model) {
            Backend::Codex
        } else if config.is_agy(model) {
            Backend::Agy
        } else {
            Backend::Claude
        }
    }

    /// The fixed sentence for a failure the CLI reported.
    pub fn error(self) -> &'static str {
        match self {
            Backend::Claude => CLI_ERROR,
            Backend::Codex => CODEX_ERROR,
            Backend::Agy => AGY_ERROR,
        }
    }

    /// The fixed sentence for a CLI that ended without an answer.
    pub fn ended(self) -> &'static str {
        match self {
            Backend::Claude => CLI_ENDED,
            Backend::Codex => CODEX_ENDED,
            Backend::Agy => AGY_ENDED,
        }
    }
}

/// How a run's failure is told to the client: the status of a whole answer, and the error's
/// type and code in each protocol's words (in a stream too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    pub status: u16,
    /// The Messages API's error type.
    pub anthropic: &'static str,
    /// OpenAI's error type, code and the request field at fault.
    pub openai: &'static str,
    pub code: &'static str,
    pub param: Option<&'static str>,
}

/// The failure a message of a run's stands for. What the services themselves refuse with a
/// status of their own keeps that status here: a conversation that is too long is the
/// request's fault (400; OpenAI's code is `context_length_exceeded`), a limit of the login is a
/// 429. Everything else is the gateway's or the CLI's failure: 502, or 503 while shutting down.
pub fn failure(message: &str) -> Failure {
    let of = |status, anthropic, openai, code, param| Failure { status, anthropic, openai, code, param };
    match message {
        PROMPT_TOO_LONG | agy::INPUT_TOO_LONG | agy::REPLAY_TOO_LONG => {
            of(400, "invalid_request_error", "invalid_request_error", "context_length_exceeded", Some("messages"))
        }
        SHUTTING_DOWN => of(503, "api_error", "server_error", "server_error", None),
        _ => of(502, "api_error", "server_error", "server_error", None),
    }
}

/// The answer to a client's follow-up that left a call of the turn out.
pub const NO_RESULT: &str = "the client sent no result for this call";

/// The answer to the further calls of a turn when the client takes one call at a time.
pub const ONE_AT_A_TIME: &str =
    "the client takes one tool call at a time; make this call again after the first one's result";

/// What a held `tools/call` is answered with: the client's result text (an error if the client says
/// so), or one of the gateway's fixed sentences as an error.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolReply {
    pub text: String,
    pub is_error: bool,
    pub images: Vec<Image>,
    /// Where the client's notes begin in the text (see [`ToolOut`]).
    pub notes: Option<usize>,
}

impl ToolReply {
    pub fn error(text: &str) -> Self {
        ToolReply { text: text.to_string(), is_error: true, images: Vec::new(), notes: None }
    }
}

/// The answer to a call of a tool the request did not offer (a Codex run; Claude's are left
/// out of the turn as the stream is read).
pub const NOT_OFFERED: &str = "this tool is not one the client offers";

/// The answer to a call that cannot belong to the turn (another tool than the model named, or
/// an id that is already waiting).
pub const NO_MATCH: &str = "the call does not match the model's request";

/// A `tools/call` request from the CLI, waiting for its result.
pub struct McpCall {
    /// The CLI's id for the call: Claude's `toolu_...`, Codex's `callId`.
    pub tool_use_id: String,
    pub name: String,
    pub asked: Asked,
    pub reply: oneshot::Sender<ToolReply>,
    /// The [`Pass`] it came with.
    pub pass: u32,
}

/// What opens a run's tool endpoint. A process that takes the place of another has a new one, so
/// that no request the old one still had on its way is taken for a call of the new one's.
struct Pass {
    number: u32,
    secret: Secret,
}

impl Pass {
    fn first(secret: Secret) -> Mutex<Pass> {
        Mutex::new(Pass { number: 0, secret })
    }
}

/// What a `tools/call` request is to its run.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// Claude: the CLI's output names the model's tool use; the request waits for its result.
    Result,
    /// Codex: the request itself is the model's tool use, with these arguments (none when they
    /// could not be read, see `codex::call_arguments`).
    Call(Option<String>),
}

/// How long a Codex run gathers `tools/call` requests before it hands them to the client: calls
/// the model makes together come within a moment of each other and go to the client together.
const GATHER: Duration = Duration::from_millis(150);

struct FollowUp {
    /// The next turn of an idle session, and who hears whether the run took it.
    input: Option<(String, oneshot::Sender<Result<(), Inherited>>)>,
    /// `(toolu id, reply)` in the parked turn's order.
    results: Vec<(String, ToolReply)>,
    /// What the user wrote while the run waited.
    words: Option<Words>,
    sink: mpsc::Sender<Event>,
    sent: conversation::Sent,
    payer: Payer,
    allowed: Allowed,
}

/// The user's words for a run that waits for tool results.
pub(crate) struct Words {
    pub said: openai::Content,
    /// Antigravity: the whole conversation as one input line, for when the CLI's own cannot go
    /// on. None: it is too long for that.
    pub replay: Option<String>,
}

/// Results that wait until the CLI has the user's words, so that the model gets both before its
/// next step.
struct Uptake {
    /// The words' line, as the CLI names it.
    id: String,
    results: Vec<(String, ToolReply)>,
    until: Instant,
}

/// How long the CLI may take to say that it has read the words. It takes milliseconds. One that says
/// nothing gets no results either: the answer fails, and asking again starts a fresh run in which
/// the words are the user's message.
const UPTAKE: Duration = Duration::from_secs(10);

/// The most of a call's arguments that is told again with its result (see [`Actor::asked`]).
const ARGUMENTS_TOLD: usize = 1000;

/// What a request says about its answer that the gateway itself sees to.
struct Allowed {
    stop: Vec<String>,
    max_tokens: Option<u32>,
    one_call: bool,
    /// The only tool that may be called, by its name toward the CLI.
    only: Option<String>,
}

impl Allowed {
    fn new(req: &ChatRequest) -> Self {
        Self {
            stop: req.stop.clone(),
            max_tokens: req.max_tokens,
            one_call: !req.parallel_calls,
            only: match &req.choice {
                openai::Choice::Named(name) => Some(openai::cli_tool_name(name).into_owned()),
                _ => None,
            },
        }
    }
}

/// The visible text a request's token limit allows, in characters, when it is small enough to be
/// meant.
fn visible_limit(max_tokens: Option<u32>, limits: &Limits) -> Option<usize> {
    max_tokens.filter(|n| *n < limits.ignore_max_tokens_from).map(|n| (n as usize).saturating_mul(CHARS_PER_TOKEN))
}

/// Give a long AGY tool exchange time to get its results before reclaiming its slot.
const LONG_AGY_GRACE: Duration = Duration::from_secs(5 * 60);

/// A turn waiting for the client's results.
struct Parked {
    calls: Vec<CallMap>,
    since: Instant,
}

/// One call of a parked turn: the id the client sees, the CLI's id and the tool's name.
#[derive(Debug, Clone, PartialEq)]
pub struct CallMap {
    pub gateway_id: String,
    pub tool_use_id: String,
    pub name: String,
}

/// What request handlers and the MCP endpoint know of a live run.
pub struct RunHandle {
    pub(crate) effort_used: String,
    conversation: Mutex<Option<conversation::Conversation>>,
    pub(crate) account: Option<String>,
    pub run_id: String,
    pass: Mutex<Pass>,
    known_model: bool,
    pub model: String,
    key: Option<Secret>,
    pub tools: Vec<ToolDef>,
    mcp_tx: mpsc::Sender<McpCall>,
    /// Keep the MCP request limit the run started with when max-body is changed live.
    pub(crate) mcp_body_limit: usize,
    pub(crate) terminal_tools: Option<std::sync::mpsc::SyncSender<()>>,
    /// Antigravity with tools: the results it cannot take at once.
    pub(crate) long_results: Option<agy::LongResults>,
    follow_tx: mpsc::Sender<FollowUp>,
    parked: Mutex<Option<Parked>>,
    /// An AGY replay of the last accepted request exceeds one CLI input message.
    agy_replay_too_long: AtomicBool,
    retries: Mutex<replay::Retries>,
    /// The run can be given words of the user's while it waits (see [`Words`]).
    takes_words: AtomicBool,
    abort: Notify,
    /// Ended while parked, by a request or by the operator.
    evict: Notify,
    /// Set when the operator ends the run (the admin channel's cancel, or the tunnel switch).
    cancelled: AtomicBool,
    /// Set (with the parked turn taken) when the run is being ended to make room: a follow-up
    /// for it then starts a fresh run instead of being refused.
    evicted: AtomicBool,
    /// What the status shows of it: no content.
    pub meta: RunMeta,
    pub started: Instant,
}

/// What a run is, for the status and the per-key limits: never anything of its content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunMeta {
    /// The route it was started on, as displayed by the Activity and Usage pages.
    pub route: &'static str,
    /// The protocol of that route (`openai` or `anthropic`).
    pub protocol: &'static str,
    /// The key's label (`none`, `key-file` or a named key's).
    pub label: String,
    /// The named key's id.
    pub key_id: Option<String>,
    /// It was started by a public request: one that came through a trusted proxy (the tunnel).
    pub public: bool,
    /// The request that started it, in numbers and flags.
    pub shape: openai::Shape,
}

/// A live run as the status shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunInfo {
    /// The first 8 characters of the run id: enough to name it for cancel and evict.
    pub id: String,
    pub age_secs: u64,
    /// How long it has waited for tool results, or been idle, when it does either.
    pub parked_secs: Option<u64>,
    /// Its answer is complete: it waits for no tool result, only for its session's next turn.
    pub idle: bool,
    pub model: String,
    pub meta: RunMeta,
}

impl fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunHandle").field("model", &self.model).finish_non_exhaustive()
    }
}

impl RunHandle {
    /// Whether an `Authorization` header value carries this run's MCP secret (constant time).
    pub fn authorizes(&self, header: &[u8]) -> bool {
        self.pass_of(header).is_some()
    }

    /// The number of the pass the header carries, when it is the run's present one.
    pub(crate) fn pass_of(&self, header: &[u8]) -> Option<u32> {
        let pass = self.pass();
        Secret::new(format!("Bearer {}", pass.secret.expose())).matches(header).then_some(pass.number)
    }

    pub(crate) fn has_pass(&self, number: u32) -> bool {
        self.pass().number == number
    }

    /// Does this if the pass is the run's present one. No other process takes over meanwhile.
    pub(crate) fn with_pass<T>(&self, number: u32, work: impl FnOnce() -> T) -> Option<T> {
        let pass = self.pass();
        (pass.number == number).then(work)
    }

    fn pass(&self) -> MutexGuard<'_, Pass> {
        self.pass.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn retries(&self) -> MutexGuard<'_, replay::Retries> {
        self.retries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key_matches(&self, presented: Option<&Secret>) -> bool {
        match (&self.key, presented) {
            (None, None) => true,
            (Some(k), Some(p)) => k.matches(p.expose().as_bytes()),
            _ => false,
        }
    }

    pub(crate) fn takes_words(&self) -> bool {
        self.takes_words.load(Ordering::SeqCst)
    }

    fn parked(&self) -> MutexGuard<'_, Option<Parked>> {
        self.parked.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sends one event of the answer. `before` runs when there is room for the event, so that it
    /// is sure to go out, and before the client can see it: what the event says of the run (it
    /// waits, it is over) becomes true then, not while the event still waits for a slow client.
    async fn send_event(&self, sink: &mpsc::Sender<Event>, event: Event, before: impl FnOnce()) -> Option<End> {
        let Ok(permit) = sink.reserve().await else { return Some(End::ClientGone) };
        before();
        permit.send(event);
        None
    }

    /// Hands a `tools/call` to the run; false if the run has ended.
    pub async fn call(&self, call: McpCall) -> bool {
        self.mcp_tx.send(call).await.is_ok()
    }

    /// Ends the run because the operator said so; its end is logged as that.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.abort.notify_one();
    }

    fn short_id(&self) -> String {
        self.run_id.chars().take(8).collect()
    }

    fn diagnostic_model(&self) -> &str {
        if self.known_model {
            &self.model
        } else {
            "unknown"
        }
    }

    pub(crate) fn report(&self) -> String {
        format!(
            "run={} model={} duration_secs={}",
            self.short_id(),
            self.diagnostic_model(),
            self.started.elapsed().as_secs()
        )
    }

    pub fn info(&self) -> RunInfo {
        let (parked_secs, idle) = match self.parked().as_ref() {
            Some(p) => (Some(p.since.elapsed().as_secs()), p.calls.is_empty()),
            None => (None, false),
        };
        RunInfo {
            id: self.short_id(),
            age_secs: self.started.elapsed().as_secs(),
            parked_secs,
            idle,
            model: self.model.clone(),
            meta: self.meta.clone(),
        }
    }
}

/// The live runs, by run id (for the MCP endpoint) and by the ids of their waiting tool calls.
#[derive(Debug)]
pub struct Registry {
    inner: Mutex<Inner>,
    /// Told whenever a request that waits may find room: a run left, a key's place came free, or
    /// a limit was changed.
    changed: Arc<Notify>,
}

impl Default for Registry {
    fn default() -> Self {
        let inner = Inner::default();
        Registry { changed: inner.places.freed.clone(), inner: Mutex::new(inner) }
    }
}

#[derive(Debug, Default)]
struct Inner {
    agy: agy_session::Store,
    saved: std::collections::VecDeque<conversation::Saved>,
    /// How many threads were saved: each gets its number.
    saves: u64,
    restarts: std::collections::BTreeMap<String, u64>,
    session_starts: std::collections::HashSet<[u8; 32]>,
    runs: HashMap<String, Arc<RunHandle>>,
    calls: HashMap<String, Arc<RunHandle>>,
    /// The places taken among the runs of each named key.
    places: Places,
    /// What each run has until its process is gone, by run id (see [`Registered`]).
    held: HashMap<String, Held>,
    /// How often the runs of public requests were ended with the switch: a request that waited
    /// for room then is refused, also when public access is on again.
    public_cuts: u64,
}

/// How many places of each named key are taken: one for each [`KeyPlace`] there is, whoever has it.
/// Locked alone or under the registry's lock.
#[derive(Debug, Default, Clone)]
struct Places {
    counts: Arc<Mutex<HashMap<String, usize>>>,
    /// Told when one is given back: the registry's `changed`.
    freed: Arc<Notify>,
}

impl Places {
    fn counts(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn of(&self, key_id: &str) -> usize {
        self.counts().get(key_id).copied().unwrap_or(0)
    }

    fn take(&self, key_id: &str) -> KeyPlace {
        *self.counts().entry(key_id.to_string()).or_default() += 1;
        KeyPlace { places: self.clone(), key_id: key_id.to_string() }
    }
}

/// A place among a named key's runs. A request has it while it waits and starts, then its run (see
/// [`Held`]). It is counted until it is dropped, so two requests at once cannot both take the last
/// place, and it can be neither lost nor counted twice.
#[derive(Debug)]
struct KeyPlace {
    places: Places,
    key_id: String,
}

impl Drop for KeyPlace {
    fn drop(&mut self) {
        let mut counts = self.places.counts();
        if let Some(n) = counts.get_mut(&self.key_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.key_id);
            }
        }
        drop(counts);
        self.places.freed.notify_waiters();
    }
}

/// What a run has from the step that registers it until its process is gone.
///
/// A run is leaving once its last event goes out, or somebody has told it to end. This is the one
/// rule for all of them. From that moment on nobody continues or ends it (again), and its slot and
/// its place are on their way: to the request it was ended for, or to whoever waits (see
/// `place_for`, `slot_for`).
#[derive(Debug, Default)]
struct Held {
    /// Its place among its key's runs: none for a run without a named key, and once the place
    /// went to `heir`'s request.
    place: Option<KeyPlace>,
    /// Takes the slot for the request the run was ended for.
    heir: Option<oneshot::Sender<Slot>>,
    leaving: bool,
    /// Recorded before clearing the parked turn and waking the actor.
    eviction: Option<(Eviction, Wait)>,
    /// Its process is there. Until then the run may still come to nothing.
    started: bool,
}

/// What a request has of a run that was ended for it. Dropped (the request is refused, fails or
/// is cancelled, has another slot), it gives everything back: the place at once, the slot when
/// the run is gone.
#[derive(Default)]
pub(crate) struct Inherited {
    slot: Option<oneshot::Receiver<Slot>>,
    place: Option<KeyPlace>,
}

/// The one owner of what a registered run has: its entries in the registry, its slot, its place
/// and what it makes over to a successor. All of it is settled when this is dropped, on whatever
/// path: the run ended, its process could not be started, the request was cancelled meanwhile,
/// or the gateway's own code failed.
struct Registered {
    state: Arc<State>,
    handle: Arc<RunHandle>,
    slot: Option<Slot>,
}

impl Registered {
    fn started(&self) {
        if let Some(run) = self.state.registry.inner().held.get_mut(&self.handle.run_id) {
            run.started = true;
        }
    }

    fn leave(&self) {
        self.state.registry.inner().leave(&self.handle);
    }

    fn eviction(&self) -> Option<End> {
        let inner = self.state.registry.inner();
        let (cause, wait) = inner.held.get(&self.handle.run_id)?.eviction?;
        Some(End::Evicted(cause, wait))
    }

    /// Nobody finds the run any more. It still has its slot and its place.
    fn unlist(&self) {
        self.leave();
        self.state.registry.remove_run(&self.handle);
    }

    /// The process is gone, or never was: gives everything back or on.
    fn settle(&mut self) {
        let Some(slot) = self.slot.take() else { return };
        self.unlist();
        self.state.registry.inner().agy.recovery.forget(&self.handle.run_id);
        self.state.registry.release(&self.handle.run_id, slot);
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.settle();
    }
}

impl Inner {
    fn is_leaving(&self, run_id: &str) -> bool {
        self.held.get(run_id).is_some_and(|run| run.leaving)
    }

    /// The key's runs that are not leaving.
    fn staying<'a>(&'a self, key_id: &'a str) -> impl Iterator<Item = &'a Arc<RunHandle>> {
        self.runs.values().filter(move |h| h.meta.key_id.as_deref() == Some(key_id) && !self.is_leaving(&h.run_id))
    }

    /// The places a key's runs take: running, waiting, being started, and leaving until the
    /// process is gone.
    fn places_of(&self, key_id: &str) -> usize {
        self.places.of(key_id)
    }

    /// Those of them that belong to runs which are there already, or only to the leaving ones.
    fn places_held(&self, key_id: &str, leaving: bool) -> usize {
        let has =
            |run: &&Held| (run.leaving || !leaving) && run.place.as_ref().is_some_and(|place| place.key_id == key_id);
        self.held.values().filter(has).count()
    }

    /// Whether a run of the key has to end for a request: the key is at its limit, or over it when
    /// the request has a place already, and no run of it is on its way out.
    fn must_end_one(&self, key_id: &str, cap: usize, has_place: bool) -> bool {
        let others = self.places_of(key_id) - usize::from(has_place);
        others >= cap && self.places_held(key_id, true) == 0
    }

    /// Takes a place among the key's runs if it has fewer than `cap`.
    fn take_place(&self, key_id: &str, cap: usize) -> Option<KeyPlace> {
        (self.places_of(key_id) < cap).then(|| self.places.take(key_id))
    }

    /// Says that the run is leaving. None when it is already, or is gone.
    fn leave(&mut self, handle: &RunHandle) -> Option<&mut Held> {
        let run = self.held.get_mut(&handle.run_id).filter(|run| !run.leaving)?;
        run.leaving = true;
        // A follow-up for it starts a fresh run.
        self.calls.retain(|_, h| h.run_id != handle.run_id);
        Some(run)
    }

    /// Makes over what a run that is leaving still has: its slot when it is gone and, with
    /// `place`, its place among its key's runs at once.
    fn make_over(&mut self, run_id: &str, place: bool) -> Inherited {
        let Some(run) = self.held.get_mut(run_id).filter(|run| run.leaving) else { return Inherited::default() };
        let place = if place { run.place.take() } else { None };
        let slot = run.heir.as_ref().is_none_or(oneshot::Sender::is_closed).then(|| {
            let (tx, rx) = oneshot::channel();
            run.heir = Some(tx);
            rx
        });
        Inherited { slot, place }
    }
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

    /// The run that waits for this call's result, when it is a run of this key. A call of
    /// another key's run names nothing here, exactly as an id that never was: whoever learns a
    /// call id (they are sent to the client, and a client may log them) can neither continue nor
    /// end a run that is not its own key's.
    pub fn waiting(&self, call_id: &str, key: Option<&Secret>) -> Option<Arc<RunHandle>> {
        self.by_call(call_id).filter(|h| h.key_matches(key))
    }

    /// [`Registry::waiting`] for all calls of a request at one moment. Looked up one by one, half of
    /// them could be gone when a copy of the request takes them meanwhile, and the run that
    /// answers the copy would be ended as one that does not match.
    pub(crate) fn waiting_all(&self, results: &[ToolOut], key: Option<&Secret>) -> Vec<Option<Arc<RunHandle>>> {
        let inner = self.inner();
        results.iter().map(|t| inner.calls.get(&t.id).filter(|h| h.key_matches(key)).cloned()).collect()
    }

    pub fn len(&self) -> usize {
        self.inner().runs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every live run, oldest first.
    pub fn snapshot(&self) -> Vec<RunInfo> {
        let runs: Vec<Arc<RunHandle>> = self.inner().runs.values().cloned().collect();
        let mut out: Vec<(Instant, RunInfo)> = runs.iter().map(|h| (h.started, h.info())).collect();
        out.sort_by_key(|(t, _)| *t);
        out.into_iter().map(|(_, i)| i).collect()
    }

    /// The live runs of a named key.
    pub fn count_for_key(&self, key_id: &str) -> usize {
        self.inner().runs.values().filter(|h| h.meta.key_id.as_deref() == Some(key_id)).count()
    }

    /// The runs of a named key that no request can end to make room: at work, or being started.
    fn at_work(&self, key_id: &str) -> usize {
        let (runs, starting): (Vec<_>, usize) = {
            let inner = self.inner();
            let starting = inner.places_of(key_id) - inner.places_held(key_id, false);
            (inner.staying(key_id).cloned().collect(), starting)
        };
        runs.iter().filter(|h| h.parked().is_none()).count() + starting
    }

    /// Whether a run is leaving and its slot comes free for whoever waits.
    fn slot_coming(&self) -> bool {
        let free = |run: &Held| run.leaving && run.heir.as_ref().is_none_or(oneshot::Sender::is_closed);
        self.inner().held.values().any(free)
    }

    fn is_leaving(&self, handle: &RunHandle) -> bool {
        self.inner().is_leaving(&handle.run_id)
    }

    /// Whether the run is leaving or has left: a session does not go on in it.
    fn is_over(&self, handle: &RunHandle) -> bool {
        self.inner().held.get(&handle.run_id).is_none_or(|run| run.leaving)
    }

    /// Ends a run that waits, if it does and is `eligible`: for a request, which gets the run's
    /// slot and, with `place`, its place, or for the operator (`place` is none). All of it is one
    /// step under both locks: a follow-up continues the run or this ends it, never both, and
    /// neither another request nor the run itself sees anything in between.
    fn end_waiting(
        &self,
        handle: &RunHandle,
        place: Option<bool>,
        eligible: impl FnOnce(&Parked) -> bool,
    ) -> Option<Inherited> {
        let cause = if place.is_some() { Eviction::Replacement } else { Eviction::Operator };
        self.end_waiting_if(handle, place, cause, eligible, |_| true)
    }

    /// The same, if it is still `needed` in the step that ends the run.
    fn end_waiting_if(
        &self,
        handle: &RunHandle,
        place: Option<bool>,
        cause: Eviction,
        eligible: impl FnOnce(&Parked) -> bool,
        needed: impl FnOnce(&Inner) -> bool,
    ) -> Option<Inherited> {
        let mut parked = handle.parked();
        let turn = parked.as_ref()?;
        if !eligible(turn) {
            return None;
        }
        let inherited = {
            let mut inner = self.inner();
            if !needed(&inner) {
                return None;
            }
            let wait = if turn.calls.is_empty() { Wait::Idle } else { Wait::Tools };
            inner.leave(handle)?.eviction = Some((cause, wait));
            handle.evicted.store(true, Ordering::SeqCst);
            place.map(|place| inner.make_over(&handle.run_id, place)).unwrap_or_default()
        };
        *parked = None;
        handle.evict.notify_one();
        Some(inherited)
    }

    /// Ends a run that no longer fits its client's requests.
    pub fn abort(&self, handle: &RunHandle) {
        self.inner().leave(handle);
        handle.abort.notify_one();
    }

    /// What a run still has, for the request that wanted to go on in it and could not: the run is
    /// leaving, whether it said so yet or not.
    fn bequeath(&self, handle: &RunHandle) -> Inherited {
        let mut inner = self.inner();
        inner.leave(handle);
        inner.make_over(&handle.run_id, true)
    }

    /// The process of a run is gone, or never was: its slot goes to the request the run was ended
    /// for, or back to all when there is none (any more), and then its place comes free.
    fn release(&self, run_id: &str, slot: Slot) {
        let heir = self.inner().held.get_mut(run_id).and_then(|run| run.heir.take());
        match heir {
            Some(heir) => slot.hand_to(heir),
            None => drop(slot),
        }
        // Only now: a request that sees no run leaving finds the slot free (see `slot_for`).
        self.inner().held.remove(run_id);
        self.changed.notify_waiters();
    }

    /// Requests that wait for room look again whether they may still start.
    pub fn recheck(&self) {
        self.changed.notify_waiters();
    }

    /// The runs whose id starts with `prefix` (at least 4 characters).
    fn named(&self, prefix: &str) -> Vec<Arc<RunHandle>> {
        if prefix.len() < 4 {
            return Vec::new();
        }
        self.inner().runs.values().filter(|h| h.run_id.starts_with(prefix)).cloned().collect()
    }

    /// Ends the run named by `prefix`; false when no single run has it.
    pub fn cancel(&self, prefix: &str) -> bool {
        match self.named(prefix).as_slice() {
            [one] => {
                self.inner().leave(one);
                one.cancel();
                true
            }
            _ => false,
        }
    }

    /// How many live runs were started by public requests.
    pub fn public_count(&self) -> usize {
        self.inner().runs.values().filter(|h| h.meta.public).count()
    }

    /// Ends every run that was started by a public request, and no other, and refuses the public
    /// requests that still wait for room. Returns how many runs.
    pub fn cancel_public(&self) -> usize {
        let runs: Vec<Arc<RunHandle>> = {
            let mut inner = self.inner();
            inner.public_cuts += 1;
            let runs: Vec<_> = inner.runs.values().filter(|h| h.meta.public).cloned().collect();
            for run in &runs {
                inner.leave(run);
            }
            runs
        };
        for run in &runs {
            run.cancel();
        }
        runs.len()
    }

    /// How many runs wait for tool results or for their session's next turn.
    pub fn parked_count(&self) -> usize {
        let runs: Vec<Arc<RunHandle>> = self.inner().runs.values().cloned().collect();
        runs.iter().filter(|h| h.parked().is_some()).count()
    }

    /// Ends waiting and idle runs: the one named by `prefix`, or all of them. Returns how many.
    pub fn evict_parked(&self, prefix: Option<&str>) -> usize {
        let runs = match prefix {
            Some(p) => self.named(p),
            None => self.inner().runs.values().cloned().collect(),
        };
        runs.iter().filter(|h| self.end_waiting(h, None, |_| true).is_some()).count()
    }

    /// Puts a run in, with the place and the slot its request has. `may` is asked in the same step.
    fn admit(
        state: &Arc<State>,
        handle: &Arc<RunHandle>,
        (place, slot): (Option<KeyPlace>, Slot),
        may: impl FnOnce(&Inner) -> Result<(), StartError>,
    ) -> Result<Registered, StartError> {
        let mut inner = state.registry.inner();
        may(&inner)?;
        inner.held.insert(handle.run_id.clone(), Held { place, ..Default::default() });
        inner.runs.insert(handle.run_id.clone(), handle.clone());
        drop(inner);
        Ok(Registered { state: state.clone(), handle: handle.clone(), slot: Some(slot) })
    }

    /// A run whose slot the test has itself.
    #[cfg(test)]
    fn insert_run(&self, handle: &Arc<RunHandle>, place: Option<KeyPlace>) {
        let mut inner = self.inner();
        let place = place.or_else(|| handle.meta.key_id.as_deref().map(|id| inner.places.take(id)));
        inner.held.insert(handle.run_id.clone(), Held { place, started: true, ..Default::default() });
        inner.runs.insert(handle.run_id.clone(), handle.clone());
    }

    /// The answer hands these calls to the client, or (without any) is complete and its process
    /// kept for the session's next turn: the run waits, and may be continued or ended from now on.
    /// Not when it was told to end meanwhile.
    fn wait_with(&self, handle: &Arc<RunHandle>, calls: &[CallMap]) {
        let mut conversation = handle.conversation();
        let mut parked = handle.parked();
        if !self.add_calls(calls, handle) {
            return;
        }
        if let Some(c) = conversation.as_mut() {
            c.idle = calls.is_empty();
        }
        *parked = Some(Parked { calls: calls.to_vec(), since: Instant::now() });
        handle.retries().park();
    }

    fn add_calls(&self, ids: &[CallMap], handle: &Arc<RunHandle>) -> bool {
        let mut inner = self.inner();
        if handle.evicted.load(Ordering::SeqCst) || inner.is_leaving(&handle.run_id) {
            return false;
        }
        for c in ids {
            inner.calls.insert(c.gateway_id.clone(), handle.clone());
        }
        true
    }

    fn remove_calls(&self, ids: &[CallMap]) {
        let mut inner = self.inner();
        for c in ids {
            inner.calls.remove(&c.gateway_id);
        }
    }

    fn remove_run(&self, handle: &Arc<RunHandle>) {
        {
            let mut inner = self.inner();
            inner.runs.remove(&handle.run_id);
            inner.calls.retain(|_, h| !Arc::ptr_eq(h, handle));
        }
        self.changed.notify_waiters();
    }

    /// Reclaim completed sessions first. Pending tools can only be evicted by their own key.
    /// Only the slot goes to the caller, which has its key's place already.
    fn evict_longest_parked(&self, key: Option<&Secret>) -> Option<Inherited> {
        self.evict_longest(|h| h.key_matches(key), true, false, |_| true)
    }

    /// The same for a named key, by its id; with `place` the run's place goes to the caller too.
    /// `needed` is asked in the step that ends the run: what the caller counted can have changed.
    fn evict_longest_parked_of(
        &self,
        key_id: &str,
        place: bool,
        needed: impl FnMut(&Inner) -> bool,
    ) -> Option<Inherited> {
        self.evict_longest(|h| h.meta.key_id.as_deref() == Some(key_id), false, place, needed)
    }

    fn evict_longest(
        &self,
        mine: impl Fn(&RunHandle) -> bool,
        global: bool,
        place: bool,
        mut needed: impl FnMut(&Inner) -> bool,
    ) -> Option<Inherited> {
        let runs: Vec<Arc<RunHandle>> = self.inner().runs.values().cloned().collect();
        let mut parked: Vec<_> = runs
            .into_iter()
            .filter_map(|h| {
                let (pending, since) = h.parked().as_ref().map(|p| (!p.calls.is_empty(), p.since))?;
                (mine(&h) || (global && !pending)).then_some((pending, since, h))
            })
            .collect();
        parked.sort_by_key(|(pending, since, _)| (*pending, *since));
        parked.into_iter().find_map(|(pending, since, handle)| {
            let same = |p: &Parked| {
                p.since == since
                    && pending != p.calls.is_empty()
                    && !(pending
                        && handle.agy_replay_too_long.load(Ordering::SeqCst)
                        && p.since.elapsed() < LONG_AGY_GRACE)
            };
            let cause = if global { Eviction::GlobalCapacity } else { Eviction::KeyCapacity };
            self.end_waiting_if(&handle, Some(place), cause, same, &mut needed)
        })
    }
}

/// The results of a follow-up, in the parked turn's order and keyed by the CLI's ids, if the
/// follow-up names only calls of the turn, each at most once, and at least one. A call it leaves
/// out is answered with [`NO_RESULT`] as an error (a client may take fewer calls of a turn than
/// the model made, as the client does beyond its own limit).
pub fn map_results(parked: &[CallMap], trailing: &[ToolOut]) -> Option<Vec<(String, ToolReply)>> {
    if trailing.is_empty() || trailing.len() > parked.len() {
        return None;
    }
    let mut by_id = HashMap::new();
    for out in trailing {
        if !parked.iter().any(|c| c.gateway_id == out.id) || by_id.insert(out.id.as_str(), out).is_some() {
            return None;
        }
    }
    let reply = |c: &CallMap| match by_id.get(c.gateway_id.as_str()) {
        Some(out) => {
            ToolReply { text: out.text.clone(), is_error: out.is_error, images: out.images.clone(), notes: out.notes }
        }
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

#[cfg(test)]
fn continuation(registry: &Registry, trailing: &[ToolOut], model: &str, key: Option<&Secret>) -> Continuation {
    continue_request(registry, trailing, model, key, None)
}

pub(crate) fn continue_request(
    registry: &Registry,
    trailing: &[ToolOut],
    model: &str,
    key: Option<&Secret>,
    receipt: Option<replay::Receipt>,
) -> Continuation {
    // Only runs of this key are looked at, before anything of a run is taken or ended.
    let handles = registry.waiting_all(trailing, key);
    let Some(handle) = handles.iter().flatten().next().cloned() else {
        // No id names a live run of this key: nothing to continue (no tool results, or the run
        // is gone because the gateway restarted or the run timed out, or the ids are those of
        // another key's run, which is left alone). See `start` for what happens.
        return Continuation::Fresh;
    };
    let same_run = handles.iter().all(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(h, &handle)));
    if !same_run {
        for h in handles.iter().flatten() {
            registry.abort(h);
        }
        return Continuation::Refuse;
    }
    let taken = {
        let mut parked = handle.parked();
        // The registry lookup may be stale: the first request could already have
        // consumed these IDs and parked its next round. Never take the new calls.
        if parked
            .as_ref()
            .is_some_and(|p| trailing.iter().any(|result| !p.calls.iter().any(|call| call.gateway_id == result.id)))
        {
            return Continuation::Refuse;
        }
        if let Some(receipt) = receipt.filter(|_| parked.is_some()) {
            // Publish the receipt before removing the original call IDs or releasing the lock.
            handle.retries().start(receipt);
        }
        parked.take()
    };
    let leaving = registry.is_leaving(&handle);
    let Some(parked) = taken.filter(|_| !leaving) else {
        if leaving || handle.evicted.load(Ordering::SeqCst) {
            // Ended just now, to make room or otherwise: the conversation goes on in a fresh run.
            return Continuation::Fresh;
        }
        // Another follow-up got there first; leave that one be.
        return Continuation::Refuse;
    };
    registry.remove_calls(&parked.calls);
    if handle.model != model {
        registry.abort(&handle);
        return Continuation::Refuse;
    }
    match map_results(&parked.calls, trailing) {
        Some(results) => Continuation::Continue(handle, results),
        None => {
            registry.abort(&handle);
            Continuation::Refuse
        }
    }
}

/// Ends the waiting run these tool results belong to, without continuing it: the request that
/// carries them goes on in a fresh run (the user wrote something new after the results). Only a
/// run of the same key. What the ended run held, if one was ended.
pub(crate) fn abandon(registry: &Registry, results: &[ToolOut], key: Option<&Secret>) -> Option<Inherited> {
    let mut ended = None;
    for result in results {
        let Some(handle) = registry.waiting(&result.id, key) else { continue };
        ended = registry
            .end_waiting(&handle, Some(true), |p| p.calls.iter().any(|call| call.gateway_id == result.id))
            .or(ended);
    }
    ended
}

/// A fresh id for a tool call, as the protocol's own service writes one: `toolu_01` and 22
/// letters and digits for the Messages API, `call_` and 24 for OpenAI's. Random either way (131
/// bits and more): a follow-up is matched to its run by these.
pub fn call_id(protocol: &str) -> Result<String, crate::secret::RandomError> {
    match protocol {
        "anthropic" => Ok(format!("toolu_01{}", random_alnum(22)?)),
        _ => Ok(format!("call_{}", random_alnum(24)?)),
    }
}

/// Hands a follow-up's results to its run and attaches `sink`. False if the run has just ended.
pub(crate) async fn resume(
    handle: &RunHandle,
    results: Vec<(String, ToolReply)>,
    words: Option<Words>,
    req: &ChatRequest,
    payer: Payer,
    sink: mpsc::Sender<Event>,
) -> bool {
    let sent = conversation::Sent::new(req);
    let allowed = Allowed::new(req);
    handle.follow_tx.send(FollowUp { results, words, sink, sent, payer, input: None, allowed }).await.is_ok()
}

/// Writes a private file (mode 600 on Unix, never overwriting an existing file).
fn write_private_at(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    Ok(())
}

/// Codex's model catalog as a run gets it (see [`codex::locked_catalog`]): what `codex debug
/// models` prints, asked with the run's own environment in its empty directory, then locked.
/// Asked anew for each run, so a catalog Codex updated is never missed. Err: why there is none,
/// with [`StartError::Cli`] when Codex could not be started at all (as its run would not be).
pub(crate) async fn codex_catalog(
    codex_path: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    work: &std::path::Path,
) -> Result<Vec<u8>, (StartError, String)> {
    ask_catalog(codex_path, env, work, None).await.map_err(|(error, why, _)| (error, why))
}

/// The catalog, asked together with a setting the run would like to give Codex (the value of a
/// `-c`). Codex ends at once over a setting it does not know, when asked for its catalog as in a
/// run (seen with codex-cli 0.179.0), so a catalog that comes with it says that the run may have
/// it: true. When Codex fails with it, the catalog is asked for again without, and the run goes
/// without the setting: false.
pub(crate) async fn codex_catalog_with(
    codex_path: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    work: &std::path::Path,
    setting: Option<&str>,
) -> Result<(Vec<u8>, bool), (StartError, String)> {
    static TOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(setting) = setting else {
        return codex_catalog(codex_path, env, work).await.map(|catalog| (catalog, false));
    };
    match ask_catalog(codex_path, env, work, Some(setting)).await {
        Ok(catalog) => Ok((catalog, true)),
        Err((_, _, true)) => {
            let catalog = codex_catalog(codex_path, env, work).await?;
            if !TOLD.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::line(format_args!(
                    "WARNING: this Codex CLI does not take `-c {setting}`, so its runs go without it: while a tool \
                     of the client's takes over 30 s, Codex asks the model again and again with the whole \
                     conversation. Seen to work with codex-cli 0.179.0; update Codex to get it"
                ));
            }
            Ok((catalog, false))
        }
        Err((error, why, false)) => Err((error, why)),
    }
}

/// What `codex debug models` prints, locked. In the error, true: Codex ran and ended with a failure.
async fn ask_catalog(
    codex_path: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    work: &std::path::Path,
    setting: Option<&str>,
) -> Result<Vec<u8>, (StartError, String, bool)> {
    let failed = |why: String| (StartError::Internal, why, false);
    let mut command = tokio::process::Command::new(codex_path);
    command
        .args(codex::CATALOG_ARGS)
        .args(setting.into_iter().flat_map(|setting| ["-c", setting]))
        .env_clear()
        .envs(env.iter().cloned())
        .current_dir(work)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = match timeout(codex::CATALOG_WAIT, command.output()).await {
        Err(_) => return Err(failed(format!("`codex debug models` took over {} s", codex::CATALOG_WAIT.as_secs()))),
        Ok(Err(e)) => return Err((StartError::Cli, format!("`codex debug models` could not be started: {e}"), false)),
        Ok(Ok(output)) => output,
    };
    if !output.status.success() {
        return Err((StartError::Internal, format!("`codex debug models` failed: {}", output.status), true));
    }
    if output.stdout.len() > codex::CATALOG_MAX {
        return Err(failed("`codex debug models` printed too much".into()));
    }
    codex::locked_catalog(&output.stdout).ok_or_else(|| failed("`codex debug models` printed no model catalog".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    AgyInputTooLong,
    AgyReplayTooLong,
    CodexInputTooLong,
    Draining,
    /// A public request, and public access was switched off.
    PublicOff,
    Busy,
    /// The key has as many runs as it may have, and none of them waits for tool results.
    KeyBusy,
    Cli,
    Internal,
}

// Preflight and launch need fences of the same length, not the same value.
fn history_nonce() -> Result<String, StartError> {
    random_hex(8).map_err(|_| StartError::Internal)
}

fn codex_fits(text: &str, app_server: bool) -> bool {
    // Exec strips an initial UTF-8 BOM on stdin. JSON-RPC strings have no such handling.
    codex::text_fits(if app_server { text } else { text.strip_prefix('\u{feff}').unwrap_or(text) })
}

/// Reserve the exact thread when it is the only way the request can fit. As for
/// AGY, a refusal here prevents a restart, not delivery of results to a live run.
pub(crate) fn reserve_codex(
    state: &Arc<State>,
    req: &ChatRequest,
    limits: &Limits,
    session: Option<[u8; 32]>,
    key: Option<&Secret>,
    meta: &RunMeta,
    cap: Option<usize>,
) -> Result<Option<conversation::Reserved>, StartError> {
    let prompt = req.prompt(&history_nonce()?).1;
    let text = if prompt.images() > 0 { codex::prompt(&prompt).0 } else { prompt.text() };
    let app_server = !req.tools.is_empty();
    if codex_fits(&text, app_server) {
        return Ok(None);
    }
    let too_long = StartError::CodexInputTooLong;
    let (id, key) = session.zip(key).ok_or(too_long)?;
    let Some(openai::Message::User(user)) = req.messages.last() else { return Err(too_long) };
    if !codex_fits(&user.clone().not_a_command().text(), app_server) {
        return Err(too_long);
    }
    let scope = Registry::scope(id, key, None, meta);
    let kept = conversation::reserve_thread(state, scope, cap).ok_or(too_long)?;
    if kept.matches(req, limits).is_err() {
        return Err(too_long);
    }
    Ok(Some(kept))
}

/// Whether a fresh run can start once a waiting run is ended for it, as far as that can be known.
/// Every request asks this before it ends one: a run must not be lost to a request that is then
/// refused. `key` is the named key's id with the most runs it may have; `public` a request that
/// came through a trusted proxy; `too_long` says that the prompt is over its CLI's limit.
pub(crate) fn can_start(
    state: &State,
    key: Option<(&str, usize)>,
    account: Option<&crate::config::ClaudeAccount>,
    (public, too_long): (bool, Option<StartError>),
) -> Result<(), StartError> {
    if state.is_draining() || *state.shutdown.borrow() {
        return Err(StartError::Draining);
    }
    if public && !state.public.is_on() {
        return Err(StartError::PublicOff);
    }
    if let Some(error) = too_long {
        return Err(error);
    }
    room_for(state, key, account)
}

/// The part of [`can_start`] that `start` asks again.
fn room_for(
    state: &State,
    key: Option<(&str, usize)>,
    account: Option<&crate::config::ClaudeAccount>,
) -> Result<(), StartError> {
    if account.is_some_and(|a| !a.dir.is_dir()) {
        return Err(StartError::Cli);
    }
    // Its limit may have been lowered below the runs that are at work.
    if key.is_some_and(|(id, cap)| state.registry.at_work(id) >= cap.max(1)) {
        return Err(StartError::KeyBusy);
    }
    // While slots are owed, that of a run that ends goes to no one.
    if state.slots.available_permits() == 0 && state.slots_owed() {
        return Err(StartError::Busy);
    }
    Ok(())
}

/// How long a request waits for room in all: for its key's place and the slot together.
const ROOM_WAIT: Duration = Duration::from_secs(15);
/// The part of it that a run ended for the request has to leave in. With less time left no run is
/// ended any more: it would be lost for a request that is refused all the same.
const TIME_TO_LEAVE: Duration = Duration::from_secs(5);

/// A request on its way to a run of its own: until when it waits, and whether it may still start.
struct Admission<'a> {
    state: &'a Arc<State>,
    until: Instant,
    /// For a public request: how often public runs had been ended when it came.
    public: Option<u64>,
    /// The operator's own test runs while the gateway is draining, too.
    operator: bool,
    /// What a test does between the count and the end of a waiting run.
    #[cfg(test)]
    in_between: Option<Box<dyn Fn() + Send + Sync + 'a>>,
}

impl Admission<'_> {
    /// What can change while a request waits, looked at after every wait and, in the step that
    /// registers the run, right before its process starts.
    fn open(&self, inner: &Inner) -> Result<(), StartError> {
        if *self.state.shutdown.borrow() || (self.state.is_draining() && !self.operator) {
            return Err(StartError::Draining);
        }
        match self.public {
            Some(cuts) if cuts != inner.public_cuts || !self.state.public.is_on() => Err(StartError::PublicOff),
            _ => Ok(()),
        }
    }

    fn may_end_a_run(&self) -> bool {
        #[cfg(test)]
        if let Some(act) = &self.in_between {
            act();
        }
        Instant::now() + TIME_TO_LEAVE <= self.until
    }
}

#[derive(Default)]
pub(crate) struct StartOptions {
    pub claude_mode: crate::keys::KeyMode,
    pub session: Option<[u8; 32]>,
    pub account: Option<crate::config::ClaudeAccount>,
    pub response_usage: bool,
    pub room_coming: Option<Inherited>,
    pub image: Option<Arc<image_work::Lease>>,
    pub agy_kept: Option<agy_session::Reserved>,
    pub codex_kept: Option<conversation::Reserved>,
    pub agy_recovery: Option<(agy_session::recovery::Claim, Option<replay::Receipt>)>,
    /// The operator's own test.
    pub operator: bool,
    /// In place of a CLI's process.
    #[cfg(test)]
    pub script: Option<leaving_tests::Script>,
}

/// A place among the runs of a named key: that of the run ended for this request, a free one,
/// that of a run that is leaving, or that of the key's longest-waiting run, which is ended for
/// it. `asked`: the key's limit when the request came; it is read anew each time. With a `place`,
/// inherited or taken before, only the limit is looked at again. `slot`: where the slot of a run
/// that is ended here goes; a request that has one already takes no other.
async fn place_for(
    admission: &Admission<'_>,
    (id, asked): (&str, usize),
    account: Option<&crate::config::ClaudeAccount>,
    mut place: Option<KeyPlace>,
    mut slot: Option<&mut Option<oneshot::Receiver<Slot>>>,
) -> Result<KeyPlace, StartError> {
    let (state, registry) = (admission.state, &admission.state.registry);
    loop {
        let changed = registry.changed.notified();
        tokio::pin!(changed);
        // Registered before the count: a run that is gone in between is not missed.
        changed.as_mut().enable();
        let (cap, coming) = {
            let inner = registry.inner();
            admission.open(&inner)?;
            let cap = state.key_runs(id, asked);
            match place.take() {
                // The limit may have been lowered: with a place of its own it still has to hold.
                Some(own) if inner.places_of(id) <= cap => return Ok(own),
                Some(own) => place = Some(own),
                None => {
                    if let Some(free) = inner.take_place(id, cap) {
                        return Ok(free);
                    }
                }
            }
            (cap, inner.places_held(id, true) > 0)
        };
        if coming {
            tokio::time::timeout_at(admission.until, changed).await.map_err(|_| StartError::KeyBusy)?;
            continue;
        }
        // The place it has is counted as a run being started; it is not in its own way.
        room_for(state, Some((id, cap + usize::from(place.is_some()))), account)?;
        if !admission.may_end_a_run() {
            return Err(StartError::KeyBusy);
        }
        // At its limit: only a run of this same key that waits for tool results may go.
        // The count above can be out of date by now, so it is made again in the step that ends one.
        let has_place = place.is_some();
        let needed = |inner: &Inner| inner.must_end_one(id, state.key_runs(id, asked), has_place);
        let Some(ended) = registry.evict_longest_parked_of(id, !has_place, needed) else {
            if needed(&registry.inner()) {
                return Err(StartError::KeyBusy);
            }
            // Room came meanwhile, or is coming.
            continue;
        };
        place = place.or(ended.place);
        if let Some(slot) = slot.as_deref_mut().filter(|slot| slot.is_none()) {
            *slot = ended.slot;
        }
    }
}

/// For a request that has its place, which counts.
fn within_limit(inner: &Inner, id: &str, cap: usize) -> Result<(), StartError> {
    if inner.places_of(id) > cap {
        return Err(StartError::KeyBusy);
    }
    Ok(())
}

/// A slot for a new run: that of the run ended for this request or a free one, whichever comes
/// first, that of a run that is leaving, or that of a waiting run, which is ended for it. The
/// process it was the slot of is gone when the slot is there, so there are never more processes
/// than slots. An inherited slot that is not used goes back to all.
async fn slot_for(
    admission: &Admission<'_>,
    key: Option<&Secret>,
    mut inherited: Option<oneshot::Receiver<Slot>>,
) -> Result<Slot, StartError> {
    let (state, registry) = (admission.state, &admission.state.registry);
    // One place in the queue for the whole wait.
    let mut queue = SlotQueue::new(state);
    loop {
        let changed = registry.changed.notified();
        tokio::pin!(changed);
        // Looked at before the slots, and given up after them (see `Registry::release`).
        changed.as_mut().enable();
        admission.open(&registry.inner())?;
        let coming = inherited.is_some() || registry.slot_coming();
        let own = async {
            match &mut inherited {
                Some(slot) => slot.await.ok(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            slot = own => match slot {
                Some(slot) => return Ok(slot),
                // It was taken back (`max-runs` was lowered): any other will do.
                None => inherited = None,
            },
            slot = queue.slot() => return slot.ok_or(StartError::Busy),
            _ = changed, if coming => {}
            _ = sleep_until(admission.until), if coming => return Err(StartError::Busy),
            // Nothing is on its way. Not while `max-runs` was lowered and slots are still to be
            // taken back: the waiting run is left alone and the request is told to try again.
            _ = std::future::ready(()), if !coming => {
                if state.slots_owed() || !admission.may_end_a_run() {
                    return Err(StartError::Busy);
                }
                inherited = registry.evict_longest_parked(key).ok_or(StartError::Busy)?.slot;
            }
        }
    }
}

/// Starts a run for `req`, attached to `sink`.
///
/// A request that ends with tool results also comes here when no live run waits for them.
/// Antigravity can go on in a verified conversation from an interrupted tool exchange. Otherwise
/// the whole conversation, earlier tool calls and results included, is flattened into the new
/// run's prompt as fenced data and the model carries on from there.
///
/// `key_cap`: the most runs the named key of `meta` may have at once, as the request came (see
/// [`State::key_runs`]). At that number the key's own longest-waiting run is ended to make room
/// (as at the gateway's own limit); a key whose runs are all busy is refused. The count and the
/// start are one step: the place is taken under the registry's lock and held until the run is
/// registered, so requests at the same moment cannot go over the cap together.
///
/// `room_coming`: a run of this key was ended just now for this request (see [`abandon`]): the
/// request has its place, and its slot when its process is gone, if no other comes free before.
///
/// Nothing that cannot be taken back is done for the request before its process has started,
/// except that a waiting run is ended when there is no other room: what is kept of its session
/// stays for the next request when this one fails.
pub(crate) async fn start(
    state: &Arc<State>,
    req: &ChatRequest,
    key: Option<Secret>,
    sink: mpsc::Sender<Event>,
    meta: RunMeta,
    key_cap: Option<usize>,
    options: StartOptions,
) -> Result<tokio::task::JoinHandle<()>, StartError> {
    Ok(tokio::spawn(launch(state, req, key, sink, meta, key_cap, options).await?.run()))
}

/// [`start`] up to the run's own task: its process has started, and nothing looks after it yet.
async fn launch(
    state: &Arc<State>,
    req: &ChatRequest,
    key: Option<Secret>,
    sink: mpsc::Sender<Event>,
    meta: RunMeta,
    key_cap: Option<usize>,
    options: StartOptions,
) -> Result<Actor, StartError> {
    #[cfg(test)]
    let script = options.script;
    let StartOptions {
        room_coming,
        image,
        response_usage,
        account,
        session,
        claude_mode,
        agy_kept,
        mut agy_recovery,
        operator,
        ..
    } = options;
    let admission = Admission {
        state,
        until: Instant::now() + ROOM_WAIT,
        public: meta.public.then(|| state.registry.inner().public_cuts),
        operator,
        #[cfg(test)]
        in_between: None,
    };
    let limits = state.limits();
    let routing = state.routing();
    let backend = Backend::of(&routing, &req.model);
    let upstream = routing.upstream_models.get(&req.model).unwrap_or(&req.model);
    let scope = session
        .zip(key.as_ref())
        .map(|(id, k)| Registry::scope(id, k, account.as_ref().map(|a| a.name.as_str()), &meta));
    let mut codex_scope = scope.filter(|_| backend == Backend::Codex && req.assistant_prefill.is_none());
    let mut inherited = room_coming.unwrap_or_default();
    // Before it waits: another request's run could take the thread's place meanwhile.
    let mut thread = options.codex_kept.or_else(|| scope.and_then(|s| conversation::reserve_thread(state, s, key_cap)));
    // Asked before (see `can_start`), but things can have changed. A run of the key may still be
    // on its way out here, so the key's limit is looked at below.
    match room_for(state, None, account.as_ref()) {
        // Slots are owed since then, but the run ended for this request may still leave it one.
        Err(StartError::Busy) if inherited.slot.is_some() => {}
        room => room?,
    }
    let named = meta.key_id.clone().zip(key_cap);
    let named = named.as_ref().map(|(id, cap)| (id.as_str(), *cap));
    let mut place = match named {
        Some(named) => {
            let own = inherited.place.take();
            Some(place_for(&admission, named, account.as_ref(), own, Some(&mut inherited.slot)).await?)
        }
        None => None,
    };
    let slot = slot_for(&admission, key.as_ref(), inherited.slot.take()).await?;
    if let Some(named) = named {
        // The key's limit may have been lowered while the request waited for the slot.
        place = Some(place_for(&admission, named, account.as_ref(), place, None).await?);
    }
    admission.open(&state.registry.inner())?;
    let mut restart = thread.as_ref().and_then(|t| {
        if backend == Backend::Codex {
            t.matches(req, &limits).err()
        } else {
            Some(Restart::Model)
        }
    });
    let mut resumes = thread.is_some() && restart.is_none();
    let run_id = random_hex(16).map_err(|_| StartError::Internal)?;
    let safety = if backend == Backend::Claude {
        // Public correlation id, deliberately separate from the internal MCP run id.
        safety::SafetyStops::new(format!("r_{}", random_hex(16).map_err(|_| StartError::Internal)?))
    } else {
        safety::SafetyStops::default()
    };
    let secret = Secret::random(32).map_err(|_| StartError::Internal)?;
    let nonce = match agy_recovery.as_ref().and_then(|(claim, _)| claim.nonce()) {
        Some(nonce) => nonce.to_owned(),
        None => history_nonce()?,
    };
    let (mut system, prompt) = req.prompt(&nonce);
    let mut notes = req.notes();
    // Only where there are tools to run on the client's machine (see `openai::CLIENT_NOTE`).
    if limits.client_note && !req.tools.is_empty() {
        notes.push(openai::CLIENT_NOTE.to_string());
    }
    // An AGY process has the tools beside a named one too, for when a later round may use them:
    // the gateway refuses them until then (see `Actor::on_model_call`).
    let tools: Vec<ToolDef> =
        if backend == Backend::Agy { req.all_tools().cloned().collect() } else { req.tools.clone() };
    let mut long_results = (backend == Backend::Agy && (!tools.is_empty() || prompt.images() > 0))
        .then(|| agy::LongResults::new(&tools, limits.max_body));
    if let Some(long) = &long_results {
        long.add_pictures(prompt.image_list());
    }
    let asked = req.choice != openai::Choice::Auto;
    let json = req.format.is_some();
    let told = asked || json || limits.client_note;
    notes.extend(long_results.iter().filter(|_| told).map(|long| long.note(!tools.is_empty(), asked, json)));
    for note in notes {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(&note);
    }
    let effort = req.effort.as_deref();

    let dir = RunDir::create(&run_id).map_err(|_| StartError::Internal)?;
    let private = dir.restrict().await;
    if !private {
        if resumes {
            restart = Some(Restart::SavedUnavailable);
        }
        resumes = false;
        codex_scope = None;
    }
    let mut interactive = false;
    // Always in a private file: the system prompt is request content and must not show on the
    // CLI's command line, where other users of the machine could read it.
    let system_file = if system.is_empty() {
        None
    } else {
        Some(dir.write_private("system-prompt.txt", system.as_bytes()).map_err(|_| StartError::Internal)?)
    };
    let mut codex_work = None;
    let agy_scope = scope.filter(|_| backend == Backend::Agy && private && req.assistant_prefill.is_none());
    let agy_kept = agy_kept.or_else(|| scope.and_then(|s| agy_session::claim(state, s)));
    let mut agy_restart = None;
    let mut agy_replay_too_long = false;
    let mut agy_id = None;
    let mut agy_recovered = false;
    let mut agy_retry = None;
    let mut agy_args = Vec::new();
    let mut codex_reader = (backend == Backend::Codex).then(codex::Translator::default);
    // The process gets more than its first message on standard input.
    let mut takes_lines = false;
    let mut agy_reader = (backend == Backend::Agy).then(agy::Translator::default);
    let (mut command, input, dir, private_codex_home) = match (backend, &state.config.codex, &state.config.agy) {
        (Backend::Codex, Some(codex_path), _) => {
            // Codex takes images as files: each goes into the run's private directory, and only
            // its path, which says nothing of the request, is an argument.
            let saved = thread.as_ref().filter(|_| resumes).and_then(conversation::Reserved::thread);
            let has_tools = !req.tools.is_empty();
            let private_home = if let Some(s) = saved {
                codex_work = Some(s.dir.work.clone());
                Some(s.dir.cfg.join("codex"))
            } else if image.is_some() || codex_scope.is_some() || (private && has_tools) {
                let path = dir.cfg.join("codex");
                codex::prepare_private_home(&path, &state.codex_env).ok().map(|()| path)
            } else {
                None
            };
            if private_home.is_none() {
                codex_scope = None;
            }
            // Without a private home the app-server would read the user's own configuration.
            takes_lines = private_home.is_some() && has_tools;
            let (text, images) = if saved.is_some() {
                let Some(openai::Message::User(user)) = req.messages.last() else { return Err(StartError::Internal) };
                (user.clone().not_a_command().text(), Vec::new())
            } else if prompt.images() > 0 {
                codex::prompt(&prompt)
            } else {
                (prompt.text(), Vec::new())
            };
            // Check again: a saved thread can expire while waiting for a slot.
            if !codex_fits(&text, takes_lines) {
                return Err(StartError::CodexInputTooLong);
            }
            let (dir, files) = if images.is_empty() {
                (dir, Vec::new())
            } else {
                let lease = image.clone();
                image_work::blocking(move || {
                    let _lease = lease;
                    let mut files = Vec::with_capacity(images.len());
                    for (n, image) in images.iter().enumerate() {
                        let bytes = image.bytes().ok_or(StartError::Internal)?;
                        let name = format!("image-{}.{}", n + 1, image.extension());
                        files.push(dir.write_private(&name, &bytes).map_err(|_| StartError::Internal)?);
                    }
                    Ok::<_, StartError>((dir, files))
                })
                .await
                .map_err(|refusal| {
                    if refusal == openai::Refusal::Busy {
                        StartError::Busy
                    } else {
                        StartError::Internal
                    }
                })??
            };
            // The tool's own limit from the gateway's limit as it is now, as for Claude below.
            let mut endpoint = has_tools.then(|| codex::Endpoint {
                port: state.mcp_port,
                run_id: &run_id,
                tool_timeout: cli::mcp_tool_timeout(limits.followup_timeout),
                late_yield: false,
            });
            // No run without the locked catalog: Codex's own gives a model tools no switch takes away.
            // A run with tools asks with the setting that keeps the model from being asked again
            // while a tool runs, and has it when Codex took it.
            let late = endpoint.map(|endpoint| codex::exec_yield(endpoint.tool_timeout));
            let (catalog, took) = codex_catalog_with(codex_path, &state.codex_env, &dir.work, late.as_deref())
                .await
                .map_err(|(error, why)| {
                    log::line(format_args!("codex: no model catalog ({why}); the run was refused"));
                    error
                })?;
            if let Some(endpoint) = &mut endpoint {
                endpoint.late_yield = took;
            }
            let catalog = dir.write_private("models.json", &catalog).map_err(|_| StartError::Internal)?;
            let session = codex::Session {
                work: codex_work.as_ref().unwrap_or(&dir.work),
                private_home: private_home.as_deref(),
                app_server: takes_lines,
                tier: routing.codex_tiers.get(&req.model).copied(),
            };
            let work = session.work;
            let mut args =
                codex::arguments(session, upstream, effort, &catalog, system_file.as_deref(), endpoint, &files)
                    .ok_or(StartError::Internal)?;
            if codex_scope.is_some() {
                codex::session_args(&mut args, saved.map(|s| s.thread.as_str())).ok_or(StartError::Internal)?;
            }
            let text = if takes_lines {
                let going_on = saved.map(|s| s.thread.as_str());
                let (lines, reader) = codex::app_server(upstream, work, &text, &files, going_on);
                codex_reader = Some(reader);
                lines
            } else {
                text
            };
            let mut command = tokio::process::Command::new(codex_path);
            command.args(args).env_clear().envs(state.codex_env.iter().cloned());
            if let Some(home) = &private_home {
                command.env("CODEX_HOME", home);
            }
            if endpoint.is_some() {
                // In the environment of this one process, never on its command line.
                command.env(codex::SECRET_ENV, secret.expose());
            }
            (command, text, dir, private_home)
        }
        (Backend::Agy, _, Some(agy_path)) => {
            let has_tools = !req.tools.is_empty() || long_results.is_some();
            let agents_dir = dir.work.join(".agents").join("agents");
            std::fs::create_dir_all(&agents_dir).map_err(|_| StartError::Internal)?;
            write_private_at(&agents_dir.join("gateway.md"), agy::agent_markdown(&system).as_bytes())
                .map_err(|_| StartError::Internal)?;
            if has_tools {
                let tool_names: Vec<std::borrow::Cow<'_, str>> =
                    tools.iter().map(|t| openai::cli_tool_name(&t.name)).collect();
                let mut refs: Vec<&str> = tool_names.iter().map(AsRef::as_ref).collect();
                if let Some(long) = &long_results {
                    if !tools.is_empty() {
                        refs.push(&long.tool);
                    }
                    refs.push(&long.view);
                }
                let mcp_json = agy::mcp_config_json(
                    state.mcp_port,
                    &run_id,
                    &secret,
                    cli::mcp_tool_timeout(limits.followup_timeout),
                    &refs,
                );
                write_private_at(&dir.work.join(".agents").join("mcp_config.json"), mcp_json.as_bytes())
                    .map_err(|_| StartError::Internal)?;
            }
            let settings_path = dir
                .write_private("agy-settings.json", agy::settings_json(has_tools).as_bytes())
                .map_err(|_| StartError::Internal)?;
            let args = agy::arguments(upstream, effort, &settings_path);
            agy_args.clone_from(&args);
            let mut command = tokio::process::Command::new(agy_path);
            command.args(&args).env_clear().envs(state.agy_env.iter().cloned());
            // A short continuation can fit even when replaying the history cannot.
            let viewer = long_results.as_ref().map_or(agy::VIEWER, |long| &long.view);
            let mut input = agy::user_message_line(&prompt.marked_text(viewer));
            agy_replay_too_long = input.is_none();
            let recovery = agy_recovery.as_mut().filter(|_| private);
            let usable = match recovery {
                Some((claim, _)) => claim.usable().await.and_then(|(id, total, report)| {
                    let (line, long) = claim.take_input(&prompt)?;
                    Some((id, total, report, line, long))
                }),
                None => None,
            };
            if let Some((id, total, report, line, long)) = usable {
                long_results = Some(long);
                command.arg("--conversation").arg(&id);
                agy_reader = Some(agy::Translator::resumed(total));
                let history = conversation::Conversation::new(session, req, &limits, backend);
                agy_retry = Some(agy_session::Retry { args, input, history, report });
                agy_id = Some(id);
                agy_recovered = true;
                input = Some(line);
            } else if let (Some(_), Some(openai::Message::User(user))) = (agy_scope, req.messages.last()) {
                let next = agy::user_message_line(&user.clone().not_a_command().marked_text(viewer))
                    .ok_or(StartError::AgyInputTooLong)?;
                // One reserved earlier is looked at again: making room can take a while.
                if let Some(kept) = &agy_kept {
                    match kept.usable(req, &limits).await {
                        Ok((id, total, report)) => {
                            command.arg("--conversation").arg(&id);
                            if let Some(long) = &long_results {
                                long.restore(&req.messages);
                            }
                            agy_reader = Some(agy::Translator::resumed(total));
                            agy_retry = Some(agy_session::Retry { args, input, report, history: None });
                            agy_id = Some(id);
                            input = Some(next);
                        }
                        Err(why) => agy_restart = Some(why),
                    }
                }
            }
            (command, input.ok_or(StartError::AgyReplayTooLong)?, dir, None)
        }
        _ => {
            // Images need the CLI's stream-json input, and so does a run that can be told more: a
            // session's next turn, or what the user writes while it waits for tools. Any other
            // text goes as plain text.
            let needs_lines = prompt.images() > 0 || session.is_some();
            interactive = claude_mode.resolve(limits.claude_mode) == crate::config::ClaudeMode::Cli
                && !needs_lines
                && terminal::eligible(&prompt.text());
            takes_lines = !interactive && (session.is_some() || !req.tools.is_empty());
            let stream_json = needs_lines || takes_lines;
            let input = if stream_json { prompt.stream_json_line() } else { prompt.text() };
            if interactive && !private {
                return Err(StartError::Internal);
            }
            let mcp_config = if req.tools.is_empty() {
                None
            } else {
                let config = cli::mcp_config_json(state.mcp_port, &run_id, &secret);
                Some(dir.write_private("mcp.json", config.as_bytes()).map_err(|_| StartError::Internal)?)
            };
            let system_arg = system_file.as_deref().map(SystemArg::File).unwrap_or(SystemArg::None);
            #[cfg(test)]
            let real = script.is_none();
            #[cfg(not(test))]
            let real = true;
            let shown = real && state.thinking_display.taken(&state.config.claude, &state.child_env).await;
            let mut command = tokio::process::Command::new(&state.config.claude);
            command
                .args(if interactive {
                    cli::common_arguments(upstream, effort, system_arg, mcp_config.as_deref(), shown)
                } else {
                    cli::arguments(upstream, effort, system_arg, mcp_config.as_deref(), stream_json, shown)
                })
                .env_clear()
                .envs(state.child_env.iter().cloned());
            if let Some(account) = &account {
                if !account.dir.is_dir() {
                    return Err(StartError::Cli);
                }
                command
                    .env_remove("ANTHROPIC_API_KEY")
                    .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                    .env("CLAUDE_CONFIG_DIR", &account.dir)
                    .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", &account.dir);
            }
            // Every turn gets the gateway's budget, so thinking never cuts an answer short. A small
            // client limit is enforced on the answer's visible text instead (about four characters
            // a token); a large one is "as much as you need" and not enforced.
            command.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", limits.output_tokens.to_string());
            if session.is_some() {
                // The client owns this history. Surface a full context to it so
                // its summary, not a private CLI summary, starts the next run.
                command.env("DISABLE_AUTO_COMPACT", "1");
            }
            // Thinking follows the request (`--thinking request`); see `cli::thinking_tokens`.
            if let Some(tokens) = cli::thinking_tokens(limits.thinking, req.thinking) {
                command.env(cli::THINKING_ENV, tokens.to_string());
            }
            // From the limit as it is now, not as it was when the gateway started: a run parks for
            // the `--followup-timeout` in force, and its CLI must not give up on the call before
            // that.
            let tool_timeout = cli::mcp_tool_timeout(limits.followup_timeout).as_millis().to_string();
            command.env("MCP_TOOL_TIMEOUT", &tool_timeout);
            // The CLI also drops a call to an HTTP server after five silent minutes, and the model
            // then never sees the client's result.
            command.env("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", &tool_timeout);
            // An interactive CLI moves a call to the background after two minutes: the model then
            // goes on without the result.
            command.env("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0");
            // For results with an image, which `mcp::MAX_RESULT_CHARS` does not cover.
            command.env("MAX_MCP_OUTPUT_TOKENS", cli::MCP_OUTPUT_TOKENS);
            (command, input, dir, None)
        }
    };
    configure_process(&mut command, codex_work.as_ref().unwrap_or(&dir.work));

    let (mcp_tx, mcp_rx) = mpsc::channel(16);
    let (terminal_tools, tool_ready) = if interactive && !req.tools.is_empty() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (follow_tx, follow_rx) = mpsc::channel(1);
    let history = agy_recovery
        .as_ref()
        .filter(|_| agy_recovered)
        .and_then(|(claim, _)| claim.conversation(req))
        .or_else(|| conversation::Conversation::new(session, req, &limits, backend));
    let handle = Arc::new(RunHandle {
        effort_used: crate::effort::used(req).to_owned(),
        conversation: Mutex::new(history),
        account: account.map(|a| a.name),
        run_id,
        pass: Pass::first(secret),
        known_model: crate::config::valid_model_name(&req.model) && routing.models.contains(&req.model),
        model: req.model.clone(),
        key,
        tools,
        mcp_tx,
        terminal_tools,
        long_results,
        mcp_body_limit: limits.max_body + 64 * 1024,
        follow_tx,
        parked: Mutex::new(None),
        agy_replay_too_long: AtomicBool::new(agy_replay_too_long),
        retries: Mutex::default(),
        // Claude: once the CLI says which model it runs.
        takes_words: AtomicBool::new(backend == Backend::Agy || (backend == Backend::Codex && takes_lines)),
        abort: Notify::new(),
        evict: Notify::new(),
        evicted: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        meta,
        started: Instant::now(),
    });
    let seat = Registry::admit(state, &handle, (place, slot), |inner| {
        admission.open(inner)?;
        // The key's limit may have been lowered since the request had its place.
        match named {
            Some((id, cap)) => within_limit(inner, id, state.key_runs(id, cap)),
            None => Ok(()),
        }
    })?;

    let max_line = if image.is_some() { image_work::MAX_CLI_LINE } else { max_text_line(&limits) };
    let mut writer = None;
    #[cfg(test)]
    let scripted = script.map(|script| {
        writer = script.input.clone();
        Process::Scripted(script)
    });
    #[cfg(not(test))]
    let scripted = None;
    let process = if let Some(process) = scripted {
        process
    } else if interactive {
        match terminal::Session::spawn(command.as_std(), input, &dir, &handle.run_id, max_line, tool_ready) {
            Ok(session) => Process::Terminal(Box::new(session)),
            Err(_) => {
                drop(seat);
                dir.remove().await;
                return Err(StartError::Cli);
            }
        }
    } else {
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                drop(seat);
                dir.remove().await;
                return Err(StartError::Cli);
            }
        };
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            seat.unlist();
            let _ = child.start_kill();
            let _ = child.wait().await;
            drop(seat);
            dir.remove().await;
            return Err(StartError::Internal);
        };
        // Written from its own task, so a long prompt cannot block reading the answer.
        let stdin_lease = image.clone();
        let (tx, mut rx) = mpsc::channel::<String>(1);
        if takes_lines {
            writer = Some(tx)
        } else {
            drop(tx)
        }
        tokio::spawn(async move {
            let _lease = stdin_lease;
            if stdin.write_all(input.as_bytes()).await.is_err() {
                return;
            }
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
        });

        Process::Pipe {
            pid: child.id(),
            child: Box::new(child),
            lines: LineReader::new(BufReader::new(stdout), max_line),
        }
    };
    // The process is there: what was kept for the session's next turn is used, or out of date.
    let mut agy_exchange = None;
    let mut agy_previous = None;
    if let Some((claim, receipt)) = agy_recovery.filter(|_| agy_recovered) {
        let fingerprint = receipt.as_ref().map(|r| r.fingerprint);
        if let Some(receipt) = receipt {
            handle.retries().start(receipt);
        }
        if let Some((exchange, owned)) = claim.spent(&handle.run_id, fingerprint) {
            agy_exchange = Some(exchange);
            agy_previous = Some(owned);
            log::line(format_args!("Antigravity recovery: resumed the interrupted tool exchange"));
        }
    }
    seat.started();
    if let Some(kept) = agy_kept {
        if agy_id.is_none() && agy_restart.is_none() {
            // A different backend, a prefill or no new user message bypasses resume.
            agy_restart = Some(if backend != Backend::Agy {
                Restart::Model
            } else if agy_scope.is_none() {
                Restart::Options
            } else {
                Restart::NoUserMessage
            });
        }
        kept.spent(agy_id.as_deref(), agy_restart);
    }
    if let Some(scope) = scope {
        state.registry.retire_agy(scope);
    }
    // A failed admission or length check returns the reservation: only count a
    // replacement once the new process has started and consumed the old thread.
    let saved = thread.take().and_then(conversation::Reserved::spent);
    if let (Some(why), Some(old)) = (restart, &saved) {
        why.log(&state.registry, &old.report);
    }
    let saved = saved.filter(|_| resumes);
    if let Some((id, cap)) = named {
        state.registry.trim_saved(id, state.key_runs(id, cap));
    }
    state.stats.run_started(handle.diagnostic_model());
    let visible_limit = visible_limit(req.max_tokens, &limits);
    let cli_names: HashMap<String, String> =
        handle.tools.iter().map(|t| (openai::cli_tool_name(&t.name).into_owned(), t.name.clone())).collect();
    let actor = Actor {
        writer,
        sent: conversation::Sent::new(req),
        payer: Payer::new(state, &handle.meta, &req.model),
        state: state.clone(),
        limits: (*limits).clone(),
        handle: handle.clone(),
        process,
        dir: Some(dir),
        seat,
        mcp_rx,
        follow_rx,
        shutdown: state.shutdown.clone(),
        sink: Some(sink),
        streamed: false,
        turn: Turn::default(),
        tool_names: cli_names,
        stop: StopFilter::new(req.stop.clone()),
        cut_at_length: visible_limit.is_some(),
        one_call: !req.parallel_calls,
        only: Allowed::new(req).only,
        json,
        step_over: false,
        spaced: false,
        step_text: String::new(),
        expected: HashMap::new(),
        asked: HashMap::new(),
        held: HashMap::new(),
        waiting: HashMap::new(),
        parked_until: None,
        rounds: 0,
        usage: Usage::default(),
        refused: false,
        safety,
        no_answer: None,
        codex: codex_reader,
        uptake: None,
        unread: None,
        agy: agy_reader,
        agy_args,
        agy_id,
        agy_scope,
        agy_retry,
        agy_exchange,
        agy_previous,
        agy_recoverable: backend == Backend::Agy && private,
        private_codex_home,
        codex_usage: saved.as_ref().map(|s| codex_rollout::Progress::resumed(s.offset, s.total)).unwrap_or_default(),
        codex_scope,
        saved,
        codex_total: None,
        pending_done: None,
        response_usage,
        image_work: image,
        gathered: Vec::new(),
        gather_until: None,
        unsent: String::new(),
        images: Vec::new(),
        deadline: Instant::now() + limits.run_timeout,
        visible_limit,
        visible_left: visible_limit,
        announced: false,
        waits_with: None,
        emit_end: None,
        turn_start: None,
        turn_chars: 0,
        open_thinking: None,
    };
    Ok(actor)
}

fn max_text_line(limits: &Limits) -> usize {
    limits.max_body.saturating_mul(2).max(16 << 20) + (1 << 20)
}

fn configure_process(command: &mut tokio::process::Command, work: &std::path::Path) {
    command.current_dir(work).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    // Its own process group, so that the whole tree can be ended (see `finish`).
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Eviction {
    GlobalCapacity,
    KeyCapacity,
    Replacement,
    Operator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Idle,
    Tools,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Finished,
    CliFailed,
    AgyThrottled,
    CliGone,
    ClientGone,
    FollowUpTimeout(Wait),
    RunTimeout,
    Refused,
    Evicted(Eviction, Wait),
    Limit,
    /// A stop sequence or the token limit was reached; the answer is complete.
    Cut,
    Shutdown,
    Internal,
    /// The streaming client stopped reading for too long.
    Stalled,
    /// The CLI wrote a line longer than the gateway reads.
    LineTooLong,
    /// The operator ended it.
    Cancelled,
}

impl End {
    fn is_failure(self) -> bool {
        matches!(
            self,
            End::CliFailed
                | End::AgyThrottled
                | End::CliGone
                | End::FollowUpTimeout(Wait::Tools)
                | End::RunTimeout
                | End::Limit
                | End::Internal
                | End::Stalled
                | End::LineTooLong
        )
    }

    fn describe(self) -> &'static str {
        match self {
            End::Finished => "finished",
            End::CliFailed | End::AgyThrottled => "the CLI reported an error",
            End::CliGone => "the CLI exited without an answer",
            End::ClientGone => "the client went away",
            End::FollowUpTimeout(Wait::Idle) => "the idle session timed out",
            End::FollowUpTimeout(Wait::Tools) => "no tool results in time",
            End::RunTimeout => "the run took too long",
            End::Refused => "a follow-up did not match",
            End::Evicted(Eviction::GlobalCapacity, Wait::Idle) => "it was idle and a new request needed its slot",
            End::Evicted(Eviction::GlobalCapacity, Wait::Tools) => {
                "it waited for tool results and a new request needed its slot"
            }
            End::Evicted(Eviction::KeyCapacity, Wait::Idle) => {
                "it was idle at the key's run limit and a new request needed its slot"
            }
            End::Evicted(Eviction::KeyCapacity, Wait::Tools) => {
                "it waited for tool results at the key's run limit and a new request needed its slot"
            }
            End::Evicted(Eviction::Replacement, Wait::Idle) => "a new request replaced the idle session",
            End::Evicted(Eviction::Replacement, Wait::Tools) => {
                "a new request replaced the run waiting for tool results"
            }
            End::Evicted(Eviction::Operator, Wait::Idle) => "the operator evicted the idle session",
            End::Evicted(Eviction::Operator, Wait::Tools) => "the operator evicted the run waiting for tool results",
            End::Limit => "a tool limit was exceeded",
            End::Cut => "the answer reached a stop sequence or its token limit",
            End::Shutdown => "the gateway is shutting down",
            End::Internal => "internal failure",
            End::Stalled => "the client stopped reading",
            End::LineTooLong => "the CLI wrote a line longer than the gateway reads",
            End::Cancelled => "cancelled by the operator",
        }
    }
}

/// How many characters of visible text a token of a client's `max_tokens` allows.
pub const CHARS_PER_TOKEN: usize = 4;

/// One line of the CLI's output, read with a bound on its length.
enum Line {
    Text(String),
    TooLong,
    End,
}

/// Reads the CLI's output line by line, never holding more than `max` bytes of one line (a
/// plain `lines()` would grow without end on a line with no newline). Cancel-safe: what was
/// read stays in the buffer.
struct LineReader<R = BufReader<ChildStdout>> {
    inner: R,
    buf: Vec<u8>,
    max: usize,
}

impl<R: tokio::io::AsyncBufRead + Unpin> LineReader<R> {
    fn new(inner: R, max: usize) -> Self {
        LineReader { inner, buf: Vec::new(), max }
    }

    async fn next_line(&mut self) -> Line {
        loop {
            let available = match self.inner.fill_buf().await {
                Ok(b) => b,
                Err(_) => return Line::End,
            };
            if available.is_empty() {
                if self.buf.is_empty() {
                    return Line::End;
                }
                let rest = std::mem::take(&mut self.buf);
                return Line::Text(String::from_utf8_lossy(&rest).into_owned());
            }
            let (take, done) = match available.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (available.len(), false),
            };
            if self.buf.len() + take > self.max {
                self.buf.clear();
                return Line::TooLong;
            }
            self.buf.extend_from_slice(&available[..take]);
            self.inner.consume(take);
            if done {
                let mut line = std::mem::take(&mut self.buf);
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Line::Text(String::from_utf8_lossy(&line).into_owned());
            }
        }
    }
}

/// Most `tools/call` requests held at once: twice the calls a turn may have, and at least this.
const HELD_MIN: usize = 32;

/// The `tools/call` requests one run may hold open at once, with this many calls allowed a turn.
pub fn held_calls(max_calls: usize) -> usize {
    max_calls.saturating_mul(2).max(HELD_MIN)
}

enum Process {
    Pipe {
        child: Box<Child>,
        pid: Option<u32>,
        lines: LineReader,
    },
    Terminal(Box<terminal::Session>),
    #[cfg(test)]
    Scripted(leaving_tests::Script),
}

impl Process {
    async fn next_line(&mut self) -> Line {
        match self {
            Self::Pipe { lines, .. } => lines.next_line().await,
            Self::Terminal(session) => session.next_line().await,
            #[cfg(test)]
            Self::Scripted(script) => script.next_line().await,
        }
    }
}

struct Actor {
    /// Further lines for the process's standard input, which is open while this is here.
    writer: Option<mpsc::Sender<String>>,
    uptake: Option<Uptake>,
    /// Claude: a line with the user's words that the CLI has, and the model not yet.
    unread: Option<String>,
    sent: conversation::Sent,
    payer: Payer,
    state: Arc<State>,
    limits: Limits,
    handle: Arc<RunHandle>,
    process: Process,
    dir: Option<RunDir>,
    /// After `process`, so that it is dropped after it.
    seat: Registered,
    saved: Option<conversation::Saved>,
    codex_scope: Option<[u8; 32]>,
    codex_total: Option<Usage>,
    pending_done: Option<Usage>,
    mcp_rx: mpsc::Receiver<McpCall>,
    follow_rx: mpsc::Receiver<FollowUp>,
    shutdown: watch::Receiver<bool>,
    /// The attached response; none while parked.
    sink: Option<mpsc::Sender<Event>>,
    /// Whether text went to the attached response (else the final `result` text is sent).
    streamed: bool,
    turn: Turn,
    /// The tools' names toward the CLI, with the client's own names.
    tool_names: HashMap<String, String>,
    stop: StopFilter,
    /// The request set a token limit: a turn that reaches it ends the answer.
    cut_at_length: bool,
    /// The visible text the request's token limit allows, in characters, and what is left of it
    /// for the attached response.
    visible_limit: Option<usize>,
    visible_left: Option<usize>,
    /// The attached response heard of the current turn's start.
    announced: bool,
    deadline: Instant,
    /// The event that is sent next is not the run's last: it waits from then on, for the results
    /// of these calls or (none) for the session's next turn.
    waits_with: Option<Vec<CallMap>>,
    /// Why a send to the response gave up, when it did not simply go away.
    emit_end: Option<End>,
    /// The usage the service gave at the start of the model turn that is going on; none between
    /// turns. A turn's whole usage comes only at its end, so when the gateway ends an answer in
    /// the middle of a turn (a stop sequence, the text limit) this is what is known of it.
    turn_start: Option<Usage>,
    /// The characters of text the turn that is going on has given the response.
    turn_chars: usize,
    /// Index of the thinking content block currently streaming, if any.
    open_thinking: Option<u64>,
    /// The client takes one tool call per turn.
    one_call: bool,
    /// The only tool the model may call for the attached response.
    only: Option<String>,
    /// The client asked for a JSON answer.
    json: bool,
    /// AGY: the model step that gave the last text is over, and that text ended with whitespace.
    step_over: bool,
    spaced: bool,
    /// AGY, a JSON answer: the text of the current step, held back while the model may read parts
    /// of a long result. What it says before a read is not part of the answer.
    step_text: String,
    /// The calls of the parked (or just resumed) turn: CLI id to tool name.
    expected: HashMap<String, String>,
    /// AGY: the arguments of these calls (the beginning of long ones). A new process gets them with
    /// the results, which may not say what they answer.
    asked: HashMap<String, String>,
    /// `tools/call` requests waiting for their result, by CLI id.
    held: HashMap<String, oneshot::Sender<ToolReply>>,
    /// Results that came before their `tools/call`, by CLI id.
    waiting: HashMap<String, ToolReply>,
    /// Keep the kind of wait even if a follow-up has already claimed the parked turn.
    parked_until: Option<(Instant, Wait)>,
    rounds: u32,
    /// Tokens of the model turns since the current response was attached.
    usage: Usage,
    /// The last model turn ended with `refusal`.
    refused: bool,
    safety: safety::SafetyStops,
    /// Why the service gave the CLI no answer, when the CLI said so.
    no_answer: Option<stream::Refused>,
    /// A run of the Codex CLI: the reader of its output.
    codex: Option<codex::Translator>,
    /// A run of the Antigravity CLI (`agy`): the reader of its output.
    agy: Option<agy::Translator>,
    /// Its arguments for a new conversation.
    agy_args: Vec<std::ffi::OsString>,
    agy_id: Option<String>,
    agy_scope: Option<[u8; 32]>,
    agy_retry: Option<agy_session::Retry>,
    agy_exchange: Option<agy_session::recovery::Exchange>,
    agy_previous: Option<agy_session::Owned>,
    agy_recoverable: bool,
    private_codex_home: Option<std::path::PathBuf>,
    codex_usage: codex_rollout::Progress,
    response_usage: bool,
    /// Covers generated data and any blocking work even if the response goes away.
    image_work: Option<Arc<image_work::Lease>>,
    /// Codex: the model's calls that came as `tools/call` requests and are not yet handed to
    /// the client, and when they will be (see [`GATHER`]).
    gathered: Vec<ToolUse>,
    gather_until: Option<Instant>,
    /// Codex: a message that came while no response was attached (the turn was parked); it
    /// opens the next response.
    unsent: String,
    /// Codex: the images the model generated, read when its turn completed.
    images: Vec<Image>,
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

/// What the future gives, or none when it panics.
async fn caught<T>(future: impl std::future::Future<Output = T>) -> Option<T> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|context| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(context))) {
        Ok(poll) => poll.map(Some),
        Err(_) => std::task::Poll::Ready(None),
    })
    .await
}

impl Actor {
    async fn run(mut self) {
        let end = match caught(self.drive()).await {
            Some(end) => end,
            None => {
                // The gateway's own code failed: this run ends as every other, its process first.
                self.pending_done = None;
                self.seat.leave();
                if let Some(sink) = &self.sink {
                    let _ = sink.try_send(Event::Error(INTERNAL.into()));
                }
                End::Internal
            }
        };
        self.finish(end).await;
    }

    async fn drive(&mut self) -> End {
        loop {
            let parked_until = self.parked_until;
            tokio::select! {
                line = self.process.next_line() => match line {
                    Line::Text(line) => {
                        if let Some(end) = self.on_line(&line).await {
                            return end;
                        }
                    }
                    Line::TooLong => {
                        self.emit(Event::Error(INTERNAL.into())).await;
                        return End::LineTooLong;
                    }
                    Line::End => {
                        if self.image_work.is_some() {
                            self.emit_image_report().await;
                        }
                        if let Some(end) = self.out_of_reads().await {
                            return end;
                        }
                        return End::CliGone;
                    }
                },
                Some(call) = self.mcp_rx.recv() => {
                    if let Some(end) = self.on_mcp(call).await {return end}
                },
                Some(mut follow) = self.follow_rx.recv(), if parked_until.is_some() => {
                    if let Some((input,accepted)) = follow.input.take() {
                        let taken = self.writer.as_ref().map(|writer| writer.try_send(input).is_ok());
                        if taken != Some(true) {
                            // The request starts a run of its own, with what this one has.
                            let _ = accepted.send(Err(self.state.registry.bequeath(&self.handle)));
                            return if taken.is_none() { End::Internal } else { End::CliGone };
                        }
                        let _ = accepted.send(Ok(()));
                        self.deadline = Instant::now() + self.limits.run_timeout;
                        self.rounds = 0;
                        self.refused = false;
                        self.no_answer = None;
                        self.expected.clear();
                        self.waiting.clear();
                    }
                    let (results, words) = (std::mem::take(&mut follow.results), follow.words.take());
                    self.on_follow(follow);
                    for stop in std::mem::take(&mut self.safety.deferred).into_values() {
                        if !self.emit_safety(stop).await {
                            return End::ClientGone;
                        }
                    }
                    if let Some(end) = self.hand_over(results, words).await {
                        return end;
                    }
                    if let Some(end) = self.after_follow().await {
                        return end;
                    }
                }
                // Not before the results of the step before are out.
                _ = sleep_opt(self.gather_until), if self.uptake.is_none() => {
                    self.gather_until = None;
                    let calls = std::mem::take(&mut self.gathered);
                    if let Some(end) = self.park(calls).await {
                        return end;
                    }
                }
                _ = sleep_opt(self.uptake.as_ref().map(|u| u.until)) => return self.words_not_taken().await,
                _ = closed(&self.sink) => return End::ClientGone,
                _ = sleep_opt(parked_until.map(|(until, _)| until)) => {
                    if let Some((_, wait)) = parked_until {
                        return End::FollowUpTimeout(wait);
                    }
                }
                _ = sleep_until(self.deadline) => return End::RunTimeout,
                _ = self.handle.abort.notified() => return End::Refused,
                _ = self.handle.evict.notified() => return self.seat.eviction().unwrap_or(End::Internal),
                _ = self.shutdown.changed() => return End::Shutdown,
            }
        }
    }

    /// Ends the run if the model has used up its reads of long results. Asked at every line of the
    /// CLI's, which writes one after each read, and before a call goes out: nothing the model does
    /// after the read that was refused reaches the client.
    async fn out_of_reads(&mut self) -> Option<End> {
        if !self.handle.long_results.as_ref().is_some_and(|long| long.is_spent()) {
            return None;
        }
        self.emit(Event::Error(TOO_MANY_READS.into())).await;
        Some(End::Limit)
    }

    async fn emit_safety(&mut self, stop: safety::SafetyStop) -> bool {
        if self.sink.is_some() {
            self.emit_one(Event::SafetyStop(Box::new(stop))).await
        } else {
            self.safety.deferred.insert(stop.id, stop);
            true
        }
    }

    async fn emit(&mut self, event: Event) -> bool {
        if matches!(event, Event::Error(_)) {
            if let Some(stop) = self.safety.finish() {
                if !self.emit_safety(stop).await {
                    return false;
                }
            }
        }
        self.emit_one(event).await
    }

    /// Sends to the attached response; false if it has gone away, or has read nothing for
    /// `--followup-timeout` (a streaming client that stopped reading), or the run must end
    /// meanwhile (its time is up, the gateway shuts down, it was refused). The send is raced
    /// against all of these, so a client that does not read cannot keep the run and its slot.
    async fn emit_one(&mut self, event: Event) -> bool {
        if let Event::Text(t) = &event {
            // Even a Codex session that cannot save a thread (e.g. an image)
            // needs the outgoing text while waiting for tools.
            if let Some(c) = self.handle.conversation().as_mut() {
                if self.sent.len().saturating_add(t.len()) <= self.limits.max_body {
                    self.sent.push(t)
                } else {
                    c.reusable = false
                }
            }
        }
        let Some(sink) = self.sink.clone() else { return true };
        self.handle.retries().record(&event);
        let stall = self.limits.followup_timeout;
        // The client may ask again the moment it has the end of its answer.
        let last = matches!(event, Event::Done(..) | Event::Error(_));
        let waits_with = self.waits_with.take();
        let ending = || match waits_with {
            Some(calls) => self.state.registry.wait_with(&self.handle, &calls),
            None if last => self.seat.leave(),
            None => {}
        };
        let outcome = tokio::select! {
            sent = self.handle.send_event(&sink, event, ending) => sent,
            _ = tokio::time::sleep(stall) => Some(End::Stalled),
            _ = sleep_until(self.deadline) => Some(End::RunTimeout),
            _ = self.shutdown.changed() => Some(End::Shutdown),
            _ = self.handle.abort.notified() => Some(End::Refused),
        };
        match outcome {
            None => true,
            Some(end) => {
                self.emit_end.get_or_insert(end);
                false
            }
        }
    }

    /// The part of `text` the request's token limit still allows, and whether the limit is now
    /// reached.
    fn within_limit(&mut self, text: String) -> (String, bool) {
        let Some(left) = self.visible_left else { return (text, false) };
        let count = text.chars().count();
        // Text that just fits is not a cut: the answer ends as the model ends it, unless more comes.
        if count <= left {
            self.visible_left = Some(left - count);
            return (text, false);
        }
        self.visible_left = Some(0);
        let cut: String = text.chars().take(left).collect();
        (cut, true)
    }

    async fn on_line(&mut self, line: &str) -> Option<End> {
        if let Some(end) = self.out_of_reads().await {
            return Some(end);
        }
        let events = if let Process::Terminal(session) = &mut self.process {
            session.events(line)
        } else if let Some(codex) = self.codex.as_mut() {
            let events = codex.line(line);
            for line in std::mem::take(&mut codex.outgoing) {
                if !self.write_line(line).await {
                    return Some(End::CliGone);
                }
            }
            events
        } else if let Some(agy) = self.agy.as_mut() {
            if self.agy_id.as_ref().is_some_and(|id| agy.missing_thread(line, id)) {
                return self.retry_missing_agy().await.err();
            }
            let events = agy.line(line);
            if !events.is_empty() {
                self.agy_retry = None;
            }
            events
        } else {
            vec![stream::parse_line(line)]
        };
        for event in events {
            if let Some(end) = self.on_event(event).await {
                return Some(end);
            }
        }
        if let Some((over, counted)) = self.agy.as_ref().map(|agy| (agy.step_over, agy.counted)) {
            if over {
                // No stop sequence goes on into the next step, so nothing is held back for one.
                if self.sink.is_some() && !self.flush_text().await {
                    return Some(End::ClientGone);
                }
                self.step_over = true;
            }
            if counted {
                self.turn_chars = 0;
            }
        }
        None
    }

    /// AGY's text for the attached response, the texts of two model steps apart from each other.
    async fn on_agy_text(&mut self, text: &str) -> Option<End> {
        let next_step = std::mem::take(&mut self.step_over);
        if self.json && self.handle.long_results.as_ref().is_some_and(|long| long.any()) {
            if next_step {
                self.step_text.clear();
            }
            self.step_text.push_str(text);
            return None;
        }
        // Past the stop sequences: a gap of the gateway's own completes none.
        let gap = next_step && self.streamed && !self.spaced && self.visible_left != Some(0);
        if gap && !self.emit(Event::Text("\n\n".into())).await {
            return Some(End::ClientGone);
        }
        self.streamed = true;
        self.spaced = text.ends_with(char::is_whitespace);
        self.on_text(text).await
    }

    /// Gives out the text held back for a JSON answer.
    async fn release_step(&mut self) -> Option<End> {
        let text = std::mem::take(&mut self.step_text);
        if text.is_empty() {
            return None;
        }
        self.streamed = true;
        self.on_text(&text).await
    }

    fn backend(&self) -> Backend {
        if self.codex.is_some() {
            Backend::Codex
        } else if self.agy.is_some() {
            Backend::Agy
        } else {
            Backend::Claude
        }
    }

    async fn on_event(&mut self, event: CliEvent) -> Option<End> {
        // A new top-level message proves the CLI went on. Some producers omit message_start.
        if self.backend() == Backend::Claude {
            let next = match &event {
                CliEvent::MessageStart { model, .. } => self.safety.start(model.clone()),
                CliEvent::Text(_) | CliEvent::Thinking { .. } | CliEvent::ToolStart { .. } if self.safety.pending() => {
                    self.safety.start(None)
                }
                _ => None,
            };
            if let Some(stop) = next {
                if !self.emit_safety(stop).await {
                    return Some(End::ClientGone);
                }
            }
        }
        if matches!(event, CliEvent::Result { .. }) {
            if let Some(stop) = self.safety.finish() {
                if !self.emit_safety(stop).await {
                    return Some(End::ClientGone);
                }
            }
        }
        match event {
            CliEvent::MessageStart { usage, .. } => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                self.turn_start = Some(usage);
                self.turn_chars = 0;
                if !self.announced {
                    self.announced = true;
                    if !self.emit(Event::Started(usage)).await {
                        return Some(End::ClientGone);
                    }
                }
            }
            CliEvent::Thinking { index, text } => {
                if !self.flush_text().await {
                    return Some(End::ClientGone);
                }
                if self.open_thinking.is_some_and(|open| open != index) && !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                self.open_thinking = Some(index);
                if !self.emit(Event::Thinking(text)).await {
                    return Some(End::ClientGone);
                }
            }
            CliEvent::Text(text) if self.codex.is_some() => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                // Codex writes whole messages, and may write several in a turn (a few words
                // before its tool calls, then the answer): a blank line keeps them apart.
                if self.sink.is_none() {
                    if !self.unsent.is_empty() {
                        self.unsent.push_str("\n\n");
                    }
                    self.unsent.push_str(&text);
                    return None;
                }
                let text = if self.streamed { format!("\n\n{text}") } else { text };
                self.streamed = true;
                return self.on_text(&text).await;
            }
            CliEvent::Text(text) if self.agy.is_some() => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                if self.sink.is_none() {
                    self.unsent.push_str(&text);
                    return None;
                }
                return self.on_agy_text(&text).await;
            }
            CliEvent::Text(text) => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                if std::mem::take(&mut self.safety.gap) {
                    // Never let a stop sequence span this gateway-inserted paragraph break.
                    if !self.flush_text().await
                        || (self.visible_left != Some(0) && !self.emit(Event::Text("\n\n".into())).await)
                    {
                        return Some(End::ClientGone);
                    }
                }
                self.safety.saw_text = true;
                self.streamed = true;
                return self.on_text(&text).await;
            }
            CliEvent::ToolStart { index, id, name } => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                self.turn.start(index, id, name);
            }
            CliEvent::ToolInput { index, partial } => self.turn.input(index, &partial),
            CliEvent::BlockStop { index } => {
                self.turn.stop(index);
                if self.open_thinking == Some(index) && !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
            }
            CliEvent::MessageEnd { stop_reason, usage, safety_category } => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                // The turn's own figures replace what was known from its start.
                let usage = usage.after(self.turn_start.take().as_ref());
                self.turn_chars = 0;
                if self.codex_scope.is_some() {
                    self.codex_total = Some(usage);
                }
                self.usage.add(&self.codex_usage.remaining(usage));
                self.refused = stop_reason == "refusal";
                if self.refused && self.backend() == Backend::Claude {
                    self.safety.stop(safety_category, &self.handle.model, &self.state.stats);
                    for id in self.turn.discard() {
                        self.safety.discarded.insert(id.clone());
                        self.waiting.remove(&id);
                        if let Some(reply) = self.held.remove(&id) {
                            let _ = reply.send(ToolReply::error(safety::NOT_RUN));
                        }
                    }
                    return None;
                }
                self.safety.saw_text = false;
                let calls = self.turn.take();
                if stop_reason == "tool_use" {
                    return self.park(calls).await;
                }
                if stop_reason == "max_tokens" && self.cut_at_length {
                    return Some(self.done(Finish::Length).await);
                }
            }
            CliEvent::Refused(why) => self.no_answer = Some(why.with_reset_from(self.no_answer)),
            CliEvent::ClaudeRequest(id) => self.safety.request(id),
            CliEvent::SafetyNotice(details) => {
                if let Some(stop) = self.safety.details(details) {
                    if !self.emit_safety(stop).await {
                        return Some(End::ClientGone);
                    }
                }
            }
            CliEvent::Model(model) => {
                self.safety.model(&model);
                let takes = self.writer.is_some() && cli::takes_mid_turn_words(&model);
                self.handle.takes_words.store(takes, Ordering::SeqCst);
            }
            CliEvent::Input { id, state } => {
                let read = state == stream::InputState::Started;
                if self.uptake.as_ref().is_some_and(|u| u.id == id) {
                    self.unread = (!read).then_some(id);
                    self.answer_after_words();
                } else if read && self.unread.as_ref() == Some(&id) {
                    self.unread = None;
                }
            }
            // The turn is over, and nobody knows whether the model has the words.
            CliEvent::Result { is_error: false, .. } if self.uptake.is_some() => {
                return Some(self.words_not_taken().await)
            }
            CliEvent::Result { is_error: false, .. } if self.unread.is_some() => {
                // The turn ended without another step of the model's: the CLI begins one with the
                // user's words now, and the answer goes on with it. Past the stop sequences: a gap
                // of the gateway's own completes none.
                if !self.close_thinking().await || !self.flush_text().await {
                    return Some(End::ClientGone);
                }
                let gap = self.streamed && self.visible_left != Some(0);
                if gap && !self.emit(Event::Text("\n\n".into())).await {
                    return Some(End::ClientGone);
                }
            }
            CliEvent::Result { is_error, text } => {
                if !self.close_thinking().await {
                    return Some(End::ClientGone);
                }
                if is_error {
                    if self.image_work.is_some() {
                        self.emit_image_report().await;
                    }
                    // The gateway's own sentence for what the CLI said went wrong, never the CLI's.
                    let backend = self.backend();
                    let why = self.no_answer.take().or_else(|| {
                        let text = text.as_deref()?;
                        if backend != Backend::Agy {
                            return None;
                        }
                        if let Some(wait) = agy::usage_limit(text) {
                            return Some(stream::Refused::UsageLimit(
                                wait.map(|wait| crate::keys::now() + wait.as_secs()),
                            ));
                        }
                        agy::capacity_shortage(text).then_some(stream::Refused::Capacity)
                    });
                    let error = match why {
                        Some(stream::Refused::TooLong) => PROMPT_TOO_LONG.into(),
                        Some(stream::Refused::CodexInputTooLong(max)) => RunError::codex_input_too_long(max),
                        Some(stream::Refused::UsageLimit(resets_at)) => {
                            RunError::throttled(backend, Throttle::usage(resets_at, crate::keys::unix_time()))
                        }
                        Some(stream::Refused::Capacity) => RunError::throttled(backend, Throttle::Capacity),
                        Some(stream::Refused::ImageContentPolicy) if self.image_work.is_some() => {
                            IMAGE_CONTENT_POLICY.into()
                        }
                        None if text.as_deref().is_some_and(stream::too_long) => PROMPT_TOO_LONG.into(),
                        _ => backend.error().into(),
                    };
                    let end = if backend == Backend::Agy
                        && matches!(why, Some(stream::Refused::UsageLimit(_) | stream::Refused::Capacity))
                    {
                        End::AgyThrottled
                    } else {
                        End::CliFailed
                    };
                    if !self.emit(Event::Error(error)).await && backend == Backend::Agy {
                        return Some(End::ClientGone);
                    }
                    return Some(end);
                }
                self.no_answer = None;
                if let Some(agy) = &self.agy {
                    // Its reader gives only what was not streamed.
                    if let Some(text) = text {
                        self.step_over &= !agy.told;
                        if let Some(end) = self.on_agy_text(&text).await {
                            return Some(end);
                        }
                    }
                    if let Some(end) = self.release_step().await {
                        return Some(end);
                    }
                } else if !self.streamed {
                    if let Some(text) = text.filter(|t| !t.is_empty()) {
                        if let Some(end) = self.on_text(&text).await {
                            return Some(end);
                        }
                    }
                }
                if self.codex.is_some() {
                    self.images = self.generated_images().await;
                    if self.image_work.is_some() && self.images.is_empty() {
                        self.emit_image_report().await;
                    }
                }
                let finish = if self.refused { Finish::Refusal } else { Finish::Stop };
                if (self.codex_scope.is_some() || self.agy_scope.is_some()) && !self.refused && self.images.is_empty() {
                    if !self.flush_text().await {
                        return Some(End::ClientGone);
                    }
                    // Publish the answer only once the old CLI has closed its files
                    // and an immediate next turn can safely claim the conversation.
                    self.pending_done = Some(self.take_usage());
                    return Some(End::Finished);
                }
                if self.writer.is_some()
                    && self.codex.is_none()
                    && !self.refused
                    && self.handle.conversation().as_ref().is_some_and(|c| c.reusable)
                {
                    if !self.flush_text().await {
                        return Some(End::ClientGone);
                    }
                    if let Some(c) = self.handle.conversation().as_mut() {
                        c.assistant(self.sent.take(false), &[]);
                    }
                    let usage = self.take_usage();
                    self.waits_with = Some(vec![]);
                    if !self.deliver(Event::Done(self.payer.tokens(usage), finish)).await {
                        return Some(End::ClientGone);
                    }
                    self.sink = None;
                    let idle_until = Instant::now() + self.limits.claude_idle_timeout;
                    self.parked_until = Some((idle_until, Wait::Idle));
                    self.deadline = idle_until + Duration::from_secs(1);
                    return None;
                }
                return Some(match self.done(finish).await {
                    End::Cut => End::Finished,
                    other => other,
                });
            }
            CliEvent::Other => {}
        }
        None
    }

    async fn emit_image_report(&mut self) {
        let Some(codex) = &self.codex else { return };
        let stdout = codex.image_tool();
        let mut rollout = codex_rollout::Report::Unavailable;
        if let Some((home, thread)) = self.private_codex_home.clone().zip(codex.thread().map(str::to_owned)) {
            // Codex may have queued the rollout writes when it printed turn.completed. Let
            // it close stdout on shutdown without reaping the Unix process-group leader.
            let until = self.deadline.min(Instant::now() + Duration::from_secs(2));
            let Process::Pipe { lines, .. } = &mut self.process else { return };
            let drain = async { tokio::io::copy(&mut lines.inner, &mut tokio::io::sink()).await };
            tokio::select! {
                _ = tokio::time::timeout_at(until, drain) => {},
                _ = closed(&self.sink) => return,
            }
            let lease = self.image_work.clone();
            rollout = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                codex_rollout::read(&home, &thread)
            })
            .await
            .unwrap_or_default();
        }
        if !matches!(rollout, codex_rollout::Report::Unavailable) || stdout != codex::ImageTool::default() {
            self.emit(Event::ImageReport(ImageReport { rollout, stdout })).await;
        }
    }

    /// The usage of this response so far, taken: the model turns that ended, and, of a turn
    /// that is cut short here, what is known of it: the input the service named at its start
    /// and an estimate of its output from the text it gave (the service's own count would only
    /// come at the turn's end, which never comes).
    fn take_usage(&mut self) -> Usage {
        let mut usage = std::mem::take(&mut self.usage);
        if let Some(agy) = self.agy.as_mut() {
            // The steps that ended; what is estimated below is the text after them.
            usage.add(&agy.unreported());
            if agy.counted {
                self.turn_chars = 0;
            }
        }
        if let Some(mut cut) = self.turn_start.take() {
            let estimate = self.turn_chars.div_ceil(CHARS_PER_TOKEN) as u64;
            cut.output = cut.output.max(estimate);
            usage.add(&cut);
        }
        self.turn_chars = 0;
        usage
    }

    /// Sends the end of a response with its usage (see [`Tokens`]); false when nobody takes it.
    async fn deliver(&mut self, event: Event) -> bool {
        let attached = self.sink.is_some();
        self.emit(event).await && attached
    }

    /// Text of the answer, through the stop sequences.
    async fn on_text(&mut self, text: &str) -> Option<End> {
        let (out, hit) = self.stop.push(text);
        let (out, full) = self.within_limit(out);
        self.turn_chars = self.turn_chars.saturating_add(out.chars().count());
        if !out.is_empty() && !self.emit(Event::Text(out)).await {
            return Some(End::ClientGone);
        }
        if full {
            // The visible text reached the request's token limit.
            let usage = self.take_usage();
            self.deliver(Event::Done(self.payer.tokens(usage), Finish::Length)).await;
            return Some(End::Cut);
        }
        match hit {
            Some(stop) => {
                let usage = self.take_usage();
                self.deliver(Event::Done(self.payer.tokens(usage), Finish::StopSequence(stop))).await;
                Some(End::Cut)
            }
            None => None,
        }
    }

    /// Closes an open thinking block, if any; false if the response has gone away.
    async fn close_thinking(&mut self) -> bool {
        self.open_thinking.take().is_none() || self.emit(Event::ThinkingDone).await
    }

    /// Sends what the stop filter held back; false if the response has gone away.
    async fn flush_text(&mut self) -> bool {
        let rest = self.stop.flush();
        let (rest, _) = self.within_limit(rest);
        self.turn_chars = self.turn_chars.saturating_add(rest.chars().count());
        rest.is_empty() || self.emit(Event::Text(rest)).await
    }

    /// Ends the answer (no tool calls).
    async fn done(&mut self, finish: Finish) -> End {
        if !self.flush_text().await {
            return End::ClientGone;
        }
        if !self.images.is_empty() {
            let images = std::mem::take(&mut self.images);
            if !self.emit(Event::Images(images)).await {
                return End::ClientGone;
            }
        }
        let usage = self.take_usage();
        self.deliver(Event::Done(self.payer.tokens(usage), finish)).await;
        End::Cut
    }

    /// Where Codex saved the images of this run's thread, once the thread's id is known.
    fn generated_dir(&self) -> Option<std::path::PathBuf> {
        let thread = self.codex.as_ref()?.thread()?;
        let env = &self.state.codex_env;
        let root =
            self.private_codex_home.as_ref().map(|home| home.join("generated_images")).or_else(|| {
                codex::generated_root(&|name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
            })?;
        codex::generated_dir(&root, thread)
    }

    /// The images the model generated in this run, taken out of Codex's folder: they belong to
    /// the answer and are not kept on this machine.
    async fn generated_images(&mut self) -> Vec<Image> {
        let Some(dir) = self.generated_dir() else { return Vec::new() };
        let lease = self.image_work.clone();
        let max = self.limits.max_image_bytes;
        let read = tokio::task::spawn_blocking(move || {
            let images = match &lease {
                Some(lease) => codex::read_generated_at_most(&dir, max.min(lease.max_bytes), 1),
                None => codex::read_generated(&dir, max),
            };
            codex::remove_generated(&dir);
            images
        });
        read.await.unwrap_or_default()
    }

    /// The model asked for tools: hand them to the client and wait for its follow-up.
    async fn park(&mut self, calls: Vec<ToolUse>) -> Option<End> {
        let mut repeats = Vec::new();
        let calls: Vec<ToolUse> = calls
            .into_iter()
            .filter(|c| self.tool_names.contains_key(&c.name) && !self.safety.discarded.contains(&c.id))
            .filter_map(|call| {
                if self.agy_exchange.as_mut().is_some_and(|e| e.take_repeat(&call)) {
                    repeats.push((call.id, ToolReply::error(agy_session::recovery::REPEATED_CALL)));
                    None
                } else {
                    Some(call)
                }
            })
            .collect();
        if calls.is_empty() {
            self.answer_calls(repeats);
            return None;
        }
        if let Some(end) = self.out_of_reads().await {
            return Some(end);
        }
        if let Some(end) = self.release_step().await {
            return Some(end);
        }
        if !self.flush_text().await {
            return Some(End::ClientGone);
        }
        if calls.len() > self.limits.max_calls {
            self.emit(Event::Error(TOO_MANY_CALLS.into())).await;
            return Some(End::Limit);
        }
        // A call the gateway could not read is not handed on with arguments of the gateway's own
        // making (an empty object would be a valid call the model never made): the answer ends.
        if calls.iter().any(|c| c.arguments.is_none()) {
            self.emit(Event::Error(BAD_CALL.into())).await;
            return Some(End::Limit);
        }
        if let Some(end) = self.next_round().await {
            return Some(end);
        }
        self.expected = calls.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
        if self.agy.is_some() {
            let told = |c: &ToolUse| {
                let mut arguments = c.arguments.clone().unwrap_or_default();
                if arguments.len() > ARGUMENTS_TOLD {
                    arguments.truncate(arguments.floor_char_boundary(ARGUMENTS_TOLD));
                    arguments.push_str("...");
                }
                (c.id.clone(), arguments)
            };
            self.asked = calls.iter().map(told).collect();
        }
        self.waiting.clear();
        self.answer_calls(repeats);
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
            let Ok(gateway_id) = call_id(self.handle.meta.protocol) else {
                self.emit(Event::Error(INTERNAL.into())).await;
                return Some(End::Internal);
            };
            let name = self.tool_names.get(&call.name).cloned().unwrap_or_else(|| call.name.clone());
            map.push(CallMap { gateway_id: gateway_id.clone(), tool_use_id: call.id, name: call.name });
            out.push(OutCall { id: gateway_id, name, arguments: call.arguments.unwrap_or_default() });
        }
        if let Some(c) = self.handle.conversation().as_mut() {
            c.assistant(self.sent.take(true), &out)
        }
        let usage = if self.codex.is_some() {
            self.tool_usage().await.unwrap_or_else(|| {
                self.codex_usage.mark_missed();
                Usage { provisional: self.response_usage, ..Usage::default() }
            })
        } else if let Some(agy) = self.agy.as_mut() {
            agy.tool_usage()
        } else {
            self.take_usage()
        };
        self.turn_chars = 0;
        // Keep the digests from before accepting any results, including if the next
        // answer fails and the client retries the results it already sent.
        let exchange = self.agy_recoverable.then(|| agy_session::recovery::Exchange::new(self, &map, &out)).flatten();
        // Registered before the client hears of the ids, so an immediate follow-up finds them.
        self.waits_with = Some(map);
        let delivered = self.deliver(Event::ToolCalls(out, self.payer.tokens(usage))).await;
        self.sink = None;
        if !delivered {
            return Some(End::ClientGone);
        }
        // If delivery failed, keep the preceding round: that's what the client can retry.
        if self.agy_recoverable {
            if let Some(exchange) = &exchange {
                exchange.publish(self);
            } else {
                self.state.registry.inner().agy.recovery.forget(&self.handle.run_id);
            }
            self.agy_exchange = exchange;
        }
        self.parked_until = Some((Instant::now() + self.limits.followup_timeout, Wait::Tools));
        None
    }

    async fn tool_usage(&mut self) -> Option<Usage> {
        if !self.response_usage {
            return None;
        }
        let home = self.private_codex_home.clone()?;
        let thread = self.codex.as_ref()?.thread()?.to_owned();
        let mut progress = self.codex_usage;
        // The rollout writer may trail the MCP request. Never hold a tool waiting
        // indefinitely for telemetry (a parallel call may have no new counts).
        let read = tokio::task::spawn_blocking(move || {
            let usage = progress.advance(&home, &thread);
            (progress, usage)
        });
        let (progress, usage) = timeout(Duration::from_millis(200), read).await.ok()?.ok()?;
        self.codex_usage = progress;
        usage
    }

    async fn on_mcp(&mut self, call: McpCall) -> Option<End> {
        if !self.handle.has_pass(call.pass) {
            // Of a process that is gone.
            return None;
        }
        match call.asked {
            Asked::Result => self.on_result_call(call),
            Asked::Call(_) => return self.on_model_call(call).await,
        }
        None
    }

    fn on_result_call(&mut self, call: McpCall) {
        if self.safety.discarded.contains(&call.tool_use_id) {
            let _ = call.reply.send(ToolReply::error(safety::NOT_RUN));
            return;
        }
        if let Some(name) = self.expected.get(&call.tool_use_id) {
            if *name != call.name {
                let _ = call.reply.send(ToolReply::error(NO_MATCH));
                return;
            }
        }
        if let Some(reply) = self.waiting.remove(&call.tool_use_id) {
            let _ = call.reply.send(reply);
            return;
        }
        if self.held.len() >= held_calls(self.limits.max_calls) {
            let _ = call.reply.send(ToolReply::error("too many calls are waiting"));
            return;
        }
        // Possibly before its tool_use block was read from the CLI's output: kept until the
        // client's results come.
        self.held.insert(call.tool_use_id, call.reply);
    }

    /// A `tools/call` of a Codex run: the model's tool use itself. It is held like any other,
    /// and handed to the client with the calls that come within [`GATHER`] of the first.
    async fn on_model_call(&mut self, call: McpCall) -> Option<End> {
        let Asked::Call(arguments) = call.asked else { return None };
        let refuse = |reply: oneshot::Sender<ToolReply>, why: &str| {
            let _ = reply.send(ToolReply::error(why));
            None
        };
        if self.parked_until.is_some() {
            // The client has this turn's calls and has not answered them: another cannot join.
            return refuse(call.reply, ONE_AT_A_TIME);
        }
        if !self.tool_names.contains_key(&call.name) {
            return refuse(call.reply, NOT_OFFERED);
        }
        if let Some(only) = self.only.as_ref().filter(|only| **only != call.name) {
            refuse(call.reply, &format!("the client asks for a call of {only} now, and of no other tool"));
            // Each counts as a round: a model that calls nothing else would go on until the run's
            // time is up.
            return self.next_round().await;
        }
        if self.held.contains_key(&call.tool_use_id) {
            return refuse(call.reply, NO_MATCH);
        }
        if self.held.len() >= held_calls(self.limits.max_calls) {
            return refuse(call.reply, "too many calls are waiting");
        }
        self.held.insert(call.tool_use_id.clone(), call.reply);
        self.gathered.push(ToolUse { id: call.tool_use_id, name: call.name, arguments });
        self.gather_until.get_or_insert(Instant::now() + GATHER);
        None
    }

    async fn next_round(&mut self) -> Option<End> {
        self.rounds += 1;
        if self.rounds <= self.limits.max_rounds {
            return None;
        }
        self.emit(Event::Error(TOO_MANY_ROUNDS.into())).await;
        Some(End::Limit)
    }

    /// Codex and agy, when a follow-up was attached: their output has no start of a model turn to
    /// tell the new response of, and what was written while the turn was parked is the response's
    /// first text.
    async fn after_follow(&mut self) -> Option<End> {
        if self.codex.is_none() && self.agy.is_none() {
            return None;
        }
        self.announced = true;
        if !self.emit(Event::Started(Usage::default())).await {
            return Some(End::ClientGone);
        }
        if self.unsent.is_empty() {
            return None;
        }
        let text = std::mem::take(&mut self.unsent);
        self.streamed = true;
        self.on_text(&text).await
    }

    fn on_follow(&mut self, follow: FollowUp) {
        if let Some(exchange) = self.agy_exchange.as_mut() {
            exchange.accept(self.handle.retries().active_fingerprint());
        }
        self.parked_until = None;
        self.sink = Some(follow.sink);
        self.sent = follow.sent;
        self.payer = follow.payer;
        self.streamed = false;
        self.safety.gap = false;
        self.open_thinking = None;
        self.usage = Usage::default();
        self.announced = false;
        if self.agy.is_some() {
            let allowed = follow.allowed;
            self.stop = StopFilter::new(allowed.stop);
            self.visible_limit = visible_limit(allowed.max_tokens, &self.limits);
            self.one_call = allowed.one_call;
            self.only = allowed.only;
        }
        self.visible_left = self.visible_limit;
    }

    /// Gives a waiting run its results and, when the user wrote something meanwhile, those words
    /// first, outside every result.
    async fn hand_over(&mut self, results: Vec<(String, ToolReply)>, words: Option<Words>) -> Option<End> {
        let Some(words) = words else {
            self.answer_calls(results);
            return None;
        };
        if self.agy.is_some() {
            return self.resume_agy(results, words).await.err();
        }
        let steer = match self.codex.as_mut() {
            Some(codex) => codex.steer(&words.said),
            None => line_id().map(|id| (id.clone(), words.said.mid_turn_line(&id))),
        };
        let Some((id, line)) = steer else { return Some(End::Internal) };
        if !self.write_line(line).await {
            return Some(End::CliGone);
        }
        self.uptake = Some(Uptake { id, results, until: Instant::now() + UPTAKE });
        None
    }

    /// One more line for the process; false when it takes none any more.
    async fn write_line(&mut self, line: String) -> bool {
        let Some(writer) = &self.writer else { return false };
        matches!(timeout(UPTAKE, writer.send(line)).await, Ok(Ok(())))
    }

    /// The CLI did not say that it has the user's words. Its results stay here: with them the model
    /// would go on without the words.
    async fn words_not_taken(&mut self) -> End {
        log::line(format_args!("a run did not take the user's message; its answer fails"));
        self.emit(Event::Error(self.backend().error().into())).await;
        End::CliFailed
    }

    fn answer_after_words(&mut self) {
        if let Some(uptake) = self.uptake.take() {
            self.answer_calls(uptake.results);
        }
    }

    fn answer_calls(&mut self, results: Vec<(String, ToolReply)>) {
        for (id, reply) in results {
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

    async fn save_thread(&mut self) -> Option<conversation::Saved> {
        let scope = self.codex_scope?;
        let thread = self.codex.as_ref()?.thread()?.to_owned();
        let total = self.codex_total?;
        let mut conversation = self.handle.conversation().clone()?;
        if !conversation.reusable || self.saved.as_ref().is_some_and(|s| s.thread != thread) {
            return None;
        }
        conversation.assistant(self.sent.take(false), &[]);
        let home = self.private_codex_home.clone()?;
        let start = self.saved.as_ref().map_or(0, |s| s.offset);
        let id = thread.clone();
        let offset = tokio::task::spawn_blocking(move || codex_rollout::checkpoint(&home, &id, start)).await.ok()??;
        let dir = match self.saved.take() {
            // Keep the original home, workspace and any localImage files together. The
            // resumed run itself writes no new input image files (see Saved::matches).
            Some(s) => s.dir,
            None => self.dir.take()?,
        };
        Some(conversation::Saved {
            report: self.handle.report(),
            dir,
            thread,
            scope,
            total,
            offset,
            conversation,
            key_id: self.handle.meta.key_id.clone(),
            tools: self.handle.tools.clone(),
            expires: Instant::now() + self.limits.codex_idle_timeout,
            number: 0,
        })
    }

    /// Ends the process and everything it started, and waits until it is gone. False when that
    /// could not be seen: nothing may take its place then.
    async fn end_process(&mut self) -> bool {
        self.writer = None;
        match &mut self.process {
            Process::Terminal(session) => {
                session.stop().await;
                true
            }
            #[cfg(test)]
            Process::Scripted(script) => {
                script.stop().await;
                true
            }
            Process::Pipe { child, pid, .. } => {
                // While its leader is not waited for: see `finish`.
                #[cfg(unix)]
                if let Some(pid) = *pid {
                    let _ = kill_group(pid);
                }
                let _ = child.start_kill();
                let gone = matches!(timeout(Duration::from_secs(10), child.wait()).await, Ok(Ok(_)));
                if gone {
                    *pid = None;
                }
                gone
            }
        }
    }

    async fn finish(mut self, end: End) {
        // A CLI whose input stays open does not leave by itself.
        self.writer = None;
        // A send that gave up says why better than "the client went away".
        let end = match (end, self.emit_end) {
            (End::ClientGone, Some(why)) => why,
            (end, _) => end,
        };
        let safety_stop = self.safety.finish();
        // An abort is a follow-up that did not match, unless the operator asked for it.
        let mut end = match end {
            End::Refused if self.handle.cancelled.load(Ordering::SeqCst) => End::Cancelled,
            end => end,
        };
        // A kept conversation is saved before its answer ends: until then the run is at work.
        if self.pending_done.is_none() {
            self.seat.unlist();
            // A timeout or CLI exit may have won the select despite an eviction. Once we
            // leave under the registry lock, no later eviction can change the cause.
            end = self.seat.eviction().unwrap_or(end);
        }
        // A turn that came just now is not lost in here until the process is gone: its request
        // starts a run of its own, with what this one has.
        self.follow_rx.close();
        while let Some(mut follow) = self.follow_rx.recv().await {
            if let Some((_, taken)) = follow.input.take() {
                let _ = taken.send(Err(self.state.registry.bequeath(&self.handle)));
            }
        }
        if end == End::CliGone && self.backend() == Backend::Claude {
            self.state.thinking_display.doubt();
        }
        let message = match end {
            End::RunTimeout => Some(TOO_LONG),
            End::Shutdown => Some(SHUTTING_DOWN),
            End::CliGone => Some(self.backend().ended()),
            End::Cancelled => Some(CANCELLED),
            _ => None,
        };
        if let Some(sink) = &self.sink {
            if let Some(stop) = safety_stop {
                // The regular emitter races the run deadline, which may already have expired.
                let _ = timeout(Duration::from_secs(1), async {
                    sink.send(Event::SafetyStop(Box::new(stop))).await.ok()?;
                    if let Some(message) = message {
                        sink.send(Event::Error(message.into())).await.ok()?;
                    }
                    Some(())
                })
                .await;
            } else if let Some(message) = message {
                if self.image_work.is_some() {
                    let _ = timeout(Duration::from_secs(1), sink.send(Event::Error(message.into()))).await;
                } else {
                    let _ = sink.try_send(Event::Error(message.into()));
                }
            }
        }
        if self.pending_done.is_none() {
            self.sink = None;
        }
        // What the run used and no response carried (the client had gone, the run was ended).
        let unheard = self.take_usage();
        self.payer.count(&unheard);
        // Do not wake an interrupted AGY tool call before ending its process.
        if self.agy.is_none() {
            self.held.clear();
        }
        let mut clean_exit = false;
        let mut process_gone = false;
        match &mut self.process {
            Process::Terminal(session) => session.stop().await,
            #[cfg(test)]
            Process::Scripted(script) => script.stop().await,
            Process::Pipe { child, pid, lines } => {
                // The whole process group on Unix: anything the CLI started goes with it. The group is
                // signalled while its leader, the CLI, is not yet waited for: until then the kernel
                // keeps the leader's id (running or as a zombie), so the group's id cannot have been
                // given to anything else, and the signal cannot reach a stranger.
                #[cfg(unix)]
                {
                    if end == End::Finished {
                        // The answer is complete and the CLI is leaving by itself: give it a moment, by
                        // waiting for its output to end rather than for the process.
                        let _ = timeout(Duration::from_secs(2), async {
                            while let Line::Text(_) = lines.next_line().await {}
                        })
                        .await;
                    }
                    if let Some(pid) = *pid {
                        if let Err(errno) = kill_group(pid) {
                            static SAID: AtomicBool = AtomicBool::new(false);
                            if !SAID.swap(true, Ordering::Relaxed) {
                                log::line(format_args!(
                                    "WARNING: a run's process group could not be ended (errno {errno}); \
                             only the CLI itself is killed, so anything it started may stay"
                                ));
                            }
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (pid, lines);
                    if end == End::Finished {
                        let _ = timeout(Duration::from_secs(2), child.wait()).await;
                    }
                }
                let _ = child.start_kill();
                if let Ok(Ok(status)) = timeout(Duration::from_secs(10), child.wait()).await {
                    process_gone = true;
                    clean_exit = status.success();
                }
            }
        }
        self.held.clear();
        if self.agy.is_some() && process_gone {
            self.finish_agy(clean_exit && self.pending_done.is_some(), end, &unheard).await;
        }
        if let Some(usage) = self.pending_done.take() {
            let saved = if clean_exit { self.save_thread().await } else { None };
            let removed = {
                let mut inner = self.state.registry.inner();
                inner.leave(&self.handle);
                inner.runs.remove(&self.handle.run_id);
                let mut removed = Vec::new();
                if let Some(saved) =
                    saved.filter(|_| !*self.shutdown.borrow() && !self.handle.cancelled.load(Ordering::SeqCst))
                {
                    inner.save(saved);
                    while inner.saved.len() > self.limits.max_runs {
                        removed.push(inner.saved.pop_front());
                    }
                }
                removed
            };
            self.state.registry.changed.notify_waiters();
            drop(removed);
            // This path leaves only after saving. Read the cause before settle drops Held.
            end = self.seat.eviction().unwrap_or(end);
            self.seat.settle();
            self.deliver(Event::Done(self.payer.tokens(usage), Finish::Stop)).await;
            self.sink = None;
        }
        if let Some(dir) = self.dir.take() {
            dir.remove().await;
        }
        // Images of a Codex run that no answer carried (the run failed or was ended).
        if let Some(dir) = self.generated_dir().filter(|_| self.private_codex_home.is_none()) {
            codex::remove_generated(&dir);
        }
        // During idle the run deadline is just a backstop one second after the idle timer.
        // Both can be ready if the actor was not polled in time.
        let end = match (end, self.parked_until) {
            (End::RunTimeout, Some((_, Wait::Idle))) => End::FollowUpTimeout(Wait::Idle),
            _ => end,
        };
        let reason = end.describe();
        let short_id = self.handle.short_id();
        let model = self.handle.diagnostic_model();
        let duration_secs = self.handle.started.elapsed().as_secs();
        self.state.stats.run_ended(reason);
        if end.is_failure() {
            self.state.stats.run_failure(reason, &short_id, model, duration_secs);
        }
        let meta = &self.handle.meta;
        if self.agy.is_some() && matches!(self.parked_until, Some((_, Wait::Tools))) && self.pending_done.is_none() {
            log::line(format_args!(
                "Antigravity stopped while waiting for tool results: {reason} \
                 run={short_id} model={model} duration_secs={duration_secs}"
            ));
        }
        log::line(format_args!(
            "run ended: {reason} (key {}, {}) run={short_id} model={model} duration_secs={duration_secs}",
            meta.label, meta.route
        ));
        // One-off runs return slot and place here, long after their answer: a request that finds
        // no room meanwhile waits for them. Saved threads released it before publishing Done.
        self.seat.settle();
    }
}

/// A UUID, as the Claude CLI wants for the id of an input line.
fn line_id() -> Option<String> {
    let hex = random_hex(16).ok()?;
    Some(format!("{}-{}-4{}-8{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..]))
}

/// Kills the process group `pid` leads (the CLI was started as the leader of its own group).
/// A group that is already gone is fine. Called only while the leader has not been waited for,
/// so the id still belongs to it. The error is the system's error number.
#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) -> Result<(), i32> {
    use rustix::process::{kill_process_group, Pid, Signal};
    // Never 0 (the gateway's own group) and never 1 (every process).
    let Some(group) = i32::try_from(pid).ok().filter(|p| *p > 1).and_then(Pid::from_raw) else {
        return Ok(());
    };
    match kill_process_group(group, Signal::KILL) {
        Ok(()) => Ok(()),
        Err(e) if e == rustix::io::Errno::SRCH => Ok(()),
        Err(e) => Err(e.raw_os_error()),
    }
}

#[cfg(test)]
mod leaving_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a process is gone (or only a zombie waiting for its parent). Linux looks in
    /// `/proc`, where a zombie can be told from a live process; elsewhere a signal 0 is tried.
    #[cfg(unix)]
    fn process_gone(pid: u32) -> bool {
        if std::path::Path::new("/proc/self/stat").exists() {
            return match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                // "pid (name) S ...": the state follows the last ')'.
                Ok(stat) => stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
                Err(_) => true,
            };
        }
        let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) else { return true };
        rustix::process::test_kill_process(pid).is_err()
    }

    /// The group kill, as `finish` uses it: a shell that is the leader of its own group starts
    /// a child in the background; killing the group before the leader is waited for ends both.
    #[cfg(unix)]
    #[test]
    fn the_whole_process_group_is_killed_before_the_leader_is_reaped() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 300 & echo $!; wait"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh");
        let mut first = String::new();
        BufReader::new(leader.stdout.take().expect("stdout")).read_line(&mut first).expect("the child's pid");
        let grandchild: u32 = first.trim().parse().expect("a pid");
        assert!(!process_gone(grandchild) && !process_gone(leader.id()));
        // The leader is not waited for yet: its id, the group's id, is still its own.
        assert_eq!(kill_group(leader.id()), Ok(()));
        let status = leader.wait().expect("wait");
        assert!(!status.success(), "the leader was killed");
        let start = std::time::Instant::now();
        while !process_gone(grandchild) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the background child survived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // A group that is gone, and the ids that must never be signalled, are all fine.
        assert_eq!(kill_group(leader.id()), Ok(()));
        assert_eq!(kill_group(0), Ok(()));
        assert_eq!(kill_group(1), Ok(()));
        assert_eq!(kill_group(u32::MAX), Ok(()));
    }

    /// A leader that has exited but is not yet waited for (a zombie) still holds the group: the
    /// kill reaches what it left behind. This is the order `finish` relies on.
    #[cfg(unix)]
    #[test]
    fn a_group_whose_leader_has_exited_is_still_killed() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 300 >/dev/null 2>&1 & echo $!"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh");
        let mut first = String::new();
        let mut out = BufReader::new(leader.stdout.take().expect("stdout"));
        out.read_line(&mut first).expect("the child's pid");
        let grandchild: u32 = first.trim().parse().expect("a pid");
        // The shell has exited (its output ended); it is a zombie until `wait`.
        let mut rest = String::new();
        let _ = out.read_line(&mut rest);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!process_gone(grandchild));
        assert_eq!(kill_group(leader.id()), Ok(()));
        let _ = leader.wait();
        let start = std::time::Instant::now();
        while !process_gone(grandchild) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the background child survived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    pub(super) fn parked() -> Vec<CallMap> {
        vec![
            CallMap { gateway_id: "call_a".into(), tool_use_id: "toolu_1".into(), name: "search_mail".into() },
            CallMap { gateway_id: "call_b".into(), tool_use_id: "toolu_2".into(), name: "list_folders".into() },
        ]
    }

    fn results(list: &[(&str, &str)]) -> Vec<ToolOut> {
        list.iter()
            .map(|(a, b)| ToolOut {
                id: a.to_string(),
                text: b.to_string(),
                is_error: false,
                images: vec![],
                notes: None,
            })
            .collect()
    }

    fn replies(list: &[(&str, &str, bool)]) -> Vec<(String, ToolReply)> {
        list.iter()
            .map(|(a, b, e)| {
                (a.to_string(), ToolReply { text: b.to_string(), is_error: *e, images: vec![], notes: None })
            })
            .collect()
    }

    #[test]
    fn maps_results_in_any_order_and_keeps_errors() {
        let mut given = results(&[("call_b", "B"), ("call_a", "A")]);
        given[0].is_error = true;
        assert_eq!(map_results(&parked(), &given), Some(replies(&[("toolu_1", "A", false), ("toolu_2", "B", true)])));
    }

    /// A message close to the longest: what is told of the calls the client left out counts too.
    #[test]
    fn the_size_of_a_handoff_counts_the_calls_the_client_left_out() {
        let h = handle("gemini", None);
        let given = results(&[("call_0", "Paris: 20")]);
        let words = openai::Content::from("w".repeat(188_000).as_str());
        let fits = |calls: usize| {
            let call =
                |n| CallMap { gateway_id: format!("call_{n}"), tool_use_id: format!("t{n}"), name: "lookup".into() };
            *h.parked() = Some(Parked { calls: (0..calls).map(call).collect(), since: Instant::now() });
            agy_session::words_fit(&h, &given, &words)
        };
        assert!(fits(1));
        assert!(!fits(20));
        // It is longer than AGY takes also with the shortest arguments.
        let told = |n: usize| openai::Answered {
            name: "lookup".into(),
            arguments: "{}".into(),
            reply: if n == 0 { replies(&[("", "Paris: 20", false)]).remove(0).1 } else { ToolReply::error(NO_RESULT) },
        };
        let told: Vec<_> = (0..20).map(told).collect();
        let nonce = random_hex(8).unwrap();
        assert!(openai::results_then_words(&told, &words, &nonce, agy::VIEWER).len() > agy::MAX_INPUT_BYTES);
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

    pub(super) fn handle(model: &str, key: Option<&str>) -> Arc<RunHandle> {
        let (mcp_tx, _) = mpsc::channel(1);
        let (follow_tx, _) = mpsc::channel(1);
        Arc::new(RunHandle {
            known_model: true,
            effort_used: "default".into(),
            conversation: Mutex::new(None),
            account: None,
            run_id: format!("r-{}", random_hex(8).unwrap()),
            pass: Pass::first(Secret::new("s".into())),
            model: model.into(),
            key: key.map(|k| Secret::new(k.into())),
            tools: vec![],
            mcp_tx,
            terminal_tools: None,
            long_results: None,
            mcp_body_limit: Limits::default().max_body + 64 * 1024,
            follow_tx,
            parked: Mutex::new(Some(Parked { calls: parked(), since: Instant::now() })),
            agy_replay_too_long: AtomicBool::new(false),
            retries: Mutex::default(),
            takes_words: AtomicBool::new(true),
            abort: Notify::new(),
            evict: Notify::new(),
            evicted: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            meta: RunMeta {
                route: "chat",
                protocol: "openai",
                label: "phone".into(),
                key_id: Some("k1".into()),
                public: false,
                shape: openai::Shape::default(),
            },
            started: Instant::now(),
        })
    }

    pub(super) fn admission(state: &Arc<State>) -> Admission<'_> {
        Admission { state, until: Instant::now() + ROOM_WAIT, public: None, operator: false, in_between: None }
    }

    #[test]
    fn session_start_reservation_is_scoped_and_released_on_drop() {
        let registry = Registry::default();
        let key = Secret::new("a".into());
        let other = Secret::new("b".into());
        let meta = RunMeta::default();
        let first = registry.reserve_session([1; 32], &key, None, &meta).unwrap();
        assert!(registry.reserve_session([1; 32], &key, None, &meta).is_none());
        assert!(registry.reserve_session([2; 32], &key, None, &meta).is_some());
        assert!(registry.reserve_session([1; 32], &other, None, &meta).is_some());
        assert!(registry.reserve_session([1; 32], &key, Some("work"), &meta).is_some());
        drop(first);
        assert!(registry.reserve_session([1; 32], &key, None, &meta).is_some());
    }

    /// An answer that still waits for a slow client is not over, whatever it ends with: nobody can
    /// end its run to make room, and the calls are known when the client gets them.
    #[tokio::test]
    async fn a_run_can_be_ended_for_another_only_once_its_answer_is_out() {
        for calls in [parked(), vec![]] {
            let registry = Registry::default();
            let h = handle("haiku", Some("a"));
            *h.parked() = None;
            registry.insert_run(&h, None);
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(Event::Text("full".into())).unwrap();
            let tokens = Tokens { usage: Usage::default(), at: 0, payer: None };
            let delivery = h.send_event(&tx, Event::ToolCalls(vec![], tokens), || registry.wait_with(&h, &calls));
            tokio::pin!(delivery);
            tokio::select! {
                biased;
                _ = &mut delivery => panic!("response had no capacity"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(registry.evict_parked(None), 0);
            assert!(registry.evict_longest_parked(Some(&Secret::new("a".into()))).is_none());
            assert!(registry.by_call("call_a").is_none());
            assert!(matches!(rx.recv().await, Some(Event::Text(_))));
            assert_eq!(delivery.await, None);
            assert!(matches!(rx.recv().await, Some(Event::ToolCalls(..))));
            assert_eq!(registry.by_call("call_a").is_some(), !calls.is_empty());
            assert_eq!(registry.evict_parked(None), 1);
            assert!(!registry.add_calls(&calls, &h), "it cannot come back");
        }
    }

    #[test]
    fn global_capacity_reclaims_completed_sessions_before_pending_tools() {
        let registry = Registry::default();
        let key = Secret::new("a".into());
        let pending = handle("haiku", Some("a"));
        let idle = handle("haiku", Some("b"));
        idle.parked().as_mut().unwrap().calls.clear();
        registry.insert_run(&pending, None);
        registry.insert_run(&idle, None);
        assert!(registry.evict_longest_parked(Some(&key)).is_some());
        assert!(idle.evicted.load(Ordering::SeqCst));
        assert!(pending.parked().is_some());
        assert!(registry.evict_longest_parked(Some(&Secret::new("b".into()))).is_none());
        assert!(pending.parked().is_some());
    }

    #[tokio::test]
    async fn a_turn_queued_just_as_the_actor_exits_is_not_accepted() {
        let registry = Registry::default();
        let mut h = handle("haiku", Some("a"));
        let (tx, mut rx) = mpsc::channel(1);
        Arc::get_mut(&mut h).unwrap().follow_tx = tx;
        let (sink, _events) = mpsc::channel(1);
        let req = ChatRequest::new("haiku", vec![]);
        let payer = Payer::new(&Arc::new(crate::state::tests::state()), &h.meta, "haiku");
        let send = send_turn(&registry, &h, "next".into(), &req, payer, sink);
        let (accepted, ()) = tokio::join!(send, async move { drop(rx.recv().await) });
        assert!(accepted.is_err());
    }

    #[test]
    fn a_fresh_run_can_start_only_with_a_folder_a_place_and_a_slot() {
        let state = Arc::new(crate::state::tests::state());
        let max = state.limits().max_runs;
        let check =
            |key, account: Option<&crate::config::ClaudeAccount>| can_start(&state, key, account, (false, None));
        assert_eq!(check(None, None), Ok(()));
        for error in [StartError::AgyInputTooLong, StartError::AgyReplayTooLong, StartError::CodexInputTooLong] {
            assert_eq!(can_start(&state, None, None, (false, Some(error))), Err(error));
        }

        let mut account = crate::config::ClaudeAccount { name: "work".into(), keys: vec![], dir: std::env::temp_dir() };
        assert_eq!(check(None, Some(&account)), Ok(()));
        account.dir.push("model-gateway-no-such-folder");
        assert_eq!(check(None, Some(&account)), Err(StartError::Cli));

        // One run at work and one that waits: only the first counts against the key's limit.
        let (busy, waiting) = (handle("haiku", None), handle("haiku", None));
        *busy.parked() = None;
        state.registry.insert_run(&busy, None);
        state.registry.insert_run(&waiting, None);
        assert_eq!(check(Some(("k1", 2)), None), Ok(()));
        assert_eq!(check(Some(("k1", 1)), None), Err(StartError::KeyBusy));
        assert_eq!(check(Some(("other", 1)), None), Ok(()));
        state.registry.inner().leave(&busy);
        assert_eq!(check(Some(("k1", 1)), None), Ok(()), "it is on its way out");

        let mut slots: Vec<_> = std::iter::from_fn(|| state.slots.clone().try_acquire_owned().ok()).collect();
        assert_eq!(check(None, None), Ok(()), "a run that ends gives its slot");
        state.resize_slots(max, max - 1);
        assert_eq!(check(None, None), Err(StartError::Busy));
        drop(slots.pop());
        assert_eq!(check(None, None), Ok(()), "there is a free one");

        state.public.set(false).unwrap();
        assert_eq!(can_start(&state, None, None, (true, None)), Err(StartError::PublicOff));
        assert_eq!(check(None, None), Ok(()), "a direct request is not touched");
        state.draining.store(true, Ordering::SeqCst);
        assert_eq!(check(None, None), Err(StartError::Draining));
    }

    /// A run started on Chat whose follow-up came on Messages: the last event of that answer,
    /// left in the channel or read, is counted once and under Messages.
    #[tokio::test]
    async fn the_last_event_is_counted_once_on_the_route_it_answers_read_or_not() {
        let usage = Usage { input: 5, output: 7, ..Usage::default() };
        for read in [false, true] {
            for calls in [false, true] {
                let state = Arc::new(crate::state::tests::state());
                let mut h = handle("haiku", Some("a"));
                let (tx, mut follow_ups) = mpsc::channel(1);
                Arc::get_mut(&mut h).unwrap().follow_tx = tx;
                let meta = RunMeta { route: "messages", ..h.meta.clone() };
                let (sink, mut events) = mpsc::channel(1);
                let req = ChatRequest::new("haiku", vec![]);
                assert!(resume(&h, vec![], None, &req, Payer::new(&state, &meta, "haiku"), sink).await);
                let follow = follow_ups.recv().await.unwrap();
                let tokens = follow.payer.tokens(usage);
                let last = if calls { Event::ToolCalls(vec![], tokens) } else { Event::Done(tokens, Finish::Stop) };
                assert_eq!(h.send_event(&follow.sink, last, || ()).await, None);
                let rows = || state.history.lock().unwrap().summary(1, crate::keys::now())["by_route"].clone();
                assert_eq!(rows(), serde_json::json!([]), "nothing is counted while the event waits");
                if read {
                    let (Some(Event::Done(tokens, _)) | Some(Event::ToolCalls(_, tokens))) = events.recv().await else {
                        panic!("the last event")
                    };
                    // The response counts what it takes, as `server::Meter` does.
                    let taken = tokens.take();
                    assert_eq!(rows(), serde_json::json!([]));
                    follow.payer.count(&taken);
                }
                drop(events);
                let rows = rows();
                assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
                assert_eq!(
                    (&rows[0]["name"], &rows[0]["input"], &rows[0]["output"]),
                    (&"messages".into(), &5.into(), &7.into())
                );
            }
        }
    }

    #[test]
    fn the_status_names_runs_without_content_and_controls_them() {
        let registry = Registry::default();
        let a = handle("haiku", None);
        registry.insert_run(&a, None);
        let b = handle("sonnet", None);
        *b.parked() = None;
        registry.insert_run(&b, None);
        let list = registry.snapshot();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].model, "haiku");
        assert!(list[0].parked_secs.is_some() && list[1].parked_secs.is_none());
        assert!(!list[0].idle && !list[1].idle, "one waits for a tool result, the other works");
        a.parked().as_mut().unwrap().calls.clear();
        assert!(a.info().idle && a.info().parked_secs.is_some(), "no call is open: only its session is kept");
        assert_eq!(list[0].id.len(), 8);
        assert_eq!(registry.count_for_key("k1"), 2);
        assert!(!registry.cancel("ab"), "too short a name");
        assert!(registry.cancel(&b.run_id[..8]));
        assert_eq!(registry.evict_parked(None), 1);
        assert_eq!(registry.evict_parked(None), 0);
        assert!(a.evicted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn lines_are_read_with_a_bound() {
        let input: &[u8] = b"short\r\nexactly10!\nthis one is far too long\nok\nlast";
        let mut reader = LineReader::new(input, 11);
        let mut seen = Vec::new();
        loop {
            match reader.next_line().await {
                Line::Text(t) => seen.push(t),
                Line::TooLong => {
                    seen.push("(too long)".into());
                    break;
                }
                Line::End => break,
            }
        }
        assert_eq!(seen, ["short", "exactly10!", "(too long)"]);
        let input: &[u8] = b"a\nb";
        let mut reader = LineReader::new(input, 100);
        assert!(matches!(reader.next_line().await, Line::Text(t) if t == "a"));
        assert!(matches!(reader.next_line().await, Line::Text(t) if t == "b"));
        assert!(matches!(reader.next_line().await, Line::End));
    }

    #[test]
    fn an_evicted_run_is_evicted_once_and_its_follow_up_starts_afresh() {
        let registry = Registry::default();
        let older = handle("haiku", None);
        registry.insert_run(&older, None);
        std::thread::sleep(Duration::from_millis(5));
        let newer = handle("haiku", None);
        // Both wait for tools. An empty call list now denotes a completed session.
        *newer.parked() = Some(Parked { calls: parked(), since: Instant::now() });
        registry.insert_run(&newer, None);
        // The first eviction takes the longest parked run, the second the other one, the third
        // finds nothing: never the same run twice.
        assert!(registry.evict_longest_parked(None).is_some());
        assert!(older.evicted.load(Ordering::SeqCst) && older.parked().is_none());
        assert!(!newer.evicted.load(Ordering::SeqCst));
        assert!(registry.evict_longest_parked(None).is_some());
        assert!(newer.evicted.load(Ordering::SeqCst));
        assert!(registry.evict_longest_parked(None).is_none());
        // The eviction gave up the run's call ids: its follow-up starts a fresh run.
        let ok = results(&[("call_a", "A"), ("call_b", "B")]);
        let evicted = handle("haiku", None);
        registry.insert_run(&evicted, None);
        registry.add_calls(&parked(), &evicted);
        assert!(registry.evict_longest_parked(None).is_some());
        assert!(matches!(continuation(&registry, &ok, "haiku", None), Continuation::Fresh));
        // A follow-up that found the run just before the eviction took its parked turn (the ids
        // still known, the turn gone) is not refused either.
        let raced = handle("haiku", None);
        registry.add_calls(&parked(), &raced);
        raced.parked().take();
        raced.evicted.store(true, Ordering::SeqCst);
        assert!(matches!(continuation(&registry, &ok, "haiku", None), Continuation::Fresh));
        // Without an eviction, the loser of two follow-ups is refused as before.
        let twice = handle("haiku", None);
        registry.add_calls(&parked(), &twice);
        twice.parked().take();
        assert!(matches!(continuation(&registry, &ok, "haiku", None), Continuation::Refuse));
    }

    #[test]
    fn stale_lookup_cannot_claim_or_abandon_a_later_round() {
        let registry = Registry::default();
        let h = handle("haiku", None);
        registry.insert_run(&h, None);
        // The caller looked up the old round, but the actor has since parked the next one.
        let old = parked();
        let mut new = old.clone();
        new[0].gateway_id = "call_next".into();
        let results = results(&[("call_a", "A")]);
        registry.add_calls(&old, &h);
        *h.parked() = Some(Parked { calls: new.clone(), since: Instant::now() });
        assert!(abandon(&registry, &results, None).is_none());
        assert!(matches!(continuation(&registry, &results, "haiku", None), Continuation::Refuse));
        assert_eq!(h.parked().as_ref().unwrap().calls, new);
    }

    #[test]
    fn continuation_rules() {
        let registry = Registry::default();
        let ok = results(&[("call_a", "A"), ("call_b", "B")]);
        // Nothing known: a fresh run.
        assert!(matches!(continuation(&registry, &ok, "haiku", None), Continuation::Fresh));
        assert!(matches!(continuation(&registry, &[], "haiku", None), Continuation::Fresh));

        let h = handle("haiku", Some("k"));
        registry.insert_run(&h, None);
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

        // Another key (or none) with this run's call ids: they name nothing to it. Its request
        // starts a fresh run, and the run is neither ended nor taken: it still waits, with its
        // ids, and its own key continues it.
        let h = handle("haiku", Some("k"));
        registry.add_calls(&parked(), &h);
        let other = Secret::new("other".into());
        let mixed = results(&[("call_a", "A"), ("call_zzz", "B")]);
        for theirs in [Some(&other), None] {
            assert!(matches!(continuation(&registry, &ok, "haiku", theirs), Continuation::Fresh));
            assert!(matches!(continuation(&registry, &ok, "opus", theirs), Continuation::Fresh));
            assert!(matches!(continuation(&registry, &mixed, "haiku", theirs), Continuation::Fresh));
            assert!(abandon(&registry, &ok, theirs).is_none());
            assert!(registry.waiting("call_a", theirs).is_none());
        }
        assert!(h.parked().is_some() && !h.evicted.load(Ordering::SeqCst));
        assert!(registry.waiting("call_a", Some(&key)).is_some());
        assert!(matches!(continuation(&registry, &ok, "haiku", Some(&key)), Continuation::Continue(..)));

        // One id missing, one unknown: refused.
        let h = handle("haiku", None);
        registry.add_calls(&parked(), &h);
        let partial = results(&[("call_a", "A"), ("call_zzz", "B")]);
        assert!(matches!(continuation(&registry, &partial, "haiku", None), Continuation::Refuse));
    }

    /// Two copies of a request with several calls, at the same moment: one goes on in the run, and
    /// the other does not end it.
    #[test]
    fn a_copy_of_a_request_does_not_end_the_run_that_took_it() {
        let ok = results(&[("call_a", "A"), ("call_b", "B")]);
        for round in 0..3000 {
            let registry = Registry::default();
            let h = handle("haiku", None);
            registry.insert_run(&h, None);
            registry.add_calls(&parked(), &h);
            let start = std::sync::Barrier::new(2);
            let ask = || {
                start.wait();
                matches!(continuation(&registry, &ok, "haiku", None), Continuation::Continue(..))
            };
            let went_on = std::thread::scope(|scope| {
                let other = scope.spawn(ask);
                [ask(), other.join().unwrap()]
            });
            assert!(went_on[0] != went_on[1] && !registry.is_leaving(&h), "round {round}: {went_on:?}");
        }
    }

    #[test]
    fn evicts_the_longest_parked_run_of_the_same_key() {
        let registry = Registry::default();
        let mine = handle("haiku", Some("k"));
        let theirs = handle("haiku", Some("other"));
        registry.insert_run(&mine, None);
        registry.insert_run(&theirs, None);
        let key = Secret::new("k".into());
        assert!(registry.evict_longest_parked(Some(&key)).is_some());
        let stranger = Secret::new("nobody".into());
        assert!(registry.evict_longest_parked(Some(&stranger)).is_none());
        // A run that is not waiting for results is never evicted.
        mine.parked().take();
        theirs.parked().take();
        assert!(registry.evict_longest_parked(Some(&key)).is_none());
    }

    #[test]
    fn a_keys_places_are_counted_with_the_runs_being_started() {
        let registry = Registry::default();
        let run = handle("haiku", Some("k"));
        registry.insert_run(&run, None);
        // The key `k1` (see `handle`) has one run: with a cap of 2 there is one more place, and
        // it is gone as soon as it is taken, before any run is registered for it.
        let place = registry.inner().take_place("k1", 2);
        assert!(place.is_some());
        assert!(registry.inner().take_place("k1", 2).is_none(), "a start in progress counts");
        assert!(registry.inner().take_place("other", 1).is_some(), "another key has its own places");
        drop(place);
        assert!(registry.inner().take_place("k1", 2).is_some(), "a failed start gives its place back");
        assert_eq!(registry.inner().places_of("k1"), 1);
        // Only this key's own waiting run is ended for it, never another key's.
        let theirs = handle("haiku", Some("x"));
        let mut meta = theirs.meta.clone();
        meta.key_id = Some("k2".into());
        let theirs = Arc::new(RunHandle {
            known_model: true,
            effort_used: "default".into(),
            conversation: Mutex::new(None),
            account: None,
            run_id: "r-theirs".into(),
            pass: Pass::first(Secret::new("s".into())),
            model: "haiku".into(),
            key: None,
            tools: vec![],
            mcp_tx: mpsc::channel(1).0,
            terminal_tools: None,
            long_results: None,
            mcp_body_limit: Limits::default().max_body + 64 * 1024,
            follow_tx: mpsc::channel(1).0,
            parked: Mutex::new(Some(Parked { calls: vec![], since: Instant::now() })),
            agy_replay_too_long: AtomicBool::new(false),
            retries: Mutex::default(),
            takes_words: AtomicBool::new(true),
            abort: Notify::new(),
            evict: Notify::new(),
            evicted: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            meta,
            started: Instant::now(),
        });
        registry.insert_run(&theirs, None);
        assert!(registry.evict_longest_parked_of("nobody", true, |_| true).is_none());
        assert!(registry.evict_longest_parked_of("k1", true, |_| true).is_some(), "its own waiting run");
        assert!(run.evicted.load(Ordering::SeqCst));
        assert!(theirs.parked().is_some() && !theirs.evicted.load(Ordering::SeqCst));
        assert!(registry.evict_longest_parked_of("k1", true, |_| true).is_none(), "nothing of k1 waits any more");
        assert_eq!(registry.parked_count(), 1);
    }

    #[test]
    fn only_public_runs_are_cancelled_with_the_switch() {
        let registry = Registry::default();
        let direct = handle("haiku", None);
        registry.insert_run(&direct, None);
        let public = |id: &str| {
            let h = handle("haiku", None);
            let meta = RunMeta { public: true, ..h.meta.clone() };
            let run = Arc::new(RunHandle {
                known_model: true,
                effort_used: "default".into(),
                conversation: Mutex::new(None),
                account: None,
                run_id: id.into(),
                pass: Pass::first(Secret::new("s".into())),
                model: "haiku".into(),
                key: None,
                tools: vec![],
                mcp_tx: mpsc::channel(1).0,
                terminal_tools: None,
                long_results: None,
                mcp_body_limit: Limits::default().max_body + 64 * 1024,
                follow_tx: mpsc::channel(1).0,
                parked: Mutex::new(None),
                agy_replay_too_long: AtomicBool::new(false),
                retries: Mutex::default(),
                takes_words: AtomicBool::new(true),
                abort: Notify::new(),
                evict: Notify::new(),
                evicted: AtomicBool::new(false),
                cancelled: AtomicBool::new(false),
                meta,
                started: Instant::now(),
            });
            registry.insert_run(&run, None);
            run
        };
        let (a, b) = (public("public-a"), public("public-b"));
        assert_eq!(registry.public_count(), 2);
        assert_eq!(registry.cancel_public(), 2);
        // The two public runs were told to end (the notice is waiting for them); the direct one was not.
        let told = |h: &Arc<RunHandle>| {
            use std::future::Future;
            let mut notified = std::pin::pin!(h.abort.notified());
            let waker = std::task::Waker::noop();
            notified.as_mut().poll(&mut std::task::Context::from_waker(waker)).is_ready()
        };
        assert!(told(&a) && told(&b));
        assert!(!told(&direct));
        let empty = Registry::default();
        assert_eq!((empty.public_count(), empty.cancel_public()), (0, 0));
    }

    /// The only place of a key and the only slot, both a waiting run's: the request it is ended
    /// for has them from then on, whoever asks while the run is leaving, and gives them back
    /// when it fails or is cancelled.
    #[tokio::test]
    async fn what_a_replaced_run_held_goes_to_its_successor_alone() {
        for cancelled in [None, Some("before the run is gone"), Some("with the slot unread")] {
            let mut config = crate::state::tests::config();
            config.limits.max_runs = 1;
            config.claude = std::env::temp_dir().join("model-gateway-no-such-cli");
            let state = Arc::new(crate::state::tests::state_with(config));
            let slot = Slot::new(&state, state.slots.clone().try_acquire_owned().unwrap());
            let old = handle("haiku", Some("a"));
            state.registry.insert_run(&old, None);
            state.registry.add_calls(&parked(), &old);
            let (key, req) = (Secret::new("a".into()), ChatRequest::new("haiku", vec![]));
            let ask = |room_coming| {
                let options = StartOptions { room_coming, ..Default::default() };
                start(&state, &req, Some(key.clone()), mpsc::channel(1).0, old.meta.clone(), Some(1), options)
            };
            let room = abandon(&state.registry, &results(&[("call_a", "A")]), Some(&key));
            let mut successor = Box::pin(ask(room));
            tokio::select! {
                biased;
                _ = &mut successor => panic!("the run's process is not gone"),
                _ = std::future::ready(()) => {}
            }
            state.registry.remove_run(&old);
            assert_eq!(ask(Default::default()).await.err(), Some(StartError::KeyBusy), "the place is taken");
            assert_eq!(state.slots.available_permits(), 0);
            match cancelled {
                Some("before the run is gone") => {
                    drop(successor);
                    state.registry.release(&old.run_id, slot);
                }
                Some(_) => {
                    state.registry.release(&old.run_id, slot);
                    assert_eq!(state.slots.available_permits(), 0, "it is the successor's");
                    drop(successor);
                }
                None => {
                    state.registry.release(&old.run_id, slot);
                    assert_eq!(successor.await.err(), Some(StartError::Cli));
                }
            }
            assert_eq!(state.slots.available_permits(), 1, "{cancelled:?}");
            let inner = state.registry.inner();
            assert_eq!(inner.places_of("k1"), 0, "{cancelled:?}");
            assert!(inner.held.is_empty() && inner.runs.is_empty());
        }
    }

    /// Another key's idle session gives its slot, never its place among its own key's runs. A
    /// limit lowered meanwhile holds for the successor too.
    #[tokio::test]
    async fn a_place_goes_only_to_the_same_key_and_never_over_its_limit() {
        let state = Arc::new(crate::state::tests::state());
        let (first, second) = (handle("haiku", Some("a")), handle("haiku", Some("a")));
        state.registry.insert_run(&first, None);
        state.registry.insert_run(&second, None);
        let places = || state.registry.inner().places_of("k1");
        first.parked().as_mut().unwrap().calls.clear();
        let slot_only = state.registry.evict_longest_parked(Some(&Secret::new("b".into()))).unwrap();
        assert!(slot_only.place.is_none() && slot_only.slot.is_some());
        assert_eq!(places(), 2, "the run still has its place");
        let gone = |run: &Arc<RunHandle>| {
            state.registry.remove_run(run);
            state.registry.release(&run.run_id, Slot::new(&state, state.slots.clone().try_acquire_owned().unwrap()));
        };
        gone(&first);
        assert_eq!(places(), 1);

        *first.parked() = Some(Parked { calls: parked(), since: Instant::now() });
        first.evicted.store(false, Ordering::SeqCst);
        state.registry.insert_run(&first, None);
        let mut inherited = state.registry.evict_longest_parked_of("k1", true, |_| true).unwrap();
        assert_eq!(places(), 2, "the successor counts and the run does not");
        // The limit is 1 by now: the other waiting run goes as well before the place is used.
        let admission = admission(&state);
        let own = inherited.place.take();
        let mut place = Box::pin(place_for(&admission, ("k1", 1), None, own, Some(&mut inherited.slot)));
        tokio::select! {
            biased;
            _ = &mut place => panic!("two runs under a limit of one"),
            _ = std::future::ready(()) => {}
        }
        assert!(first.evicted.load(Ordering::SeqCst) && second.evicted.load(Ordering::SeqCst));
        gone(&first);
        gone(&second);
        let place = place.await.unwrap();
        assert_eq!(places(), 1);
        drop(place);
        assert_eq!(places(), 0);
    }

    /// A run whose answer is out makes a request wait; without one it is refused at once.
    #[tokio::test]
    async fn a_request_waits_only_while_a_run_is_ending() {
        let mut config = crate::state::tests::config();
        config.limits.max_runs = 1;
        let state = Arc::new(crate::state::tests::state_with(config));
        let slot = Slot::new(&state, state.slots.clone().try_acquire_owned().unwrap());
        let run = handle("haiku", Some("a"));
        *run.parked() = None;
        state.registry.insert_run(&run, None);
        let admission = admission(&state);
        assert!(place_for(&admission, ("k1", 1), None, None, None).await.is_err());
        assert!(slot_for(&admission, None, None).await.is_err());
        state.registry.inner().leave(&run);
        assert_eq!(room_for(&state, Some(("k1", 1)), None), Ok(()));
        let wait = async {
            let place = place_for(&admission, ("k1", 1), None, None, None).await.unwrap();
            (place, slot_for(&admission, None, None).await.unwrap())
        };
        let end = async {
            tokio::task::yield_now().await;
            state.registry.remove_run(&run);
            tokio::task::yield_now().await;
            assert_eq!(state.slots.available_permits(), 0);
            assert_eq!(state.registry.inner().places_of("k1"), 1, "its process is not gone: it still counts");
            state.registry.release(&run.run_id, slot);
        };
        let ((place, slot), ()) = tokio::join!(wait, end);
        assert_eq!((state.slots.available_permits(), state.registry.inner().places_of("k1")), (0, 1));
        drop((place, slot));
        assert_eq!((state.slots.available_permits(), state.registry.inner().places_of("k1")), (1, 0));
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
