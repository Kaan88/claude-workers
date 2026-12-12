use super::view::View;
use super::{act, matches_filter, optional, options, string, Action, Choice, Edit, Form, PickTarget, Row};
use crate::app::{App, Page};
use crate::local::{self, AgentMode, EditPolicy, ModelRef};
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
const IMPORT_NAME: u16 = 100;

impl App {
    pub(super) fn paint_agents(&mut self, v: &mut View) {
        v.head(
            "Agents",
            "Named OpenCode agents and the workers that use them",
            &[
                ("New agent", Kind::Primary, Some(Action::Agent(None, None))),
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
                cells.push(Cell::Buttons(vec![(label, Kind::Subtle, action.map(act))]));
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
            let policy = local::edit_policy(&d.opencode()["agents"][a.name]);
            let permission = match policy {
                EditPolicy::Deny => "Edits, shell and further delegation blocked",
                EditPolicy::Ask => "Ask before edits and shell commands",
                EditPolicy::Allow => "Allowed with the configured permission rules",
            };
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
                    ("Permissions", permission.into()),
                    ("Overrides", if a.builtin { "Built-in agent".into() } else { String::new() }),
                    ("Model", if narrow { model } else { String::new() }),
                ],
            ) + 12.0;
            if !offers.is_empty() {
                v.heading("Used by");
            }
            for worker in offers {
                let access = if d.workers()["workers"][worker]["readOnly"] == true {
                    "Read-only jobs"
                } else {
                    "Read-only and edit jobs"
                };
                v.text(access, Level::Plain);
                v.draw_buttons(v.x, v.y, &[(worker, Kind::Subtle, Some(Action::OpenAgentWorker(worker.into())))]);
                v.y += 38.0;
            }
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
            Action::Agent(previous, model) => self.agent_form(previous, model),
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
                self.studio.worker = Some(name);
                self.close_studio_dialog();
                self.show(Page::Workers);
            }
            Action::ImportAgents => self.import_agent_form(),
            Action::AppendAgentRule => {
                let (action, resource, effect) = (self.input(RULE_ACTION), self.input(RESOURCE), self.input(EFFECT));
                if action.is_empty() || resource.is_empty() {
                    return Err("Enter both an action and a resource or command pattern.".into());
                }
                let mut rules = self.edited_agent_rules()?.unwrap_or_default();
                rules.push(json!({"action":action,"resource":resource,"effect":effect}));
                self.form_area(RULES, &serde_json::to_string_pretty(&rules).unwrap());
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
        let agent = &draft.opencode()["agents"][name];
        if !agent.is_object() || agent["disabled"] == true {
            return Err(format!("Agent \"{name}\" is unavailable."));
        }
        if !local::workers_of_agent(draft.workers(), name).is_empty() {
            return Ok(());
        }
        let mut worker = json!({ "runs": "opencode", "agent": name });
        if let Some(description) = agent["description"].as_str() {
            worker["description"] = json!(description);
        }
        local::put_worker(draft.workers_mut(), None, name, worker)?;
        self.studio.agent = Some(name.into());
        if review {
            self.save_action(Action::ReviewSave)
        } else {
            self.close_studio_dialog();
            self.queue_local_save(self.studio.draft.clone().ok_or("Load configuration first.")?)
        }
    }

    fn agent_form(&mut self, previous: Option<String>, model: Option<String>) {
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
        let rules = if previous.is_some() { a.get(rules_key(&a)).cloned() } else { Some(implementer_permissions()) };
        let preset = if rules.as_ref() == Some(&implementer_permissions()) { "implementer" } else { "custom" };
        self.begin_form();
        for (id, value) in [
            (NAME, initial.as_str()),
            (MODEL, selected.as_str()),
            (MODE, mode),
            (PRESET, preset),
            (RULE_ACTION, "shell"),
            (RESOURCE, ""),
            (EFFECT, "ask"),
            (DESC, if from_model { "Implement and verify changes." } else { string(&a["description"]) }),
            (WORKER, initial.as_str()),
        ] {
            self.form_input(id, value, false);
        }
        self.form_area(
            SYSTEM,
            if from_model { "Make the requested change and verify it." } else { string(&a["system"]) },
        );
        self.form_area(RULES, &permission_text(rules.as_ref()));
        let rows = vec![
            Row::Choice("Job preset", PRESET, options(&[("implementer", "Implementer"), ("custom", "Custom")])),
            Row::Input("Name", NAME),
            Row::Choice("Model and effort", MODEL, model_choices),
        ];
        let mut form = Form::new(
            if previous.is_some() { "Edit agent" } else { "New agent" },
            Edit::Agent(previous, from_model),
            "Apply to draft",
            rows,
        );
        form.required = vec![NAME];
        form.flags = [(HIDDEN, a["hidden"] == true), (ENABLED, a["disabled"] != true), (OFFER, from_model)]
            .into_iter()
            .filter_map(|(n, on)| on.then_some(n))
            .collect();
        self.open_form(form);
        self.refresh_agent_form();
    }

    pub(super) fn refresh_agent_form(&mut self) {
        let Some(form) = self.studio.form.as_ref() else { return };
        let (linked, all_read_only) = match &form.edit {
            Edit::Agent(previous, _) => {
                let workers = self.workers_document();
                let names = previous.as_ref().map(|name| local::workers_of_agent(workers, name)).unwrap_or_default();
                let read_only = !names.is_empty()
                    && names.iter().all(|name| local::worker_declines_edits(&workers["workers"][name], true));
                (names.join(", "), read_only)
            }
            _ => return,
        };
        let read_only = if form.flag(OFFER) { form.flag(READ_ONLY) } else { all_read_only };
        let exact = form.flag(EXACT);
        if self.input(PRESET) == "implementer"
            && self.edited_agent_rules().ok().flatten().as_ref() != implementer_permissions().as_array()
        {
            self.mark_custom_agent_rules();
        }
        let preview = self.edited_agent_rules().map(|rules| {
            let a = json!({"permissions": rules});
            local::permission_preview(self.config(), &a, &json!({"readOnly":read_only}))
        });
        let form = self.studio.form.as_mut().unwrap();
        form.rows.truncate(3);
        form.rows.push(Row::Heading("What this agent can do".into()));
        form.rows.push(Row::Text(
            "Global configuration · Project overrides, saved approvals and tool availability can affect these results."
                .into(),
        ));
        match preview {
            Ok(rows) => form.rows.push(Row::Facts(rows)),
            Err(message) => form.rows.push(Row::Text(message)),
        }
        form.rows.push(Row::Disclosure("Exact permission rules", EXACT));
        if exact {
            form.rows.extend([
                Row::Text("Last matching rule wins. Edit the ordered JSON array to change, remove, or reorder rules.".into()),
                Row::Area("Ordered rules", RULES, 172.0),
                Row::Input("Action", RULE_ACTION),
                Row::Input("Resource or command", RESOURCE),
                Row::Choice("Rule effect", EFFECT, options(&[("allow", "Allow automatically"), ("ask", "Require approval"), ("deny", "Always block")])),
                Row::Text("Allow runs in all three contexts. Require approval blocks unresolved requests in read-only jobs, runs automatically in edit jobs, and prompts inside OpenCode. Always block applies everywhere.".into()),
                Row::Buttons(vec![("Append rule", Action::AppendAgentRule)]),
            ]);
        }
        form.rows.extend([Row::Input("Description", DESC), Row::Area("Instructions", SYSTEM, 106.0)]);
        form.required.truncate(1);
        form.rows.extend([
            Row::Toggle("Make available to Claude as a worker", OFFER),
            Row::Text("Claude can call this name.".into()),
        ]);
        if form.flag(OFFER) {
            form.rows.extend([
                Row::Input("Worker name", WORKER),
                Row::Toggle("Accept only read-only jobs", READ_ONLY),
                Row::Text("Claude’s edit requests will be declined before this worker starts.".into()),
            ]);
            form.required.push(WORKER);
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
                    format!("Workers that depend on a disabled agent cannot use it. Used by {linked}.")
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
        self.form_input(PRESET, "custom", false);
        if let Some(form) = &mut self.studio.form {
            form.modified = true;
        }
    }

    pub(super) fn agent_form_choice(&mut self, n: u16, value: &str) {
        if n == PRESET
            && value == "implementer"
            && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::Agent(..)))
        {
            self.form_area(RULES, &serde_json::to_string_pretty(&implementer_permissions()).unwrap());
        }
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
                let key = rules_key(&agent);
                if previous.is_none() || permission_text(agent.get(key)) != self.area_text(RULES) {
                    local::set_path(&mut agent, &[key], self.edited_agent_rules()?.map(Value::Array));
                }
                let worker = self.input(WORKER);
                let name = self.input(NAME);
                local::put_agent(
                    self.draft_mut()?,
                    previous.as_deref(),
                    &name,
                    agent,
                    form.flag(OFFER).then_some((worker.as_str(), form.flag(READ_ONLY))),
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
    value.map(|r| serde_json::to_string_pretty(r).unwrap()).unwrap_or_default()
}

fn rules_key(agent: &Value) -> &'static str {
    if agent.get("permissions").is_none() && agent.get("permission").is_some() {
        "permission"
    } else {
        "permissions"
    }
}

fn implementer_permissions() -> Value {
    json!([
        {"action":"edit","resource":"*","effect":"ask"},
        {"action":"shell","resource":"*","effect":"ask"},
        {"action":"subagent","resource":"*","effect":"deny"},
        {"action":"shell","resource":"git status --short","effect":"allow"},
        {"action":"shell","resource":"git diff --stat","effect":"allow"}
    ])
}
