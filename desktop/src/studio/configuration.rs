use super::view::View;
use super::{act, Action, Choice, Edit, Form, RawDestination, Reply, Row};
use crate::app::{Act, App, FieldId, Page};
use crate::local::{self, ContextMode, ContextSelection, FieldKind, SchemaField, WorkerService};
use crate::ui::{self, Cell, Col, Level};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Rect},
    textarea::FindOptions,
};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) const RAW: u16 = 2;
pub(super) struct SchemaTreeCache {
    revision: u64,
    scope: SchemaScope,
    schema: Arc<local::ConfigSchema>,
    tree: Arc<SchemaField>,
}
const FIND: u16 = 3;
const VALUE: u16 = 55;
const BRANCH: u16 = 56;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SchemaScope {
    #[default]
    Global,
    Provider(String),
    Model(String, String),
    Agent(String),
}

impl SchemaScope {
    fn base(&self) -> String {
        match self {
            Self::Global => String::new(),
            Self::Provider(id) => local::field_pointer("/providers", id),
            Self::Model(p, m) => local::field_pointer(&format!("{}/models", local::field_pointer("/providers", p)), m),
            Self::Agent(id) => local::field_pointer("/agents", id),
        }
    }
    fn details(&self) -> (&str, &str, Page) {
        match self {
            Self::Global => ("", "Configuration", Page::Configuration),
            Self::Provider(id) => ("/$defs/Config.ProviderEncoded", id, Page::Models),
            Self::Model(_, id) => ("/$defs/Config.ModelEncoded", id, Page::Models),
            Self::Agent(id) => ("/$defs/Config.AgentEncoded", id, Page::Agents),
        }
    }
}

fn worker_context_summary(personal: bool, mode: ContextMode) -> &'static str {
    if personal {
        "Worker jobs: use the personal OpenCode context settings."
    } else if mode == ContextMode::None {
        "Worker jobs: native compaction is forced on without Magic Context in the copied global config. Project settings can override it."
    } else {
        "Worker jobs: native compaction without Magic Context in the copied global config. Project settings can change both."
    }
}

impl App {
    pub(super) fn paint_configuration(&mut self, v: &mut View) {
        if self.studio.config_tab == 1 {
            v.head(
                "Advanced settings",
                "OpenCode settings for this PC",
                &[(
                    if self.studio.schema_busy { "Checking…" } else { "Refresh schema" },
                    Kind::Secondary,
                    (!self.studio.schema_busy).then_some(Action::RefreshSchema),
                )],
            );
        } else {
            v.head("Advanced settings", "OpenCode settings for this PC", &[]);
        }
        v.ui.selector(v.p, v.x, v.y, &["Context", "All settings", "Raw JSON"], self.studio.config_tab, |n| {
            act(Action::ConfigTab(n))
        });
        v.y += 52.0;
        match self.studio.config_tab {
            1 => self.paint_schema(v),
            2 => self.paint_raw(v),
            _ => self.paint_context(v),
        }
    }

    fn paint_context(&self, v: &mut View) {
        let Some(d) = &self.studio.draft else { return };
        let state = local::context_state(d.opencode());
        v.heading("Context management");
        let personal = local::worker_service(d.workers()) == WorkerService::Personal;
        let pal = v.ui.pal;
        let height = if matches!(state.mode, ContextMode::Both | ContextMode::None) { 147.0 } else { 120.0 };
        ui::card(v.p, &pal, Rect::new(v.x, v.y, v.w, height));
        let selected = match state.mode {
            ContextMode::Native => 0,
            ContextMode::Magic => 1,
            _ => usize::MAX,
        };
        v.ui.selector(v.p, v.x + 16.0, v.y + 14.0, &["Native compaction", "Magic Context"], selected, |n| {
            act(Action::Context(n == 1))
        });
        let path = d.paths().display_path(&d.paths().opencode);
        v.p.text(Face::Mono, 12.5, v.x + v.w * 0.52, v.y + 28.0, &path, pal.text, v.w * 0.48 - 16.0);
        v.p.text(Face::Ui, 13.0, v.x + 16.0, v.y + 67.0, "Native compaction", pal.text, 160.0);
        v.ui.chip(
            v.p,
            v.x + 186.0,
            v.y + 67.0,
            if state.native { "Automatic · On" } else { "Off" },
            if state.native { Level::Good } else { Level::Plain },
        );
        v.p.text(Face::Ui, 13.0, v.x + 16.0, v.y + 96.0, "Magic Context plugin", pal.text, 160.0);
        v.p.text(
            Face::Ui,
            13.0,
            v.x + 186.0,
            v.y + 96.0,
            if state.magic { &state.spec } else { "Absent from the plugin list" },
            pal.muted,
            v.w - 202.0,
        );
        if height > 120.0 {
            v.p.text(
                Face::Ui,
                13.0,
                v.x + 16.0,
                v.y + 124.0,
                "Choose one context manager.",
                ui::ink(&pal, Level::Warn),
                v.w - 32.0,
            );
        }
        v.y += height + 12.0;
        v.text(worker_context_summary(personal, state.mode), Level::Plain);
        v.heading("Worker service");
        v.text("magicContextInJobs in workers.json moves all OpenCode workers to the personal OpenCode service and its sign-ins, including Magic Context if configured.", Level::Plain);
        let path_line = if v.w < 740.0 { 26.0 } else { 0.0 };
        let extra = if path_line > 0.0 { 12.0 } else { 0.0 };
        ui::card(v.p, &pal, Rect::new(v.x, v.y, v.w, 112.0 + extra));
        v.ui.selector(
            v.p,
            v.x + 16.0,
            v.y + 14.0,
            &["Separate worker service", "Personal OpenCode"],
            usize::from(personal),
            |n| act(Action::WorkerService(n == 1)),
        );
        let path_x = v.x + if path_line > 0.0 { 16.0 } else { (v.w * 0.52).max(340.0) };
        v.p.text(
            Face::Mono,
            12.5,
            path_x,
            v.y + 28.0 + path_line,
            &d.paths().display_path(&d.paths().workers),
            pal.text,
            v.x + v.w - path_x - 16.0,
        );
        v.p.text(
            Face::Ui,
            13.0,
            v.x + 16.0,
            v.y + 66.0 + extra,
            if personal {
                "New worker jobs use personal OpenCode and its sign-ins."
            } else {
                "New worker jobs use the separate OpenCode service and its sign-ins."
            },
            pal.text,
            v.w - 32.0,
        );
        v.p.text(
            Face::Ui,
            13.0,
            v.x + 16.0,
            v.y + 89.0 + extra,
            "Existing sessions keep their original profile.",
            pal.muted,
            v.w - 32.0,
        );
        v.y += 130.0 + extra;
        v.heading("Worker context cap");
        let cap_text = local::default_max_context(d.workers())
            .map_or_else(|| "No default cap (workers use each model's full window).".into(), |n| format!("Default cap: {} tokens ({n}). Individual workers can override this on the Workers page.", local::format_context_tokens(n)));
        let cap_y = v.y;
        ui::card(v.p, &pal, Rect::new(v.x, cap_y, v.w, 60.0));
        let btn_x = v.right_buttons(cap_y + 14.0, &[("Change cap", Kind::Secondary, Some(Action::DefaultMaxContext))]);
        v.p.text(Face::Ui, 13.0, v.x + 16.0, cap_y + 22.0, "maxContext in workers.json", pal.text, btn_x - v.x - 28.0);
        v.p.text(Face::Ui, 12.5, v.x + 16.0, cap_y + 43.0, &cap_text, pal.muted, btn_x - v.x - 28.0);
        v.y += 76.0;
        self.runtime_buttons(v);
        if self.studio.restart_required {
            v.text("Restart required to load the saved plugin configuration.", Level::Warn);
        }
        if !d.snapshot(local::LocalFile::OpenCode).is_some_and(|s| s.exists) {
            v.text(
                &format!("No OpenCode configuration yet. Saving creates {}.", d.paths().opencode.display()),
                Level::Plain,
            );
        }
    }

    pub(super) fn runtime_buttons(&self, v: &mut View) {
        let ready = self.studio.draft.is_some() && !self.local_dirty() && !self.studio.runtime_busy;
        v.draw_buttons(
            v.x,
            v.y,
            &[
                ("Reload personal OpenCode", Kind::Secondary, ready.then_some(Action::ReloadRuntime)),
                ("Restart personal OpenCode", Kind::Secondary, ready.then_some(Action::InspectRestart)),
            ],
        );
        v.y += 44.0;
    }

    fn paint_raw(&mut self, v: &mut View) {
        let Some(schema) = &self.studio.schema else { return };
        let status = format!("Schema {:?} · protected values are masked", schema.source);
        v.text(&status, Level::Plain);
        let y = v.y;
        v.p.text(Face::Ui, 13.0, v.x, y + 16.0, "Find", v.ui.pal.text, 44.0);
        self.paint_field(v.ui, v.p, FieldId::Studio(FIND), Rect::new(v.x + 46.0, y, 150.0, 32.0), v.focused);
        v.right_buttons(
            y,
            &[
                ("Previous match", Kind::Secondary, Some(Action::RawFind(false))),
                ("Next match", Kind::Secondary, Some(Action::RawFind(true))),
                ("Validate", Kind::Primary, Some(Action::ApplyRaw)),
            ],
        );
        v.y += 46.0;
        if let Some(msg) = &self.studio.raw_message {
            v.text(msg, if self.studio.raw_error { Level::Bad } else { Level::Good });
        }
        let height = if v.w < 740.0 { 252.0 } else { 400.0 };
        self.paint_studio_area(v, RAW, Rect::new(v.x, v.y, v.w, height));
        v.y += height + 12.0;
        if let Some(area) = self.studio.areas.get(&RAW) {
            let (line, col) = area.caret();
            v.text(&format!("Line {} · Column {}", line + 1, col + 1), Level::Plain);
        }
    }

    pub(super) fn raw_dirty(&self) -> bool {
        self.studio.raw.as_ref().is_some_and(|editor| editor.text != self.area_text(RAW))
    }
    pub fn defer_configuration_navigation(&mut self, page: Page) -> bool {
        self.defer_raw_navigation(page, None)
    }

    pub(super) fn defer_raw_navigation(&mut self, page: Page, action: Option<Act>) -> bool {
        if page != self.page && self.page == Page::Configuration && self.studio.config_tab == 2 && self.raw_dirty() {
            self.prompt_raw(RawDestination::Page(page, action));
            true
        } else {
            false
        }
    }

    pub(super) fn prompt_raw(&mut self, destination: RawDestination) {
        self.studio.raw_destination = Some(destination);
        self.open_form(Form::new(
            "Unapplied Raw JSON edits",
            Edit::RawPrompt,
            "",
            vec![
                Row::Text(
                    "Apply the Raw JSON edits to the draft, discard the raw buffer, or stay in the editor.".into(),
                ),
                Row::Buttons(vec![
                    ("Apply", Action::ResolveRaw(true)),
                    ("Discard raw edits", Action::ResolveRaw(false)),
                ]),
            ],
        ));
    }

    pub(super) fn resolve_raw_prompt(&mut self, apply: bool) -> Result<(), String> {
        let destination = self.studio.raw_destination.clone().ok_or("No Raw JSON action is pending.")?;
        if apply {
            self.apply_raw()?;
        } else {
            self.refresh_raw();
        }
        self.close_studio_dialog();
        match destination {
            RawDestination::Page(page, action) => {
                self.show(page);
                if let Some(action) = action {
                    self.activate(action);
                }
            }
            RawDestination::Tab(tab) => self.configuration_action(Action::ConfigTab(tab))?,
            RawDestination::Save => {
                if self.studio.exit_after_save && !self.local_dirty() {
                    self.studio.exit_ready = true;
                } else {
                    self.save_action(Action::ReviewSave)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn local_dirty(&self) -> bool {
        self.raw_dirty()
            || self.studio.draft.as_ref().is_some_and(|d| {
                [local::LocalFile::OpenCode, local::LocalFile::Workers].into_iter().any(|f| d.is_changed(f))
            })
    }
    pub(super) fn apply_raw(&mut self) -> Result<(), String> {
        if !self.raw_dirty() {
            return Ok(());
        }
        let content = self.area_text(RAW).to_owned();
        let raw = self.studio.raw.as_ref().ok_or("Open Raw JSON first.")?;
        let d = self.studio.draft.as_mut().ok_or("Load configuration first.")?;
        let schema = self.studio.schema.as_ref().ok_or("The schema is unavailable.")?;
        raw.apply_checked(d, schema, &content)?;
        self.refresh_raw();
        Ok(())
    }

    pub(super) fn refresh_raw(&mut self) {
        let Some(d) = &self.studio.draft else { return };
        let raw = d.raw_editor();
        self.form_area(RAW, &raw.text);
        if !self.fields.contains_key(&FieldId::Studio(FIND)) {
            self.form_input(FIND, "", false);
        }
        self.studio.raw = Some(raw);
        self.studio.raw_message = None;
    }

    fn schema_tree(&self) -> Option<Arc<SchemaField>> {
        let schema = self.studio.schema.as_ref()?;
        let draft = self.studio.draft.as_ref()?;
        let scope = &self.studio.schema_scope;
        let mut cache = self.studio.schema_tree_cache.borrow_mut();
        let revision = draft.opencode_revision();
        if let Some(entry) = cache
            .as_ref()
            .filter(|entry| entry.revision == revision && &entry.scope == scope && Arc::ptr_eq(&entry.schema, schema))
        {
            return Some(entry.tree.clone());
        }
        let (schema_path, label, _) = scope.details();
        let tree = Arc::new(if *scope == SchemaScope::Global {
            schema.all_settings_fields(draft.opencode())
        } else {
            schema.fields(schema_path, draft.opencode().pointer(&scope.base())?, label)?
        });
        *cache = Some(SchemaTreeCache { revision, scope: scope.clone(), schema: schema.clone(), tree: tree.clone() });
        Some(tree)
    }

    fn paint_schema(&self, v: &mut View) {
        let Some(tree) = self.schema_tree() else {
            v.text("This setting is no longer present.", Level::Warn);
            return;
        };
        let path = &self.studio.schema_path;
        let Some(node) = node_at(&tree, path) else { return };
        let scope = &self.studio.schema_scope;
        let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
        let (_, title, back) = scope.details();
        v.heading(&if node.path.is_empty() { title.to_owned() } else { format!("{title} · {}", node.path) });
        let mut buttons = vec![];
        if let Some(parent) = parent {
            buttons.push(("Up one level", Kind::Secondary, Some(Action::SchemaNode(parent))));
        } else if *scope != SchemaScope::Global {
            buttons.push(("Back to page", Kind::Secondary, Some(Action::SchemaBack(back))));
        }
        if !node.available_fields.is_empty() {
            buttons.push(("Add field", Kind::Primary, Some(Action::SchemaAdd(path.clone()))));
        }
        if node.allow_custom_fields {
            buttons.push(("Custom field", Kind::Secondary, Some(Action::SchemaCustom(path.clone()))));
        }
        if node.new_item.is_some() {
            buttons.push(("Add item", Kind::Primary, Some(Action::SchemaItem(path.clone()))));
        }
        if !node.alternatives.is_empty() {
            buttons.push(("Value type", Kind::Secondary, Some(Action::SchemaBranch(path.clone()))));
        }
        if !buttons.is_empty() {
            v.draw_buttons(v.x, v.y, &buttons);
            v.y += 44.0;
        }
        if let Some(desc) = &node.description {
            v.text(desc, Level::Plain);
        }
        let array = node.kind == FieldKind::Array;
        let cols =
            [Col::new("Field", 1.0), Col::new("Value", 1.35), Col::fixed("Actions", if array { 213.0 } else { 144.0 })];
        let rows = node
            .children
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let nested = matches!(item.kind, FieldKind::Object | FieldKind::Array);
                let mut buttons = vec![(
                    if nested { "Open" } else { "Edit" }.into(),
                    Kind::Secondary,
                    Some(act(Action::SchemaNode(item.path.clone()))),
                )];
                if array {
                    buttons.extend([
                        ("↑".into(), Kind::Secondary, (i > 0).then(|| act(Action::SchemaMove(item.path.clone(), -1)))),
                        (
                            "↓".into(),
                            Kind::Secondary,
                            (i + 1 < node.children.len()).then(|| act(Action::SchemaMove(item.path.clone(), 1))),
                        ),
                    ]);
                }
                buttons.push(("Remove".into(), Kind::Secondary, Some(act(Action::SchemaRemove(item.path.clone())))));
                vec![
                    Cell::Mono(item.label.clone()),
                    Cell::Text(if item.sensitive {
                        "Protected value".into()
                    } else if nested {
                        format!("{} {}", item.children.len(), if array { "items" } else { "fields" })
                    } else {
                        scalar_label(&item.value)
                    }),
                    Cell::Buttons(buttons),
                ]
            })
            .collect();
        v.y += ui::table(v.ui, v.p, v.x, v.y, v.w, &cols, rows, "No fields set. Add a field to override the default.")
            + 12.0;
    }

    pub(super) fn configuration_action(&mut self, a: Action) -> Result<(), String> {
        let branch = matches!(a, Action::SchemaBranch(_));
        match a {
            Action::ConfigTab(tab) => {
                if tab != 2 && self.studio.config_tab == 2 && self.raw_dirty() {
                    self.prompt_raw(RawDestination::Tab(tab));
                    return Ok(());
                }
                if tab == 2 && !self.raw_dirty() {
                    self.refresh_raw();
                }
                if tab == 1 {
                    self.studio.schema_scope = SchemaScope::Global;
                    self.studio.schema_path.clear();
                }
                self.studio.config_tab = tab;
                self.studio.area_focus = None;
                self.focus = None;
                self.scroll[Page::Configuration.index()] = 0.0;
            }
            Action::Context(magic) => {
                self.draft_mut()?.select_context(if magic { ContextSelection::Magic } else { ContextSelection::Native })
            }
            Action::WorkerService(personal) => local::set_worker_service(
                self.draft_mut()?.workers_mut(),
                if personal { WorkerService::Personal } else { WorkerService::Separate },
            ),
            Action::RawFind(next) => {
                let q = self.input(FIND);
                if let Some(text) = self.studio.areas.get_mut(&RAW) {
                    if text.find_query() != q {
                        text.set_find(&q, FindOptions::default());
                    }
                    if next {
                        text.find_next();
                    } else {
                        text.find_previous();
                    }
                }
            }
            Action::ApplyRaw => {
                let result = self.apply_raw();
                self.studio.raw_error = result.is_err();
                self.studio.raw_message =
                    Some(result.err().unwrap_or_else(|| "JSON validated and applied to the draft.".into()));
            }
            Action::SchemaOpen(scope) => {
                self.close_studio_dialog();
                self.show(Page::Configuration);
                self.studio.config_tab = 1;
                self.studio.schema_scope = scope;
                self.studio.schema_path.clear();
                self.scroll[Page::Configuration.index()] = 0.0;
            }
            Action::SchemaBack(page) => self.show(page),
            Action::SchemaNode(path) => {
                let tree = self.schema_tree().ok_or("The schema is unavailable.")?;
                let node = node_at(&tree, &path).ok_or("The field was removed.")?;
                if matches!(node.kind, FieldKind::Object | FieldKind::Array) {
                    self.studio.schema_path = path;
                    self.scroll[Page::Configuration.index()] = 0.0;
                } else {
                    self.schema_value_form(node);
                }
            }
            Action::SchemaAdd(path) | Action::SchemaBranch(path) => {
                let tree = self.schema_tree().ok_or("The schema is unavailable.")?;
                let node = node_at(&tree, &path).ok_or("The field was removed.")?;
                let options = if branch { &node.alternatives } else { &node.available_fields };
                self.begin_form();
                self.form_input(BRANCH, &node.selected_alternative.unwrap_or(0).to_string(), false);
                self.open_form(Form::new(
                    if branch { "Change value type" } else { "Add field" },
                    if branch { Edit::SchemaBranch(path) } else { Edit::SchemaAdd(path) },
                    "Apply to draft",
                    vec![Row::Choice(
                        if branch { "Value type" } else { "Field to add" },
                        BRANCH,
                        options.iter().enumerate().map(|(i, opt)| Choice::new(i.to_string(), &opt.label)).collect(),
                    )],
                ));
            }
            Action::SchemaCustom(path) => {
                self.begin_form();
                self.form_input(VALUE, "", false);
                let mut form = Form::new(
                    "Add a custom field",
                    Edit::SchemaCustom(path),
                    "Add field",
                    vec![Row::Input("Field name", VALUE)],
                );
                form.required.push(VALUE);
                self.open_form(form);
            }
            Action::SchemaItem(path) => {
                let tree = self.schema_tree().ok_or("The schema is unavailable.")?;
                let item = node_at(&tree, &path).and_then(|node| node.new_item.clone()).ok_or("Choose an array.")?;
                let path = self.studio.schema_scope.base() + &path;
                self.draft_mut()?.add_schema_item(&path, item)?;
            }
            Action::SchemaRemove(path) => {
                let full = self.studio.schema_scope.base() + &path;
                self.begin_form();
                self.open_form(Form::new(
                    "Remove field",
                    Edit::SchemaRemove(full.clone()),
                    "Remove from draft",
                    vec![Row::Text(full)],
                ));
            }
            Action::SchemaMove(path, by) => {
                let full = self.studio.schema_scope.base() + &path;
                self.draft_mut()?.move_schema_item(&full, by)?;
            }
            Action::ReloadRuntime => self.queue_runtime(false)?,
            Action::RefreshSchema => {
                if !self.studio.schema_busy {
                    let directory = self.draft_mut()?.paths().settings_dir.clone();
                    self.studio.schema_busy = true;
                    self.studio.tasks.push(Box::new(move || {
                        Reply::Schema(local::ConfigSchema::load(Some(&directory), true).and_then(|schema| {
                            if schema.source == local::SchemaSource::Live {
                                schema.save_cache(&directory)?;
                            }
                            Ok(std::sync::Arc::new(schema))
                        }))
                    }));
                }
            }
            Action::InspectRestart => {
                if self.local_dirty() || self.studio.runtime_busy {
                    return Err("Save local changes before restarting OpenCode.".into());
                }
                let paths = self.draft_mut()?.paths().clone();
                self.studio.runtime_busy = true;
                self.studio.tasks.push(Box::new(move || Reply::Active(local::opencode_active(&paths))));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn schema_value_form(&mut self, node: &SchemaField) {
        self.begin_form();
        let mut rows = Vec::new();
        if let Some(desc) = &node.description {
            rows.push(Row::Text(desc.clone()));
        }
        let value = scalar_label(&node.value);
        match node.kind {
            FieldKind::Choice | FieldKind::Boolean => {
                self.form_input(VALUE, &node.value.to_string(), false);
                rows.push(Row::Choice(
                    "Value",
                    VALUE,
                    node.allowed_values.iter().map(|v| Choice::new(v.to_string(), scalar_label(v))).collect(),
                ));
            }
            FieldKind::Json if !node.sensitive => {
                self.form_area(VALUE, &serde_json::to_string_pretty(&node.value).unwrap_or_default());
                rows.push(Row::Area("JSON value", VALUE, 180.0));
            }
            _ => {
                self.form_input(VALUE, if node.sensitive { "" } else { &value }, node.sensitive);
                rows.push(Row::Input(if node.sensitive { "Replace protected value" } else { "Value" }, VALUE));
            }
        }
        if !node.alternatives.is_empty() {
            rows.push(Row::Buttons(vec![("Value type", Action::SchemaBranch(node.path.clone()))]));
        }
        let mut form = Form::new(&node.label, Edit::SchemaValue(node.path.clone()), "Apply to draft", rows);
        if node.sensitive {
            form.required.push(VALUE);
        }
        self.open_form(form);
    }

    pub(super) fn submit_configuration_form(&mut self, form: &Form) -> Result<(), String> {
        let scope = self.studio.schema_scope.base();
        match &form.edit {
            Edit::SchemaValue(path) => {
                let tree = self.schema_tree().ok_or("The schema is unavailable.")?;
                let node = node_at(&tree, path).ok_or("The field was removed.")?;
                let value = self.input(VALUE);
                let value = match node.kind {
                    FieldKind::String => json!(value),
                    FieldKind::Json if !node.sensitive => parse_json(self.area_text(VALUE))?,
                    FieldKind::Json => json!(value),
                    FieldKind::Integer => json!(value.parse::<i64>().map_err(|_| "Enter a whole number.")?),
                    FieldKind::Number => {
                        let n = value.parse::<f64>().ok().filter(|n| n.is_finite()).ok_or("Enter a finite number.")?;
                        json!(n)
                    }
                    _ => parse_json(&value)?,
                };
                self.draft_mut()?.set_schema_field(&(scope + path), value)?;
            }
            Edit::SchemaAdd(path) | Edit::SchemaBranch(path) => {
                let tree = self.schema_tree().ok_or("The schema is unavailable.")?;
                let node = node_at(&tree, path).ok_or("The field was removed.")?;
                let branch = matches!(form.edit, Edit::SchemaBranch(_));
                let index = self.input(BRANCH).parse::<usize>().unwrap_or(0);
                let opt = (if branch { &node.alternatives } else { &node.available_fields })
                    .get(index)
                    .ok_or("Select a field or value type.")?;
                let full = if branch { scope + path } else { local::field_pointer(&(scope + path), &opt.label) };
                self.draft_mut()?.set_schema_field(&full, opt.initial.clone())?;
                if branch {
                    self.studio.schema_path = path.rsplit_once('/').map_or(String::new(), |(p, _)| p.into());
                }
            }
            Edit::SchemaCustom(path) => {
                let key = self.input(VALUE);
                let path = local::field_pointer(&(scope + path), &key);
                if self.config().pointer(&path).is_some() {
                    return Err("Choose a unique field name.".into());
                }
                self.draft_mut()?.set_schema_field(&path, Value::Null)?;
            }
            Edit::SchemaRemove(path) => self.draft_mut()?.remove_schema_field(path)?,
            Edit::Restart => self.queue_runtime(true)?,
            _ => unreachable!(),
        }
        Ok(())
    }

    fn queue_runtime(&mut self, restart: bool) -> Result<(), String> {
        if self.local_dirty() || self.studio.runtime_busy {
            return Err("Save local changes before changing the OpenCode service.".into());
        }
        let paths = self.draft_mut()?.paths().clone();
        self.studio.runtime_busy = true;
        self.studio.tasks.push(Box::new(move || {
            Reply::Runtime(
                if restart { local::opencode_restart(&paths) } else { local::opencode_reload(&paths) },
                restart,
            )
        }));
        Ok(())
    }

    pub(super) fn runtime_active(&mut self, active: Option<usize>) {
        self.studio.runtime_busy = false;
        if self.dialog.is_some() || !matches!(self.page, Page::Configuration | Page::Bridge) {
            return;
        }
        self.begin_form();
        self.open_form(Form::new(
            "Restart personal OpenCode",
            Edit::Restart,
            "Restart personal OpenCode",
            vec![
                Row::Text("Target profile · Personal OpenCode".into()),
                Row::Text(format!("Active sessions · {}", active.map_or("Unknown".into(), |n| n.to_string()))),
                Row::Text(local::restart_warning(active)),
            ],
        ));
    }
}

fn node_at<'a>(tree: &'a SchemaField, path: &str) -> Option<&'a SchemaField> {
    if tree.path == path {
        return Some(tree);
    }
    tree.children.iter().filter(|child| path.starts_with(&child.path)).find_map(|child| node_at(child, path))
}

fn scalar_label(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}
fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("Invalid JSON at line {}, column {}.", e.line(), e.column()))
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn worker_context_copy_explains_project_overrides_to_the_global_copy() {
        let summary = worker_context_summary(false, ContextMode::Magic);
        assert!(summary.contains("native compaction without Magic Context in the copied global config"));
        assert!(summary.contains("Project settings can change both"));
        assert!(worker_context_summary(false, ContextMode::None).contains("native compaction is forced on"));
        assert!(worker_context_summary(true, ContextMode::Magic).contains("personal OpenCode"));
    }

    #[test]
    fn schema_tree_is_cached_only_for_the_current_revision_and_schema() {
        let home = tempfile::tempdir().unwrap();
        let draft = local::LocalDraft::open(local::LocalPaths::for_home(home.path(), home.path())).unwrap();
        let mut app = App::new(home.path().join("operator.conf"), mdshared_ui::theme::LIGHT, std::time::Instant::now());
        app.studio.draft = Some(draft);
        app.studio.schema = Some(Arc::new(local::ConfigSchema::bundled().unwrap()));
        let first = app.schema_tree().unwrap();
        assert!(Arc::ptr_eq(&first, &app.schema_tree().unwrap()));
        app.draft_mut().unwrap().opencode_mut()["compaction"] = json!({"auto":true});
        let second = app.schema_tree().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        app.studio.schema = Some(Arc::new(local::ConfigSchema::bundled().unwrap()));
        assert!(!Arc::ptr_eq(&second, &app.schema_tree().unwrap()));
    }
}
