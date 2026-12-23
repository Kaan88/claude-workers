//! Runs that leave, and who gets their slot and their place (see `Leaving`).
use super::conversation::{Conversation, Next, Saved};
use super::tests::{admission, handle, parked};
use super::*;
use crate::openai::Message;
use std::future::Future;

const KEY_ID: &str = "k1";
const SESSION: [u8; 32] = [1; 32];

fn state(max_runs: usize) -> Arc<State> {
    let mut config = crate::state::tests::config();
    config.limits.max_runs = max_runs;
    config.claude = std::env::temp_dir().join("model-gateway-no-such-cli");
    Arc::new(crate::state::tests::state_with(config))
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

/// Two runs at once and a thread kept for another session: neither a run that is replaced nor one
/// whose process is still ending counts a second time and costs that session its thread.
#[tokio::test]
async fn a_run_that_leaves_takes_no_saved_threads_place() {
    let state = state(8);
    let req = ChatRequest::new("gpt", vec![]);
    let saved = Saved {
        dir: RunDir::create(&random_hex(16).unwrap()).unwrap(),
        thread: "t".into(),
        offset: 0,
        total: Usage::default(),
        scope: [9; 32],
        key_id: Some(KEY_ID.into()),
        expires: Instant::now() + Duration::from_secs(60),
        conversation: Conversation::new(Some(SESSION), &req, &state.limits(), Backend::Codex).unwrap(),
        tools: vec![],
    };
    state.registry.inner().saved.push_back(saved);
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
        state.registry.inner().leaving.remove(&mine.run_id);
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
                let results = [ToolOut { id: "call_a".into(), text: "A".into(), is_error: false, images: vec![] }];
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
                state.registry.inner().leaving.get_mut(&run.run_id).unwrap().key_id = None;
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
            assert_eq!(state.registry.inner().starting.of(KEY_ID), 0);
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

/// A CLI made of a few lines of shell: what it prints for the first turn, then an answer for each
/// turn that follows.
#[cfg(unix)]
struct Cli(std::path::PathBuf);

#[cfg(unix)]
impl Cli {
    fn new(first_turn: &[serde_json::Value]) -> Cli {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("model-gateway-cli-{}", random_hex(8).unwrap()));
        let lines: String = first_turn.iter().map(|v| format!("{v}\n")).collect();
        // Written by another process: one of this process's that is started at the same moment
        // would hold the file open for writing, and it could not be run.
        let mut write = std::process::Command::new("sh")
            .args(["-c", "cat > \"$0\" && chmod 700 \"$0\""])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let script = format!(
            "#!/bin/sh\nread -r turn\ncat <<'END'\n{lines}END\n\
             while read -r turn; do echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"next\"}}'; done\n"
        );
        write.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        assert!(write.wait().unwrap().success());
        Cli(path)
    }

    fn state(&self, max_runs: usize) -> Arc<State> {
        let mut config = crate::state::tests::config();
        config.limits.max_runs = max_runs;
        config.claude = self.0.clone();
        let mut state = crate::state::tests::state_with(config);
        state.child_env = std::env::var_os("PATH").map(|path| ("PATH".into(), path)).into_iter().collect();
        // Without its sender the gateway would be shutting down.
        let (stop, shutdown) = watch::channel(false);
        std::mem::forget(stop);
        state.shutdown = shutdown;
        Arc::new(state)
    }
}

#[cfg(unix)]
impl Drop for Cli {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn event(event: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"type": "stream_event", "parent_tool_use_id": null, "event": event})
}

#[cfg(unix)]
fn text(text: &str) -> serde_json::Value {
    event(serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}))
}

#[cfg(unix)]
fn result(answer: &str) -> serde_json::Value {
    serde_json::json!({"type": "result", "is_error": false, "result": answer})
}

#[cfg(unix)]
fn in_session() -> StartOptions {
    StartOptions { session: Some(SESSION), ..Default::default() }
}

/// A client that reads slowly has not got the end of its answer yet. Nobody can end the run for
/// another request then, which would turn a finished answer into an error.
#[cfg(unix)]
#[tokio::test]
async fn an_answer_that_waits_for_its_client_is_not_ended_for_another() {
    use serde_json::json;
    let block = json!({"type": "tool_use", "id": "toolu_1", "name": "mcp__app__lookup", "input": {}});
    let calls = [
        event(json!({"type": "content_block_start", "index": 1, "content_block": block})),
        event(json!({"type": "content_block_stop", "index": 1})),
        event(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}})),
        event(json!({"type": "message_stop"})),
    ];
    for tools in [false, true] {
        let mut lines = vec![text("one"), text("two")];
        if tools {
            lines.extend(calls.clone());
        } else {
            lines.push(result("onetwo"));
        }
        let cli = Cli::new(&lines);
        let state = cli.state(1);
        let mut req = ChatRequest::new("haiku", vec![Message::User("hello".into())]);
        req.tools = vec![ToolDef { name: "lookup".into(), description: String::new(), parameters: json!({}) }];
        let meta = handle("haiku", None).meta.clone();
        let (sink, mut events) = mpsc::channel(1);
        let run = start(&state, &req, Some(key()), sink, meta, Some(1), in_session()).await.unwrap();
        loop {
            match events.recv().await.expect("the answer") {
                Event::Text(t) if t == "one" => break,
                Event::Text(t) => panic!("{t}"),
                _ => {}
            }
        }
        // "two" fills the channel, and what ends the answer waits for its room.
        while events.is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(state.registry.evict_longest_parked(Some(&key())).is_none(), "tools: {tools}");
        assert!(state.registry.evict_longest_parked(Some(&Secret::new("b".into()))).is_none(), "tools: {tools}");
        assert!(matches!(events.recv().await, Some(Event::Text(t)) if t == "two"));
        let last = events.recv().await;
        assert!(if tools { matches!(last, Some(Event::ToolCalls(..))) } else { matches!(last, Some(Event::Done(..))) });
        // Now it waits, and may go.
        assert_eq!(state.registry.evict_parked(None), 1, "tools: {tools}");
        run.await.unwrap();
        assert_eq!((places(&state), state.slots.available_permits()), (0, 1));
    }
}

/// The next turn of an idle session comes as its run is ending: before the run looks at it, or
/// while the run's process is being ended. The request has the run's place and slot at once.
#[cfg(unix)]
#[tokio::test]
async fn a_turn_that_an_idle_run_did_not_take_has_what_the_run_had() {
    let cli = Cli::new(&[text("one"), result("one")]);
    let state = cli.state(1);
    let first = ChatRequest::new("haiku", vec![Message::User("hello".into())]);
    let mut next = first.clone();
    next.messages.push(Message::Assistant { text: "one".into(), calls: vec![] });
    next.messages.push(Message::User("more".into()));
    let meta = handle("haiku", None).meta.clone();
    let mut refused = [0, 0];
    for round in 0..200 {
        if refused.iter().all(|n| *n >= 3) {
            break;
        }
        let ending = round % 2;
        let (sink, mut events) = mpsc::channel(16);
        let run = start(&state, &first, Some(key()), sink, meta.clone(), Some(1), in_session()).await.unwrap();
        while !matches!(events.recv().await.expect("the answer"), Event::Done(..)) {}
        let turn = state.registry.next_turn(SESSION, &key(), None, &meta, (&next, &state.limits()), Ok(()));
        let Ok(Next::Reuse(handle, input)) = turn else { panic!("the run is idle") };
        // As its idle time ends it.
        handle.abort.notify_one();
        while ending == 1 && !state.registry.is_leaving(&handle) {
            tokio::task::yield_now().await;
        }
        let (sink, _events) = mpsc::channel(16);
        let payer = Payer::new(&state, &meta, "haiku");
        // The run may see either first, the turn or that it must end.
        if let Err(inherited) = send_turn(&state.registry, &handle, input, &next, payer, sink).await {
            assert!(inherited.place.is_some() && inherited.slot.is_some(), "round {round}");
            assert_eq!((places(&state), state.registry.at_work(KEY_ID)), (1, 1), "counted once");
            assert!(state.registry.inner().take_place(KEY_ID, 1).is_none(), "nobody comes in between");
            let options = StartOptions { room_coming: Some(inherited), ..Default::default() };
            let (sink, mut events) = mpsc::channel(16);
            let own = start(&state, &next, Some(key()), sink, meta.clone(), Some(1), options).await.unwrap();
            while events.recv().await.is_some() {}
            own.await.unwrap();
            refused[ending] += 1;
        }
        state.registry.cancel(&handle.run_id);
        run.await.unwrap();
        assert_eq!((places(&state), state.slots.available_permits()), (0, 1), "round {round}");
        assert!(state.registry.inner().leaving.is_empty());
    }
    assert!(refused.iter().all(|n| *n > 0), "{refused:?}");
}
