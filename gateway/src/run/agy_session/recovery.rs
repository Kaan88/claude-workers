//! In-memory checkpoints for AGY tool exchanges whose process was lost.
use super::*;
use crate::openai::{AfterResults, Refusal};
use std::collections::HashSet;

const RESUME_LIMIT: u8 = 2;
pub(in crate::run) const REPEATED_CALL: &str =
    "This call was already made and its result is in the message above. Call it again if you need it done again.";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    key: Option<Hash>,
    request: replay::Scope,
}

impl Scope {
    fn new(key: Option<&Secret>, request: replay::Scope) -> Self {
        Self { key: key.map(|k| Sha256::digest(k.expose().as_bytes()).into()), request }
    }
}

/// The last client-visible tool round, not including its results or images.
struct Round {
    scope: Scope,
    calls: Vec<CallMap>,
    arguments: Vec<(String, Hash)>,
    history: conversation::Conversation,
}

impl std::fmt::Debug for Round {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AGY tool round")
    }
}

fn arguments_hash(arguments: &str) -> Hash {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arguments) {
        value.sort_all_objects();
        return Sha256::digest(value.to_string()).into();
    }
    Sha256::digest(arguments).into()
}

impl Round {
    fn names(&self, scope: Scope, call: &str) -> bool {
        self.scope == scope && self.calls.iter().any(|c| c.gateway_id == call)
    }
}

pub(in crate::run) struct Exchange {
    round: Arc<Round>,
    attempts: u8,
    resuming: bool,
    answered: HashSet<(String, Hash)>,
    accepted: Option<Hash>,
    replaying: bool,
}

impl Exchange {
    pub(in crate::run) fn new(actor: &Actor, calls: &[CallMap], out: &[OutCall]) -> Option<Self> {
        let history = actor.handle.conversation().clone().filter(|c| c.reusable)?;
        let request = replay::Scope {
            session: history.session(),
            route: actor.handle.meta.route,
            public: actor.handle.meta.public,
        };
        let scope = Scope::new(actor.handle.key.as_ref(), request);
        let arguments = calls
            .iter()
            .zip(out)
            .map(|(call, full)| {
                (actor.asked.get(&call.tool_use_id).cloned().unwrap_or_default(), arguments_hash(&full.arguments))
            })
            .collect();
        let round = Arc::new(Round { scope, calls: calls.to_vec(), arguments, history });
        Some(Self { round, attempts: 0, resuming: false, answered: HashSet::new(), accepted: None, replaying: false })
    }

    pub(in crate::run) fn publish(&self, actor: &Actor) {
        actor.state.registry.inner().agy.recovery.active.insert(actor.handle.run_id.clone(), self.round.clone());
    }

    pub(in crate::run) fn accept(&mut self, fingerprint: Option<Hash>) {
        self.accepted = fingerprint;
    }

    pub(in crate::run) fn take_repeat(&mut self, call: &ToolUse) -> bool {
        !self.replaying
            && !self.answered.is_empty()
            && call.arguments.as_ref().is_some_and(|a| self.answered.remove(&(call.name.clone(), arguments_hash(a))))
    }

    pub(in crate::run) fn replay(&mut self) {
        self.replaying = true;
    }
}

struct Lost {
    report: String,
    exchange: Exchange,
    total: Usage,
    expires: Instant,
    replay_fits: bool,
    owned: Owned,
    dir: RunDir,
}

#[derive(Debug, Default)]
pub(in crate::run) struct Recovery {
    active: HashMap<String, Arc<Round>>,
    claimed: Vec<Arc<Round>>,
    saved: VecDeque<Lost>,
    retired: VecDeque<(Owned, RunDir)>,
}

impl std::fmt::Debug for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lost AGY tool exchange")
    }
}

impl Recovery {
    fn trim(&mut self, most: usize) {
        while self.saved.len() + self.claimed.len() > most {
            // Only the last accepted request is known; results that haven't arrived
            // yet can still make a replay too long.
            let index = self.saved.iter().position(|lost| lost.replay_fits).unwrap_or(0);
            let Some(old) = self.saved.remove(index) else { break };
            self.retired.push_back((old.owned, old.dir));
        }
    }

    pub(in crate::run) fn expired(&mut self, all: bool, most: usize) -> Option<(Owned, RunDir)> {
        self.trim(most);
        self.retired.pop_front().or_else(|| {
            let index = self.saved.iter().position(|s| all || s.expires <= Instant::now())?;
            let lost = self.saved.remove(index)?;
            Some((lost.owned, lost.dir))
        })
    }

    pub(in crate::run) fn forget(&mut self, run: &str) {
        self.active.remove(run);
    }
}

pub(crate) struct Claim {
    state: Arc<State>,
    lost: Option<Lost>,
    answered: HashSet<(String, Hash)>,
    prepared: Option<PreparedInput>,
    discard: bool,
}

struct PreparedInput {
    nonce: String,
    line: String,
    long: agy::LongResults,
    pictures: Vec<Image>,
}

impl PreparedInput {
    fn new(
        req: &ChatRequest,
        limits: &Limits,
        round: &Round,
        mapped: Vec<(String, ToolReply)>,
        words: &openai::Content,
        nonce: String,
    ) -> Option<Self> {
        let tools: Vec<_> = req.all_tools().cloned().collect();
        let long = agy::LongResults::new(&tools, limits.max_body);
        long.restore(&req.messages[..openai::tool_followup_boundary(&req.messages)?]);
        let mut pictures = Vec::new();
        let answered: Vec<_> = mapped
            .into_iter()
            .zip(round.calls.iter().zip(&round.arguments))
            .map(|((_, mut reply), (call, (arguments, _)))| {
                long.append_picture_markers(&mut reply.text, &reply.images);
                pictures.append(&mut reply.images);
                reply.text = long.first(reply.text, reply.is_error, reply.notes);
                openai::Answered { name: call.name.clone(), arguments: arguments.clone(), reply }
            })
            .collect();
        let line = agy::user_message_line(&openai::recovered_results_then_words(&answered, words, &nonce, &long.view))?;
        Some(Self { nonce, line, long, pictures })
    }
}

impl Claim {
    pub(in crate::run) fn conversation(&self, req: &ChatRequest) -> Option<conversation::Conversation> {
        let mut c = self.lost.as_ref()?.exchange.round.history.clone();
        c.tool_history(req);
        Some(c)
    }

    pub(in crate::run) async fn usable(&self) -> Option<(String, Usage, String)> {
        let lost = self.lost.as_ref().filter(|lost| lost.expires > Instant::now())?;
        lost.owned.intact().await.then(|| (lost.owned.id.clone(), lost.total, lost.report.clone()))
    }

    pub(in crate::run) fn nonce(&self) -> Option<&str> {
        self.prepared.as_ref().map(|input| input.nonce.as_str())
    }

    pub(in crate::run) fn take_input(&mut self, prompt: &openai::Content) -> Option<(String, agy::LongResults)> {
        let PreparedInput { line, long, pictures, .. } = self.prepared.take()?;
        // Keep the same picture insertion order as an ordinary AGY launch: history first,
        // then the current results rendered into the resumed input.
        long.add_pictures(prompt.image_list());
        long.add_pictures(pictures);
        Some((line, long))
    }

    pub(in crate::run) fn spent(mut self, run: &str, fingerprint: Option<Hash>) -> Option<(Exchange, Owned)> {
        let mut lost = self.lost.take()?;
        let mut inner = self.state.registry.inner();
        let recovery = &mut inner.agy.recovery;
        recovery.unclaim(&lost);
        recovery.active.insert(run.to_owned(), lost.exchange.round.clone());
        drop(inner);
        lost.exchange.resuming = true;
        lost.exchange.answered = std::mem::take(&mut self.answered);
        lost.exchange.accept(fingerprint);
        drop(lost.dir);
        Some((lost.exchange, lost.owned))
    }
}

impl Recovery {
    fn unclaim(&mut self, lost: &Lost) {
        self.claimed.retain(|r| !Arc::ptr_eq(r, &lost.exchange.round));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let Some(lost) = self.lost.take() else { return };
        let most = self.state.limits().max_runs;
        let mut inner = self.state.registry.inner();
        let recovery = &mut inner.agy.recovery;
        recovery.unclaim(&lost);
        if self.discard || lost.expires <= Instant::now() || *self.state.shutdown.borrow() {
            recovery.retired.push_back((lost.owned, lost.dir));
        } else {
            recovery.saved.push_front(lost);
            recovery.trim(most);
        }
    }
}

fn follow(req: &ChatRequest) -> Option<(Vec<ToolOut>, openai::Content)> {
    match req.after_results() {
        Some(AfterResults::Reminders(results)) => Some((results, openai::Content::default())),
        Some(AfterResults::Words(results, words)) => Some((results, words)),
        Some(AfterResults::UserTurn(_)) => None,
        None => Some((req.trailing_results(), openai::Content::default())),
    }
}

pub(crate) async fn reserve(
    state: &Arc<State>,
    req: &ChatRequest,
    limits: &Limits,
    key: Option<&Secret>,
    request: replay::Scope,
    fingerprint: Option<Hash>,
    replay_fits: bool,
) -> Result<Option<Claim>, Refusal> {
    let Some((results, words)) = follow(req) else { return Ok(None) };
    let Some(first) = results.first() else { return Ok(None) };
    let scope = Scope::new(key, request);
    let registry = &state.registry;
    let until = Instant::now() + ROOM_WAIT;
    let names = |r: &Round| r.names(scope, &first.id);
    let candidate = loop {
        let changed = registry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let inner = registry.inner();
            let r = &inner.agy.recovery;
            if r.claimed.iter().any(|r| names(r)) {
                return Err(Refusal::FollowupBusy);
            }
            if let Some(saved) = r.saved.iter().find(|s| s.expires > Instant::now() && names(&s.exchange.round)) {
                break saved.exchange.round.clone();
            }
            let Some((run, _)) = r.active.iter().find(|(_, r)| names(r)) else { return Ok(None) };
            if !inner.is_leaving(run) {
                return Err(Refusal::FollowupBusy);
            }
        }
        tokio::time::timeout_at(until, changed).await.map_err(|_| Refusal::FollowupBusy)?;
    };
    let Some(mapped) = map_results(&candidate.calls, &results) else { return Ok(None) };
    if let Some(why) = candidate.history.agy_tool_change(req, limits, &results) {
        why.log_recovery_refused();
        return Ok(None);
    }
    let answered = candidate
        .calls
        .iter()
        .zip(&candidate.arguments)
        .filter(|(call, _)| results.iter().any(|result| result.id == call.gateway_id))
        .map(|(call, (_, hash))| (call.name.clone(), *hash))
        .collect();
    let mut claim = {
        let mut inner = registry.inner();
        let r = &mut inner.agy.recovery;
        let Some(index) = r.saved.iter().position(|s| Arc::ptr_eq(&s.exchange.round, &candidate)) else {
            return Err(Refusal::FollowupBusy);
        };
        let saved = &r.saved[index];
        if saved.expires <= Instant::now() || saved.exchange.accepted.is_some_and(|id| Some(id) != fingerprint) {
            return Ok(None);
        }
        if saved.exchange.attempts >= RESUME_LIMIT {
            // At the attempt limit, the only fallback is replay. Do not report a
            // new-message error just because an unreplayable request ends in words.
            return if replay_fits { Ok(None) } else { Err(Refusal::AgyReplayTooLong) };
        }
        let lost = r.saved.remove(index);
        r.claimed.push(candidate.clone());
        Claim { state: state.clone(), lost, answered, prepared: None, discard: false }
    };
    if claim.usable().await.is_none() {
        log::line(format_args!("Antigravity recovery unavailable: saved database missing or changed"));
        claim.discard = true;
        return Ok(None);
    }
    let nonce = history_nonce().map_err(|_| Refusal::Internal)?;
    claim.prepared = PreparedInput::new(req, limits, &candidate, mapped, &words, nonce);
    if claim.prepared.is_none() {
        // The size of the recovery message is known before admission can end a waiting run.
        return if replay_fits { Ok(None) } else { Err(Refusal::AgyInputTooLong) };
    }
    Ok(Some(claim))
}

impl Actor {
    /// Whether this end lost a tool exchange rather than completing or explicitly cancelling it.
    pub(in crate::run) fn can_keep_exchange(&self, end: End) -> bool {
        matches!(
            end,
            End::Evicted(..)
                | End::FollowUpTimeout(_)
                | End::CliGone
                | End::CliFailed
                | End::AgyThrottled
                | End::ClientGone
        ) && !self.handle.cancelled.load(Ordering::SeqCst)
            && !*self.shutdown.borrow()
            && self.agy_exchange.as_ref().is_some_and(|e| !e.replaying)
    }

    pub(in crate::run) fn keep_exchange(&mut self, owned: Owned, total: Usage, end: End) -> Result<(), Owned> {
        let Some(mut exchange) = self.agy_exchange.take() else { return Err(owned) };
        // Each new attempt still needs a client request. Transient shortages and disconnects
        // leave the prior budget intact; other failures spend one attempt without a new round.
        if exchange.resuming && !matches!(end, End::AgyThrottled | End::ClientGone) {
            exchange.attempts += 1;
        }
        exchange.resuming = false;
        exchange.answered.clear();
        let Some(dir) = self.dir.take() else { return Err(owned) };
        let most = self.state.limits().max_runs;
        let mut inner = self.state.registry.inner();
        let r = &mut inner.agy.recovery;
        r.active.remove(&self.handle.run_id);
        let replay_fits = !self.handle.agy_replay_too_long.load(Ordering::SeqCst);
        r.saved.push_back(Lost {
            report: self.handle.report(),
            exchange,
            total,
            owned,
            dir,
            replay_fits,
            expires: Instant::now() + self.limits.agy_idle_timeout,
        });
        r.trim(most);
        drop(inner);
        self.state.registry.changed.notify_waiters();
        Ok(())
    }
}
