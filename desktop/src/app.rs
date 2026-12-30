//! The app's state and what it does, apart from any window: the pages and their data, the
//! dialogs, the jobs it asks for and what it makes of their answers. The window (`window`) turns
//! the host's events into calls here and runs the jobs on threads; the screenshots
//! (`examples/shots.rs`) drive the same state without a window.
//!
//! Every action is something on the screen (a button, a switch, a check box, a menu of the
//! sidebar). The window also routes shortcuts and keyboard input.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mdshared_ui::chrome::WinButton;
use mdshared_ui::controls::field::FramedField;
use mdshared_ui::gfx::Rect;
use mdshared_ui::palette::{Entry, Palette as CommandPalette};
use mdshared_ui::textfield::FieldInput;
use mdshared_ui::theme::Palette;
use model_gateway::panel::{
    AccessView, Conn, Error, ErrorKind, Firewall, Gateway, KeyEdit, KeyList, LimitsView, List, Location, MadeKey,
    NewKey, Recent, Running, Status, Usage,
};

use crate::conf::{self, Conf};
use crate::settings::SettingsPage;
use crate::setup::{Check, CommandId, Request, SetupPage, TextId};
use crate::ui::Level;
use crate::work::{Done, Job, Origin, Reply, Test};

/// How often the status (and the open page's live data) is read again.
pub const TICK: Duration = Duration::from_secs(3);
/// How long Cloudflare's lists are trusted on the Access page before they are read again.
const FIREWALL_AGE: Duration = Duration::from_secs(60);
/// How long a toast that is no error stays.
const TOAST_FOR: Duration = Duration::from_secs(7);
/// The most log lines kept.
const LOG_MAX: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Overview,
    Activity,
    Log,
    Keys,
    Usage,
    Limits,
    Access,
    Models,
    Agents,
    Configuration,
    Workers,
    Bridge,
    Setup,
    Settings,
    Home,
    Diagnostics,
}

impl Page {
    pub const ALL: [Page; 16] = [
        Self::Overview,
        Self::Activity,
        Self::Log,
        Self::Keys,
        Self::Usage,
        Self::Limits,
        Self::Access,
        Self::Models,
        Self::Agents,
        Self::Configuration,
        Self::Workers,
        Self::Bridge,
        Self::Setup,
        Self::Settings,
        Self::Home,
        Self::Diagnostics,
    ];

    pub const GROUPS: [(&str, &[Page]); 5] = [
        ("Workspace", &[Self::Home, Self::Activity]),
        ("Delegation", &[Self::Workers, Self::Bridge]),
        ("OpenCode", &[Self::Models, Self::Agents, Self::Configuration]),
        (
            "Gateway",
            &[
                Self::Overview,
                Self::Limits,
                Self::Keys,
                Self::Usage,
                Self::Diagnostics,
                Self::Access,
                Self::Log,
                Self::Setup,
            ],
        ),
        ("Application", &[Self::Settings]),
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::Home => "Connections",
            Page::Overview => "Server status",
            Page::Activity => "Activity",
            Page::Keys => "API keys",
            Page::Usage => "Usage",
            Page::Diagnostics => "Diagnostics",
            Page::Access => "Access",
            Page::Limits => "Mode & limits",
            Page::Log => "Log",
            Page::Models => "Models & providers",
            Page::Agents => "Agents",
            Page::Configuration => "Advanced settings",
            Page::Workers => "Workers",
            Page::Bridge => "Bridge setup",
            Page::Setup => "Set up the gateway",
            Page::Settings => "Settings",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// The text fields of the pages and dialogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldId {
    Studio(u16),
    RunsFilter,
    LogFilter,
    BlockAddress,
    AllowAddress,
    KeyLabel,
    KeyExpires,
    KeyMaxRuns,
    KeyModels,
    RotateDays,
    /// The field of a number limit, by its place in `model_gateway::limits::SPECS`.
    Limit(u8),
}

/// Everything on the screen that does something when pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Studio(crate::studio::Action),
    StudioArea(u16),
    StudioScrollbar,
    Nav(Page),
    Find,
    ActivitySource(usize),
    SetupCheck(Check),
    SetupText(TextId),
    SetupRun(CommandId),
    SetupStop(CommandId),
    SetupToggleOutput(CommandId),
    SetupOutputScroll(CommandId),
    SetupUnavailable(CommandId),
    CopySetup(usize),
    Caption(WinButton),
    /// The title row: drags the window, double-click maximizes.
    Title,
    Field(FieldId),
    Scrollbar,
    RailScrollbar,
    Refresh,
    Drain(bool),
    EndAll,
    GoRuns,
    GoSettings,
    CancelRun(String),
    EndRun(String),
    NewKey,
    ChooseModels,
    ModelChoice(crate::key_models::Choice),
    RotateKey(String),
    RevokeKey(String),
    PruneKeys,
    UsageDays(usize),
    Discovery(&'static str, String, String),
    UsageGroup(usize),
    Public(bool),
    CancelPublic,
    Block(String),
    Allow(String),
    Unblock(String),
    Disallow(String),
    BlockTyped,
    AllowTyped,
    ReplaceRule,
    ReadCloudflare,
    Policy {
        app: String,
        id: String,
    },
    PolicyUp {
        app: String,
        id: String,
    },
    PolicyDown {
        app: String,
        id: String,
    },
    SaveAccess(String),
    UndoAccess(String),
    LogFollow,
    Route(usize),
    /// Edit a key's own limits (its id).
    EditKey(String),
    /// The edit dialog's expiry: keep, never, in days.
    Expiry(usize),
    KeyMode(usize),
    GoLimits,
    /// Apply the value on the Limits page to this limit.
    LimitApply(String),
    /// A switch or a choice of the Limits page set to this value (not applied yet).
    LimitPick(String, String),
    /// Save each change to the gateway's config file too, or not.
    LimitsSaveEach,
    /// Save the live limits to the config file now.
    LimitsSaveAll,
    DialogYes,
    DialogNo,
    CopySecret,
    RevealSecret,
    Toast(usize),
    /// The update bar: download and start the setup, or close the bar.
    UpdateGo,
    UpdateDismiss,
}

/// What is open over the page.
#[derive(Debug, Clone)]
pub enum Dialog {
    Local,
    /// The core's question for a change, its warnings and the token of its plan; Yes sends the
    /// job again with the token.
    Confirm {
        job: Job,
        plan: Option<String>,
        title: String,
        text: String,
        warnings: Vec<String>,
        yes: String,
    },
    SetupConfirm(Box<Request>),
    /// A new key's label and limits; with `edit`, the limits of the key with that id and label.
    NewKey {
        mode: usize,
        original_mode: model_gateway::keys::KeyMode,
        picker: Option<crate::key_models::Picker>,
        edit: Option<(String, String)>,
        routes: [bool; 4],
        expiry: usize,
        error: Option<String>,
        busy: bool,
    },
    /// A key just made: shown once.
    Secret {
        made: MadeKey,
        copied: Option<bool>,
        revealed: bool,
    },
}

pub const ROUTES: [&str; 4] = ["chat", "responses", "completions", "messages"];

/// The usage periods offered, in days, and their words.
pub const DAYS: [(u64, &str); 6] =
    [(1, "Today"), (7, "7 days"), (14, "14 days"), (30, "30 days"), (90, "90 days"), (400, "400 days")];
pub const GROUPS: [&str; 5] = ["By key", "By model", "By route", "By day", "By hour"];

/// Data read from the gateway or Cloudflare: the last answer, the last error, and whether a read
/// is on its way.
#[derive(Debug, Clone)]
pub struct Loaded<T> {
    pub data: Option<T>,
    pub error: Option<Error>,
    pub loading: bool,
    pub at: Option<Instant>,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self {
        Loaded { data: None, error: None, loading: false, at: None }
    }
}

impl<T> Loaded<T> {
    fn set(&mut self, result: Result<T, Error>, now: Instant) {
        self.loading = false;
        self.at = Some(now);
        match result {
            Ok(v) => {
                self.data = Some(v);
                self.error = None;
            }
            Err(e) => {
                self.data = None;
                self.error = Some(e);
            }
        }
    }
}

/// A toast at the foot of the window.
#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub level: Level,
    /// When it goes by itself; an error stays until it is closed.
    pub until: Option<Instant>,
}

/// A job to run, with the gateway it goes to and the settings' generation it belongs to.
pub struct Outgoing {
    pub gen: u64,
    pub origin: Origin,
    pub job: Job,
    pub gateway: Arc<Gateway>,
}

/// A text field and its input model.
pub struct Field {
    pub field: FramedField,
    pub input: FieldInput,
}

pub struct App {
    pub pal: Palette,
    pub page: Page,
    pub find: Option<CommandPalette>,
    pub activity_source: usize,
    pub conf: Conf,
    /// The gateway of the saved settings; none when they cannot make one (`conf_error` says why).
    pub gateway: Option<Arc<Gateway>>,
    pub conf_error: Option<String>,
    pub location: Option<Location>,
    /// Counts the changes of the gateway: answers of an older one are dropped.
    pub gen: u64,
    pub status: Option<Status>,
    pub status_loading: bool,
    pub keys: Loaded<KeyList>,
    pub usage: Loaded<Usage>,
    pub recent: Loaded<Recent>,
    pub firewall: Loaded<Firewall>,
    pub access: Loaded<AccessView>,
    pub limits: Loaded<LimitsView>,
    /// Save each change of a limit to the config file too; none: yes when the gateway has one.
    pub limits_save: Option<bool>,
    /// The values picked on the Limits page and not applied (switches and choices), by name.
    pub limit_picks: BTreeMap<String, String>,
    /// The values the number fields were last filled with, by name.
    limit_shown: BTreeMap<String, String>,
    pub log: Vec<String>,
    pub log_after: u64,
    pub log_error: Option<String>,
    pub follow: bool,
    /// The policies chosen on the Access page and not saved, by application id.
    pub chosen: BTreeMap<String, Vec<String>>,
    pub usage_days: usize,
    pub usage_group: usize,
    pub cancel_public: bool,
    pub dialog: Option<Dialog>,
    pub(crate) queued_dialogs: VecDeque<Dialog>,
    pub(crate) confirm_yes_focused: bool,
    confirm_opened: Option<Instant>,
    pub toasts: Vec<Toast>,
    /// Changes on their way: their buttons wait.
    pub busy: Vec<Job>,
    in_flight: Vec<(Origin, Job)>,
    outbox: Vec<Outgoing>,
    pub settings: SettingsPage,
    pub setup: SetupPage,
    pub update: crate::update::State,
    pub studio: crate::studio::Studio,
    // ---- the screen ----
    pub hits: Vec<(Rect, Act)>,
    pub hover: Option<Act>,
    pub pressed: Option<Act>,
    /// Each page's scroll, and the height of its content and of its view at the last frame.
    pub scroll: [f32; Page::ALL.len()],
    pub rail_scroll: f32,
    pub rail_view: Rect,
    pub(crate) reveal_rail_page: bool,
    pub content_h: f32,
    pub view: Rect,
    /// Where the Settings form was drawn.
    pub settings_rect: Rect,
    pub scroll_drag: Option<(f32, f32)>,
    pub fields: HashMap<FieldId, Field>,
    pub field_rects: HashMap<FieldId, Rect>,
    pub focus: Option<FieldId>,
    /// The log page follows new lines: scroll to the end at the next frame.
    pub log_to_end: bool,
    pub now: Instant,
}

fn field(placeholder: &str) -> Field {
    Field { field: FramedField::new().with_placeholder(placeholder).with_undo(), input: FieldInput::new() }
}

impl App {
    /// The app on the settings file `path` (read now), in the palette `pal`.
    pub fn new(path: std::path::PathBuf, pal: Palette, now: Instant) -> App {
        let (conf, read_error) = match Conf::load(&path) {
            Ok(c) => (c, None),
            Err(e) => (Conf::empty(path.clone()), Some(e)),
        };
        let mut fields = HashMap::new();
        fields.insert(
            FieldId::RunsFilter,
            Field {
                field: FramedField::new()
                    .with_icon(mdshared_ui::glyph::SEARCH)
                    .with_placeholder("Filter: id, key, model, route, tunnel")
                    .with_undo(),
                input: FieldInput::new(),
            },
        );
        fields.insert(
            FieldId::LogFilter,
            Field {
                field: FramedField::new()
                    .with_icon(mdshared_ui::glyph::SEARCH)
                    .with_placeholder("Show only lines with ...")
                    .with_undo(),
                input: FieldInput::new(),
            },
        );
        fields.insert(FieldId::BlockAddress, field("203.0.113.9 or 203.0.113.0/24"));
        fields.insert(FieldId::AllowAddress, field("203.0.113.9 or 203.0.113.0/24"));
        fields.insert(FieldId::KeyLabel, field("phone"));
        fields.insert(FieldId::KeyExpires, field("never"));
        fields.insert(FieldId::KeyMaxRuns, field("the gateway's default"));
        fields.insert(FieldId::KeyModels, field("All models"));
        fields.insert(FieldId::RotateDays, field("keep the expiry it has"));
        let settings = SettingsPage::new(&conf);
        let mut app = App {
            pal,
            page: Page::Overview,
            find: None,
            activity_source: 0,
            conf,
            gateway: None,
            conf_error: None,
            location: None,
            gen: 0,
            status: None,
            status_loading: false,
            keys: Loaded::default(),
            usage: Loaded::default(),
            recent: Loaded::default(),
            firewall: Loaded::default(),
            access: Loaded::default(),
            limits: Loaded::default(),
            limits_save: None,
            limit_picks: BTreeMap::new(),
            limit_shown: BTreeMap::new(),
            log: Vec::new(),
            log_after: 0,
            log_error: None,
            follow: true,
            chosen: BTreeMap::new(),
            usage_days: 2,
            usage_group: 0,
            cancel_public: false,
            dialog: None,
            queued_dialogs: VecDeque::new(),
            confirm_yes_focused: false,
            confirm_opened: None,
            toasts: Vec::new(),
            busy: Vec::new(),
            in_flight: Vec::new(),
            outbox: Vec::new(),
            settings,
            setup: SetupPage::default(),
            update: crate::update::State::default(),
            studio: crate::studio::Studio::default(),
            hits: Vec::new(),
            hover: None,
            pressed: None,
            scroll: [0.0; Page::ALL.len()],
            rail_scroll: 0.0,
            rail_view: Rect::default(),
            reveal_rail_page: true,
            content_h: 0.0,
            view: Rect::default(),
            settings_rect: Rect::default(),
            scroll_drag: None,
            fields,
            field_rects: HashMap::new(),
            focus: None,
            log_to_end: true,
            now,
        };
        app.connect();
        if let Some(e) = read_error {
            app.conf_error = Some(e);
        }
        app
    }

    /// Makes the gateway of the saved settings again and starts reading it.
    pub fn connect(&mut self) {
        self.gen += 1;
        self.status = None;
        self.status_loading = false;
        self.keys = Loaded::default();
        self.usage = Loaded::default();
        self.recent = Loaded::default();
        self.firewall = Loaded::default();
        self.access = Loaded::default();
        self.limits = Loaded::default();
        self.limit_picks.clear();
        self.log.clear();
        self.log_after = 0;
        self.log_error = None;
        self.chosen.clear();
        self.in_flight.retain(|(o, _)| *o != Origin::Main);
        match conf::gateway_of(&self.conf) {
            Ok(gw) => {
                self.location = Some(gw.location());
                self.gateway = Some(gw);
                self.conf_error = None;
            }
            Err(e) => {
                self.gateway = None;
                self.location = None;
                self.conf_error = Some(e);
            }
        }
        self.tick();
        self.load_page();
    }

    /// The jobs asked for since the last call, to be run.
    pub fn take_jobs(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.outbox)
    }

    /// Asks for a job to the saved settings' gateway. A read already on its way is not asked
    /// for twice.
    pub fn send(&mut self, job: Job) {
        let Some(gw) = self.gateway.clone() else {
            if !job.is_read() {
                self.toast(
                    format!(
                        "Nothing was done: {}",
                        self.conf_error.clone().unwrap_or_else(|| "the settings are not complete".into())
                    ),
                    Level::Bad,
                );
            }
            return;
        };
        if job.is_read() && self.in_flight.iter().any(|(o, j)| *o == Origin::Main && j == &job) {
            return;
        }
        if !job.is_read() {
            self.busy.push(job.clone());
        }
        self.in_flight.push((Origin::Main, job.clone()));
        self.outbox.push(Outgoing { gen: self.gen, origin: Origin::Main, job, gateway: gw });
    }

    /// Asks for a test of the Settings page's values.
    pub fn send_test(&mut self, test: Test, gateway: Arc<Gateway>) {
        self.in_flight.push((Origin::Test(test), test.job()));
        self.outbox.push(Outgoing { gen: self.gen, origin: Origin::Test(test), job: test.job(), gateway });
    }

    pub(crate) fn send_setup(&mut self, check: Check, job: Job, gateway: Arc<Gateway>) {
        let origin = Origin::Setup { check, revision: self.setup.revision };
        self.outbox.push(Outgoing { gen: self.gen, origin, job, gateway });
    }

    pub fn is_busy(&self, job: &Job) -> bool {
        let job = job.unplanned();
        self.busy.iter().any(|j| j.unplanned() == job)
    }

    /// A change on its way of this kind (any arguments): its buttons wait.
    pub fn busy_any(&self, f: impl Fn(&Job) -> bool) -> bool {
        self.busy.iter().any(f)
    }

    pub fn toast(&mut self, text: impl Into<String>, level: Level) {
        let until = (level != Level::Bad).then(|| self.now + TOAST_FOR);
        self.toasts.push(Toast { text: text.into(), level, until });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
    }

    /// The gateway as it reports itself, when it answers.
    pub fn running(&self) -> Option<&Running> {
        self.status.as_ref().and_then(|s| s.gateway.as_ref())
    }

    /// Takes away the toasts whose time is up.
    pub fn tick_toasts(&mut self) {
        let now = self.now;
        self.toasts.retain(|t| t.until.is_none_or(|u| u > now));
    }

    /// Every few seconds: the status, and the live data of the open page.
    pub fn tick(&mut self) {
        let now = self.now;
        self.tick_toasts();
        self.local_tick();
        if self.gateway.is_none() {
            return;
        }
        self.status_loading = true;
        self.send(Job::Status);
        match self.page {
            Page::Log => self.send(Job::Log(self.log_after)),
            Page::Access => {
                self.send(Job::Recent);
                if self.firewall.at.is_none_or(|at| now.duration_since(at) > FIREWALL_AGE) {
                    self.firewall.loading = true;
                    self.send(Job::Firewall);
                }
            }
            _ => {}
        }
    }

    /// When the next toast goes, for the window's wake-up.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.toasts.iter().filter_map(|t| t.until).min()
    }

    /// What a page needs read when it opens.
    fn load_page(&mut self) {
        self.load_studio_page();
        match self.page {
            Page::Keys => {
                self.keys.loading = true;
                self.send(Job::Keys);
            }
            Page::Usage => {
                self.usage.loading = true;
                self.send(Job::Usage(DAYS[self.usage_days].0));
            }
            Page::Log => self.send(Job::Log(self.log_after)),
            Page::Limits => {
                self.limits.loading = true;
                self.send(Job::Limits);
            }
            Page::Access => {
                self.send(Job::Recent);
                self.firewall.loading = true;
                self.send(Job::Firewall);
                self.access.loading = true;
                self.send(Job::Access);
            }
            _ => {}
        }
    }

    pub fn show(&mut self, page: Page) {
        if self.page != page {
            if self.defer_configuration_navigation(page) {
                return;
            }
            self.local_nav();
            self.page = page;
            self.reveal_rail_page = true;
            self.focus = None;
            if page == Page::Log {
                self.log_to_end = self.follow;
            }
        }
        self.load_page();
    }

    pub fn open_find(&mut self) {
        if self.dialog.is_some() || self.find.is_some() {
            return;
        }
        let mut find = CommandPalette::new();
        find.set_placeholder("Find a page, model, worker, key or action");
        find.set_footer(Some("↑ ↓  Navigate".into()));
        let mut entries: Vec<_> = Page::GROUPS
            .iter()
            .flat_map(|(group, pages)| {
                pages.iter().map(|&page| {
                    Entry::new(page.index() as u32, page.label()).hint(*group).icon(crate::paint::page_icon(page))
                })
            })
            .collect();
        entries.extend(self.local_find_entries());
        find.set_entries(entries);
        find.open("");
        self.hover = None;
        self.pressed = None;
        self.scroll_drag = None;
        self.find = Some(find);
    }

    pub fn field_text(&self, id: FieldId) -> String {
        self.fields.get(&id).map(|f| f.field.text().trim().to_string()).unwrap_or_default()
    }

    pub fn set_field_text(&mut self, id: FieldId, text: &str) {
        if let Some(f) = self.fields.get_mut(&id) {
            f.field.field_mut().set_text(text);
            f.field.clear_error();
        }
    }

    fn change_list(&mut self, list: List, address: String, add: bool) {
        if address.is_empty() {
            self.toast("Type an address first.", Level::Bad);
            return;
        }
        self.send(Job::ChangeList { list, address, add, overwrite: false, plan: None });
    }

    /// Something on the screen was pressed (the window has handled the title row and the caption
    /// buttons, which need it).
    pub fn activate(&mut self, act: Act) {
        match act {
            Act::Studio(action) => self.studio_action(action),
            Act::Nav(page) => self.show(page),
            Act::Find => self.open_find(),
            Act::SetupCheck(check) => self.check_setup(check),
            Act::SetupRun(id) => self.choose_setup_run(id),
            Act::SetupStop(id) => self.stop_setup_run(id),
            Act::SetupToggleOutput(id) => self.toggle_setup_output(id),
            Act::CopySetup(index) => self.copy_setup_text(index),
            Act::ActivitySource(source) => {
                if self.activity_source != source {
                    self.activity_source = source;
                    self.scroll[Page::Activity.index()] = 0.0;
                    self.focus = None;
                }
            }
            Act::GoRuns => {
                self.activate(Act::ActivitySource(0));
                self.show(Page::Activity);
            }
            Act::GoSettings => self.show(Page::Settings),
            Act::Refresh => {
                self.send(Job::Status);
                self.load_page();
            }
            Act::Drain(on) => self.send(Job::Drain { on, plan: None }),
            Act::EndAll => self.send(Job::EndWaiting { id: None, plan: None }),
            Act::CancelRun(id) => self.send(Job::CancelRun { id, plan: None }),
            Act::EndRun(id) => self.send(Job::EndWaiting { id: Some(id), plan: None }),
            Act::NewKey => {
                for id in [FieldId::KeyLabel, FieldId::KeyExpires, FieldId::KeyMaxRuns, FieldId::KeyModels] {
                    self.set_field_text(id, "");
                }
                self.dialog = Some(Dialog::NewKey {
                    mode: 0,
                    original_mode: Default::default(),
                    picker: None,
                    edit: None,
                    routes: [false; 4],
                    expiry: 0,
                    error: None,
                    busy: false,
                });
                self.focus = Some(FieldId::KeyLabel);
            }
            Act::EditKey(id) => {
                let Some(k) = self.keys.data.as_ref().and_then(|l| l.keys.iter().find(|k| k.id == id)).cloned() else {
                    return;
                };
                self.set_field_text(FieldId::KeyMaxRuns, &k.max_runs.map(|n| n.to_string()).unwrap_or_default());
                self.set_field_text(FieldId::KeyModels, &k.models.as_ref().map(|m| m.join(",")).unwrap_or_default());
                self.set_field_text(FieldId::KeyExpires, "");
                let routes = ROUTES.map(|r| k.routes.as_ref().is_some_and(|rs| rs.iter().any(|x| x == r)));
                self.dialog = Some(Dialog::NewKey {
                    original_mode: k.claude_mode,
                    mode: match k.claude_mode {
                        model_gateway::keys::KeyMode::Inherit => 0,
                        model_gateway::keys::KeyMode::Cli => 1,
                        model_gateway::keys::KeyMode::Json => 2,
                    },
                    picker: None,
                    edit: Some((k.id.clone(), k.label.clone())),
                    routes,
                    expiry: 0,
                    error: None,
                    busy: false,
                });
                self.focus = Some(FieldId::KeyMaxRuns);
            }
            Act::ChooseModels => {
                let choices = crate::key_models::Picker::new(self.running(), &self.field_text(FieldId::KeyModels));
                if let Some(Dialog::NewKey { picker, busy: false, .. }) = &mut self.dialog {
                    self.focus = None;
                    *picker = Some(choices);
                }
            }
            Act::ModelChoice(choice) => {
                if let Some(Dialog::NewKey { picker: Some(picker), .. }) = &mut self.dialog {
                    picker.choose(choice);
                }
            }
            Act::KeyMode(i) => {
                if let Some(Dialog::NewKey { mode, busy: false, .. }) = &mut self.dialog {
                    *mode = i;
                }
            }
            Act::Expiry(i) => {
                if let Some(Dialog::NewKey { expiry, .. }) = &mut self.dialog {
                    *expiry = i.min(2);
                }
            }
            Act::GoLimits => self.show(Page::Limits),
            Act::LimitApply(name) => self.apply_limit(name),
            Act::LimitPick(name, value) => {
                self.limit_picks.insert(name, value);
            }
            Act::LimitsSaveEach => self.limits_save = Some(!self.saving_limits()),
            Act::LimitsSaveAll => self.send(Job::SaveLimits { plan: None }),
            Act::RotateKey(name) => self.send(Job::RotateKey { name, days: None, plan: None }),
            Act::RevokeKey(name) => self.send(Job::RevokeKey { name, plan: None }),
            Act::PruneKeys => self.send(Job::PruneKeys { plan: None }),
            Act::Discovery(action, provider, model) => {
                self.send(Job::Discovery { action, provider, model, plan: None })
            }
            Act::UsageDays(i) => {
                self.usage_days = i.min(DAYS.len() - 1);
                self.usage.loading = true;
                self.send(Job::Usage(DAYS[self.usage_days].0));
            }
            Act::UsageGroup(i) => self.usage_group = i.min(GROUPS.len() - 1),
            Act::Public(on) => self.send(Job::SetPublic { on, cancel: !on && self.cancel_public, plan: None }),
            Act::CancelPublic => self.cancel_public = !self.cancel_public,
            Act::Block(a) => self.change_list(List::Block, a, true),
            Act::Allow(a) => self.change_list(List::Allow, a, true),
            Act::Unblock(a) => self.change_list(List::Block, a, false),
            Act::Disallow(a) => self.change_list(List::Allow, a, false),
            Act::BlockTyped => {
                let a = self.field_text(FieldId::BlockAddress);
                self.change_list(List::Block, a, true);
            }
            Act::AllowTyped => {
                let a = self.field_text(FieldId::AllowAddress);
                self.change_list(List::Allow, a, true);
            }
            Act::ReplaceRule => {
                let address = self.field_text(FieldId::BlockAddress);
                if address.is_empty() {
                    self.toast("Type the address to block in the Block field first.", Level::Bad);
                } else {
                    self.send(Job::ChangeList { list: List::Block, address, add: true, overwrite: true, plan: None });
                }
            }
            Act::ReadCloudflare => {
                self.firewall.loading = true;
                self.send(Job::Firewall);
                self.access.loading = true;
                self.send(Job::Access);
            }
            Act::Policy { app, id } => {
                let ids = self.chosen_for(&app);
                let mut ids: Vec<String> = ids.into_iter().filter(|x| *x != id).collect();
                if !self.chosen_for(&app).contains(&id) {
                    ids.push(id);
                }
                self.chosen.insert(app, ids);
            }
            Act::PolicyUp { app, id } => self.move_policy(app, id, -1),
            Act::PolicyDown { app, id } => self.move_policy(app, id, 1),
            Act::SaveAccess(app) => {
                let policies = self.chosen_for(&app);
                if policies.is_empty() {
                    self.toast("Choose at least one policy: an application without one lets nobody in.", Level::Bad);
                } else {
                    self.send(Job::SetAccess { app, policies, plan: None });
                }
            }
            Act::UndoAccess(app) => {
                self.chosen.remove(&app);
            }
            Act::LogFollow => {
                self.follow = !self.follow;
                self.log_to_end = self.follow;
            }
            Act::Route(i) => {
                if let Some(Dialog::NewKey { routes, .. }) = &mut self.dialog {
                    if let Some(r) = routes.get_mut(i) {
                        *r = !*r;
                    }
                }
            }
            Act::DialogYes => self.dialog_yes(),
            Act::DialogNo => self.close_dialog(),
            Act::RevealSecret => {
                if let Some(Dialog::Secret { revealed, .. }) = &mut self.dialog {
                    *revealed = !*revealed;
                }
            }
            Act::CopySecret => {
                self.copy_one_time_key(mdshared_ui::platform::set_clipboard_text);
            }
            Act::Toast(i) => {
                if i < self.toasts.len() {
                    self.toasts.remove(i);
                }
            }
            Act::UpdateGo => self.begin_update(),
            Act::UpdateDismiss => self.update.updates.dismiss(),
            Act::Caption(_)
            | Act::StudioArea(_)
            | Act::StudioScrollbar
            | Act::Title
            | Act::Field(_)
            | Act::Scrollbar
            | Act::RailScrollbar
            | Act::SetupText(_)
            | Act::SetupOutputScroll(_)
            | Act::SetupUnavailable(_) => {}
        }
    }

    fn copy_one_time_key(&mut self, copy: impl FnOnce(&str) -> bool) {
        if let Some(Dialog::Secret { made, copied, .. }) = &mut self.dialog {
            let success = copy(&made.key);
            if success || *copied != Some(true) {
                *copied = Some(success);
            }
        }
    }

    /// The policies chosen for an Access application: the unsaved choice, else what it has.
    pub fn chosen_for(&self, app: &str) -> Vec<String> {
        if let Some(ids) = self.chosen.get(app) {
            return ids.clone();
        }
        self.access
            .data
            .as_ref()
            .and_then(|a| a.apps.iter().find(|x| x.id == app))
            .map(|a| a.policies.iter().map(|p| p.id.clone()).collect())
            .unwrap_or_default()
    }

    fn move_policy(&mut self, app: String, id: String, by: isize) {
        let mut ids = self.chosen_for(&app);
        let Some(at) = ids.iter().position(|x| *x == id) else { return };
        let to = at as isize + by;
        if to < 0 || to as usize >= ids.len() {
            return;
        }
        ids.swap(at, to as usize);
        self.chosen.insert(app, ids);
    }

    pub(crate) fn show_dialog(&mut self, dialog: Dialog) {
        if matches!(self.dialog, Some(Dialog::Secret { .. }))
            || (self.dialog.is_some() && matches!(dialog, Dialog::Secret { .. } | Dialog::SetupConfirm(_)))
        {
            self.queued_dialogs.push_back(dialog);
            return;
        }
        self.find = None;
        self.pressed = None;
        self.confirm_yes_focused = false;
        self.confirm_opened = matches!(dialog, Dialog::Confirm { .. } | Dialog::SetupConfirm(_)).then_some(self.now);
        self.setup.confirm_scroll = 0.0;
        self.dialog = Some(dialog);
    }

    pub(crate) fn show_secret(&mut self, made: MadeKey) {
        self.show_dialog(Dialog::Secret { made, copied: None, revealed: false });
    }

    pub(crate) fn clear_dialog_clipboard(&self) {
        if let Some(Dialog::Secret { made, copied: Some(true), .. }) = &self.dialog {
            crate::setup::clear_if_matches(&made.key);
        }
    }

    pub(crate) fn confirmation_open(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Confirm { .. } | Dialog::SetupConfirm(_)))
    }

    pub(crate) fn can_confirm_pointer(&self, clicks: u32) -> bool {
        !self.confirmation_open()
            || (clicks == 1
                && self
                    .confirm_opened
                    .is_some_and(|opened| self.now.saturating_duration_since(opened) >= Duration::from_millis(350)))
    }

    pub(crate) fn confirmation_answer(&self) -> Act {
        if self.confirm_yes_focused {
            Act::DialogYes
        } else {
            Act::DialogNo
        }
    }

    pub fn close_dialog(&mut self) {
        if let Some(Dialog::NewKey { picker, .. }) = &mut self.dialog {
            if picker.take().is_some() {
                return;
            }
        }
        if matches!(self.dialog, Some(Dialog::Local)) {
            self.studio_action(crate::studio::Action::Back);
            return;
        }
        // A new key goes with its dialog: nothing keeps it after.
        self.clear_dialog_clipboard();
        self.dialog = None;
        if matches!(
            self.focus,
            Some(
                FieldId::KeyLabel
                    | FieldId::KeyExpires
                    | FieldId::KeyMaxRuns
                    | FieldId::KeyModels
                    | FieldId::RotateDays
            )
        ) {
            self.focus = None;
        }
        if let Some(dialog) = self.queued_dialogs.pop_front() {
            self.show_dialog(dialog);
        }
    }

    fn dialog_yes(&mut self) {
        match self.dialog.clone() {
            Some(Dialog::NewKey { picker: Some(picker), .. }) => {
                if let Some(value) = picker.value() {
                    self.set_field_text(FieldId::KeyModels, &value);
                    self.close_dialog();
                }
            }
            Some(Dialog::Local) => self.studio_action(crate::studio::Action::Submit),
            Some(Dialog::SetupConfirm(request)) => {
                self.close_dialog();
                self.start_setup_run(*request);
            }
            Some(Dialog::Confirm { job, plan, .. }) => {
                let job = match job {
                    // A new expiry typed in the dialog is a different plan: it is asked again,
                    // with the expiry in the question.
                    Job::RotateKey { name, days: None, .. } => {
                        let text = self.field_text(FieldId::RotateDays);
                        let days = if text.is_empty() {
                            None
                        } else {
                            match text.parse::<u64>() {
                                Ok(d) if (1..=3650).contains(&d) => Some(d),
                                _ => {
                                    if let Some(f) = self.fields.get_mut(&FieldId::RotateDays) {
                                        f.field.set_error("1 to 3650 days, or empty to keep the expiry");
                                    }
                                    return;
                                }
                            }
                        };
                        match days {
                            Some(days) => Job::RotateKey { name, days: Some(days), plan: None },
                            None => Job::RotateKey { name, days: None, plan },
                        }
                    }
                    job => job.confirmed(plan),
                };
                self.close_dialog();
                self.send(job);
            }
            Some(Dialog::NewKey { edit: Some((id, _)), routes, expiry, .. }) => match self.key_edit(id, routes, expiry)
            {
                Ok(edit) => {
                    if let Some(Dialog::NewKey { busy, error, .. }) = &mut self.dialog {
                        *busy = true;
                        *error = None;
                    }
                    self.send(Job::UpdateKey { edit, plan: None });
                }
                Err(e) => {
                    if let Some(Dialog::NewKey { error, .. }) = &mut self.dialog {
                        *error = Some(e);
                    }
                }
            },
            Some(Dialog::NewKey { routes, .. }) => match self.new_key(routes) {
                Ok(new) => {
                    if let Some(Dialog::NewKey { busy, error, .. }) = &mut self.dialog {
                        *busy = true;
                        *error = None;
                    }
                    self.send(Job::CreateKey(new));
                }
                Err(e) => {
                    if let Some(Dialog::NewKey { error, .. }) = &mut self.dialog {
                        *error = Some(e);
                    }
                }
            },
            Some(Dialog::Secret { .. }) | None => self.close_dialog(),
        }
    }

    /// Leave an unchanged mode out of edits, including edits sent to older gateways.
    fn selected_key_mode(&self) -> Option<model_gateway::keys::KeyMode> {
        use model_gateway::keys::KeyMode;
        let Dialog::NewKey { mode, original_mode, .. } = self.dialog.as_ref()? else {
            return None;
        };
        let selected = [KeyMode::Inherit, KeyMode::Cli, KeyMode::Json].get(*mode)?;
        (selected != original_mode).then_some(*selected)
    }

    /// The new key the dialog's fields describe, or what is wrong with them.
    fn new_key(&self, routes: [bool; 4]) -> Result<NewKey, String> {
        let label = self.field_text(FieldId::KeyLabel);
        if label.is_empty() {
            return Err("Give the key a label: who or what it is for.".into());
        }
        let number = |id: FieldId, what: &str, max: u64| -> Result<Option<u64>, String> {
            let t = self.field_text(id);
            if t.is_empty() {
                return Ok(None);
            }
            match t.parse::<u64>() {
                Ok(n) if (1..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("{what} is a number from 1 to {max}, or empty.")),
            }
        };
        let models = self.field_text(FieldId::KeyModels);
        let chosen: Vec<String> = ROUTES.iter().zip(routes).filter(|(_, on)| *on).map(|(r, _)| r.to_string()).collect();
        Ok(NewKey {
            claude_mode: self.selected_key_mode().unwrap_or_default(),
            label,
            expires_days: number(FieldId::KeyExpires, "Expires after", 3650)?,
            max_runs: number(FieldId::KeyMaxRuns, "Runs at once", 1024)?,
            models: (!models.is_empty())
                .then(|| models.split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect()),
            routes: (!chosen.is_empty()).then_some(chosen),
        })
    }

    /// The limits a key's edit dialog describes, or what is wrong with them.
    fn key_edit(&self, id: String, routes: [bool; 4], expiry: usize) -> Result<KeyEdit, String> {
        let number = |fid: FieldId, what: &str, max: u64| -> Result<Option<u64>, String> {
            let t = self.field_text(fid);
            if t.is_empty() {
                return Ok(None);
            }
            match t.parse::<u64>() {
                Ok(n) if (1..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("{what} is a number from 1 to {max}, or empty.")),
            }
        };
        let models = self.field_text(FieldId::KeyModels);
        let chosen: Vec<String> = ROUTES.iter().zip(routes).filter(|(_, on)| *on).map(|(r, _)| r.to_string()).collect();
        let expires_days = if expiry == 2 {
            match number(FieldId::KeyExpires, "Expires in", 3650)? {
                Some(d) => Some(d),
                None => return Err("Give the number of days from now it expires in.".into()),
            }
        } else {
            None
        };
        Ok(KeyEdit {
            claude_mode: self.selected_key_mode(),
            name: id,
            max_runs: number(FieldId::KeyMaxRuns, "Runs at once", 1024)?,
            models: (!models.is_empty())
                .then(|| models.split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect()),
            routes: (!chosen.is_empty()).then_some(chosen),
            expires_days,
            never_expires: expiry == 1,
        })
    }

    /// Whether a change of a limit is saved to the config file too.
    pub fn saving_limits(&self) -> bool {
        let has_file = self.limits.data.as_ref().is_some_and(|v| v.config_file.is_some());
        has_file && self.limits_save.unwrap_or(true)
    }

    /// The value on the Limits page for a limit: the picked one, the field's, or the one it has.
    pub fn limit_value(&self, name: &str) -> Option<String> {
        let view = self.limits.data.as_ref()?;
        let (i, info) = view.limits.iter().enumerate().find(|(_, l)| l.name == name)?;
        Some(match info.kind {
            model_gateway::limits::Kind::Pattern
            | model_gateway::limits::Kind::Number
            | model_gateway::limits::Kind::Seconds => {
                self.field_text(FieldId::Limit(i as u8))
            }
            _ => self.limit_picks.get(name).cloned().unwrap_or_else(|| info.value.clone()),
        })
    }

    fn apply_limit(&mut self, name: String) {
        let Some(value) = self.limit_value(&name) else { return };
        if value.is_empty() {
            self.toast(format!("Type a value for {name} first."), Level::Bad);
            return;
        }
        let save = self.saving_limits();
        self.send(Job::SetLimit { name, value, save, plan: None });
    }

    /// The limits came: the number fields show the values, unless one was being changed.
    fn limits_loaded(&mut self) {
        let Some(view) = self.limits.data.clone() else { return };
        for (i, l) in view.limits.iter().enumerate() {
            let id = FieldId::Limit(i as u8);
            let f = self.fields.entry(id).or_insert_with(|| field(""));
            let shown = self.limit_shown.get(&l.name).cloned();
            let text = f.field.text().trim().to_string();
            if self.focus != Some(id) && (text.is_empty() || shown.as_deref() == Some(text.as_str())) {
                f.field.field_mut().set_text(&l.value);
            }
            self.limit_shown.insert(l.name.clone(), l.value.clone());
            if self.limit_picks.get(&l.name) == Some(&l.value) {
                self.limit_picks.remove(&l.name);
            }
        }
    }

    /// The core asked a question: put it in the dialog, its warnings apart.
    fn ask(&mut self, job: Job, e: Error) {
        let (title, yes) = job.question_words();
        let mut parts = e.message.split(" WARNING: ");
        let text = parts.next().unwrap_or("").to_string();
        let warnings =
            parts.map(str::to_string).chain(e.warnings).map(|w| format!("Warning: {}", sentence(&w))).collect();
        if matches!(job, Job::RotateKey { .. }) {
            self.set_field_text(FieldId::RotateDays, "");
        }
        let job = job.unplanned();
        self.show_dialog(Dialog::Confirm { job, plan: e.plan, title: title.into(), text, warnings, yes: yes.into() });
    }

    /// A job's answer came back.
    pub fn done(&mut self, done: Done) {
        if let Some(i) = self.in_flight.iter().position(|(o, j)| *o == done.origin && *j == done.job) {
            self.in_flight.remove(i);
        }
        if let Some(i) = self.busy.iter().position(|j| *j == done.job) {
            self.busy.remove(i);
        }
        // A test belongs to the values of the page, not to the saved settings: never dropped.
        if let Origin::Test(test) = done.origin {
            self.settings.tested(test, done.result);
            self.settings.decorate(&self.conf);
            return;
        }
        if let Origin::Setup { check, revision } = done.origin {
            if self.setup.complete(revision, check, done.result) {
                self.check_setup(check);
            }
            return;
        }
        if done.gen != self.gen {
            return;
        }
        let now = self.now;
        let Done { job, result, .. } = done;
        let result = match result {
            Err(e) if e.kind == ErrorKind::Confirm => {
                self.ask(job, e);
                return;
            }
            r => r,
        };
        match (job, result) {
            (Job::Status, r) => {
                self.status_loading = false;
                if let Ok(Reply::Status(s)) = r {
                    self.status = Some(*s);
                }
            }
            (Job::Keys, r) => self.keys.set(
                r.and_then(|r| match r {
                    Reply::Keys(k) => Ok(k),
                    _ => Err(odd()),
                }),
                now,
            ),
            (Job::Usage(_), r) => self.usage.set(
                r.and_then(|r| match r {
                    Reply::Usage(u) => Ok(*u),
                    _ => Err(odd()),
                }),
                now,
            ),
            (Job::Recent, r) => self.recent.set(
                r.and_then(|r| match r {
                    Reply::Recent(v) => Ok(v),
                    _ => Err(odd()),
                }),
                now,
            ),
            (Job::Firewall, r) => self.firewall.set(
                r.and_then(|r| match r {
                    Reply::Firewall(f) => Ok(*f),
                    _ => Err(odd()),
                }),
                now,
            ),
            (Job::Limits, r) => {
                self.limits.set(
                    r.and_then(|r| match r {
                        Reply::Limits(v) => Ok(*v),
                        _ => Err(odd()),
                    }),
                    now,
                );
                self.limits_loaded();
            }
            (Job::Access, r) => self.access.set(
                r.and_then(|r| match r {
                    Reply::Access(a) => Ok(a),
                    _ => Err(odd()),
                }),
                now,
            ),
            (Job::Log(after), r) => match r {
                Ok(Reply::Log(lines)) => {
                    self.log_error = None;
                    if lines.lines.first().is_some_and(|l| l.n <= after) {
                        // The gateway started again: its numbers began anew.
                        self.log.clear();
                        self.log_after = 0;
                    }
                    let mut grew = false;
                    for line in lines.lines {
                        if line.n > self.log_after {
                            self.log.push(line.text);
                            self.log_after = line.n;
                            grew = true;
                        }
                    }
                    if self.log.len() > LOG_MAX {
                        self.log.drain(..self.log.len() - LOG_MAX);
                    }
                    if grew && self.follow {
                        self.log_to_end = true;
                    }
                }
                Ok(_) => {}
                Err(e) => self.log_error = Some(e.message),
            },
            (job, Err(e)) => {
                if matches!(job, Job::CreateKey(_) | Job::UpdateKey { plan: None, .. }) {
                    if let Some(Dialog::NewKey { busy, error, .. }) = &mut self.dialog {
                        *busy = false;
                        *error = Some(sentence(&e.message));
                        return;
                    }
                }
                if matches!(job, Job::ChangeList { .. }) {
                    self.firewall.loading = true;
                    self.send(Job::Firewall);
                }
                self.toast(sentence(&e.message), Level::Bad);
            }
            (job, Ok(reply)) => self.changed(job, reply),
        }
    }

    /// A change was made: say so and read again what it changed.
    fn changed(&mut self, job: Job, reply: Reply) {
        match (job, reply) {
            (Job::CancelRun { id, .. }, _) => self.toast(format!("Run {id} was cancelled."), Level::Good),
            (Job::EndWaiting { .. }, Reply::Ended(n)) => self.toast(
                match n {
                    0 => "No run was waiting or idle.".to_string(),
                    1 => "1 waiting or idle run was ended.".to_string(),
                    n => format!("{n} waiting or idle runs were ended."),
                },
                Level::Good,
            ),
            (Job::Drain { .. }, Reply::Draining(on)) => self.toast(
                if on { "Draining: new runs are refused." } else { "No longer draining: new runs are taken." },
                Level::Good,
            ),
            (Job::CreateKey(_) | Job::RotateKey { .. }, Reply::Made(made)) => {
                if matches!(self.dialog, Some(Dialog::NewKey { busy: true, .. })) {
                    self.close_dialog();
                }
                self.show_secret(made);
                self.load_connection_receipt();
                self.focus = None;
                self.keys.loading = true;
                self.send(Job::Keys);
            }
            (Job::SetLimit { name, .. }, Reply::LimitChange(c)) => {
                self.toast(sentence(&c.note), Level::Good);
                self.limit_picks.remove(&name);
                self.limits.loading = true;
                self.send(Job::Limits);
            }
            (Job::SaveLimits { .. }, Reply::LimitChange(c)) => self.toast(sentence(&c.note), Level::Good),
            (Job::Discovery { action, model, .. }, Reply::Done) => {
                let text = match action {
                    "approve" => format!("{model} is available now."),
                    "pause" => "Model checks paused.".into(),
                    _ => "Model check requested.".into(),
                };
                self.toast(text, Level::Good);
            }
            (Job::RevokeKey { .. } | Job::PruneKeys { .. } | Job::UpdateKey { .. }, Reply::KeyChange(c)) => {
                self.toast(sentence(&c.note), Level::Good);
                self.keys.loading = true;
                self.send(Job::Keys);
            }
            (Job::SetPublic { .. }, Reply::Public(c)) => self.toast(sentence(&c.note), Level::Good),
            (Job::ChangeList { list, add, .. }, Reply::Firewall(f)) => {
                if let Some(note) = &f.note {
                    self.toast(sentence(note), Level::Good);
                }
                if add {
                    let id = if list == List::Block { FieldId::BlockAddress } else { FieldId::AllowAddress };
                    self.set_field_text(id, "");
                }
                self.firewall = Loaded { data: Some(*f), error: None, loading: false, at: Some(self.now) };
                self.send(Job::Recent);
            }
            (Job::SetAccess { app, .. }, Reply::AccessChanged(c)) => {
                self.toast(sentence(&c.note), Level::Good);
                self.chosen.remove(&app);
                self.access.loading = true;
                self.send(Job::Access);
            }
            _ => {}
        }
        self.send(Job::Status);
    }

    /// The state of the link in a word and its level, for the title row and the banners.
    pub fn conn_words(&self) -> (String, Level) {
        if self.conf_error.is_some() {
            return ("SETTINGS".into(), Level::Bad);
        }
        match &self.status {
            None => ("CONNECTING".into(), Level::Warn),
            Some(s) => match (s.conn, &s.gateway) {
                (Conn::Up, Some(g)) if g.draining => {
                    (format!("DRAINING {}", model_gateway::ctl::duration(g.uptime_secs)), Level::Warn)
                }
                (Conn::Up, Some(g)) => (format!("UP {}", model_gateway::ctl::duration(g.uptime_secs)), Level::Good),
                (Conn::Up, None) => ("UP".into(), Level::Good),
                (Conn::NotRunning, _) => ("NOT RUNNING".into(), Level::Bad),
                (Conn::Unreachable, _) => ("UNREACHABLE".into(), Level::Bad),
                (Conn::Refused, _) => ("REFUSED".into(), Level::Bad),
            },
        }
    }

    /// Where the app points, in words.
    pub fn target_words(&self) -> String {
        match self.location.as_ref().and_then(|l| l.remote.clone()) {
            Some(host) => format!("on {host}"),
            None => "on this computer".into(),
        }
    }
}

/// An answer of the wrong kind (it cannot happen: each job has its one reply).
fn odd() -> Error {
    Error::new(ErrorKind::Failed, "an answer of the wrong kind")
}

/// A message of the core as a sentence: a capital first, a full stop last.
pub fn sentence(text: &str) -> String {
    let text = text.trim();
    // A name that starts it (max-tools, cf-token) keeps its case.
    let first = text.split_whitespace().next().unwrap_or("");
    let plain = first.chars().all(char::is_alphabetic);
    let mut out: String = match text.chars().next() {
        Some(c) if plain => c.to_uppercase().chain(text.chars().skip(1)).collect(),
        Some(_) => text.to_string(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sidebar_entry_opens_its_own_page_in_find() {
        let pages: Vec<_> = Page::GROUPS.iter().flat_map(|(_, pages)| pages.iter().copied()).collect();
        assert_eq!(pages.len(), Page::ALL.len());
        for page in Page::ALL {
            assert_eq!(Page::ALL[page.index()], page);
            assert_eq!(pages.iter().filter(|&&p| p == page).count(), 1);
        }
    }

    #[test]
    fn diagnostics_uses_only_the_shared_status_read() {
        let (mut app, dir) = app();
        let initial = app.take_jobs().pop().unwrap();
        assert_eq!(initial.job, Job::Status);
        app.choose_find_result(Page::Diagnostics.index() as u32);
        assert_eq!(app.page, Page::Diagnostics);
        assert!(app.take_jobs().is_empty());
        let offline = Status { conn: Conn::Unreachable, problem: Some("Offline".into()), gateway: None };
        app.done(Done {
            gen: initial.gen,
            origin: initial.origin,
            job: initial.job,
            result: Ok(Reply::Status(Box::new(offline))),
        });
        app.activate(Act::Refresh);
        let jobs: Vec<_> = app.take_jobs().into_iter().map(|o| o.job).collect();
        assert_eq!(jobs, [Job::Status]);
        app.tick();
        assert!(app.take_jobs().is_empty(), "the same status read is still in flight");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn confirmations_start_on_cancel_and_ignore_the_opening_click_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().join("operator.conf"), mdshared_ui::theme::LIGHT, Instant::now());
        app.show_dialog(Dialog::Confirm {
            job: Job::Drain { on: true, plan: None },
            plan: None,
            title: "Drain?".into(),
            text: String::new(),
            warnings: vec![],
            yes: "Drain".into(),
        });
        assert_eq!(app.confirmation_answer(), Act::DialogNo);
        assert!(!app.can_confirm_pointer(1));
        app.now += Duration::from_millis(500);
        assert!(!app.can_confirm_pointer(2));
        assert!(app.can_confirm_pointer(1));
    }

    #[test]
    fn one_time_key_can_be_copied_while_masked_and_queues_confirmations() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().join("operator.conf"), mdshared_ui::theme::LIGHT, Instant::now());
        app.show_secret(MadeKey {
            key: "fixture".into(),
            label: "opencode".into(),
            expires: None,
            note: String::new(),
        });
        app.copy_one_time_key(|key| key == "fixture");
        assert!(matches!(app.dialog, Some(Dialog::Secret { revealed: false, copied: Some(true), .. })));
        app.ask(Job::Drain { on: true, plan: None }, Error::new(ErrorKind::Confirm, "Drain?"));
        assert!(matches!(app.dialog, Some(Dialog::Secret { revealed: false, .. })));
        app.activate(Act::RevealSecret);
        assert!(matches!(app.dialog, Some(Dialog::Secret { revealed: true, .. })));
        app.close_dialog();
        assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
        assert_eq!(app.confirmation_answer(), Act::DialogNo);
    }

    #[test]
    fn a_message_becomes_a_sentence() {
        assert_eq!(sentence("revoked phone (1a2b3c4d)"), "Revoked phone (1a2b3c4d).");
        assert_eq!(sentence("Done."), "Done.");
        assert_eq!(sentence("  "), "");
        assert_eq!(sentence("max-tools is 64 now"), "max-tools is 64 now.");
    }

    fn app() -> (App, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = loop {
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("mg-desktop-app-{}-{id}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating desktop fixture: {e}"),
            }
        };
        let conf = dir.join("operator.conf");
        std::fs::write(
            &conf,
            format!(
                "state-dir = {}
keys = {}
",
                dir.join("state").display(),
                dir.join("k.json").display()
            ),
        )
        .unwrap();
        (App::new(conf, mdshared_ui::theme::LIGHT, Instant::now()), dir)
    }

    #[test]
    fn desktop_fixtures_have_independent_operator_settings() {
        let (_, first) = app();
        let (_, second) = app();
        assert_ne!(first, second);
        std::fs::remove_dir_all(first).unwrap();
        assert!(second.join("operator.conf").is_file());
        std::fs::remove_dir_all(second).unwrap();
    }

    #[test]
    fn key_mode_selection_is_independent_of_gateway_settings() {
        use model_gateway::keys::KeyMode;
        let (mut app, dir) = app();
        app.activate(Act::NewKey);
        app.set_field_text(FieldId::KeyLabel, "ci");
        assert_eq!(app.new_key([false; 4]).unwrap().claude_mode, KeyMode::Inherit);
        app.activate(Act::KeyMode(2));
        assert_eq!(app.new_key([false; 4]).unwrap().claude_mode, KeyMode::Json);
        if let Some(Dialog::NewKey { original_mode, .. }) = &mut app.dialog {
            *original_mode = KeyMode::Json;
        }
        assert_eq!(app.selected_key_mode(), None);
        app.activate(Act::KeyMode(0));
        assert_eq!(app.key_edit("ci".into(), [false; 4], 0).unwrap().claude_mode, Some(KeyMode::Inherit));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelling_or_applying_the_picker_keeps_the_key_edit_open() {
        use crate::key_models::Choice;
        let (mut app, dir) = app();
        let _ = app.take_jobs();
        app.dialog = Some(Dialog::NewKey {
            mode: 0,
            original_mode: Default::default(),
            picker: None,
            edit: Some(("abcd1234".into(), "phone".into())),
            routes: [false, true, false, false],
            expiry: 2,
            error: None,
            busy: false,
        });
        app.set_field_text(FieldId::KeyExpires, "9");
        app.set_field_text(FieldId::KeyModels, "haiku,retired");
        app.activate(Act::ChooseModels);
        app.activate(Act::ModelChoice(Choice::All(true)));
        app.activate(Act::DialogNo);
        assert_eq!(app.field_text(FieldId::KeyModels), "haiku,retired");
        app.activate(Act::ChooseModels);
        app.activate(Act::ModelChoice(Choice::Model("retired".into())));
        app.activate(Act::DialogYes);
        assert!(app.take_jobs().is_empty());
        assert!(matches!(app.dialog, Some(Dialog::NewKey { picker: None, edit: Some(_), .. })));
        app.activate(Act::DialogYes);
        let jobs = app.take_jobs();
        let Job::UpdateKey { edit, .. } = &jobs[0].job else { panic!("expected edit") };
        assert_eq!(edit.models.as_deref().unwrap(), ["haiku"]);
        assert_eq!(edit.routes.as_deref().unwrap(), ["responses"]);
        assert_eq!(edit.expires_days, Some(9));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_edit_dialog_makes_a_key_edit_and_says_what_is_wrong() {
        let (mut app, dir) = app();
        assert!(Page::ALL.contains(&Page::Limits));
        app.set_field_text(FieldId::KeyMaxRuns, "3");
        app.set_field_text(FieldId::KeyModels, "haiku, sonnet");
        app.set_field_text(FieldId::KeyExpires, "30");
        let edit = app.key_edit("abcd1234".into(), [true, false, false, true], 2).unwrap();
        assert_eq!(edit.max_runs, Some(3));
        assert_eq!(edit.models, Some(vec!["haiku".to_string(), "sonnet".to_string()]));
        assert_eq!(edit.routes, Some(vec!["chat".to_string(), "messages".to_string()]));
        assert_eq!((edit.expires_days, edit.never_expires), (Some(30), false));
        let never = app.key_edit("abcd1234".into(), [false; 4], 1).unwrap();
        assert_eq!((never.expires_days, never.never_expires, never.routes), (None, true, None));
        app.set_field_text(FieldId::KeyExpires, "");
        assert!(app.key_edit("abcd1234".into(), [false; 4], 2).is_err(), "in days, with no days");
        app.set_field_text(FieldId::KeyMaxRuns, "0");
        assert!(app.key_edit("abcd1234".into(), [false; 4], 0).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_limit_is_applied_with_the_value_on_the_page_and_saved_when_there_is_a_file() {
        let (mut app, dir) = app();
        let _ = app.take_jobs();
        let spec = |name: &str| {
            let s = model_gateway::limits::spec(name).unwrap();
            model_gateway::panel::LimitInfo {
                name: s.name.into(),
                value: model_gateway::limits::value_of(&Default::default(), name).unwrap(),
                live: true,
                kind: s.kind,
                unit: s.unit.into(),
                min: s.min,
                max: s.max,
                options: s.options.iter().map(|o| o.to_string()).collect(),
                help: s.help.into(),
                on_command_line: false,
            }
        };
        let view = LimitsView {
            limits: vec![spec("max-runs"), spec("thinking"), spec("claude-mode")],
            config_file: Some("/srv/gateway.conf".into()),
            note: None,
        };
        app.limits = Loaded { data: Some(view), ..Loaded::default() };
        app.limits_loaded();
        assert_eq!(app.field_text(FieldId::Limit(0)), "8", "the field shows the value");
        assert!(app.saving_limits(), "saved by default when there is a file");
        app.set_field_text(FieldId::Limit(0), "12");
        app.activate(Act::LimitApply("max-runs".into()));
        assert_eq!(app.limit_value("claude-mode").as_deref(), Some("json"));
        app.activate(Act::LimitPick("claude-mode".into(), "cli".into()));
        app.activate(Act::LimitApply("claude-mode".into()));
        app.activate(Act::LimitPick("thinking".into(), "always".into()));
        app.activate(Act::LimitsSaveEach);
        app.activate(Act::LimitApply("thinking".into()));
        let jobs: Vec<Job> = app.take_jobs().into_iter().map(|o| o.job).collect();
        assert!(jobs.contains(&Job::SetLimit { name: "max-runs".into(), value: "12".into(), save: true, plan: None }));
        assert!(jobs.contains(&Job::SetLimit { name: "claude-mode".into(), value: "cli".into(), save: true, plan: None }));
        assert!(jobs.contains(&Job::SetLimit {
            name: "thinking".into(),
            value: "always".into(),
            save: false,
            plan: None
        }));
        // A new reading keeps what is being typed, and takes what was only shown.
        app.limits_loaded();
        assert_eq!(app.field_text(FieldId::Limit(0)), "12");
        let _ = std::fs::remove_dir_all(dir);
    }
}
