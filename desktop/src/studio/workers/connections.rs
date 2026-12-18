use super::*;
use crate::app::Act;
use crate::studio::ConnectionView;
use std::collections::BTreeMap;

fn model_users(config: &Value, file: &Value) -> BTreeMap<String, Vec<String>> {
    let mut users = BTreeMap::<String, Vec<String>>::new();
    let default = local::default_model(config).base();
    for (model, label) in [
        (default.clone(), "OpenCode default"),
        (local::ModelRef::parse(&config["small_model"]).base(), "OpenCode small model"),
    ] {
        if !model.is_empty() {
            users.entry(model).or_default().push(label.into());
        }
    }
    for a in local::agents(config) {
        let model = a.model.base();
        let model = if model.is_empty() { default.clone() } else { model };
        let status = if a.enabled { "" } else { " (disabled)" };
        users.entry(model).or_default().push(format!("Agent: {}{status}", a.name));
    }
    for w in local::workers(file).into_iter().filter(|w| w.runs == Some(WorkerRuns::OpenCode)) {
        let route = local::resolve_worker_route(config, &file["workers"][w.name], None);
        let status = match route.problem {
            Some(_) if !w.enabled => " (disabled)",
            Some(_) => " (check agent)",
            None => "",
        };
        let key = if route.model == "OpenCode default" { String::new() } else { route.model };
        users.entry(key).or_default().push(format!("Worker: {}{status}", w.name));
    }
    users
}

pub(super) fn access(config: &Value) -> &'static str {
    let server = &config["mcp"]["servers"]["cliworkers"];
    if server.is_null() {
        if config["mcp"]["cliworkers"].is_null() {
            "Off"
        } else {
            "Custom"
        }
    } else if server["enabled"] == false || server["disabled"] == true {
        "Disabled"
    } else if server["command"][1] == "--opencode-mcp" {
        "Configured"
    } else {
        "Custom"
    }
}

fn model_label(config: &Value, model: &str) -> String {
    let Some((id, name)) = model.split_once('/') else { return model.into() };
    let (name, suffix) = name.split_at(name.find('#').unwrap_or(name.len()));
    let provider = &config["providers"][id];
    let label = provider["name"].as_str().unwrap_or(id);
    let actual = provider["models"][name]["modelID"].as_str().unwrap_or(name);
    if actual == name {
        format!("{label} / {name}{suffix}")
    } else {
        format!("{label} / {name}{suffix} → {actual}")
    }
}

fn connection(v: &mut View, name: &str, route: &str, issue: Option<&str>, edit: Option<Action>) {
    let pal = v.ui.pal;
    let y = v.y;
    let x = v.x + 12.0;
    let right = v.x + v.w;
    let width = v.w - 94.0;
    v.p.fill(Rect::new(v.x, y, v.w, v.p.px()), pal.line);
    v.y += 10.0;
    v.y += v.p.paragraph(Face::Semibold, 14.0, x, v.y, width, name, pal.text) + 3.0;
    v.y += ui::para(v.p, x, v.y, width, route, 13.0, pal.muted);
    if let Some(issue) = issue {
        v.y += ui::para(v.p, x, v.y, width, issue, 13.0, ui::ink(&pal, Level::Warn));
    }
    v.y += 11.0;
    let bx = right - ui::Ui::small_button_w(v.p, "Edit") - 8.0;
    if let Some(edit) = edit {
        v.ui.small_button(v.p, bx, (v.y + y) / 2.0, "Edit", Kind::Secondary, Some(act(edit)));
    }
}

impl App {
    pub(in crate::studio) fn paint_connections(&self, v: &mut View) {
        let Some(d) = &self.studio.draft else { return };
        let config = d.opencode();
        let workers = local::workers(d.workers());
        let agents = local::agents(config);
        let view = self.studio.connections;
        let subtitle =
            if self.local_dirty() { "Preview of unsaved changes on this PC" } else { "Local configuration on this PC" };
        v.head("Connections", subtitle, &[]);
        let pal = v.ui.pal;
        let x = v.x;
        let gap = 12.0;
        let w = (v.w - 2.0 * gap) / 3.0;
        let gateway = self.conn_words().0;
        for (i, (name, detail, page)) in [
            ("Workers", format!("{} enabled", workers.iter().filter(|a| a.enabled).count()), Page::Workers),
            ("OpenCode agents", format!("{} enabled", agents.iter().filter(|a| a.enabled).count()), Page::Agents),
            ("Gateway", gateway, Page::Overview),
        ]
        .into_iter()
        .enumerate()
        {
            let left = x + i as f32 * (w + gap);
            let rect = Rect::new(left, v.y, w, 62.0);
            let action = Act::Nav(page);
            let bg = if v.ui.hover.as_ref() == Some(&action) { pal.on } else { pal.field };
            v.p.frame(rect, 7.0, bg, pal.line);
            v.p.text(Face::Semibold, 14.0, left + 12.0, v.y + 19.0, name, pal.text, w - 36.0);
            v.p.text(Face::Ui, 13.0, left + 12.0, v.y + 42.0, &detail, pal.muted, w - 24.0);
            v.p.text(Face::Ui, 18.0, rect.right() - 21.0, v.y + 19.0, "›", pal.muted, 16.0);
            v.ui.hit(rect, action);
        }
        v.y += 80.0;
        let tabs = [
            ("By worker", ConnectionView::Workers),
            ("By agent", ConnectionView::Agents),
            ("By model", ConnectionView::Models),
        ];
        let mut left = x;
        for (label, tab) in tabs {
            let kind = if view == tab { Kind::Primary } else { Kind::Secondary };
            left = v.ui.button(v.p, left, v.y, label, kind, Some(act(Action::Connections(tab)))).right() + 6.0;
        }
        if view != ConnectionView::Workers {
            let label = "Models & providers";
            let bx = x + v.w - ui::Ui::small_button_w(v.p, label);
            v.ui.small_button(v.p, bx, v.y + 16.0, label, Kind::Secondary, Some(Act::Nav(Page::Models)));
        } else {
            let label = format!("Workers in OpenCode: {}", access(config));
            v.right_buttons(v.y, &[(&label, Kind::Secondary, Some(Action::OpenCodeMcp))]);
        }
        v.y += 46.0;
        if view == ConnectionView::Models {
            v.text("OpenCode model assignments, including inherited defaults and worker overrides.", Level::Plain);
            let users = model_users(config, d.workers());
            if users.is_empty() {
                v.text("No OpenCode model assignments in this configuration.", Level::Plain);
            }
            for (model, owners) in users {
                let name = if model.is_empty() {
                    "OpenCode default (unspecified)".into()
                } else {
                    model_label(config, &model)
                };
                let edit = model.split_once('/').and_then(|(provider, id)| {
                    config["providers"][provider]["models"][id]
                        .is_object()
                        .then(|| Action::Model(provider.into(), Some(id.into())))
                });
                connection(v, &name, &owners.join("   ·   "), None, edit);
            }
        } else if view == ConnectionView::Agents {
            v.text("OpenCode can use an agent directly. Linked workers can override its model.", Level::Plain);
            if agents.is_empty() {
                v.text("No agents defined here. Open Agents to create or import one.", Level::Plain);
            }
            for a in agents {
                let linked = local::workers_of_agent(d.workers(), a.name);
                let model =
                    if a.model.base().is_empty() { local::default_model(config).format() } else { a.model.format() };
                let model = if model.is_empty() { "OpenCode default" } else { &model };
                let usage = if linked.is_empty() {
                    "No linked workers".into()
                } else {
                    format!("Workers: {}", linked.join(", "))
                };
                let model = model_label(config, model);
                connection(
                    v,
                    a.name,
                    &format!("{model}   ·   {usage}"),
                    (!a.enabled).then_some("Agent disabled"),
                    Some(Action::Agent(Some(a.name.into()), None)),
                );
            }
        } else {
            v.text(
                "Claude can call workers through the bridge. OpenCode can also use direct CLI workers.",
                Level::Plain,
            );
            if workers.is_empty() {
                v.text("No workers configured. Open Workers to add one or start with a preset.", Level::Plain);
            }
            for worker in workers {
                let value = &d.workers()["workers"][worker.name];
                let route = local::resolve_worker_route(config, value, self.running().map(|g| g.listen.as_str()));
                let via = match worker.runs {
                    Some(WorkerRuns::OpenCode) => format!("OpenCode agent: {}", worker.agent.unwrap_or("unspecified")),
                    Some(WorkerRuns::Claude) => format!(
                        "Claude Code ({})",
                        MODES.iter().find(|m| m.0 == claude_mode(d.workers())).map_or("invalid mode", |m| m.1)
                    ),
                    other => runner(other).into(),
                };
                let override_label = if worker.runs == Some(WorkerRuns::OpenCode)
                    && value["model"].as_str().is_some_and(|m| !m.is_empty())
                {
                    " (worker override)"
                } else {
                    ""
                };
                let model = if worker.runs == Some(WorkerRuns::OpenCode) {
                    model_label(config, &route.model)
                } else {
                    route.model
                };
                connection(
                    v,
                    worker.name,
                    &format!("{via}  →  {model}{override_label}"),
                    route.problem.as_deref(),
                    Some(Action::Worker(Some(worker.name.into()))),
                );
            }
        }
    }
}

#[test]
fn reverse_lookup_respects_worker_overrides_and_excludes_direct_cli_jobs() {
    let config = json!({"model":"home/main", "agents":{"review":{}}});
    let file = json!({"workers":{
        "normal":{"runs":"opencode","agent":"review"},
        "override":{"runs":"opencode","agent":"review","model":"home/other"},
        "direct":{"runs":"claude","model":"opus"}
    }});
    let users = model_users(&config, &file);
    assert_eq!(users.len(), 2);
    assert_eq!(users["home/main"], ["OpenCode default", "Agent: review", "Worker: normal"]);
    assert_eq!(users["home/other"], ["Worker: override"]);
}

#[test]
fn provider_alias_shows_the_actual_model() {
    let cfg = json!({"providers":{"local":{"name":"Home gateway","models":{"fast":{"modelID":"haiku"}}}}});
    assert_eq!(model_label(&cfg, "local/fast"), "Home gateway / fast → haiku");
    assert_eq!(model_label(&cfg, "other/opus"), "other / opus");
}

#[test]
fn access_distinguishes_custom_disabled_and_configured() {
    assert_eq!(access(&json!({})), "Off");
    for (entry, expected) in [
        (json!({"command":["custom"]}), "Custom"),
        (json!({"command":["bridge","--opencode-mcp"],"enabled":false}), "Disabled"),
        (json!({"command":["bridge","--opencode-mcp"]}), "Configured"),
    ] {
        assert_eq!(access(&json!({"mcp":{"servers":{"cliworkers":entry}}})), expected);
    }
}
