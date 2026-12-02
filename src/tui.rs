//! `model-gateway tui`: the operator's screen.
//!
//! It talks to a running bridge only over the admin channel (the same one `status` uses) and
//! works on the keys and usage files directly, so the Keys and Usage tabs work when no bridge
//! runs. Nothing it shows holds content: runs are named by id, model, route and key label, and
//! a new key is shown once, in a popup that only enter or esc closes (and not in its first
//! moment, so a key that was already on its way to the terminal cannot close it), and is dropped
//! when the popup closes. Everything that changes something, costs a model call or makes a key
//! asks for a `y` first.
//!
//! The state and its key handling (`App`) are kept apart from drawing and from the terminal, so
//! they are tested without one. Calls to the bridge and file work run on short-lived threads and
//! come back as `Reply`, so the screen never waits.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Clear, Padding, Paragraph, Row, Table, TableState, Tabs, Wrap};
use ratatui::Frame;
use serde_json::{json, Value};

use crate::admin::Client;
use crate::ctl::{self, duration, key_line, Opts};
use crate::keys::{self, KeyFile, KeyRecord};
use crate::secret::Secret;

pub const TABS: [&str; 6] = ["Status", "Usage", "Keys", "Control", "Health", "Log"];
const GROUPS: [(&str, &str); 5] = [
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
    Quit,
}

/// What the screen asks the workers to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// One admin request; the tag says where the answer goes.
    Admin(Tag, Value),
    /// Read the keys file.
    ListKeys,
    /// Make a key: the label and the options as `keys new` takes them.
    NewKey(String),
    Revoke(String),
    Rotate(String),
    /// Read the usage file (no bridge answers).
    UsageFile(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tag {
    Status,
    Usage,
    Logs,
    Health,
    SelfTest,
    /// A control action: its answer goes to the message line.
    Action,
}

/// What comes back.
#[derive(Debug)]
pub enum Reply {
    Admin(Tag, Result<Value, String>),
    Keys(Result<Vec<KeyRecord>, String>),
    /// A key made or rotated: shown once.
    Made(Result<(Secret, String), String>),
    /// A revoke, or a reload's note.
    Note(String),
    UsageFile(Value),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    KeyLabel,
    Limit(String),
}

#[derive(Debug, Clone)]
pub enum Mode {
    Normal,
    Input(Input, String),
    Confirm(Confirm),
    /// A new key, shown once.
    Shown(Secret, String),
    Help,
}

pub struct App {
    pub tab: usize,
    pub mode: Mode,
    pub quit: bool,
    /// The bridge answered the last status request.
    pub online: bool,
    pub status: Value,
    pub usage: Value,
    pub usage_live: bool,
    pub group: usize,
    pub days: usize,
    pub keys: Vec<KeyRecord>,
    pub logs: Vec<(u64, String)>,
    /// How many lines up from the end the log view is (0 follows).
    pub log_back: usize,
    pub health: Value,
    pub selftest: Value,
    pub message: String,
    pub run_sel: usize,
    pub key_sel: usize,
    pub limit_sel: usize,
    /// Requests sent and not yet answered, so polls do not pile up.
    pub waiting: Vec<Tag>,
    pub keys_waiting: bool,
    /// When the key popup came up, and how long it ignores every key after that.
    pub shown_at: Option<Instant>,
    pub hold: Duration,
    /// Keys made while another one is still shown; shown one after the other, none lost.
    pub more_keys: Vec<(Secret, String)>,
    /// The bridge's process id as last seen: a new one means a new bridge and a new log.
    pub bridge_pid: Option<u64>,
}

/// How long the key popup ignores keys after it appears.
const SHOWN_HOLD: Duration = Duration::from_millis(1500);

const KEEP_LOG: usize = 2000;

impl Default for App {
    fn default() -> Self {
        App {
            tab: 0,
            mode: Mode::Normal,
            quit: false,
            online: false,
            status: Value::Null,
            usage: Value::Null,
            usage_live: false,
            group: 0,
            days: 14,
            keys: Vec::new(),
            logs: Vec::new(),
            log_back: 0,
            health: Value::Null,
            selftest: Value::Null,
            message: String::new(),
            run_sel: 0,
            key_sel: 0,
            limit_sel: 0,
            waiting: Vec::new(),
            keys_waiting: false,
            shown_at: None,
            hold: SHOWN_HOLD,
            more_keys: Vec::new(),
            bridge_pid: None,
        }
    }
}

fn clamp_sel(sel: &mut usize, len: usize) {
    *sel = if len == 0 { 0 } else { (*sel).min(len - 1) };
}

fn step(sel: &mut usize, len: usize, down: bool) {
    if len == 0 {
        *sel = 0;
    } else if down {
        *sel = (*sel + 1).min(len - 1);
    } else {
        *sel = sel.saturating_sub(1);
    }
}

impl App {
    pub fn runs(&self) -> &[Value] {
        self.status["runs"].as_array().map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn live_limits(&self) -> Vec<(String, String)> {
        let names = self.status["live_limits"].as_array().cloned().unwrap_or_default();
        let shown = |v: &Value| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        names.iter().filter_map(Value::as_str).map(|n| (n.to_string(), shown(&self.status["limits"][n]))).collect()
    }

    fn selected_run(&self) -> Option<String> {
        self.runs().get(self.run_sel).and_then(|r| r["id"].as_str()).map(str::to_string)
    }

    /// The tunnel switch as the bridge reports it: (configured, on, public runs, refused).
    pub fn tunnel(&self) -> (bool, bool, u64, u64) {
        let p = &self.status["public"];
        (p["configured"] == true, p["on"] == true, n(&p["runs"]), n(&p["refused"]))
    }

    /// The line that says it, for the Status and Control tabs.
    pub fn tunnel_line(&self) -> String {
        match self.tunnel() {
            (false, on, ..) => {
                format!(
                    "Tunnel: {} ({}; the switch has no effect)",
                    if on { "on" } else { "off" },
                    crate::public::NOT_CONFIGURED
                )
            }
            (true, true, runs, _) => format!("Tunnel: ON (public requests allowed)   public runs now {runs}"),
            (true, false, runs, refused) => {
                format!("Tunnel: OFF (public requests refused: {refused} since the switch)   public runs still going {runs}")
            }
        }
    }

    fn selected_key(&self) -> Option<&KeyRecord> {
        self.keys.get(self.key_sel)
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

    /// The polls due now (called about once a second, and on a tab change).
    pub fn poll(&mut self, slow: bool) -> Vec<Job> {
        let mut jobs: Vec<Job> = Vec::new();
        jobs.extend(self.admin(Tag::Status, json!({"cmd": "status"})));
        let after = self.logs.last().map(|(n, _)| *n).unwrap_or(0);
        if self.online {
            jobs.extend(self.admin(Tag::Logs, json!({"cmd": "logs", "after": after})));
        }
        if slow || self.usage.is_null() {
            if self.online {
                jobs.extend(self.admin(Tag::Usage, json!({"cmd": "usage", "days": self.days})));
            } else {
                jobs.push(Job::UsageFile(self.days));
            }
        }
        if (slow || self.tab == 2) && !self.keys_waiting {
            self.keys_waiting = true;
            jobs.push(Job::ListKeys);
        }
        jobs
    }

    /// Takes a reply in.
    pub fn apply(&mut self, reply: Reply) {
        match reply {
            Reply::Admin(tag, result) => {
                self.waiting.retain(|t| *t != tag);
                match (tag, result) {
                    (Tag::Status, Ok(v)) => {
                        // Another bridge than before (it was restarted): its log starts anew,
                        // and so must the place this screen reads it from.
                        let pid = v["pid"].as_u64();
                        if self.bridge_pid.is_some() && self.bridge_pid != pid {
                            self.logs.clear();
                            self.log_back = 0;
                            self.waiting.retain(|t| *t != Tag::Logs);
                        }
                        self.bridge_pid = pid;
                        self.online = true;
                        self.status = v;
                        let len = self.runs().len();
                        clamp_sel(&mut self.run_sel, len);
                    }
                    (Tag::Status, Err(_)) => {
                        self.online = false;
                        self.status = Value::Null;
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
                                }
                            }
                        }
                        if self.logs.len() > KEEP_LOG {
                            self.logs.drain(..self.logs.len() - KEEP_LOG);
                        }
                    }
                    (Tag::Health, Ok(v)) => self.health = v,
                    (Tag::SelfTest, Ok(v)) => {
                        let pass = v["pass"] == true;
                        self.message = format!(
                            "self-test {}: {} ({} ms)",
                            if pass { "passed" } else { "FAILED" },
                            v["why"].as_str().unwrap_or(""),
                            v["millis"].as_u64().unwrap_or(0)
                        );
                        self.selftest = v;
                    }
                    (Tag::Action, Ok(v)) => {
                        self.message = match (v.get("evicted"), v["public"]["on"].as_bool()) {
                            (Some(n), _) => format!("{n} waiting runs ended"),
                            (None, Some(true)) => "tunnel ON: public requests are let in again".to_string(),
                            (None, Some(false)) => {
                                format!(
                                    "tunnel OFF: public requests are refused; {} public runs cancelled",
                                    n(&v["cancelled"])
                                )
                            }
                            (None, None) => "done".to_string(),
                        };
                        // Shown at once, not at the next poll.
                        if v["public"].is_object() && self.status.is_object() {
                            self.status["public"] = v["public"].clone();
                        }
                    }
                    (_, Err(e)) => self.message = e,
                }
            }
            Reply::Keys(Ok(keys)) => {
                self.keys_waiting = false;
                self.keys = keys;
                clamp_sel(&mut self.key_sel, self.keys.len());
            }
            Reply::Keys(Err(e)) => {
                self.keys_waiting = false;
                self.message = e;
            }
            Reply::Made(Ok((secret, label))) => {
                if matches!(self.mode, Mode::Shown(..)) {
                    self.more_keys.push((secret, label));
                } else {
                    self.show_key(secret, label);
                }
            }
            Reply::Made(Err(e)) | Reply::Note(e) => self.message = e,
            Reply::UsageFile(v) => {
                self.usage = v;
                self.usage_live = false;
            }
        }
    }

    fn show_key(&mut self, secret: Secret, label: String) {
        self.mode = Mode::Shown(secret, label);
        self.shown_at = Some(Instant::now());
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
            Mode::Normal => self.normal(key),
            Mode::Help | Mode::Shown(..) => Vec::new(),
            // The second question of switching the tunnel off has three answers, and none of
            // them is given by a stray key.
            Mode::Confirm(Confirm::CancelPublic(runs)) => {
                let off = |cancel: bool| json!({"cmd": "set_public", "on": false, "cancel_public": cancel});
                match key {
                    Key::Char('y') | Key::Char('Y') => self.admin(Tag::Action, off(true)).into_iter().collect(),
                    Key::Char('n') | Key::Char('N') => self.admin(Tag::Action, off(false)).into_iter().collect(),
                    Key::Esc => {
                        self.message = "left as it was: the tunnel is still on".into();
                        Vec::new()
                    }
                    _ => {
                        self.mode = Mode::Confirm(Confirm::CancelPublic(runs));
                        Vec::new()
                    }
                }
            }
            Mode::Confirm(what) => match key {
                Key::Char('y') | Key::Char('Y') => self.confirmed(what),
                _ => {
                    self.message = "left as it was".into();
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

    fn normal(&mut self, key: Key) -> Vec<Job> {
        let offline = "no gateway answers; this needs a running gateway";
        match key {
            Key::Char('q') | Key::Esc => {
                self.quit = true;
                Vec::new()
            }
            Key::Char('?') => {
                self.mode = Mode::Help;
                Vec::new()
            }
            Key::Tab | Key::Right => {
                self.tab = (self.tab + 1) % TABS.len();
                self.poll(false)
            }
            Key::BackTab | Key::Left => {
                self.tab = (self.tab + TABS.len() - 1) % TABS.len();
                self.poll(false)
            }
            Key::Char(c @ '1'..='6') => {
                self.tab = c as usize - '1' as usize;
                self.poll(false)
            }
            Key::Up | Key::Down => {
                let down = key == Key::Down;
                match self.tab {
                    0 => {
                        let len = self.runs().len();
                        step(&mut self.run_sel, len, down)
                    }
                    1 => step(&mut self.group, GROUPS.len(), down),
                    2 => step(&mut self.key_sel, self.keys.len(), down),
                    3 => {
                        let len = self.live_limits().len();
                        step(&mut self.limit_sel, len, down)
                    }
                    5 => {
                        self.log_back = if down {
                            self.log_back.saturating_sub(1)
                        } else {
                            (self.log_back + 1).min(self.logs.len())
                        }
                    }
                    _ => {}
                }
                Vec::new()
            }
            Key::Char('d') if self.tab == 0 || self.tab == 3 => {
                if !self.online {
                    self.message = offline.into();
                } else {
                    self.mode = Mode::Confirm(Confirm::Drain(self.status["draining"] != true));
                }
                Vec::new()
            }
            Key::Char('p') if self.tab == 0 || self.tab == 3 => {
                let (configured, on, ..) = self.tunnel();
                if !self.online {
                    self.message = offline.into();
                } else if !configured {
                    // Nothing to switch: said plainly instead of a switch that does nothing.
                    self.message = format!("{}: start the gateway with --trusted-proxy", crate::public::NOT_CONFIGURED);
                } else {
                    self.mode = Mode::Confirm(Confirm::Public(!on));
                }
                Vec::new()
            }
            Key::Char('c') if self.tab == 0 => {
                match self.selected_run() {
                    Some(id) => self.mode = Mode::Confirm(Confirm::Cancel(id)),
                    None => self.message = "no run to cancel".into(),
                }
                Vec::new()
            }
            Key::Char('e') if self.tab == 0 => {
                match self.selected_run() {
                    Some(id) => self.mode = Mode::Confirm(Confirm::Evict(id)),
                    None => self.message = "no run to end".into(),
                }
                Vec::new()
            }
            Key::Char('E') if self.tab == 0 => {
                self.mode = Mode::Confirm(Confirm::EvictAll);
                Vec::new()
            }
            Key::Char('w') if self.tab == 1 => {
                self.days = match self.days {
                    1 => 7,
                    7 => 14,
                    14 => 30,
                    30 => 90,
                    90 => 400,
                    _ => 1,
                };
                self.usage = Value::Null;
                self.poll(false)
            }
            Key::Char('n') if self.tab == 2 => {
                self.mode = Mode::Input(Input::KeyLabel, String::new());
                Vec::new()
            }
            Key::Char('r') if self.tab == 2 => {
                if let Some(k) = self.selected_key().filter(|k| k.revoked.is_none()) {
                    self.mode = Mode::Confirm(Confirm::Revoke(k.id.clone(), k.label.clone()));
                }
                Vec::new()
            }
            Key::Char('o') if self.tab == 2 => {
                if let Some(k) = self.selected_key().filter(|k| k.revoked.is_none()) {
                    self.mode = Mode::Confirm(Confirm::Rotate(k.id.clone(), k.label.clone()));
                }
                Vec::new()
            }
            Key::Enter if self.tab == 3 => {
                match self.live_limits().get(self.limit_sel) {
                    Some((name, _)) if self.online => {
                        self.mode = Mode::Input(Input::Limit(name.clone()), String::new())
                    }
                    _ => self.message = offline.into(),
                }
                Vec::new()
            }
            Key::Char('R') if self.tab == 3 || self.tab == 2 => {
                self.admin(Tag::Action, json!({"cmd": "reload"})).into_iter().collect()
            }
            Key::Char('v') if self.tab == 4 => self.admin(Tag::Health, json!({"cmd": "health"})).into_iter().collect(),
            Key::Char(c @ ('t' | 'T')) if self.tab == 4 => {
                if !self.online {
                    self.message = offline.into();
                    return Vec::new();
                }
                self.mode = Mode::Confirm(Confirm::SelfTest(if c == 't' { "text" } else { "tools" }));
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirmed(&mut self, what: Confirm) -> Vec<Job> {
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
                self.message = format!("self-test ({kind}) running, up to two minutes ...");
                return self.admin(Tag::SelfTest, json!({"cmd": "selftest", "kind": kind})).into_iter().collect();
            }
        };
        self.admin(Tag::Action, request).into_iter().collect()
    }

    fn entered(&mut self, purpose: Input, text: String) -> Vec<Job> {
        if text.is_empty() {
            return Vec::new();
        }
        // Nothing is made or changed on enter alone: it is asked first.
        self.mode = Mode::Confirm(match purpose {
            Input::KeyLabel => Confirm::NewKey(text),
            Input::Limit(name) => Confirm::SetLimit(name, text),
        });
        Vec::new()
    }
}

/// Where the workers find things.
#[derive(Clone)]
pub struct Places {
    pub state_dir: PathBuf,
    pub keys_path: PathBuf,
}

fn admin_call(places: &Places, request: Value) -> Result<Value, String> {
    Client::new(&places.state_dir)?.call(request)
}

fn reload_note(places: &Places) -> &'static str {
    match admin_call(places, json!({"cmd": "reload"})) {
        Ok(_) => "; the running gateway has read the keys file again",
        Err(_) => "",
    }
}

/// Makes a key from "label [--expires D] [--max-runs N] [--models a,b] [--routes r,s]".
pub fn new_key(path: &std::path::Path, line: &str) -> Result<(Secret, String), String> {
    let o = ctl::parse_opts(line.split_whitespace().map(Into::into).collect())?;
    let [label] = o.words.as_slice() else {
        return Err("give one label (no spaces), then any options".into());
    };
    let options = ctl::key_options(&o)?;
    // Under the file's lock, like every change to it (see `keys::update`).
    let (secret, record) = keys::update(path, |file| file.generate(label, options))?;
    Ok((secret, record.label))
}

/// Does one job (on its own thread).
pub fn work(places: &Places, job: Job) -> Reply {
    match job {
        Job::Admin(tag, request) => Reply::Admin(tag, admin_call(places, request)),
        Job::ListKeys => Reply::Keys(KeyFile::load(&places.keys_path).map(|f| f.keys)),
        Job::NewKey(line) => {
            let made = new_key(&places.keys_path, &line);
            if made.is_ok() {
                let _ = reload_note(places);
            }
            Reply::Made(made)
        }
        Job::Revoke(id) => {
            let done = keys::update(&places.keys_path, |f| f.revoke(&id));
            Reply::Note(match done {
                Ok(r) => format!("revoked {}{}", r.label, reload_note(places)),
                Err(e) => e,
            })
        }
        Job::Rotate(id) => {
            // A key that has expired is not rotated here (the new one would be dead at once);
            // the refusal says how to give it a new expiry.
            let done = keys::update(&places.keys_path, |f| f.rotate(&id, None)).map(|(secret, r)| (secret, r.label));
            if done.is_ok() {
                let _ = reload_note(places);
            }
            Reply::Made(done)
        }
        Job::UsageFile(days) => {
            let (history, _) = crate::usage::History::load(&places.state_dir.join("usage.json"));
            Reply::UsageFile(history.summary(days, keys::now()))
        }
    }
}

fn map_key(code: KeyCode, modifiers: KeyModifiers) -> Option<Key> {
    Some(match code {
        KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => Key::Quit,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Backspace => Key::Backspace,
        _ => return None,
    })
}

/// Runs the screen until the operator quits.
pub fn run(o: &Opts) -> Result<String, String> {
    let state_dir = o.state_dir()?;
    let explicit_keys = o.keys.is_some();
    let mut places = Places { state_dir, keys_path: o.keys_path()? };
    let (tx, rx) = mpsc::channel::<Reply>();
    let mut app = App::default();
    let mut terminal = ratatui::try_init().map_err(|_| "cannot open the terminal".to_string())?;
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let mut last_slow = Instant::now() - Duration::from_secs(60);
    let result = loop {
        if !explicit_keys {
            // Manage the file the running bridge uses.
            if let Some(file) = app.status["keys"]["file"].as_str() {
                places.keys_path = PathBuf::from(file);
            }
        }
        let mut jobs = Vec::new();
        if last_poll.elapsed() >= Duration::from_secs(1) {
            let slow = last_slow.elapsed() >= Duration::from_secs(10);
            if slow {
                last_slow = Instant::now();
            }
            last_poll = Instant::now();
            jobs.extend(app.poll(slow));
        }
        while let Ok(reply) = rx.try_recv() {
            app.apply(reply);
        }
        if terminal.draw(|f| draw(f, &app, &places)).is_err() {
            break Err("cannot draw on the terminal".to_string());
        }
        match event::poll(Duration::from_millis(200)) {
            Ok(true) => {
                if let Ok(Event::Key(k)) = event::read() {
                    // Windows also reports releases.
                    if k.kind == KeyEventKind::Press {
                        if let Some(key) = map_key(k.code, k.modifiers) {
                            jobs.extend(app.on_key(key));
                        }
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break Err("cannot read the terminal".to_string()),
        }
        for job in jobs {
            let (tx, places) = (tx.clone(), places.clone());
            std::thread::spawn(move || {
                let _ = tx.send(work(&places, job));
            });
        }
        if app.quit {
            break Ok(String::new());
        }
    };
    ratatui::restore();
    result
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// The colours of the screen: one accent, and green, yellow and red only where they mean something.
fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn accent() -> Style {
    Style::new().fg(Color::Cyan)
}

fn good() -> Style {
    Style::new().fg(Color::Green)
}

fn warn() -> Style {
    Style::new().fg(Color::Yellow)
}

fn bad() -> Style {
    Style::new().fg(Color::Red)
}

fn header() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

fn selected() -> Style {
    Style::new().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
}

/// A framed area: a quiet border, a bold accent title and a little air inside.
fn panel<'a>(title: impl Into<Line<'a>>) -> Block<'a> {
    framed(title, dim())
}

fn framed<'a>(title: impl Into<Line<'a>>, border: Style) -> Block<'a> {
    let title: Line<'a> = title.into();
    let mut spans = vec![Span::raw(" ")];
    spans.extend(title.spans);
    spans.push(Span::raw(" "));
    Block::bordered().border_style(border).padding(Padding::horizontal(1)).title(Line::from(spans).style(header()))
}

/// "label value   label value ...": the labels quiet, each value in its own style.
fn fields(items: Vec<(&'static str, String, Style)>) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (label, value, style)) in items.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(label, dim()));
        spans.push(Span::styled(value, style));
    }
    Line::from(spans)
}

/// The tunnel line in the colour of its state: green when public requests are let in, red when refused.
fn tunnel_style(line: &str) -> Style {
    if line.starts_with("Tunnel: ON") {
        good().add_modifier(Modifier::BOLD)
    } else if line.starts_with("Tunnel: OFF") {
        bad().add_modifier(Modifier::BOLD)
    } else {
        dim()
    }
}

/// The keys of a hint line stand out, their words stay quiet. The text is the hint's, unchanged.
fn hint_line(hint: &str) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, item) in hint.split("  ").enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        match item.split_once(' ') {
            Some((key, words)) => {
                spans.push(Span::styled(key.to_string(), header()));
                spans.push(Span::styled(format!(" {words}"), dim()));
            }
            None => spans.push(Span::styled(item.to_string(), header())),
        }
    }
    Line::from(spans)
}

/// A log line: the time quiet, trouble in red, a warning in yellow.
fn log_line(text: &str) -> Line<'static> {
    let lower = text.to_ascii_lowercase();
    let style = if ["error", "failed", "refused", "locked out", "panicked"].iter().any(|w| lower.contains(w)) {
        bad()
    } else if ["warn", " 429", "busy", "draining", "timeout", "timed out", "cancel"].iter().any(|w| lower.contains(w)) {
        warn()
    } else {
        Style::new()
    };
    match text.split_once(' ') {
        Some((time, rest)) => {
            Line::from(vec![Span::styled(time.to_string(), dim()), Span::styled(format!(" {rest}"), style)])
        }
        None => Line::from(Span::styled(text.to_string(), style)),
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

pub fn draw(f: &mut Frame, app: &App, places: &Places) {
    let [top, body, bottom] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    let state = if app.online {
        Span::styled(
            format!(
                "gateway {} up {}",
                app.status["version"].as_str().unwrap_or(""),
                duration(n(&app.status["stats"]["uptime_secs"]))
            ),
            good(),
        )
    } else {
        Span::styled("no gateway answers", bad().add_modifier(Modifier::BOLD))
    };
    let titles: Vec<Line> = TABS
        .iter()
        .enumerate()
        .map(|(i, t)| Line::from(vec![Span::styled((i + 1).to_string(), dim()), Span::raw(format!(" {t}"))]))
        .collect();
    let [tabs_area, state_area] = Layout::horizontal([Constraint::Min(10), Constraint::Length(30)]).areas(top);
    f.render_widget(
        Tabs::new(titles)
            .select(app.tab)
            .highlight_style(selected())
            .divider(Span::styled("|", dim()))
            .padding(" ", " "),
        tabs_area,
    );
    f.render_widget(Paragraph::new(Line::from(state)).right_aligned(), state_area);
    match app.tab {
        0 => draw_status(f, app, body),
        1 => draw_usage(f, app, body),
        2 => draw_keys(f, app, body, places),
        3 => draw_control(f, app, body),
        4 => draw_health(f, app, body),
        _ => draw_log(f, app, body),
    }
    let hint = match app.tab {
        0 => "c cancel run  e end waiting run  E end all waiting  d drain  p tunnel on/off (each asks y)",
        1 => "up/down grouping  w window",
        2 => "n new  r revoke  o rotate  R reload",
        3 => "enter change  d drain  p tunnel on/off  R reload keys",
        4 => "v version  t text test  T tool test",
        _ => "up/down scroll",
    };
    let line = if app.message.is_empty() {
        hint_line(&format!("{hint}  ? help  q quit"))
    } else {
        Line::from(Span::styled(app.message.clone(), warn().add_modifier(Modifier::BOLD)))
    };
    f.render_widget(Paragraph::new(line), bottom);
    draw_popup(f, app, body);
}

/// The popup of a new key. The key stands on a line of its own that is never wrapped or cut:
/// when the terminal is too narrow for it, the popup says so and keeps the key until it fits.
/// The popup takes the whole width and has no side borders, so the key's row holds the key and
/// nothing else: marking the line with the mouse takes exactly the key.
fn draw_key(f: &mut Frame, app: &App, area: Rect, secret: &Secret, label: &str) {
    let key = secret.expose();
    let needed = key.chars().count() as u16;
    let held = app.shown_at.is_some_and(|at| at.elapsed() < app.hold);
    let close = if held { "(one moment ...)" } else { "enter or esc closes this; no other key does" };
    let more = match app.more_keys.len() {
        0 => String::new(),
        n => format!("  ({n} more to show after this one)"),
    };
    let lines: Vec<Line> = if area.width >= needed {
        vec![
            Line::from(Span::styled(key.to_string(), good().add_modifier(Modifier::BOLD))),
            Line::from(""),
            Line::from(format!("The key for \"{label}\". Copy it now: it is kept only as a hash and")),
            Line::from(Span::styled("cannot be shown again.", warn())),
            Line::from(""),
            Line::from(Span::styled(format!("{close}{more}"), dim())),
        ]
    } else {
        vec![
            Line::from(format!("The key for \"{label}\" is made and waits here.")),
            Line::from(format!("Make the terminal at least {needed} columns wide to see it")),
            Line::from("(it would be cut or broken in two as it is)."),
            Line::from(""),
            Line::from(format!("{close}{more}")),
        ]
    };
    let rect = centered(area, area.width, lines.len() as u16 + 2);
    f.render_widget(Clear, rect);
    let block = Block::new()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(good())
        .title(Line::from("New key, shown only now").style(good().add_modifier(Modifier::BOLD)));
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn draw_popup(f: &mut Frame, app: &App, area: Rect) {
    if let Mode::Shown(secret, label) = &app.mode {
        return draw_key(f, app, area, secret, label);
    }
    let (title, text, height) = match &app.mode {
        Mode::Normal | Mode::Shown(..) => return,
        Mode::Help => (
            "Help",
            "1-6, tab, left/right: switch tabs\nup/down: select\nq or esc: quit (ctrl-c too)\n\n\
             Status: c cancels the selected run, e ends it if it waits for tool results,\nE ends every waiting run, d drains (no new runs; follow-ups go on).\n\
             Usage: up/down picks the grouping, w the window in days.\n\
             Keys: n makes a key: a label, then options as `keys new` takes them\n(--expires D --max-runs N --models a,b --routes chat,messages).\n\
             r revokes, o rotates (the old key is revoked). The new key is shown once;\nonly enter or esc closes it.\n\
             Control: enter changes the selected limit for new runs.\n\
             p (Status, Control): the tunnel switch. Off refuses every request that comes\nthrough the trusted proxy; the LAN and the tunnel itself are not touched.\n\
             Health: v asks the CLI's version, t and T run a small real test.\n\
             Whatever changes something or calls the model asks for y first.\n\nany key closes this"
                .to_string(),
            20,
        ),
        Mode::Confirm(what) => {
            let q = match what {
                Confirm::Cancel(id) => format!("Cancel run {id}?"),
                Confirm::Evict(id) => format!("End run {id} if it waits for tool results?"),
                Confirm::EvictAll => "End every run that waits for tool results?".to_string(),
                Confirm::Drain(true) => "Drain: refuse new runs (follow-ups of running ones go on)?".to_string(),
                Confirm::Drain(false) => "Stop draining and take new runs again?".to_string(),
                Confirm::Revoke(_, label) => format!("Revoke the key \"{label}\"? Its next request is refused."),
                Confirm::Rotate(_, label) => format!("Make a new key for \"{label}\" and revoke the old one?"),
                Confirm::SetLimit(name, value) => format!("Set {name} to {value} (for new runs)?"),
                Confirm::NewKey(line) => format!("Make a new key: {line} ?"),
                Confirm::SelfTest("tools") => {
                    "Run the tool self-test? It is a real model call (a tool round) and uses a slot.".to_string()
                }
                Confirm::SelfTest(_) => "Run the text self-test? It is a real model call and uses a slot.".to_string(),
                Confirm::Public(true) => "Switch the tunnel ON: let public requests in again?".to_string(),
                Confirm::Public(false) => "Switch the tunnel OFF: refuse every public request (the LAN is not touched)?".to_string(),
                Confirm::CancelPublic(runs) => {
                    let text = format!(
                        "{runs} runs that came in through the tunnel are still going.\n\n\
                         y: switch off and cancel them\nn: switch off and let them finish\nesc: leave the tunnel on"
                    );
                    let width = text.lines().map(|l| l.chars().count()).max().unwrap_or(20) as u16 + 4;
                    let rect = centered(area, width.max(40), 8);
                    f.render_widget(Clear, rect);
                    let block = framed("Tunnel off", warn());
                    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(block), rect);
                    return;
                }
            };
            ("Confirm", format!("{q}\n\ny: yes, any other key: no"), 6)
        }
        Mode::Input(Input::KeyLabel, buffer) => (
            "New key",
            format!("label [--expires D] [--max-runs N] [--models a,b] [--routes r,s]\n\n> {buffer}_\n\nenter: go on (it asks before it makes the key), esc: leave"),
            7,
        ),
        Mode::Input(Input::Limit(name), buffer) => (
            "Change limit",
            format!("new value for {name} (for new runs)\n\n> {buffer}_\n\nenter: go on (it asks before it changes), esc: leave"),
            7,
        ),
    };
    let width = text.lines().map(|l| l.chars().count()).max().unwrap_or(20) as u16 + 4;
    let rect = centered(area, width.max(40), height + 2);
    f.render_widget(Clear, rect);
    let border = if title == "Confirm" { warn() } else { accent() };
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(framed(title, border)), rect);
}

fn offline(f: &mut Frame, area: Rect, what: &str) {
    let text = format!(
        "No gateway answers on the admin channel.\n\n{what}\n\nStart the gateway (with the same --state-dir) and this screen fills in."
    );
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(framed("Not connected", bad())), area);
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    if !app.online {
        return offline(f, area, "Keys and usage history are still read from their files (tabs 2 and 3).");
    }
    let s = &app.status;
    let [head, runs_area, side] =
        Layout::vertical([Constraint::Length(8), Constraint::Min(4), Constraint::Length(5)]).areas(area);
    let draining = if s["draining"] == true { "  DRAINING" } else { "" };
    let keys = &s["keys"];
    let used = n(&s["slots"]["max"]).saturating_sub(n(&s["slots"]["free"]));
    let max = n(&s["slots"]["max"]);
    let tunnel = app.tunnel_line();
    let more = |count: u64, style: Style| if count > 0 { style } else { Style::new() };
    let head_text = vec![
        Line::from(Span::styled(tunnel.clone(), tunnel_style(&tunnel))),
        Line::from(vec![
            Span::styled("listen ", dim()),
            Span::styled(s["listen"].as_str().unwrap_or("").to_string(), accent()),
            Span::styled("   pid ", dim()),
            Span::raw(n(&s["pid"]).to_string()),
            Span::styled(draining.to_string(), bad().add_modifier(Modifier::BOLD)),
        ]),
        fields(vec![
            ("runs ", format!("{used} of {max}"), if max > 0 && used >= max { warn() } else { Style::new() }),
            ("waiting for tool results ", n(&s["parked"]).to_string(), more(n(&s["parked"]), warn())),
            ("locked-out addresses ", n(&s["locked_addresses"]).to_string(), more(n(&s["locked_addresses"]), bad())),
        ]),
        fields(vec![
            ("requests ", n(&s["stats"]["requests"]).to_string(), Style::new()),
            ("runs started ", n(&s["stats"]["runs_started"]).to_string(), Style::new()),
            ("busy (429) ", n(&s["stats"]["busy_429"]).to_string(), more(n(&s["stats"]["busy_429"]), warn())),
        ]),
        Line::from(vec![
            Span::styled("keys ", dim()),
            if keys["required"] == true {
                Span::styled("required", good())
            } else {
                Span::styled("not asked (loopback)", warn())
            },
            Span::raw(format!("   {} unnamed, {} named live", n(&keys["unnamed"]), n(&keys["named_live"]))),
        ]),
        Line::from(vec![
            Span::styled("routes ", dim()),
            Span::raw(
                s["routes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
            ),
        ]),
    ];
    f.render_widget(Paragraph::new(head_text).block(panel("Gateway")), head);
    let rows: Vec<Row> = app
        .runs()
        .iter()
        .map(|r| {
            Row::new(vec![
                Cell::from(Span::styled(r["id"].as_str().unwrap_or("").to_string(), dim())),
                Cell::from(r["model"].as_str().unwrap_or("").to_string()),
                Cell::from(Span::styled(r["route"].as_str().unwrap_or("").to_string(), dim())),
                Cell::from(Span::styled(r["protocol"].as_str().unwrap_or("").to_string(), dim())),
                Cell::from(Span::styled(r["key"].as_str().unwrap_or("").to_string(), accent())),
                Cell::from(duration(n(&r["age_secs"]))),
                Cell::from(Span::styled(r["parked_secs"].as_u64().map(duration).unwrap_or_default(), warn())),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(9),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(10),
        Constraint::Min(10),
        Constraint::Length(8),
        Constraint::Length(8),
    ];
    let table = Table::new(rows, widths)
        .header(Row::new(vec!["run", "model", "route", "protocol", "key", "age", "waiting"]).style(header()))
        .row_highlight_style(selected())
        .block(panel("Runs"));
    let mut ts = TableState::default().with_selected((!app.runs().is_empty()).then_some(app.run_sel));
    f.render_stateful_widget(table, runs_area, &mut ts);
    let join = |v: &Value| -> String {
        v.as_object()
            .map(|m| m.iter().map(|(k, c)| format!("{k} {c}")).collect::<Vec<_>>().join(", "))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "none".to_string())
    };
    let errors = join(&s["stats"]["errors"]);
    let errors_style = if errors == "none" { good() } else { bad() };
    let side_text = vec![
        Line::from(vec![Span::styled("errors: ", dim()), Span::styled(errors, errors_style)]),
        Line::from(vec![Span::styled("run ends: ", dim()), Span::raw(join(&s["stats"]["run_ends"]))]),
        Line::from(vec![
            Span::styled("runs by model: ", dim()),
            Span::raw(
                s["stats"]["runs_by_model"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| format!("{} {}", m["name"].as_str().unwrap_or(""), n(&m["runs"])))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        ]),
    ];
    f.render_widget(Paragraph::new(side_text).wrap(Wrap { trim: true }).block(panel("Counts")), side);
}

fn count_cells(name: &str, c: &Value) -> Row<'static> {
    Row::new(vec![
        Cell::from(name.to_string()),
        Cell::from(n(&c["requests"]).to_string()),
        Cell::from(n(&c["runs"]).to_string()),
        Cell::from(Span::styled(n(&c["errors"]).to_string(), if n(&c["errors"]) > 0 { bad() } else { dim() })),
        Cell::from(n(&c["input"]).to_string()),
        Cell::from(n(&c["output"]).to_string()),
        Cell::from(Span::styled(n(&c["cache_read"]).to_string(), dim())),
        Cell::from(format!("{}s", n(&c["millis"]) / 1000)),
    ])
}

fn draw_usage(f: &mut Frame, app: &App, area: Rect) {
    let (title, key) = GROUPS[app.group.min(GROUPS.len() - 1)];
    let from = if app.usage_live { "live" } else { "from the usage file" };
    let mut rows = vec![count_cells("total", &app.usage["total"]).style(bold())];
    for row in app.usage[key].as_array().into_iter().flatten() {
        rows.push(count_cells(row["name"].as_str().unwrap_or(""), row));
    }
    let widths = [
        Constraint::Min(16),
        Constraint::Length(9),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(11),
        Constraint::Length(10),
        Constraint::Length(11),
        Constraint::Length(9),
    ];
    let table = Table::new(rows, widths)
        .header(
            Row::new(vec![title, "requests", "runs", "errors", "input", "output", "cached", "time"]).style(header()),
        )
        .block(panel(format!("Usage, the last {} days (UTC), {from}", app.days)));
    f.render_widget(table, area);
}

/// What the running bridge makes of the keys file on the screen: nothing, when it was started
/// without `--keys` (it never picks a keys file up by itself).
fn keys_note(app: &App) -> &'static str {
    if app.online && app.status["keys"]["file"].is_null() {
        " (the running gateway was started without --keys and does not use this file)"
    } else {
        ""
    }
}

fn draw_keys(f: &mut Frame, app: &App, area: Rect, places: &Places) {
    let rows: Vec<Row> = app
        .keys
        .iter()
        .map(|k| {
            let line = key_line(k);
            let style = if line.contains("revoked") || line.contains("expired") { dim() } else { Style::new() };
            Row::new(vec![Cell::from(Span::styled(line, style))])
        })
        .collect();
    let empty = app.keys.is_empty();
    let table = Table::new(rows, [Constraint::Min(10)]).row_highlight_style(selected()).block(panel(format!(
        "Keys in {}{}",
        places.keys_path.display(),
        keys_note(app)
    )));
    if empty {
        let text = format!(
            "No named keys yet in {}{}.\n\nn makes one. The gateway uses the file when started with --keys {}.\n\
             A key without --max-runs may have half of the gateway's runs at once.",
            places.keys_path.display(),
            keys_note(app),
            places.keys_path.display()
        );
        f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(panel("Keys")), area);
        return;
    }
    let mut ts = TableState::default().with_selected(Some(app.key_sel));
    f.render_stateful_widget(table, area, &mut ts);
}

fn draw_control(f: &mut Frame, app: &App, area: Rect) {
    if !app.online {
        return offline(f, area, "Limits are changed in a running gateway.");
    }
    let [tunnel, area] = Layout::vertical([Constraint::Length(4), Constraint::Min(3)]).areas(area);
    let (configured, on, ..) = app.tunnel();
    let how = match (configured, on) {
        (false, _) => "p would switch it, once the gateway is started with --trusted-proxy".to_string(),
        (true, true) => "p switches it off: every request through the trusted proxy is refused (asks y)".to_string(),
        (true, false) => "p switches it on again (asks y)".to_string(),
    };
    let line = app.tunnel_line();
    let lines = vec![Line::from(Span::styled(line.clone(), tunnel_style(&line))), Line::from(Span::styled(how, dim()))];
    f.render_widget(Paragraph::new(lines).block(panel("Tunnel (public access)")), tunnel);
    let rows: Vec<Row> = app
        .live_limits()
        .into_iter()
        .map(|(name, v)| Row::new(vec![Cell::from(Span::styled(name, accent())), Cell::from(Span::styled(v, bold()))]))
        .collect();
    let draining = if app.status["draining"] == true { "draining" } else { "taking new runs" };
    let table = Table::new(rows, [Constraint::Length(26), Constraint::Min(8)])
        .header(Row::new(vec!["limit (live)", "value"]).style(header()))
        .row_highlight_style(selected())
        .block(panel(format!("Control: {draining}; times are in seconds")));
    let mut ts = TableState::default().with_selected(Some(app.limit_sel));
    f.render_stateful_widget(table, area, &mut ts);
}

/// The connection snippets for a bridge at `listen` (`http://host:port/v1`); the key is a
/// placeholder, never a real one.
pub fn snippets(listen: &str) -> String {
    let base = listen.trim_end_matches("/v1");
    format!(
        "OpenAI clients:    base URL {listen}   API key <your key>   model haiku | sonnet | opus\n\
         Anthropic clients: base URL {base}   header x-api-key: <your key>\n\
         Claude Code:       ANTHROPIC_BASE_URL={base} ANTHROPIC_API_KEY=<your key> claude\n\
         curl:              curl -H 'Authorization: Bearer <your key>' {listen}/models"
    )
}

fn draw_health(f: &mut Frame, app: &App, area: Rect) {
    if !app.online {
        return offline(f, area, "The health checks run inside the gateway.");
    }
    let s = &app.status;
    let [checks, snip, conf] =
        Layout::vertical([Constraint::Length(6), Constraint::Length(6), Constraint::Min(4)]).areas(area);
    let h = &app.health;
    let t = &app.selftest;
    let mut lines = vec![
        Line::from(vec![
            Span::styled("CLI ", dim()),
            Span::raw(s["config"]["claude"].as_str().unwrap_or("").to_string()),
        ]),
        Line::from(vec![
            Span::styled("login: ", dim()),
            Span::raw(s["config"]["credential"].as_str().unwrap_or("").to_string()),
        ]),
        Line::from(vec![
            Span::styled("version: ", dim()),
            Span::raw(h["cli_version"].as_str().unwrap_or("(v asks)").to_string()),
        ]),
    ];
    lines.push(if t.is_null() {
        Line::from(Span::styled(
            "self-test: not run (t: text, T: tools, which also checks the tool id round trip)",
            dim(),
        ))
    } else {
        let (word, style) =
            if t["pass"] == true { ("passed", good()) } else { ("FAILED", bad().add_modifier(Modifier::BOLD)) };
        Line::from(vec![
            Span::styled("self-test: ", dim()),
            Span::styled(word, style),
            Span::raw(format!(
                " with {} in {} ms ({})",
                t["model"].as_str().unwrap_or(""),
                n(&t["millis"]),
                t["why"].as_str().unwrap_or("")
            )),
        ])
    });
    f.render_widget(Paragraph::new(lines).block(panel("Health")), checks);
    let listen = s["listen"].as_str().unwrap_or("http://127.0.0.1:8787/v1");
    f.render_widget(Paragraph::new(snippets(listen)).block(panel("Connect")), snip);
    let c = &s["config"];
    let limits =
        s["limits"].as_object().map(|m| m.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join("  "));
    let text = Text::from(vec![
        Line::from(format!(
            "host {}  port {}  allow-public {}  effort {}  models {}",
            c["host"].as_str().unwrap_or(""),
            n(&c["port"]),
            c["allow_public"],
            c["effort"].as_str().unwrap_or("default"),
            s["models"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
        )),
        Line::from(format!(
            "cors {}  trusted proxies {}  state {}",
            c["cors_origins"],
            c["trusted_proxies"],
            s["state_dir"].as_str().unwrap_or("")
        )),
        Line::from(limits.unwrap_or_default()),
    ]);
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }).block(panel("Config")), conf);
}

fn draw_log(f: &mut Frame, app: &App, area: Rect) {
    if !app.online && app.logs.is_empty() {
        return offline(f, area, "The log tail comes from the running gateway.");
    }
    let height = area.height.saturating_sub(2) as usize;
    let end = app.logs.len().saturating_sub(app.log_back);
    let start = end.saturating_sub(height);
    let lines: Vec<Line> = app.logs[start..end].iter().map(|(_, t)| log_line(t)).collect();
    let title =
        if app.log_back == 0 { "Log (following)".to_string() } else { format!("Log ({} lines up)", app.log_back) };
    f.render_widget(Paragraph::new(lines).block(panel(title)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online() -> App {
        let mut app = App::default();
        app.apply(Reply::Admin(
            Tag::Status,
            Ok(json!({"version": "0", "draining": false, "runs": [
                {"id": "aaaa1111", "model": "haiku", "route": "chat", "protocol": "openai", "key": "phone", "age_secs": 3},
                {"id": "bbbb2222", "model": "sonnet", "route": "messages", "protocol": "anthropic", "key": "cc", "age_secs": 9, "parked_secs": 2}],
                "live_limits": ["max-runs", "run-timeout"], "limits": {"max-runs": 2, "run-timeout": 1800}})),
        ));
        app
    }

    #[test]
    fn polls_do_not_pile_up_and_follow_the_bridge() {
        let mut app = App::default();
        let jobs = app.poll(true);
        assert!(jobs.contains(&Job::Admin(Tag::Status, json!({"cmd": "status"}))));
        assert!(jobs.contains(&Job::UsageFile(14)), "offline: usage from the file");
        assert!(jobs.contains(&Job::ListKeys));
        assert!(app.poll(true).is_empty() || !app.poll(true).iter().any(|j| matches!(j, Job::Admin(Tag::Status, _))));
        app.apply(Reply::Admin(Tag::Status, Err("down".into())));
        assert!(!app.online);
        let mut app = online();
        assert!(app.online);
        let jobs = app.poll(true);
        assert!(jobs.iter().any(|j| matches!(j, Job::Admin(Tag::Logs, _))));
        assert!(jobs.iter().any(|j| matches!(j, Job::Admin(Tag::Usage, _))));
    }

    #[test]
    fn run_controls_ask_first() {
        let mut app = online();
        app.on_key(Key::Down);
        assert_eq!(app.run_sel, 1);
        assert!(app.on_key(Key::Char('c')).is_empty());
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Cancel(ref id)) if id == "bbbb2222"));
        let jobs = app.on_key(Key::Char('y'));
        assert_eq!(jobs, vec![Job::Admin(Tag::Action, json!({"cmd": "cancel", "run": "bbbb2222"}))]);
        app.on_key(Key::Char('E'));
        assert!(app.on_key(Key::Char('n')).is_empty(), "anything but y leaves it");
        assert!(matches!(app.mode, Mode::Normal));
        app.on_key(Key::Char('d'));
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Drain(true))));
        assert_eq!(app.on_key(Key::Char('y')), vec![Job::Admin(Tag::Action, json!({"cmd": "drain", "on": true}))]);
        app.apply(Reply::Admin(Tag::Action, Ok(json!({"ok": true, "evicted": 1}))));
        assert_eq!(app.message, "1 waiting runs ended");
    }

    #[test]
    fn tabs_limits_and_keys() {
        let mut app = online();
        app.hold = Duration::ZERO;
        app.on_key(Key::Char('4'));
        assert_eq!(app.tab, 3);
        app.on_key(Key::Down);
        app.on_key(Key::Enter);
        assert!(matches!(app.mode, Mode::Input(Input::Limit(ref n), _) if n == "run-timeout"));
        for c in "600".chars() {
            app.on_key(Key::Char(c));
        }
        app.on_key(Key::Backspace);
        app.on_key(Key::Char('0'));
        // Enter does not change the limit: it asks, and only y does it.
        assert!(app.on_key(Key::Enter).is_empty());
        assert!(matches!(app.mode, Mode::Confirm(Confirm::SetLimit(ref n, ref v)) if n == "run-timeout" && v == "600"));
        assert!(app.on_key(Key::Enter).is_empty(), "anything but y leaves it");
        assert!(matches!(app.mode, Mode::Normal));
        app.on_key(Key::Enter);
        for c in "600".chars() {
            app.on_key(Key::Char(c));
        }
        app.on_key(Key::Enter);
        let jobs = app.on_key(Key::Char('y'));
        assert_eq!(jobs, vec![Job::Admin(Tag::Action, json!({"cmd": "set", "name": "run-timeout", "value": "600"}))]);
        app.on_key(Key::BackTab);
        assert_eq!(app.tab, 2);
        app.on_key(Key::Char('n'));
        for c in "phone --max-runs 1".chars() {
            app.on_key(Key::Char(c));
        }
        // Enter does not make the key either.
        assert!(app.on_key(Key::Enter).is_empty());
        assert!(matches!(app.mode, Mode::Confirm(Confirm::NewKey(ref l)) if l == "phone --max-runs 1"));
        assert_eq!(app.on_key(Key::Char('y')), vec![Job::NewKey("phone --max-runs 1".into())]);
        app.apply(Reply::Made(Ok((Secret::new("kweb_x".into()), "phone".into()))));
        assert!(matches!(app.mode, Mode::Shown(..)));
        // Only enter or esc closes the key; nothing else does, ctrl-c included.
        for key in [Key::Char('x'), Key::Char('q'), Key::Char('y'), Key::Tab, Key::Up, Key::Backspace, Key::Quit] {
            assert!(app.on_key(key).is_empty());
            assert!(matches!(app.mode, Mode::Shown(..)), "{key:?} must not close the key");
        }
        assert!(!app.quit);
        app.on_key(Key::Enter);
        assert!(matches!(app.mode, Mode::Normal), "the key is dropped once the popup closes");
        app.on_key(Key::Quit);
        assert!(app.quit);
    }

    #[test]
    fn a_new_key_is_not_lost_to_a_key_already_on_its_way() {
        let mut app = online();
        // The popup appears while the operator is still typing: for its first moment nothing
        // closes it, not even enter or esc.
        app.apply(Reply::Made(Ok((Secret::new("kweb_first".into()), "one".into()))));
        for key in [Key::Enter, Key::Esc, Key::Char('x'), Key::Quit] {
            app.on_key(key);
            assert!(matches!(app.mode, Mode::Shown(ref s, _) if s.expose() == "kweb_first"), "{key:?}");
        }
        assert!(!app.quit);
        // A second key made meanwhile waits its turn instead of replacing the first.
        app.apply(Reply::Made(Ok((Secret::new("kweb_second".into()), "two".into()))));
        assert!(matches!(app.mode, Mode::Shown(ref s, _) if s.expose() == "kweb_first"));
        assert_eq!(app.more_keys.len(), 1);
        // Once the moment has passed, enter closes the first and the second is shown, held anew.
        app.shown_at = Some(Instant::now() - app.hold - Duration::from_millis(10));
        app.on_key(Key::Enter);
        assert!(matches!(app.mode, Mode::Shown(ref s, ref l) if s.expose() == "kweb_second" && l == "two"));
        app.on_key(Key::Enter);
        assert!(matches!(app.mode, Mode::Shown(..)), "the second is held for its own first moment");
        app.shown_at = Some(Instant::now() - app.hold - Duration::from_millis(10));
        app.on_key(Key::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.more_keys.is_empty());
        // It appears over whatever the screen was doing, a question included.
        app.on_key(Key::Char('d'));
        assert!(matches!(app.mode, Mode::Confirm(_)));
        app.apply(Reply::Made(Ok((Secret::new("kweb_third".into()), "three".into()))));
        assert!(app.on_key(Key::Char('y')).is_empty(), "the y went to the key popup, not to the question");
        assert!(matches!(app.mode, Mode::Shown(..)));
    }

    #[test]
    fn the_key_is_drawn_whole_or_not_at_all() {
        use ratatui::backend::TestBackend;
        let key = format!("kweb_0123abcd_{}", "f".repeat(64));
        let places = Places { state_dir: "s".into(), keys_path: "k.json".into() };
        let screen = |width: u16| {
            let mut app = online();
            app.tab = 2;
            app.apply(Reply::Made(Ok((Secret::new(key.clone()), "phone".into()))));
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| draw(f, &app, &places)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let rows: Vec<String> = (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>())
                .collect();
            rows
        };
        // Wide enough: the whole key on one row, with nothing but spaces beside it.
        for width in [78u16, 80, 100, 200] {
            let rows = screen(width);
            let row = rows.iter().find(|r| r.contains("kweb_")).expect("the key's row");
            assert_eq!(row.trim(), key, "at {width} columns");
        }
        // Too narrow: no part of the key at all, and the width it needs.
        for width in [20u16, 60, 77] {
            let rows = screen(width);
            assert!(!rows.iter().any(|r| r.contains("kweb_") || r.contains("ffff")), "at {width} columns");
            assert!(rows.iter().any(|r| r.contains("78 columns")) || width < 50, "at {width} columns: {rows:?}");
        }
    }

    #[test]
    fn self_tests_ask_first_and_a_restart_starts_the_log_anew() {
        let mut app = online();
        app.on_key(Key::Char('5'));
        assert!(app.on_key(Key::Char('T')).is_empty(), "a real model call is asked for first");
        assert!(matches!(app.mode, Mode::Confirm(Confirm::SelfTest("tools"))));
        assert!(app.on_key(Key::Char('n')).is_empty());
        app.on_key(Key::Char('t'));
        assert_eq!(
            app.on_key(Key::Char('y')),
            vec![Job::Admin(Tag::SelfTest, json!({"cmd": "selftest", "kind": "text"}))]
        );
        // The log of one bridge ...
        let status = |pid: u64| Reply::Admin(Tag::Status, Ok(json!({"pid": pid, "runs": []})));
        app.apply(status(100));
        app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[1, "a"], [2, "b"], [900, "c"]]}))));
        app.apply(status(100));
        assert_eq!(app.logs.len(), 3);
        // ... and a late answer never puts old lines after new ones.
        app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[2, "b"], [901, "d"]]}))));
        assert_eq!(app.logs.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 2, 900, 901]);
        // The bridge was restarted: its lines count from 1 again, and they are asked for from
        // the start and shown.
        app.apply(status(200));
        assert!(app.logs.is_empty());
        let jobs = app.poll(false);
        assert!(jobs.contains(&Job::Admin(Tag::Logs, json!({"cmd": "logs", "after": 0}))), "{jobs:?}");
        app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[1, "new gateway"], [2, "second"]]}))));
        assert_eq!(app.logs.last().unwrap().1, "second");
    }

    #[test]
    fn the_worker_makes_and_revokes_keys_on_the_file() {
        let dir = std::env::temp_dir().join(format!("gateway-tui-{}", crate::secret::random_hex(6).unwrap()));
        let places = Places { state_dir: dir.join("state"), keys_path: dir.join("keys.json") };
        let Reply::Made(Ok((secret, label))) = work(&places, Job::NewKey("phone --routes messages".into())) else {
            panic!("no key made");
        };
        assert_eq!(label, "phone");
        assert!(secret.expose().starts_with("kweb_"));
        assert!(matches!(work(&places, Job::NewKey("two words".into())), Reply::Made(Err(_))));
        assert!(matches!(work(&places, Job::NewKey("x --routes admin".into())), Reply::Made(Err(_))));
        let Reply::Keys(Ok(keys)) = work(&places, Job::ListKeys) else { panic!("no list") };
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].routes, Some(vec!["messages".to_string()]));
        let Reply::Note(note) = work(&places, Job::Revoke(keys[0].id.clone())) else { panic!("no note") };
        assert!(note.starts_with("revoked phone"));
        let Reply::UsageFile(u) = work(&places, Job::UsageFile(7)) else { panic!("no usage") };
        assert_eq!(u["total"]["requests"], 0);
        assert!(matches!(work(&places, Job::Admin(Tag::Status, json!({"cmd": "status"}))), Reply::Admin(_, Err(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn with_tunnel(configured: bool, on: bool, runs: u64) -> App {
        let mut app = online();
        app.status["public"] = json!({"on": on, "configured": configured, "runs": runs, "refused": 3,
            "trusted_proxies": if configured { json!(["172.21.0.2"]) } else { json!([]) }});
        app
    }

    #[test]
    fn the_tunnel_switch_asks_first_and_asks_about_the_runs() {
        let off = |cancel: bool| {
            vec![Job::Admin(Tag::Action, json!({"cmd": "set_public", "on": false, "cancel_public": cancel}))]
        };
        // On, no public runs: p asks, y switches off, anything else leaves it.
        let mut app = with_tunnel(true, true, 0);
        assert_eq!(app.tunnel_line(), "Tunnel: ON (public requests allowed)   public runs now 0");
        assert!(app.on_key(Key::Char('p')).is_empty(), "p alone switches nothing");
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Public(false))));
        assert!(app.on_key(Key::Enter).is_empty());
        assert!(matches!(app.mode, Mode::Normal));
        app.on_key(Key::Char('p'));
        assert_eq!(app.on_key(Key::Char('y')), off(false));
        // The answer is shown at once.
        app.apply(Reply::Admin(
            Tag::Action,
            Ok(json!({"ok": true, "cancelled": 0,
            "public": {"on": false, "configured": true, "runs": 0, "refused": 0, "trusted_proxies": ["172.21.0.2"]}})),
        ));
        assert!(app.tunnel_line().starts_with("Tunnel: OFF (public requests refused: 0 since the switch)"));
        assert!(app.message.starts_with("tunnel OFF"));
        // Off: p asks, y switches on. It works from the Control tab too.
        app.on_key(Key::Char('4'));
        app.on_key(Key::Char('p'));
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Public(true))));
        assert_eq!(app.on_key(Key::Char('y')), vec![Job::Admin(Tag::Action, json!({"cmd": "set_public", "on": true}))]);
        // Public runs are going: after the y, what becomes of them is asked, with three answers.
        for (answer, jobs, mode_stays) in [
            (Key::Char('y'), off(true), false),
            (Key::Char('n'), off(false), false),
            (Key::Esc, vec![], false),
            (Key::Enter, vec![], true),
            (Key::Char('x'), vec![], true),
        ] {
            let mut app = with_tunnel(true, true, 2);
            app.on_key(Key::Char('p'));
            assert!(app.on_key(Key::Char('y')).is_empty(), "the first y only leads to the second question");
            assert!(matches!(app.mode, Mode::Confirm(Confirm::CancelPublic(2))));
            assert_eq!(app.on_key(answer), jobs, "{answer:?}");
            assert_eq!(matches!(app.mode, Mode::Confirm(Confirm::CancelPublic(2))), mode_stays, "{answer:?}");
        }
        // Not on the other tabs, and not without a bridge.
        let mut app = with_tunnel(true, true, 0);
        app.on_key(Key::Char('2'));
        app.on_key(Key::Char('p'));
        assert!(matches!(app.mode, Mode::Normal));
        let mut app = App::default();
        app.on_key(Key::Char('p'));
        assert!(matches!(app.mode, Mode::Normal) && app.message.contains("no gateway answers"));
    }

    #[test]
    fn without_a_trusted_proxy_the_tunnel_switch_says_so() {
        use ratatui::backend::TestBackend;
        for on in [true, false] {
            let mut app = with_tunnel(false, on, 0);
            assert!(app.tunnel_line().contains("no trusted proxy configured, nothing is public"));
            assert!(app.tunnel_line().contains("no effect"));
            assert!(app.on_key(Key::Char('p')).is_empty());
            assert!(matches!(app.mode, Mode::Normal), "there is nothing to confirm");
            assert!(app.message.contains("no trusted proxy configured, nothing is public"));
        }
        // What the screen shows, on both tabs and in both states.
        let places = Places { state_dir: "s".into(), keys_path: "k.json".into() };
        let screen = |app: &App| {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(140, 30)).unwrap();
            terminal.draw(|f| draw(f, app, &places)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        for tab in [0, 3] {
            let mut app = with_tunnel(false, true, 0);
            app.tab = tab;
            assert!(screen(&app).contains("no trusted proxy configured, nothing is public"), "tab {tab}");
            let mut app = with_tunnel(true, true, 1);
            app.tab = tab;
            assert!(screen(&app).contains("Tunnel: ON (public requests allowed)   public runs now 1"), "tab {tab}");
            let mut app = with_tunnel(true, false, 0);
            app.tab = tab;
            assert!(screen(&app).contains("Tunnel: OFF (public requests refused: 3 since the switch)"), "tab {tab}");
        }
        // The questions are drawn, small terminals included.
        for (width, height) in [(140, 30), (40, 10), (8, 3)] {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = with_tunnel(true, true, 2);
            for mode in [
                Mode::Confirm(Confirm::Public(false)),
                Mode::Confirm(Confirm::Public(true)),
                Mode::Confirm(Confirm::CancelPublic(2)),
            ] {
                app.mode = mode;
                terminal.draw(|f| draw(f, &app, &places)).unwrap();
            }
        }
    }

    #[test]
    fn snippets_hold_no_key() {
        let s = snippets("http://10.0.0.2:8787/v1");
        assert!(s.contains("ANTHROPIC_BASE_URL=http://10.0.0.2:8787 "));
        assert!(s.contains("base URL http://10.0.0.2:8787/v1"));
        assert!(s.contains("<your key>"));
    }

    #[test]
    fn draws_every_tab_in_a_small_terminal() {
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
        let places = Places { state_dir: "s".into(), keys_path: "k.json".into() };
        for app in [App::default(), online()] {
            let mut app = app;
            for tab in 0..TABS.len() {
                app.tab = tab;
                terminal.draw(|f| draw(f, &app, &places)).unwrap();
            }
            app.mode = Mode::Help;
            terminal.draw(|f| draw(f, &app, &places)).unwrap();
            // Every popup, in terminals down to almost nothing.
            for (width, height) in [(60, 20), (30, 8), (10, 4), (3, 2), (1, 1)] {
                let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                for mode in [
                    Mode::Help,
                    Mode::Shown(Secret::new("kweb_x".repeat(13)), "phone".into()),
                    Mode::Confirm(Confirm::NewKey("phone --max-runs 1 --routes chat,messages".into())),
                    Mode::Confirm(Confirm::SetLimit("max-runs".into(), "3".into())),
                    Mode::Confirm(Confirm::SelfTest("text")),
                    Mode::Input(Input::KeyLabel, "x".repeat(200)),
                    Mode::Input(Input::Limit("run-timeout".into()), String::new()),
                ] {
                    app.mode = mode;
                    for tab in 0..TABS.len() {
                        app.tab = tab;
                        terminal.draw(|f| draw(f, &app, &places)).unwrap();
                    }
                }
            }
        }
    }
}
