use super::{Action, Choice, Edit, Form, Reply, Row};
use crate::app::{Act, App, Dialog, FieldId, Page};
use crate::local::{self, RouteProgress, RouteReport, RouteTarget};
use crate::ui::Level;
use mdshared_ui::controls::button::Kind;

pub(super) const TIMEOUT: u16 = 80;
pub(super) const TARGET: u16 = 81;
pub(super) const PATHS: [&str; 3] = ["Gateway API", "OpenCode subagent", "Claude worker"];

#[derive(Default)]
pub(super) struct TestDialog {
    pub path: usize,
    pub target: Option<RouteTarget>,
    pub progress: Option<RouteProgress>,
    pub report: Option<RouteReport>,
    pub targets: Vec<RouteTarget>,
}

impl App {
    pub fn open_route_test(&mut self, target: Option<RouteTarget>) {
        if self.studio.draft.is_none() {
            self.studio.route_pending = true;
            self.open_local();
            return;
        }
        let path = target.as_ref().map_or(0, RouteTarget::path);
        self.begin_form();
        self.focus = None;
        self.form_input(TIMEOUT, "60", false);
        self.studio.route = TestDialog { path, target, ..Default::default() };
        self.show_dialog(Dialog::Local);
        self.update_route_targets();
        self.refresh_route_form();
    }

    fn update_route_targets(&mut self) {
        let path = self.studio.route.path;
        let Some(d) = self.studio.draft.as_ref() else { return };
        self.studio.route.targets = match path {
            0 => local::providers(d.opencode())
                .into_iter()
                .flat_map(|p| {
                    p.models
                        .into_iter()
                        .filter(move |m| p.enabled && m.enabled)
                        .map(move |m| RouteTarget::Gateway(p.id.into(), m.id.into()))
                })
                .collect(),
            1 => local::agents(d.opencode())
                .into_iter()
                .filter(|a| a.enabled && a.mode != local::AgentMode::Primary)
                .map(|a| RouteTarget::Agent(a.name.into()))
                .collect(),
            _ => local::workers(d.workers())
                .into_iter()
                .filter(|w| w.enabled)
                .map(|w| RouteTarget::Worker(w.name.into()))
                .collect(),
        };
        if self.studio.route.target.as_ref().is_none_or(|t| t.path() != path) {
            self.studio.route.target = self.studio.route.targets.first().cloned();
        }
        let index =
            self.studio.route.target.as_ref().and_then(|t| self.studio.route.targets.iter().position(|a| a == t));
        self.form_input(TARGET, &index.map_or_else(String::new, |i| i.to_string()), false);
    }

    pub(super) fn refresh_route_form(&mut self) {
        let path = self.studio.route.path;
        let saved = self.studio.draft.as_ref();
        let running = self.studio.route.progress.is_some();
        let report = self
            .studio
            .route
            .report
            .clone()
            .or_else(|| self.studio.route.progress.as_ref().map(RouteProgress::snapshot));
        let mut rows = vec![Row::RoutePaths(path, report.clone())];
        if let Some(Err(error)) = report.as_ref().and_then(|r| r.result.as_ref()) {
            rows.push(Row::Text(error.clone()));
        }
        let target = self.studio.route.target.as_ref();
        let route = target
            .zip(saved)
            .map(|(target, d)| local::route_expected(d, target, self.running().map(|g| g.listen.as_str())));
        let (expected, account) =
            route.as_ref().and_then(|r| r.as_ref().ok()).cloned().unwrap_or_else(|| ("—".into(), "Unresolved".into()));
        let choices = self
            .studio
            .route
            .targets
            .iter()
            .enumerate()
            .map(|(i, target)| {
                Choice::new(
                    i.to_string(),
                    match target {
                        RouteTarget::Gateway(p, m) => format!("{p}/{m}"),
                        _ => target.name().into(),
                    },
                )
            })
            .collect();
        if !running && self.studio.route.report.is_none() {
            rows.push(Row::Choice("Target", TARGET, choices));
        } else {
            rows.push(Row::RouteIdentity(target.map_or("—", RouteTarget::name).into(), account.clone()));
        }
        let mut facts = vec![("Expected model", expected), ("Prompt", local::ROUTE_PROMPT.into())];
        if path != 0 {
            let directory = if cfg!(windows) { "%TEMP%/route-…" } else { "System temporary directory / route-…" };
            facts.push(("Test directory", directory.into()));
        }
        if running || self.studio.route.report.is_some() {
            facts.push(("Timeout", format!("{} s", self.input(TIMEOUT))));
        }
        rows.push(Row::Facts(facts));
        if self.studio.route.report.is_none() && !running {
            rows.push(Row::Input("Timeout (seconds)", TIMEOUT));
            rows.push(Row::Text(format!("Account · {account} · This test can use quota.")));
        }
        let dirty = self.local_dirty();
        let error = if dirty {
            Some("Save this configuration before testing.".into())
        } else {
            route.as_ref().and_then(|r| r.as_ref().err()).cloned()
        };
        rows.push(Row::Heading("Observed stages".into()));
        if let Some(report) = report {
            rows.push(Row::RouteStages(report.stages));
        } else {
            rows.push(Row::Text("Run the test to observe this route.".into()));
        }
        let old = self.studio.form.as_ref().filter(|f| matches!(f.edit, Edit::TestRoute));
        let mut form = Form::new(
            "Test route",
            Edit::TestRoute,
            if running || self.studio.route.report.is_some() { "" } else { "Run test" },
            rows,
        );
        form.allowed = !dirty && !running && route.is_some_and(|r| r.is_ok());
        if let Some(old) = old {
            form.scroll = old.scroll;
        }
        form.error = error;
        // Preserve the choice picker during periodic redraws.
        self.studio.form = Some(form);
    }

    pub(super) fn routes_action(&mut self, a: Action) -> Result<(), String> {
        match a {
            Action::TestRoute(target) => self.open_route_test(target),
            Action::TestPath(path) => {
                if self.studio.route.progress.is_some() {
                    return Ok(());
                }
                self.studio.route.path = path;
                self.studio.route.report = None;
                self.update_route_targets();
                self.refresh_route_form();
            }
            Action::CancelRoute => {
                if let Some(progress) = &self.studio.route.progress {
                    progress.cancel();
                }
            }
            Action::ViewTestJob => {
                if let Some(id) = self.studio.route.report.as_ref().and_then(|r| r.job.as_ref()) {
                    let rows = vec![
                        Row::Facts(vec![("Bridge job", id.clone())]),
                        Row::Text("Observed during this route test.".into()),
                    ];
                    self.open_form(Form::new("Worker job", Edit::ProviderMenu, "", rows));
                }
            }
            Action::ViewTestRun => {
                if let Some(id) = self.studio.route.report.as_ref().and_then(|r| r.run.clone()) {
                    self.close_studio_dialog();
                    self.show(Page::Activity);
                    self.activity_source = 0;
                    self.set_field_text(FieldId::RunsFilter, &id);
                }
            }
            Action::ViewTestKey => {
                self.close_studio_dialog();
                self.show(Page::Keys);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn route_form_choice(&mut self, id: u16, value: &str) {
        if id == TARGET && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::TestRoute)) {
            self.studio.route.target =
                value.parse::<usize>().ok().and_then(|i| self.studio.route.targets.get(i)).cloned();
            self.refresh_route_form();
        }
    }

    pub(super) fn begin_route_test(&mut self) -> Result<(), String> {
        if self.local_dirty() || self.studio.route.progress.is_some() {
            return Err("Save the configuration before running the test.".into());
        }
        let secs = self
            .input(TIMEOUT)
            .parse::<u64>()
            .ok()
            .filter(|n| (5..=120).contains(n))
            .ok_or("Enter a timeout between 5 and 120 seconds.")?;
        let target = self.studio.route.target.clone().ok_or("Choose a test target.")?;
        let draft = self.studio.draft.clone().ok_or("Load configuration first.")?;
        local::route_expected(&draft, &target, self.running().map(|r| r.listen.as_str()))?;
        let progress = RouteProgress::default();
        self.studio.route.progress = Some(progress.clone());
        self.refresh_route_form();
        self.studio.tasks.push(Box::new(move || Reply::Route(local::run_test_route(draft, target, secs, &progress))));
        Ok(())
    }

    pub(super) fn route_done(&mut self, report: RouteReport) {
        let passed = matches!(report.result, Some(Ok(())));
        self.studio.route.progress = None;
        self.studio.route.report = Some(report);
        if std::mem::take(&mut self.studio.exit_after_route) {
            self.studio.suspended_form = None;
            self.studio.suspended_picker = None;
            self.close_studio_dialog();
            self.studio.exit_ready = self.request_local_exit();
            return;
        }
        if matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::TestRoute)) {
            self.refresh_route_form();
        } else {
            self.toast(
                if passed { "Route test passed." } else { "Route test did not pass." },
                if passed { Level::Good } else { Level::Warn },
            );
        }
    }

    pub(super) fn route_footer(&self) -> Vec<(&'static str, Kind, Option<Action>)> {
        if let Some(progress) = &self.studio.route.progress {
            return vec![(
                if progress.cancelled() { "Cancelling…" } else { "Cancel test" },
                Kind::Secondary,
                (!progress.cancelled()).then_some(Action::CancelRoute),
            )];
        }
        if let Some(report) = &self.studio.route.report {
            let mut buttons = vec![];
            if report.key.is_some() {
                buttons.push(("View key", Kind::Secondary, Some(Action::ViewTestKey)));
            }
            if report.job.is_some() {
                buttons.push(("View job", Kind::Secondary, Some(Action::ViewTestJob)));
            }
            if report.run.is_some() {
                buttons.push(("View run", Kind::Secondary, Some(Action::ViewTestRun)));
            }
            buttons.push(("Close", Kind::Primary, Some(Action::Back)));
            return buttons;
        }
        vec![]
    }

    pub fn overview_test_action(&self) -> Act {
        super::act(Action::TestRoute(None))
    }

    #[doc(hidden)]
    pub fn test_route_fixture(&mut self, target: RouteTarget, report: RouteReport) {
        self.open_route_test(Some(target));
        self.route_done(report);
    }

    #[doc(hidden)]
    pub fn running_route_fixture(&mut self, target: RouteTarget) {
        self.open_route_test(Some(target));
        self.studio.route.progress = Some(RouteProgress::default());
        self.refresh_route_form();
    }
}
