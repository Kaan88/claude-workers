use super::view::View;
use super::{act, matches_filter, optional, options, string, Action, Choice, Edit, Form, PickTarget, Row};
use crate::app::{App, Page};
use crate::local::{self, AgentMode, AgentPreset, EditPolicy, ModelRef};
use crate::ui::{self, Cell, Col, Level, ROW_H};
use mdshared_ui::{controls::button::Kind, gfx::Rect};
use serde_json::{json, Value};

const NAME: u16 = 30;
const MODEL: u16 = 31;
const MODE: u16 = 32;
const POLICY: u16 = 33;
const DESC: u16 = 34;
const SYSTEM: u16 = 35;
const HIDDEN: u16 = 36;
const ENABLED: u16 = 37;
const OFFER: u16 = 38;
const WORKER: u16 = 39;
const READ_ONLY: u16 = 40;
const APPEARANCE: u16 = 41;
const EXACT: u16 = 42;
const RULES: u16 = 43;
const PRESET: u16 = 44;
const RULE_ACTION: u16 = 45;
const RESOURCE: u16 = 46;
const EFFECT: u16 = 47;
const BEFORE: u16 = 48;
const NAME_EDITED: u16 = 49;
const WORKER_NAME_EDITED: u16 = 50;
const AGENT_ONLY: u16 = 51;
const IMPORT_NAME: u16 = 100;

#[derive(Default)]
pub(super) struct PresetEdits {
    baseline: [String; 3],
    pending: Option<PendingPreset>,
}

#[derive(Clone, Copy)]
struct PendingPreset {
    preset: AgentPreset,
    held: [bool; 3],
}

impl App {
    pub(super) fn paint_agents(&mut self, v: &mut View) {
        v.head(
            "Agents",
            "Named OpenCode agents and the workers that use them",
            &[
                ("New agent", Kind::Primary, Some(Action::Agent(None, None))),
                ("OpenCode agent only", Kind::Secondary, Some(Action::AgentOnly)),
                ("Import from OpenCode", Kind::Secondary, Some(Action::ImportAgents)),
            ],
        );
        let default = local::default_agent(self.config()).unwrap_or("OpenCode default (build)").to_owned();
        let filter = self.studio_toolbar(v, "OpenCode default agent", &default, Action::DefaultAgent);
        let Some(d) = &self.studio.draft else {
            return;
        };
        let list: Vec<_> = local::agents(d.opencode())
            .into_iter()
            .filter(|a| matches_filter(&filter, &[a.name, &a.model.format(), a.description.unwrap_or("")]))
            .collect();
        if list.is_empty() && !filter.is_empty() {
            self.no_filter_matches(v, &filter);
            return;
        }
        let selected =
            list.iter().position(|a| Some(a.name) == self.studio.agent.as_deref()).or((!list.is_empty()).then_some(0));
        let narrow = v.w < 730.0;
        let mut cols = vec![Col::new("Agent", 1.05), Col::new("Model", 1.6)];
        if !narrow {
            cols.push(Col::new("OpenCode use", 1.0));
        }
        cols.extend([Col::fixed("Used by", 146.0), Col::fixed("Enabled", 74.0), Col::fixed("Actions", 104.0)]);
        let rows = list
            .iter()
            .enumerate()
            .map(|(idx, a)| {
                v.ui.hit(
                    Rect::new(v.x, v.y + 32.0 + idx as f32 * ROW_H, v.w, ROW_H),
                    act(Action::SelectAgent(a.name.into())),
                );
                let model = a.model.format();
                let mut cells = vec![
                    Cell::Mono(a.name.into()),
                    Cell::Mono(if model.is_empty() { "OpenCode default".into() } else { model }),
                ];
                if !narrow {
                    cells.push(Cell::Text(mode_label(a.mode).into()));
                }
                let linked = local::workers_of_agent(d.workers(), a.name);
                let (label, action) = match linked.as_slice() {
                    [] => (
                        "Add to workers".into(),
                        (a.enabled && !self.studio.save_busy).then(|| Action::OfferAgent(a.name.into())),
                    ),
                    [name] => (name.to_string(), Some(Action::OpenAgentWorker(name.to_string()))),
                    _ => (format!("{} workers", linked.len()), Some(Action::SelectAgent(a.name.into()))),
                };
                cells.push(Cell::Link(label, action.map(act)));
                cells.extend([
                    Cell::Switch(a.enabled, Some(act(Action::ToggleAgent(a.name.into())))),
                    Cell::Buttons(vec![
                        ("Edit".into(), Kind::Secondary, Some(act(Action::Agent(Some(a.name.into()), None)))),
                        ("…".into(), Kind::Secondary, Some(act(Action::AgentMenu(a.name.into())))),
                    ]),
                ]);
                cells
            })
            .collect();
        v.y += ui::table_with_selection(
            v.ui,
            v.p,
            Rect::new(v.x, v.y, v.w, 0.0),
            &cols,
            rows,
            "No custom agents. Create an agent or override a built-in.",
            selected,
        ) + 18.0;
        if let Some(a) = selected.map(|i| &list[i]) {
            let offers = local::workers_of_agent(d.workers(), a.name);
            v.heading(&format!("Selected agent · {}", a.name));
            let model = a.model.format();
            for worker in offers {
                let access = if local::worker_declines_edits(&d.workers()["workers"][worker], true) {
                    "Read-only jobs"
                } else {
                    "Read-only and edit jobs"
                };
                let label = format!("{worker} · {access}");
                v.draw_buttons(v.x, v.y, &[(&label, Kind::Secondary, Some(Action::OpenAgentWorker(worker.into())))]);
                v.y += 38.0;
            }
            v.y += ui::pairs(
                v.p,
                &v.ui.pal,
                v.x,
                v.y,
                v.w,
                &[
                    ("Description", a.description.unwrap_or("—").into()),
                    ("Visibility", if a.hidden { "Hidden" } else { "Visible" }.into()),
                    (
                        "Effort",
                        if a.model.variant.is_empty() { "Model default".into() } else { a.model.variant.clone() },
                    ),
                    ("Overrides", if a.builtin { "Built-in agent".into() } else { String::new() }),
                    ("Model", if narrow { model } else { String::new() }),
                ],
            ) + 12.0;
            v.draw_buttons(
                v.x,
                v.y,
                &[
                    ("Edit", Kind::Secondary, Some(Action::Agent(Some(a.name.into()), None))),
                    (
                        "Test subagent",
                        Kind::Secondary,
                        (a.enabled && a.mode != AgentMode::Primary && !self.local_dirty())
                            .then(|| Action::TestRoute(Some(local::RouteTarget::Agent(a.name.into())))),
                    ),
                ],
            );
            v.y += 40.0;
            if !a.model.base().is_empty()
                && local::model_choices(d.opencode(), &self.studio.catalog, &a.model)
                    .iter()
                    .any(|choice| choice.reference == a.model.base() && choice.missing)
            {
                v.text(
                    &format!("{} refers to a missing model. Choose a model or restore the provider.", a.name),
                    Level::Warn,
                );
            }
        }
    }

    pub(super) fn agent_action(&mut self, action: Action) -> Result<(), String> {
        match action {
            Action::SelectAgent(name) => self.studio.agent = Some(name),
            Action::DefaultAgent => {
                let mut choices = vec![Choice::new("", "OpenCode default (build)")];
                choices.extend(local::agent_choices(self.config()).into_iter().map(|name| {
                    let agent = &self.config()["agents"][name];
                    let mut choice = Choice::new(
                        name,
                        if local::BUILTIN_AGENTS.contains(&name) && agent.is_object() {
                            format!("{name} · overrides built-in")
                        } else {
                            name.into()
                        },
                    );
                    choice.enabled = agent["disabled"] != true;
                    choice
                }));
                self.open_picker("OpenCode default agent", choices, PickTarget::DefaultAgent);
            }
            Action::Agent(previous, model) => self.agent_form(previous, model, false),
            Action::AgentOnly => self.agent_form(None, None, true),
            Action::OfferAgent(name) => self.offer_agent(&name)?,
            Action::ToggleAgent(name) => {
                let a = &mut self.draft_mut()?.opencode_mut()["agents"][&name];
                local::set_path(a, &["disabled"], (a["disabled"] != true).then(|| json!(true)));
            }
            Action::AgentMenu(name) => {
                let draft = self.draft_mut()?;
                let mut buttons = vec![("Edit", Action::Agent(Some(name.clone()), None))];
                if draft.opencode()["agents"][&name]["disabled"] != true
                    && local::workers_of_agent(draft.workers(), &name).is_empty()
                {
                    buttons.push(("Add to workers", Action::OfferAgent(name.clone())));
                }
                buttons.extend([
                    ("Permissions & all fields", Action::SchemaOpen(super::SchemaScope::Agent(name.clone()))),
                    ("Delete", Action::DeleteAgent(name.clone())),
                ]);
                self.begin_form();
                self.open_form(Form::new(
                    format!("Agent · {name}"),
                    Edit::ProviderMenu,
                    "",
                    vec![Row::Buttons(buttons)],
                ));
            }
            Action::DeleteAgent(name) => {
                let builtin = local::BUILTIN_AGENTS.contains(&name.as_str());
                let people = local::workers_of_agent(self.draft_mut()?.workers(), &name).join(", ");
                let mut rows = vec![Row::Text(if builtin {
                    format!("Restore the built-in configuration for {name}.")
                } else {
                    format!("Remove {name} and clear its default-agent selection.")
                })];
                if !builtin && !people.is_empty() {
                    rows.push(Row::Text(format!("Remove the dependent workers from the same draft · {people}")));
                }
                self.begin_form();
                self.open_form(Form::new(
                    "Remove agent",
                    Edit::DeleteAgent(name),
                    if builtin { "Restore built-in settings" } else { "Remove from draft" },
                    rows,
                ));
            }
            Action::OpenAgentWorker(name) => {
                if self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::Agent(..)) && form.modified) {
                    return Err("Apply or cancel your agent changes before opening a linked worker.".into());
                }
                self.studio.worker = Some(name);
                self.close_studio_dialog();
                self.show(Page::Workers);
            }
            Action::ImportAgents => self.import_agent_form(),
            Action::ResolveAgentPreset(replace) => {
                if let Some(preset) = self.pending_agent_preset() {
                    if replace {
                        self.set_preset_fields(&preset_fields(preset.preset), preset.held);
                    }
                    self.studio.form.as_mut().unwrap().agent_preset_edits.as_mut().unwrap().pending = None;
                    self.refresh_agent_form();
                }
            }
            Action::AppendAgentRule => {
                let (action, resource, effect) = (self.input(RULE_ACTION), self.input(RESOURCE), self.input(EFFECT));
                if action.is_empty() || resource.is_empty() {
                    return Err("Enter both an action and a resource or command pattern.".into());
                }
                let mut rules = self.edited_agent_rules()?.unwrap_or_default();
                rules.push(json!({"action":action,"resource":resource,"effect":effect}));
                self.form_area(RULES, &permission_text(Some(&Value::Array(rules))));
                self.mark_custom_agent_rules();
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn offer_agent(&mut self, name: &str) -> Result<(), String> {
        if self.studio.save_busy {
            return Ok(());
        }
        let review = self.local_dirty() || self.studio.external.is_some() || self.studio.external_error.is_some();
        let draft = self.draft_mut()?;
        let agent = draft.opencode()["agents"][name].clone();
        if !agent.is_object() || agent["disabled"] == true {
            return Err(format!("Agent \"{name}\" is unavailable."));
        }
        if !local::workers_of_agent(draft.workers(), name).is_empty() {
            return Ok(());
        }
        local::offer_agent(draft.workers_mut(), name, &agent)?;
        self.studio.agent = Some(name.into());
        if review {
            self.save_action(Action::ReviewSave)
        } else {
            self.close_studio_dialog();
            self.queue_local_save(self.studio.draft.clone().ok_or("Load configuration first.")?)
        }
    }

    fn agent_form(&mut self, previous: Option<String>, model: Option<String>, agent_only: bool) {
        let a = previous.as_ref().map_or(Value::Null, |id| self.config()["agents"][id].clone());
        let from_model = model.is_some();
        let selected = model.unwrap_or_else(|| ModelRef::parse(&a["model"]).format());
        let model_choices = self.model_picker(&selected, "OpenCode default model");
        let initial = previous.clone().unwrap_or_else(|| {
            if from_model {
                local::agent_name_for(&ModelRef::parse(&json!(selected)).model)
            } else {
                String::new()
            }
        });
        let mode = if previous.is_none() { "subagent" } else { AgentMode::of(&a).as_str() };
        let (preset, rules_text) = if previous.is_some() {
            (AgentPreset::matching(local::ordered_permissions(&a).as_deref()), agent_permission_text(&a))
        } else {
            let preset = if agent_only { AgentPreset::Custom } else { AgentPreset::Implementer };
            (preset, preset_fields(preset)[0].clone())
        };
        let (description, instructions) =
            if previous.is_some() { (string(&a["description"]), string(&a["system"])) } else { preset.copy() };
        self.begin_form();
        for (id, value) in [
            (NAME, initial.as_str()),
            (MODEL, selected.as_str()),
            (MODE, mode),
            (PRESET, preset.label()),
            (RULE_ACTION, "shell"),
            (RESOURCE, ""),
            (EFFECT, "ask"),
            (DESC, description),
            (WORKER, initial.as_str()),
        ] {
            self.form_input(id, value, false);
        }
        self.form_area(SYSTEM, instructions);
        self.form_area(RULES, &rules_text);
        let rows = vec![
            Row::Choice(
                "Start from",
                PRESET,
                AgentPreset::ALL.into_iter().map(|preset| Choice::new(preset.label(), preset.label())).collect(),
            ),
            Row::Input("Name", NAME),
            Row::Choice("Model and effort", MODEL, model_choices),
        ];
        let new_agent = previous.is_none();
        let mut form = Form::new(
            if new_agent { "New agent" } else { "Edit agent" },
            Edit::Agent(previous, from_model),
            "Apply to draft",
            rows,
        );
        form.required = vec![NAME];
        form.agent_preset_edits = Some(PresetEdits { baseline: preset_fields(preset), pending: None });
        form.flags = [
            (HIDDEN, a["hidden"] == true),
            (ENABLED, a["disabled"] != true),
            (OFFER, new_agent && !agent_only),
            (AGENT_ONLY, agent_only),
        ]
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect();
        self.open_form(form);
        self.refresh_agent_form();
    }

    pub(super) fn refresh_agent_form(&mut self) {
        let Some(form) = self.studio.form.as_ref() else { return };
        let Edit::Agent(previous, _) = &form.edit else { return };
        let saved = previous.as_ref().map(|id| &self.config()["agents"][id]);
        let workers = self.workers_document();
        let linked = previous.as_ref().map(|id| local::workers_of_agent(workers, id)).unwrap_or_default();
        let read_only_count =
            linked.iter().filter(|name| local::worker_declines_edits(&workers["workers"][**name], true)).count();
        let all_read_only = !linked.is_empty() && read_only_count == linked.len();
        let mixed = read_only_count > 0 && !all_read_only;
        let linked: Vec<String> = linked.into_iter().map(str::to_owned).collect();
        let worker = json!({"readOnly": if form.flag(OFFER) { form.flag(READ_ONLY) } else { all_read_only }});
        let inherited = local::ordered_permissions(self.config());
        let inherited_restrictions = inherited
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|rule| matches!(string(&rule["effect"]), "ask" | "deny"));
        let exact = form.flag(EXACT);
        let show_before = form.flag(BEFORE);
        let rules = self.edited_agent_rules();
        let preset = self.agent_preset();
        let rules_changed = saved.is_some_and(|a| agent_permission_text(a) != self.area_text(RULES));
        let before = saved
            .filter(|_| rules_changed)
            .map(|a| local::permission_preview(self.config(), a, &worker))
            .or_else(|| {
                (saved.is_none() && inherited_restrictions && preset != AgentPreset::Custom)
                    .then(|| local::permission_preview(self.config(), &Value::Null, &worker))
            });
        let proposed = if let Some(saved) = saved.filter(|_| !rules_changed) {
            Ok(local::permission_preview(self.config(), saved, &worker))
        } else {
            rules
                .as_ref()
                .map(|rules| local::permission_preview(self.config(), &json!({"permissions": rules}), &worker))
                .map_err(String::as_str)
        };
        let proposed = proposed.map_err(str::to_owned);
        let pending = self.pending_agent_preset();
        let prompt = pending.map(|pending| {
            let names = ["rules", "description", "instructions"];
            let edited =
                names.into_iter().zip(pending.held).filter_map(|(name, held)| held.then_some(name)).collect::<Vec<_>>();
            match edited.split_last() {
                None => format!("Use the {} preset?", pending.preset.label()),
                Some((last, preceding)) => {
                    let fields = if preceding.is_empty() {
                        last.to_string()
                    } else {
                        format!("{} and {last}", preceding.join(", "))
                    };
                    format!("Replace your edited {fields} with the {} preset?", pending.preset.label())
                }
            }
        });
        if pending.is_none()
            && preset != AgentPreset::Custom
            && rules.ok().flatten() != preset.rules()
            && (saved.is_none() || rules_changed)
        {
            self.mark_custom_agent_rules();
        }
        let form = self.studio.form.as_mut().unwrap();
        form.rows.truncate(3);
        form.allowed = prompt.is_none();
        if let Some(prompt) = prompt {
            form.rows.extend([
                Row::Text(prompt),
                Row::Buttons(vec![
                    ("Replace", Action::ResolveAgentPreset(true)),
                    ("Keep mine", Action::ResolveAgentPreset(false)),
                ]),
            ]);
        }
        form.rows.push(Row::Heading("What this agent can do".into()));
        form.rows.push(Row::Text(
            "Global configuration · Project overrides, saved approvals and tool availability can affect these results."
                .into(),
        ));
        if before.is_some() {
            form.rows.push(Row::Text("Proposed permissions".into()));
        }
        if pending.is_some_and(|pending| pending.held[0]) {
            form.rows.push(Row::Text("Showing your current rules until you choose Replace or Keep mine".into()));
        }
        match proposed {
            Ok(rows) => form.rows.push(Row::PermissionPreview(rows)),
            Err(message) => form.rows.push(Row::Text(message)),
        }
        form.rows.push(Row::Text(
            "This preview covers permission rules. OpenCode still checks actions such as access outside the project."
                .into(),
        ));
        if mixed {
            form.rows.push(Row::Text("Some linked workers accept only read-only jobs. See Used by on the Agents page for each worker’s access.".into()));
        }
        if preset == AgentPreset::Researcher {
            form.rows.push(Row::Text(
                "Web search availability depends on the OpenCode tools installed for this project.".into(),
            ));
        }
        if let Some(before) = before {
            form.rows.push(Row::Disclosure(
                if rules_changed { "Before this change" } else { "Before applying this preset" },
                BEFORE,
            ));
            if show_before {
                form.rows.push(Row::PermissionPreview(before));
            }
        }
        form.rows.push(Row::Disclosure("Exact permission rules", EXACT));
        if exact {
            form.rows.extend([
                Row::Text("Last matching rule wins. Edit the ordered JSON array to change, remove, or reorder rules.".into()),
                Row::Area("Ordered rules", RULES, 172.0),
                Row::Input("Action", RULE_ACTION),
                Row::Input("Resource or command", RESOURCE),
                Row::Choice("Rule effect", EFFECT, options(&[("allow", "Allow automatically"), ("ask", "Require approval"), ("deny", "Always block")])),
                Row::Text("Allow runs in all three contexts. Require approval blocks unresolved requests in read-only jobs, can be approved automatically in edit jobs, and prompts inside OpenCode. Always block applies everywhere.".into()),
                Row::Buttons(vec![("Append rule", Action::AppendAgentRule)]),
            ]);
        }
        form.rows.extend([Row::Input("Description", DESC), Row::Area("Instructions", SYSTEM, 106.0)]);
        if linked.is_empty() {
            form.rows.extend([
                Row::Toggle("Make available to Claude as a worker", OFFER),
                Row::Text("Claude can call this name.".into()),
            ]);
        } else {
            form.rows.push(Row::Heading("Used by".into()));
            form.rows.extend(linked.iter().map(|name| Row::Link(name.clone(), Action::OpenAgentWorker(name.clone()))));
        }
        if form.flag(OFFER) {
            form.rows.extend([
                Row::Input("Worker name", WORKER),
                Row::Toggle("Accept only read-only jobs", READ_ONLY),
                Row::Text("Claude’s edit requests will be declined before this worker starts.".into()),
            ]);
        }
        form.rows.push(Row::Disclosure("Where this agent appears", APPEARANCE));
        if form.flag(APPEARANCE) {
            form.rows.extend([
                Row::Choice("Where can I use this in OpenCode?", MODE, mode_choices()),
                Row::Text("Claude worker access is controlled above.".into()),
                Row::Toggle("Hide from OpenCode’s agent picker", HIDDEN),
                Row::Text("A configured worker can still call this agent by name.".into()),
                Row::Toggle("Enable this agent", ENABLED),
                Row::Text(if linked.is_empty() {
                    "Workers that depend on a disabled agent cannot use it.".into()
                } else {
                    format!("Workers that depend on a disabled agent cannot use it. Used by {}.", linked.join(", "))
                }),
            ]);
        }
    }

    fn edited_agent_rules(&self) -> Result<Option<Vec<Value>>, String> {
        let text = self.area_text(RULES).trim();
        if text.is_empty() {
            return Ok(None);
        }
        let rules: Vec<Value> =
            serde_json::from_str(text).map_err(|e| format!("Enter an ordered array of permission rules. {e}"))?;
        for (index, rule) in rules.iter().enumerate() {
            if string(&rule["action"]).is_empty()
                || string(&rule["resource"]).is_empty()
                || !matches!(string(&rule["effect"]), "allow" | "ask" | "deny")
            {
                return Err(format!(
                    "Rule {} needs an action, a resource, and an allow, ask or deny effect.",
                    index + 1
                ));
            }
        }
        Ok(Some(rules))
    }

    fn mark_custom_agent_rules(&mut self) {
        if self.pending_agent_preset().is_none() {
            self.form_input(PRESET, AgentPreset::Custom.label(), false);
        }
        if let Some(form) = &mut self.studio.form {
            form.modified = true;
        }
    }

    fn agent_preset(&self) -> AgentPreset {
        let label = self.input(PRESET);
        AgentPreset::ALL.into_iter().find(|preset| preset.label() == label).unwrap_or(AgentPreset::Custom)
    }

    pub(super) fn agent_field_edited(&mut self, n: u16) {
        let Some(form) = &mut self.studio.form else { return };
        if !matches!(form.edit, Edit::Agent(None, _)) {
            return;
        }
        match n {
            NAME => {
                form.flags.insert(NAME_EDITED);
                self.sync_worker_name();
            }
            WORKER => {
                form.flags.insert(WORKER_NAME_EDITED);
            }
            _ => {}
        }
    }

    fn sync_worker_name(&mut self) {
        if self.studio.form.as_ref().is_some_and(|form| !form.flag(WORKER_NAME_EDITED)) {
            self.form_input(WORKER, &self.input(NAME), false);
        }
    }

    fn pending_agent_preset(&self) -> Option<PendingPreset> {
        self.studio.form.as_ref()?.agent_preset_edits.as_ref()?.pending
    }

    fn current_preset_fields(&self) -> [String; 3] {
        [self.area_text(RULES).into(), self.input(DESC), self.area_text(SYSTEM).into()]
    }

    fn preset_conflicts(&self, next: &[String; 3]) -> [bool; 3] {
        let current = self.current_preset_fields();
        let edits = self.studio.form.as_ref().unwrap().agent_preset_edits.as_ref().unwrap();
        std::array::from_fn(|i| {
            !current[i].trim().is_empty() && current[i] != edits.baseline[i] && current[i] != next[i]
        })
    }

    pub(super) fn agent_form_choice(&mut self, n: u16) {
        if !matches!(self.studio.form.as_ref().map(|form| &form.edit), Some(Edit::Agent(..))) {
            return;
        }
        let preset = self.agent_preset();
        match n {
            PRESET => {
                self.apply_agent_preset(preset);
                self.refresh_agent_form();
            }
            MODEL => self.suggest_agent_name(preset),
            _ => {}
        }
    }

    fn set_preset_fields(&mut self, next: &[String; 3], update: [bool; 3]) {
        let current = self.current_preset_fields();
        if update[0] && current[0] != next[0] {
            self.form_area(RULES, &next[0]);
        }
        if update[1] && current[1] != next[1] {
            self.form_input(DESC, &next[1], false);
        }
        if update[2] && current[2] != next[2] {
            self.form_area(SYSTEM, &next[2]);
        }
    }

    fn apply_agent_preset(&mut self, preset: AgentPreset) {
        let next = preset_fields(preset);
        let named = preset != AgentPreset::Custom;
        let [rules, description, instructions] = self.preset_conflicts(&next);
        let held = [rules, named && description, named && instructions];
        self.set_preset_fields(&next, [!held[0], named && !held[1], named && !held[2]]);
        let pending = held.into_iter().any(|held| held).then_some(PendingPreset { preset, held });
        let form = self.studio.form.as_mut().unwrap();
        let edits = form.agent_preset_edits.as_mut().unwrap();
        edits.pending = pending;
        if !named {
            edits.baseline[0].clear();
            return;
        }
        edits.baseline = next;
        if matches!(form.edit, Edit::Agent(None, _)) {
            if !form.flag(AGENT_ONLY) {
                form.flags.insert(OFFER);
            }
            if preset.read_only() {
                form.flags.insert(READ_ONLY);
            } else {
                form.flags.remove(&READ_ONLY);
            }
        }
        self.suggest_agent_name(preset);
    }

    fn suggest_agent_name(&mut self, preset: AgentPreset) {
        let Some(form) = self.studio.form.as_ref() else { return };
        let Edit::Agent(None, from_model) = &form.edit else { return };
        if form.flag(NAME_EDITED) || preset == AgentPreset::Custom {
            return;
        }
        let model = ModelRef::parse(&json!(self.input(MODEL)));
        let name = if model.model.is_empty() {
            String::new()
        } else {
            let suffix = if *from_model && preset == AgentPreset::Implementer { "" } else { preset.suffix() };
            format!("{}{suffix}", local::agent_name_for(&model.model))
        };
        self.form_input(NAME, &name, false);
        self.sync_worker_name();
    }

    fn import_agent_form(&mut self) {
        let candidates = local::import_candidates_for_config(&self.studio.catalog, self.config());
        self.begin_form();
        self.form_input(MODE, "all", false);
        self.form_input(POLICY, "ask", false);
        let mut rows = vec![
            Row::Choice("Mode for all", MODE, mode_choices()),
            Row::Choice("Edits & shell for all", POLICY, policy_choices()),
            Row::Buttons(vec![("Select all", Action::MarkAll(true)), ("Select none", Action::MarkAll(false))]),
        ];
        let mut group = "";
        let mut marked = std::collections::BTreeSet::new();
        for (i, item) in candidates.iter().take(usize::from(u16::MAX - IMPORT_NAME)).enumerate() {
            if item.provider != group {
                group = &item.provider;
                rows.push(Row::Heading(group.into()));
            }
            rows.push(Row::Check(
                format!("{} · {}{}", item.label, item.id, if item.exists { " · Has an agent" } else { "" }),
                i,
            ));
            let n = IMPORT_NAME + i as u16;
            self.form_input(n, &item.name, false);
            rows.push(Row::Input("Agent name", n));
            if !item.exists {
                marked.insert(i);
            }
        }
        if candidates.is_empty() {
            rows = vec![Row::Text("No eligible models.".into())];
        }
        let mut form = Form::new(
            "Import agents from OpenCode",
            Edit::ImportAgents,
            if candidates.is_empty() { "" } else { "Import to draft" },
            rows,
        );
        form.marked = marked;
        self.studio.import_agents = candidates;
        self.open_form(form);
    }

    pub(super) fn submit_agent_form(&mut self, form: &Form) -> Result<(), String> {
        match &form.edit {
            Edit::DeleteAgent(name) => local::remove_agent_and_offers(self.draft_mut()?, name),
            Edit::Agent(previous, from_model) => {
                let mut agent = previous.as_ref().map_or(json!({}), |id| self.config()["agents"][id].clone());
                let mode = self.input(MODE);
                agent["mode"] = json!(mode);
                let model = self.input(MODEL);
                if *from_model {
                    local::check_gateway_agent_target(self.config(), &ModelRef::parse(&json!(model)))?;
                }
                if ModelRef::parse(&agent["model"]).format() != model {
                    local::set_path(&mut agent, &["model"], optional(model));
                }
                local::set_path(&mut agent, &["description"], optional(self.input(DESC)));
                local::set_path(&mut agent, &["system"], optional(self.area_text(SYSTEM).to_owned()));
                local::set_path(&mut agent, &["hidden"], form.flag(HIDDEN).then(|| json!(true)));
                local::set_path(&mut agent, &["disabled"], (!form.flag(ENABLED)).then(|| json!(true)));
                if previous.is_none() || agent_permission_text(&agent) != self.area_text(RULES) {
                    if let Some(rules) = self.edited_agent_rules()? {
                        let mut key = rules_key(&agent);
                        if key == "permission" && !agent[key].is_array() {
                            local::set_path(&mut agent, &[key], None);
                            key = "permissions";
                        }
                        local::set_path(&mut agent, &[key], Some(Value::Array(rules)));
                    } else {
                        local::set_path(&mut agent, &["permissions"], None);
                        local::set_path(&mut agent, &["permission"], None);
                        // Legacy boolean tool switches are also local permission rules.
                        if agent["tools"].as_object().is_some_and(|tools| tools.values().all(Value::is_boolean)) {
                            local::set_path(&mut agent, &["tools"], None);
                        }
                    }
                }
                let name = self.input(NAME);
                let worker = self.input(WORKER);
                let worker = if worker.is_empty() { name.as_str() } else { worker.as_str() };
                local::put_agent(
                    self.draft_mut()?,
                    previous.as_deref(),
                    &name,
                    agent,
                    form.flag(OFFER).then_some((worker, form.flag(READ_ONLY))),
                )?;
                self.studio.agent = Some(name);
            }
            Edit::ImportAgents => {
                let picks: Vec<_> = form
                    .marked
                    .iter()
                    .filter_map(|i| {
                        self.studio
                            .import_agents
                            .get(*i)
                            .map(|item| (item.clone(), self.input(IMPORT_NAME + *i as u16)))
                    })
                    .collect();
                let refs: Vec<_> = picks.iter().map(|(item, name)| (item, name.as_str())).collect();
                let mode = AgentMode::of(&json!({"mode":self.input(MODE)}));
                let policy = parse_policy(&self.input(POLICY));
                let d = self.studio.draft.as_mut().ok_or("Load configuration first.")?;
                local::import_agents(d.opencode_mut(), &refs, mode, policy)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

fn mode_choices() -> Vec<Choice> {
    options(&[("subagent", "Delegated tasks"), ("primary", "Main conversation"), ("all", "Both")])
}
fn policy_choices() -> Vec<Choice> {
    options(&[("ask", "Ask first"), ("deny", "Blocked"), ("allow", "Allowed")])
}
fn mode_label(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Subagent => "Delegated tasks",
        AgentMode::Primary => "Main conversation",
        AgentMode::All => "Both",
    }
}
fn parse_policy(id: &str) -> EditPolicy {
    match id {
        "deny" => EditPolicy::Deny,
        "allow" => EditPolicy::Allow,
        _ => EditPolicy::Ask,
    }
}

fn permission_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(rules)) if rules.is_empty() => "[]".into(),
        Some(Value::Array(rules)) => {
            format!("[\n  {}\n]", rules.iter().map(Value::to_string).collect::<Vec<_>>().join(",\n  "))
        }
        Some(value) => serde_json::to_string_pretty(value).unwrap(),
        None => String::new(),
    }
}

fn preset_fields(preset: AgentPreset) -> [String; 3] {
    let (description, instructions) = preset.copy();
    [permission_text(preset.rules().map(Value::Array).as_ref()), description.into(), instructions.into()]
}

fn agent_permission_text(agent: &Value) -> String {
    let raw = agent.get(rules_key(agent));
    if !raw.is_some_and(Value::is_array) {
        if let Some(rules) = local::ordered_permissions(agent).filter(|rules| !rules.is_empty()) {
            return permission_text(Some(&Value::Array(rules.into_owned())));
        }
    }
    permission_text(raw)
}

fn rules_key(agent: &Value) -> &'static str {
    if agent["permissions"].is_null() && agent.get("permission").is_some() {
        "permission"
    } else {
        "permissions"
    }
}

#[cfg(test)]
mod tests {
    use super::super::review_regressions::app;
    use super::*;
    use crate::app::FieldId;

    fn choose(app: &mut App, preset: AgentPreset) {
        app.studio_action(Action::PickField(PRESET));
        let index = AgentPreset::ALL.iter().position(|p| *p == preset).unwrap();
        app.studio_action(Action::Pick(index));
    }

    #[test]
    fn named_roles_stage_permissions_and_reopen_with_the_same_preset() {
        for preset in AgentPreset::ALL.into_iter().filter(|p| *p != AgentPreset::Custom) {
            let (_dir, mut app) = app();
            app.agent_action(Action::Agent(None, None)).unwrap();
            app.set_field_text(FieldId::Studio(NAME), "my-agent");
            app.local_field_edited(FieldId::Studio(NAME));
            choose(&mut app, preset);
            app.submit_studio().unwrap();
            let agent = &app.config()["agents"]["my-agent"];
            let (description, instructions) = preset.copy();
            assert_eq!(agent["mode"], "subagent");
            assert_eq!(agent["description"], description);
            assert_eq!(agent["system"], instructions);
            assert_eq!(agent["permissions"].as_array(), preset.rules().as_ref());
            let worker = &app.workers_document()["workers"]["my-agent"];
            assert_eq!(worker["agent"], "my-agent");
            assert_eq!(local::worker_declines_edits(worker, true), preset.read_only());
            app.agent_action(Action::Agent(Some("my-agent".into()), None)).unwrap();
            assert_eq!(app.agent_preset(), preset);
            assert!(!app.studio.form.as_ref().unwrap().flag(OFFER));
        }
    }

    #[test]
    fn preset_switch_updates_untouched_fields_without_confirmation() {
        let (_dir, mut app) = app();
        app.agent_action(Action::Agent(None, None)).unwrap();
        app.form_area(SYSTEM, "");
        choose(&mut app, AgentPreset::Researcher);
        assert!(app.pending_agent_preset().is_none());
        assert_eq!(app.current_preset_fields(), preset_fields(AgentPreset::Researcher));
        assert!(app.studio.form.as_ref().unwrap().flag(READ_ONLY));
    }

    #[test]
    fn preset_switch_confirms_only_edited_fields_and_supports_replace_and_keep() {
        for replace in [true, false] {
            let (_dir, mut app) = app();
            app.agent_action(Action::Agent(None, None)).unwrap();
            app.set_field_text(FieldId::Studio(NAME), "my-worker");
            app.local_field_edited(FieldId::Studio(NAME));
            let rules = json!([{"action":"read","resource":"docs/*","effect":"allow"}]);
            app.form_area(RULES, &permission_text(Some(&rules)));
            app.form_area(SYSTEM, "My instructions.");
            let prior = app.current_preset_fields();
            let target = preset_fields(AgentPreset::Reviewer);
            choose(&mut app, AgentPreset::Reviewer);
            assert_eq!(app.pending_agent_preset().map(|pending| pending.preset), Some(AgentPreset::Reviewer));
            assert_eq!(app.current_preset_fields(), [prior[0].clone(), target[1].clone(), prior[2].clone()]);
            let form = app.studio.form.as_ref().unwrap();
            assert!(!form.allowed);
            assert!(form.flag(OFFER) && form.flag(READ_ONLY));
            assert!(form.rows.iter().any(|row| matches!(row, Row::Text(text) if
                text == "Replace your edited rules and instructions with the Read-only reviewer preset?")));
            assert!(form.rows.windows(2).any(|rows| matches!(rows,
                [Row::Text(note), Row::PermissionPreview(preview)]
                if note == "Showing your current rules until you choose Replace or Keep mine"
                    && preview[0].1.contains("Bridge declines before launch"))));
            app.submit_studio().unwrap();
            assert!(app.config()["agents"]["my-worker"].is_null());
            app.studio_action(Action::ResolveAgentPreset(replace));
            assert!(app.pending_agent_preset().is_none());
            assert!(app.studio.form.as_ref().unwrap().allowed);
            assert_eq!(app.input(DESC), target[1]);
            assert_eq!(app.area_text(RULES), if replace { &target[0] } else { &prior[0] });
            assert_eq!(app.area_text(SYSTEM), if replace { &target[2] } else { &prior[2] });
            choose(&mut app, AgentPreset::TestRunner);
            assert_eq!(app.pending_agent_preset().is_some(), !replace, "kept edits remain protected");
        }
    }

    #[test]
    fn preset_switch_keep_mine_preserves_an_edited_description() {
        let (_dir, mut app) = app();
        app.agent_action(Action::Agent(None, None)).unwrap();
        app.set_field_text(FieldId::Studio(DESC), "My description.");
        choose(&mut app, AgentPreset::Reviewer);
        assert_eq!(app.pending_agent_preset().map(|pending| pending.preset), Some(AgentPreset::Reviewer));
        let values = preset_fields(AgentPreset::Reviewer);
        let expected = [values[0].clone(), "My description.".into(), values[2].clone()];
        assert_eq!(app.current_preset_fields(), expected);
        app.studio_action(Action::ResolveAgentPreset(false));
        assert_eq!(app.current_preset_fields(), expected);
    }

    #[test]
    fn preset_preview_shows_reviewer_rules_while_only_description_waits() {
        let (_dir, mut app) = app();
        app.agent_action(Action::Agent(None, None)).unwrap();
        app.set_field_text(FieldId::Studio(DESC), "My description.");
        choose(&mut app, AgentPreset::Reviewer);
        let form = app.studio.form.as_ref().unwrap();
        assert!(!form.allowed);
        assert!(form.flag(OFFER) && form.flag(READ_ONLY));
        assert!(form.rows.iter().any(|row| matches!(row, Row::Text(text) if
            text == "Replace your edited description with the Read-only reviewer preset?")));
        assert!(!form.rows.iter().any(|row| matches!(row, Row::Text(text) if
            text.starts_with("Showing your current rules"))));
        let expected = local::permission_preview(
            app.config(),
            &json!({"permissions": AgentPreset::Reviewer.rules()}),
            &json!({"readOnly": true}),
        );
        assert!(form.rows.iter().any(|row| matches!(row, Row::PermissionPreview(rows) if *rows == expected)));
    }

    #[test]
    fn editing_a_legacy_agent_preserves_its_permission_shape_on_save() {
        let (_dir, mut app) = app();
        let old = json!({"edit":"ask","bash":{"*":"ask","git status *":"allow"}});
        app.draft_mut().unwrap().opencode_mut()["agents"]["legacy"] = json!({"permission":old});
        app.agent_action(Action::Agent(Some("legacy".into()), None)).unwrap();
        assert_eq!(app.edited_agent_rules().unwrap().unwrap()[1]["action"], "shell");
        assert!(app
            .studio
            .form
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .any(|row| matches!(row, Row::PermissionPreview(rows) if rows[0].1.contains("git status *"))));
        app.submit_studio().unwrap();
        assert_eq!(app.config()["agents"]["legacy"]["permission"], old);
    }

    #[test]
    fn fresh_custom_omits_rules_and_editing_custom_preserves_rule_order() {
        let (_dir, mut app) = app();
        app.agent_action(Action::AgentOnly).unwrap();
        assert_eq!(app.agent_preset(), AgentPreset::Custom);
        assert!(app.input(DESC).is_empty() && app.area_text(SYSTEM).is_empty());
        app.set_field_text(FieldId::Studio(NAME), "custom-agent");
        app.submit_studio().unwrap();
        assert!(app.config()["agents"]["custom-agent"].get("permissions").is_none());
        assert!(app.workers_document()["workers"]["custom-agent"].is_null());

        let mut rules = AgentPreset::Reviewer.rules().unwrap();
        rules.swap(0, 1);
        app.draft_mut().unwrap().opencode_mut()["agents"]["custom-agent"]["permissions"] = json!(rules);
        app.agent_action(Action::Agent(Some("custom-agent".into()), None)).unwrap();
        assert_eq!(app.agent_preset(), AgentPreset::Custom);
        choose(&mut app, AgentPreset::TestRunner);
        app.studio_action(Action::ResolveAgentPreset(true));
        app.refresh_agent_form();
        assert!(app
            .studio
            .form
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .any(|r| matches!(r, Row::Disclosure("Before this change", _))));
        choose(&mut app, AgentPreset::Custom);
        assert!(app.pending_agent_preset().is_none());
        assert!(app.edited_agent_rules().unwrap().is_none());
        let (description, instructions) = AgentPreset::TestRunner.copy();
        assert_eq!(app.input(DESC), description);
        assert_eq!(app.area_text(SYSTEM), instructions);
        app.form_area(RULES, &permission_text(Some(&json!(rules))));
        app.submit_studio().unwrap();
        assert_eq!(app.config()["agents"]["custom-agent"]["permissions"], json!(rules));
    }

    #[test]
    fn custom_confirms_edited_rules_and_saves_an_inherited_policy_without_losing_prose() {
        for replace in [false, true] {
            let (_dir, mut app) = app();
            app.agent_action(Action::AgentOnly).unwrap();
            app.set_field_text(FieldId::Studio(NAME), "custom-agent");
            app.local_field_edited(FieldId::Studio(NAME));
            let rules = json!([{"action":"shell","resource":"pwd","effect":"allow"}]);
            app.form_area(RULES, &permission_text(Some(&rules)));
            app.set_field_text(FieldId::Studio(DESC), "My description");
            app.form_area(SYSTEM, "My instructions");
            choose(&mut app, AgentPreset::Custom);
            let form = app.studio.form.as_ref().unwrap();
            assert!(!form.allowed);
            assert!(form.rows.iter().any(|row| matches!(row, Row::Text(text)
                if text == "Replace your edited rules with the Custom preset?")));
            app.submit_studio().unwrap();
            assert!(app.config()["agents"]["custom-agent"].is_null());
            app.studio_action(Action::ResolveAgentPreset(replace));
            assert!(app.pending_agent_preset().is_none());
            app.submit_studio().unwrap();
            let saved = &app.config()["agents"]["custom-agent"];
            assert_eq!(saved.get("permissions"), (!replace).then_some(&rules));
            assert_eq!(saved["description"], "My description");
            assert_eq!(saved["system"], "My instructions");
            app.agent_action(Action::Agent(Some("custom-agent".into()), None)).unwrap();
            assert_eq!(app.agent_preset(), AgentPreset::Custom);
        }
    }
}
