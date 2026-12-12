use super::view::View;
use super::{act, matches_filter, optional, options, string, Action, Choice, Edit, Form, Reply, Row};
use crate::app::{App, FieldId, Page};
use crate::local::{self, BackendKind, BackendListing, LocalDraft, ModelRef, Reasoning, ReasoningMode, SyncSelection};
use crate::ui::{self, Cell, Col, Level};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Rect},
};
use serde_json::{json, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ID: u16 = 10;
const NAME: u16 = 11;
const URL: u16 = 12;
const PRESET: u16 = 13;
const AUTH: u16 = 14;
const KEY: u16 = 15;
const LIMITS: [(&str, u16); 3] = [("context", 16), ("output", 17), ("input", 18)];
const TEMP: u16 = 19;
const SERVER: u16 = 20;
const TOOLS: u16 = 21;
const VISION: u16 = 22;
const REASON: u16 = 23;
const ENABLED: u16 = 24;
const DEFAULT: u16 = 25;
const EFFORT: u16 = 26;

impl App {
    pub(super) fn paint_models(&mut self, v: &mut View) {
        v.head(
            "Models & providers",
            "Gateway catalog and configured OpenCode providers",
            &[self.connect_action_button(), ("Add provider", Kind::Secondary, Some(Action::Provider(None)))],
        );
        let default = local::default_model(self.config());
        let value = default.format();
        let filter = self.studio_toolbar(
            v,
            "OpenCode default model",
            if value.is_empty() { "Let OpenCode choose" } else { &value },
            Action::DefaultModel,
        );
        if self.studio.wizard.receipt.as_ref().is_some_and(|r| r.revocation_pending) {
            v.notice(
                "Revocation pending for the previously connected key.",
                Level::Warn,
                Some(("Retry revocation", Action::UndoConnect)),
            );
        } else if self.studio.wizard.receipt.is_some() {
            v.notice(
                "A gateway connection receipt is available.",
                Level::Plain,
                Some(("Undo connection", Action::UndoConnect)),
            );
        }
        let providers = local::providers(self.config());
        let mut found = self.paint_gateway_catalog(v, &filter, &providers);
        for p in &providers {
            let header = matches_filter(&filter, &[p.id, p.name]);
            let models: Vec<_> =
                p.models.iter().filter(|m| header || matches_filter(&filter, &[m.id, m.name, m.server_id])).collect();
            if !header && models.is_empty() {
                continue;
            }
            found = true;
            self.paint_provider(v, p, &models, &default.base());
        }
        if !found && !filter.is_empty() {
            self.no_filter_matches(v, &filter);
        }
        if providers.is_empty() && filter.is_empty() {
            v.notice("No providers configured. Connect your home gateway or add a model server.", Level::Plain, None);
        }
        if self.studio.catalog_error.is_some() {
            v.text("OpenCode’s live catalog is unavailable. Showing models from this file.", Level::Warn);
        }
    }

    fn paint_gateway_catalog(&self, v: &mut View, filter: &str, providers: &[local::ProviderView<'_>]) -> bool {
        let collapsed = self.studio.collapsed.contains("");
        self.provider_heading(v, "Gateway catalog", "", collapsed);
        v.p.text(
            Face::Ui,
            12.5,
            v.x + 170.0,
            v.y + 15.0,
            "Owner measurements · gateway status",
            v.ui.pal.muted,
            v.w - 180.0,
        );
        v.y += 34.0;
        let Some(gateway) = self.running() else {
            if !collapsed {
                v.text("Connect to the gateway to read its model catalog.", Level::Plain);
            }
            return false;
        };
        let wide = v.w >= 650.0;
        let mut cols = vec![Col::new("ID", 1.2)];
        if wide {
            cols.push(Col::new("Backend", 1.5));
        }
        cols.extend([Col::num("Measured context", 1.1), Col::num("Output", 0.78), Col::new("Configured", 0.8)]);
        let rows: Vec<_> = gateway
            .models
            .iter()
            .filter_map(|id| {
                let backend = if id.starts_with("gpt-") { "Codex · ChatGPT login" } else { "Claude Code" };
                if !matches_filter(filter, &[id, backend]) {
                    return None;
                }
                let limits = local::gateway_limits(id);
                let configured = providers.iter().any(|p| p.models.iter().any(|m| m.server_id == id));
                let mut row = vec![Cell::Mono(id.clone())];
                if wide {
                    row.push(Cell::Text(backend.into()));
                }
                row.extend([
                    Cell::Text(limits.map_or("Unknown".into(), |l| tokens(Some(l.context)))),
                    Cell::Text(tokens(limits.map(|l| l.output))),
                    if configured { Cell::Chips(vec![("Yes".into(), Level::Good)]) } else { Cell::Text("No".into()) },
                ]);
                Some(row)
            })
            .collect();
        let found = !rows.is_empty();
        if !collapsed && (found || filter.is_empty()) {
            v.y += ui::table(v.ui, v.p, v.x, v.y, v.w, &cols, rows, "No models reported.") + 14.0;
        }
        found
    }

    fn provider_heading(&self, v: &mut View, label: &str, id: &str, collapsed: bool) -> f32 {
        let max = 160.0;
        let width = v.p.measure(Face::Semibold, 14.5, label).min(max);
        let pal = v.ui.pal;
        v.p.icon(
            if collapsed { mdshared_ui::glyph::RIGHT } else { mdshared_ui::glyph::DOWN },
            12.0,
            v.x + 7.0,
            v.y + 14.0,
            pal.muted,
        );
        v.p.text(Face::Semibold, 14.5, v.x + 22.0, v.y + 15.0, label, pal.text, max);
        v.ui.hit(Rect::new(v.x, v.y, width + 24.0, 28.0), act(Action::Collapse(id.into())));
        width + 30.0
    }

    fn paint_provider(
        &self,
        v: &mut View,
        p: &local::ProviderView<'_>,
        models: &[&local::ModelView<'_>],
        default: &str,
    ) {
        let id = p.id;
        let collapsed = self.studio.collapsed.contains(id);
        let reading = self.studio.discovering.contains(id);
        v.y += 4.0;
        let edge = v.right_buttons(
            v.y - 2.0,
            &[
                (
                    if reading { "Reading…" } else { "Sync models" },
                    Kind::Secondary,
                    (!reading && p.base_url.is_some_and(local::valid_endpoint)).then(|| Action::Discover(id.into())),
                ),
                ("Add model", Kind::Secondary, Some(Action::Model(id.into(), None))),
                ("…", Kind::Secondary, Some(Action::ProviderMenu(id.into()))),
            ],
        );
        let heading = self.provider_heading(v, p.name, id, collapsed);
        let narrow = v.w < 740.0;
        let endpoint = local::display_endpoint(p.base_url.unwrap_or(""));
        let info = format!("{id} · {endpoint}");
        let (x, y, w) = if narrow {
            (v.x + 22.0, v.y + 43.0, v.w - 22.0)
        } else {
            (v.x + heading, v.y + 15.0, edge - v.x - heading - 8.0)
        };
        v.p.text(Face::Mono, 12.5, x, y, &info, v.ui.pal.text, w);
        let end = v.p.measure(Face::Mono, 12.5, &info) + 12.0;
        let mut status_line = 0.0;
        if let Some(observed) =
            self.studio.discoveries.get(id).filter(|seen| seen.provider == self.config()["providers"][id])
        {
            let (label, level) = probe_label(&observed.status, observed.at);
            if end + ui::chip_width(v.p, &label) < w {
                v.ui.chip(v.p, x + end, y, &label, level);
            } else {
                status_line = 24.0;
                v.ui.chip(v.p, x, y + 22.0, &label, level);
            }
        }
        v.y += if narrow { 62.0 } else { 38.0 };
        v.y += status_line;
        if collapsed {
            return;
        }
        let cols = [
            Col::new("Model", 2.4),
            Col::num("Context", 1.0),
            Col::num("Output", 1.0),
            Col::fixed("Enabled", 75.0),
            Col::fixed("Use as default", 100.0),
            Col::fixed("Actions", if narrow { 110.0 } else { 237.0 }),
        ];
        let rows = models
            .iter()
            .map(|m| {
                let mut buttons = vec![
                    ("Edit".into(), Kind::Secondary, Some(act(Action::Model(id.into(), Some(m.id.into()))))),
                    (
                        "Test".into(),
                        Kind::Secondary,
                        (m.enabled && p.enabled && !self.local_dirty())
                            .then(|| act(Action::TestRoute(Some(local::RouteTarget::Gateway(id.into(), m.id.into()))))),
                    ),
                ];
                if !narrow {
                    buttons.push((
                        "Create agent".into(),
                        Kind::Secondary,
                        (m.enabled && p.enabled).then(|| act(Action::Agent(None, Some(format!("{id}/{}", m.id))))),
                    ));
                }
                vec![
                    Cell::Mono(m.id.into()),
                    Cell::Text(tokens(m.context)),
                    Cell::Text(tokens(m.output)),
                    Cell::Switch(m.enabled, Some(act(Action::ToggleModel(id.into(), m.id.into())))),
                    Cell::Radio(
                        default == format!("{id}/{}", m.id),
                        (m.enabled && p.enabled).then(|| act(Action::UseModel(id.into(), m.id.into()))),
                    ),
                    Cell::Buttons(buttons),
                ]
            })
            .collect();
        v.y += ui::table(
            v.ui,
            v.p,
            v.x,
            v.y,
            v.w,
            &cols,
            rows,
            "No models here. Sync with the server or add a model by ID.",
        ) + 10.0;
    }

    pub(super) fn draft_mut(&mut self) -> Result<&mut LocalDraft, String> {
        if self.studio.bridge_started {
            return Err("Wait for bridge setup to finish and reload the local files.".into());
        }
        self.studio.draft.as_mut().ok_or_else(|| "Load local configuration first.".into())
    }

    pub(super) fn models_action(&mut self, action: Action) -> Result<(), String> {
        match action {
            Action::Collapse(id) => {
                if !self.studio.collapsed.remove(&id) {
                    self.studio.collapsed.insert(id);
                }
            }
            Action::Provider(id) => self.provider_form(id),
            Action::ProviderMenu(id) => {
                self.begin_form();
                self.open_form(Form::new(
                    format!("Provider · {id}"),
                    Edit::ProviderMenu,
                    "",
                    vec![Row::Buttons(vec![
                        ("Edit provider", Action::Provider(Some(id.clone()))),
                        ("All fields", Action::SchemaOpen(super::SchemaScope::Provider(id.clone()))),
                        ("Delete provider", Action::Delete(id, None)),
                    ])],
                ));
            }
            Action::Model(pid, mid) => self.model_form(pid, mid),
            Action::Duplicate(pid, mid) => {
                let id = local::duplicate_model(self.draft_mut()?.opencode_mut(), &pid, &mid)?;
                self.model_form(pid, Some(id));
            }
            Action::Delete(pid, mid) => {
                let draft = self.draft_mut()?;
                let refs = local::model_references(draft, &pid, mid.as_deref());
                let mut rows =
                    vec![Row::Text(format!("Remove {} from the OpenCode draft.", mid.as_deref().unwrap_or(&pid)))];
                if !refs.is_empty() {
                    rows.push(Row::Heading("References to clear".into()));
                    rows.extend(refs.into_iter().map(|r| Row::Text(format!("{} · {}", r.owner, r.target.format()))));
                    rows.push(Row::Text("Affected agents and workers will use their default model selection.".into()));
                }
                self.begin_form();
                self.open_form(Form::new(
                    "Remove configuration item",
                    Edit::Delete(pid, mid),
                    "Remove from draft",
                    rows,
                ));
            }
            Action::ToggleModel(pid, mid) => {
                let model = &mut self.draft_mut()?.opencode_mut()["providers"][&pid]["models"][&mid];
                let disabled = model["disabled"] != true;
                local::set_path(model, &["disabled"], disabled.then(|| json!(true)));
            }
            Action::UseModel(provider, model) => local::set_default_model(
                self.draft_mut()?.opencode_mut(),
                &ModelRef { provider, model, ..Default::default() },
            ),
            Action::Discover(id) => self.discover(id)?,
            _ => {}
        }
        Ok(())
    }

    fn provider_form(&mut self, previous: Option<String>) {
        let p = previous.as_ref().map_or(Value::Null, |id| self.config()["providers"][id].clone());
        let preset = &local::BACKEND_PRESETS[0];
        let adding = previous.is_none();
        let id = previous.clone().unwrap_or_else(|| self.free_provider_id(preset.id));
        self.begin_form();
        for (n, value) in [
            (ID, id.as_str()),
            (NAME, if adding { preset.name } else { string(&p["name"]) }),
            (URL, if adding { preset.url } else { string(&p["settings"]["baseURL"]) }),
            (PRESET, preset.key),
            (AUTH, if adding { "none" } else { "keep" }),
        ] {
            self.form_input(n, value, false);
        }
        self.form_input(KEY, "", true);
        let mut rows = vec![];
        if adding {
            rows.push(Row::Choice(
                "Preset",
                PRESET,
                local::BACKEND_PRESETS.iter().map(|p| Choice::new(p.key, p.label)).collect(),
            ));
        }
        rows.extend([
            Row::Input("Provider ID", ID),
            Row::Input("Name", NAME),
            Row::Input("Server URL", URL),
            Row::Choice(
                "Credential",
                AUTH,
                options(&[
                    ("keep", "Keep current"),
                    ("none", "None"),
                    ("reference", "Reference"),
                    ("replace", "Replace"),
                ]),
            ),
            Row::Input("Key or reference", KEY),
            Row::Text("OpenCode supports {env:NAME} and {file:PATH} references.".into()),
        ]);
        let mut form = Form::new(
            if adding { "Add provider" } else { "Edit provider" },
            Edit::Provider(previous),
            if adding { "Add to draft" } else { "Apply to draft" },
            rows,
        );
        form.required = vec![ID, URL];
        self.open_form(form);
    }

    fn free_provider_id(&self, base: &str) -> String {
        self.config()["providers"].as_object().map_or_else(|| base.into(), |table| local::free_id(base, table))
    }

    fn model_form(&mut self, pid: String, mid: Option<String>) {
        let m = mid.as_ref().map_or(Value::Null, |id| self.config()["providers"][&pid]["models"][id].clone());
        let r = Reasoning::of(&m);
        let mode = match r.mode {
            ReasoningMode::Auto => "auto",
            ReasoningMode::Off => "off",
            ReasoningMode::On => "on",
        };
        let current = local::default_model(self.config()).base();
        self.begin_form();
        for (n, value) in [
            (ID, mid.as_deref().unwrap_or("")),
            (NAME, string(&m["name"])),
            (SERVER, string(&m["modelID"])),
            (REASON, mode),
            (EFFORT, &r.default),
        ] {
            self.form_input(n, value, false);
        }
        for (key, n) in LIMITS {
            self.form_input(n, &local::format_tokens(m["limit"][key].as_u64()), false);
        }
        self.form_input(
            TEMP,
            &m["settings"]["temperature"].as_f64().map_or_else(String::new, |n| n.to_string()),
            false,
        );
        let mut form = Form::new(
            if mid.is_some() { "Edit model" } else { "Add model" },
            Edit::Model(pid, mid),
            "Apply to draft",
            vec![],
        );
        form.required = vec![ID];
        let Edit::Model(pid, mid) = &form.edit else { unreachable!() };
        form.flags = [
            (TOOLS, m["capabilities"]["tools"].as_bool().unwrap_or(mid.is_none())),
            (VISION, local::has_vision(&m)),
            (ENABLED, m["disabled"] != true),
            (DEFAULT, mid.as_ref().is_some_and(|id| current == format!("{pid}/{id}"))),
        ]
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect();
        form.marked = local::EFFORTS
            .iter()
            .enumerate()
            .filter_map(|(i, e)| r.levels.iter().any(|l| l == e).then_some(i))
            .collect();
        self.open_form(form);
        self.refresh_model_form();
    }

    pub(super) fn model_form_choice(&mut self, n: u16, value: &str) {
        if n == PRESET && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::Provider(None))) {
            if let Some(p) = local::BACKEND_PRESETS.iter().find(|p| p.key == value) {
                let id = self.free_provider_id(p.id);
                for (field, value) in [(ID, id.as_str()), (NAME, p.name), (URL, p.url)] {
                    self.set_field_text(FieldId::Studio(field), value);
                }
            }
        }
        if n == REASON && value == "on" {
            if let Some(form) = self.studio.form.as_mut().filter(|f| matches!(f.edit, Edit::Model(..))) {
                if form.marked.is_empty() {
                    form.marked.extend(2..=4);
                }
            }
        }
        self.refresh_model_form();
    }

    pub(super) fn refresh_model_form(&mut self) {
        let mode = self.input(REASON);
        let Some(form) = &mut self.studio.form else {
            return;
        };
        let Edit::Model(pid, mid) = &form.edit else {
            return;
        };
        let mut rows = vec![
            Row::Input("Model ID", ID),
            Row::Input("Display name", NAME),
            Row::Input("Server model ID", SERVER),
            Row::Input("Context", 16),
            Row::Input("Max output", 17),
            Row::Input("Max input", 18),
            Row::Input("Temperature", TEMP),
            Row::Toggle("Tools", TOOLS),
            Row::Toggle("Vision", VISION),
            Row::Choice("Reasoning", REASON, options(&[("auto", "Auto"), ("off", "Off"), ("on", "On")])),
        ];
        if mode == "on" {
            rows.push(Row::Heading("Effort levels".into()));
            rows.extend(local::EFFORTS.iter().enumerate().map(|(i, e)| Row::Check((*e).into(), i)));
            let mut choices = vec![Choice::new("", "Server default")];
            choices.extend(
                local::EFFORTS
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| form.marked.contains(i))
                    .map(|(_, e)| Choice::new(*e, *e)),
            );
            rows.push(Row::Choice("Default effort", EFFORT, choices));
        }
        rows.push(Row::Toggle("Enabled", ENABLED));
        if form.flag(ENABLED) {
            rows.push(Row::Toggle("Use as default", DEFAULT));
        }
        if let Some(mid) = mid {
            rows.push(Row::Buttons(vec![
                ("Duplicate", Action::Duplicate(pid.clone(), mid.clone())),
                ("All fields", Action::SchemaOpen(super::SchemaScope::Model(pid.clone(), mid.clone()))),
                ("Create agent", Action::Agent(None, Some(format!("{pid}/{mid}")))),
                ("Delete model", Action::Delete(pid.clone(), Some(mid.clone()))),
            ]));
        }
        form.rows = rows;
    }

    pub(super) fn submit_model_form(&mut self, form: &Form) -> Result<(), String> {
        match &form.edit {
            Edit::Provider(previous) => {
                let (id, name, url) = (self.input(ID), self.input(NAME), self.input(URL));
                let key = zeroize::Zeroizing::new(self.input(KEY));
                let credential = match self.input(AUTH).as_str() {
                    "keep" => None,
                    "none" => Some(None),
                    "replace" if !key.is_empty() => Some(Some(key.as_str())),
                    "reference" if (key.starts_with("{env:") || key.starts_with("{file:")) && key.ends_with('}') => {
                        Some(Some(key.as_str()))
                    }
                    _ => return Err("Enter a key or an OpenCode credential reference.".into()),
                };
                let d = self.draft_mut()?;
                local::edit_provider(d.opencode_mut(), previous.as_deref(), &id, &name, &url, credential)?;
                if let Some(old) = previous.as_deref().filter(|old| *old != id) {
                    local::rewrite_model_refs(d, old, None, Some((&id, None)));
                }
                if previous.is_none() {
                    self.discover(id)?;
                }
            }
            Edit::Model(pid, previous) => {
                let id = self.input(ID);
                let (name, server) = (optional(self.input(NAME)), optional(self.input(SERVER)));
                let limits = LIMITS
                    .into_iter()
                    .map(|(k, n)| local::checked_token_count(&self.input(n)).map(|v| (k, v)))
                    .collect::<Result<Vec<_>, _>>()?;
                let temp = self.input(TEMP);
                let temp = if temp.is_empty() {
                    None
                } else {
                    Some(json!(temp
                        .parse::<f64>()
                        .ok()
                        .filter(|n| (0.0..=2.0).contains(n))
                        .ok_or("Temperature must be between 0 and 2.")?))
                };
                let reasoning = Reasoning {
                    mode: match self.input(REASON).as_str() {
                        "on" => ReasoningMode::On,
                        "off" => ReasoningMode::Off,
                        _ => ReasoningMode::Auto,
                    },
                    levels: local::EFFORTS
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| form.marked.contains(i))
                        .map(|(_, e)| (*e).into())
                        .collect(),
                    default: self.input(EFFORT),
                };
                let d = self.draft_mut()?;
                let c = d.opencode_mut();
                if let Some(old) = previous {
                    local::rename_model(c, pid, old, &id)?;
                } else {
                    local::add_model(c, pid, &id)?;
                }
                let m = &mut c["providers"][pid]["models"][&id];
                local::set_path(m, &["name"], name);
                if server.is_some() || previous.as_ref().is_none_or(|old| old == &id) {
                    local::set_path(m, &["modelID"], server);
                }
                for (k, value) in limits {
                    local::set_path(m, &["limit", k], value);
                }
                local::set_path(m, &["settings", "temperature"], temp);
                local::set_path(m, &["disabled"], (!form.flag(ENABLED)).then(|| json!(true)));
                if m["capabilities"]["tools"].is_boolean() || form.flag(TOOLS) {
                    local::set_path(m, &["capabilities", "tools"], Some(json!(form.flag(TOOLS))));
                }
                if local::has_vision(m) != form.flag(VISION) {
                    local::set_vision(m, form.flag(VISION));
                }
                if Reasoning::of(m) != reasoning {
                    reasoning.apply(m);
                }
                let current = local::default_model(c);
                if form.flag(DEFAULT) && form.flag(ENABLED) && current.base() != format!("{pid}/{id}") {
                    local::set_default_model(
                        c,
                        &ModelRef { provider: pid.clone(), model: id.clone(), ..Default::default() },
                    );
                } else if !form.flag(DEFAULT) && current.base() == format!("{pid}/{id}") {
                    local::set_default_model(c, &ModelRef::default());
                }
                if let Some(old) = previous.as_deref().filter(|old| *old != id) {
                    local::rewrite_model_refs(d, pid, Some(old), Some((pid, Some(&id))));
                }
            }
            Edit::Delete(pid, mid) => {
                let d = self.draft_mut()?;
                local::rewrite_model_refs(d, pid, mid.as_deref(), None);
                if let Some(mid) = mid {
                    local::delete_model(d.opencode_mut(), pid, mid);
                } else {
                    local::delete_provider(d.opencode_mut(), pid);
                }
            }
            Edit::Sync(pid) => {
                let plan = self.studio.sync.as_ref().ok_or("Refresh the model list first.")?;
                let count = plan.add.len();
                let selection = SyncSelection {
                    add: plan
                        .add
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| form.marked.contains(i))
                        .map(|(_, m)| m.id.clone())
                        .collect(),
                    update: plan
                        .update
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| form.marked.contains(&(count + i)))
                        .map(|(_, m)| m.id.clone())
                        .collect(),
                    remove: plan
                        .missing
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| form.marked.contains(&(count + plan.update.len() + i)))
                        .map(|(_, m)| m.clone())
                        .collect(),
                };
                let d = self.studio.draft.as_mut().ok_or("Load configuration first.")?;
                local::sync_provider(d.opencode_mut(), pid, plan, &selection)?;
                for mid in &selection.remove {
                    local::rewrite_model_refs(d, pid, Some(mid), None);
                }
            }
            Edit::Twin(id, url) => {
                local::change_provider_endpoint(&mut self.draft_mut()?.opencode_mut()["providers"][id], url)?;
                self.discover(id.clone())?;
            }
            Edit::ProviderMenu => {}
            _ => unreachable!(),
        }
        Ok(())
    }

    fn discover(&mut self, id: String) -> Result<(), String> {
        let p = self.config()["providers"][&id].clone();
        if !p.is_object() {
            return Err("Provider not found.".into());
        }
        if self.studio.discovering.insert(id.clone()) {
            self.studio.tasks.push(Box::new(move || {
                let result = local::list_backend(&p, None);
                let twin = result.as_ref().err().filter(|e| e.unreachable).and_then(|_| local::find_local_twin(&p));
                Reply::Discovery(id, p, result.map_err(|e| e.to_string()), twin)
            }));
        }
        Ok(())
    }

    pub(super) fn probe_providers(&mut self) {
        if self.studio.fixture_no_probes {
            return;
        }
        let Some(draft) = &self.studio.draft else {
            return;
        };
        let Some(providers) = draft.opencode()["providers"].as_object() else {
            return;
        };
        for (id, provider) in providers {
            if self
                .studio
                .discoveries
                .get(id)
                .is_some_and(|seen| &seen.provider == provider && seen.received.elapsed() < Duration::from_secs(30))
                || !self.studio.probing.insert(id.clone())
            {
                continue;
            }
            let (id, provider) = (id.clone(), provider.clone());
            self.studio.tasks.push(Box::new(move || {
                let status = local::probe_backend(&provider);
                Reply::ProviderProbe(id, provider, status, SystemTime::now())
            }));
        }
    }

    pub(super) fn provider_probe_done(
        &mut self,
        id: String,
        provider: Value,
        status: local::BackendProbe,
        at: SystemTime,
    ) {
        self.studio.probing.remove(&id);
        if self.config()["providers"][&id] == provider {
            self.studio.discoveries.insert(id, ProviderObservation { provider, status, received: Instant::now(), at });
        }
    }

    #[doc(hidden)]
    pub fn use_local_page_fixtures(&mut self) {
        self.studio.fixture_no_probes = true;
    }

    pub(super) fn discovery_done(
        &mut self,
        id: String,
        p: Value,
        result: Result<BackendListing, String>,
        twin: Option<String>,
    ) {
        self.studio.discovering.remove(&id);
        if self.config()["providers"][&id] != p {
            return;
        }
        let at = SystemTime::now();
        let status = result.as_ref().map(local::BackendProbe::from_listing).unwrap_or(local::BackendProbe::Offline);
        let (observed, _) = probe_label(&status, at);
        self.provider_probe_done(id.clone(), p.clone(), status, at);
        if self.page != Page::Models || self.dialog.is_some() {
            return;
        }
        let listing = match result {
            Ok(v) => v,
            Err(e) => {
                if let Some(twin) = twin {
                    self.begin_form();
                    self.open_form(Form::new(
                        "Server not reachable",
                        Edit::Twin(id, twin.clone()),
                        "Use this PC’s server",
                        vec![Row::Text(e), Row::Text(format!("The same server type answered at {twin}.")),
                            Row::Text("The new origin will be checked without the previous credential or sensitive headers. Review any new credential in Edit provider.".into())],
                    ));
                } else {
                    self.toast(e, Level::Bad);
                }
                return;
            }
        };
        let plan = local::plan_sync(&p["models"], &listing.models);
        let source = match listing.kind {
            BackendKind::LmStudio => "LM Studio",
            BackendKind::OpenAiCompatible => "OpenAI-compatible /models",
        };
        let mut rows = vec![Row::Text(format!("{source} · {observed}"))];
        if !plan.add.is_empty() {
            rows.push(Row::Heading("New".into()));
            rows.extend(
                plan.add
                    .iter()
                    .enumerate()
                    .map(|(i, m)| Row::Check(format!("{} · {} context", m.id, tokens(m.context)), i)),
            );
        }
        if plan.update.iter().any(|m| m.changed()) {
            rows.push(Row::Heading("Changed".into()));
            for (i, m) in plan.update.iter().enumerate().filter(|(_, m)| m.changed()) {
                let mut changes = vec![];
                if let Some((a, b)) = m.context {
                    changes.push(format!("Context {} → {}", tokens(a), tokens(Some(b))));
                }
                if let Some((a, b)) = m.vision {
                    changes.push(format!("Vision {a} → {b}"));
                }
                if let Some((a, b)) = m.tools {
                    changes.push(format!("Tools {a:?} → {b}"));
                }
                rows.push(Row::Check(format!("{} · {}", m.id, changes.join(" · ")), plan.add.len() + i));
            }
        }
        if !plan.missing.is_empty() {
            rows.push(Row::Heading("Missing from the server".into()));
            rows.extend(plan.missing.iter().enumerate().map(|(i, m)| {
                let refs = self.studio.draft.as_ref().map_or(0, |d| local::model_references(d, &id, Some(m)).len());
                Row::Check(format!("Remove {m} · Clear {refs} references"), plan.add.len() + plan.update.len() + i)
            }));
        }
        let changed = rows.len() > 1;
        if !changed {
            rows.push(Row::Text("Everything already matches.".into()));
        }
        self.begin_form();
        let mut form =
            Form::new(format!("Sync models · {id}"), Edit::Sync(id), if changed { "Apply to draft" } else { "" }, rows);
        form.marked.extend(0..plan.add.len());
        self.studio.sync = Some(plan);
        self.open_form(form);
    }
}

fn tokens(value: Option<u64>) -> String {
    value.map_or("Unset".into(), |n| local::format_tokens(Some(n)))
}

pub(super) struct ProviderObservation {
    provider: Value,
    status: local::BackendProbe,
    received: Instant,
    at: SystemTime,
}

fn probe_label(status: &local::BackendProbe, at: SystemTime) -> (String, Level) {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 86400;
    let time = format!("{:02}:{:02} UTC", secs / 3600, secs / 60 % 60);
    match status {
        local::BackendProbe::Online { kind: BackendKind::LmStudio, served, loaded } => {
            (format!("{served} served · {loaded} loaded · {time}"), Level::Good)
        }
        local::BackendProbe::Online { served, .. } => (format!("{served} served · {time}"), Level::Good),
        local::BackendProbe::Offline => (format!("Offline · {time}"), Level::Warn),
        local::BackendProbe::NoUrl => ("No URL".into(), Level::Plain),
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn models_page_queues_a_probe_and_sync_preview_shows_the_observation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = local::LocalPaths::for_home(dir.path(), dir.path());
        let mut draft = LocalDraft::open(paths).unwrap();
        let provider = local::new_backend("Fixture", "http://127.0.0.1:1/v1", None);
        draft.opencode_mut()["providers"] = json!({"fixture":provider});
        let mut app = App::new(dir.path().join("operator.conf"), mdshared_ui::theme::LIGHT, Instant::now());
        app.studio.draft = Some(draft);
        app.studio.catalog_started = true;
        app.location = None;
        app.show(Page::Models);
        assert_eq!(app.take_local_jobs().len(), 1);
        assert!(app.studio.probing.contains("fixture"));
        let listing = BackendListing {
            kind: BackendKind::LmStudio,
            models: vec![local::ServedModel { id: "fixture".into(), loaded: Some(true), ..Default::default() }],
        };
        let status = local::BackendProbe::from_listing(&listing);
        app.provider_probe_done(
            "fixture".into(),
            provider.clone(),
            status,
            UNIX_EPOCH + Duration::from_secs(12 * 3600),
        );
        let observation = &app.studio.discoveries["fixture"];
        assert_eq!(probe_label(&observation.status, observation.at).0, "1 served · 1 loaded · 12:00 UTC");
        app.show(Page::Models);
        assert!(app.take_local_jobs().is_empty());
        app.discovery_done("fixture".into(), provider, Ok(listing), None);
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(
            |row| matches!(row, Row::Text(text) if text.contains("1 served · 1 loaded") && text.ends_with("UTC"))
        ));
    }
}
