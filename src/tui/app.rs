//! The panel's state and what a key, a click or an answer does to it.
//!
//! Nothing here draws and nothing here touches the terminal, the gateway or Cloudflare: a key
//! comes in, the state changes, and the work that is asked for comes out as [`Job`]s. So all of
//! it is tested without a terminal.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use serde_json::{json, Value};

use super::work::{Job, KeyRow, Reply, Tag};
use crate::cloudflare::{self, Net, Rule, Settings, Snapshot};
use crate::ctl::{ago, duration};
use crate::secret::Secret;

pub const TABS: [&str; 7] = ["Overview", "Runs", "Keys", "Usage", "Tunnel", "Settings", "Log"];
pub const OVERVIEW: usize = 0;
pub const RUNS: usize = 1;
pub const KEYS: usize = 2;
pub const USAGE: usize = 3;
pub const TUNNEL: usize = 4;
pub const SETTINGS: usize = 5;
pub const LOG: usize = 6;

pub const GROUPS: [(&str, &str); 5] = [
    ("by key", "by_key"),
    ("by model", "by_model"),
    ("by route", "by_route"),
    ("by day", "by_day"),
    ("by hour", "by_hour"),
];

/// A key press, apart from the terminal library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Tab,
    BackTab,
    Backspace,
    PageUp,
    PageDown,
    Home,
    End,
    /// Ctrl+C.
    Quit,
}

/// What the mouse did, apart from the terminal library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mouse {
    WheelUp(u16, u16),
    WheelDown(u16, u16),
    Click(u16, u16),
}

/// The lists of the panel, for the mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListId {
    Runs,
    Keys,
    Usage,
    Recent,
    Blocked,
    Limits,
}

/// Where things were drawn last, so that a click finds them. Filled by the drawing code.
#[derive(Debug, Default, Clone)]
pub struct Hits {
    pub tabs: Vec<(Rect, usize)>,
    /// A row of a list and its place in the list as it is shown (after the filter).
    pub rows: Vec<(Rect, ListId, usize)>,
    pub lists: Vec<(Rect, ListId)>,
    /// A choice of a question, and the key that gives it.
    pub buttons: Vec<(Rect, Key)>,
}

impl Hits {
    pub fn clear(&mut self) {
        self.tabs.clear();
        self.rows.clear();
        self.lists.clear();
        self.buttons.clear();
    }
}

fn inside(r: &Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

/// Whether a gateway answers, and if not, in which way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conn {
    /// Asked, not answered yet.
    Connecting,
    Up,
    /// Nothing answers on the admin channel: no gateway runs with this state directory.
    NotRunning(String),
    /// The machine of a `--remote` gateway cannot be reached (ssh).
    Unreachable(String),
    /// Something answers, or the admin file is there, but the panel is not let in.
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    Cancel(String),
    Evict(String),
    EvictAll,
    Drain(bool),
    Revoke(String, String),
    Rotate(String, String),
    /// A limit and its new value.
    SetLimit(String, String),
    /// A key to make: the label and options as typed.
    NewKey(String),
    /// A self-test (`text` or `tools`): a real model call.
    SelfTest(&'static str),
    /// The tunnel switch: public access on or off.
    Public(bool),
    /// Asked after "off" was confirmed while runs that came in public are going: cancel them
    /// too (y), let them finish (n), or leave the switch as it is after all (esc).
    CancelPublic(u64),
    /// Block an address at Cloudflare; the sentence says exactly what will change. `overwrite`:
    /// the gateway's rule there was changed by hand and would be replaced, which is asked once
    /// more by itself.
    Block {
        net: Net,
        sentence: String,
        overwrite: bool,
    },
    /// The second question before a rule that was changed by hand is replaced.
    Overwrite {
        net: Net,
        expression: String,
    },
    Unblock {
        net: Net,
        sentence: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    KeyLabel,
    Limit(String),
    /// An address to block at Cloudflare.
    Address,
}

#[derive(Debug, Clone)]
pub enum Mode {
    Normal,
    Input(Input, String),
    /// The filter of the list in front is being typed.
    Filter,
    Confirm(Confirm),
    /// A new key, shown once.
    Shown(Secret, String),
    Help,
    /// Everything about one row: a title and `name: value` lines.
    Details(String, Vec<(String, String)>),
}

/// Which of the Tunnel tab's two lists the keys go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Recent,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Bad,
}

/// What the panel knows of Cloudflare.
#[derive(Debug, Clone, Default)]
pub struct Cf {
    /// What Cloudflare holds, as last read from it.
    pub snapshot: Option<Snapshot>,
    /// Why it could not be read, or why the last change failed.
    pub error: Option<String>,
    /// A read or a change is under way.
    pub busy: bool,
    pub read_at: Option<Instant>,
}

/// One key the footer and the help show: the key, a few words, and a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hint {
    pub key: &'static str,
    pub short: &'static str,
    pub long: &'static str,
    /// It needs a gateway that answers.
    pub online: bool,
}

const fn hint(key: &'static str, short: &'static str, long: &'static str, online: bool) -> Hint {
    Hint { key, short, long, online }
}

/// The keys that work on every tab.
pub const GLOBAL: [Hint; 6] = [
    hint("1-7", "tab", "go to a tab; left/right (or h/l) go to the one beside it", false),
    hint(
        "up/down",
        "select",
        "move in the list (also j/k, PgUp/PgDn, Home/End, the mouse wheel; a click selects)",
        false,
    ),
    hint("enter", "details", "everything about the selected row", false),
    hint("/", "filter", "type to narrow the list; enter keeps the filter, esc clears it", false),
    hint("?", "help", "this help, for the tab in front", false),
    hint("q", "quit", "leave the panel (ctrl-c too); the gateway goes on", false),
];

/// The keys of one tab, the ones that do something there.
pub fn tab_hints(tab: usize) -> &'static [Hint] {
    const DRAIN: Hint = hint(
        "d",
        "drain",
        "drain: refuse new runs while follow-ups of running ones go on; d again takes new runs again (asks)",
        true,
    );
    const PUBLIC: Hint = hint(
        "p",
        "public on/off",
        "public access: off refuses every request that comes through the trusted proxy (the tunnel); the LAN \
         and the tunnel itself are not touched (asks; with public runs going it asks what becomes of them)",
        true,
    );
    const EVICT_ALL: Hint = hint("E", "end all waiting", "end every run that waits for tool results (asks)", true);
    match tab {
        OVERVIEW => {
            const H: [Hint; 4] =
                [DRAIN, PUBLIC, EVICT_ALL, hint("s", "counts", "errors by kind, why runs ended, runs by model", true)];
            &H
        }
        RUNS => {
            const H: [Hint; 4] = [
                hint("c", "cancel run", "cancel the selected run (asks)", true),
                hint("e", "end if waiting", "end the selected run if it waits for tool results (asks)", true),
                EVICT_ALL,
                DRAIN,
            ];
            &H
        }
        KEYS => {
            const H: [Hint; 4] = [
                hint(
                    "n",
                    "new key",
                    "make a key: a label, then options as `keys new` takes them (--expires D --max-runs N --models \
                     a,b --routes chat,messages); asks, then shows the key once",
                    false,
                ),
                hint("r", "revoke", "revoke the selected key: its next request is refused (asks)", false),
                hint("o", "rotate", "a new key for the selected label, the old one revoked (asks; shown once)", false),
                hint("R", "reload", "have the running gateway read the keys file again now", true),
            ];
            &H
        }
        USAGE => {
            const H: [Hint; 2] = [
                hint("g", "grouping", "group by key, model, route, day, hour (G goes back)", false),
                hint("w", "window", "the days the totals cover: 1, 7, 14, 30, 90, 400", false),
            ];
            &H
        }
        TUNNEL => {
            const H: [Hint; 6] = [
                PUBLIC,
                hint("tab", "other list", "switch between the recent addresses and the blocked ones", false),
                hint(
                    "b",
                    "block selected",
                    "block the selected recent address at Cloudflare (asks, saying what changes)",
                    false,
                ),
                hint("a", "block typed", "type an address or a CIDR and block it at Cloudflare (asks)", false),
                hint("u", "unblock", "unblock the selected blocked address at Cloudflare (asks)", false),
                hint("r", "read again", "read again what Cloudflare holds", false),
            ];
            &H
        }
        SETTINGS => {
            const H: [Hint; 8] = [
                hint(
                    "enter",
                    "change limit",
                    "type a new value for the selected limit; it holds for new runs (asks)",
                    true,
                ),
                DRAIN,
                PUBLIC,
                hint("v", "CLI version", "ask the CLI's version", true),
                hint("t", "text test", "a small real model call through the gateway (asks; uses a slot)", true),
                hint("T", "tool test", "the same with a tool round trip, which also checks the tool id (asks)", true),
                hint("i", "config", "the gateway's whole config and how clients connect", true),
                hint("R", "reload keys", "have the running gateway read the keys file again now", true),
            ];
            &H
        }
        _ => {
            const H: [Hint; 1] = [hint("f", "follow", "go back to the newest line and follow the log", false)];
            &H
        }
    }
}

/// How long the key popup ignores keys after it appears.
const SHOWN_HOLD: Duration = Duration::from_millis(1500);
const KEEP_LOG: usize = 2000;
/// Status answers kept for the rates and the activity line (one a second).
const KEEP_SAMPLES: usize = 240;
const NEEDS_GATEWAY: &str = "no gateway answers; this needs a running gateway";

pub struct App {
    pub tab: usize,
    pub mode: Mode,
    pub quit: bool,
    pub conn: Conn,
    /// The host of a `--remote` gateway.
    pub remote: Option<String>,
    pub status: Value,
    pub usage: Value,
    pub usage_live: bool,
    pub group: usize,
    pub days: usize,
    pub keys: Vec<KeyRow>,
    /// Why the keys could not be read.
    pub keys_error: Option<String>,
    pub logs: Vec<(u64, String)>,
    /// How many lines up from the end the log view is (0 follows).
    pub log_back: usize,
    pub health: Value,
    pub selftest: Value,
    pub selftest_running: bool,
    pub message: Option<(String, Level)>,
    pub run_sel: usize,
    pub key_sel: usize,
    pub limit_sel: usize,
    pub usage_sel: usize,
    pub recent_sel: usize,
    pub blocked_sel: usize,
    pub runs_filter: String,
    pub keys_filter: String,
    pub recent_filter: String,
    pub blocked_filter: String,
    pub log_filter: String,
    pub focus: Focus,
    /// The answer to `recent`: who came through the tunnel lately.
    pub recent: Value,
    pub recent_error: Option<String>,
    /// The Cloudflare settings (zone and hostname are shown; the token never is); none when
    /// blocking is not set up, and then `cf_note` says in one line how to set it up or what is
    /// wrong with the options.
    pub cf_settings: Option<Settings>,
    pub cf_note: String,
    pub cf: Cf,
    pub help_scroll: usize,
    /// Requests sent and not yet answered, so polls do not pile up.
    pub waiting: Vec<Tag>,
    pub keys_waiting: bool,
    /// When the key popup came up, and how long it ignores every key after that.
    pub shown_at: Option<Instant>,
    pub hold: Duration,
    /// Keys made while another one is still shown; shown one after the other, none lost.
    pub more_keys: Vec<(Secret, String)>,
    /// The gateway's process id as last seen: a new one means a new gateway and a new log.
    pub gateway_pid: Option<u64>,
    /// (when, requests so far, errors so far) of the last status answers.
    pub samples: VecDeque<(Instant, u64, u64)>,
    /// What to say when the action that was just asked for is answered (its answer is only "ok").
    pub done: Option<String>,
}

impl Default for App {
    fn default() -> Self {
        App {
            tab: 0,
            mode: Mode::Normal,
            quit: false,
            conn: Conn::Connecting,
            remote: None,
            status: Value::Null,
            usage: Value::Null,
            usage_live: false,
            group: 0,
            days: 14,
            keys: Vec::new(),
            keys_error: None,
            logs: Vec::new(),
            log_back: 0,
            health: Value::Null,
            selftest: Value::Null,
            selftest_running: false,
            message: None,
            run_sel: 0,
            key_sel: 0,
            limit_sel: 0,
            usage_sel: 0,
            recent_sel: 0,
            blocked_sel: 0,
            runs_filter: String::new(),
            keys_filter: String::new(),
            recent_filter: String::new(),
            blocked_filter: String::new(),
            log_filter: String::new(),
            focus: Focus::Recent,
            recent: Value::Null,
            recent_error: None,
            cf_settings: None,
            cf_note: cloudflare::HOW_TO_ENABLE.to_string(),
            cf: Cf::default(),
            help_scroll: 0,
            waiting: Vec::new(),
            keys_waiting: false,
            shown_at: None,
            hold: SHOWN_HOLD,
            more_keys: Vec::new(),
            gateway_pid: None,
            samples: VecDeque::new(),
            done: None,
        }
    }
}

pub fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

pub fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn matches(filter: &str, fields: &[&str]) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(&filter))
}

/// How a run came in: through the tunnel (a trusted proxy) or straight from the LAN or this machine.
pub fn via(run: &Value) -> &'static str {
    if run["public"] == true {
        "tunnel"
    } else {
        "direct"
    }
}

impl App {
    pub fn up(&self) -> bool {
        self.conn == Conn::Up
    }

    pub fn runs(&self) -> &[Value] {
        self.status["runs"].as_array().map(Vec::as_slice).unwrap_or(&[])
    }

    /// The runs the Runs tab shows: all of them, or those the filter leaves.
    pub fn runs_view(&self) -> Vec<&Value> {
        let keep = |r: &&Value| {
            matches(
                &self.runs_filter,
                &[s(&r["id"]), s(&r["model"]), s(&r["route"]), s(&r["key"]), s(&r["protocol"]), via(r)],
            )
        };
        self.runs().iter().filter(keep).collect()
    }

    pub fn keys_view(&self) -> Vec<&KeyRow> {
        self.keys.iter().filter(|k| matches(&self.keys_filter, &[&k.id, &k.label, &k.state(), &k.limits()])).collect()
    }

    pub fn recent_all(&self) -> &[Value] {
        self.recent["recent"].as_array().map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn recent_view(&self) -> Vec<&Value> {
        let keep = |r: &&Value| {
            let state = self.address_state(r);
            matches(&self.recent_filter, &[s(&r["address"]), s(&r["key"]), &state])
        };
        self.recent_all().iter().filter(keep).collect()
    }

    pub fn blocked_view(&self) -> Vec<Net> {
        let nets = self.cf.snapshot.as_ref().map(|s| s.nets()).unwrap_or(&[]);
        nets.iter().filter(|n| matches(&self.blocked_filter, &[&n.to_string()])).copied().collect()
    }

    pub fn log_view(&self) -> Vec<&str> {
        self.logs.iter().map(|(_, t)| t.as_str()).filter(|t| matches(&self.log_filter, &[t])).collect()
    }

    /// The usage table: the total, then the rows of the grouping.
    pub fn usage_rows(&self) -> Vec<(String, &Value)> {
        let (_, key) = GROUPS[self.group.min(GROUPS.len() - 1)];
        let mut rows = vec![("total".to_string(), &self.usage["total"])];
        rows.extend(self.usage[key].as_array().into_iter().flatten().map(|r| (s(&r["name"]).to_string(), r)));
        rows
    }

    pub fn live_limits(&self) -> Vec<(String, String)> {
        let names = self.status["live_limits"].as_array().cloned().unwrap_or_default();
        let shown = |v: &Value| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        names.iter().filter_map(Value::as_str).map(|n| (n.to_string(), shown(&self.status["limits"][n]))).collect()
    }

    /// The tunnel switch as the gateway reports it: (configured, on, public runs, refused).
    pub fn tunnel(&self) -> (bool, bool, u64, u64) {
        let p = &self.status["public"];
        (p["configured"] == true, p["on"] == true, n(&p["runs"]), n(&p["refused"]))
    }

    /// The entry of the block list that covers a recent address, if one does.
    pub fn blocked_by(&self, address: &str) -> Option<Net> {
        let net = Net::parse(address).ok()?;
        self.cf.snapshot.as_ref()?.nets().iter().find(|b| b.contains(&net)).copied()
    }

    /// A recent address in a word or two: LOCKED (out, by the gateway), BLOCKED (at Cloudflare),
    /// proxy (the trusted proxy's own address).
    pub fn address_state(&self, row: &Value) -> String {
        let mut words = Vec::new();
        if row["locked"] == true {
            words.push("LOCKED");
        }
        if self.blocked_by(s(&row["address"])).is_some() {
            words.push("BLOCKED");
        }
        if row["proxy"] == true {
            words.push("proxy");
        }
        words.join(" ")
    }

    /// When the gateway and this panel are of different versions: what to make of it.
    pub fn version_note(&self) -> Option<String> {
        let theirs = self.status["version"].as_str().filter(|_| self.up())?;
        let ours = env!("CARGO_PKG_VERSION");
        (theirs != ours).then(|| {
            format!(
                "the gateway is version {theirs}, this panel {ours}: what one of them does not know is shown as \
                 missing or refused, not guessed. Use the panel that came with the gateway"
            )
        })
    }

    /// Requests and errors a minute over the last minute (or as long as the panel has watched).
    pub fn rates(&self) -> Option<(f64, f64)> {
        let (last_at, last_requests, last_errors) = *self.samples.back()?;
        let (first_at, first_requests, first_errors) =
            *self.samples.iter().find(|(at, ..)| last_at.duration_since(*at) <= Duration::from_secs(60))?;
        let secs = last_at.duration_since(first_at).as_secs_f64();
        (secs >= 2.0).then(|| {
            let per_minute = |now: u64, then: u64| now.saturating_sub(then) as f64 * 60.0 / secs;
            (per_minute(last_requests, first_requests), per_minute(last_errors, first_errors))
        })
    }

    /// The requests of each of the last `count` status answers (about a second apart), oldest first.
    pub fn activity(&self, count: usize) -> Vec<u64> {
        let deltas: Vec<u64> =
            self.samples.iter().zip(self.samples.iter().skip(1)).map(|(a, b)| b.1.saturating_sub(a.1)).collect();
        deltas[deltas.len().saturating_sub(count)..].to_vec()
    }

    fn say(&mut self, text: impl Into<String>, level: Level) {
        self.message = Some((text.into(), level));
    }

    fn admin(&mut self, tag: Tag, request: Value) -> Option<Job> {
        if tag != Tag::Action && self.waiting.contains(&tag) {
            return None;
        }
        if tag != Tag::Action {
            self.waiting.push(tag);
        }
        Some(Job::Admin(tag, request))
    }

    fn action(&mut self, request: Value) -> Vec<Job> {
        self.admin(Tag::Action, request).into_iter().collect()
    }

    /// Reads what Cloudflare holds, unless that is under way or blocking is not set up.
    fn read_cloudflare(&mut self) -> Vec<Job> {
        if self.cf_settings.is_none() || self.cf.busy {
            return Vec::new();
        }
        self.cf.busy = true;
        vec![Job::CfRead]
    }

    /// The polls due now (called about once a second, and on a tab change).
    pub fn poll(&mut self, slow: bool) -> Vec<Job> {
        let mut jobs: Vec<Job> = Vec::new();
        jobs.extend(self.admin(Tag::Status, json!({"cmd": "status"})));
        let after = self.logs.last().map(|(n, _)| *n).unwrap_or(0);
        if self.up() {
            jobs.extend(self.admin(Tag::Logs, json!({"cmd": "logs", "after": after})));
        }
        if slow || self.usage.is_null() {
            if self.up() {
                jobs.extend(self.admin(Tag::Usage, json!({"cmd": "usage", "days": self.days})));
            } else if self.remote.is_none() {
                jobs.push(Job::UsageFile(self.days));
            }
        }
        // The keys of a gateway on another machine come from that gateway; this machine's are read from the file.
        if (slow || self.tab == KEYS) && !self.keys_waiting && (self.up() || self.remote.is_none()) {
            self.keys_waiting = true;
            jobs.push(Job::ListKeys);
        }
        if self.up() && (self.tab == TUNNEL || slow) {
            jobs.extend(self.admin(Tag::Recent, json!({"cmd": "recent"})));
        }
        // What Cloudflare holds is read when the tab is opened and then once a minute while it is in front.
        let stale = self.cf.read_at.is_none_or(|at| at.elapsed() > Duration::from_secs(60));
        if self.tab == TUNNEL && stale {
            jobs.extend(self.read_cloudflare());
        }
        jobs
    }

    fn clamp(&mut self) {
        let clamp = |sel: &mut usize, len: usize| *sel = if len == 0 { 0 } else { (*sel).min(len - 1) };
        let lens = [
            self.runs_view().len(),
            self.keys_view().len(),
            self.recent_view().len(),
            self.blocked_view().len(),
            self.live_limits().len(),
            self.usage_rows().len(),
        ];
        clamp(&mut self.run_sel, lens[0]);
        clamp(&mut self.key_sel, lens[1]);
        clamp(&mut self.recent_sel, lens[2]);
        clamp(&mut self.blocked_sel, lens[3]);
        clamp(&mut self.limit_sel, lens[4]);
        clamp(&mut self.usage_sel, lens[5]);
        self.log_back = self.log_back.min(self.log_view().len().saturating_sub(1));
    }

    /// Takes a reply in; what it asks for in turn.
    pub fn apply(&mut self, reply: Reply) -> Vec<Job> {
        self.apply_at(reply, Instant::now())
    }

    pub fn apply_at(&mut self, reply: Reply, now: Instant) -> Vec<Job> {
        let mut jobs = Vec::new();
        match reply {
            Reply::Admin(tag, result) => {
                self.waiting.retain(|t| *t != tag);
                match (tag, result) {
                    (Tag::Status, Ok(v)) => {
                        // Another gateway than before (it was restarted): its log starts anew,
                        // and so must the place this screen reads it from.
                        let pid = v["pid"].as_u64();
                        if self.gateway_pid.is_some() && self.gateway_pid != pid {
                            self.logs.clear();
                            self.log_back = 0;
                            self.samples.clear();
                            self.waiting.retain(|t| *t != Tag::Logs);
                        }
                        self.gateway_pid = pid;
                        self.conn = Conn::Up;
                        let errors: u64 =
                            v["stats"]["errors"].as_object().map(|m| m.values().map(n).sum()).unwrap_or(0);
                        self.samples.push_back((now, n(&v["stats"]["requests"]), errors));
                        if self.samples.len() > KEEP_SAMPLES {
                            self.samples.pop_front();
                        }
                        self.status = v;
                    }
                    (Tag::Status, Err(e)) => {
                        self.conn = if e.starts_with(crate::remote::PREFIX) {
                            Conn::Unreachable(e)
                        } else if e.contains("no gateway is running") || e.contains("does not answer") {
                            Conn::NotRunning(e)
                        } else {
                            Conn::Refused(e)
                        };
                        // What was known of the gateway is not shown as if it still were so.
                        self.status = Value::Null;
                        self.recent = Value::Null;
                        self.recent_error = None;
                        self.samples.clear();
                        self.selftest_running = false;
                    }
                    (Tag::Usage, Ok(v)) => {
                        self.usage = v["usage"].clone();
                        self.usage_live = true;
                    }
                    (Tag::Logs, Ok(v)) => {
                        for line in v["lines"].as_array().into_iter().flatten() {
                            if let (Some(n), Some(t)) = (line[0].as_u64(), line[1].as_str()) {
                                // Only ever forward: an answer asked for before a restart was
                                // noticed must not put old lines after new ones.
                                if self.logs.last().is_none_or(|(last, _)| n > *last) {
                                    self.logs.push((n, t.to_string()));
                                    // Reading further up: the view stays on the lines it shows.
                                    if self.log_back > 0 && matches(&self.log_filter, &[t]) {
                                        self.log_back += 1;
                                    }
                                }
                            }
                        }
                        if self.logs.len() > KEEP_LOG {
                            self.logs.drain(..self.logs.len() - KEEP_LOG);
                        }
                    }
                    (Tag::Recent, Ok(v)) => {
                        self.recent = v;
                        self.recent_error = None;
                    }
                    (Tag::Recent, Err(e)) => {
                        self.recent = Value::Null;
                        self.recent_error = Some(if e == "unknown command" {
                            "this gateway is older than the panel and does not report recent addresses".to_string()
                        } else {
                            e
                        });
                    }
                    (Tag::Health, Ok(v)) => self.health = v,
                    (Tag::SelfTest, Ok(v)) => {
                        self.selftest_running = false;
                        let pass = v["pass"] == true;
                        self.say(
                            format!(
                                "self-test {}: {} ({} ms)",
                                if pass { "passed" } else { "FAILED" },
                                s(&v["why"]),
                                n(&v["millis"])
                            ),
                            if pass { Level::Good } else { Level::Bad },
                        );
                        self.selftest = v;
                    }
                    (Tag::Action, Ok(v)) => {
                        let text = match (v.get("evicted"), v["public"]["on"].as_bool(), v["draining"].as_bool()) {
                            (Some(Value::Number(n)), ..) if n.as_u64() == Some(0) => {
                                "no run was waiting for tool results: none was ended".to_string()
                            }
                            (Some(n), ..) => format!("{n} waiting runs ended"),
                            (None, Some(true), _) => "public access ON: public requests are let in again".to_string(),
                            (None, Some(false), _) => format!(
                                "public access OFF: public requests are refused; {} public runs cancelled",
                                n(&v["cancelled"])
                            ),
                            (None, None, Some(true)) => "draining: new runs are refused".to_string(),
                            (None, None, Some(false)) => "no longer draining: new runs are taken".to_string(),
                            (None, None, None) => self.done.take().unwrap_or_else(|| "done".to_string()),
                        };
                        self.say(text, Level::Good);
                        // Shown at once, not at the next poll.
                        if self.status.is_object() {
                            if v["public"].is_object() {
                                self.status["public"] = v["public"].clone();
                            }
                            if let Some(draining) = v["draining"].as_bool() {
                                self.status["draining"] = json!(draining);
                            }
                        }
                    }
                    (tag, Err(e)) => {
                        if tag == Tag::SelfTest {
                            self.selftest_running = false;
                        }
                        if tag == Tag::Action {
                            self.done = None;
                        }
                        // The polls say their trouble where their data is shown, not here every second.
                        if matches!(tag, Tag::Action | Tag::SelfTest | Tag::Health) {
                            self.say(e, Level::Bad);
                        }
                    }
                }
            }
            Reply::Keys(Ok(keys)) => {
                self.keys_waiting = false;
                self.keys = keys;
                self.keys_error = None;
            }
            Reply::Keys(Err(e)) => {
                self.keys_waiting = false;
                self.keys_error = Some(e);
            }
            Reply::Made(Ok((secret, label))) => {
                if matches!(self.mode, Mode::Shown(..)) {
                    self.more_keys.push((secret, label));
                } else {
                    self.show_key(secret, label);
                }
                jobs.extend(self.list_keys());
            }
            Reply::Made(Err(e)) => self.say(e, Level::Bad),
            Reply::Note(text) => {
                let level = if text.starts_with("revoked ") { Level::Good } else { Level::Bad };
                self.say(text, level);
                jobs.extend(self.list_keys());
            }
            Reply::UsageFile(v) => {
                self.usage = v;
                self.usage_live = false;
            }
            Reply::Cf(result) => {
                self.cf.busy = false;
                self.cf.read_at = Some(now);
                match result {
                    Ok(snapshot) => {
                        self.cf.snapshot = Some(snapshot);
                        self.cf.error = None;
                    }
                    Err(e) => {
                        self.cf.snapshot = None;
                        self.cf.error = Some(e);
                    }
                }
            }
            Reply::CfChanged { net, block, result } => {
                self.cf.busy = false;
                match result {
                    Ok(snapshot) => {
                        let count = snapshot.nets().len();
                        self.say(
                            format!(
                                "{} {net} at Cloudflare, which now holds {count} blocked {}",
                                if block { "blocked" } else { "unblocked" },
                                if count == 1 { "address" } else { "addresses" }
                            ),
                            Level::Good,
                        );
                        self.cf.snapshot = Some(snapshot);
                        self.cf.error = None;
                        self.cf.read_at = Some(now);
                    }
                    Err(e) => {
                        self.say(format!("not {}: {e}", if block { "blocked" } else { "unblocked" }), Level::Bad);
                        // Whatever became of the change, the list shown is read from Cloudflare.
                        jobs.extend(self.read_cloudflare());
                    }
                }
            }
        }
        self.clamp();
        jobs
    }

    fn list_keys(&mut self) -> Option<Job> {
        (!self.keys_waiting).then(|| {
            self.keys_waiting = true;
            Job::ListKeys
        })
    }

    fn show_key(&mut self, secret: Secret, label: String) {
        self.mode = Mode::Shown(secret, label);
        self.shown_at = Some(Instant::now());
    }

    /// While a new key is on the screen the mouse is left to the terminal, so that marking the
    /// key's line with it works as in any other program.
    pub fn mouse_wanted(&self) -> bool {
        !matches!(self.mode, Mode::Shown(..))
    }

    /// The keys that work right now, for the footer: the question's, the input's, or the tab's
    /// own (without those that need a gateway when none answers) and then the ones of every tab.
    pub fn hints(&self) -> Vec<Hint> {
        const fn h(key: &'static str, short: &'static str) -> Hint {
            hint(key, short, "", false)
        }
        match &self.mode {
            Mode::Shown(..) => vec![h("enter/esc", "close (after a moment); no other key does")],
            Mode::Confirm(Confirm::CancelPublic(_)) => {
                vec![h("y", "off, cancel them"), h("n", "off, let them finish"), h("esc", "leave it on")]
            }
            Mode::Confirm(_) => vec![h("y", "yes, do it"), h("n/esc/enter", "no, leave it")],
            Mode::Input(..) => vec![h("enter", "go on (it asks first)"), h("esc", "leave"), h("backspace", "delete")],
            Mode::Filter => vec![h("type", "to filter"), h("enter", "keep"), h("esc", "clear")],
            Mode::Help => vec![h("up/down", "scroll"), h("any other key", "close")],
            Mode::Details(..) => vec![h("any key", "close")],
            Mode::Normal => {
                let mut all: Vec<Hint> =
                    tab_hints(self.tab).iter().filter(|h| !h.online || self.up()).copied().collect();
                // Where there is a list: the keys of every list, in a few words.
                let list = match self.tab {
                    OVERVIEW => vec![],
                    USAGE => vec![GLOBAL[1], GLOBAL[2]],
                    SETTINGS => vec![GLOBAL[1]],
                    LOG => vec![h("up/down", "scroll"), GLOBAL[3]],
                    _ => vec![GLOBAL[1], GLOBAL[2], GLOBAL[3]],
                };
                all.extend(list);
                all.extend([GLOBAL[0], GLOBAL[4], GLOBAL[5]]);
                all
            }
        }
    }

    fn filter_mut(&mut self) -> Option<&mut String> {
        match (self.tab, self.focus) {
            (RUNS, _) => Some(&mut self.runs_filter),
            (KEYS, _) => Some(&mut self.keys_filter),
            (TUNNEL, Focus::Recent) => Some(&mut self.recent_filter),
            (TUNNEL, Focus::Blocked) => Some(&mut self.blocked_filter),
            (LOG, _) => Some(&mut self.log_filter),
            _ => None,
        }
    }

    /// The filter of the list in front, when it has one.
    pub fn filter(&self) -> Option<&str> {
        match (self.tab, self.focus) {
            (RUNS, _) => Some(&self.runs_filter),
            (KEYS, _) => Some(&self.keys_filter),
            (TUNNEL, Focus::Recent) => Some(&self.recent_filter),
            (TUNNEL, Focus::Blocked) => Some(&self.blocked_filter),
            (LOG, _) => Some(&self.log_filter),
            _ => None,
        }
    }

    fn set_tab(&mut self, tab: usize) -> Vec<Job> {
        self.tab = tab % TABS.len();
        self.poll(false)
    }

    /// Moves in the list in front: down for a positive number.
    fn step(&mut self, by: isize) {
        let moved = |sel: usize, len: usize| -> usize {
            if len == 0 {
                0
            } else {
                sel.saturating_add_signed(by).min(len - 1)
            }
        };
        match (self.tab, self.focus) {
            (RUNS, _) => self.run_sel = moved(self.run_sel, self.runs_view().len()),
            (KEYS, _) => self.key_sel = moved(self.key_sel, self.keys_view().len()),
            (USAGE, _) => self.usage_sel = moved(self.usage_sel, self.usage_rows().len()),
            (TUNNEL, Focus::Recent) => self.recent_sel = moved(self.recent_sel, self.recent_view().len()),
            (TUNNEL, Focus::Blocked) => self.blocked_sel = moved(self.blocked_sel, self.blocked_view().len()),
            (SETTINGS, _) => self.limit_sel = moved(self.limit_sel, self.live_limits().len()),
            // The log is read from its end: up goes back.
            (LOG, _) => {
                let most = self.log_view().len().saturating_sub(1);
                self.log_back = self.log_back.saturating_add_signed(-by).min(most);
            }
            _ => {}
        }
    }

    /// Handles one key; returns the work it asks for.
    pub fn on_key(&mut self, key: Key) -> Vec<Job> {
        // A new key is on the screen and exists nowhere else: only enter or esc closes it, and
        // nothing at all in its first moment (a key pressed before the popup appeared, a second
        // enter, ctrl-c meant for something else).
        if matches!(self.mode, Mode::Shown(..)) {
            let held = self.shown_at.is_some_and(|at| at.elapsed() < self.hold);
            if held || !matches!(key, Key::Enter | Key::Esc) {
                return Vec::new();
            }
            self.shown_at = None;
            self.mode = Mode::Normal;
            if !self.more_keys.is_empty() {
                let (secret, label) = self.more_keys.remove(0);
                self.show_key(secret, label);
            }
            return Vec::new();
        }
        if key == Key::Quit {
            self.quit = true;
            return Vec::new();
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => {
                // What the last action said has been read by now.
                self.message = None;
                self.normal(key)
            }
            Mode::Shown(..) | Mode::Details(..) => Vec::new(),
            Mode::Help => {
                match key {
                    Key::Up | Key::Char('k') => self.help_scroll = self.help_scroll.saturating_sub(1),
                    Key::Down | Key::Char('j') => self.help_scroll += 1,
                    Key::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                    Key::PageDown => self.help_scroll += 10,
                    _ => return Vec::new(),
                }
                self.mode = Mode::Help;
                Vec::new()
            }
            Mode::Filter => {
                let Some(filter) = self.filter_mut() else { return Vec::new() };
                let typing = match key {
                    Key::Enter => false,
                    Key::Esc => {
                        filter.clear();
                        false
                    }
                    Key::Backspace => {
                        filter.pop();
                        true
                    }
                    Key::Char(c) => {
                        if filter.chars().count() < 64 && !c.is_control() {
                            filter.push(c);
                        }
                        true
                    }
                    _ => true,
                };
                if typing {
                    self.mode = Mode::Filter;
                }
                // The list has changed under the selection: it starts at its top again.
                match (self.tab, self.focus) {
                    (RUNS, _) => self.run_sel = 0,
                    (KEYS, _) => self.key_sel = 0,
                    (TUNNEL, Focus::Recent) => self.recent_sel = 0,
                    (TUNNEL, Focus::Blocked) => self.blocked_sel = 0,
                    _ => self.log_back = 0,
                }
                Vec::new()
            }
            // The second question of switching public access off has three answers, and none of
            // them is given by a stray key.
            Mode::Confirm(Confirm::CancelPublic(runs)) => {
                let off = |cancel: bool| json!({"cmd": "set_public", "on": false, "cancel_public": cancel});
                match key {
                    Key::Char('y') | Key::Char('Y') => self.action(off(true)),
                    Key::Char('n') | Key::Char('N') => self.action(off(false)),
                    Key::Esc => {
                        self.say("left as it was: public access is still on", Level::Info);
                        Vec::new()
                    }
                    _ => {
                        self.mode = Mode::Confirm(Confirm::CancelPublic(runs));
                        Vec::new()
                    }
                }
            }
            // Only y does it. No is what enter gives, so a question is never answered yes by
            // the key that happened to open it; any other key leaves the question standing.
            Mode::Confirm(what) => match key {
                Key::Char('y') | Key::Char('Y') => self.confirmed(what),
                Key::Char('n') | Key::Char('N') | Key::Esc | Key::Enter => {
                    self.say("left as it was", Level::Info);
                    Vec::new()
                }
                _ => {
                    self.mode = Mode::Confirm(what);
                    Vec::new()
                }
            },
            Mode::Input(purpose, mut buffer) => match key {
                Key::Esc => Vec::new(),
                Key::Enter => self.entered(purpose, buffer.trim().to_string()),
                Key::Backspace => {
                    buffer.pop();
                    self.mode = Mode::Input(purpose, buffer);
                    Vec::new()
                }
                Key::Char(c) => {
                    if buffer.len() < 200 && !c.is_control() {
                        buffer.push(c);
                    }
                    self.mode = Mode::Input(purpose, buffer);
                    Vec::new()
                }
                _ => {
                    self.mode = Mode::Input(purpose, buffer);
                    Vec::new()
                }
            },
        }
    }

    /// What the mouse does: the wheel moves in the list under it, a click goes to a tab, selects
    /// a row or answers a question by its shown choices. Nothing can be done only with it.
    pub fn on_mouse(&mut self, mouse: Mouse, hits: &Hits) -> Vec<Job> {
        if !self.mouse_wanted() {
            return Vec::new();
        }
        let focus_list = |app: &mut App, x: u16, y: u16| {
            if !matches!(app.mode, Mode::Normal) {
                return;
            }
            match hits.lists.iter().find(|(r, _)| inside(r, x, y)).map(|(_, id)| *id) {
                Some(ListId::Recent) => app.focus = Focus::Recent,
                Some(ListId::Blocked) => app.focus = Focus::Blocked,
                _ => {}
            }
        };
        match mouse {
            Mouse::WheelUp(x, y) | Mouse::WheelDown(x, y) => {
                if !matches!(self.mode, Mode::Normal | Mode::Help) {
                    return Vec::new();
                }
                focus_list(self, x, y);
                let key = if matches!(mouse, Mouse::WheelUp(..)) { Key::Up } else { Key::Down };
                let message = self.message.take();
                for _ in 0..3 {
                    self.on_key(key);
                }
                // Turning the wheel is not reading the message.
                self.message = message;
                Vec::new()
            }
            Mouse::Click(x, y) => {
                if let Some((_, key)) = hits.buttons.iter().find(|(r, _)| inside(r, x, y)) {
                    return self.on_key(*key);
                }
                if !matches!(self.mode, Mode::Normal) {
                    return Vec::new();
                }
                if let Some((_, tab)) = hits.tabs.iter().find(|(r, _)| inside(r, x, y)) {
                    return self.set_tab(*tab);
                }
                focus_list(self, x, y);
                if let Some((_, list, index)) = hits.rows.iter().find(|(r, ..)| inside(r, x, y)) {
                    match list {
                        ListId::Runs => self.run_sel = *index,
                        ListId::Keys => self.key_sel = *index,
                        ListId::Usage => self.usage_sel = *index,
                        ListId::Recent => self.recent_sel = *index,
                        ListId::Blocked => self.blocked_sel = *index,
                        ListId::Limits => self.limit_sel = *index,
                    }
                    self.clamp();
                }
                Vec::new()
            }
        }
    }

    fn selected_run(&self) -> Option<&Value> {
        self.runs_view().get(self.run_sel).copied()
    }

    fn selected_key(&self) -> Option<&KeyRow> {
        self.keys_view().get(self.key_sel).copied()
    }

    fn normal(&mut self, key: Key) -> Vec<Job> {
        match key {
            Key::Char('q') => {
                self.quit = true;
                Vec::new()
            }
            Key::Esc => {
                // Never quits: esc is what one presses to get out of something, and here it
                // takes the filter away when there is one.
                if let Some(filter) = self.filter_mut() {
                    filter.clear();
                }
                self.clamp();
                Vec::new()
            }
            Key::Char('?') => {
                self.help_scroll = 0;
                self.mode = Mode::Help;
                Vec::new()
            }
            Key::Right | Key::Char('l') => self.set_tab(self.tab + 1),
            Key::Left | Key::Char('h') => self.set_tab(self.tab + TABS.len() - 1),
            // On the Tunnel tab, tab goes from one of its lists to the other.
            Key::Tab | Key::BackTab if self.tab == TUNNEL => {
                self.focus = if self.focus == Focus::Recent { Focus::Blocked } else { Focus::Recent };
                Vec::new()
            }
            Key::Tab => self.set_tab(self.tab + 1),
            Key::BackTab => self.set_tab(self.tab + TABS.len() - 1),
            Key::Char(c @ '1'..='7') => self.set_tab(c as usize - '1' as usize),
            Key::Up | Key::Char('k') => self.stepped(-1),
            Key::Down | Key::Char('j') => self.stepped(1),
            Key::PageUp => self.stepped(-10),
            Key::PageDown => self.stepped(10),
            Key::Home => self.stepped(isize::MIN / 2),
            Key::End => self.stepped(isize::MAX / 2),
            Key::Char('/') if self.filter().is_some() => {
                self.mode = Mode::Filter;
                Vec::new()
            }
            Key::Enter => self.enter(),
            _ => self.tab_key(key),
        }
    }

    fn stepped(&mut self, by: isize) -> Vec<Job> {
        self.step(by);
        Vec::new()
    }

    /// Asks before something is done to the running gateway; says so when none answers.
    fn ask(&mut self, what: Confirm) -> Vec<Job> {
        if self.up() {
            self.mode = Mode::Confirm(what);
        } else {
            self.say(NEEDS_GATEWAY, Level::Bad);
        }
        Vec::new()
    }

    /// The keys that belong to the tab in front.
    fn tab_key(&mut self, key: Key) -> Vec<Job> {
        let Key::Char(c) = key else { return Vec::new() };
        match (self.tab, c) {
            (OVERVIEW | RUNS | SETTINGS, 'd') => self.ask(Confirm::Drain(self.status["draining"] != true)),
            (OVERVIEW | TUNNEL | SETTINGS, 'p') => {
                let (configured, on, ..) = self.tunnel();
                if self.up() && !configured {
                    // Nothing to switch: said plainly instead of a switch that does nothing.
                    self.say(
                        format!("{}: start the gateway with --trusted-proxy", crate::public::NOT_CONFIGURED),
                        Level::Info,
                    );
                    return Vec::new();
                }
                self.ask(Confirm::Public(!on))
            }
            (OVERVIEW | RUNS, 'E') => self.ask(Confirm::EvictAll),
            (OVERVIEW, 's') => {
                if self.up() {
                    self.mode = Mode::Details("Counts since the gateway started".into(), self.counts());
                } else {
                    self.say(NEEDS_GATEWAY, Level::Bad);
                }
                Vec::new()
            }
            (RUNS, 'c' | 'e') => {
                match self.selected_run().map(|r| s(&r["id"]).to_string()) {
                    Some(id) if c == 'c' => return self.ask(Confirm::Cancel(id)),
                    Some(id) => return self.ask(Confirm::Evict(id)),
                    None => self.say("no run is selected", Level::Info),
                }
                Vec::new()
            }
            (KEYS, 'n') => {
                self.mode = Mode::Input(Input::KeyLabel, String::new());
                Vec::new()
            }
            (KEYS, 'r' | 'o') => {
                match self.selected_key().map(|k| (k.live(), k.id.clone(), k.label.clone())) {
                    Some((true, id, label)) if c == 'r' => self.mode = Mode::Confirm(Confirm::Revoke(id, label)),
                    Some((true, id, label)) => self.mode = Mode::Confirm(Confirm::Rotate(id, label)),
                    Some((false, ..)) => self.say("this key is revoked already", Level::Info),
                    None => self.say("no key is selected", Level::Info),
                }
                Vec::new()
            }
            (KEYS | SETTINGS, 'R') => {
                if !self.up() {
                    self.say(NEEDS_GATEWAY, Level::Bad);
                    return Vec::new();
                }
                self.done = Some("the gateway has read the keys file again".to_string());
                self.action(json!({"cmd": "reload"}))
            }
            (USAGE, 'g') => {
                self.group = (self.group + 1) % GROUPS.len();
                self.usage_sel = 0;
                Vec::new()
            }
            (USAGE, 'G') => {
                self.group = (self.group + GROUPS.len() - 1) % GROUPS.len();
                self.usage_sel = 0;
                Vec::new()
            }
            (USAGE, 'w') => {
                self.days = match self.days {
                    1 => 7,
                    7 => 14,
                    14 => 30,
                    30 => 90,
                    90 => 400,
                    _ => 1,
                };
                self.usage = Value::Null;
                self.usage_sel = 0;
                self.poll(false)
            }
            (TUNNEL, 'r') => {
                if self.cf_settings.is_none() {
                    self.say(self.cf_note.clone(), Level::Info);
                }
                let mut jobs = self.read_cloudflare();
                if self.up() {
                    jobs.extend(self.admin(Tag::Recent, json!({"cmd": "recent"})));
                }
                jobs
            }
            (TUNNEL, 'b') => {
                let row =
                    self.recent_view().get(self.recent_sel).map(|r| (s(&r["address"]).to_string(), r["proxy"] == true));
                match row {
                    Some((_, true)) => self.say(
                        "this is the trusted proxy's own address (it named no client): blocking it at Cloudflare would do nothing",
                        Level::Info,
                    ),
                    Some((address, false)) => self.block(&address),
                    None => self.say("no recent address is selected (a types one in)", Level::Info),
                }
                Vec::new()
            }
            (TUNNEL, 'a') => {
                if self.cf_settings.is_none() {
                    self.say(self.cf_note.clone(), Level::Info);
                } else {
                    self.mode = Mode::Input(Input::Address, String::new());
                }
                Vec::new()
            }
            (TUNNEL, 'u') => {
                match self.blocked_view().get(self.blocked_sel).copied() {
                    Some(net) => self.unblock(net),
                    None if self.cf_settings.is_none() => self.say(self.cf_note.clone(), Level::Info),
                    None => self.say("no blocked address is selected (tab goes to the blocked list)", Level::Info),
                }
                Vec::new()
            }
            (SETTINGS, 'v') => {
                if !self.up() {
                    self.say(NEEDS_GATEWAY, Level::Bad);
                    return Vec::new();
                }
                self.admin(Tag::Health, json!({"cmd": "health"})).into_iter().collect()
            }
            (SETTINGS, 't' | 'T') => {
                if self.selftest_running {
                    self.say("a self-test is running already", Level::Info);
                    return Vec::new();
                }
                self.ask(Confirm::SelfTest(if c == 't' { "text" } else { "tools" }))
            }
            (SETTINGS, 'i') => {
                if self.up() {
                    self.mode =
                        Mode::Details("The gateway's config, and how clients connect".into(), self.config_lines());
                } else {
                    self.say(NEEDS_GATEWAY, Level::Bad);
                }
                Vec::new()
            }
            (LOG, 'f') => {
                self.log_back = 0;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// The Cloudflare settings and what it holds, or the reason nothing can be changed now (said).
    fn cloudflare_ready(&mut self) -> Option<(Settings, Snapshot)> {
        let Some(settings) = self.cf_settings.clone() else {
            self.say(self.cf_note.clone(), Level::Info);
            return None;
        };
        if self.cf.busy {
            self.say("Cloudflare is being asked; one moment", Level::Info);
            return None;
        }
        let Some(snapshot) = self.cf.snapshot.clone() else {
            self.say(
                match &self.cf.error {
                    Some(e) => format!("what Cloudflare holds could not be read (r reads again): {e}"),
                    None => "what Cloudflare holds is not read yet: r reads it".to_string(),
                },
                Level::Bad,
            );
            return None;
        };
        Some((settings, snapshot))
    }

    /// Asks before an address is blocked at Cloudflare, saying exactly what will change.
    fn block(&mut self, address: &str) {
        let Some((settings, snapshot)) = self.cloudflare_ready() else { return };
        let net = match Net::parse(address) {
            Ok(net) => net,
            Err(e) => return self.say(e, Level::Bad),
        };
        let overwrite = matches!(snapshot.rule, Rule::Edited { .. });
        match cloudflare::plan(&snapshot, net, true, overwrite, &settings.host) {
            Ok(after) => {
                let sentence = cloudflare::sentence(&snapshot, net, true, &after, &settings);
                self.mode = Mode::Confirm(Confirm::Block { net, sentence, overwrite });
            }
            Err(e) => self.say(e, Level::Info),
        }
    }

    fn unblock(&mut self, net: Net) {
        let Some((settings, snapshot)) = self.cloudflare_ready() else { return };
        match cloudflare::plan(&snapshot, net, false, false, &settings.host) {
            Ok(after) => {
                let sentence = cloudflare::sentence(&snapshot, net, false, &after, &settings);
                self.mode = Mode::Confirm(Confirm::Unblock { net, sentence });
            }
            Err(e) => self.say(e, Level::Info),
        }
    }

    /// Enter: the details of the selected row, or on the Settings tab a new value for the limit.
    fn enter(&mut self) -> Vec<Job> {
        let details: Option<(String, Vec<(String, String)>)> = match (self.tab, self.focus) {
            (OVERVIEW, _) => return self.set_tab(RUNS),
            (RUNS, _) => self.selected_run().map(|r| (format!("Run {}", s(&r["id"])), run_lines(r))),
            (KEYS, _) => self.selected_key().map(|k| (format!("Key {}", k.label), key_lines(k))),
            (USAGE, _) => self.usage_rows().get(self.usage_sel).map(|(name, counts)| {
                (format!("Usage of {name}, the last {} days (UTC)", self.days), usage_lines(counts))
            }),
            (TUNNEL, Focus::Recent) => self
                .recent_view()
                .get(self.recent_sel)
                .map(|r| (format!("Address {}", s(&r["address"])), self.recent_lines(r))),
            (TUNNEL, Focus::Blocked) => self.blocked_view().get(self.blocked_sel).map(|net| {
                let seen = self
                    .recent_all()
                    .iter()
                    .filter(|r| Net::parse(s(&r["address"])).is_ok_and(|a| net.contains(&a)))
                    .count();
                let lines = vec![
                    ("blocked at Cloudflare".to_string(), net.to_string()),
                    (
                        "for requests to".to_string(),
                        self.cf_settings.as_ref().map(|s| s.host.clone()).unwrap_or_default(),
                    ),
                    ("recent addresses it covers".to_string(), seen.to_string()),
                ];
                (format!("Blocked {net}"), lines)
            }),
            (SETTINGS, _) => {
                match self.live_limits().get(self.limit_sel) {
                    Some((name, _)) if self.up() => self.mode = Mode::Input(Input::Limit(name.clone()), String::new()),
                    _ => self.say(NEEDS_GATEWAY, Level::Bad),
                }
                return Vec::new();
            }
            _ => None,
        };
        if let Some((title, lines)) = details {
            self.mode = Mode::Details(title, lines);
        }
        Vec::new()
    }

    fn recent_lines(&self, r: &Value) -> Vec<(String, String)> {
        let now = n(&self.recent["now"]);
        let when = |t: &Value| format!("{} ({} ago)", crate::log::utc(n(t)), ago(now, n(t)));
        let mut lines = vec![
            ("address".to_string(), s(&r["address"]).to_string()),
            ("public requests".to_string(), n(&r["count"]).to_string()),
            ("refused for the key".to_string(), n(&r["denied"]).to_string()),
            ("first seen".to_string(), when(&r["first"])),
            ("last seen".to_string(), when(&r["last"])),
            ("the last one showed".to_string(), s(&r["key"]).to_string()),
            ("locked out by the gateway".to_string(), if r["locked"] == true { "yes, now" } else { "no" }.to_string()),
            (
                "blocked at Cloudflare".to_string(),
                match (self.blocked_by(s(&r["address"])), &self.cf.snapshot) {
                    (Some(by), _) => format!("yes, by {by}"),
                    (None, Some(_)) => "no".to_string(),
                    (None, None) => "not known".to_string(),
                },
            ),
        ];
        if r["proxy"] == true {
            lines.push((
                "note".to_string(),
                "the trusted proxy named no client: this is the proxy's own address".to_string(),
            ));
        }
        lines
    }

    fn counts(&self) -> Vec<(String, String)> {
        let stats = &self.status["stats"];
        let join = |v: &Value| -> String {
            v.as_object()
                .map(|m| m.iter().map(|(k, c)| format!("{k} {c}")).collect::<Vec<_>>().join(", "))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "none".to_string())
        };
        let models: Vec<String> = stats["runs_by_model"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| format!("{} {}", s(&m["name"]), n(&m["runs"])))
            .collect();
        vec![
            ("requests".to_string(), n(&stats["requests"]).to_string()),
            ("runs started".to_string(), n(&stats["runs_started"]).to_string()),
            ("busy (429)".to_string(), n(&stats["busy_429"]).to_string()),
            ("errors by kind".to_string(), join(&stats["errors"])),
            ("why runs ended".to_string(), join(&stats["run_ends"])),
            ("runs by model".to_string(), if models.is_empty() { "none".to_string() } else { models.join(", ") }),
            ("locked-out addresses".to_string(), n(&self.status["locked_addresses"]).to_string()),
        ]
    }

    fn config_lines(&self) -> Vec<(String, String)> {
        let st = &self.status;
        let c = &st["config"];
        let list = |v: &Value| -> String {
            let items: Vec<&str> = v.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        let listen = s(&st["listen"]);
        let base = listen.trim_end_matches("/v1");
        let mut lines = vec![
            ("listen".to_string(), listen.to_string()),
            ("host, port".to_string(), format!("{} {}", s(&c["host"]), n(&c["port"]))),
            ("allow-public".to_string(), c["allow_public"].to_string()),
            ("models".to_string(), list(&st["models"])),
            ("effort".to_string(), c["effort"].as_str().unwrap_or("the CLI's default").to_string()),
            ("cors origins".to_string(), list(&c["cors_origins"])),
            ("trusted proxies".to_string(), list(&c["trusted_proxies"])),
            ("state dir".to_string(), s(&st["state_dir"]).to_string()),
            ("keys file".to_string(), st["keys"]["file"].as_str().unwrap_or("none (no --keys)").to_string()),
            ("claude".to_string(), s(&c["claude"]).to_string()),
            ("login".to_string(), s(&c["credential"]).to_string()),
        ];
        if let Some(codex) = c["codex"].as_str() {
            lines.push(("codex".to_string(), format!("{codex} serves {}", list(&c["codex_models"]))));
        }
        lines.push(("routes".to_string(), list(&st["routes"])));
        let limits =
            st["limits"].as_object().map(|m| m.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", "));
        lines.push(("limits".to_string(), limits.unwrap_or_default()));
        // How a client connects; the key is a placeholder, never a real one.
        lines.push(("OpenAI clients".to_string(), format!("base URL {listen}, API key <your key>")));
        lines.push(("Anthropic clients".to_string(), format!("base URL {base}, header x-api-key: <your key>")));
        lines.push((
            "Claude Code".to_string(),
            format!("ANTHROPIC_BASE_URL={base} ANTHROPIC_API_KEY=<your key> claude"),
        ));
        lines.push(("curl".to_string(), format!("curl -H 'Authorization: Bearer <your key>' {listen}/models")));
        lines
    }

    fn confirmed(&mut self, what: Confirm) -> Vec<Job> {
        self.done = match &what {
            Confirm::Cancel(id) => Some(format!("run {id} was cancelled")),
            Confirm::SetLimit(name, value) => Some(format!("{name} is now {value}, for new runs")),
            _ => None,
        };
        let request = match what {
            Confirm::Cancel(id) => json!({"cmd": "cancel", "run": id}),
            Confirm::Evict(id) => json!({"cmd": "evict", "run": id}),
            Confirm::EvictAll => json!({"cmd": "evict"}),
            Confirm::Drain(on) => json!({"cmd": "drain", "on": on}),
            Confirm::Revoke(id, _) => return vec![Job::Revoke(id)],
            Confirm::Rotate(id, _) => return vec![Job::Rotate(id)],
            Confirm::NewKey(line) => return vec![Job::NewKey(line)],
            Confirm::Public(true) => json!({"cmd": "set_public", "on": true}),
            Confirm::Public(false) => {
                // Runs that came in public are still going: what becomes of them is asked.
                let (.., runs, _) = self.tunnel();
                if runs > 0 {
                    self.mode = Mode::Confirm(Confirm::CancelPublic(runs));
                    return Vec::new();
                }
                json!({"cmd": "set_public", "on": false, "cancel_public": false})
            }
            // Answered in `on_key`; a plain y never comes here.
            Confirm::CancelPublic(_) => return Vec::new(),
            Confirm::SetLimit(name, value) => json!({"cmd": "set", "name": name, "value": value}),
            Confirm::SelfTest(kind) => {
                self.selftest_running = true;
                self.say(format!("self-test ({kind}) running, up to two minutes ..."), Level::Info);
                return self.admin(Tag::SelfTest, json!({"cmd": "selftest", "kind": kind})).into_iter().collect();
            }
            // A rule someone changed by hand is replaced only after a question of its own.
            Confirm::Block { net, overwrite: true, .. } => {
                let expression = match self.cf.snapshot.as_ref().map(|s| &s.rule) {
                    Some(Rule::Edited { expression, .. }) => expression.clone(),
                    _ => String::new(),
                };
                self.mode = Mode::Confirm(Confirm::Overwrite { net, expression });
                return Vec::new();
            }
            Confirm::Block { net, .. } => return self.change_cloudflare(net, true, false),
            Confirm::Overwrite { net, .. } => return self.change_cloudflare(net, true, true),
            Confirm::Unblock { net, .. } => return self.change_cloudflare(net, false, false),
        };
        self.action(request)
    }

    fn change_cloudflare(&mut self, net: Net, block: bool, overwrite: bool) -> Vec<Job> {
        self.cf.busy = true;
        self.say("asking Cloudflare ...", Level::Info);
        vec![Job::CfChange { net, block, overwrite }]
    }

    fn entered(&mut self, purpose: Input, text: String) -> Vec<Job> {
        if text.is_empty() {
            return Vec::new();
        }
        // Nothing is made or changed on enter alone: it is asked first.
        match purpose {
            Input::KeyLabel => self.mode = Mode::Confirm(Confirm::NewKey(text)),
            Input::Limit(name) => self.mode = Mode::Confirm(Confirm::SetLimit(name, text)),
            Input::Address => self.block(&text),
        }
        Vec::new()
    }
}

/// Everything the gateway says of a run: names and numbers, never content.
fn run_lines(r: &Value) -> Vec<(String, String)> {
    let yes = |name: &str| if r[name] == true { "yes" } else { "no" }.to_string();
    let mut lines = vec![
        ("run".to_string(), s(&r["id"]).to_string()),
        ("model".to_string(), s(&r["model"]).to_string()),
        ("route".to_string(), s(&r["route"]).to_string()),
        ("protocol".to_string(), s(&r["protocol"]).to_string()),
        ("key".to_string(), s(&r["key"]).to_string()),
        (
            "came in".to_string(),
            if r["public"] == true { "through the tunnel (a trusted proxy)" } else { "directly (LAN or this machine)" }
                .to_string(),
        ),
        ("age".to_string(), duration(n(&r["age_secs"]))),
        (
            "waiting for tool results".to_string(),
            r["parked_secs"]
                .as_u64()
                .map(|p| format!("for {}", duration(p)))
                .unwrap_or_else(|| "no, at work".to_string()),
        ),
    ];
    // The request that started it, in numbers (a gateway older than these fields sends none).
    if r["msgs"].is_u64() {
        lines.push(("tools offered".to_string(), n(&r["tools"]).to_string()));
        lines.push(("images".to_string(), n(&r["images"]).to_string()));
        lines.push(("messages".to_string(), n(&r["msgs"]).to_string()));
        lines.push(("system prompt, bytes".to_string(), n(&r["sys"]).to_string()));
        lines.push(("streamed".to_string(), yes("stream")));
        lines.push(("output format asked".to_string(), yes("fmt")));
    }
    lines
}

fn key_lines(k: &KeyRow) -> Vec<(String, String)> {
    let all = |list: &Option<Vec<String>>, what: &str| {
        list.as_ref().map(|l| l.join(", ")).unwrap_or_else(|| format!("all {what}"))
    };
    vec![
        ("label".to_string(), k.label.clone()),
        ("id".to_string(), k.id.clone()),
        ("made".to_string(), crate::ctl::date(k.created)),
        ("state".to_string(), k.state()),
        (
            "runs at once".to_string(),
            k.max_runs
                .map(|n| n.to_string())
                .unwrap_or_else(|| "half of the gateway's (no limit of its own)".to_string()),
        ),
        ("models".to_string(), all(&k.models, "the gateway offers")),
        ("routes".to_string(), all(&k.routes, "routes")),
        ("the key itself".to_string(), "kept only as a hash; it was shown once, when it was made".to_string()),
    ]
}

fn usage_lines(c: &Value) -> Vec<(String, String)> {
    let row = |name: &str, key: &str| (name.to_string(), n(&c[key]).to_string());
    vec![
        row("requests", "requests"),
        row("runs started", "runs"),
        row("errors", "errors"),
        row("input tokens", "input"),
        row("output tokens", "output"),
        row("cache-read tokens", "cache_read"),
        row("cache-creation tokens", "cache_creation"),
        ("time".to_string(), format!("{} ({} s)", duration(n(&c["millis"]) / 1000), n(&c["millis"]) / 1000)),
    ]
}
