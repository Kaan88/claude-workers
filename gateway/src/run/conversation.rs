//! Store digests of the normalized conversation, never a second copy of the
//! full conversation in an idle run.
use super::*;
use crate::openai::{CallIn, ChatRequest, Message};
use sha2::{Digest, Sha256};

type Hash = [u8; 32];

#[derive(Debug, Clone, PartialEq)]
struct Stamp {
    role: &'static str,
    hash: Hash,
}

fn role(message: &Message) -> &'static str {
    match message {
        Message::Assistant { .. } => "assistant",
        Message::User(_) => "user",
        Message::Tool { .. } => "tool",
        Message::System(_) => "system",
    }
}

// Clients reserialize arguments (a string in Chat, an object in Messages) and
// may trim an assistant's final newline. Normalize only what we hash.
fn call_hash(call: &CallIn) -> Option<Hash> {
    let mut normalized = call.clone();
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&call.arguments) {
        value.sort_all_objects();
        normalized.arguments = value.to_string();
    }
    Some(Sha256::digest(serde_json::to_vec(&normalized).ok()?).into())
}

fn stamp(message: &Message) -> Option<Stamp> {
    let hash = if let Message::Assistant { text, calls } = message {
        // Fixed-size fields: a text digest followed by the ordered call digests.
        let mut digest = Sha256::new().chain_update(Sha256::digest(text.trim_end()));
        for call in calls {
            digest.update(call_hash(call)?);
        }
        digest.finalize().into()
    } else {
        // User content and tool results include image media types, data and order in their
        // serialized forms. The idle thread stores only this digest of the message.
        Sha256::digest(serde_json::to_vec(message).ok()?).into()
    };
    Some(Stamp { role: role(message), hash })
}

fn history(messages: &[Message]) -> Option<Vec<Stamp>> {
    messages.iter().map(stamp).collect()
}

// Only the current multi-call turn may be shortened by a client's call cap.
// An omitted call must also be absent from the results. Compare the remaining
// ids, names, arguments and order, and still require the same assistant text.
#[derive(Debug, Clone)]
struct Pending {
    text: Hash,
    calls: Vec<(String, Hash)>,
}

impl Pending {
    fn matches(&self, message: &Message, results: &[ToolOut]) -> bool {
        let Message::Assistant { text, calls } = message else { return false };
        if calls.len() >= self.calls.len() || Hash::from(Sha256::digest(text.trim_end())) != self.text {
            return false;
        }
        self.calls
            .iter()
            .filter(|(id, _)| calls.iter().any(|c| c.id == *id) || results.iter().any(|r| r.id == *id))
            .map(|(_, hash)| Some(*hash))
            .eq(calls.iter().map(call_hash))
    }
}

/// The text of the attached response in the form its client gets (`server::whole` and
/// `server::stream` take a fence off JSON): what the client sends back is compared with it.
#[derive(Debug)]
pub(super) struct Sent {
    whole_json: bool,
    followup: bool,
    fence: Option<openai::FenceFilter>,
    text: String,
}

impl Sent {
    pub(super) fn new(req: &ChatRequest) -> Self {
        let json = req.format.is_some();
        Self {
            whole_json: json && !req.stream,
            followup: openai::tool_followup_boundary(&req.messages).is_some(),
            fence: (json && req.stream).then(Default::default),
            text: String::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.text.len()
    }

    pub(super) fn push(&mut self, text: &str) {
        match &mut self.fence {
            Some(fence) => self.text.push_str(&fence.push(text)),
            None => self.text.push_str(text),
        }
    }

    pub(super) fn take(&mut self, calls: bool) -> String {
        let mut text = std::mem::take(&mut self.text);
        if let Some(fence) = &mut self.fence {
            text.push_str(&fence.flush());
        } else if self.whole_json {
            text = if calls || self.followup { openai::FenceFilter::whole(&text) } else { openai::json_answer(&text) };
        }
        text
    }
}

pub(crate) enum Restart {
    Model,
    Tools,
    Options,
    History(usize, &'static str),
    NewTurn,
    MissingResults,
}

impl Restart {
    pub(crate) fn log(self) {
        self.log_with("run restart");
    }

    pub(crate) fn log_refused(self) {
        self.log_with("run restart refused");
    }

    pub(super) fn log_recovery_refused(self) {
        self.log_with("Antigravity recovery refused");
    }

    fn log_with(self, action: &'static str) {
        let why = match self {
            Self::Model => "model changed",
            Self::Tools => "tools changed",
            Self::Options => "settings changed",
            Self::NewTurn => "new user turn after tool results",
            Self::MissingResults => "new request without pending results",
            Self::History(index, role) => {
                log::line(format_args!("{action}: history changed at index {index} ({role})"));
                return;
            }
        };
        log::line(format_args!("{action}: {why}"));
    }
}

// Only the tool definitions are a set. Call and message order remain significant.
fn same_tools(left: &[ToolDef], right: &[&ToolDef]) -> bool {
    left.len() == right.len() && left.iter().all(|tool| right.contains(&tool))
}

/// What an AGY process is started with, the choice of tools its system prompt asks for included.
/// Stop sequences, the token limit and parallel calls are the gateway's own work: each request's
/// hold for its answer.
fn agy_options(req: &ChatRequest, limits: &Limits, choice: &openai::Choice) -> Option<Hash> {
    let mut tools: Vec<_> = req.all_tools().collect();
    tools.sort_by_key(|t| &t.name);
    let settings = (&req.model, &req.effort, req.notes_with(choice), limits.client_note, &req.assistant_prefill, tools);
    Some(Sha256::digest(serde_json::to_vec(&settings).ok()?).into())
}

#[derive(Debug, Clone)]
pub(super) struct Conversation {
    id: Option<Hash>,
    agy: bool,
    options: Hash,
    choice: openai::Choice,
    model: String,
    history: Option<Vec<Stamp>>,
    pending: Option<Pending>,
    pub(super) idle: bool,
    pub(super) reusable: bool,
}

fn request_options(req: &ChatRequest) -> impl std::fmt::Debug + '_ {
    (
        &req.model,
        &req.effort,
        &req.thinking,
        &req.max_tokens,
        &req.stop,
        req.notes(),
        req.parallel_calls,
        &req.assistant_prefill,
    )
}

fn options(req: &ChatRequest, limits: &Limits) -> Hash {
    // Only the limits that shape the prompt or the generation: the others end no kept session.
    let settings = (
        request_options(req),
        limits.output_tokens,
        limits.ignore_max_tokens_from,
        limits.client_note,
        limits.thinking,
    );
    Sha256::digest(format!("{settings:?}")).into()
}

/// Includes the original tool result IDs and normalized history, but not the stream flag:
/// the retry can render the same answer in either transport.
pub(crate) fn followup_id(req: &ChatRequest, model: &str, echo: Option<&crate::responses::Echo>) -> Option<Hash> {
    openai::tool_followup_boundary(&req.messages)?;
    // Chat's usage-chunk flag is stream-only, so it is also a presentation choice.
    let options = (request_options(req), model, req.show_thinking);
    let tools = serde_json::to_vec(&(&req.tools, &req.others, echo.map(|e| &e.fields))).ok()?;
    let mut digest =
        Sha256::new().chain_update(Sha256::digest(format!("{options:?}"))).chain_update(Sha256::digest(tools));
    for message in &req.messages {
        let stamp = stamp(message)?;
        digest.update(Sha256::digest(stamp.role));
        digest.update(stamp.hash);
    }
    Some(digest.finalize().into())
}

impl Conversation {
    pub(super) fn new(id: Option<Hash>, req: &ChatRequest, limits: &Limits, backend: Backend) -> Option<Self> {
        let agy = backend == Backend::Agy;
        let options = if agy {
            // Even a one-off run needs a digest while waiting for tool results.
            agy_options(req, limits, &req.choice)?
        } else {
            id?;
            options(req, limits)
        };
        Some(Self {
            id,
            agy,
            options,
            choice: req.choice.clone(),
            model: req.model.clone(),
            history: history(&req.messages),
            pending: None,
            idle: false,
            reusable: true,
        })
    }

    fn difference(&self, earlier: &[Message], results: &[ToolOut]) -> Option<Restart> {
        let Some(saved) = &self.history else { return Some(Restart::Options) };
        for (index, (old, new)) in saved.iter().zip(earlier).enumerate() {
            if stamp(new).as_ref() != Some(old) {
                if !results.is_empty()
                    && index + 1 == saved.len()
                    && saved.len() == earlier.len()
                    && self.pending.as_ref().is_some_and(|p| p.matches(new, results))
                {
                    return None;
                }
                return Some(Restart::History(index, role(new)));
            }
        }
        if let Some(extra) = earlier.get(saved.len()) {
            return Some(Restart::History(saved.len(), role(extra)));
        }
        saved.get(earlier.len()).map(|missing| Restart::History(earlier.len(), missing.role))
    }

    fn append(&mut self, messages: &[Message]) {
        if let Some(saved) = &mut self.history {
            for message in messages {
                let Some(digest) = stamp(message) else {
                    self.history = None;
                    return;
                };
                saved.push(digest);
            }
        }
    }

    fn next_change(&self, req: &ChatRequest, limits: &Limits, tools: &[ToolDef]) -> Option<Restart> {
        // After a summary request, Switch can replay the completed tool round.
        // There is no new user message to strip from that history.
        let earlier = match req.messages.split_last() {
            Some((Message::User(_), earlier)) => earlier,
            _ => &req.messages,
        };
        if self.model != req.model {
            Some(Restart::Model)
        } else if tools != req.tools {
            Some(Restart::Tools)
        } else if let Some(reason) = self.difference(earlier, &[]) {
            Some(reason)
        } else {
            (req.assistant_prefill.is_some() || self.options != options(req, limits)).then_some(Restart::Options)
        }
    }

    pub(super) fn tool_history(&mut self, req: &ChatRequest) {
        let Some(mut first) = openai::tool_followup_boundary(&req.messages) else {
            self.history = None;
            return;
        };
        if self.pending.take().is_some() && first > 0 {
            // The client may have retained only part of the multi-call message.
            first -= 1;
            if let Some(history) = &mut self.history {
                history.truncate(first);
            }
        }
        self.append(&req.messages[first..]);
    }

    pub(super) fn session(&self) -> Option<Hash> {
        self.id
    }

    pub(super) fn agy_tool_change(&self, req: &ChatRequest, limits: &Limits, results: &[ToolOut]) -> Option<Restart> {
        if self.model != req.model {
            return Some(Restart::Model);
        }
        let end = match openai::tool_followup_boundary(&req.messages) {
            Some(end) => end,
            None => return Some(Restart::Options),
        };
        if let Some(reason) = self.difference(&req.messages[..end], results) {
            return Some(reason);
        }
        // A trailing system message needs a different agent definition.
        if let Some(i) = req.messages[end..].iter().position(|m| matches!(m, Message::System(_))) {
            return Some(Restart::History(end + i, "system"));
        }
        // auto can ask for less than the process was told; never let the request ask for more.
        let asks_more = req.choice != self.choice && req.choice != openai::Choice::Auto;
        (!self.reusable || asks_more || Some(self.options) != agy_options(req, limits, &self.choice))
            .then_some(Restart::Options)
    }

    pub(super) fn agy_matches(&self, req: &ChatRequest, limits: &Limits) -> bool {
        let Some((Message::User(user), earlier)) = req.messages.split_last() else { return false };
        (!user.text().trim().is_empty() || user.images() > 0)
            && req.assistant_prefill.is_none()
            && self.reusable
            && Some(self.options) == agy_options(req, limits, &req.choice)
            && self.difference(earlier, &[]).is_none()
    }
    pub(super) fn assistant(&mut self, text: String, calls: &[OutCall]) {
        let calls: Vec<_> = calls
            .iter()
            .map(|c| CallIn { id: c.id.clone(), name: c.name.clone(), arguments: c.arguments.clone() })
            .collect();
        if calls.len() > 1 {
            self.pending = calls
                .iter()
                .map(|c| Some((c.id.clone(), call_hash(c)?)))
                .collect::<Option<Vec<_>>>()
                .map(|calls| Pending { text: Sha256::digest(text.trim_end()).into(), calls });
        }
        self.append(&[Message::Assistant { text, calls }]);
    }
}

impl RunHandle {
    pub(super) fn conversation(&self) -> MutexGuard<'_, Option<Conversation>> {
        self.conversation.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn session_matches(&self, id: Option<Hash>, meta: &RunMeta) -> bool {
        self.conversation().as_ref().and_then(|s| s.id) == id
            && (id.is_none() || (self.meta.public == meta.public && self.meta.route == meta.route))
    }
    pub(crate) fn tool_change(&self, req: &ChatRequest, limits: &Limits, results: &[ToolOut]) -> Option<Restart> {
        // None for a run of Claude or Codex without a session: `continuation` judges it.
        let c = self.conversation().clone()?;
        if self.model != req.model {
            return Some(Restart::Model);
        }
        let same = self.tools == req.tools
            || c.agy && !req.tools.is_empty() && same_tools(&self.tools, &req.all_tools().collect::<Vec<_>>());
        if !same {
            return Some(Restart::Tools);
        }
        let Some(end) = openai::tool_followup_boundary(&req.messages) else {
            return Some(Restart::Options);
        };
        if c.agy {
            c.agy_tool_change(req, limits, results)
        } else {
            c.difference(&req.messages[..end], results)
        }
    }
    /// A run of the Antigravity CLI.
    pub(crate) fn is_agy(&self) -> bool {
        self.conversation().as_ref().is_some_and(|c| c.agy)
    }

    pub(crate) fn tool_history(&self, req: &ChatRequest, limits: &Limits, agy_replay_too_long: bool) {
        let mut guard = self.conversation();
        let Some(c) = guard.as_mut() else { return };
        if c.agy {
            self.agy_replay_too_long.store(agy_replay_too_long, Ordering::SeqCst);
        } else if options(req, limits) != c.options {
            // Keep comparing later tool rounds even though a new user turn must start fresh.
            c.reusable = false;
        }
        c.tool_history(req);
    }
}

pub(crate) fn session_id(value: &str) -> Option<Hash> {
    ((1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        .then(|| Sha256::digest(value).into())
}

pub(crate) enum Next {
    /// With what the run that was ended for it held, if there was one.
    New(Option<Inherited>),
    Busy,
    Reuse(Arc<RunHandle>, String),
}

pub(crate) struct Starting<'a>(&'a Registry, Hash);

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.0.inner().session_starts.remove(&self.1);
    }
}

impl Registry {
    pub(super) fn scope(id: Hash, key: &Secret, account: Option<&str>, meta: &RunMeta) -> Hash {
        let mut hash = Sha256::new();
        hash.update(id);
        hash.update(Sha256::digest(key.expose().as_bytes()));
        hash.update([u8::from(meta.public)]);
        hash.update(meta.route);
        hash.update([0]);
        hash.update(account.unwrap_or_default());
        hash.finalize().into()
    }
    pub(crate) fn reserve_session(
        &self,
        id: Hash,
        key: &Secret,
        account: Option<&str>,
        meta: &RunMeta,
    ) -> Option<Starting<'_>> {
        let scope = Self::scope(id, key, account, meta);
        self.inner().session_starts.insert(scope).then(|| Starting(self, scope))
    }

    pub(crate) fn next_turn(
        &self,
        id: Hash,
        key: &Secret,
        account: Option<&str>,
        meta: &RunMeta,
        (req, limits): (&ChatRequest, &Limits),
        can_start: Result<(), StartError>,
    ) -> Result<Next, StartError> {
        let runs: Vec<_> = {
            let inner = self.inner();
            // A run that is leaving has answered or was ended: the session is not busy with it.
            inner.runs.values().filter(|h| !inner.is_leaving(&h.run_id)).cloned().collect()
        };
        for h in runs {
            if !h.key_matches(Some(key))
                || h.account.as_deref() != account
                || h.meta.public != meta.public
                || h.meta.route != meta.route
            {
                continue;
            }
            let mut guard = h.conversation();
            let Some(c) = guard.as_mut().filter(|c| c.id == Some(id)) else { continue };
            if self.is_over(&h) {
                continue;
            }
            if !c.idle {
                // Claim under the same lock as continuation. Once a follow-up has
                // claimed the results there is no longer a parked turn to evict.
                if let Some(inherited) = self.end_waiting(&h, Some(true), |p| can_start.is_ok() && !p.calls.is_empty())
                {
                    Restart::MissingResults.log();
                    return Ok(Next::New(Some(inherited)));
                }
                if self.is_over(&h) {
                    continue;
                }
                if h.parked().is_some() {
                    can_start?;
                }
                return Ok(Next::Busy);
            }
            let mut parked = h.parked();
            // Under the lock that ends a waiting run.
            if self.is_over(&h) {
                continue;
            }
            if parked.is_none() {
                return Ok(Next::Busy);
            }
            let change = c.next_change(req, limits, &h.tools);
            if let (None, Some(last @ Message::User(user))) = (&change, req.messages.last()) {
                h.retries().clear_answer();
                *parked = None;
                c.idle = false;
                c.append(std::slice::from_ref(last));
                let input = user.clone().not_a_command().stream_json_line();
                return Ok(Next::Reuse(h.clone(), input));
            }
            can_start?;
            drop(parked);
            // Another request may have ended it for its slot since.
            let Some(inherited) = self.end_waiting(&h, Some(true), |_| true) else { continue };
            if let Some(why) = change {
                why.log();
            }
            return Ok(Next::New(Some(inherited)));
        }
        Ok(Next::New(None))
    }
}

/// Only a completed, private Codex thread can cross a process boundary.
/// No CLI, tool endpoint or bearer credential is kept in the registry.
pub(super) struct Saved {
    pub(super) dir: RunDir,
    pub(super) thread: String,
    pub(super) offset: u64,
    pub(super) total: Usage,
    pub(super) scope: Hash,
    pub(super) key_id: Option<String>,
    pub(super) expires: Instant,
    pub(super) conversation: Conversation,
    pub(super) tools: Vec<openai::ToolDef>,
    /// Its place among the saves (see `Inner::save`).
    pub(super) number: u64,
}

impl fmt::Debug for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Saved Codex thread")
    }
}

impl Saved {
    pub(super) fn matches(&self, req: &ChatRequest, limits: &Limits) -> bool {
        if self.expires <= Instant::now() {
            return false;
        }
        if let Some(why) = self.conversation.next_change(req, limits, &self.tools) {
            why.log();
            return false;
        }
        let Some(Message::User(user)) = req.messages.last() else { return false };
        // Replay a new turn containing pictures in a fresh private directory. A saved
        // thread keeps its first directory, not a growing collection of later image files.
        user.images() == 0
            && !user.text().trim().is_empty()
            && codex_rollout::intact(&self.dir.cfg.join("codex"), &self.thread, self.offset)
    }
}

/// A saved thread taken out for a request of its session. Unless the request's process starts
/// (`spent`), it goes back when this is dropped.
pub(crate) struct Reserved {
    state: Arc<State>,
    saved: Option<Saved>,
    /// The key's limit as the request came (see `State::key_runs`).
    cap: Option<usize>,
}

/// The saved thread of this session, whether or not the request fits it.
pub(super) fn reserve_thread(state: &Arc<State>, scope: Hash, cap: Option<usize>) -> Option<Reserved> {
    let mut inner = state.registry.inner();
    let index = inner.saved.iter().position(|s| s.scope == scope)?;
    let saved = inner.saved.remove(index);
    Some(Reserved { state: state.clone(), saved, cap })
}

impl Reserved {
    pub(super) fn thread(&self) -> Option<&Saved> {
        self.saved.as_ref()
    }

    pub(super) fn matches(&self, req: &ChatRequest, limits: &Limits) -> bool {
        self.thread().is_some_and(|saved| saved.matches(req, limits))
    }

    pub(super) fn spent(mut self) -> Option<Saved> {
        self.saved.take()
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let Some(saved) = self.saved.take() else { return };
        let most = self.state.limits().max_runs;
        let key = saved.key_id.clone().zip(self.cap);
        // Removed outside the lock. Nothing is kept once the gateway stops.
        let mut removed = Vec::new();
        let mut inner = self.state.registry.inner();
        if *self.state.shutdown.borrow() || inner.saved.iter().any(|s| s.scope == saved.scope) {
            removed.push(Some(saved));
        } else {
            // Back in its place: the oldest goes first when there are too many.
            let at = inner.saved.iter().position(|s| s.number > saved.number).unwrap_or(inner.saved.len());
            inner.saved.insert(at, saved);
            while inner.saved.len() > most {
                removed.push(inner.saved.pop_front());
            }
        }
        drop(inner);
        drop(removed);
        // Runs that started meanwhile did not count it.
        if let Some((id, cap)) = key {
            self.state.registry.trim_saved(&id, self.state.key_runs(&id, cap));
        }
    }
}

impl Inner {
    pub(super) fn save(&mut self, mut saved: Saved) {
        self.saves += 1;
        saved.number = self.saves;
        self.saved.push_back(saved);
    }
}

impl Registry {
    /// The key's runs and saved threads together stay within its limit. Only runs with a process
    /// count: one that is still being started may come to nothing, and looks at the threads itself
    /// when it is there. None that is leaving: its place is free in a moment, or a run counted here
    /// has it.
    pub(super) fn trim_saved(&self, key_id: &str, cap: usize) {
        let mut inner = self.inner();
        let started = |h: &&Arc<RunHandle>| inner.held.get(&h.run_id).is_some_and(|run| run.started);
        let keep = cap.saturating_sub(inner.staying(key_id).filter(started).count());
        let mut removed = Vec::new();
        while inner.saved.iter().filter(|s| s.key_id.as_deref() == Some(key_id)).count() > keep {
            let Some(i) = inner.saved.iter().position(|s| s.key_id.as_deref() == Some(key_id)) else { break };
            removed.push(inner.saved.remove(i));
        }
        drop(inner);
        drop(removed);
    }

    pub(crate) async fn expire_saved(&self, all: bool) {
        loop {
            let removed = {
                let mut inner = self.inner();
                let Some(i) = inner.saved.iter().position(|s| all || s.expires <= Instant::now()) else { return };
                inner.saved.remove(i)
            };
            if let Some(saved) = removed {
                saved.dir.remove().await;
            }
        }
    }
}

/// Hands the next turn to an idle run. When the run did not take it, for whatever reason, the run
/// is leaving, and the request gets what it has instead, to start one of its own.
pub(crate) async fn send_turn(
    registry: &Registry,
    h: &RunHandle,
    input: String,
    req: &ChatRequest,
    payer: Payer,
    sink: mpsc::Sender<Event>,
) -> Result<(), Inherited> {
    let (accepted, rx) = oneshot::channel();
    let sent = Sent::new(req);
    let allowed = Allowed::new(req);
    let turn = FollowUp { input: Some((input, accepted)), results: vec![], words: None, sink, sent, payer, allowed };
    match h.follow_tx.send(turn).await {
        Ok(()) => rx.await.unwrap_or_else(|_| Err(registry.bequeath(h))),
        // It was leaving before the turn came.
        Err(_) => Err(registry.bequeath(h)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_assistant_text_ignores_trailing_whitespace() {
        let reply = |text: &str| Message::Assistant { text: text.into(), calls: vec![] };
        let exact = [reply("one two")];
        let padded = [reply("one two \t\r\n")];
        assert_eq!(history(&exact), history(&padded));
        for text in [" one two", "one  two", "one three"] {
            assert_ne!(history(&exact), history(&[reply(text)]));
        }
        for make in [
            (|s: &str| Message::User(s.into())) as fn(&str) -> Message,
            |s| Message::System(s.into()),
            |s| Message::Tool { call_id: "call".into(), text: s.into(), is_error: false, images: vec![] },
        ] {
            assert_ne!(history(&[make("a")]), history(&[make("a\n")]));
        }
    }

    #[test]
    fn session_tools_require_the_original_route_and_public_scope() {
        let h = super::super::tests::handle("haiku", Some("a"));
        *h.conversation() = Some(Conversation {
            id: Some([1; 32]),
            agy: false,
            options: [0; 32],
            choice: Default::default(),
            model: "haiku".into(),
            pending: None,
            history: None,
            idle: false,
            reusable: true,
        });
        assert!(h.session_matches(Some([1; 32]), &h.meta));
        assert!(!h.session_matches(Some([1; 32]), &RunMeta { route: "messages", ..h.meta.clone() }));
        assert!(!h.session_matches(Some([1; 32]), &RunMeta { public: true, ..h.meta.clone() }));
    }

    #[test]
    fn either_results_or_a_new_turn_can_take_the_parked_calls() {
        let limits = Limits::default();
        let req = ChatRequest::new("haiku", vec![Message::User("next".into())]);
        let key = Secret::new("a".into());
        let id = [1; 32];
        for results_first in [false, true] {
            let registry = Registry::default();
            let h = super::super::tests::handle("haiku", Some("a"));
            *h.conversation() = Conversation::new(Some(id), &req, &limits, Backend::Claude);
            registry.insert_run(&h, None);
            let calls = h.parked().as_ref().unwrap().calls.clone();
            registry.add_calls(&calls, &h);
            let results = [ToolOut {
                id: calls[0].gateway_id.clone(),
                text: "done".into(),
                is_error: false,
                images: vec![],
                notes: None,
            }];
            let follow = || continuation(&registry, &results, "haiku", Some(&key));
            let next = |can_start| registry.next_turn(id, &key, None, &h.meta, (&req, &limits), can_start);
            assert!(matches!(next(Err(StartError::Busy)), Err(StartError::Busy)));
            assert!(h.parked().is_some() && !h.evicted.load(Ordering::SeqCst));
            if results_first {
                assert!(matches!(follow(), Continuation::Continue(_, _)));
                assert!(matches!(next(Ok(())), Ok(Next::Busy)));
                assert!(!h.evicted.load(Ordering::SeqCst));
            } else {
                assert!(matches!(next(Ok(())), Ok(Next::New(Some(_)))));
                assert!(h.evicted.load(Ordering::SeqCst));
                // An actor publishing its calls late cannot put them back.
                registry.add_calls(&calls, &h);
                assert!(matches!(follow(), Continuation::Fresh));
            }
            assert!(calls.iter().all(|c| registry.waiting(&c.gateway_id, Some(&key)).is_none()));
        }
    }
}
