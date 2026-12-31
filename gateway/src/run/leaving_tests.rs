//! Runs that leave, and who gets their slot and their place (see `Held`).
use super::conversation::{Conversation, Next, Saved};
use super::tests::{admission, handle, parked};
use super::*;
use crate::keys::{KeyFile, KeyOptions, KeyStore};
use crate::openai::Message;
use std::future::Future;

const KEY_ID: &str = "k1";
const SESSION: [u8; 32] = [1; 32];

fn state(max_runs: usize) -> Arc<State> {
    let mut config = crate::state::tests::config();
    config.limits.max_runs = max_runs;
    config.claude = std::env::temp_dir().join("model-gateway-no-such-cli");
    let mut state = crate::state::tests::state_with(config);
    // Without its sender the gateway would be shutting down.
    let (stop, shutdown) = watch::channel(false);
    std::mem::forget(stop);
    state.shutdown = shutdown;
    Arc::new(state)
}

fn slot(state: &Arc<State>) -> Slot {
    Slot::new(state, state.slots.clone().try_acquire_owned().unwrap())
}

fn key() -> Secret {
    Secret::new("a".into())
}

/// A run of the key `k1` that waits for tool results.
fn waiting(state: &State) -> Arc<RunHandle> {
    let run = handle("haiku", Some("a"));
    state.registry.insert_run(&run, None);
    run
}

#[tokio::test(start_paused = true)]
async fn a_long_agy_wait_can_be_evicted_after_five_minutes() {
    let state = state(1);
    let run = waiting(&state);
    let req = ChatRequest::new("haiku", vec![Message::User("x".repeat(agy::MAX_INPUT_BYTES + 1).into())]);
    *run.conversation() = Conversation::new(None, &req, &state.limits(), Backend::Agy);
    run.tool_history(&req, &state.limits(), !agy_session::replay_fits(&req));
    assert!(state.registry.evict_longest_parked(Some(&key())).is_none());
    tokio::time::advance(Duration::from_secs(300)).await;
    assert!(state.registry.evict_longest_parked(Some(&key())).is_some());
}

fn at_work(state: &State) -> Arc<RunHandle> {
    let run = waiting(state);
    *run.parked() = None;
    run
}

fn gone(state: &State, run: &Arc<RunHandle>, slot: Slot) {
    state.registry.inner().leave(run);
    state.registry.remove_run(run);
    state.registry.release(&run.run_id, slot);
}

fn end_for_a_request(state: &State, run: &RunHandle) -> Inherited {
    state.registry.end_waiting(run, Some(true), |_| true).unwrap()
}

/// Asks once whether it is done, without waiting for anything.
async fn now<T>(future: &mut (impl Future<Output = T> + Unpin)) -> Option<T> {
    tokio::select! {
        biased;
        out = future => Some(out),
        _ = std::future::ready(()) => None,
    }
}

fn places(state: &State) -> usize {
    state.registry.inner().places_of(KEY_ID)
}

/// A Codex thread kept for the next turn of a session.
fn thread(state: &State, req: &ChatRequest, scope: [u8; 32]) -> Saved {
    Saved {
        report: String::new(),
        dir: RunDir::create(&random_hex(16).unwrap()).unwrap(),
        thread: "t".into(),
        offset: 0,
        total: Usage::default(),
        scope,
        key_id: Some(KEY_ID.into()),
        expires: Instant::now() + Duration::from_secs(60),
        conversation: Conversation::new(Some(SESSION), req, &state.limits(), Backend::Codex).unwrap(),
        tools: vec![],
        number: 0,
    }
}

/// Two runs at once and a thread kept for another session: neither a run that is replaced nor one
/// whose process is still ending counts a second time and costs that session its thread.
#[tokio::test]
async fn a_run_that_leaves_takes_no_saved_threads_place() {
    let state = state(8);
    let req = ChatRequest::new("gpt", vec![]);
    state.registry.inner().save(thread(&state, &req, [9; 32]));
    let kept = || {
        state.registry.trim_saved(KEY_ID, 2);
        state.registry.inner().saved.len()
    };
    let replaced = waiting(&state);
    let inherited = end_for_a_request(&state, &replaced);
    let successor = handle("haiku", Some("a"));
    state.registry.insert_run(&successor, inherited.place);
    assert_eq!((kept(), places(&state)), (1, 1), "the replaced run is there and its place is the successor's");
    gone(&state, &replaced, slot(&state));
    state.registry.inner().leave(&successor);
    let next = at_work(&state);
    assert_eq!((kept(), places(&state)), (1, 2), "the answered run still has its place");
    let _another = at_work(&state);
    assert_eq!(kept(), 0, "two runs that stay are all the key may have");
    drop(next);
}

/// The time to wait is one for the place and the slot, and a waiting run is not ended when what
/// is left of it is too short for the request to have the run's slot.
#[tokio::test(start_paused = true)]
async fn no_run_is_ended_for_a_request_that_is_out_of_time() {
    for freed_at in [8, 12, 100] {
        let state = state(2);
        let (ending, slots) = (at_work(&state), [slot(&state), slot(&state)]);
        let [ending_slot, waiting_slot] = slots;
        state.registry.inner().leave(&ending);
        // Another key's place, the same key: it may be ended for its slot.
        let mut parked = handle("haiku", Some("a"));
        Arc::get_mut(&mut parked).unwrap().meta.key_id = Some("k2".into());
        state.registry.insert_run(&parked, None);
        let req = ChatRequest::new("haiku", vec![]);
        let meta = ending.meta.clone();
        let asked = Instant::now();
        let start = start(&state, &req, Some(key()), mpsc::channel(1).0, meta, Some(1), Default::default());
        let end = async {
            tokio::time::sleep(Duration::from_secs(freed_at)).await;
            // Its slot is owed: it goes to no one, and nothing more is on its way.
            state.resize_slots(2, 1);
            gone(&state, &ending, ending_slot);
        };
        let ended = async {
            parked.evict.notified().await;
            gone(&state, &parked, waiting_slot);
        };
        let result = tokio::select! {
            (result, ()) = async { tokio::join!(start, end) } => result.err(),
            _ = async { ended.await; std::future::pending::<()>().await } => unreachable!(),
        };
        let evicted = parked.evicted.load(Ordering::SeqCst);
        match freed_at {
            8 => assert_eq!((result, evicted), (Some(StartError::Cli), true), "it got as far as its CLI"),
            12 => assert_eq!((result, evicted), (Some(StartError::Busy), false)),
            _ => {
                assert_eq!((result, evicted), (Some(StartError::KeyBusy), false));
            }
        }
        assert!(asked.elapsed() < Duration::from_secs(101));
    }
    // First the place, then the slot, each of a run that is ending.
    let state = state(1);
    let (mine, other) = (at_work(&state), slot(&state));
    let mut theirs = handle("haiku", Some("b"));
    Arc::get_mut(&mut theirs).unwrap().meta.key_id = Some("k2".into());
    state.registry.insert_run(&theirs, None);
    state.registry.inner().leave(&mine);
    state.registry.inner().leave(&theirs);
    let req = ChatRequest::new("haiku", vec![]);
    let asked = Instant::now();
    let start = start(&state, &req, Some(key()), mpsc::channel(1).0, mine.meta.clone(), Some(1), Default::default());
    let place = async {
        tokio::time::sleep(Duration::from_secs(10)).await;
        state.registry.remove_run(&mine);
        state.registry.inner().held.remove(&mine.run_id);
        state.registry.recheck();
    };
    let (result, ()) = tokio::join!(start, place);
    assert_eq!((result.err(), asked.elapsed().as_secs()), (Some(StartError::Busy), 15));
    drop(other);
}

/// The inherited slot or a free one, whichever is there first; the other goes to all.
#[tokio::test]
async fn a_successor_takes_the_first_slot_there_is() {
    let state = state(2);
    let (replaced, own, other) = (waiting(&state), slot(&state), slot(&state));
    let admission = admission(&state);
    let mut inherited = end_for_a_request(&state, &replaced);
    let mut wait = Box::pin(slot_for(&admission, None, inherited.slot.take()));
    assert!(now(&mut wait).await.is_none());
    drop(other);
    let got = now(&mut wait).await.expect("a slot is free").unwrap();
    drop(wait);
    assert_eq!(state.slots.available_permits(), 0, "never more processes than slots");
    gone(&state, &replaced, own);
    assert_eq!(state.slots.available_permits(), 1, "the inherited one was not used");
    // Its own, when that is there first, also for one that had it before it looked.
    let (replaced, own) = (waiting(&state), slot(&state));
    let mut inherited = end_for_a_request(&state, &replaced);
    gone(&state, &replaced, own);
    let second = slot_for(&admission, None, inherited.slot.take()).await.unwrap();
    drop((got, second));
    assert_eq!(state.slots.available_permits(), 2);
}

/// `max-runs` was lowered: the slot of the run that ends pays for that, successor or not.
#[tokio::test]
async fn an_owed_slot_is_taken_back_before_it_is_handed_over() {
    let state = state(2);
    let (replaced, own, other) = (waiting(&state), slot(&state), slot(&state));
    let admission = admission(&state);
    let mut inherited = end_for_a_request(&state, &replaced);
    let mut wait = Box::pin(slot_for(&admission, None, inherited.slot.take()));
    assert!(now(&mut wait).await.is_none());
    state.resize_slots(2, 1);
    gone(&state, &replaced, own);
    assert_eq!(wait.await.err(), Some(StartError::Busy), "one slot is left, and it is taken");
    assert!(!state.slots_owed());
    drop(other);
    assert_eq!(state.slots.available_permits(), 1);
}

/// From the moment a run is told to end its process is on its way out, whoever said so: a request
/// waits for its room instead of being refused, and its session goes on in a new run.
#[tokio::test]
async fn a_run_that_was_told_to_end_is_leaving_at_once() {
    let first = ChatRequest::new("haiku", vec![Message::User("one".into())]);
    for how in ["cancel", "cancel public", "evict", "mismatch", "abort"] {
        let state = state(1);
        let registry = &state.registry;
        let mut run = handle("haiku", Some("a"));
        Arc::get_mut(&mut run).unwrap().meta.public = how == "cancel public";
        let mut conversation = Conversation::new(Some(SESSION), &first, &state.limits(), Backend::Claude).unwrap();
        conversation.assistant("two".into(), &[]);
        *run.conversation() = Some(conversation);
        registry.insert_run(&run, None);
        registry.add_calls(&parked(), &run);
        if how != "mismatch" && how != "abort" {
            // An idle session's run, which its next turn would go on in.
            run.parked().as_mut().unwrap().calls.clear();
            run.conversation().as_mut().unwrap().idle = true;
        }
        let bystander = {
            let mut run = handle("haiku", Some("b"));
            Arc::get_mut(&mut run).unwrap().meta.key_id = Some("k2".into());
            run.parked().as_mut().unwrap().calls.clear();
            registry.insert_run(&run, None);
            run
        };
        let own = slot(&state);
        match how {
            "cancel" => assert!(registry.cancel(&run.run_id)),
            "cancel public" => assert_eq!(registry.cancel_public(), 1),
            "evict" => assert_eq!(registry.evict_parked(Some(&run.run_id)), 1),
            "abort" => registry.abort(&run),
            _ => {
                let results =
                    [ToolOut { id: "call_a".into(), text: "A".into(), is_error: false, images: vec![], notes: None }];
                assert!(matches!(continuation(registry, &results, "opus", Some(&key())), Continuation::Refuse));
            }
        }
        assert_eq!((registry.at_work(KEY_ID), places(&state)), (0, 1), "{how}");
        assert!(registry.by_call("call_a").is_none(), "{how}");
        let mut next = first.clone();
        next.messages.push(Message::Assistant { text: "two".into(), calls: vec![] });
        next.messages.push(Message::User("three".into()));
        let turn = registry.next_turn(SESSION, &key(), None, &run.meta, (&next, &state.limits()), Ok(())).unwrap();
        assert!(matches!(turn, Next::New(None)), "{how}: the session goes on in a run of its own");
        // It waits for the place and the slot of this one, and no other run is ended for it.
        let mut start = Box::pin(start(
            &state,
            &next,
            Some(key()),
            mpsc::channel(1).0,
            RunMeta { public: false, ..run.meta.clone() },
            Some(1),
            Default::default(),
        ));
        assert!(now(&mut start).await.is_none(), "{how}");
        gone(&state, &run, own);
        assert_eq!(start.await.err(), Some(StartError::Cli), "{how}");
        assert!(!bystander.evicted.load(Ordering::SeqCst), "{how}");
        assert_eq!((places(&state), state.slots.available_permits()), (0, 1), "{how}");
    }
}

/// While a request waits for room, the gateway starts to drain or to stop, or public access is
/// switched off (and on again): it is refused at once, and what it had is free.
#[tokio::test]
async fn a_request_that_waits_is_refused_when_it_may_no_longer_start() {
    for (what, public, refusal) in [
        ("drain", false, Some(StartError::Draining)),
        ("public off", true, Some(StartError::PublicOff)),
        ("public off and on", true, Some(StartError::PublicOff)),
        ("public off", false, None),
    ] {
        for place_first in [false, true] {
            let state = state(1);
            let (run, own) = (at_work(&state), slot(&state));
            state.registry.inner().leave(&run);
            if place_first {
                // Only the slot is still to come.
                state.registry.inner().held.get_mut(&run.run_id).unwrap().place = None;
            }
            let req = ChatRequest::new("haiku", vec![]);
            let meta = RunMeta { public, ..run.meta.clone() };
            let mut start =
                Box::pin(start(&state, &req, Some(key()), mpsc::channel(1).0, meta, Some(1), Default::default()));
            assert!(now(&mut start).await.is_none());
            match what {
                "drain" => state.draining.store(true, Ordering::SeqCst),
                _ => state.public.set(false).unwrap(),
            }
            if what == "public off and on" {
                state.registry.cancel_public();
                state.public.set(true).unwrap();
            }
            state.registry.recheck();
            assert_eq!(now(&mut start).await.map(|r| r.err()), refusal.map(Some), "{what}");
            drop(start);
            assert_eq!(places(&state), usize::from(!place_first), "only the run's own");
            gone(&state, &run, own);
            assert_eq!((places(&state), state.slots.available_permits()), (0, 1));
        }
    }
}

/// The run sees that it was ended only when its slot and place are its successor's: it gives
/// neither of them back to all.
#[test]
fn a_run_cannot_leave_between_its_end_and_its_successor() {
    let state = state(1);
    for round in 0..3000 {
        let (run, own, there) = (waiting(&state), slot(&state), AtomicBool::new(false));
        let inherited = std::thread::scope(|scope| {
            let actor = scope.spawn(|| {
                // Busy with the registry all the time, as other runs are: whoever lets go of it
                // half way is seen half way.
                while !run.evicted.load(Ordering::SeqCst) {
                    let _ = state.registry.len();
                    there.store(true, Ordering::SeqCst);
                }
                gone(&state, &run, own);
            });
            while !there.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let inherited = end_for_a_request(&state, &run);
            assert!(inherited.place.is_some() && inherited.slot.is_some(), "round {round}");
            assert!(state.registry.inner().take_place(KEY_ID, 1).is_none(), "round {round}");
            actor.join().unwrap();
            inherited
        });
        assert_eq!(state.slots.available_permits(), 0, "it is the successor's");
        drop(inherited);
        assert_eq!((places(&state), state.slots.available_permits()), (0, 1));
    }
}

/// The run of an idle session ends for another request while the session's next turn looks at it:
/// the turn finds it as it was, or gone, and never a session that is answering.
#[test]
fn a_session_is_not_busy_with_a_run_that_has_left() {
    let state = state(1);
    let first = ChatRequest::new("haiku", vec![Message::User("one".into())]);
    let edited = ChatRequest::new("haiku", vec![Message::User("two".into())]);
    for round in 0..3000 {
        let (run, own, there) = (waiting(&state), slot(&state), AtomicBool::new(false));
        run.parked().as_mut().unwrap().calls.clear();
        let mut conversation = Conversation::new(Some(SESSION), &first, &state.limits(), Backend::Claude).unwrap();
        conversation.idle = true;
        *run.conversation() = Some(conversation);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !there.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                drop(end_for_a_request(&state, &run));
                gone(&state, &run, own);
            });
            loop {
                // It may not start a run now, so it leaves the one that is there alone.
                let limits = state.limits();
                let may = Err(StartError::Busy);
                match state.registry.next_turn(SESSION, &key(), None, &run.meta, (&edited, &limits), may) {
                    Ok(Next::New(None)) => break,
                    Err(StartError::Busy) => there.store(true, Ordering::SeqCst),
                    _ => panic!("the session is busy, round {round}"),
                }
            }
        });
    }
}

/// What the CLI of a test does next.
enum Say {
    Line(serde_json::Value),
    /// The gateway fails as it reads this.
    Panic,
}

/// Stands in for a CLI's process inside the gateway: the test says what it prints, and when it is
/// gone.
pub(crate) struct Script {
    said: mpsc::UnboundedReceiver<Say>,
    pub(in crate::run) input: Option<mpsc::Sender<String>>,
    /// The gateway waits for the process to be gone; its end is up to the test.
    ending: watch::Sender<bool>,
    may_go: watch::Receiver<bool>,
    fails_as_it_ends: bool,
    _there: Arc<()>,
}

impl Script {
    pub(in crate::run) async fn next_line(&mut self) -> Line {
        match self.said.recv().await {
            Some(Say::Line(line)) => Line::Text(line.to_string()),
            Some(Say::Panic) => panic!("on purpose, in a test"),
            None => Line::End,
        }
    }

    pub(in crate::run) async fn stop(&mut self) {
        self.ending.send_replace(true);
        assert!(!self.fails_as_it_ends, "on purpose, in a test");
        let _ = self.may_go.wait_for(|may| *may).await;
    }
}

/// The test's end of a [`Script`].
struct Cli {
    say: mpsc::UnboundedSender<Say>,
    turns: mpsc::Receiver<String>,
    ending: watch::Receiver<bool>,
    may_go: watch::Sender<bool>,
    there: std::sync::Weak<()>,
}

impl Cli {
    /// A CLI that is gone as soon as the gateway wants it to be.
    fn new() -> (Cli, Script) {
        let ((say, said), (input, turns)) = (mpsc::unbounded_channel(), mpsc::channel(1));
        let ((ending, ends), (go, may_go)) = (watch::channel(false), watch::channel(true));
        let there = Arc::new(());
        let cli = Cli { say, turns, ending: ends, may_go: go, there: Arc::downgrade(&there) };
        (cli, Script { said, input: Some(input), ending, may_go, fails_as_it_ends: false, _there: there })
    }

    /// One that stays until the test lets it go.
    fn that_stays() -> (Cli, Script) {
        let (cli, script) = Cli::new();
        cli.may_go.send_replace(false);
        (cli, script)
    }

    fn says(&self, lines: &[serde_json::Value]) {
        for line in lines {
            self.say.send(Say::Line(line.clone())).unwrap();
        }
    }

    async fn is_ending(&mut self) {
        soon(self.ending.wait_for(|ending| *ending)).await.unwrap();
    }

    fn is_there(&self) -> bool {
        self.there.strong_count() > 0
    }
}

/// Nothing here takes long: a test that waits for what never comes says so.
async fn soon<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), future).await.expect("it never came")
}

fn run_by(script: Script) -> StartOptions {
    StartOptions { session: Some(SESSION), script: Some(script), ..Default::default() }
}

async fn launch_by(state: &Arc<State>, req: &ChatRequest, sink: mpsc::Sender<Event>, options: StartOptions) -> Actor {
    let meta = handle("haiku", None).meta.clone();
    soon(launch(state, req, Some(key()), sink, meta, Some(1), options)).await.unwrap()
}

/// Everything a run of the key had is there again.
fn all_back(state: &State) -> bool {
    let inner = state.registry.inner();
    (inner.places_of(KEY_ID), state.slots.available_permits()) == (0, state.limits().max_runs)
        && inner.held.is_empty()
        && inner.runs.is_empty()
        && inner.calls.is_empty()
}

fn event(event: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"type": "stream_event", "parent_tool_use_id": null, "event": event})
}

fn text(text: &str) -> serde_json::Value {
    event(serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}))
}

fn result(answer: &str) -> serde_json::Value {
    serde_json::json!({"type": "result", "is_error": false, "result": answer})
}

/// The lines with which a model asks for the tool `lookup`.
fn a_call() -> [serde_json::Value; 4] {
    use serde_json::json;
    let block = json!({"type": "tool_use", "id": "toolu_1", "name": "mcp__app__lookup", "input": {}});
    [
        event(json!({"type": "content_block_start", "index": 1, "content_block": block})),
        event(json!({"type": "content_block_stop", "index": 1})),
        event(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}})),
        event(json!({"type": "message_stop"})),
    ]
}

fn with_lookup() -> ChatRequest {
    let mut req = ChatRequest::new("haiku", vec![Message::User("hello".into())]);
    let parameters = serde_json::json!({});
    req.tools = vec![ToolDef { name: "lookup".into(), description: String::new(), parameters }];
    req
}

#[tokio::test]
async fn parked_run_ends_keep_both_the_cause_and_what_the_run_waited_for() {
    let mut reasons = std::collections::HashSet::new();
    for wait in [Wait::Idle, Wait::Tools] {
        for cause in [
            Some(Eviction::GlobalCapacity),
            Some(Eviction::KeyCapacity),
            Some(Eviction::Replacement),
            Some(Eviction::Operator),
            None,
        ] {
            let state = state(1);
            let registry = &state.registry;
            let (cli, script) = Cli::new();
            let (sink, mut events) = mpsc::channel(16);
            let mut actor = launch_by(&state, &with_lookup(), sink, run_by(script)).await;
            match wait {
                Wait::Idle => cli.says(&[text("one"), result("one")]),
                Wait::Tools => cli.says(&a_call()),
            }
            soon(async {
                tokio::select! {
                    end = actor.drive() => panic!("{}", end.describe()),
                    () = async {
                        while !matches!(events.recv().await.unwrap(), Event::Done(..) | Event::ToolCalls(..)) {}
                    } => {}
                }
            })
            .await;
            assert_eq!(actor.handle.info().idle, wait == Wait::Idle);
            match cause {
                Some(Eviction::GlobalCapacity) => drop(registry.evict_longest_parked(Some(&key())).unwrap()),
                Some(Eviction::KeyCapacity) => drop(registry.evict_longest_parked_of(KEY_ID, false, |_| true).unwrap()),
                Some(Eviction::Replacement) if wait == Wait::Tools => {
                    let id = actor.handle.parked().as_ref().unwrap().calls[0].gateway_id.clone();
                    let result = ToolOut { id, text: "A".into(), is_error: false, images: vec![], notes: None };
                    drop(abandon(registry, &[result], Some(&key())).unwrap());
                }
                Some(Eviction::Replacement) => drop(end_for_a_request(&state, &actor.handle)),
                Some(Eviction::Operator) => assert_eq!(registry.evict_parked(None), 1),
                None => actor.parked_until.as_mut().unwrap().0 = Instant::now(),
            }
            let end = soon(actor.drive()).await;
            assert_eq!(end, cause.map_or(End::FollowUpTimeout(wait), |why| End::Evicted(why, wait)));
            assert_eq!(end.is_failure(), cause.is_none() && wait == Wait::Tools);
            assert!(reasons.insert(end.describe()), "duplicate: {end:?}");
            actor.finish(end).await;
            assert_eq!(state.stats.json()["run_ends"][end.describe()], 1);
            assert!(all_back(&state));
        }
    }
}

#[tokio::test]
async fn a_safety_notice_while_parked_is_kept_without_counting_again() {
    use serde_json::json;
    let state = state(1);
    let (_cli, script) = Cli::new();
    let (sink, mut events) = mpsc::channel(16);
    let mut actor = launch_by(&state, &with_lookup(), sink, run_by(script)).await;
    let refused = event(json!({"type":"message_delta","delta":{"stop_reason":"refusal"}}));
    assert_eq!(actor.on_line(&refused.to_string()).await, None);
    assert_eq!(state.stats.diagnostics(Default::default()).claude_safety_stops, 1);
    for line in a_call() {
        assert_eq!(actor.on_line(&line.to_string()).await, None);
    }
    assert!(actor.sink.is_none());
    let Event::SafetyStop(first) = events.try_recv().unwrap() else { panic!("missing stop") };
    assert!(matches!(events.try_recv(), Ok(Event::ToolCalls(..))));
    let notice = json!({"type":"system","subtype":"model_refusal_fallback","api_refusal_category":"cyber"});
    assert_eq!(actor.on_line(&notice.to_string()).await, None);
    let update = &actor.safety.deferred[&first.id];
    assert_eq!(serde_json::to_value(update).unwrap()["category"], "cyber");
    assert_eq!(state.stats.diagnostics(Default::default()).claude_safety_stops, 1);
    actor.finish(End::CliFailed).await;
}

#[tokio::test]
async fn recorded_eviction_wins_even_when_drive_returns_a_failure() {
    for end in [End::FollowUpTimeout(Wait::Tools), End::RunTimeout, End::CliGone, End::CliFailed] {
        let state = state(1);
        let (_cli, script) = Cli::new();
        let (sink, _events) = mpsc::channel(16);
        let mut actor = launch_by(&state, &with_lookup(), sink, run_by(script)).await;
        for line in a_call() {
            assert_eq!(actor.on_line(&line.to_string()).await, None);
        }
        let tag = format!("run={} ", actor.handle.short_id());
        assert_eq!(state.registry.evict_parked(None), 1);
        // Model another ready branch winning select without polling the eviction notification.
        actor.finish(end).await;

        let reason = End::Evicted(Eviction::Operator, Wait::Tools).describe();
        assert_eq!(state.stats.json()["run_ends"][reason], 1, "{end:?}");
        assert!(state.stats.diagnostics(Default::default()).recent.is_empty(), "{end:?}");
        let (_, line) = log::tail(0, log::KEPT).into_iter().find(|(_, line)| line.contains(&tag)).unwrap();
        assert!(line.contains(&format!("run ended: {reason}")), "{end:?}: {line}");
        assert!(all_back(&state));
    }
}

#[tokio::test]
async fn run_diagnostics_use_the_status_id_and_only_a_configured_model() {
    for (asked, expected) in [("haiku", "haiku"), ("private-model-not-configured", "unknown")] {
        let state = state(1);
        let (_cli, script) = Cli::new();
        let (sink, _events) = mpsc::channel(1);
        let req = ChatRequest::new(asked, vec![Message::User("private prompt".into())]);
        let actor = launch_by(&state, &req, sink, run_by(script)).await;
        let id = actor.handle.info().id;
        let full = actor.handle.run_id.clone();
        actor.finish(End::CliFailed).await;
        let tag = format!("run={id} ");
        let (_, line) = log::tail(0, log::KEPT).into_iter().find(|(_, line)| line.contains(&tag)).unwrap();
        assert!(line.contains("run ended: the CLI reported an error (key phone, chat)"));
        assert!(line.contains(&format!("model={expected} duration_secs=")));
        assert!(!line.contains(&full) && !line.contains("private"));
        assert!(!state.stats.json().to_string().contains("private"));
    }
}

/// A client that reads slowly has not got the end of its answer yet. Nobody can end the run for
/// another request then, which would turn a finished answer into an error.
#[tokio::test]
async fn an_answer_that_waits_for_its_client_is_not_ended_for_another() {
    for tools in [false, true] {
        let state = state(1);
        let (cli, script) = Cli::new();
        let (sink, mut events) = mpsc::channel(1);
        let run = tokio::spawn(launch_by(&state, &with_lookup(), sink, run_by(script)).await.run());
        cli.says(&[text("one"), text("two")]);
        if tools {
            cli.says(&a_call());
        } else {
            cli.says(&[result("onetwo")]);
        }
        loop {
            match soon(events.recv()).await.expect("the answer") {
                Event::Text(t) if t == "one" => break,
                Event::Text(t) => panic!("{t}"),
                _ => {}
            }
        }
        // "two" fills the channel, and what ends the answer waits for its room. The time only
        // passes when the run has nothing else to do.
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::resume();
        assert_eq!(events.len(), 1);
        assert!(state.registry.evict_longest_parked(Some(&key())).is_none(), "tools: {tools}");
        assert!(state.registry.evict_longest_parked(Some(&Secret::new("b".into()))).is_none(), "tools: {tools}");
        assert!(matches!(soon(events.recv()).await, Some(Event::Text(t)) if t == "two"));
        let last = soon(events.recv()).await;
        assert!(if tools { matches!(last, Some(Event::ToolCalls(..))) } else { matches!(last, Some(Event::Done(..))) });
        // Now it waits, and may go.
        assert_eq!(state.registry.evict_parked(None), 1, "tools: {tools}");
        soon(run).await.unwrap();
        assert!(all_back(&state));
    }
}

/// The next turn of an idle session comes as its run is ending, or its CLI does not take it: the
/// turn lies there unread, the run waits for its process to be gone, or what writes to the CLI
/// has failed. The request has the run's place and slot at once, and nobody gets in between.
#[tokio::test]
async fn a_turn_that_an_idle_run_did_not_take_has_what_the_run_had() {
    let first = ChatRequest::new("haiku", vec![Message::User("hello".into())]);
    let mut next = first.clone();
    next.messages.push(Message::Assistant { text: "one".into(), calls: vec![] });
    next.messages.push(Message::User("more".into()));
    let meta = handle("haiku", None).meta.clone();
    for how in ["unread", "ending", "writer failed", "no writer"] {
        let state = state(1);
        let (mut cli, script) = Cli::that_stays();
        let (sink, mut events) = mpsc::channel(16);
        let mut actor = launch_by(&state, &first, sink, run_by(script)).await;
        cli.says(&[text("one"), result("one")]);
        // The run up to the moment it is idle.
        soon(async {
            tokio::select! {
                end = actor.drive() => panic!("{}", end.describe()),
                () = async { while !matches!(events.recv().await.expect("the answer"), Event::Done(..)) {} } => {}
            }
        })
        .await;
        match how {
            "writer failed" => cli.turns.close(),
            "no writer" => actor.writer = None,
            _ => {}
        }
        // The others are taken step by step.
        let run = if how == "ending" { Ok(tokio::spawn(actor.run())) } else { Err(actor) };
        let turn = state.registry.next_turn(SESSION, &key(), None, &meta, (&next, &state.limits()), Ok(()));
        let Ok(Next::Reuse(handle, input)) = turn else { panic!("{how}: the run is idle") };
        if how == "ending" {
            // As its idle time ends it.
            handle.abort.notify_one();
            cli.is_ending().await;
        }
        let (sink, _events) = mpsc::channel(16);
        let mut sent =
            Box::pin(send_turn(&state.registry, &handle, input, &next, Payer::new(&state, &meta, "haiku"), sink));
        let (run, inherited) = match run {
            Ok(run) => (run, soon(sent).await.expect_err(how)),
            Err(mut actor) => {
                assert!(now(&mut sent).await.is_none(), "{how}: it lies there");
                if how == "unread" {
                    // Its idle time is over at this moment.
                    let run = tokio::spawn(actor.finish(End::FollowUpTimeout(Wait::Idle)));
                    (run, soon(sent).await.expect_err(how))
                } else {
                    let end = soon(actor.drive()).await;
                    // Before the run does anything more.
                    let inherited = now(&mut sent).await.expect("an answer at once").expect_err(how);
                    (tokio::spawn(actor.finish(end)), inherited)
                }
            }
        };
        cli.is_ending().await;
        assert!(inherited.place.is_some() && inherited.slot.is_some(), "{how}");
        assert_eq!((places(&state), state.registry.at_work(KEY_ID)), (1, 1), "{how}: counted once");
        assert!(state.registry.inner().take_place(KEY_ID, 1).is_none(), "nobody comes in between");
        // Its own run starts when the process is gone, not before.
        let (own_cli, script) = Cli::new();
        let options = StartOptions { room_coming: Some(inherited), ..run_by(script) };
        let (sink, mut events) = mpsc::channel(16);
        let mut own = Box::pin(launch(&state, &next, Some(key()), sink, meta.clone(), Some(1), options));
        assert!(now(&mut own).await.is_none(), "{how}");
        cli.may_go.send_replace(true);
        let own = soon(own).await.unwrap();
        assert!(!cli.is_there(), "{how}: two processes with one slot");
        let own = tokio::spawn(own.run());
        own_cli.says(&[result("two")]);
        soon(async { while !matches!(events.recv().await.expect("the answer"), Event::Done(..)) {} }).await;
        assert_eq!(state.registry.evict_parked(None), 1);
        soon(own).await.unwrap();
        soon(run).await.unwrap();
        assert!(all_back(&state), "{how}");
    }
}

/// The gateway's own code fails in a run, as it reads the CLI's output or as it ends it: the run's
/// place, slot and entries come back, or go to the request it was ended for.
#[tokio::test]
async fn a_run_whose_code_fails_gives_everything_back() {
    for successor in [false, true] {
        for as_it_ends in [false, true] {
            let state = state(1);
            let (mut cli, mut script) = Cli::new();
            script.fails_as_it_ends = as_it_ends;
            let (sink, mut events) = mpsc::channel(16);
            let run = tokio::spawn(launch_by(&state, &with_lookup(), sink, run_by(script)).await.run());
            cli.says(&a_call());
            soon(async { while !matches!(events.recv().await.expect("the calls"), Event::ToolCalls(..)) {} }).await;
            let room_coming =
                successor.then(|| state.registry.evict_longest_parked_of(KEY_ID, true, |_| true).unwrap());
            if !(successor && as_it_ends) {
                cli.say.send(Say::Panic).unwrap();
            }
            // With both, the end that the successor asks for is the one that fails.
            cli.is_ending().await;
            assert_eq!(soon(run).await.is_err(), as_it_ends, "only a failure at the end ends the task");
            assert!(!cli.is_there());
            if !successor {
                assert!(all_back(&state), "as it ends: {as_it_ends}");
            }
            let (_cli, script) = Cli::new();
            let options = StartOptions { room_coming, ..run_by(script) };
            let next = launch_by(&state, &with_lookup(), mpsc::channel(1).0, options).await;
            assert_eq!((places(&state), state.slots.available_permits()), (1, 0));
            // Its task never runs, as when the gateway stops at once.
            drop(next);
            assert!(all_back(&state));
        }
    }
}

/// The client of a run whose code fails hears of it.
#[tokio::test]
async fn the_client_of_a_run_whose_code_fails_gets_an_error() {
    let state = state(1);
    let (cli, script) = Cli::that_stays();
    let (sink, mut events) = mpsc::channel(16);
    let run = tokio::spawn(launch_by(&state, &with_lookup(), sink, run_by(script)).await.run());
    cli.say.send(Say::Panic).unwrap();
    assert!(matches!(soon(events.recv()).await, Some(Event::Error(error)) if error.message == INTERNAL));
    // It may ask again at once: the request waits for this run's room.
    assert_eq!((state.registry.at_work(KEY_ID), places(&state)), (0, 1));
    cli.may_go.send_replace(true);
    soon(run).await.unwrap();
    assert!(all_back(&state));
}

/// The request has a slot, and then the key's limit is found lowered: the waiting run that goes for
/// it leaves its slot to all, not to a request that would have two.
#[tokio::test]
async fn a_request_never_holds_two_slots() {
    let state = state(2);
    let (parked, slot_of_parked, own) = (waiting(&state), slot(&state), slot(&state));
    let admission = admission(&state);
    let place = state.registry.inner().take_place(KEY_ID, 2).unwrap();
    // The limit is 1 by now.
    let mut again = Box::pin(place_for(&admission, (KEY_ID, 1), None, Some(place), None));
    assert!(now(&mut again).await.is_none());
    assert!(parked.evicted.load(Ordering::SeqCst));
    gone(&state, &parked, slot_of_parked);
    let place = soon(again).await.unwrap();
    assert_eq!((places(&state), state.slots.available_permits()), (1, 1), "the other slot is free");
    drop((place, own));
}

/// A session's saved thread is not taken from under the request that waits to go on in it, and is
/// still there when that request never starts.
#[tokio::test]
async fn a_waiting_requests_own_thread_is_kept_for_it() {
    for ends in ["leaves", "is refused"] {
        let state = state(2);
        let req = ChatRequest::new("haiku", vec![Message::User("one".into())]);
        let meta = handle("haiku", Some("a")).meta.clone();
        let scope = Registry::scope(SESSION, &key(), None, &meta);
        state.registry.inner().save(thread(&state, &req, scope));
        let busy = at_work(&state);
        let slots = [slot(&state), slot(&state)];
        let mut other = handle("haiku", Some("b"));
        Arc::get_mut(&mut other).unwrap().meta.key_id = Some("k2".into());
        state.registry.insert_run(&other, None);
        state.registry.inner().leave(&other);
        // The key has a place left for it, and it waits for the slot of the other key's run.
        let options = StartOptions { session: Some(SESSION), ..Default::default() };
        let mut start = Box::pin(start(&state, &req, Some(key()), mpsc::channel(1).0, meta.clone(), Some(2), options));
        assert!(now(&mut start).await.is_none());
        // Another run of the key starts and looks at what is kept.
        state.registry.trim_saved(KEY_ID, 2);
        let [one, two] = slots;
        gone(&state, &other, one);
        if ends == "leaves" {
            drop(start);
        } else {
            // Its CLI is not there.
            assert_eq!(soon(start).await.err(), Some(StartError::Cli));
        }
        assert_eq!(state.registry.inner().saved.iter().map(|s| s.scope).collect::<Vec<_>>(), [scope], "{ends}");
        // One run at work, one thread: with a limit of 1 the thread has to go.
        state.registry.trim_saved(KEY_ID, 1);
        assert!(state.registry.inner().saved.is_empty());
        gone(&state, &busy, two);
    }
}

/// Two sessions of a key start, and it has a saved thread of a third. While one of them may still
/// come to nothing, the other does not throw away a thread that has room without it.
#[tokio::test]
async fn a_run_that_has_not_started_costs_no_saved_thread() {
    let state = state(4);
    let req = ChatRequest::new("haiku", vec![Message::User("one".into())]);
    state.registry.inner().save(thread(&state, &req, [9; 32]));
    let kept = || state.registry.inner().saved.len();
    let meta = handle("haiku", None).meta.clone();
    let run = |session| {
        let (_cli, script) = Cli::new();
        let options = StartOptions { session: Some([session; 32]), ..run_by(script) };
        launch(&state, &req, Some(key()), mpsc::channel(1).0, meta.clone(), Some(2), options)
    };
    let place = state.registry.inner().take_place(KEY_ID, 2);
    let unstarted = Registry::admit(&state, &handle("haiku", Some("a")), (place, slot(&state)), |_| Ok(())).ok();
    let started = soon(run(2)).await.unwrap();
    assert_eq!((kept(), places(&state)), (1, 2), "both count for the limit, one for the thread");
    // Its CLI could not be started.
    drop(unstarted);
    assert_eq!(kept(), 1);
    let second = soon(run(3)).await.unwrap();
    assert_eq!(kept(), 0, "two runs are all the key may have");
    drop((started, second));
}

/// What a request counted can change before it ends a waiting run for its key's place: then no run
/// is ended for nothing, and the request looks again.
#[tokio::test]
async fn a_waiting_run_is_ended_only_if_that_is_still_needed() {
    // After a limit was lowered from 4 to 3 two requests with a place are one run too many. For
    // one without a place the key is full.
    let cases = [
        ("another ends one", true, true),
        ("another ends the only one", true, false),
        ("the limit is back", true, true),
        ("a place is free", false, true),
    ];
    for (what, has_place, two_wait) in cases {
        let mut state = state(6);
        let mut keys = KeyFile::default();
        let limited = |runs| KeyOptions { max_runs: Some(runs), ..Default::default() };
        let id = keys.generate("phone", limited(3)).unwrap().1.id;
        let file = KeysFile::new(&keys);
        Arc::get_mut(&mut state).unwrap().keys = KeyStore::new(vec![], Some(file.0.clone())).unwrap();
        let mine = || {
            let mut run = handle("haiku", Some("a"));
            Arc::get_mut(&mut run).unwrap().meta.key_id = Some(id.clone());
            state.registry.insert_run(&run, None);
            run
        };
        let first = mine();
        let second = two_wait.then(mine);
        let _at_work = (!two_wait).then(|| state.registry.inner().take_place(&id, 9));
        let ended = what.starts_with("another");
        let other = Mutex::new(state.registry.inner().take_place(&id, 9));
        let own = has_place.then(|| state.registry.inner().take_place(&id, 9).unwrap());
        let mut admission = admission(&state);
        admission.in_between = Some(Box::new(|| match what {
            _ if ended => drop(state.registry.end_waiting(&first, Some(false), |_| true)),
            "the limit is back" => {
                keys_limit(&file, &id, 4);
                state.reload_keys(true).unwrap();
            }
            _ => drop(other.lock().unwrap().take()),
        }));
        let mut place = Box::pin(place_for(&admission, (&id, 3), None, own, None));
        let there = now(&mut place).await;
        assert!(second.is_none_or(|run| !run.evicted.load(Ordering::SeqCst)), "{what}: ended for nothing");
        assert_eq!(first.evicted.load(Ordering::SeqCst), ended, "{what}");
        if ended {
            assert!(there.is_none(), "{what}: it waits for that one");
            gone(&state, &first, slot(&state));
            soon(place).await.unwrap();
        } else {
            assert!(there.expect(what).is_ok());
        }
    }
}

/// A keys file of the test's own.
struct KeysFile(std::path::PathBuf);

impl KeysFile {
    fn new(keys: &KeyFile) -> KeysFile {
        let file = KeysFile(std::env::temp_dir().join(format!("gateway-keys-{}.json", random_hex(8).unwrap())));
        keys.save(&file.0).unwrap();
        file
    }
}

impl Drop for KeysFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The limit as another program writes it into the file.
fn keys_limit(file: &KeysFile, id: &str, runs: usize) {
    let mut keys = KeyFile::load(&file.0).unwrap();
    keys.keys.iter_mut().find(|key| key.id == id).unwrap().max_runs = Some(runs);
    keys.save(&file.0).unwrap();
}

/// A request waits for the place of a run that is leaving. It goes on as soon as there is another:
/// one that a request gave back, or one more under a raised limit.
#[tokio::test]
async fn a_request_that_waits_for_a_place_sees_every_place_that_comes() {
    use serde_json::json;
    for how in ["given back", "key_set", "reload", "file", "max-runs"] {
        let mut state = state(2);
        let mut keys = KeyFile::default();
        let own_limit = (how != "max-runs").then_some(1);
        let id = keys.generate("phone", KeyOptions { max_runs: own_limit, ..Default::default() }).unwrap().1.id;
        let file = KeysFile::new(&keys);
        Arc::get_mut(&mut state).unwrap().keys = KeyStore::new(vec![], Some(file.0.clone())).unwrap();
        let mut leaving = handle("haiku", Some("a"));
        Arc::get_mut(&mut leaving).unwrap().meta.key_id = Some(id.clone());
        let mut other = None;
        if how == "given back" {
            keys_limit(&file, &id, 2);
            state.keys.reload(true).unwrap();
            other = state.registry.inner().take_place(&id, 2);
        }
        state.registry.insert_run(&leaving, None);
        state.registry.inner().leave(&leaving);
        let admission = admission(&state);
        let mut place = Box::pin(place_for(&admission, (&id, 1), None, None, None));
        assert!(now(&mut place).await.is_none(), "{how}");
        let ok = |answer: serde_json::Value| assert_eq!(answer["ok"], true, "{how}: {answer}");
        match how {
            "given back" => drop(other),
            "key_set" => ok(crate::admin::handle(
                &state,
                &json!({"cmd": "key_set", "name": id, "max_runs": 2, "models": null, "routes": null, "expires": "keep"}),
            )
            .await),
            "max-runs" => {
                ok(crate::admin::handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": "4"})).await)
            }
            _ => {
                keys_limit(&file, &id, 2);
                if how == "reload" {
                    ok(crate::admin::handle(&state, &json!({"cmd": "reload"})).await);
                } else {
                    // As the gateway looks at the file by itself.
                    assert!(state.reload_keys(false).unwrap());
                }
            }
        }
        assert!(now(&mut place).await.expect(how).is_ok(), "{how}");
        assert!(state.registry.is_leaving(&leaving), "the run is still there");
    }
}

/// The key's limit may be lowered at any time before the run is there: it is looked at in the
/// step that puts the run in.
#[tokio::test]
async fn a_run_is_put_in_only_within_the_limit_of_that_moment() {
    let state = state(2);
    let busy = at_work(&state);
    let place = state.registry.inner().take_place(KEY_ID, 2);
    let run = handle("haiku", Some("a"));
    let within = |cap| move |inner: &Inner| within_limit(inner, KEY_ID, cap);
    let refused = Registry::admit(&state, &run, (place, slot(&state)), within(1));
    assert_eq!(refused.err(), Some(StartError::KeyBusy));
    assert_eq!((places(&state), state.slots.available_permits()), (1, 2), "what it had is free");
    let place = state.registry.inner().take_place(KEY_ID, 2);
    let there = Registry::admit(&state, &run, (place, slot(&state)), within(2)).ok().unwrap();
    assert_eq!((places(&state), state.slots.available_permits()), (2, 1));
    drop(there);
    state.registry.remove_run(&busy);
    assert_eq!((places(&state), state.slots.available_permits()), (1, 2));
}

/// The queue has a slot for a request that it has not seen, because its own came at the same
/// moment or because it leaves. `max-runs` was lowered since: that slot pays for it.
#[tokio::test]
async fn a_slot_the_queue_gave_and_nobody_took_pays_what_is_owed() {
    for how in ["its own is there", "it leaves"] {
        let state = state(2);
        let (replaced, own, other) = (waiting(&state), slot(&state), slot(&state));
        let admission = admission(&state);
        let mut inherited = end_for_a_request(&state, &replaced);
        let mut wait = Box::pin(slot_for(&admission, None, inherited.slot.take()));
        assert!(now(&mut wait).await.is_none());
        // Both before the request is looked at again.
        if how == "its own is there" {
            gone(&state, &replaced, own);
            drop(other);
            state.resize_slots(2, 1);
            let got = now(&mut wait).await.expect("both are there").unwrap();
            drop(wait);
            assert!(!state.slots_owed(), "{how}");
            assert_eq!(state.slots.available_permits(), 0, "{how}: one slot, and it is taken");
            drop(got);
        } else {
            drop(other);
            state.resize_slots(2, 1);
            drop(wait);
            gone(&state, &replaced, own);
        }
        assert!(!state.slots_owed(), "{how}");
        assert_eq!(state.slots.available_permits(), 1, "{how}");
    }
}
