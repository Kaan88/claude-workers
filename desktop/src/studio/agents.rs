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
        let filter = self.studio_toolbar(v, "Default agent", &default, Action::DefaultAgent);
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
        let mut cols = vec![Col::new("Agent", 1.05), Col::new("Model", 2.1), Col::new("Mode", 0.65)];
        if !narrow {
            cols.extend([Col::new("Edits", 0.65), Col::new("Worker", 1.0)]);
        }
        cols.extend([Col::fixed("Enabled", 74.0), Col::fixed("Actions", 104.0)]);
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
                    Cell::Text(mode_label(a.mode).into()),
                ];
                if !narrow {
                    cells.push(Cell::Text(policy_label(local::edit_policy(&d.opencode()["agents"][a.name])).into()));
                    let workers = local::workers_of_agent(d.workers(), a.name);
                    cells.push(if workers.is_empty() {
                        Cell::Muted("Not a worker".into())
                    } else {
                        Cell::Text(workers.join(", "))
                    });
                }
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
            let workers = if offers.is_empty() { "Not a worker".into() } else { offers.join(", ") };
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
                    ("Worker", workers),
                    ("Overrides", if a.builtin { "Built-in agent".into() } else { String::new() }),
                    ("Model", if narrow { model } else { String::new() }),
                ],
            ) + 12.0;
            let offer = if offers.is_empty() {
                ("Offer as worker", Action::OfferAgent(a.name.into()))
            } else {
                ("Open worker", Action::OpenAgentWorker(a.name.into()))
            };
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
                    (offer.0, Kind::Subtle, (a.enabled && !self.studio.save_busy).then_some(offer.1)),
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
                self.open_picker("Default agent", choices, PickTarget::DefaultAgent);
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
                if draft.opencode()["agents"][&name]["disabled"] != true &&
                    local::workers_of_agent(draft.workers(), &name).is_empty()
                {
                    buttons.push(("Offer as worker", Action::OfferAgent(name.clone())));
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
                let offers: Vec<_> = local::workers_of_agent(self.draft_mut()?.workers(), &name)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                if offers.len() == 1 {
                    self.studio.worker = offers.into_iter().next();
                    self.show(Page::Workers);
                } else if !offers.is_empty() {
                    self.open_picker(
                        "Open worker",
                        offers.into_iter().map(|n| Choice::new(n.clone(), n)).collect(),
                        PickTarget::OpenWorker,
                    );
                }
            }
            Action::ImportAgents => self.import_agent_form(),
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
        let review = model.is_some();
        let selected = model.unwrap_or_else(|| ModelRef::parse(&a["model"]).format());
        let model_choices = self.model_picker(&selected, "OpenCode default model");
        let initial = previous.clone().unwrap_or_else(|| if review { "review-sol".into() } else { String::new() });
        let mode = if previous.is_none() { "subagent" } else { AgentMode::of(&a).as_str() };
        let policy = if previous.is_some() {
            policy_id(local::edit_policy(&a))
        } else if review {
            "deny"
        } else {
            "ask"
        };
        self.begin_form();
        for (id, value) in [
            (NAME, initial.as_str()),
            (MODEL, selected.as_str()),
            (MODE, mode),
            (POLICY, policy),
            (DESC, string(&a["description"])),
            (WORKER, if review { "gateway-reviewer" } else { initial.as_str() }),
        ] {
            self.form_input(id, value, false);
        }
        self.form_area(SYSTEM, string(&a["system"]));
        let rows = vec![
            Row::Input("Name", NAME),
            Row::Choice("Model and effort", MODEL, model_choices),
            Row::Choice("Mode", MODE, mode_choices()),
            Row::Input("Description", DESC),
            Row::Choice("Edits & shell", POLICY, policy_choices()),
            Row::Toggle("Hidden", HIDDEN),
            Row::Toggle("Enabled", ENABLED),
            Row::Area("Instructions", SYSTEM, 106.0),
            Row::Toggle("Offer as worker", OFFER),
        ];
        let mut form = Form::new(
            if previous.is_some() { "Edit agent" } else { "New agent" },
            Edit::Agent(previous, review),
            "Apply to draft",
            rows,
        );
        form.required = vec![NAME];
        form.flags = [
            (HIDDEN, a["hidden"] == true),
            (ENABLED, a["disabled"] != true),
            (OFFER, review),
            (READ_ONLY, review),
        ]
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect();
        self.open_form(form);
        self.refresh_agent_form();
    }

    pub(super) fn refresh_agent_form(&mut self) {
        let Some(form) = self.studio.form.as_mut().filter(|f| matches!(f.edit, Edit::Agent(..))) else { return };
        form.rows.truncate(9);
        form.required.truncate(1);
        if form.flag(OFFER) {
            form.rows.extend([Row::Input("Worker name", WORKER), Row::Toggle("Read-only worker", READ_ONLY)]);
            form.required.push(WORKER);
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
            Edit::Agent(previous, review) => {
                let mut agent = previous.as_ref().map_or(json!({}), |id| self.config()["agents"][id].clone());
                let old_policy = local::edit_policy(&agent);
                let mode = self.input(MODE);
                agent["mode"] = json!(mode);
                let model = self.input(MODEL);
                if *review {
                    local::check_gateway_agent_target(self.config(), &ModelRef::parse(&json!(model)))?;
                }
                if ModelRef::parse(&agent["model"]).format() != model {
                    local::set_path(&mut agent, &["model"], optional(model));
                }
                local::set_path(&mut agent, &["description"], optional(self.input(DESC)));
                local::set_path(&mut agent, &["system"], optional(self.area_text(SYSTEM).to_owned()));
                local::set_path(&mut agent, &["hidden"], form.flag(HIDDEN).then(|| json!(true)));
                local::set_path(&mut agent, &["disabled"], (!form.flag(ENABLED)).then(|| json!(true)));
                let policy = parse_policy(&self.input(POLICY));
                if previous.is_none() || policy != old_policy {
                    local::set_edit_policy(&mut agent, policy);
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
    options(&[("subagent", "Subagent"), ("primary", "Primary"), ("all", "Both")])
}
fn policy_choices() -> Vec<Choice> {
    options(&[("ask", "Ask first"), ("deny", "Blocked"), ("allow", "Allowed")])
}
fn mode_label(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Subagent => "Subagent",
        AgentMode::Primary => "Primary",
        AgentMode::All => "Both",
    }
}
fn policy_label(policy: EditPolicy) -> &'static str {
    match policy {
        EditPolicy::Ask => "Ask first",
        EditPolicy::Deny => "Blocked",
        EditPolicy::Allow => "Allowed",
    }
}
fn policy_id(policy: EditPolicy) -> &'static str {
    match policy {
        EditPolicy::Ask => "ask",
        EditPolicy::Deny => "deny",
        EditPolicy::Allow => "allow",
    }
}
fn parse_policy(id: &str) -> EditPolicy {
    match id {
        "deny" => EditPolicy::Deny,
        "allow" => EditPolicy::Allow,
        _ => EditPolicy::Ask,
    }
}
