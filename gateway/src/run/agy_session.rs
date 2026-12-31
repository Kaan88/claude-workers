//! A completed AGY session owns no process, credentials, or prompt text. AGY stores its
//! databases alongside the operator's chats. Never enumerate them or accept an ID from
//! a client. A fresh CLI must attest to step zero in our random workspace, and the DB
//! must contain that workspace and conversation ID. Recheck it before reuse or cleanup.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) mod recovery;

type Hash = [u8; 32];

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'4',
            19 => matches!(b, b'8' | b'9' | b'a' | b'b'),
            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
        })
}

fn database(id: &str) -> Option<PathBuf> {
    if !uuid(id) {
        return None;
    }
    let mut dir = PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?);
    if !dir.is_absolute() {
        return None;
    }
    for child in [".gemini", "antigravity-cli", "conversations"] {
        dir.push(child);
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
    }
    Some(dir.join(format!("{id}.db")))
}

fn scan_file(path: &Path, meta: &fs::Metadata, id: &str, workspace: &str, digest: &mut Sha256) -> Option<bool> {
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(meta) != 1 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut reader = (&file).take(meta.len());
    digest.update(meta.len().to_le_bytes());
    let mut buf = vec![0; 64 * 1024];
    let mut carry = 0;
    let mut found_workspace = false;
    let mut found_id = false;
    loop {
        let n = reader.read(&mut buf[carry..]).ok()?;
        if n == 0 {
            break;
        }
        digest.update(&buf[carry..carry + n]);
        let end = carry + n;
        found_workspace |= memchr::memmem::find(&buf[..end], workspace.as_bytes()).is_some();
        found_id |= memchr::memmem::find(&buf[..end], id.as_bytes()).is_some();
        carry = end.min(workspace.len().max(id.len()).saturating_sub(1));
        buf.copy_within(end - carry..end, 0);
    }
    let after = file.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (after.dev(), after.ino()) || after.nlink() != 1 {
            return None;
        }
    }
    (reader.limit() == 0 && meta.len() == after.len() && meta.modified().ok()? == after.modified().ok()?)
        .then_some(found_workspace && found_id)
}

fn fingerprint(id: &str, workspace: &str) -> Option<Hash> {
    let db = database(id)?;
    let mut digest = Sha256::new();
    let mut own = false;
    // SQLite's -shm is a scratch index that can change even when only readers open the DB.
    for (index, suffix) in ["", "-wal", "-journal"].into_iter().enumerate() {
        let mut path = db.as_os_str().to_owned();
        path.push(suffix);
        let path = PathBuf::from(path);
        match path.symlink_metadata() {
            Ok(meta) => {
                digest.update([1]);
                let names_run = scan_file(&path, &meta, id, workspace, &mut digest)?;
                // An uncheckpointed SQLite page may live only in the WAL. The rollback
                // journal is checked but is not evidence that the conversation is ours.
                own |= index <= 1 && names_run;
            }
            Err(e) if index != 0 && e.kind() == std::io::ErrorKind::NotFound => digest.update([0]),
            Err(_) => return None,
        }
    }
    own.then(|| digest.finalize().into())
}

fn exact_preview(text: &str, id: &str) -> bool {
    let mut rows = text.lines().filter_map(|l| l.split_whitespace().next()).filter(|word| uuid(word));
    text.starts_with("Matched 1 conversation(s) to delete ") && rows.next() == Some(id) && rows.next().is_none()
}

#[derive(Debug)]
pub(super) struct Owned {
    id: String,
    workspace: String,
    fingerprint: Hash,
}

fn workspace_of(run_id: &str) -> String {
    format!("model-gateway-{run_id}")
}

/// Whether the CLI of this run said that the conversation is the run's own: begun in its random
/// workspace, or the one the gateway told it to go on in.
fn attested(init: &agy::Init, run_id: &str, resumed: Option<&str>) -> bool {
    let own = match (resumed, init.first_step) {
        (None, Some(0)) => true,
        (Some(id), Some(n)) => n > 0 && id == init.id,
        _ => false,
    };
    own && uuid(&init.id) && Path::new(&init.cwd).ends_with(Path::new(&workspace_of(run_id)).join("work"))
}

impl Owned {
    async fn checkpoint(init: &agy::Init, run_id: &str, resumed: Option<&str>, prior: Option<&Self>) -> Option<Self> {
        if !attested(init, run_id, resumed) {
            return None;
        }
        let workspace = workspace_of(run_id);
        let id = init.id.clone();
        let previous = prior.filter(|p| p.id == id).map(|p| p.workspace.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(fingerprint) = fingerprint(&id, &workspace) {
                return Some(Self { fingerprint, id, workspace });
            }
            // Some resumed databases still name their original workspace.
            let workspace = previous?;
            Some(Self { fingerprint: fingerprint(&id, &workspace)?, id, workspace })
        })
        .await
        .ok()?
    }

    async fn refresh(mut self) -> Option<Self> {
        tokio::task::spawn_blocking(move || {
            self.fingerprint = fingerprint(&self.id, &self.workspace)?;
            Some(self)
        })
        .await
        .ok()?
    }

    async fn intact(&self) -> bool {
        let (id, workspace) = (self.id.clone(), self.workspace.clone());
        tokio::task::spawn_blocking(move || fingerprint(&id, &workspace)).await.ok().flatten() == Some(self.fingerprint)
    }

    async fn clean(self, state: &State) {
        let Some(exe) = &state.config.agy else { return };
        if !self.intact().await {
            return;
        }
        let command = |flag: &str| {
            let mut cmd = tokio::process::Command::new(exe);
            cmd.env_clear()
                .envs(state.agy_env.iter().cloned())
                .current_dir(&state.config.state_dir)
                .args(["conversations", "clean", flag, &self.id])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            cmd
        };
        // Refuse unfamiliar output or an ambiguous selection. Never invoke a blanket
        // clean, even on a dedicated gateway account. Do not log conversation titles.
        let Ok(Ok(preview)) = timeout(Duration::from_secs(10), command("--dry-run").output()).await else { return };
        let text = String::from_utf8_lossy(&preview.stdout);
        if !preview.status.success() || !exact_preview(&text, &self.id) || !self.intact().await {
            return;
        }
        let result = timeout(Duration::from_secs(10), command("--yes").stdout(Stdio::null()).status()).await;
        if !matches!(result, Ok(Ok(s)) if s.success()) {
            log::line(format_args!("Antigravity could not remove an expired gateway conversation"));
        }
    }
}

#[derive(Debug)]
struct Saved {
    scope: Hash,
    report: String,
    conversation: conversation::Conversation,
    total: Usage,
    expires: Instant,
    owned: Owned,
    /// Its place among the saves (see `Store::save`).
    number: u64,
}

#[derive(Debug, Default)]
pub(super) struct Store {
    pub(super) recovery: recovery::Recovery,
    saved: VecDeque<Saved>,
    retired: VecDeque<Owned>,
    saves: u64,
}

/// A kept conversation taken out of the store for one request. Unless its new process starts
/// (`spent`), it goes back when this is dropped.
pub(crate) struct Reserved {
    state: Arc<State>,
    saved: Option<Saved>,
}

impl Reserved {
    fn new(state: &Arc<State>, saved: Saved) -> Self {
        Self { state: state.clone(), saved: Some(saved) }
    }

    /// The conversation to go on in, if its database is as the gateway left it. A missing or
    /// externally changed file must never be passed to --conversation.
    pub(super) async fn usable(&self, req: &ChatRequest, limits: &Limits) -> Result<(String, Usage, String), Restart> {
        let saved = self.saved.as_ref().ok_or(Restart::AgyUnavailable)?;
        if saved.expires <= Instant::now() {
            return Err(Restart::AgyUnavailable);
        }
        if let Some(why) = saved.conversation.agy_change(req, limits) {
            return Err(why);
        }
        if !saved.owned.intact().await {
            return Err(Restart::AgyUnavailable);
        }
        Ok((saved.owned.id.clone(), saved.total, saved.report.clone()))
    }

    pub(super) fn spent(mut self, resumed: Option<&str>, restart: Option<Restart>) {
        let Some(saved) = self.saved.take() else { return };
        // Recovering an interrupted exchange can displace a different idle conversation
        // without starting fresh. Only the database actually resumed passes to the actor.
        if resumed == Some(saved.owned.id.as_str()) {
            return;
        }
        if let Some(why) = restart {
            why.log(&self.state.registry, &saved.report);
        }
        self.state.registry.inner().agy.retired.push_back(saved.owned);
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let Some(saved) = self.saved.take() else { return };
        let most = self.state.limits().max_runs;
        let mut inner = self.state.registry.inner();
        let store = &mut inner.agy;
        if store.saved.iter().any(|s| s.scope == saved.scope) {
            store.retired.push_back(saved.owned);
            return;
        }
        // Back in its place: the oldest goes first when there are too many.
        let at = store.saved.iter().position(|s| s.number > saved.number).unwrap_or(store.saved.len());
        store.saved.insert(at, saved);
        store.trim(most);
    }
}

impl Store {
    fn take(&mut self, scope: Hash) -> Option<Saved> {
        let index = self.saved.iter().position(|s| s.scope == scope)?;
        self.saved.remove(index)
    }

    fn save(&mut self, mut saved: Saved) {
        self.saves += 1;
        saved.number = self.saves;
        self.saved.push_back(saved);
    }

    fn trim(&mut self, most: usize) {
        while self.saved.len() > most {
            self.retired.extend(self.saved.pop_front().map(|old| old.owned));
        }
    }
}

pub(super) fn replay_fits(req: &ChatRequest) -> bool {
    let viewer = agy::viewer_name(req.all_tools());
    // Any nonce of the length `start` uses.
    req.prompt(&"0".repeat(16)).1.marked_text(&viewer).len() <= agy::MAX_INPUT_BYTES
}

/// Before any run is ended for a fresh AGY request: refuses one that is too long, and takes
/// the kept conversation for one that fits only by going on in it.
pub(crate) async fn reserve(
    state: &Arc<State>,
    req: &ChatRequest,
    limits: &Limits,
    session: Option<Hash>,
    key: Option<&Secret>,
    meta: &RunMeta,
) -> Result<Option<Reserved>, StartError> {
    let over = |text: String| text.len() > agy::MAX_INPUT_BYTES;
    if replay_fits(req) {
        return Ok(None);
    }
    let viewer = agy::viewer_name(req.all_tools());
    let too_long = StartError::AgyReplayTooLong;
    let Some(openai::Message::User(user)) = req.messages.last() else { return Err(too_long) };
    if over(user.clone().not_a_command().marked_text(&viewer)) {
        return Err(StartError::AgyInputTooLong);
    }
    let (id, key) = session.zip(key).ok_or(too_long)?;
    let scope = Registry::scope(id, key, None, meta);
    let reserved = claim(state, scope).ok_or(too_long)?;
    reserved.usable(req, limits).await.map_err(|_| too_long)?;
    Ok(Some(reserved))
}

/// Whether the message that gives a waiting run these results and the user's words is sure to be
/// short enough (see [`Actor::resume_agy`]). Asked before its process is ended for them. It is
/// written as it will be, with the calls the client left out; only names and arguments, which
/// the run's actor has, count as the longest there can be.
pub(crate) fn words_fit(handle: &RunHandle, results: &[ToolOut], words: &openai::Content) -> bool {
    let calls = handle.parked().as_ref().map(|parked| parked.calls.clone()).unwrap_or_default();
    // What does not belong to these calls is refused by `continuation`.
    let Some(replies) = map_results(&calls, results) else { return true };
    let long = handle.long_results.as_ref();
    let told = |(_, mut reply): (String, ToolReply)| {
        if let Some(long) = long {
            long.append_picture_markers(&mut reply.text, &reply.images);
            reply.text = long.preview(reply.text, reply.is_error, reply.notes);
        }
        openai::Answered { name: "n".repeat(64), arguments: "a".repeat(ARGUMENTS_TOLD + 3), reply }
    };
    let told: Vec<_> = replies.into_iter().map(told).collect();
    let viewer = long.map_or(agy::VIEWER, |long| &long.view);
    openai::results_then_words(&told, words, &"0".repeat(16), viewer).len() <= agy::MAX_INPUT_BYTES
}

/// Reserve even a mismatch until the replacement actually starts. Do not hash history under the registry lock.
pub(super) fn claim(state: &Arc<State>, scope: Hash) -> Option<Reserved> {
    let saved = state.registry.inner().agy.take(scope)?;
    Some(Reserved::new(state, saved))
}

impl Registry {
    /// Gives up the kept conversation of a session that goes on without it.
    pub(super) fn retire_agy(&self, scope: Hash) {
        let store = &mut self.inner().agy;
        if let Some(saved) = store.take(scope) {
            store.retired.push_back(saved.owned);
        }
    }

    async fn expire_agy(&self, state: &State, all: bool) {
        loop {
            let most = state.limits().max_runs;
            let (expired, dir) = {
                let mut inner = self.inner();
                let store = &mut inner.agy;
                if let Some((owned, dir)) = store.recovery.expired(all, most) {
                    (owned, Some(dir))
                } else if let Some(item) = store.retired.pop_front() {
                    (item, None)
                } else if let Some(saved) = store
                    .saved
                    .iter()
                    .position(|s| all || s.expires <= Instant::now())
                    .and_then(|i| store.saved.remove(i))
                {
                    (saved.owned, None)
                } else {
                    return;
                }
            };
            expired.clean(state).await;
            if let Some(dir) = dir {
                dir.remove().await;
            }
        }
    }
}

/// Separate from key reloads: a slow CLI cleanup must not delay revocation.
pub(crate) async fn maintenance(state: Arc<State>, mut done: oneshot::Receiver<()>) {
    if state.config.agy.is_none() {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = tick.tick() => state.registry.expire_agy(&state, false).await,
            _ = &mut done => break,
        }
    }
    state.registry.expire_agy(&state, true).await;
}

pub(super) struct Retry {
    pub report: String,
    pub args: Vec<std::ffi::OsString>,
    /// None when replaying the full history would truncate the question.
    pub input: Option<String>,
    pub history: Option<conversation::Conversation>,
}

impl Actor {
    /// The file can disappear between checking it and AGY opening it. Only a
    /// pre-init, zero-turn "not found" permits sending the full request once.
    pub(super) async fn retry_missing_agy(&mut self) -> Result<(), End> {
        let retry = self.agy_retry.take().ok_or(End::CliGone)?;
        if let Some(exchange) = self.agy_exchange.as_mut() {
            exchange.replay();
        }
        log::line(format_args!(
            "Antigravity restart: saved conversation not found before accepting input {}",
            retry.report
        ));
        let Some(input) = retry.input else {
            self.emit(Event::Error(agy::REPLAY_TOO_LONG.into())).await;
            return Err(End::CliFailed);
        };
        let Process::Pipe { child, pid, .. } = &mut self.process else { return Err(End::Internal) };
        // Once waited, the old process group ID must not be signalled again.
        timeout(Duration::from_secs(2), child.wait()).await.map_err(|_| End::CliGone)?.map_err(|_| End::CliGone)?;
        *pid = None;
        if let Some(owned) = self.agy_previous.take() {
            self.state.registry.inner().agy.retired.push_back(owned);
        }
        self.agy_id = None;
        self.agy = Some(agy::Translator::default());
        if let Some(history) = retry.history {
            *self.handle.conversation() = Some(history);
        }
        self.spawn_agy(retry.args, input)?;
        Restart::AgyUnavailable.log(&self.state.registry, &retry.report);
        Ok(())
    }

    /// Gives the user's words to a turn that waits for tool results. AGY reads a further line of
    /// its input only when the turn is over (1.6.3), so its process is ended, and a new one goes
    /// on with the same conversation: it gets the results as data and then the words, in one
    /// message of the user's. AGY keeps every step as it is made, so nothing is lost, and the
    /// model's cache still holds the conversation. The new process has the run's own directory,
    /// secret and tools. When the conversation cannot go on, it gets the whole of it instead.
    pub(super) async fn resume_agy(&mut self, results: Vec<(String, ToolReply)>, words: Words) -> Result<(), End> {
        if !self.end_process().await {
            return Err(End::CliGone);
        }
        // Nobody may be there any more for a new one to answer.
        if self.sink.as_ref().is_some_and(mpsc::Sender::is_closed) {
            return Err(End::ClientGone);
        }
        let ended = self.agy.take().ok_or(End::Internal)?;
        let run_id = self.handle.run_id.clone();
        let init = ended.init.as_ref().filter(|init| attested(init, &run_id, self.agy_id.as_deref()));
        let id = init.map(|init| init.id.clone());
        if let Some(init) = init {
            // Keep a checkpoint in case the next process never gets as far as init.
            self.agy_previous =
                Owned::checkpoint(init, &run_id, self.agy_id.as_deref(), self.agy_previous.as_ref()).await;
        }
        // No call of the old process is anybody's any more, also none that comes only now.
        self.renew_pass().ok_or(End::Internal)?;
        self.held.clear();
        self.waiting.clear();
        self.gathered.clear();
        self.gather_until = None;
        self.step_over = false;
        let mut done = Vec::with_capacity(results.len());
        for (call, mut reply) in results {
            if let Some(long) = &self.handle.long_results {
                long.mark_pictures(&mut reply);
                reply.text = long.first(reply.text, reply.is_error, reply.notes);
            }
            done.push(openai::Answered {
                name: self.expected.remove(&call).unwrap_or_default(),
                arguments: self.asked.remove(&call).unwrap_or_default(),
                reply,
            });
        }
        if let Some(long) = &self.handle.long_results {
            long.add_pictures(words.said.image_list());
        }
        let nonce = random_hex(8).map_err(|_| End::Internal)?;
        let viewer = self.handle.long_results.as_ref().map_or(agy::VIEWER, |long| &long.view);
        let input = agy::user_message_line(&openai::results_then_words(&done, &words.said, &nonce, viewer));
        let mut args = self.agy_args.clone();
        if let (Some(id), Some(input)) = (id, input) {
            self.agy_retry =
                Some(Retry { report: self.handle.report(), args: args.clone(), input: words.replay, history: None });
            args.extend(["--conversation".into(), id.clone().into()]);
            self.agy = Some(ended.continued());
            self.agy_id = Some(id);
            return self.spawn_agy(args, input);
        }
        self.agy = Some(agy::Translator::default());
        self.agy_id = None;
        if let Some(exchange) = self.agy_exchange.as_mut() {
            exchange.replay();
        }
        if let Some(owned) = self.agy_previous.take() {
            self.state.registry.inner().agy.retired.push_back(owned);
        }
        log::line(format_args!(
            "Antigravity restart: the previous process cannot continue with the results and new words {}",
            self.handle.report()
        ));
        let Some(input) = words.replay else {
            self.emit(Event::Error(agy::REPLAY_TOO_LONG.into())).await;
            return Err(End::CliFailed);
        };
        self.spawn_agy(args, input)?;
        Restart::AgyUnavailable.log(&self.state.registry, &self.handle.report());
        Ok(())
    }

    /// A new secret for the tool endpoint, in the file the next process reads.
    fn renew_pass(&self) -> Option<()> {
        let path = self.dir.as_ref()?.work.join(".agents").join("mcp_config.json");
        let secret = Secret::random(32).ok()?;
        let mut pass = self.handle.pass();
        let config = fs::read_to_string(&path).ok()?.replace(pass.secret.expose(), secret.expose());
        fs::remove_file(&path).ok()?;
        write_private_at(&path, config.as_bytes()).ok()?;
        *pass = Pass { number: pass.number + 1, secret };
        Some(())
    }

    /// A new AGY process for this run, in the place of one that is gone.
    fn spawn_agy(&mut self, args: Vec<std::ffi::OsString>, input: String) -> Result<(), End> {
        let dir = self.dir.as_ref().ok_or(End::Internal)?;
        let mut cmd = tokio::process::Command::new(self.state.config.agy.as_ref().ok_or(End::Internal)?);
        cmd.args(args).env_clear().envs(self.state.agy_env.iter().cloned());
        configure_process(&mut cmd, &dir.work);
        let mut child = cmd.spawn().map_err(|_| End::CliGone)?;
        let mut stdin = child.stdin.take().ok_or(End::Internal)?;
        let stdout = child.stdout.take().ok_or(End::Internal)?;
        self.process = Process::Pipe {
            pid: child.id(),
            child: Box::new(child),
            lines: LineReader::new(BufReader::new(stdout), max_text_line(&self.limits)),
        };
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
        });
        Ok(())
    }

    pub(super) async fn finish_agy(&mut self, completed: bool, end: End, unheard: &Usage) {
        let Some(agy) = &self.agy else { return };
        let previous = self.agy_previous.take();
        let run_id = &self.handle.run_id;
        let resumed = self.agy_id.as_deref();
        let owned = match &agy.init {
            Some(init) if attested(init, run_id, resumed) => {
                Owned::checkpoint(init, run_id, resumed, previous.as_ref()).await
            }
            init => {
                // The process is gone. It may have changed the database before its first
                // user_input or even before init. Recheck the already verified identity and
                // workspace, not the previous bytes or an ID newly supplied by the CLI.
                let prior = previous.filter(|p| {
                    resumed == Some(p.id.as_str())
                        && init.as_ref().is_none_or(|i| {
                            i.first_step.is_none()
                                && i.id == p.id
                                && Path::new(&i.cwd).ends_with(Path::new(&workspace_of(run_id)).join("work"))
                        })
                });
                match prior {
                    Some(prior) => prior.refresh().await,
                    None => None,
                }
            }
        };
        let Some(mut owned) = owned else { return };
        let total = agy.total;
        if self.can_keep_exchange(end) {
            match self.keep_exchange(owned, agy.checkpoint_usage(unheard), end) {
                Ok(()) => return,
                Err(ours) => owned = ours,
            }
        }
        let conversation = self.handle.conversation().clone();
        let mut inner = self.state.registry.inner();
        let store = &mut inner.agy;
        if let (true, Some(scope), Some(total), Some(mut conversation)) = (
            completed && !self.handle.cancelled.load(Ordering::SeqCst),
            self.agy_scope,
            total,
            conversation.filter(|c| c.reusable),
        ) {
            conversation.assistant(self.sent.take(false), &[]);
            let expires = Instant::now() + self.limits.agy_idle_timeout;
            // `Store::take` finds one conversation of a scope: only the newest may be there.
            if let Some(old) = store.take(scope) {
                store.retired.push_back(old.owned);
            }
            store.save(Saved { scope, report: self.handle.report(), total, conversation, owned, expires, number: 0 });
            store.trim(self.limits.max_runs);
        } else {
            store.retired.push_back(owned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The idle time was lowered between the two: the newer one expires first.
    #[test]
    fn a_conversation_given_back_keeps_its_place_whatever_its_expiry() {
        let state = Arc::new(crate::state::tests::state());
        let req = ChatRequest::new("gemini", vec![]);
        for (n, idle) in [(1, 1800), (2, 60)] {
            let conversation = conversation::Conversation::new(None, &req, &state.limits(), Backend::Agy).unwrap();
            let owned = Owned { id: String::new(), workspace: String::new(), fingerprint: [n; 32] };
            let expires = Instant::now() + Duration::from_secs(idle);
            let saved = Saved {
                scope: [n; 32],
                report: String::new(),
                conversation,
                total: Usage::default(),
                expires,
                owned,
                number: 0,
            };
            state.registry.inner().agy.save(saved);
        }
        let give_back = |n: u8| {
            let saved = state.registry.inner().agy.take([n; 32]).unwrap();
            drop(Reserved::new(&state, saved));
            state.registry.inner().agy.saved.iter().map(|s| s.scope[0]).collect::<Vec<_>>()
        };
        assert_eq!(give_back(2), [1, 2]);
        assert_eq!(give_back(1), [1, 2]);
        state.set_limits(Limits { max_runs: 1, ..(*state.limits()).clone() });
        assert_eq!(give_back(1), [2], "the older one goes when there are too many");
    }

    #[test]
    fn cleanup_needs_a_full_id_and_an_unambiguous_preview() {
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let other = "bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let preview = format!("Matched 1 conversation(s) to delete (1 KB on disk):\n ID SIZE\n {id} 1 KB");
        assert!(exact_preview(&preview, id));
        assert!(!exact_preview(&preview, other));
        assert!(!exact_preview(&preview.replace("Matched 1", "Matched 2"), id));
        assert!(!exact_preview(&format!("{preview}\n {other} 1 KB"), id));
        assert!(!exact_preview(&preview.replace(id, &id[..8]), id));
        assert!(!exact_preview(&format!("unrecognized output\n{preview}"), id));
        for invalid in ["", "--yes", "../../somewhere", &id[..8], &id.to_uppercase(), &id.replace("-4", "-1")] {
            assert!(!uuid(invalid));
        }
    }
}
