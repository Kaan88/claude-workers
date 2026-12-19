//! An opt-in stream-json process. Store digests of the normalized conversation,
//! never a second copy of the full conversation in an idle run.
use super::*;
use crate::openai::{CallIn, ChatRequest, Message};
use sha2::{Digest, Sha256};

type Hash = [u8; 32];
fn append(previous: Hash, message: &Message) -> Option<Hash> {
    let mut digest = Sha256::new();
    digest.update(previous);
    digest.update(serde_json::to_vec(message).ok()?);
    Some(digest.finalize().into())
}
fn history(messages: &[Message]) -> Option<Hash> {
    messages.iter().try_fold([0; 32], append)
}

#[derive(Debug)]
pub(super) struct Conversation {
    id: Hash,
    options: Hash,
    history: Option<Hash>,
    pub(super) idle: bool,
    pub(super) reusable: bool,
}

fn options(req: &ChatRequest, limits: &Limits) -> Hash {
    let settings =
        (&req.model, &req.effort, &req.thinking, &req.max_tokens, &req.stop, req.notes(), req.parallel_calls, limits);
    Sha256::digest(format!("{settings:?}")).into()
}

impl Conversation {
    pub(super) fn new(id: Hash, req: &ChatRequest, limits: &Limits) -> Self {
        Self { id, options: options(req, limits), history: history(&req.messages), idle: false, reusable: true }
    }
    pub(super) fn assistant(&mut self, text: String, calls: &[OutCall]) {
        let calls = calls
            .iter()
            .map(|c| CallIn { id: c.id.clone(), name: c.name.clone(), arguments: c.arguments.clone() })
            .collect();
        self.history = self.history.and_then(|h| append(h, &Message::Assistant { text, calls }));
    }
}

impl RunHandle {
    pub(super) fn conversation(&self) -> MutexGuard<'_, Option<Conversation>> {
        self.conversation.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn session_matches(&self, id: Option<Hash>) -> bool {
        self.conversation().as_ref().map(|s| s.id) == id
    }
    pub(crate) fn tool_history(&self, req: &ChatRequest, limits: &Limits) {
        let mut guard = self.conversation();
        let Some(c) = guard.as_mut() else { return };
        let n = req.messages.iter().rposition(|m| !matches!(m, Message::Tool { .. })).map_or(0, |i| i + 1);
        if n == req.messages.len() || history(&req.messages[..n]) != c.history || options(req, limits) != c.options {
            // Continue the current tool exchange, but an edited history must not
            // authorize reuse of the process for another user turn.
            c.reusable = false;
        } else {
            c.history = c.history.and_then(|h| req.messages[n..].iter().try_fold(h, append));
        }
    }
}

pub(crate) fn session_id(value: &str) -> Option<Hash> {
    ((1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        .then(|| Sha256::digest(value).into())
}

pub(crate) enum Next {
    New(bool),
    Busy,
    Reuse(Arc<RunHandle>, String),
}

impl Registry {
    pub(crate) fn next_turn(
        &self,
        id: Hash,
        key: &Secret,
        account: Option<&str>,
        meta: &RunMeta,
        req: &ChatRequest,
        limits: &Limits,
    ) -> Next {
        let runs: Vec<_> = self.inner().runs.values().cloned().collect();
        for h in runs {
            if !h.key_matches(Some(key))
                || h.account.as_deref() != account
                || h.meta.public != meta.public
                || h.meta.route != meta.route
            {
                continue;
            }
            let mut guard = h.conversation();
            let Some(c) = guard.as_mut().filter(|c| c.id == id) else { continue };
            if h.evicted.load(Ordering::SeqCst) {
                continue;
            }
            if !c.idle {
                return Next::Busy;
            }
            let mut parked = h.parked();
            if parked.take().is_none() {
                return Next::Busy;
            }
            if let Some((last @ Message::User(user), earlier)) = req.messages.split_last() {
                if h.tools == req.tools
                    && options(req, limits) == c.options
                    && c.history.is_some()
                    && history(earlier) == c.history
                {
                    c.idle = false;
                    c.history = c.history.and_then(|h| append(h, last));
                    let input = user.clone().not_a_command().stream_json_line();
                    return Next::Reuse(h.clone(), input);
                }
            }
            h.evicted.store(true, Ordering::SeqCst);
            h.evict.notify_one();
            return Next::New(true);
        }
        Next::New(false)
    }
}

pub(crate) async fn send_turn(h: &RunHandle, input: String, sink: mpsc::Sender<Event>) -> bool {
    h.follow_tx.send(FollowUp { input: Some(input), results: vec![], sink }).await.is_ok()
}
