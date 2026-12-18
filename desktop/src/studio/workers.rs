use super::view::View;
use super::{act, matches_filter, optional, options, string, Action, Choice, Edit, Form, PickTarget, Reply, Row};
use crate::app::{App, Page};
use crate::local::{self, LocalDraft, WorkerAuthAction, WorkerRuns, WorkerService};
use crate::ui::{self, Cell, Col, Level, ROW_H};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Rect},
};
use serde_json::{json, Value};

mod connections;

const NAME: u16 = 60;
const RUNS: u16 = 61;
const AGENT: u16 = 62;
const MODEL: u16 = 63;
const EFFORT: u16 = 64;
const DESC: u16 = 65;
const INSTR: u16 = 66;
const EDITS: u16 = 67;
const ENABLED: u16 = 68;
const KEY: u16 = 69;
const OVERRIDES: u16 = 70;
const AGY_MANUAL_MODEL: u16 = 71;
const NETWORK: u16 = 72;
const MAX_CONTEXT: u16 = 73;
const DEFAULT_MAX_CONTEXT: u16 = 74;
const CLAUDE_MODE: u16 = 75;
const MCP_MODE: u16 = 76;
const MCP_DEFAULT: u16 = 77;
const MODES: &[(&str, &str)] = &[("json", "Print JSON (-p)"), ("cli", "Interactive CLI")];

fn claude_mode(file: &Value) -> &'static str {
    match file.get("claudeMode") {
        None => "json",
        Some(value) => MODES.iter().find(|(key, _)| value == *key).map_or("", |m| m.0),
    }
}

#[cfg(test)]
mod editor_tests {
    use super::*;
    use crate::app::FieldId;

    const MODEL_ID: &str = "gemini-4-hydrogen-high";

    fn check_saved_workers(catalog_first: bool, edit: impl FnOnce(&mut App, &mut Value)) {
        let (_dir, mut app) = super::super::review_regressions::app();
        let paths = app.studio.draft.as_ref().unwrap().paths().clone();
        let mut expected = json!({"workers": {
            "agy-read": {"runs":"antigravity", "model":MODEL_ID, "readOnly":true},
            "agy-edit": {"runs":"antigravity", "model":MODEL_ID}
        }});
        std::fs::create_dir_all(paths.workers.parent().unwrap()).unwrap();
        std::fs::write(&paths.workers, expected.to_string()).unwrap();
        app.install_draft(LocalDraft::open(paths.clone()).unwrap());
        let catalog = Reply::AntigravityModels(Ok(Some(vec![(MODEL_ID.into(), "Gemini 4 Hydrogen (High)".into())])));
        if catalog_first {
            app.local_done(catalog);
            app.studio_action(Action::Worker(Some("agy-read".into())));
        } else {
            app.studio_action(Action::Worker(Some("agy-read".into())));
            assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(row, Row::Input(_, MODEL))));
            app.local_done(catalog);
        }
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(row, Row::Choice(_, MODEL, _))));
        edit(&mut app, &mut expected);
        app.submit_studio().unwrap();
        assert_eq!(app.workers_document(), &expected);

        for name in ["agy-read", "agy-edit"] {
            app.studio_action(Action::ToggleWorker(name.into()));
            expected["workers"][name]["disabled"] = json!(true);
        }
        save_workers(&mut app, &expected);
    }

    fn save_workers(app: &mut App, expected: &Value) {
        let paths = app.studio.draft.as_ref().unwrap().paths().clone();
        let _guard = local::SAVE_TEST.lock().unwrap();
        app.studio_action(Action::ReviewSave);
        for job in app.take_local_jobs() {
            app.local_done(job());
        }
        assert!(app.studio.form.as_ref().unwrap().allowed);
        app.submit_studio().unwrap();
        let mut jobs = app.take_local_jobs();
        assert_eq!(jobs.len(), 1);
        let Reply::Saved(draft, report) = jobs.pop().unwrap()() else { panic!("expected a worker save") };
        assert!(report.is_ok(), "{:?}", report.err());
        app.save_done(draft, report);
        let saved: Value = serde_json::from_slice(&std::fs::read(&paths.workers).unwrap()).unwrap();
        assert_eq!(&saved, expected);
    }

    #[test]
    fn claude_mode_round_trip_preserves_workers_and_instructions() {
        let (_dir, mut app) = super::super::review_regressions::app();
        let paths = app.studio.draft.as_ref().unwrap().paths().clone();
        let mut expected = json!({"workers": {
            "review": {"runs":"claude", "model":"haiku", "disabled":true, "instructions":"Review only."},
            "other": {"runs":"codex", "readOnly":true}
        }});
        std::fs::create_dir_all(paths.workers.parent().unwrap()).unwrap();
        std::fs::write(&paths.workers, expected.to_string()).unwrap();
        app.install_draft(LocalDraft::open(paths.clone()).unwrap());
        app.studio_action(Action::ClaudeMode);
        assert_eq!(app.input(CLAUDE_MODE), "json");
        pick(&mut app, CLAUDE_MODE, "cli");
        app.submit_studio().unwrap();
        expected["claudeMode"] = json!("cli");
        save_workers(&mut app, &expected);
        app.install_draft(LocalDraft::open(paths).unwrap());
        app.studio_action(Action::ClaudeMode);
        assert_eq!(app.input(CLAUDE_MODE), "cli");
        pick(&mut app, CLAUDE_MODE, "json");
        app.submit_studio().unwrap();
        expected["claudeMode"] = json!("json");
        save_workers(&mut app, &expected);
    }

    #[test]
    fn catalog_arrival_and_batch_save_keep_antigravity_models() {
        for catalog_first in [false, true] {
            check_saved_workers(catalog_first, |_, _| {});
            check_saved_workers(catalog_first, |app, expected| {
                app.set_field_text(FieldId::Studio(DESC), "Updated description");
                app.local_field_edited(FieldId::Studio(DESC));
                expected["workers"]["agy-read"]["description"] = json!("Updated description");
            });
        }
    }

    #[test]
    fn reselecting_the_same_antigravity_runner_keeps_the_model() {
        check_saved_workers(true, |app, _| {
            pick(app, RUNS, "antigravity");
        });
    }

    fn pick(app: &mut App, field: u16, value: &str) {
        app.studio_action(Action::PickField(field));
        let picker = app.studio.picker.as_ref().unwrap();
        let index = picker.choices.iter().position(|choice| choice.value == value).unwrap();
        app.studio_action(Action::Pick(index));
    }

    fn choices(app: &App, field: u16) -> Vec<(&str, &str)> {
        app.studio.form.as_ref().unwrap().rows.iter().find_map(|row| match row {
            Row::Choice(_, key, choices) if *key == field => {
                Some(choices.iter().map(|choice| (choice.value.as_str(), choice.label.as_str())).collect())
            }
            _ => None,
        }).unwrap()
    }

    #[test]
    fn antigravity_model_picker_uses_families_and_their_catalog_efforts() {
        let (_dir, mut app) = super::super::review_regressions::app();
        app.draft_mut().unwrap().workers_mut()["workers"] = json!({
            "neon": {"runs":"antigravity", "model":"gemini-4-neon"},
            "legacy": {"runs":"antigravity", "model":"claude-sonnet-5-5-medium"},
        });
        app.local_done(Reply::AntigravityModels(Ok(Some([
            ("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
            ("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
            ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
            ("claude-sonnet-5-5-medium", "Claude Sonnet 5.5 (Medium)"),
            ("gemini-pro-orchestrator", "Orchestrator"),
            ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
        ].into_iter().map(|(id, label)| (id.into(), label.into())).collect()))));

        app.studio_action(Action::Worker(Some("neon".into())));
        assert_eq!(app.input(MODEL), "gemini-4-neon");
        assert_eq!(choices(&app, MODEL), [
            ("", "Antigravity default"), ("gemini-4-neon", "Gemini 4 Neon"),
            ("claude-sonnet-5-5", "Claude Sonnet 5.5"), ("gemini-pro-orchestrator", "Orchestrator"),
            ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
        ]);
        assert_eq!(choices(&app, EFFORT), [("", "Default"), ("low", "low"), ("high", "high"), ("xhigh", "xhigh")]);
        pick(&mut app, MODEL, "gemini-pro-orchestrator");
        assert_eq!(choices(&app, EFFORT), [("", "Default")]);
        pick(&mut app, MODEL, "claude-sonnet-5-5");
        assert_eq!(choices(&app, EFFORT), [("", "Default"), ("medium", "medium")]);
        pick(&mut app, EFFORT, "medium");
        app.submit_studio().unwrap();
        assert_eq!(app.workers_document()["workers"]["neon"], json!({
            "runs":"antigravity", "model":"claude-sonnet-5-5", "effort":"medium"
        }));

        app.studio_action(Action::Worker(Some("legacy".into())));
        assert_eq!(app.input(MODEL), "claude-sonnet-5-5-medium");
        assert!(choices(&app, MODEL).contains(&("claude-sonnet-5-5-medium", "claude-sonnet-5-5-medium")));
        app.studio_action(Action::Toggle(AGY_MANUAL_MODEL));
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(row, Row::Input(_, MODEL))));
        app.set_field_text(FieldId::Studio(MODEL), "gemini-4-neon");
        app.local_field_edited(FieldId::Studio(MODEL));
        assert_eq!(choices(&app, EFFORT), [("", "Default"), ("low", "low"), ("high", "high"), ("xhigh", "xhigh")]);
    }

    #[test]
    fn context_cap_validation_default_and_per_worker_overrides() {
        assert!(local::check_workers(&json!({"maxContext": 400_000, "workers": {
            "sol": {"runs": "codex", "model": "gpt-6.2-sol", "maxContext": 200_000},
            "uncapped": {"runs": "codex", "maxContext": 0}
        }})).is_ok());
        assert!(local::check_workers(&json!({"maxContext": -1, "workers": {}})).is_err());
        assert!(local::check_workers(&json!({"maxContext": "400k", "workers": {}})).is_err());
        assert!(local::check_workers(&json!({"maxContext": 400.5, "workers": {}})).is_err());
        assert!(local::check_workers(&json!({"workers": {"bad": {"runs": "codex", "maxContext": -5}}})).is_err());

        let (_dir, mut app) = super::super::review_regressions::app();
        app.draft_mut().unwrap().workers_mut()["workers"] = json!({
            "sol": {"runs": "codex", "model": "gpt-6.2-sol"},
            "agy": {"runs": "antigravity", "model": "gemini-4-neon"},
        });
        app.local_done(Reply::CodexCatalog(local::CodexContextCatalog {
            windows: std::collections::BTreeMap::from([("gpt-6.2-sol".into(), 500_000)]),
            default_model: None,
            opencode_model_limits: std::collections::BTreeMap::new(),
        }));

        // Set global default cap to 400k via the default context cap modal.
        app.studio_action(Action::DefaultMaxContext);
        app.set_field_text(FieldId::Studio(DEFAULT_MAX_CONTEXT), "400k");
        app.submit_studio().unwrap();
        assert_eq!(app.workers_document()["maxContext"], json!(400_000));

        // Invalid input is rejected without modifying the draft.
        app.studio_action(Action::DefaultMaxContext);
        app.set_field_text(FieldId::Studio(DEFAULT_MAX_CONTEXT), "-50");
        assert!(app.submit_studio().is_err());
        app.close_studio_dialog();
        assert_eq!(app.workers_document()["maxContext"], json!(400_000));

        // Edit worker to set a per-worker override (200k), then 0 (explicit no cap), then blank (inherit).
        app.studio_action(Action::Worker(Some("sol".into())));
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(
            row, Row::Facts(facts) if facts.iter().any(|(k, v)| *k == "Context window" && v == "500k → 400k")
        )));
        app.set_field_text(FieldId::Studio(MAX_CONTEXT), "200k");
        app.local_field_edited(FieldId::Studio(MAX_CONTEXT));
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(
            row, Row::Facts(facts) if facts.iter().any(|(k, v)| *k == "Context window" && v == "500k → 200k")
        )));
        app.submit_studio().unwrap();
        assert_eq!(app.workers_document()["workers"]["sol"]["maxContext"], json!(200_000));

        app.studio_action(Action::Worker(Some("sol".into())));
        app.set_field_text(FieldId::Studio(MAX_CONTEXT), "0");
        app.submit_studio().unwrap();
        assert_eq!(app.workers_document()["workers"]["sol"]["maxContext"], json!(0));

        app.studio_action(Action::Worker(Some("sol".into())));
        app.set_field_text(FieldId::Studio(MAX_CONTEXT), "");
        app.submit_studio().unwrap();
        assert!(app.workers_document()["workers"]["sol"].get("maxContext").is_none());

        // Antigravity editor shows cap not supported by agy.
        app.studio_action(Action::Worker(Some("agy".into())));
        assert!(app.studio.form.as_ref().unwrap().rows.iter().any(|row| matches!(
            row, Row::Facts(facts) if facts.iter().any(|(k, v)| *k == "Context window" && v.contains("cap not supported by agy"))
        )));
    }
}

impl App {
    pub(super) fn refresh_worker_quotas(&mut self) {
        if self.studio.worker_quota_loading || self.studio.fixture_no_probes {
            return;
        }
        self.studio.worker_quota_loading = true;
        let file = self.studio.worker_quota_file.clone();
        self.studio.tasks.push(Box::new(move || {
            let file = file.unwrap_or_else(|| local::worker_quota_file(&local::LocalPaths::resolve()));
            let quotas = local::WorkerQuotas::read_for_workers(file.clone());
            Reply::WorkerQuota(file, quotas)
        }));
    }

    pub(super) fn paint_workers(&mut self, v: &mut View) {
        let starters = local::starter_workers();
        let has_starters =
            starters.as_object().is_some_and(|m| m.keys().all(|n| self.workers_document()["workers"].get(n).is_some()));
        v.head(
            "Workers",
            "Jobs you can delegate through the bridge",
            &[
                ("New worker", Kind::Primary, Some(Action::Worker(None))),
                ("Add starter set", Kind::Secondary, (!has_starters).then_some(Action::Starters)),
            ],
        );
        let default = local::default_worker(self.workers_document()).unwrap_or("First OpenCode worker").to_owned();
        let filter = self.studio_toolbar(v, "Default worker for Claude", &default, Action::DefaultWorker);
        let Some(d) = &self.studio.draft else { return };
        let toggle = if self.studio.show_worker_defaults { "Hide settings" } else { "Worker settings" };
        v.draw_buttons(v.x, v.y, &[(toggle, Kind::Secondary, Some(Action::WorkerDefaults))]);
        let x = v.x + v.buttons_width(&[(toggle, Kind::Secondary, None)]) + 14.0;
        v.p.text(Face::Ui, 13.0, x, v.y + 16.0, "Context limit, Claude mode and OpenCode access", v.ui.pal.muted, v.x + v.w - x);
        v.y += 46.0;
        if self.studio.show_worker_defaults {
            let pal = v.ui.pal;
            let y = v.y;
            let cap_value = local::default_max_context(d.workers())
                .map_or_else(|| "No cap".into(), local::format_context_tokens);
            let label = "Default context cap";
            let label_w = v.p.measure(Face::Ui, 13.0, label) + 14.0;
            v.p.text(Face::Ui, 13.0, v.x, y + 16.0, label, pal.text, label_w);
            let box_w = 132.0;
            v.select(Rect::new(v.x + label_w, y, box_w, 32.0), &cap_value, Action::DefaultMaxContext);
            let hint_x = v.x + label_w + box_w + 14.0;
            if v.x + v.w > hint_x + 40.0 {
                v.p.text(
                    Face::Ui,
                    12.5,
                    hint_x,
                    y + 16.0,
                    "Applies to all workers unless overridden",
                    pal.muted,
                    v.x + v.w - hint_x,
                );
            }
            v.y += 44.0;
            let mode = claude_mode(d.workers());
            let caption = MODES.iter().find(|m| m.0 == mode).map_or("Invalid mode", |m| m.1);
            let label = "Claude Code mode";
            let x = v.x + label_w.max(v.p.measure(Face::Ui, 13.0, label) + 14.0);
            v.p.text(Face::Ui, 13.0, v.x, v.y + 16.0, label, pal.text, x - v.x);
            v.select(Rect::new(x, v.y, 154.0, 32.0), caption, Action::ClaudeMode);
            let hint_x = x + 168.0;
            if v.x + v.w > hint_x + 180.0 {
                v.p.text(Face::Ui, 12.5, hint_x, v.y + 16.0, "All Claude Code workers", pal.muted, v.x + v.w - hint_x);
            }
            v.y += 44.0;
            let status = connections::access(d.opencode());
            v.p.text(
                Face::Ui,
                13.0,
                v.x,
                v.y + 16.0,
                "OpenCode MCP",
                pal.text,
                x - v.x,
            );
            v.select(Rect::new(x, v.y, 154.0, 32.0), status, Action::OpenCodeMcp);
            if v.x + v.w > hint_x + 180.0 {
                v.p.text(
                    Face::Ui,
                    12.5,
                    hint_x,
                    v.y + 16.0,
                    "External workers only",
                    pal.muted,
                    v.x + v.w - hint_x,
                );
            }
            v.y += 44.0;
        }
        if d.workers_imported() && !d.is_changed(local::LocalFile::Workers) {
            v.notice(
                "Made from the bridge’s fallback and earlier worker settings.",
                Level::Plain,
                Some(("Save this list", Action::SaveImportedWorkers)),
            );
        }
        if let Some(path) = &self.studio.unmigrated {
            v.notice(
                &format!("Manually migrate the old settings folder at {}. See docs/bridge.md.", path.display()),
                Level::Warn,
                Some(("Open Bridge", Action::OpenBridge)),
            );
        }
        let list: Vec<_> = local::workers(d.workers())
            .into_iter()
            .filter(|w| {
                let worker_val = &d.workers()["workers"][w.name];
                let route = local::resolve_worker_route(
                    d.opencode(),
                    worker_val,
                    self.running().map(|g| g.listen.as_str()),
                );
                let ctx = local::resolve_worker_context(
                    d.opencode(),
                    d.workers(),
                    worker_val,
                    &self.studio.catalog,
                    &self.studio.codex_catalog,
                );
                matches_filter(
                    &filter,
                    &[w.name, &route.model, &route.account, &ctx.list_label(), w.description.unwrap_or("")],
                )
            })
            .collect();
        let selected =
            list.iter().position(|w| Some(w.name) == self.studio.worker.as_deref()).or((!list.is_empty()).then_some(0));
        let wide = v.w >= 840.0;
        let mut cols = vec![Col::new("Worker", 1.0), Col::new("Model", 1.45)];
        if wide {
            cols.push(Col::fixed("Context", 132.0));
        }
        cols.extend([Col::fixed("Enabled", 81.0), Col::fixed("Actions", if wide { 187.0 } else { 102.0 })]);
        let rows = list
            .iter()
            .enumerate()
            .map(|(i, w)| {
                v.ui.hit(
                    Rect::new(v.x, v.y + 32.0 + i as f32 * ROW_H, v.w, ROW_H),
                    act(Action::SelectWorker(w.name.into())),
                );
                let worker_val = &d.workers()["workers"][w.name];
                let r = local::resolve_worker_route(
                    d.opencode(),
                    worker_val,
                    self.running().map(|g| g.listen.as_str()),
                );
                let via = match (w.runs, w.agent) {
                    (Some(WorkerRuns::OpenCode), Some(agent)) => format!("OpenCode: {agent}"),
                    _ => runner(w.runs).into(),
                };
                let mut row = vec![Cell::MonoDetail(w.name.into(), via), Cell::MonoDetail(r.model, r.account)];
                if wide {
                    let ctx = local::resolve_worker_context(
                        d.opencode(),
                        d.workers(),
                        worker_val,
                        &self.studio.catalog,
                        &self.studio.codex_catalog,
                    );
                    row.push(Cell::Text(ctx.list_label()));
                }
                let mut buttons =
                    vec![("Edit".into(), Kind::Secondary, Some(act(Action::Worker(Some(w.name.into())))))];
                if wide {
                    buttons.push((
                        "Test worker".into(),
                        Kind::Secondary,
                        (w.enabled && !self.local_dirty() && r.problem.is_none())
                            .then(|| act(Action::TestRoute(Some(local::RouteTarget::Worker(w.name.into()))))),
                    ));
                }
                buttons.push(("…".into(), Kind::Secondary, Some(act(Action::WorkerMenu(w.name.into())))));
                row.extend([
                    Cell::Switch(w.enabled, Some(act(Action::ToggleWorker(w.name.into())))),
                    Cell::Buttons(buttons),
                ]);
                row
            })
            .collect();
        if list.is_empty() && !filter.is_empty() {
            self.no_filter_matches(v, &filter);
        } else {
            v.y += ui::table_with_selection(
                v.ui,
                v.p,
                Rect::new(v.x, v.y, v.w, 0.0),
                &cols,
                rows,
                "No workers offered. Add the starter set or offer an OpenCode agent.",
                selected,
            ) + 18.0;
        }
        if let Some(w) = selected.map(|i| &list[i]) {
            let value = &d.workers()["workers"][w.name];
            let r = local::resolve_worker_route(d.opencode(), value, self.running().map(|g| g.listen.as_str()));
            let ctx = local::resolve_worker_context(
                d.opencode(),
                d.workers(),
                value,
                &self.studio.catalog,
                &self.studio.codex_catalog,
            );
            let opencode_agent = w.agent.filter(|_| w.runs == Some(WorkerRuns::OpenCode));
            if let Some(agent) = opencode_agent {
                v.right_buttons(
                    v.y - 4.0,
                    &[("Open agent", Kind::Subtle, Some(Action::OpenWorkerAgent(agent.into())))],
                );
            }
            v.heading(&format!("Selected worker · {}", w.name));
            v.y += ui::pairs(
                v.p,
                &v.ui.pal,
                v.x,
                v.y,
                v.w,
                &[
                    ("OpenCode agent", opencode_agent.unwrap_or_default().into()),
                    ("Model", r.model),
                    ("Account source", r.account),
                    ("File edits", if w.read_only { "Never" } else { "When Claude allows" }.into()),
                    ("Description", w.description.unwrap_or("—").into()),
                    ("Effort", r.effort),
                    ("Context", ctx.detail_label()),
                    ("Plan limit", self.studio.worker_quotas.worker_label(w.runs, w.model).unwrap_or_default()),
                    (
                        "Capability",
                        if w.runs == Some(WorkerRuns::Codex) { "CLI image generation".into() } else { String::new() },
                    ),
                ],
            ) + 16.0;
            if let Some(problem) = r.problem.filter(|_| w.enabled) {
                v.text(&problem, Level::Warn);
            }
        }
        self.paint_sign_ins(v, d);
    }

    fn paint_sign_ins(&self, v: &mut View, d: &LocalDraft) {
        let open = !self.studio.sign_ins_collapsed;
        let pal = v.ui.pal;
        let top = v.y;
        let label = if self.studio.auth_busy { "Checking…" } else { "Check sign-ins" };
        let right =
            v.right_buttons(top, &[(label, Kind::Secondary, (!self.studio.auth_busy).then_some(Action::CheckSignIns))]);
        v.p.icon(
            if open { mdshared_ui::glyph::DOWN } else { mdshared_ui::glyph::RIGHT },
            12.0,
            v.x + 7.0,
            top + 18.0,
            pal.muted,
        );
        v.p.text(Face::Semibold, 14.5, v.x + 22.0, top + 18.0, "Worker sign-ins", pal.text, 130.0);
        v.ui.hit(Rect::new(v.x, top, 146.0, 32.0), act(Action::ToggleSignIns));
        let personal = local::worker_service(d.workers()) == WorkerService::Personal;
        let profile = if personal { "Personal OpenCode" } else { "Separate worker service" };
        v.p.text(Face::Ui, 12.5, v.x + 147.0, top + 18.0, profile, pal.muted, right - v.x - 157.0);
        v.y += 38.0;
        if !open {
            return;
        }
        if let Some(error) = &self.studio.auth_error {
            v.notice(error, Level::Warn, Some(("Open Bridge", Action::OpenBridge)));
        }
        let Some(auth) = &self.studio.auth else {
            if self.studio.auth_error.is_none() {
                v.text("Check sign-ins for saved workers.", Level::Plain);
            }
            return;
        };
        if auth.personal {
            v.text("Jobs use personal OpenCode. These sign-ins belong to separate worker mode.", Level::Plain);
        }
        let wide = v.w >= 740.0;
        let mut cols = vec![Col::new("Provider", 1.0), Col::new("Status", 0.8)];
        if wide {
            cols.push(Col::new("Credential", 1.2));
        }
        cols.push(Col::fixed("Actions", 236.0));
        let rows = auth
            .providers
            .iter()
            .map(|p| {
                let managed = d.opencode()["providers"][&p.id]["settings"]["apiKey"]
                    .as_str()
                    .is_some_and(|s| s.contains("ModelGateway/credentials") || s.contains("ModelGateway\\credentials"));
                let mut buttons = vec![];
                if managed {
                    buttons.push(("View key".into(), Kind::Secondary, Some(act(Action::ViewManagedKey))));
                } else {
                    if p.can_sign_in() {
                        buttons.push((
                            "Sign in".into(),
                            Kind::Secondary,
                            Some(act(Action::AuthTerminal(p.id.clone(), false))),
                        ));
                    }
                    if p.key {
                        buttons.push((
                            "Enter API key".into(),
                            Kind::Secondary,
                            Some(act(Action::AuthKey(p.id.clone()))),
                        ));
                    }
                    if p.stored {
                        buttons.push((
                            "Sign out".into(),
                            Kind::Secondary,
                            Some(act(Action::AuthTerminal(p.id.clone(), true))),
                        ));
                    }
                }
                let level = if p.stored { Level::Good } else { Level::Plain };
                let mut row = vec![Cell::Mono(p.id.clone()), Cell::Chips(vec![(p.status.clone(), level)])];
                if wide {
                    row.push(Cell::Text(
                        if managed {
                            "Managed gateway key · opencode"
                        } else if p.key {
                            "Worker API key"
                        } else {
                            "Worker profile"
                        }
                        .into(),
                    ));
                }
                row.push(Cell::Buttons(buttons));
                row
            })
            .collect();
        v.y += ui::table(v.ui, v.p, v.x, v.y, v.w, &cols, rows, "No saved OpenCode workers.") + 12.0;
    }

    pub(super) fn workers_document(&self) -> &Value {
        self.studio.draft.as_ref().map_or(&Value::Null, LocalDraft::workers)
    }

    pub(super) fn workers_action(&mut self, a: Action) -> Result<(), String> {
        match a {
            Action::WorkerDefaults => self.studio.show_worker_defaults = !self.studio.show_worker_defaults,
            Action::Connections(view) => {
                self.studio.connections = view;
                self.scroll[Page::Home.index()] = 0.0;
            }
            Action::SelectWorker(n) => self.studio.worker = Some(n),
            Action::DefaultWorker => {
                let mut choices = vec![Choice::new("", "First OpenCode worker")];
                choices.extend(
                    local::workers(self.workers_document())
                        .into_iter()
                        .filter(|w| w.enabled)
                        .map(|w| Choice::new(w.name, w.name)),
                );
                self.open_picker("Default worker for Claude", choices, PickTarget::DefaultWorker);
            }
            Action::OpenCodeMcp => {
                let server = &self.config()["mcp"]["servers"]["cliworkers"];
                let enabled = !server.is_null();
                let default = server["command"][2].as_str().unwrap_or_default().to_owned();
                self.begin_form();
                self.form_input(MCP_MODE, if enabled { "on" } else { "off" }, false);
                self.form_input(MCP_DEFAULT, &default, false);
                self.open_form(Form::new("OpenCode MCP",Edit::OpenCodeMcp,"Apply to draft",vec![
                    Row::Choice("CLI workers", MCP_MODE, options(&[("off","Off"),("on","On")])),
                    Row::Input("Default alias (optional)", MCP_DEFAULT),
                    Row::Text("OpenCode uses enabled Claude (cc-), Codex (codex-) and Antigravity (agy-) workers. OpenCode agents stay native. A name collision blocks the worker list.".into()),
                    Row::Text("Save to update the cliworkers server in OpenCode. Its jobs are separate from Claude's. Gateway requests use the mode in Gateway > Mode & limits.".into()),
                ]));
            }
            Action::ClaudeMode => {
                let mode = claude_mode(self.workers_document());
                self.begin_form();
                self.form_input(CLAUDE_MODE, mode, false);
                self.open_form(Form::new(
                    "Claude Code mode",
                    Edit::ClaudeMode,
                    "Apply to draft",
                    vec![
                        Row::Choice("Launch mode", CLAUDE_MODE, options(MODES)),
                        Row::Text("Applies to existing and new Claude Code workers. Disabled workers stay disabled. Save changes and reconnect the bridge to refresh agent instructions.".into()),
                        Row::Text("Print JSON supports quota updates. Use it for long or sensitive prompts.".into()),
                        Row::Text("Interactive CLI requires a trusted folder and local transcripts. Initial prompts appear on the command line. Live messages queue up to 512 bytes and 6 lines each.".into()),
                    ],
                ));
            }
            Action::DefaultMaxContext => {
                let current = local::default_max_context(self.workers_document())
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                self.begin_form();
                self.form_input(DEFAULT_MAX_CONTEXT, &current, false);
                self.open_form(Form::new(
                    "Default context cap",
                    Edit::DefaultMaxContext,
                    "Apply to draft",
                    vec![
                        Row::Input("Max context (tokens)", DEFAULT_MAX_CONTEXT),
                        Row::Text("Applies to every worker unless a worker sets its own override. Enter tokens (e.g. 400000 or 400k), or 0 / blank for no cap.".into()),
                        Row::Text("Codex uses model_auto_compact_token_limit, OpenCode caps limit.context in the worker config copy, and Claude Code uses CLAUDE_CODE_AUTO_COMPACT_WINDOW. Antigravity CLI (agy) does not support a cap.".into()),
                    ],
                ));
            }
            Action::Worker(name) => self.worker_form(name),
            Action::WorkerMenu(name) => {
                self.begin_form();
                self.open_form(Form::new(
                    format!("Worker · {name}"),
                    Edit::ProviderMenu,
                    "",
                    vec![Row::Buttons(vec![
                        ("Edit or rename", Action::Worker(Some(name.clone()))),
                        ("Test worker", Action::TestRoute(Some(local::RouteTarget::Worker(name.clone())))),
                        ("Delete worker", Action::DeleteWorker(name)),
                    ])],
                ));
            }
            Action::DeleteWorker(name) => {
                let mut rows = vec![Row::Text(format!("Remove {name} from the worker allowlist."))];
                if local::default_worker(self.workers_document()) == Some(name.as_str()) {
                    rows.push(Row::Text("The bridge will select the next eligible default worker.".into()));
                }
                self.begin_form();
                self.open_form(Form::new("Remove worker", Edit::DeleteWorker(name), "Remove from draft", rows));
            }
            Action::ToggleWorker(name) => {
                let file = self.draft_mut()?.workers_mut();
                let w = &mut file["workers"][&name];
                let disabled = w["disabled"] != true;
                local::set_path(w, &["disabled"], disabled.then(|| json!(true)));
                if disabled && local::default_worker(file) == Some(&name) {
                    local::set_default_worker(file, None);
                }
            }
            Action::Starters => {
                let added = local::add_starter_workers(self.draft_mut()?.workers_mut())?;
                if added > 0 {
                    self.toast(format!("Added {added} starter workers to the draft."), Level::Good);
                }
            }
            Action::SaveImportedWorkers => self.draft_mut()?.save_imported_workers(),
            Action::OpenWorkerAgent(n) => {
                self.studio.agent = Some(n);
                self.show(Page::Agents);
            }
            Action::OpenBridge => self.show(Page::Bridge),
            Action::ToggleSignIns => self.studio.sign_ins_collapsed = !self.studio.sign_ins_collapsed,
            Action::CheckSignIns => self.check_sign_ins()?,
            Action::ViewManagedKey => self.show(Page::Keys),
            Action::AuthTerminal(provider, signout) => {
                self.begin_form();
                self.open_form(Form::new(
                    if signout { "Sign out worker provider" } else { "Sign in for workers" },
                    Edit::AuthTerminal(provider.clone(), signout),
                    if signout { "Sign out of this profile" } else { "Open sign-in terminal" },
                    vec![
                        Row::Text(format!("Provider · {provider}")),
                        Row::Text("Profile · Separate worker service".into()),
                        Row::Text("Finish in the terminal, then select Check sign-ins.".into()),
                    ],
                ));
            }
            Action::AuthKey(provider) => {
                self.begin_form();
                self.form_input(KEY, "", true);
                let mut form = Form::new(
                    "Enter API key",
                    Edit::AuthKey(provider.clone()),
                    "Save worker key",
                    vec![
                        Row::Text(format!("Provider · {provider}")),
                        Row::Text("Profile · Separate worker service".into()),
                        Row::Input("API key", KEY),
                        Row::Text("The key is sent directly to the worker helper.".into()),
                    ],
                );
                form.required.push(KEY);
                self.open_form(form);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn worker_form(&mut self, name: Option<String>) {
        let w = name
            .as_ref()
            .map_or(json!({"runs":"claude","model":"sonnet"}), |n| self.workers_document()["workers"][n].clone());
        let max_ctx = local::worker_max_context(&w).map(|n| n.to_string()).unwrap_or_default();
        self.begin_form();
        for (n, value) in [
            (NAME, name.as_deref().unwrap_or("")),
            (RUNS, string(&w["runs"])),
            (AGENT, string(&w["agent"])),
            (MODEL, string(&w["model"])),
            (EFFORT, string(&w["effort"])),
            (DESC, string(&w["description"])),
            (EDITS, if w["readOnly"] == true { "never" } else { "follow" }),
            (MAX_CONTEXT, max_ctx.as_str()),
        ] {
            self.form_input(n, value, false);
        }
        self.form_area(INSTR, string(&w["instructions"]));
        let mut form = Form::new(
            if name.is_some() { "Edit worker" } else { "New worker" },
            Edit::Worker(name),
            "Apply to draft",
            vec![],
        );
        form.required.push(NAME);
        if w["network"] == true {
            form.flags.insert(NETWORK);
        }
        if w["disabled"] != true {
            form.flags.insert(ENABLED);
        }
        if WorkerRuns::of(&w) == Some(WorkerRuns::OpenCode) && (w["model"].is_string() || w["effort"].is_string()) {
            form.flags.insert(OVERRIDES);
        }
        self.open_form(form);
        self.refresh_worker_form();
    }

    fn current_runs(&self) -> WorkerRuns {
        WorkerRuns::of(&json!({"runs":self.input(RUNS)})).unwrap_or(WorkerRuns::Claude)
    }

    pub(super) fn worker_form_choice(&mut self, n: u16, changed: bool) {
        if !matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::Worker(_))) {
            return;
        }
        if n == RUNS && changed {
            let first = local::agent_choices(self.config()).into_iter().next().unwrap_or("build").to_owned();
            let mut w = json!({});
            local::switch_worker_runs(&mut w, self.current_runs(), &first);
            self.form_input(MODEL, string(&w["model"]), false);
            self.form_input(AGENT, string(&w["agent"]), false);
            self.form_input(EFFORT, "", false);
        }
        self.refresh_worker_form();
        if n == MODEL && changed && self.current_runs() == WorkerRuns::Antigravity {
            let effort = self.input(EFFORT);
            let allowed = self.studio.form.as_ref().unwrap().rows.iter().any(|row| {
                matches!(row, Row::Choice(_, EFFORT, choices) if choices.iter().any(|choice| choice.value == effort))
            });
            if !allowed {
                self.form_input(EFFORT, "", false);
            }
        }
    }

    pub(super) fn worker_field_edited(&mut self, n: u16) {
        if matches!(n, MODEL | MAX_CONTEXT) && self.studio.form.as_ref().is_some_and(|form| {
            matches!(form.edit, Edit::Worker(_))
        }) {
            self.refresh_worker_form();
        }
    }

    pub(super) fn refresh_worker_form(&mut self) {
        if !matches!(self.studio.form.as_ref().map(|form| &form.edit), Some(Edit::Worker(_))) {
            return;
        }
        let runs = self.current_runs();
        if runs == WorkerRuns::Antigravity && self.studio.antigravity_models.is_none()
            && !self.studio.antigravity_loading && !self.studio.fixture_no_probes
        {
            self.studio.antigravity_loading = true;
            self.studio.tasks.push(Box::new(|| Reply::AntigravityModels(local::antigravity_models(&local::LocalPaths::resolve()))));
        }
        let form = self.studio.form.as_ref().expect("open worker form");
        let mut effort_levels = runs.efforts().to_vec();
        let mut rows = vec![
            Row::Input("Name", NAME),
            Row::Choice(
                "Runs",
                RUNS,
                options(&[("opencode", "OpenCode agent"), ("claude", "Claude Code"), ("codex", "Codex CLI"), ("antigravity", "Antigravity CLI")]),
            ),
        ];
        match runs {
            WorkerRuns::OpenCode => {
                let mut names: Vec<_> =
                    local::agent_choices(self.config()).into_iter().map(|n| Choice::new(n, n)).collect();
                let selected = self.input(AGENT);
                if !selected.is_empty() && !names.iter().any(|n| n.value == selected) {
                    names.insert(0, Choice::new(&selected, format!("{selected} · Missing")));
                }
                rows.push(Row::Choice("OpenCode agent", AGENT, names));
            }
            WorkerRuns::Claude => rows.push(Row::Choice(
                "Model",
                MODEL,
                local::WORKER_MODELS.iter().map(|m| Choice::new(*m, *m)).collect(),
            )),
            WorkerRuns::Codex => {
                rows.push(Row::Input("Model", MODEL));
                rows.push(Row::Text("Leave blank to use the model configured in Codex CLI.".into()));
            }
            WorkerRuns::Antigravity => {
                let selected = self.input(MODEL);
                let catalog = match &self.studio.antigravity_models {
                    Some(Ok(Some(models))) if !models.is_empty() => Some(models),
                    _ => None,
                };
                if let Some(models) = catalog {
                    let (choices, levels) = antigravity_choices(models, &selected);
                    if let Some(levels) = levels {
                        effort_levels = levels;
                    }
                    rows.push(Row::Toggle("Enter model ID manually", AGY_MANUAL_MODEL));
                    if form.flag(AGY_MANUAL_MODEL) {
                        rows.push(Row::Input("Model ID (optional)", MODEL));
                    } else {
                        rows.push(Row::Choice("Model", MODEL, choices));
                    }
                } else {
                    rows.push(Row::Input("Model ID (optional)", MODEL));
                    match &self.studio.antigravity_models {
                        Some(Ok(None)) => rows.push(Row::Text("Install Antigravity in PowerShell with irm https://antigravity.google/cli/install.ps1 | iex".into())),
                        Some(Err(message)) => rows.push(Row::Text(message.clone())),
                        _ if self.studio.antigravity_loading => rows.push(Row::Text("Loading Antigravity models…".into())),
                        _ => {}
                    }
                }
                rows.push(Row::Input("Agent name (optional)", AGENT));
                rows.push(Row::Text("An agent from the project's .agents/agents or ~/.gemini/config/agents.".into()));
            }
        }
        let mut efforts = vec![Choice::new("", "Default")];
        efforts.extend(effort_levels.into_iter().map(|effort| Choice::new(effort, effort)));
        if runs == WorkerRuns::OpenCode {
            let name = self.input(AGENT);
            let model = local::ModelRef::parse(&self.config()["agents"][&name]["model"]);
            let inherited = if model.base().is_empty() { "OpenCode default model".into() } else { model.base() };
            let inherited_effort = if model.variant.is_empty() { "Model default".into() } else { model.variant };
            rows.push(Row::Disclosure("Advanced · Override this worker’s model or effort", OVERRIDES));
            if form.flag(OVERRIDES) {
                rows.push(Row::Choice("Model", MODEL, self.model_picker(&self.input(MODEL), &inherited)));
                efforts[0] = Choice::new("", inherited_effort);
                rows.push(Row::Choice("Effort", EFFORT, efforts));
            }
        } else {
            rows.push(Row::Choice("Effort", EFFORT, efforts));
        }
        if runs == WorkerRuns::Antigravity {
            rows.push(Row::Toggle("Allow URL reads in read-only jobs", NETWORK));
        }
        let mut preview = json!({ "runs": runs.as_str() });
        let current_model = self.input(MODEL);
        if !current_model.is_empty() {
            preview["model"] = json!(current_model);
        }
        let current_agent = self.input(AGENT);
        if !current_agent.is_empty() {
            preview["agent"] = json!(current_agent);
        }
        if let Ok(Some(override_cap)) = local::parse_max_context_input(&self.input(MAX_CONTEXT)) {
            preview["maxContext"] = json!(override_cap);
        }
        let ctx_info = local::resolve_worker_context(
            self.config(),
            self.workers_document(),
            &preview,
            &self.studio.catalog,
            &self.studio.codex_catalog,
        );
        let global_default = local::default_max_context(self.workers_document())
            .map_or_else(|| "no cap".into(), local::format_context_tokens);
        let cap_hint = if runs == WorkerRuns::Antigravity {
            "Antigravity CLI (agy) does not support a context cap.".into()
        } else {
            format!("Blank inherits default ({global_default}). Enter tokens (e.g. 400000 or 400k), or 0 for no cap.")
        };
        rows.extend([
            Row::Facts(vec![("Context window", ctx_info.detail_label())]),
            Row::Input("Max context (tokens)", MAX_CONTEXT),
            Row::Text(cap_hint),
            Row::Choice(
                "Worker job access",
                EDITS,
                options(&[("follow", "Read-only and edit jobs"), ("never", "Accept only read-only jobs")]),
            ),
            Row::Text(
                "With read-only access, Claude’s edit requests will be declined before this worker starts.".into(),
            ),
            Row::Input("Description", DESC),
            Row::Toggle("Enabled", ENABLED),
        ]);
        if runs != WorkerRuns::OpenCode {
            rows.push(Row::Area("Instructions", INSTR, 106.0));
        }
        self.studio.form.as_mut().expect("open worker form").rows = rows;
    }

    pub(super) fn submit_worker_form(&mut self, form: &Form) -> Result<(), String> {
        match &form.edit {
            Edit::DeleteWorker(name) => local::delete_worker(self.draft_mut()?.workers_mut(), name),
            Edit::OpenCodeMcp => {
                let enabled = self.input(MCP_MODE) == "on";
                let default = self.input(MCP_DEFAULT);
                local::configure_opencode_mcp(self.draft_mut()?, enabled, default.trim())?;
            }
            Edit::ClaudeMode => {
                let mode = self.input(CLAUDE_MODE);
                if !MODES.iter().any(|m| m.0 == mode) {
                    return Err("Choose a Claude Code mode.".into());
                }
                self.draft_mut()?.workers_mut()["claudeMode"] = json!(mode);
            }
            Edit::DefaultMaxContext => {
                let parsed = local::parse_max_context_input(&self.input(DEFAULT_MAX_CONTEXT))?;
                local::set_default_max_context(self.draft_mut()?.workers_mut(), parsed);
            }
            Edit::Worker(old) => {
                let name = self.input(NAME);
                let mut entry = old.as_ref().map_or(json!({}), |n| self.workers_document()["workers"][n].clone());
                let runs = self.current_runs();
                if WorkerRuns::of(&entry) != Some(runs) {
                    local::switch_worker_runs(&mut entry, runs, &self.input(AGENT));
                }
                let effort = self.input(EFFORT);
                let model = self.input(MODEL);
                if runs == WorkerRuns::OpenCode {
                    let agent = self.input(AGENT);
                    let a = &self.config()["agents"][&agent];
                    if !a.is_object() && !local::BUILTIN_AGENTS.contains(&agent.as_str()) {
                        return Err("Choose an OpenCode agent.".into());
                    }
                    entry["agent"] = json!(agent);
                    let mut model = local::ModelRef::parse(&json!(model));
                    if !effort.is_empty() {
                        model.variant = effort;
                    }
                    local::set_worker_model(&mut entry, &model);
                } else {
                    local::set_path(&mut entry, &["model"], optional(model));
                    local::set_path(&mut entry, &["effort"], optional(effort));
                    local::set_path(&mut entry, &["instructions"], optional(self.area_text(INSTR).to_owned()));
                    if runs == WorkerRuns::Antigravity {
                        local::set_path(&mut entry, &["agent"], optional(self.input(AGENT)));
                        local::set_path(&mut entry, &["network"], form.flag(NETWORK).then(|| json!(true)));
                    }
                }
                let parsed_cap = local::parse_max_context_input(&self.input(MAX_CONTEXT))?;
                local::set_path(&mut entry, &["maxContext"], parsed_cap.map(Value::from));
                local::set_path(&mut entry, &["description"], optional(self.input(DESC)));
                local::set_path(&mut entry, &["readOnly"], (self.input(EDITS) == "never").then(|| json!(true)));
                local::set_path(&mut entry, &["disabled"], (!form.flag(ENABLED)).then(|| json!(true)));
                let file = self.draft_mut()?.workers_mut();
                local::put_worker(file, old.as_deref(), &name, entry)?;
                if !form.flag(ENABLED) && local::default_worker(file) == Some(&name) {
                    local::set_default_worker(file, None);
                }
                self.studio.worker = Some(name);
            }
            Edit::AuthKey(provider) => {
                if self.studio.auth_busy {
                    return Err("A sign-in action is already running.".into());
                }
                let mut key = self.input(KEY);
                self.form_input(KEY, "", true);
                let paths = self.draft_mut()?.paths().clone();
                let job = local::submit_worker_key(&mut key, provider, |provider, key| {
                    let provider = provider.to_owned();
                    Ok(Box::new(move || Reply::AuthChanged(local::worker_auth_key(&paths, &provider, key), true))
                        as super::Task)
                })?;
                self.studio.auth_busy = true;
                self.studio.tasks.push(job);
            }
            Edit::AuthTerminal(provider, signout) => {
                if self.studio.auth_busy {
                    return Err("A sign-in action is already running.".into());
                }
                let paths = self.draft_mut()?.paths().clone();
                let provider = provider.clone();
                let action = if *signout { WorkerAuthAction::Logout } else { WorkerAuthAction::Login };
                self.studio.auth_busy = true;
                self.studio.tasks.push(Box::new(move || {
                    Reply::AuthChanged(local::worker_auth_terminal(&paths, action, &provider), false)
                }));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn check_sign_ins(&mut self) -> Result<(), String> {
        if !self.studio.auth_busy {
            self.studio.auth_busy = true;
            self.studio.auth_error = None;
            let paths = self.draft_mut()?.paths().clone();
            self.studio.tasks.push(Box::new(move || Reply::Auth(local::worker_auth_status(&paths))));
        }
        Ok(())
    }
}

fn antigravity_model_parts(id: &str) -> (&str, Option<&'static str>) {
    if let Some((family, suffix)) = id.rsplit_once('-') {
        if let Some(effort) = ["low", "medium", "high", "xhigh"].into_iter().find(|effort| *effort == suffix) {
            return (family, Some(effort));
        }
    }
    (id, None)
}

fn antigravity_choices(models: &[(String, String)], selected: &str) -> (Vec<Choice>, Option<Vec<&'static str>>) {
    let mut choices = vec![Choice::new("", "Antigravity default")];
    let (selected_family, selected_suffix) = antigravity_model_parts(selected);
    let mut levels = selected_suffix.map(|suffix| vec![suffix]);
    for (id, label) in models {
        let (family, suffix) = antigravity_model_parts(id);
        if family == selected_family && selected_suffix.is_none() {
            let levels = levels.get_or_insert_with(Vec::new);
            if let Some(effort) = suffix.filter(|effort| !levels.contains(effort)) {
                levels.push(effort);
            }
        }
        if !choices.iter().any(|choice| choice.value == family) {
            let label = match (label.rsplit_once(" ("), suffix) {
                (Some((label, tail)), Some(effort)) if tail.strip_suffix(')').is_some_and(|end| end.eq_ignore_ascii_case(effort)) => label,
                _ if id == label => family,
                _ => label,
            };
            choices.push(Choice::new(family, label));
        }
    }
    if !choices.iter().any(|choice| choice.value == selected) {
        choices.push(Choice::new(selected, selected));
    }
    if let Some(levels) = &mut levels {
        let order = WorkerRuns::Antigravity.efforts();
        levels.sort_by_key(|effort| order.iter().position(|value| value == effort));
    }
    (choices, levels)
}

fn runner(runs: Option<WorkerRuns>) -> &'static str {
    match runs {
        Some(WorkerRuns::OpenCode) => "OpenCode agent",
        Some(WorkerRuns::Claude) => "Claude Code",
        Some(WorkerRuns::Codex) => "Codex CLI",
        Some(WorkerRuns::Antigravity) => "Antigravity CLI",
        None => "Unknown",
    }
}
