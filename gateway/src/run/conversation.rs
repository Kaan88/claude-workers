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

#[derive(Debug, Clone)]
pub(super) struct Conversation {
    id: Hash,
    options: Hash,
    history: Option<Hash>,
    pub(super) idle: bool,
    pub(super) reusable: bool,
}

fn options(req: &ChatRequest, limits: &Limits) -> Hash {
    let settings = (
        &req.model,
        &req.effort,
        &req.thinking,
        &req.max_tokens,
        &req.stop,
        req.notes(),
        req.parallel_calls,
        &req.assistant_prefill,
        limits,
    );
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
    pub(crate) fn session_matches(&self, id: Option<Hash>, meta: &RunMeta) -> bool {
        self.conversation().as_ref().map(|s| s.id) == id
            && (id.is_none() || (self.meta.public == meta.public && self.meta.route == meta.route))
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
                if h.evicted.load(Ordering::SeqCst) {
                    continue;
                }
                return Next::Busy;
            }
            if let Some((last @ Message::User(user), earlier)) = req.messages.split_last() {
                if req.assistant_prefill.is_none()
                    && h.tools == req.tools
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
}

impl fmt::Debug for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Saved Codex thread")
    }
}

impl Saved {
    pub(super) fn matches(&self, req: &ChatRequest, limits: &Limits) -> bool {
        let Some((Message::User(user), earlier)) = req.messages.split_last() else { return false };
        self.expires > Instant::now()
            && self.tools == req.tools
            && self.conversation.options == options(req, limits)
            && self.conversation.history.is_some()
            && self.conversation.history == history(earlier)
            && req.images() == 0
            && !user.text().trim().is_empty()
            && req.assistant_prefill.is_none()
            && codex_rollout::intact(&self.dir.cfg.join("codex"), &self.thread, self.offset)
    }
}

impl Registry {
    pub(super) fn trim_saved(&self, key_id: &str, cap: usize) {
        let mut inner = self.inner();
        let active = inner.runs.values().filter(|r| r.meta.key_id.as_deref() == Some(key_id)).count();
        let keep = cap.saturating_sub(active);
        let mut removed = Vec::new();
        while inner.saved.iter().filter(|s| s.key_id.as_deref() == Some(key_id)).count() > keep {
            let Some(i) = inner.saved.iter().position(|s| s.key_id.as_deref() == Some(key_id)) else { break };
            removed.push(inner.saved.remove(i));
        }
        drop(inner);
        drop(removed);
    }

    pub(super) fn take_saved(&self, scope: Hash) -> Option<Saved> {
        let mut inner = self.inner();
        let index = inner.saved.iter().position(|s| s.scope == scope)?;
        inner.saved.remove(index)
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

pub(crate) async fn send_turn(h: &RunHandle, input: String, sink: mpsc::Sender<Event>) -> bool {
    let (accepted, rx) = oneshot::channel();
    h.follow_tx.send(FollowUp { input: Some((input, accepted)), results: vec![], sink }).await.is_ok()
        && rx.await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_tools_require_the_original_route_and_public_scope() {
        let h = super::super::tests::handle("haiku", Some("a"));
        *h.conversation() =
            Some(Conversation { id: [1; 32], options: [0; 32], history: None, idle: false, reusable: true });
        assert!(h.session_matches(Some([1; 32]), &h.meta));
        assert!(!h.session_matches(Some([1; 32]), &RunMeta { route: "messages", ..h.meta.clone() }));
        assert!(!h.session_matches(Some([1; 32]), &RunMeta { public: true, ..h.meta.clone() }));
    }
}
