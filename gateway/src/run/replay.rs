//! Receipts and the last parked answer of a live run. Nothing is persisted.
use super::*;
use crate::openai::Refusal;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

// Bound each run independently, including runs with an increased --max-rounds.
#[cfg(not(test))]
const MAX_RECEIPTS: usize = 1024;
#[cfg(test)]
const MAX_RECEIPTS: usize = 2;
const MAX_ANSWER_BYTES: usize = 256 * 1024;
const EXPIRED_WORDS: usize = 4096; // 32 KiB, allocated only when receipts first roll over.

#[derive(Clone)]
pub(crate) struct ReplyId {
    pub id: String,
    pub created: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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
        Event::SafetyStop(stop) => Event::SafetyStop(stop.clone()),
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

// A monotonic Bloom filter remembers evicted receipts without retaining their answer or exact
// identity. It cannot forget a retry while the run lives. A false positive may refuse an unknown
// follow-up, but must not prevent new user turns or continuation with live call IDs.
struct Expired(Box<[u64]>);

impl Expired {
    fn bits(fingerprint: &[u8; 32], scope: Scope) -> impl Iterator<Item = (usize, u64)> + '_ {
        let mut hasher = DefaultHasher::new();
        scope.hash(&mut hasher);
        let salt = hasher.finish();
        fingerprint.as_chunks::<8>().0.iter().map(move |chunk| {
            let index = (u64::from_le_bytes(*chunk) ^ salt) as usize;
            ((index / 64) % EXPIRED_WORDS, 1 << (index % 64))
        })
    }

    fn insert(&mut self, fingerprint: &[u8; 32], scope: Scope) {
        for (word, bit) in Self::bits(fingerprint, scope) {
            self.0[word] |= bit;
        }
    }

    fn contains(&self, fingerprint: &[u8; 32], scope: Scope) -> bool {
        Self::bits(fingerprint, scope).all(|(word, bit)| self.0[word] & bit != 0)
    }
}

#[derive(Default)]
pub(super) struct Retries {
    consumed: HashMap<[u8; 32], Scope>,
    order: VecDeque<[u8; 32]>,
    expired: Option<Expired>,
    active: Option<Recording>,
    parked: Option<([u8; 32], Arc<Replay>)>,
}

impl Retries {
    pub(super) fn active_fingerprint(&self) -> Option<[u8; 32]> {
        self.active.as_ref().map(|r| r.receipt.fingerprint)
    }

    pub(super) fn start(&mut self, receipt: Receipt) {
        if self.consumed.insert(receipt.fingerprint, receipt.scope).is_none() {
            self.order.push_back(receipt.fingerprint);
        }
        if self.order.len() > MAX_RECEIPTS {
            // Every receipt in the order is among the consumed ones.
            let oldest = self.order.pop_front().and_then(|oldest| self.consumed.remove_entry(&oldest));
            if let Some((oldest, scope)) = oldest {
                self.expired
                    .get_or_insert_with(|| Expired(vec![0; EXPIRED_WORDS].into_boxed_slice()))
                    .insert(&oldest, scope);
            }
        }
        self.clear_answer();
        self.active = Some(Recording { receipt, events: Some(Vec::new()), bytes: 0 });
    }

    pub(super) fn record(&mut self, event: &Event) {
        let Some(r) = self.active.as_mut().filter(|r| r.events.is_some()) else { return };
        let payload = match event {
            Event::Started(_) | Event::ThinkingDone | Event::Done(_, Finish::Stop) => 0,
            Event::Thinking(t) | Event::Text(t) => t.len(),
            Event::SafetyStop(_) => 3 * 96 + 34,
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
    /// Only a probabilistic match can be overridden by `can_proceed` (a live call or a new turn).
    pub(crate) fn replay(
        &self,
        fingerprint: [u8; 32],
        scope: Scope,
        key: Option<&Secret>,
        account: Option<&str>,
        can_proceed: impl FnOnce() -> bool,
    ) -> Result<Option<(Arc<Replay>, String)>, Refusal> {
        let runs: Vec<_> = self.inner().runs.values().cloned().collect();
        let mut expired = false;
        for run in runs {
            let retries = run.retries();
            let Some(owner) = retries.consumed.get(&fingerprint) else {
                if !expired {
                    expired = retries.expired.as_ref().is_some_and(|r| r.contains(&fingerprint, scope))
                        && run.key_matches(key)
                        && run.account.as_deref() == account
                        && !self.is_over(&run);
                }
                continue;
            };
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
        if expired && !can_proceed() {
            return Err(Refusal::ToolResponseUnavailable);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_roll_over_without_ending_live_tool_rounds() {
        for session in [None, Some([42; 32])] {
            let registry = Registry::default();
            let run = super::super::tests::handle("haiku", Some("key"));
            let key = Secret::new("key".into());
            let scope = Scope { session, route: "chat", public: false };
            registry.insert_run(&run, None);
            let call = |n| CallMap {
                gateway_id: format!("call_{n}"),
                tool_use_id: format!("tool_{n}"),
                name: "lookup".into(),
            };
            registry.wait_with(&run, &[call(0)]);
            for round in 0..MAX_RECEIPTS + 2 {
                let results = [ToolOut {
                    id: call(round).gateway_id,
                    text: "found".into(),
                    is_error: false,
                    images: vec![],
                    notes: None,
                }];
                let fingerprint = [round as u8; 32];
                let reply = ReplyId { id: format!("response_{round}"), created: 0 };
                let receipt = Receipt { fingerprint, scope, reply };
                assert!(matches!(
                    continue_request(&registry, &results, "haiku", Some(&key), Some(receipt)),
                    Continuation::Continue(h, _) if Arc::ptr_eq(&h, &run)
                ));
                let next = call(round + 1);
                let usage = Tokens { usage: Usage::default(), at: 0, payer: None };
                let out = OutCall { id: next.gateway_id.clone(), name: next.name.clone(), arguments: "{}".into() };
                run.retries().record(&Event::ToolCalls(vec![out], usage));
                registry.wait_with(&run, &[next]);
                let (answer, _) = registry.replay(fingerprint, scope, Some(&key), None, || false).unwrap().unwrap();
                assert_eq!(answer.reply.id, format!("response_{round}"));
            }
            let retries = run.retries();
            assert_eq!(retries.consumed.len(), MAX_RECEIPTS);
            assert!(!retries.consumed.contains_key(&[0; 32]));
            assert!(retries.consumed.contains_key(&[2; 32]));
            drop(retries);
            let old = || registry.replay([0; 32], scope, Some(&key), None, || false);
            assert!(matches!(old(), Err(Refusal::ToolResponseUnavailable)));
            // A possible collision must never block a new turn or live tool round.
            assert!(registry.replay([0; 32], scope, Some(&key), None, || true).unwrap().is_none());
            registry.remove_run(&run);
            assert!(old().unwrap().is_none());
        }
    }
}
