//! The Settings page: the operator's config file (`conf`) in the toolkit's settings form, drawn
//! inline as a page with its groups in cards (`settings::Form::inline`).
//!
//! The values are edited in the form and written by Save. The API token is write-only: with a
//! token saved the page says so and offers Replace, and never shows it; a token typed is used by
//! the tests at once and written by Save. The three tests ask the gateway for its status (through
//! ssh for a server), Cloudflare for the gateway's rules, and Cloudflare Access for the
//! applications of the hostname, each with the values as they are on the page, saved or not.

use std::collections::BTreeMap;
use std::sync::Arc;

use mdshared_ui::settings::{Form, Row, Value};
use model_gateway::panel::{Conn, Error, ErrorKind, Status};

use crate::app::{sentence, App};
use crate::conf::{self, Conf, Values};
use crate::ui::Level;
use crate::work::{Reply, Test};

pub const SERVER: u32 = 1;
pub const KEY_FILE: u32 = 2;
pub const BROWSE: u32 = 3;
pub const COMMAND: u32 = 4;
pub const INFERENCE_URL: u32 = 5;
pub const ACCOUNT: u32 = 10;
pub const ZONE: u32 = 11;
pub const HOST: u32 = 12;
pub const TOKEN: u32 = 13;
pub const TOKEN_REPLACE: u32 = 14;
pub const TOKEN_KEEP: u32 = 15;
pub const SAVE: u32 = 20;
pub const REVERT: u32 = 21;
pub const TEST_SSH: u32 = 30;
pub const TEST_CF: u32 = 31;
pub const TEST_ACCESS: u32 = 32;
pub const FILE: u32 = 40;
pub const PROBLEM: u32 = 41;
pub const VERSION: u32 = 42;
pub const UPDATES_AT_START: u32 = 43;
pub const CHECK_UPDATES: u32 = 44;

const GATEWAY: &str = "Gateway";
const CLOUDFLARE: &str = "Cloudflare";
const SAVING: &str = "Save";
const TESTS: &str = "Test the connection";
const ABOUT: &str = "About";

/// Where a test is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestState {
    NotRun,
    Running,
    Passed(String),
    Failed(String),
}

pub struct SettingsPage {
    pub form: Form,
    /// The token field is shown although a token is saved.
    pub replacing: bool,
    pub tests: [TestState; 3],
    /// The last Save's outcome.
    pub note: Option<(String, Level)>,
    inference_urls: BTreeMap<String, String>,
    inference_server: String,
}

/// The column of the inline form, at most.
const COLUMN_W: f32 = 760.0;

impl SettingsPage {
    pub fn new(conf: &Conf) -> SettingsPage {
        let mut page = SettingsPage {
            form: Form::new("Settings", Vec::new()).inline(COLUMN_W),
            replacing: false,
            tests: [TestState::NotRun, TestState::NotRun, TestState::NotRun],
            note: None,
            inference_urls: BTreeMap::new(),
            inference_server: String::new(),
        };
        page.load(conf);
        page
    }

    /// The form filled from the file as read.
    pub fn load(&mut self, conf: &Conf) {
        self.replacing = false;
        self.inference_urls = read_inference_urls(conf).unwrap_or_default();
        self.inference_server = conf.values.server.trim().to_string();
        self.form.set_rows(rows(&conf.values, conf, false));
        self.show_saved_inference_url();
        self.decorate(conf);
    }

    fn text(&self, id: u32) -> String {
        match self.form.value(id) {
            Some(Value::Text(t)) => t,
            _ => String::new(),
        }
    }

    /// The values as they are on the page.
    pub fn values(&self) -> Values {
        Values {
            server: self.text(SERVER),
            key_file: self.text(KEY_FILE),
            remote_command: self.text(COMMAND),
            account: self.text(ACCOUNT),
            zone: self.text(ZONE),
            host: self.text(HOST),
        }
    }

    pub fn inference_url(&self) -> String {
        self.text(INFERENCE_URL).trim().to_string()
    }

    fn show_saved_inference_url(&mut self) {
        let url = self.inference_urls.get(&self.inference_server).cloned().unwrap_or_default();
        self.form.set_value(INFERENCE_URL, Value::Text(url));
    }

    fn sync_inference_server(&mut self) {
        let server = self.values().server.trim().to_string();
        if self.inference_server != server {
            self.inference_server = server;
            self.show_saved_inference_url();
        }
    }

    fn inference_dirty(&self) -> bool {
        let saved = self.inference_urls.get(&self.inference_server).map(String::as_str).unwrap_or("");
        self.inference_url() != saved
    }

    /// The token typed and not saved, if any.
    pub fn typed_token(&self) -> Option<String> {
        let t = self.text(TOKEN);
        let t = t.trim();
        (!t.is_empty()).then(|| t.to_string())
    }

    /// The page differs from the file.
    pub fn dirty(&self, conf: &Conf) -> bool {
        self.values().trimmed() != conf.values.trimmed() || self.typed_token().is_some() || self.inference_dirty()
    }

    /// The rows again (the token rows change with `replacing`), the typed values kept.
    fn rebuild(&mut self, conf: &Conf) {
        let values = self.values();
        let token = self.text(TOKEN);
        let url = self.inference_url();
        self.form.set_rows(rows(&values, conf, self.replacing));
        self.form.set_value(INFERENCE_URL, Value::Text(url));
        if !token.is_empty() {
            self.form.set_value(TOKEN, Value::Text(token));
        }
        self.decorate(conf);
    }

    /// The lines under the groups and the actions, from the state now.
    pub fn decorate(&mut self, conf: &Conf) {
        let dirty = self.dirty(conf);
        let f = &mut self.form;
        f.describe_group(GATEWAY, "Where the gateway runs. Leave the server empty for a gateway on this computer.");
        f.describe_group(
            CLOUDFLARE,
            "For blocking and allowing addresses and for Cloudflare Access. Leave all empty when not used.",
        );
        f.describe_group(SAVING, format!("Written to {}, which the command line reads too.", conf.path.display()));
        f.describe_group(TESTS, "Each test uses the values above, saved or not. Nothing is changed anywhere.");
        f.show_as_child(BROWSE);
        f.show_as_value(FILE);
        f.show_as_value(VERSION);
        f.show_as_note(PROBLEM);
        let token_note = match &conf.token_file {
            Some(file) if file.is_file() => {
                format!("A token is saved in {}. It is never shown; Replace to give another.", file.display())
            }
            Some(file) => format!("The file {} that the settings name is not there.", file.display()),
            None => String::new(),
        };
        f.describe_action(TOKEN_REPLACE, token_note);
        f.describe_action(TOKEN_KEEP, "The saved token stays unless a new one is typed above and saved.");
        f.describe_action(BROWSE, "Pick the private key file instead of typing its path.");
        let save_note = match (&self.note, dirty) {
            (_, true) => "There are changes that are not saved.".to_string(),
            (Some((note, _)), false) => note.clone(),
            (None, false) if conf.exists => "Nothing changed since the file was read.".into(),
            (None, false) => "There is no settings file yet: Save makes it.".into(),
        };
        f.describe_action(SAVE, save_note);
        f.describe_action(REVERT, "Puts back the values of the saved file.");
        f.describe_action(CHECK_UPDATES, "Asks GitHub for the newest release. Nothing is installed until you choose Update.");
        for (i, id) in [TEST_SSH, TEST_CF, TEST_ACCESS].into_iter().enumerate() {
            let (text, running) = match &self.tests[i] {
                TestState::NotRun => ("Not tested yet.".to_string(), false),
                TestState::Running => (String::new(), true),
                TestState::Passed(t) => (format!("OK: {t}"), false),
                TestState::Failed(t) => (format!("Failed: {t}"), false),
            };
            f.describe_action(id, text);
            f.set_disabled(id, running.then(|| "Testing ...".to_string()));
        }
    }

    /// A test came back: what it found, in words.
    pub fn tested(&mut self, test: Test, result: Result<Reply, Error>) {
        let i = test as usize;
        self.tests[i] = match (test, result) {
            (Test::Ssh, Ok(Reply::Status(s))) => ssh_test_result(&s),
            (Test::Cloudflare, Ok(Reply::Firewall(f))) => {
                let list = |state: &str, n: usize, none: &str, some: &str| match state {
                    "edited" => "a rule changed by hand".to_string(),
                    _ if n == 0 => none.to_string(),
                    _ => format!("{n} {some}"),
                };
                TestState::Passed(format!(
                    "read zone {} for {}: {}, {}; {} other custom rules.",
                    f.zone,
                    f.host,
                    list(f.block.state, f.block.addresses.len(), "nothing blocked", "blocked"),
                    list(f.allow.state, f.allow.addresses.len(), "no allow list", "on the allow list"),
                    f.other_rules
                ))
            }
            (Test::Access, Ok(Reply::Access(a))) => {
                let mut t = format!(
                    "read Access for {}: {} application(s) cover it, {} reusable policies to choose from.",
                    a.host,
                    a.apps.len(),
                    a.policies.len()
                );
                if let Some(note) = &a.note {
                    t += &format!(" {}", sentence(note));
                }
                TestState::Passed(t)
            }
            (_, Err(e)) if e.kind == ErrorKind::NotSetUp => TestState::Failed(sentence(&e.message)),
            (_, Err(e)) => TestState::Failed(sentence(&e.message)),
            (_, Ok(_)) => TestState::Failed("an answer of the wrong kind.".into()),
        };
    }

    /// The form changed a value: only the Save line changes with it.
    pub fn edited(&mut self, conf: &Conf) {
        self.sync_inference_server();
        self.decorate(conf);
    }
}

pub(crate) fn ssh_test_result(s: &Status) -> TestState {
    match (s.conn, &s.gateway) {
        (Conn::Up, Some(g)) => {
            let mut t = format!(
                "the gateway answers: version {}, listening on {}, {} of {} runs in use.",
                g.version, g.listen, g.slots.in_use, g.slots.max
            );
            if let Some(note) = &g.version_note {
                t += &format!(" Note: {note}.");
            }
            TestState::Passed(t)
        }
        (Conn::Up, None) => TestState::Passed("the gateway answers.".into()),
        (Conn::NotRunning, _) => {
            TestState::Failed(sentence(s.problem.as_deref().unwrap_or("No gateway is running there")))
        }
        (Conn::Unreachable, _) => {
            TestState::Failed(format!("ssh does not get there. {}", sentence(s.problem.as_deref().unwrap_or(""))))
        }
        (Conn::Refused, _) => TestState::Failed(format!(
            "something answered but refused the panel. {}",
            sentence(s.problem.as_deref().unwrap_or(""))
        )),
    }
}

const INFERENCE_FILE: &str = "desktop-inference.json";

fn read_inference_urls(conf: &Conf) -> Result<BTreeMap<String, String>, String> {
    match std::fs::read(conf.dir().join(INFERENCE_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "The saved inference URLs are invalid.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("Could not read the saved inference URLs: {e}")),
    }
}

fn save_inference_url(conf: &Conf, server: &str, url: &str) -> Result<(), String> {
    let mut urls = read_inference_urls(conf)?;
    if url.is_empty() {
        urls.remove(server);
    } else {
        urls.insert(server.to_string(), url.to_string());
    }
    let bytes = serde_json::to_vec_pretty(&urls).map_err(|e| e.to_string())?;
    model_gateway::keys::write_private(&conf.dir().join(INFERENCE_FILE), &bytes)
        .map_err(|e| format!("Could not save the inference URL: {e}"))
}

/// The rows of the form for these values.
fn rows(v: &Values, conf: &Conf, replacing: bool) -> Vec<Row> {
    let mut rows = vec![
        Row::header(GATEWAY),
        Row::text(SERVER, "Server", v.server.clone())
            .placeholder("user@host")
            .help("The gateway's machine, reached through ssh"),
        Row::text(KEY_FILE, "SSH key file", v.key_file.clone())
            .placeholder("C:\\Users\\you\\.ssh\\id_ed25519")
            .help("The private key ssh signs in with"),
        Row::action(BROWSE, "Choose the key file", "Browse..."),
        Row::text(COMMAND, "Remote command", v.remote_command.clone())
            .placeholder("model-gateway")
            .help("The program on the server, when it is not model-gateway on the PATH"),
        Row::text(INFERENCE_URL, "LAN inference URL", "")
            .placeholder("http://192.168.1.3:18090/v1")
            .help("Optional. Defaults to the server and gateway port, or port 18090 before connection"),
        Row::header(CLOUDFLARE),
        Row::text(ACCOUNT, "Account id", v.account.clone())
            .placeholder("32 hex digits")
            .help("For Cloudflare Access; may stay empty"),
        Row::text(ZONE, "Zone id", v.zone.clone())
            .placeholder("32 hex digits")
            .help("The zone's Overview page shows it"),
        Row::text(HOST, "Public hostname", v.host.clone())
            .placeholder("gateway.example.org")
            .help("The gateway's hostname at Cloudflare"),
    ];
    if conf.token_saved() && !replacing {
        rows.push(Row::action(TOKEN_REPLACE, "API token", "Replace"));
    } else {
        rows.push(
            Row::text(TOKEN, "API token", "")
                .placeholder("paste the token")
                .help("Written to a file only your account can read; never shown again")
                .secret(),
        );
        if conf.token_saved() {
            rows.push(Row::action(TOKEN_KEEP, "Keep the saved token", "Keep"));
        }
    }
    rows.extend([
        Row::header(SAVING),
        Row::action(SAVE, "Save the settings", "Save"),
        Row::action(REVERT, "Undo the changes", "Undo"),
        Row::header(TESTS),
        Row::action(TEST_SSH, "Gateway status (through ssh for a server)", "Test SSH"),
        Row::action(TEST_CF, "Cloudflare rules (block and allow lists)", "Test"),
        Row::action(TEST_ACCESS, "Cloudflare Access", "Test"),
        Row::header(ABOUT),
        Row::text(FILE, "Settings file", conf.path.display().to_string()),
        Row::text(VERSION, "Version", env!("CARGO_PKG_VERSION")),
        Row::toggle(UPDATES_AT_START, "Check for updates at start", crate::update::at_start(&conf.dir())),
        Row::action(CHECK_UPDATES, "Updates", "Check now"),
    ]);
    if let Some(problem) = &conf.problem {
        rows.push(Row::text(PROBLEM, format!("The command line refuses this file: {problem}"), ""));
    }
    rows
}

impl App {
    /// An action row of the Settings page was pressed (the window handles Browse, which opens
    /// a file dialog).
    pub fn settings_action(&mut self, id: u32) {
        match id {
            TOKEN_REPLACE => {
                self.settings.replacing = true;
                self.settings.rebuild(&self.conf);
                self.settings.form.focus_row(TOKEN);
            }
            TOKEN_KEEP => {
                self.settings.replacing = false;
                self.settings.form.set_value(TOKEN, Value::Text(String::new()));
                self.settings.rebuild(&self.conf);
            }
            SAVE => self.save_settings(),
            REVERT => {
                match Conf::load(&self.conf.path) {
                    Ok(c) => self.conf = c,
                    Err(e) => self.toast(sentence(&e), Level::Bad),
                }
                self.settings.note = None;
                self.settings.load(&self.conf);
            }
            TEST_SSH => self.test(Test::Ssh),
            TEST_CF => self.test(Test::Cloudflare),
            TEST_ACCESS => self.test(Test::Access),
            CHECK_UPDATES => self.check_for_updates(),
            _ => {}
        }
    }

    fn save_settings(&mut self) {
        self.settings.sync_inference_server();
        let url = self.settings.inference_url();
        if !url.is_empty() {
            if let Err(message) = crate::setup::Endpoint::parse(&url) {
                self.toast(message, Level::Bad);
                self.settings.form.focus_row(INFERENCE_URL);
                return;
            }
        }
        let save_url = self.settings.inference_dirty();
        let values = self.settings.values();
        let token = self.settings.typed_token();
        match self.conf.save(&values, token.as_deref()) {
            Ok((conf, note)) => {
                self.conf = conf;
                let inference =
                    if save_url { save_inference_url(&self.conf, values.server.trim(), &url) } else { Ok(()) };
                self.settings.load(&self.conf);
                match inference {
                    Ok(()) => {
                        self.settings.note = Some((note, Level::Good));
                        self.toast("Settings saved.", Level::Good);
                    }
                    Err(error) => {
                        self.settings.form.set_value(INFERENCE_URL, Value::Text(url));
                        self.settings.note = Some((error.clone(), Level::Bad));
                        self.toast(format!("Operator settings saved. {error}"), Level::Bad);
                    }
                }
                self.settings.decorate(&self.conf);
                self.connect();
            }
            Err(e) => {
                let e = sentence(&e);
                self.settings.note = Some((format!("Not saved: {e}"), Level::Bad));
                self.settings.decorate(&self.conf);
                self.toast(format!("Not saved: {e}"), Level::Bad);
            }
        }
    }

    pub(crate) fn settings_gateway(&self) -> Result<model_gateway::panel::Gateway, String> {
        let values = self.settings.values();
        let typed = self.settings.typed_token();
        conf::check(&values.trimmed())?;
        let token_file = self.conf.token_file_for(&values, false);
        let text = self.conf.render(&values, token_file.as_deref());
        conf::gateway_from_text(&text, &self.conf.dir(), typed.as_deref())
    }

    /// Starts a test with the page's values.
    fn test(&mut self, test: Test) {
        let i = test as usize;
        match self.settings_gateway() {
            Ok(gw) => {
                self.settings.tests[i] = TestState::Running;
                self.send_test(test, Arc::new(gw));
            }
            Err(e) => {
                self.settings.tests[i] = TestState::Failed(format!("the settings are not complete: {}", sentence(&e)))
            }
        }
        self.settings.decorate(&self.conf);
    }

    /// A key file was chosen in the dialog.
    pub fn key_file_chosen(&mut self, path: std::path::PathBuf) {
        self.settings.form.set_value(KEY_FILE, Value::Text(path.display().to_string()));
        self.settings.decorate(&self.conf);
    }
}
