//! Native pages for OpenCode and Claude Workers. Document and runtime operations live in local.
mod agents;
mod bridge;
mod configuration;
mod connect;
mod models;
mod routes;
mod save;
mod view;
mod workers;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use mdshared_ui::controls::field::FramedField;
use mdshared_ui::textarea::{Area, TextArea};
use mdshared_ui::textfield::FieldInput;
use serde_json::{json, Value};

use crate::app::{Act, App, Dialog, Field, FieldId, Page};
use crate::local::{self, BackendListing, CatalogModel, ConfigSchema, LocalDraft, LocalPaths, SyncPlan};
use crate::ui::Level;
pub use configuration::SchemaScope;

pub type Task = Box<dyn FnOnce() -> Reply + Send>;
type AntigravityModels = Result<Option<Vec<(String, String)>>, String>;

pub enum Reply {
    Open(Result<(LocalDraft, Arc<ConfigSchema>, Option<std::path::PathBuf>), String>),
    Catalog(Result<Vec<CatalogModel>, String>),
    CodexCatalog(local::CodexContextCatalog),
    AntigravityModels(AntigravityModels),
    WorkerQuota(std::path::PathBuf, local::WorkerQuotas),
    Discovery(String, Value, Result<BackendListing, String>, Option<String>),
    ProviderProbe(String, Value, local::BackendProbe, std::time::SystemTime),
    Active(Option<usize>),
    Runtime(Result<String, String>, bool),
    Schema(Result<Arc<ConfigSchema>, String>),
    Auth(Result<local::WorkerAuthStatus, String>),
    AuthChanged(Result<(), String>, bool),
    Bridge(local::BridgeStatus),
    Prerequisite(local::Prerequisite, Result<local::PrerequisiteStatus, String>),
    SetupBridge(Result<String, String>, Result<LocalDraft, String>),
    Disk(u64, Result<Option<LocalDraft>, String>),
    Preflight(u64, Result<(), local::SaveError>),
    Saved(LocalDraft, Result<local::SaveReport, local::SaveError>),
    Discarded(Result<LocalDraft, String>),
    ConnectKeys(u64, Result<model_gateway::panel::KeyList, String>),
    ConnectionReceipt(u64, Option<local::ConnectionReceipt>),
    UndoPreview(Result<Vec<local::FieldDifference>, String>),
    Connected(Result<(LocalDraft, local::ConnectOutcome), local::ConnectFailure>),
    ConnectionUndone(Result<(LocalDraft, Option<String>), String>),
    Route(local::RouteReport),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionView {
    #[default]
    Workers,
    Agents,
    Models,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    WorkerDefaults,
    Connections(ConnectionView),
    TestRoute(Option<local::RouteTarget>),
    TestPath(usize),
    CancelRoute,
    ViewTestJob,
    ViewTestRun,
    ViewTestKey,
    Connect,
    ConnectBack,
    ConnectDiff,
    ReplaceCredential,
    UndoConnect,
    ConnectAll(bool),
    Load,
    ReviewSave,
    DiscardDraft,
    UndoPartialSave,
    CompareDisk,
    ExitSave,
    ExitDiscard,
    ExitTest,
    ExitForm,
    ResolveRaw(bool),
    DefaultModel,
    DefaultAgent,
    Agent(Option<String>, Option<String>),
    SelectAgent(String),
    AgentOnly,
    ToggleAgent(String),
    DeleteAgent(String),
    AgentMenu(String),
    OfferAgent(String),
    OpenAgentWorker(String),
    ImportAgents,
    AppendAgentRule,
    ResolveAgentPreset(bool),
    ConfigTab(usize),
    Context(bool),
    WorkerService(bool),
    RawFind(bool),
    ApplyRaw,
    SchemaOpen(SchemaScope),
    SchemaBack(Page),
    SchemaNode(String),
    SchemaAdd(String),
    SchemaCustom(String),
    SchemaItem(String),
    SchemaRemove(String),
    SchemaMove(String, isize),
    SchemaBranch(String),
    ReloadRuntime,
    InspectRestart,
    RefreshSchema,
    Worker(Option<String>),
    WorkerMenu(String),
    SelectWorker(String),
    DeleteWorker(String),
    ToggleWorker(String),
    DefaultWorker,
    ClaudeMode,
    OpenCodeMcp,
    DefaultMaxContext,
    Starters,
    SaveImportedWorkers,
    OpenWorkerAgent(String),
    OpenBridge,
    ToggleSignIns,
    CheckSignIns,
    CheckBridge,
    InstallPrerequisite(local::Prerequisite),
    PrerequisiteDownload(local::Prerequisite),
    BridgeSetup,
    ViewManagedKey,
    AuthTerminal(String, bool),
    AuthKey(String),
    FilterClear,
    Collapse(String),
    Provider(Option<String>),
    ProviderMenu(String),
    Model(String, Option<String>),
    Duplicate(String, String),
    Delete(String, Option<String>),
    ToggleModel(String, String),
    UseModel(String, String),
    Discover(String),
    PickField(u16),
    Pick(usize),
    Toggle(u16),
    Mark(usize),
    MarkAll(bool),
    Submit,
    Back,
}

fn act(action: Action) -> Act {
    Act::Studio(action)
}

#[derive(Clone)]
struct Choice {
    value: String,
    label: String,
    group: String,
    enabled: bool,
}

impl Choice {
    fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self { value: value.into(), label: label.into(), group: String::new(), enabled: true }
    }
}

struct Picker {
    title: String,
    choices: Vec<Choice>,
    destination: PickTarget,
    scroll: f32,
}

enum PickTarget {
    DefaultModel,
    DefaultAgent,
    DefaultWorker,
    Field(u16),
}

#[derive(Clone)]
enum Row {
    Text(String),
    Heading(String),
    Input(&'static str, u16),
    Area(&'static str, u16, f32),
    Choice(&'static str, u16, Vec<Choice>),
    Toggle(&'static str, u16),
    Disclosure(&'static str, u16),
    Check(String, usize),
    Buttons(Vec<(&'static str, Action)>),
    Changes(Vec<local::FieldDifference>),
    Steps(usize),
    ConnectModels(Vec<String>),
    SelectionCount(&'static str),
    Facts(Vec<(&'static str, String)>),
    PermissionPreview(Vec<(&'static str, String)>),
    Link(String, Action),
    RoutePaths(usize, Option<local::RouteReport>),
    RouteIdentity(String, String),
    RouteStages(Vec<local::RouteStage>),
}

#[derive(Clone)]
enum Edit {
    TestRoute,
    Connect,
    UndoConnect,
    ReviewSave,
    UndoPartialSave,
    DiscardDraft,
    Rebase,
    Provider(Option<String>),
    ProviderMenu,
    Model(String, Option<String>),
    Delete(String, Option<String>),
    Sync(String),
    Twin(String, String),
    Agent(Option<String>, bool),
    DeleteAgent(String),
    ImportAgents,
    SchemaValue(String),
    SchemaAdd(String),
    SchemaCustom(String),
    SchemaRemove(String),
    SchemaBranch(String),
    Restart,
    Worker(Option<String>),
    DefaultMaxContext,
    ClaudeMode,
    OpenCodeMcp,
    DeleteWorker(String),
    AuthKey(String),
    AuthTerminal(String, bool),
    BridgeSetup,

    ExitPrompt,
    RawPrompt,
}

struct Form {
    title: String,
    edit: Edit,
    rows: Vec<Row>,
    yes: &'static str,
    allowed: bool,
    required: Vec<u16>,
    required_toggle: Option<u16>,
    marked: BTreeSet<usize>,
    flags: BTreeSet<u16>,
    error: Option<String>,
    scroll: f32,
    modified: bool,
    agent_preset_edits: Option<agents::PresetEdits>,
}

impl Form {
    fn new(title: impl Into<String>, edit: Edit, yes: &'static str, rows: Vec<Row>) -> Self {
        Self {
            title: title.into(),
            edit,
            rows,
            yes,
            allowed: true,
            required: vec![],
            required_toggle: None,
            marked: BTreeSet::new(),
            flags: BTreeSet::new(),
            error: None,
            scroll: 0.0,
            modified: false,
            agent_preset_edits: None,
        }
    }

    fn flag(&self, n: u16) -> bool {
        self.flags.contains(&n)
    }

    fn ready(&self, filled: impl Fn(u16) -> bool) -> bool {
        self.allowed
            && self.required_toggle.is_none_or(|toggle| self.flag(toggle))
            && self.required.iter().copied().all(filled)
    }

    fn confirmation(&self) -> bool {
        matches!(
            self.edit,
            Edit::UndoConnect
                | Edit::ReviewSave
                | Edit::UndoPartialSave
                | Edit::DiscardDraft
                | Edit::Rebase
                | Edit::Delete(..)
                | Edit::DeleteAgent(_)
                | Edit::DeleteWorker(_)
                | Edit::SchemaRemove(_)
                | Edit::Restart
                | Edit::AuthTerminal(_, true)
                | Edit::BridgeSetup
                | Edit::Twin(..)
                | Edit::ExitPrompt
                | Edit::RawPrompt
        ) || matches!(self.rows.first(), Some(Row::Steps(3)))
    }
}

#[derive(Clone)]
enum RawDestination {
    Page(Page, Option<Act>),
    Tab(usize),
    Save,
}

const FILTER: u16 = 0;
const PICK_FILTER: u16 = 1;
const FIRST_FORM_FIELD: u16 = 10;

#[derive(Default)]
pub struct Studio {
    show_worker_defaults: bool,
    connections: ConnectionView,
    route: routes::TestDialog,
    route_pending: bool,
    wizard: connect::Wizard,
    pub draft: Option<LocalDraft>,
    pub schema: Option<Arc<ConfigSchema>>,
    schema_busy: bool,
    pub catalog: Vec<CatalogModel>,
    pub codex_catalog: local::CodexContextCatalog,
    codex_catalog_loaded: bool,
    antigravity_models: Option<AntigravityModels>,
    antigravity_loading: bool,
    worker_quotas: local::WorkerQuotas,
    worker_quota_file: Option<std::path::PathBuf>,
    worker_quota_loading: bool,
    pub agent: Option<String>,
    pub worker: Option<String>,
    pub config_tab: usize,
    schema_scope: SchemaScope,
    schema_tree_cache: std::cell::RefCell<Option<configuration::SchemaTreeCache>>,
    schema_path: String,
    raw: Option<local::RawConfig>,
    raw_message: Option<String>,
    raw_error: bool,
    runtime_busy: bool,
    restart_required: bool,
    pub auth: Option<local::WorkerAuthStatus>,
    pub bridge: Option<local::BridgeStatus>,
    bridge_busy: bool,
    prerequisite_installing: Option<local::Prerequisite>,
    prerequisite_failures: BTreeMap<local::Prerequisite, String>,
    bridge_started: bool,
    auth_error: Option<String>,
    auth_busy: bool,
    sign_ins_collapsed: bool,
    unmigrated: Option<std::path::PathBuf>,
    import_agents: Vec<local::ImportCandidate>,
    catalog_error: Option<String>,
    catalog_started: bool,
    opening: bool,
    error: Option<String>,
    tasks: Vec<Task>,
    collapsed: BTreeSet<String>,
    discoveries: BTreeMap<String, models::ProviderObservation>,
    probing: BTreeSet<String>,
    fixture_no_probes: bool,
    discovering: BTreeSet<String>,
    sync: Option<SyncPlan>,
    form: Option<Form>,
    picker: Option<Picker>,
    pub modal_view: mdshared_ui::gfx::Rect,
    pub modal_max_scroll: f32,
    pub areas: BTreeMap<u16, TextArea>,
    pub area_rects: BTreeMap<u16, Area>,
    pub area_focus: Option<u16>,
    pub keyboard: Option<Act>,
    find_actions: Vec<(Page, Option<Act>)>,
    pub modal_scrollbar: Option<(mdshared_ui::gfx::Rect, mdshared_ui::gfx::Rect)>,
    save_busy: bool,
    preview_gen: u64,
    disk_gen: u64,
    watching: bool,
    external: Option<LocalDraft>,
    rebase_snapshot: Option<LocalDraft>,
    undo_save: Option<LocalDraft>,
    compare_pending: bool,
    external_error: Option<String>,
    exit_after_save: bool,
    exit_after_route: bool,
    suspended_form: Option<Form>,
    suspended_picker: Option<Picker>,
    raw_destination: Option<RawDestination>,
    exit_ready: bool,
}

pub fn is_local_page(page: Page) -> bool {
    matches!(page, Page::Home | Page::Models | Page::Agents | Page::Configuration | Page::Workers | Page::Bridge)
}

impl App {
    pub fn take_local_jobs(&mut self) -> Vec<Task> {
        std::mem::take(&mut self.studio.tasks)
    }

    pub fn load_studio_page(&mut self) {
        if !is_local_page(self.page) || self.studio.bridge_started {
            return;
        }
        if self.page == Page::Models {
            self.probe_providers();
            self.load_connection_receipt();
        }
        if self.studio.draft.is_none() && !self.studio.opening && self.studio.error.is_none() {
            self.open_local();
        }
        if self.page == Page::Workers {
            self.refresh_worker_quotas();
            if !self.studio.codex_catalog_loaded && !self.studio.fixture_no_probes {
                self.studio.codex_catalog_loaded = true;
                self.studio.tasks.push(Box::new(|| {
                    let paths = LocalPaths::resolve();
                    Reply::CodexCatalog(local::CodexContextCatalog::load(&paths))
                }));
            }
        }
        if self.page == Page::Bridge && self.studio.bridge.is_none() {
            self.check_bridge();
        }
        if matches!(self.page, Page::Models | Page::Agents | Page::Workers) && !self.studio.catalog_started {
            self.studio.catalog_started = true;
            self.studio.tasks.push(Box::new(|| {
                let paths = LocalPaths::resolve();
                Reply::Catalog(local::opencode_models(&paths).and_then(|output| local::parse_catalog(&output)))
            }));
        }
    }

    fn open_local(&mut self) {
        if self.studio.opening {
            return;
        }
        self.studio.opening = true;
        self.studio.error = None;
        self.studio.tasks.push(Box::new(|| {
            Reply::Open(LocalDraft::open(LocalPaths::resolve()).and_then(|draft| {
                let schema = ConfigSchema::load(Some(&draft.paths().settings_dir), false)?;
                let unmigrated = draft.paths().unmigrated();
                Ok((draft, Arc::new(schema), unmigrated))
            }))
        }));
    }

    pub fn local_done(&mut self, reply: Reply) {
        match reply {
            Reply::Open(result) => {
                self.studio.opening = false;
                match result {
                    Ok((draft, schema, unmigrated)) => {
                        self.studio.draft = Some(draft);
                        self.studio.schema = Some(schema);
                        self.studio.unmigrated = unmigrated;
                        if self.page == Page::Models {
                            self.probe_providers();
                            self.load_connection_receipt();
                        }
                        if std::mem::take(&mut self.studio.route_pending) {
                            self.open_route_test(None);
                        }
                    }
                    Err(err) => self.studio.error = Some(err),
                }
            }
            Reply::Catalog(result) => match result {
                Ok(models) => self.studio.catalog = models,
                Err(err) => self.studio.catalog_error = Some(err),
            },
            Reply::CodexCatalog(catalog) => {
                self.studio.codex_catalog = catalog;
                self.refresh_worker_form();
            }
            Reply::AntigravityModels(result) => {
                self.studio.antigravity_loading = false;
                self.studio.antigravity_models = Some(result);
                self.refresh_worker_form();
            }
            Reply::WorkerQuota(file, quotas) => {
                self.studio.worker_quota_loading = false;
                self.studio.worker_quota_file = Some(file);
                self.studio.worker_quotas = quotas;
            }
            Reply::Discovery(id, provider, result, twin) => self.discovery_done(id, provider, result, twin),
            Reply::ProviderProbe(id, provider, status, at) => self.provider_probe_done(id, provider, status, at),
            Reply::Active(active) => self.runtime_active(active),
            Reply::Runtime(result, restart) => {
                self.studio.runtime_busy = false;
                match result {
                    Ok(_) => {
                        if restart {
                            self.studio.restart_required = false;
                        }
                        self.studio.catalog_started = false;
                        self.toast(
                            if restart { "OpenCode restarted." } else { "OpenCode configuration reloaded." },
                            Level::Good,
                        );
                    }
                    Err(error) => self.toast(error, Level::Bad),
                }
            }
            Reply::Schema(result) => {
                self.studio.schema_busy = false;
                match result {
                    Ok(schema) => {
                        self.studio.schema = Some(schema);
                        self.toast("OpenCode schema refreshed.", Level::Good);
                    }
                    Err(message) => self.toast(message, Level::Bad),
                }
            }
            Reply::Auth(result) => {
                self.studio.auth_busy = false;
                match result {
                    Ok(auth) => {
                        self.studio.auth = Some(auth);
                        self.studio.auth_error = None;
                    }
                    Err(error) => self.studio.auth_error = Some(error),
                }
            }
            Reply::AuthChanged(result, refresh) => {
                self.studio.auth_busy = false;
                match result {
                    Ok(()) if refresh => {
                        self.toast("Worker key saved.", Level::Good);
                        let _ = self.check_sign_ins();
                    }
                    Ok(()) => self.toast("Finish in the terminal, then select Check sign-ins.", Level::Good),
                    Err(error) => self.toast(error, Level::Bad),
                }
            }
            Reply::Bridge(status) => self.bridge_done(status),
            Reply::Prerequisite(item, result) => self.prerequisite_done(item, result),
            Reply::Disk(generation, result) => self.disk_done(generation, result),
            Reply::Preflight(generation, result) => self.preflight_done(generation, result),
            Reply::Saved(draft, result) => self.save_done(draft, result),
            Reply::Discarded(result) => self.discard_done(result),
            Reply::ConnectKeys(generation, result) => self.connect_keys_done(generation, result),
            Reply::ConnectionReceipt(generation, receipt) => {
                if generation == self.gen && !self.studio.save_busy {
                    self.studio.wizard.receipt = receipt;
                }
            }
            Reply::UndoPreview(result) => self.connection_undo_preview(result),
            Reply::Connected(result) => self.connected(result),
            Reply::ConnectionUndone(result) => self.connection_undone(result),
            Reply::Route(report) => self.route_done(report),
            Reply::SetupBridge(result, latest) => self.setup_bridge_done(result, latest),
        }
    }

    pub fn local_nav(&mut self) {
        self.fields.remove(&FieldId::Studio(FILTER));
        self.studio.area_focus = None;
        self.studio.keyboard = None;
    }

    fn config(&self) -> &Value {
        self.studio.draft.as_ref().map_or(&Value::Null, LocalDraft::opencode)
    }

    fn form_input(&mut self, n: u16, value: &str, secret: bool) {
        let mut field = FramedField::new().with_undo();
        field.field_mut().set_secret(secret);
        field.field_mut().set_text(value);
        self.fields.insert(FieldId::Studio(n), Field { field, input: FieldInput::new() });
    }

    fn input(&self, n: u16) -> String {
        self.field_text(FieldId::Studio(n))
    }

    fn form_area(&mut self, n: u16, text: &str) {
        self.studio.areas.insert(n, TextArea::with_text(text));
    }

    fn area_text(&self, n: u16) -> &str {
        self.studio.areas.get(&n).map_or("", TextArea::text)
    }

    fn open_form(&mut self, form: Form) {
        let confirmation = form.confirmation();
        self.studio.form = Some(form);
        self.studio.picker = None;
        self.show_dialog(Dialog::Local);
        self.focus = None;
        self.studio.keyboard = confirmation.then(|| act(Action::Back));
    }

    fn begin_form(&mut self) {
        self.studio.areas.retain(|n, _| *n < FIRST_FORM_FIELD);
        self.studio.area_focus = None;
        self.fields.retain(|id, _| !matches!(id, FieldId::Studio(n) if *n >= FIRST_FORM_FIELD));
    }

    pub fn close_studio_dialog(&mut self) {
        if self.studio.save_busy || self.studio.exit_after_route {
            return;
        }
        if self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::ExitPrompt))
            && self.studio.suspended_form.is_some()
        {
            self.studio.form = self.studio.suspended_form.take();
            self.studio.picker = self.studio.suspended_picker.take();
            self.studio.keyboard = None;
            if self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::TestRoute)) {
                self.refresh_route_form();
            }
            return;
        }
        self.studio.raw_destination = None;
        if self.studio.picker.take().is_some() && self.studio.form.is_some() {
            self.focus = None;
            self.studio.keyboard = None;
            return;
        }
        self.studio.form = None;
        self.begin_form();
        self.dialog = None;
        self.focus = None;
        self.studio.keyboard = None;
        if let Some(dialog) = self.queued_dialogs.pop_front() {
            self.show_dialog(dialog);
        }
    }

    pub fn scroll_studio_dialog(&mut self, dy: f32) {
        let offset = if let Some(picker) = &mut self.studio.picker {
            &mut picker.scroll
        } else if let Some(form) = &mut self.studio.form {
            &mut form.scroll
        } else {
            return;
        };
        *offset = (*offset - dy).clamp(0.0, self.studio.modal_max_scroll);
    }

    fn open_picker(&mut self, title: impl Into<String>, choices: Vec<Choice>, destination: PickTarget) {
        self.studio.area_focus = None;
        self.studio.keyboard = None;
        self.form_input(PICK_FILTER, "", false);
        self.studio.picker = Some(Picker { title: title.into(), choices, destination, scroll: 0.0 });
        self.show_dialog(Dialog::Local);
        self.focus = Some(FieldId::Studio(PICK_FILTER));
    }

    fn model_picker(&self, current: &str, empty: &str) -> Vec<Choice> {
        let current = local::ModelRef::parse(&json!(current));
        let mut choices = vec![Choice::new("", empty)];
        for model in local::model_choices(self.config(), &self.studio.catalog, &current) {
            let mut choice = Choice::new(&model.reference, &model.label);
            choice.group = model.provider;
            choice.enabled = !model.disabled && !model.missing;
            let variants = if current.base() == model.reference
                && !current.variant.is_empty()
                && !model.variants.contains(&current.variant)
            {
                let mut variants = model.variants;
                variants.push(current.variant.clone());
                variants
            } else {
                model.variants
            };
            for variant in variants {
                let mut entry = choice.clone();
                entry.value = format!("{}#{variant}", choice.value);
                entry.label = format!("{} · {variant}", choice.label);
                if variant == current.variant && entry.value == current.format() && !choice.enabled {
                    entry.enabled = false;
                }
                choices.push(entry);
            }
            choices.push(choice);
        }
        choices.sort_by(|a, b| a.group.cmp(&b.group).then(a.label.cmp(&b.label)));
        choices
    }

    pub fn studio_action(&mut self, action: Action) {
        if self.studio.bridge_started {
            return;
        }
        let result = match action {
            action @ (Action::Connect
            | Action::ConnectBack
            | Action::ConnectAll(_)
            | Action::ConnectDiff
            | Action::ReplaceCredential
            | Action::UndoConnect) => self.connection_action(action),
            action @ (Action::ReviewSave | Action::DiscardDraft | Action::CompareDisk | Action::UndoPartialSave) => {
                self.save_action(action)
            }
            Action::ExitSave => self.review_for_exit(true),
            Action::ExitDiscard => self.review_for_exit(false),
            Action::ExitTest => {
                if let Some(progress) = &self.studio.route.progress {
                    self.studio.exit_after_route = true;
                    progress.cancel();
                    if let Some(form) = &mut self.studio.form {
                        form.rows =
                            vec![Row::Text("Waiting for the route test to clean up its jobs and sessions…".into())];
                    }
                } else {
                    self.studio.suspended_form = None;
                    self.studio.suspended_picker = None;
                    self.close_studio_dialog();
                    self.studio.exit_ready = self.request_local_exit();
                }
                Ok(())
            }
            Action::ExitForm => {
                self.studio.suspended_form = None;
                self.studio.suspended_picker = None;
                self.close_studio_dialog();
                self.studio.exit_ready = self.request_local_exit();
                Ok(())
            }
            Action::ResolveRaw(apply) => self.resolve_raw_prompt(apply),
            Action::Load => {
                self.open_local();
                Ok(())
            }
            Action::Back => {
                if self.studio.route.progress.is_some()
                    && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::TestRoute))
                {
                    return self.studio_action(Action::CancelRoute);
                }
                if self.studio.picker.is_none() && !self.studio.save_busy {
                    self.studio.exit_after_save = false;
                }
                self.close_studio_dialog();
                Ok(())
            }
            Action::Submit => self.submit_studio(),
            Action::FilterClear => {
                self.set_field_text(FieldId::Studio(FILTER), "");
                Ok(())
            }
            Action::DefaultModel => {
                let current = local::default_model(self.config()).format();
                self.open_picker(
                    "OpenCode default model",
                    self.model_picker(&current, "Let OpenCode choose"),
                    PickTarget::DefaultModel,
                );
                Ok(())
            }
            Action::PickField(n) => {
                let row = self.studio.form.as_ref().and_then(|f| {
                    f.rows.iter().find_map(|row| match row {
                        Row::Choice(label, key, choices) if *key == n => Some((*label, choices.clone())),
                        _ => None,
                    })
                });
                if let Some((label, choices)) = row {
                    self.open_picker(label, choices, PickTarget::Field(n));
                }
                Ok(())
            }
            Action::Pick(i) => self.pick_studio(i),
            Action::Toggle(n) => {
                if let Some(form) = &mut self.studio.form {
                    form.modified = true;
                    if !form.flags.remove(&n) {
                        form.flags.insert(n);
                    }
                }
                self.refresh_model_form();
                self.refresh_agent_form();
                self.refresh_worker_form();
                Ok(())
            }
            Action::Mark(i) => {
                if let Some(form) = &mut self.studio.form {
                    form.modified = true;
                    if !form.marked.remove(&i) {
                        form.marked.insert(i);
                    }
                }
                self.refresh_model_form();
                Ok(())
            }
            Action::MarkAll(on) => {
                if let Some(form) = &mut self.studio.form {
                    form.modified = true;
                    form.marked = form
                        .rows
                        .iter()
                        .filter_map(|row| match row {
                            Row::Check(_, index) if on => Some(*index),
                            _ => None,
                        })
                        .collect();
                }
                Ok(())
            }
            action @ (Action::DefaultAgent
            | Action::Agent(..)
            | Action::AgentOnly
            | Action::SelectAgent(_)
            | Action::ToggleAgent(_)
            | Action::DeleteAgent(_)
            | Action::AgentMenu(_)
            | Action::OfferAgent(_)
            | Action::OpenAgentWorker(_)
            | Action::ImportAgents
            | Action::AppendAgentRule
            | Action::ResolveAgentPreset(_)) => self.agent_action(action),
            action @ (Action::ConfigTab(_)
            | Action::Context(_)
            | Action::WorkerService(_)
            | Action::RawFind(_)
            | Action::ApplyRaw
            | Action::SchemaOpen(_)
            | Action::SchemaBack(_)
            | Action::SchemaNode(_)
            | Action::SchemaAdd(_)
            | Action::SchemaCustom(_)
            | Action::SchemaItem(_)
            | Action::SchemaRemove(_)
            | Action::SchemaMove(..)
            | Action::SchemaBranch(_)
            | Action::ReloadRuntime
            | Action::InspectRestart
            | Action::RefreshSchema) => self.configuration_action(action),
            action @ (Action::Worker(_)
            | Action::WorkerMenu(_)
            | Action::WorkerDefaults
            | Action::Connections(_)
            | Action::SelectWorker(_)
            | Action::DeleteWorker(_)
            | Action::ToggleWorker(_)
            | Action::DefaultWorker
            | Action::DefaultMaxContext
            | Action::ClaudeMode
            | Action::OpenCodeMcp
            | Action::Starters
            | Action::SaveImportedWorkers
            | Action::OpenWorkerAgent(_)
            | Action::OpenBridge
            | Action::ToggleSignIns
            | Action::CheckSignIns
            | Action::ViewManagedKey
            | Action::AuthTerminal(..)
            | Action::AuthKey(_)) => self.workers_action(action),
            action @ (Action::CheckBridge
            | Action::BridgeSetup
            | Action::InstallPrerequisite(_)
            | Action::PrerequisiteDownload(_)) => self.bridge_action(action),
            action @ (Action::TestRoute(_)
            | Action::TestPath(_)
            | Action::CancelRoute
            | Action::ViewTestJob
            | Action::ViewTestRun
            | Action::ViewTestKey) => self.routes_action(action),
            action => self.models_action(action),
        };
        if let Err(err) = result {
            if let Some(form) = &mut self.studio.form {
                form.error = Some(err);
            } else {
                self.toast(err, Level::Bad);
            }
        }
    }

    fn pick_studio(&mut self, i: usize) -> Result<(), String> {
        let Some(picker) = self.studio.picker.take() else {
            return Ok(());
        };
        let Some(choice) = picker.choices.get(i).filter(|c| c.enabled) else {
            self.studio.picker = Some(picker);
            return Ok(());
        };
        self.focus = None;
        match picker.destination {
            PickTarget::DefaultWorker => {
                local::set_default_worker(
                    self.draft_mut()?.workers_mut(),
                    (!choice.value.is_empty()).then_some(&choice.value),
                );
                self.close_studio_dialog();
            }
            PickTarget::DefaultAgent => {
                let d = self.draft_mut()?;
                local::set_default_agent(d.opencode_mut(), (!choice.value.is_empty()).then_some(&choice.value));
                self.close_studio_dialog();
            }
            PickTarget::DefaultModel => {
                let draft = self.studio.draft.as_mut().ok_or("Load OpenCode configuration first.")?;
                local::set_default_model(draft.opencode_mut(), &local::ModelRef::parse(&json!(choice.value)));
                self.close_studio_dialog();
            }
            PickTarget::Field(n) => {
                let changed = self.input(n) != choice.value;
                self.set_field_text(FieldId::Studio(n), &choice.value);
                self.local_field_edited(FieldId::Studio(n));
                self.model_form_choice(n, &choice.value);
                self.worker_form_choice(n, changed);
                self.agent_form_choice(n);
                self.route_form_choice(n, &choice.value);
            }
        }
        Ok(())
    }

    fn submit_studio(&mut self) -> Result<(), String> {
        if self.studio.picker.is_some() {
            return Ok(());
        }
        let Some(form) = self.studio.form.take() else {
            return Ok(());
        };
        if form.yes.is_empty() || !form.ready(|field| !self.input(field).is_empty()) {
            self.studio.form = Some(form);
            return Ok(());
        }
        if matches!(form.edit, Edit::Connect) {
            self.studio.form = Some(form);
            return self.advance_connect();
        }
        if matches!(form.edit, Edit::TestRoute) {
            self.studio.form = Some(form);
            return self.begin_route_test();
        }
        let result = match form.edit {
            Edit::UndoConnect => self.submit_connection_undo(),
            Edit::ReviewSave | Edit::DiscardDraft | Edit::Rebase | Edit::UndoPartialSave => {
                self.submit_save_form(&form)
            }
            Edit::Agent(..) | Edit::DeleteAgent(_) | Edit::ImportAgents => self.submit_agent_form(&form),
            Edit::SchemaValue(_)
            | Edit::SchemaAdd(_)
            | Edit::SchemaCustom(_)
            | Edit::SchemaRemove(_)
            | Edit::SchemaBranch(_)
            | Edit::Restart => self.submit_configuration_form(&form),
            Edit::Worker(_) | Edit::ClaudeMode | Edit::OpenCodeMcp | Edit::DefaultMaxContext | Edit::DeleteWorker(_) | Edit::AuthKey(_) | Edit::AuthTerminal(..) => {
                self.submit_worker_form(&form)
            }
            Edit::BridgeSetup => self.submit_bridge_form(),
            _ => self.submit_model_form(&form),
        };
        match result {
            Ok(()) if self.studio.save_busy => {
                self.studio.form =
                    Some(Form::new("Saving local changes", Edit::ProviderMenu, "", vec![Row::Text("Working…".into())]));
            }
            Ok(()) => self.close_studio_dialog(),
            Err(err) => {
                self.studio.form = Some(form);
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn local_key(&mut self, key: &mdshared_ui::keys::KeyName, mods: mdshared_ui::keys::Mods, repeat: bool) -> bool {
        use mdshared_ui::keys::KeyName::*;
        let modal = matches!(self.dialog, Some(Dialog::Local));
        if self.find.is_some() || !modal && (self.dialog.is_some() || !is_local_page(self.page)) {
            return false;
        }
        if modal
            && self.studio.picker.is_none()
            && self.studio.form.as_ref().is_some_and(Form::confirmation)
            && (*key == Enter || *key == Space && repeat)
        {
            return true;
        }
        let current = self
            .studio
            .keyboard
            .clone()
            .or_else(|| self.focus.map(Act::Field))
            .or_else(|| self.studio.area_focus.map(Act::StudioArea));
        match key {
            Tab | Up | Down if *key == Tab || self.studio.picker.is_some() => {
                let mut choices = Vec::new();
                for (_, a) in &self.hits {
                    let include = if *key == Tab {
                        matches!(a, Act::Studio(_) | Act::Field(FieldId::Studio(_)) | Act::StudioArea(_))
                    } else {
                        matches!(a, Act::Studio(Action::Pick(_)))
                    };
                    if include && !choices.contains(a) {
                        choices.push(a.clone());
                    }
                }
                if choices.is_empty() {
                    return false;
                }
                let at = current.as_ref().and_then(|a| choices.iter().position(|v| v == a));
                let back = (*key == Tab && mods.shift) || *key == Up;
                let next = match at {
                    Some(i) if back => (i + choices.len() - 1) % choices.len(),
                    Some(i) => (i + 1) % choices.len(),
                    None if back => choices.len() - 1,
                    None => 0,
                };
                let action = choices.swap_remove(next);
                self.focus = if let Act::Field(id) = action { Some(id) } else { None };
                self.studio.area_focus = if let Act::StudioArea(id) = action { Some(id) } else { None };
                self.studio.keyboard = Some(action);
                true
            }
            Enter | Space if matches!(current, Some(Act::Studio(_))) => {
                if let Some(action) = current {
                    self.activate(action);
                }
                true
            }
            PageUp | PageDown if modal && self.studio.area_focus.is_none() => {
                let amount = self.studio.modal_view.h * 0.8;
                self.scroll_studio_dialog(if *key == PageUp { amount } else { -amount });
                true
            }
            Escape
                if modal
                    && self.studio.route.progress.is_some()
                    && self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::TestRoute)) =>
            {
                self.studio_action(Action::CancelRoute);
                true
            }
            _ => false,
        }
    }

    pub fn local_field_edited(&mut self, id: FieldId) {
        if let FieldId::Studio(n) = id {
            self.agent_field_edited(n);
            self.worker_field_edited(n);
        }
        if matches!(id, FieldId::Studio(n) if n >= FIRST_FORM_FIELD) {
            if let Some(form) = &mut self.studio.form {
                form.modified = true;
            }
        }
    }

    pub fn studio_scroll_offset(&self) -> f32 {
        self.studio
            .picker
            .as_ref()
            .map(|p| p.scroll)
            .or_else(|| self.studio.form.as_ref().map(|f| f.scroll))
            .unwrap_or(0.0)
    }

    pub fn local_find_entries(&mut self) -> Vec<mdshared_ui::palette::Entry> {
        use mdshared_ui::palette::Entry;
        let mut found = vec![];
        let mut add = |title: &str, hint: &str, page: Page, action: Option<Act>| {
            found.push((title.to_owned(), hint.to_owned(), page, action));
        };
        if let Some(d) = &self.studio.draft {
            for provider in local::providers(d.opencode()) {
                add(provider.name, provider.id, Page::Models, Some(act(Action::ProviderMenu(provider.id.into()))));
                for model in provider.models {
                    add(
                        model.id,
                        provider.id,
                        Page::Models,
                        Some(act(Action::Model(provider.id.into(), Some(model.id.into())))),
                    );
                }
            }
            for agent in local::agents(d.opencode()) {
                add(agent.name, "OpenCode agent", Page::Agents, Some(act(Action::SelectAgent(agent.name.into()))));
            }
            for worker in local::workers(d.workers()) {
                add(worker.name, "Claude worker", Page::Workers, Some(act(Action::SelectWorker(worker.name.into()))));
            }
        }
        if let Some(keys) = &self.keys.data {
            for key in &keys.keys {
                add(&key.label, &format!("Gateway key · {}", key.id), Page::Keys, None);
            }
        }
        if self.connect_enabled() && self.studio.draft.is_some() {
            add("Connect to OpenCode", "Action", Page::Models, Some(act(Action::Connect)));
        }
        if self.local_dirty() {
            add("Review local changes", "Action", self.page, Some(act(Action::ReviewSave)));
        }
        self.studio.find_actions.clear();
        found
            .into_iter()
            .enumerate()
            .map(|(i, (label, hint, page, action))| {
                self.studio.find_actions.push((page, action));
                Entry::new((Page::ALL.len() + i) as u32, label).hint(hint).icon(crate::paint::page_icon(page))
            })
            .collect()
    }

    pub fn choose_find_result(&mut self, id: u32) {
        let id = id as usize;
        if let Some(&page) = Page::ALL.get(id) {
            self.show(page);
        } else if let Some((page, action)) = self.studio.find_actions.get(id - Page::ALL.len()).cloned() {
            if self.defer_raw_navigation(page, action.clone()) {
                return;
            }
            self.show(page);
            if let Some(action) = action {
                self.activate(action);
            }
        }
    }

    pub fn drag_studio_scroll(&mut self, start_y: f32, start: f32, y: f32) {
        let Some((track, thumb)) = self.studio.modal_scrollbar else {
            return;
        };
        let room = (track.h - thumb.h).max(1.0);
        let offset =
            (start + (y - start_y) * self.studio.modal_max_scroll / room).clamp(0.0, self.studio.modal_max_scroll);
        let current = self.studio_scroll_offset();
        self.scroll_studio_dialog(current - offset);
    }
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn options(items: &[(&str, &str)]) -> Vec<Choice> {
    items.iter().map(|(v, l)| Choice::new(*v, *l)).collect()
}

fn matches_filter(filter: &str, values: &[&str]) -> bool {
    values.iter().any(|v| v.to_lowercase().contains(filter))
}

fn optional(value: String) -> Option<Value> {
    (!value.is_empty()).then(|| json!(value))
}

#[cfg(test)]
mod review_regressions {
    use super::*;
    use mdshared_ui::{
        keys::{KeyName, Mods},
        theme::LIGHT,
    };
    use std::time::Instant;

    pub(super) fn app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(dir.path(), dir.path());
        let mut app = App::new(dir.path().join("operator.conf"), LIGHT, Instant::now());
        app.use_local_page_fixtures();
        app.studio.schema = Some(Arc::new(ConfigSchema::bundled().unwrap()));
        app.studio.draft = Some(LocalDraft::open(paths).unwrap());
        (dir, app)
    }

    #[test]
    fn context_worker_service_stages_only_workers_json() {
        let (_dir, mut app) = app();
        let original = app.config().clone();
        app.studio_action(Action::WorkerService(true));
        let draft = app.studio.draft.as_ref().unwrap();
        assert_eq!(draft.workers()["magicContextInJobs"], true);
        assert_eq!(draft.opencode(), &original);
        assert!(draft.is_changed(local::LocalFile::Workers));
        app.studio_action(Action::WorkerService(false));
        let draft = app.studio.draft.as_ref().unwrap();
        assert!(draft.workers().get("magicContextInJobs").is_none());
        assert_eq!(draft.opencode(), &original);
    }

    #[test]
    fn creating_an_agent_from_a_model_stages_an_implementer_with_the_model_name() {
        let (_dir, mut app) = app();
        app.draft_mut().unwrap().opencode_mut()["providers"] = json!({"strata":{"models":{"local-coder":{}}}});
        app.agent_action(Action::Agent(None, Some("strata/local-coder".into()))).unwrap();
        app.submit_studio().unwrap();
        let agent = &app.config()["agents"]["local-coder"];
        assert_eq!(agent["description"], "Implement and verify changes.");
        assert_eq!(agent["permissions"][3]["resource"], "git status *");
        let worker = &app.workers_document()["workers"]["local-coder"];
        assert_eq!(worker["agent"], "local-coder");
        assert!(worker.get("readOnly").is_none());
    }

    #[test]
    fn offering_a_saved_agent_saves_only_the_worker_and_refreshes_the_draft() {
        let _guard = local::SAVE_TEST.lock().unwrap();
        let (_dir, mut app) = app();
        let paths = app.studio.draft.as_ref().unwrap().paths().clone();
        let config = r#"{"agents":{"review":{"description":"Review changes"}}}"#;
        std::fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
        std::fs::write(&paths.opencode, config).unwrap();
        app.install_draft(LocalDraft::open(paths.clone()).unwrap());

        app.agent_action(Action::OfferAgent("review".into())).unwrap();
        let mut jobs = app.take_local_jobs();
        assert_eq!(jobs.len(), 1);
        let Reply::Saved(draft, report) = jobs.pop().unwrap()() else { panic!("expected a worker save") };
        assert!(report.as_ref().unwrap().opencode.is_none());
        app.save_done(draft, report);
        assert!(!app.local_dirty());
        assert_eq!(std::fs::read_to_string(&paths.opencode).unwrap(), config);
        let workers: Value = serde_json::from_slice(&std::fs::read(&paths.workers).unwrap()).unwrap();
        assert_eq!(
            workers["workers"]["review"],
            serde_json::json!({
                "runs": "opencode", "agent": "review", "description": "Review changes"
            })
        );
        app.agent_action(Action::OfferAgent("review".into())).unwrap();
        assert!(app.take_local_jobs().is_empty());
    }

    #[test]
    fn adding_an_agent_to_workers_uses_a_free_name_without_overwriting() {
        let (_dir, mut app) = app();
        let draft = app.draft_mut().unwrap();
        draft.opencode_mut()["agents"] = json!({"review":{"permissions":local::AgentPreset::Reviewer.rules()}});
        let other = json!({"runs":"claude","model":"opus"});
        draft.workers_mut()["workers"] = json!({"review":other});
        app.agent_action(Action::OfferAgent("review".into())).unwrap();
        let workers = &app.studio.draft.as_ref().unwrap().workers()["workers"];
        assert_eq!(workers["review"], other);
        assert_eq!(workers["review-2"]["agent"], "review");
        assert_eq!(workers["review-2"]["readOnly"], true);
    }

    #[test]
    fn offering_an_unsaved_agent_uses_the_standard_save_review() {
        let (_dir, mut app) = app();
        app.draft_mut().unwrap().opencode_mut()["agents"] = serde_json::json!({ "review": {} });
        app.agent_action(Action::OfferAgent("review".into())).unwrap();
        assert!(matches!(app.studio.form.as_ref().unwrap().edit, Edit::ReviewSave));
        assert!(!app.studio.save_busy);
        assert_eq!(local::workers_of_agent(app.studio.draft.as_ref().unwrap().workers(), "review"), ["review"]);
    }

    #[test]
    fn local_confirmations_focus_cancel_and_ignore_enter_even_after_focus_moves() {
        let (_dir, mut app) = app();
        for edit in [
            Edit::BridgeSetup,
            Edit::Restart,
            Edit::AuthTerminal("fixture".into(), true),
            Edit::UndoConnect,
            Edit::UndoPartialSave,
        ] {
            app.open_form(Form::new("Review", edit, "Apply", vec![]));
            assert_eq!(app.studio.keyboard, Some(act(Action::Back)));
            app.studio.keyboard = Some(act(Action::Submit));
            for repeat in [false, true] {
                assert!(app.local_key(&KeyName::Enter, Mods::default(), repeat));
                assert!(app.studio.form.is_some());
                assert!(app.take_local_jobs().is_empty());
            }
            assert!(app.local_key(&KeyName::Space, Mods::default(), true));
            app.close_studio_dialog();
        }
    }

    #[test]
    fn raw_navigation_and_save_can_discard_only_the_buffer_and_close_preserves_modified_forms() {
        let (_dir, mut app) = app();
        app.page = Page::Configuration;
        app.studio_action(Action::ConfigTab(2));
        app.form_area(configuration::RAW, "invalid fixture JSON");
        app.show(Page::Workers);
        assert_eq!(app.page, Page::Configuration);
        assert!(app.resolve_raw_prompt(true).is_err());
        app.close_studio_dialog();
        assert!(app.raw_dirty());
        app.studio.draft.as_mut().unwrap().opencode_mut()["compaction"] = json!({"auto":false});
        app.studio_action(Action::ReviewSave);
        app.resolve_raw_prompt(false).unwrap();
        assert!(!app.raw_dirty());
        assert!(app.studio.draft.as_ref().unwrap().is_changed(local::LocalFile::OpenCode));
        assert!(app.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::ReviewSave)));
        app.close_studio_dialog();
        app.studio_action(Action::Provider(None));
        app.local_field_edited(FieldId::Studio(FIRST_FORM_FIELD));
        assert!(!app.request_local_exit());
        assert!(app.studio.suspended_form.as_ref().is_some_and(|form| form.modified));
        app.close_studio_dialog();
        assert!(app.studio.form.as_ref().is_some_and(|form| form.modified));
    }

    #[test]
    fn exit_waits_for_route_cancellation_and_cleanup_reply() {
        let (_dir, mut app) = app();
        let progress = local::RouteProgress::default();
        app.studio.route.progress = Some(progress.clone());
        app.open_form(Form::new("Test route", Edit::TestRoute, "", vec![]));
        assert!(!app.request_local_exit());
        assert!(!progress.cancelled());
        assert!(!app.local_key(&KeyName::Escape, Mods::default(), false));
        app.close_studio_dialog();
        assert!(!progress.cancelled());
        assert!(!app.request_local_exit());
        app.studio_action(Action::ExitTest);
        assert!(progress.cancelled());
        assert!(!app.take_local_exit());
        app.local_done(Reply::Route(local::RouteReport::default()));
        assert!(app.take_local_exit());
    }

    #[test]
    fn discarding_unapplied_edits_can_finish_close_without_a_save_job() {
        let (_dir, mut app) = app();
        app.studio_action(Action::Provider(None));
        app.local_field_edited(FieldId::Studio(FIRST_FORM_FIELD));
        assert!(!app.request_local_exit());
        app.studio_action(Action::ExitForm);
        assert!(app.take_local_exit());
        assert!(app.take_local_jobs().is_empty());

        app.page = Page::Configuration;
        app.studio_action(Action::ConfigTab(2));
        app.form_area(configuration::RAW, "unapplied fixture");
        assert!(!app.request_local_exit());
        app.studio_action(Action::ExitSave);
        app.studio_action(Action::ResolveRaw(false));
        assert!(app.take_local_exit());
        assert!(app.take_local_jobs().is_empty());
    }
}
