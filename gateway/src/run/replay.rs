//! Receipts and the last parked answer of a live run. Nothing is persisted.
use super::*;
use crate::openai::Refusal;

// Bound each run independently, including runs with an increased --max-rounds.
const MAX_RECEIPTS: usize = 1024;
const MAX_ANSWER_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub(crate) struct ReplyId {
    pub id: String,
    pub created: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scope {
    pub session: Option<[u8; 32]>,
    pub route: &'static str,
    pub public: bool,
}

pub(crate) struct Receipt {
    pub fingerprint: [u8; 32],
    pub scope: Scope,
    pub reply: ReplyId,
}

pub(crate) struct Replay {
    pub reply: ReplyId,
    events: Vec<Event>,
}

impl Replay {
    pub(crate) fn receiver(&self) -> mpsc::Receiver<Event> {
        // A slow HTTP reader must not pin an old round's cache entry after the run moves on.
        let (tx, rx) = mpsc::channel(self.events.len().max(1));
        for event in self.events.iter().filter_map(copy_event) {
            // The channel has room for every event, and rx is not exposed yet.
            debug_assert!(tx.capacity() > 0);
            let _ = tx.try_send(event);
        }
        rx
    }
}

// Do not clone a payer: unread original events still account for their own tokens.
fn copy_event(event: &Event) -> Option<Event> {
    Some(match event {
        Event::Started(usage) => Event::Started(*usage),
        Event::Thinking(text) => Event::Thinking(text.clone()),
        Event::ThinkingDone => Event::ThinkingDone,
        Event::Text(text) => Event::Text(text.clone()),
        Event::ToolCalls(calls, tokens) => {
            Event::ToolCalls(calls.clone(), Tokens { usage: tokens.usage, at: tokens.at, payer: None })
        }
        Event::Done(tokens, finish) => {
            Event::Done(Tokens { usage: tokens.usage, at: tokens.at, payer: None }, finish.clone())
        }
        _ => return None,
    })
}

struct Recording {
    receipt: Receipt,
    events: Option<Vec<Event>>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Retries {
    consumed: HashMap<[u8; 32], Scope>,
    active: Option<Recording>,
    parked: Option<([u8; 32], Arc<Replay>)>,
}

impl Retries {
    pub(super) fn start(&mut self, receipt: Receipt) {
        self.consumed.insert(receipt.fingerprint, receipt.scope);
        self.parked = None;
        self.active = Some(Recording { receipt, events: Some(Vec::new()), bytes: 0 });
    }

    pub(super) fn can_park(&self) -> bool {
        self.consumed.len() < MAX_RECEIPTS
    }

    pub(super) fn record(&mut self, event: &Event) {
        let Some(r) = self.active.as_mut().filter(|r| r.events.is_some()) else { return };
        let payload = match event {
            Event::Started(_) | Event::ThinkingDone | Event::Done(_, Finish::Stop) => 0,
            Event::Thinking(t) | Event::Text(t) => t.len(),
            Event::ToolCalls(calls, _) => calls.iter().fold(0usize, |n, call| {
                n.saturating_add(std::mem::size_of::<OutCall>())
                    .saturating_add(call.id.len())
                    .saturating_add(call.name.len())
                    .saturating_add(call.arguments.len())
            }),
            _ => MAX_ANSWER_BYTES,
        };
        r.bytes = r.bytes.saturating_add(payload).saturating_add(std::mem::size_of::<Event>());
        if r.bytes > MAX_ANSWER_BYTES {
            r.events = None;
        } else if let (Some(events), Some(copy)) = (&mut r.events, copy_event(event)) {
            events.push(copy);
        }
    }

    /// Under the parked lock, before publishing the last event to the original HTTP response.
    pub(super) fn park(&mut self) {
        self.parked = self.active.take().and_then(|r| {
            r.events.map(|events| (r.receipt.fingerprint, Arc::new(Replay { reply: r.receipt.reply, events })))
        });
    }

    /// The session has accepted a new user turn. Retire the answer, not its receipt.
    pub(super) fn clear_answer(&mut self) {
        self.parked = None;
    }
}

impl Registry {
    /// Finds exact receipts, which include the caller's original tool call IDs as part of the
    /// fingerprint. Look before fresh admission, and again when a competing request claims calls.
    pub(crate) fn replay(
        &self,
        fingerprint: [u8; 32],
        scope: Scope,
        key: Option<&Secret>,
        account: Option<&str>,
    ) -> Result<Option<(Arc<Replay>, String)>, Refusal> {
        let runs: Vec<_> = self.inner().runs.values().cloned().collect();
        for run in runs {
            let retries = run.retries();
            let Some(owner) = retries.consumed.get(&fingerprint) else { continue };
            if self.is_over(&run) {
                continue;
            }
            if !run.key_matches(key) || run.account.as_deref() != account || *owner != scope {
                return Err(Refusal::ReplayScope);
            }
            if let Some((_, answer)) = retries.parked.as_ref().filter(|(id, _)| *id == fingerprint) {
                return Ok(Some((answer.clone(), run.effort_used.clone())));
            }
            if retries.active.as_ref().is_some_and(|r| r.receipt.fingerprint == fingerprint) {
                return Err(Refusal::FollowupBusy);
            }
            return Err(Refusal::ToolResponseUnavailable);
        }
        Ok(None)
    }
}
