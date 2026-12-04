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

pub enum Reply {
    Open(Result<(LocalDraft, Arc<ConfigSchema>, Option<std::path::PathBuf>), String>),
    Catalog(Result<Vec<CatalogModel>, String>),
    Discovery(String, Value, Result<BackendListing, String>, Option<String>),
    Active(Option<usize>),
    Runtime(Result<String, String>, bool),
    Auth(Result<local::WorkerAuthStatus, String>),
    AuthChanged(Result<(), String>, bool),
    Bridge(local::BridgeStatus),
    SetupBridge(Result<String, String>),
    Disk(u64, Result<Option<LocalDraft>, String>),
    Preflight(u64, Result<(), local::SaveError>),
    Saved(LocalDraft, Result<local::SaveReport, local::SaveError>),
    Discarded(Result<LocalDraft, String>),
    ConnectKeys(u64, Result<model_gateway::panel::KeyList, String>),
    Connected(Result<(LocalDraft, local::ConnectOutcome), local::ConnectFailure>),
    Route(local::RouteReport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    TestRoute(Option<local::RouteTarget>),
    TestPath(usize),
    CancelRoute,
    ViewTestJob,
    ViewTestRun,
    ViewTestKey,
    Connect,
    ConnectBack,
    ConnectAll(bool),
    Load,
    ReviewSave,
    DiscardDraft,
    CompareDisk,
    ExitSave,
    ExitDiscard,
    DefaultModel,
    DefaultAgent,
    Agent(Option<String>, Option<String>),
    SelectAgent(String),
    ToggleAgent(String),
    DeleteAgent(String),
    AgentMenu(String),
    OfferAgent(String),
    OpenAgentWorker(String),
    ImportAgents,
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
    Worker(Option<String>),
    WorkerMenu(String),
    SelectWorker(String),
    DeleteWorker(String),
    ToggleWorker(String),
    DefaultWorker,
    Starters,
    SaveImportedWorkers,
    OpenWorkerAgent(String),
    OpenBridge,
    ToggleSignIns,
    CheckSignIns,
    CheckBridge,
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
    OpenWorker,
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
    Check(String, usize),
    Buttons(Vec<(&'static str, Action)>),
    Changes(Vec<local::FieldDifference>),
    Steps(usize),
    ConnectModels(Vec<String>),
    SelectionCount(&'static str),
    Facts(Vec<(&'static str, String)>),
    RoutePaths(usize, Option<local::RouteReport>),
    RouteStages(Vec<local::RouteStage>),
}

#[derive(Clone)]
enum Edit {
    TestRoute,
    Connect,
    ReviewSave,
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
    DeleteWorker(String),
    AuthKey(String),
    AuthTerminal(String, bool),
    BridgeSetup,
}

struct Form {
    title: String,
    edit: Edit,
    rows: Vec<Row>,
    yes: &'static str,
    allowed: bool,
    required: Vec<u16>,
    marked: BTreeSet<usize>,
    flags: BTreeSet<u16>,
    error: Option<String>,
    scroll: f32,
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
            marked: BTreeSet::new(),
            flags: BTreeSet::new(),
            error: None,
            scroll: 0.0,
        }
    }

    fn flag(&self, n: u16) -> bool {
        self.flags.contains(&n)
    }
}

const FILTER: u16 = 0;
const PICK_FILTER: u16 = 1;
const FIRST_FORM_FIELD: u16 = 10;

#[derive(Default)]
pub struct Studio {
    route: routes::TestDialog,
    route_pending: bool,
    wizard: connect::Wizard,
    pub draft: Option<LocalDraft>,
    pub schema: Option<Arc<ConfigSchema>>,
    pub catalog: Vec<CatalogModel>,
    pub agent: Option<String>,
    pub worker: Option<String>,
    pub config_tab: usize,
    schema_scope: SchemaScope,
    schema_path: String,
    raw: Option<local::RawConfig>,
    raw_message: Option<String>,
    raw_error: bool,
    runtime_busy: bool,
    restart_required: bool,
    pub auth: Option<local::WorkerAuthStatus>,
    pub bridge: Option<local::BridgeStatus>,
    bridge_busy: bool,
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
    discoveries: BTreeMap<String, (Value, Result<usize, String>)>,
    discovering: BTreeSet<String>,
    sync: Option<SyncPlan>,
    form: Option<Form>,
    picker: Option<Picker>,
    pub modal_view: mdshared_ui::gfx::Rect,
    pub modal_max_scroll: f32,
    pub areas: BTreeMap<u16, TextArea>,
    pub area_rects: BTreeMap<u16, Area>,
    pub area_focus: Option<u16>,
    save_busy: bool,
    preview_gen: u64,
    disk_gen: u64,
    watching: bool,
    external: Option<LocalDraft>,
    rebase_snapshot: Option<LocalDraft>,
    external_error: Option<String>,
    exit_after_save: bool,
    exit_ready: bool,
}

pub fn is_local_page(page: Page) -> bool {
    matches!(page, Page::Models | Page::Agents | Page::Configuration | Page::Workers | Page::Bridge)
}

impl App {
    pub fn take_local_jobs(&mut self) -> Vec<Task> {
        std::mem::take(&mut self.studio.tasks)
    }

    pub fn load_studio_page(&mut self) {
        if !is_local_page(self.page) {
            return;
        }
        if self.studio.draft.is_none() && !self.studio.opening && self.studio.error.is_none() {
            self.open_local();
        }
        if self.page == Page::Bridge && self.studio.bridge.is_none() {
            self.check_bridge();
        }
        if matches!(self.page, Page::Models | Page::Agents) && !self.studio.catalog_started {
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
            Reply::Discovery(id, provider, result, twin) => self.discovery_done(id, provider, result, twin),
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
            Reply::Disk(generation, result) => self.disk_done(generation, result),
            Reply::Preflight(generation, result) => self.preflight_done(generation, result),
            Reply::Saved(draft, result) => self.save_done(draft, result),
            Reply::Discarded(result) => self.discard_done(result),
            Reply::ConnectKeys(generation, result) => self.connect_keys_done(generation, result),
            Reply::Connected(result) => self.connected(result),
            Reply::Route(report) => self.route_done(report),
            Reply::SetupBridge(result) => match result {
                Ok(message) => {
                    self.studio.bridge_started = true;
                    self.toast(message, Level::Good);
                }
                Err(error) => self.toast(error, Level::Bad),
            },
        }
    }

    pub fn local_nav(&mut self) {
        self.fields.remove(&FieldId::Studio(FILTER));
        self.studio.area_focus = None;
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
        self.studio.form = Some(form);
        self.studio.picker = None;
        self.dialog = Some(Dialog::Local);
        self.focus = None;
    }

    fn begin_form(&mut self) {
        self.studio.areas.retain(|n, _| *n < FIRST_FORM_FIELD);
        self.studio.area_focus = None;
        self.fields.retain(|id, _| !matches!(id, FieldId::Studio(n) if *n >= FIRST_FORM_FIELD));
    }

    pub fn close_studio_dialog(&mut self) {
        if self.studio.save_busy {
            return;
        }
        if self.studio.picker.take().is_some() && self.studio.form.is_some() {
            self.focus = None;
            return;
        }
        self.studio.form = None;
        self.begin_form();
        self.dialog = None;
        self.focus = None;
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
        self.form_input(PICK_FILTER, "", false);
        self.studio.picker = Some(Picker { title: title.into(), choices, destination, scroll: 0.0 });
        self.dialog = Some(Dialog::Local);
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
        let result = match action {
            action @ (Action::Connect | Action::ConnectBack | Action::ConnectAll(_)) => self.connection_action(action),
            action @ (Action::ReviewSave | Action::DiscardDraft | Action::CompareDisk) => self.save_action(action),
            Action::ExitSave => self.review_for_exit(true),
            Action::ExitDiscard => self.review_for_exit(false),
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
                    "Default model",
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
                    if !form.flags.remove(&n) {
                        form.flags.insert(n);
                    }
                }
                self.refresh_model_form();
                self.refresh_agent_form();
                Ok(())
            }
            Action::Mark(i) => {
                if let Some(form) = &mut self.studio.form {
                    if !form.marked.remove(&i) {
                        form.marked.insert(i);
                    }
                }
                self.refresh_model_form();
                Ok(())
            }
            Action::MarkAll(on) => {
                if let Some(form) = &mut self.studio.form {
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
            | Action::SelectAgent(_)
            | Action::ToggleAgent(_)
            | Action::DeleteAgent(_)
            | Action::AgentMenu(_)
            | Action::OfferAgent(_)
            | Action::OpenAgentWorker(_)
            | Action::ImportAgents) => self.agent_action(action),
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
            | Action::InspectRestart) => self.configuration_action(action),
            action @ (Action::Worker(_)
            | Action::WorkerMenu(_)
            | Action::SelectWorker(_)
            | Action::DeleteWorker(_)
            | Action::ToggleWorker(_)
            | Action::DefaultWorker
            | Action::Starters
            | Action::SaveImportedWorkers
            | Action::OpenWorkerAgent(_)
            | Action::OpenBridge
            | Action::ToggleSignIns
            | Action::CheckSignIns
            | Action::ViewManagedKey
            | Action::AuthTerminal(..)
            | Action::AuthKey(_)) => self.workers_action(action),
            action @ (Action::CheckBridge | Action::BridgeSetup) => self.bridge_action(action),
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
        let Some(picker) = self.studio.picker.take() else { return Ok(()) };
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
            PickTarget::OpenWorker => {
                self.studio.worker = Some(choice.value.clone());
                self.close_studio_dialog();
                self.show(Page::Workers);
            }
            PickTarget::DefaultModel => {
                let draft = self.studio.draft.as_mut().ok_or("Load OpenCode configuration first.")?;
                local::set_default_model(draft.opencode_mut(), &local::ModelRef::parse(&json!(choice.value)));
                self.close_studio_dialog();
            }
            PickTarget::Field(n) => {
                self.set_field_text(FieldId::Studio(n), &choice.value);
                self.model_form_choice(n, &choice.value);
                self.worker_form_choice(n);
                self.route_form_choice(n, &choice.value);
            }
        }
        Ok(())
    }

    fn submit_studio(&mut self) -> Result<(), String> {
        if self.studio.picker.is_some() {
            return Ok(());
        }
        let Some(form) = self.studio.form.take() else { return Ok(()) };
        if form.yes.is_empty() || !form.allowed || form.required.iter().any(|n| self.input(*n).is_empty()) {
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
            Edit::ReviewSave | Edit::DiscardDraft | Edit::Rebase => self.submit_save_form(&form),
            Edit::Agent(..) | Edit::DeleteAgent(_) | Edit::ImportAgents => self.submit_agent_form(&form),
            Edit::SchemaValue(_)
            | Edit::SchemaAdd(_)
            | Edit::SchemaCustom(_)
            | Edit::SchemaRemove(_)
            | Edit::SchemaBranch(_)
            | Edit::Restart => self.submit_configuration_form(&form),
            Edit::Worker(_) | Edit::DeleteWorker(_) | Edit::AuthKey(_) | Edit::AuthTerminal(..) => {
                self.submit_worker_form(&form)
            }
            Edit::BridgeSetup => {
                self.submit_bridge_form();
                Ok(())
            }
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
