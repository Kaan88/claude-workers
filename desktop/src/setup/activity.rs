//! Per-command run state. The app keeps sanitized output and sends work to the window.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use mdshared_ui::gfx::Rect;

use super::run::{StartGate, OUTPUT_LINES};
use super::{App, CommandId, Outcome, Request, RunEvent, Task, TextBlock};
use crate::app::Dialog;
use crate::settings::TestState;
use crate::ui::Level;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextId {
    Command(usize),
    Output(CommandId),
}

#[derive(Default)]
pub(super) struct Runs {
    pub panes: HashMap<CommandId, Pane>,
    queue: Vec<Task>,
    serial: u64,
}

pub(super) struct Pane {
    serial: u64,
    request: Request,
    cancel: Option<Arc<StartGate>>,
    pub expanded: bool,
    pub view: Rect,
    pub offset: f32,
    pub max_scroll: f32,
    pub follow: bool,
    pub output: TextBlock,
    lines: VecDeque<String>,
    finished: Option<(String, Level)>,
}

impl Pane {
    pub fn running(&self) -> bool {
        self.cancel.is_some()
    }

    pub fn stopping(&self) -> bool {
        self.cancel.as_ref().is_some_and(|cancel| cancel.stopped())
    }

    pub fn previewing(&self) -> bool {
        self.running() && self.request.unit.is_some() && self.request.review.is_none()
    }

    pub fn label(&self, target: &str) -> (String, Level) {
        let (text, level) = if self.stopping() {
            ("Stopping…".to_string(), Level::Plain)
        } else if self.previewing() {
            ("Reading installed unit…".into(), Level::Plain)
        } else {
            self.finished.clone().unwrap_or_else(|| ("Running…".into(), Level::Plain))
        };
        if target == self.request.remote.host {
            (text, level)
        } else {
            (format!("{text} · {}", self.request.remote.host), level)
        }
    }

    fn append(&mut self, lines: Vec<String>) {
        self.lines.extend(lines);
        self.lines.drain(..self.lines.len().saturating_sub(OUTPUT_LINES));
        let text = self.lines.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        self.output.text.set_text(&text);
    }
}

impl App {
    pub fn take_setup_runs(&mut self) -> Vec<Task> {
        std::mem::take(&mut self.setup.runs.queue)
    }

    pub(crate) fn choose_setup_run(&mut self, id: CommandId) {
        if id.copy_only() || self.dialog.is_some() || self.setup.runs.panes.get(&id).is_some_and(Pane::running) {
            return;
        }
        let target = self.setup_target();
        if !target.ssh_configured() {
            return;
        }
        let remote = match self.setup_remote() {
            Ok(remote) => remote,
            Err(error) => {
                self.toast(crate::app::sentence(&error), Level::Bad);
                return;
            }
        };
        let Some((block, check)) = target
            .steps()
            .into_iter()
            .find_map(|step| step.commands.into_iter().find(|block| block.id == id).map(|block| (block, step.check)))
        else {
            return;
        };
        let request =
            Request { id, remote, command: block.text, check, keys_path: target.keys, unit: block.unit, review: None };
        if self.setup_conflict(&request) {
            return;
        }
        if id.requires_confirmation() && request.unit.is_none() {
            self.show_dialog(Dialog::SetupConfirm(Box::new(request)));
        } else {
            self.start_setup_run(request);
        }
    }

    fn setup_conflict(&mut self, request: &Request) -> bool {
        let occupied = request.id.requires_confirmation()
            && self.setup.runs.panes.values().any(|pane| {
                pane.running()
                    && pane.request.id.requires_confirmation()
                    && same_host(&pane.request.remote.host, &request.remote.host)
            });
        if occupied {
            self.toast("Another setup change is already running on this server.", Level::Warn);
        }
        occupied
    }

    pub(crate) fn start_setup_run(&mut self, request: Request) {
        if self.setup_conflict(&request) {
            return;
        }
        let runs = &mut self.setup.runs;
        if runs.panes.get(&request.id).is_some_and(Pane::running) {
            return;
        }
        runs.serial += 1;
        let serial = runs.serial;
        let cancel = Arc::new(StartGate::default());
        runs.panes.insert(
            request.id,
            Pane {
                serial,
                request: request.clone(),
                cancel: Some(cancel.clone()),
                expanded: !request.id.interactive(),
                view: Rect::default(),
                offset: 0.0,
                max_scroll: 0.0,
                follow: true,
                output: TextBlock::new(""),
                lines: VecDeque::new(),
                finished: None,
            },
        );
        runs.queue.push(Task { serial, request, cancel });
    }

    pub(crate) fn stop_setup_run(&mut self, id: CommandId) {
        if let Some(cancel) = self.setup.runs.panes.get(&id).and_then(|pane| pane.cancel.as_ref()) {
            cancel.stop();
        }
    }

    pub(crate) fn toggle_setup_output(&mut self, id: CommandId) {
        if let Some(pane) = self.setup.runs.panes.get_mut(&id) {
            pane.expanded = !pane.expanded;
            pane.view = Rect::default();
        }
    }

    pub fn setup_run_event(&mut self, serial: u64, event: RunEvent) {
        let Some(pane) = self.setup.runs.panes.values_mut().find(|pane| pane.serial == serial && pane.running()) else {
            return;
        };
        match event {
            RunEvent::Lines(lines) => pane.append(lines),
            RunEvent::Prepared(result) => self.setup_unit_review(serial, result),
            RunEvent::Finished(done) => {
                pane.cancel = None;
                let passed = done.outcome == Outcome::Exit(0);
                let (text, level) = match done.outcome {
                    Outcome::Exit(0) => (format!("Done · exit 0 · {:.1} s", done.elapsed.as_secs_f32()), Level::Good),
                    Outcome::Exit(code) => (format!("Failed · exit {code}"), Level::Bad),
                    Outcome::Stopped => ("Stopped · exit 130".into(), Level::Warn),
                    Outcome::Terminal => ("Opened in terminal".into(), Level::Good),
                    Outcome::Error(message) => {
                        pane.append(vec![message]);
                        pane.expanded = true;
                        ("Failed".into(), Level::Bad)
                    }
                };
                pane.finished = Some((text, level));
                let mut key_to_show = None;
                if let Some(key) = done.key {
                    pane.append(vec!["Key opencode created".into()]);
                    key_to_show = Some(model_gateway::panel::MadeKey {
                        key: key.expose().to_string(),
                        label: "opencode".into(),
                        expires: None,
                        note: format!("Kept as a hash in {} on {}.", pane.request.keys_path, pane.request.remote.host),
                    });
                } else if pane.request.id == CommandId::Key && !passed {
                    pane.append(vec!["Check whether opencode already exists before retrying.".into()]);
                }
                let after = passed.then(|| (pane.request.check, pane.request.remote.clone()));
                if let Some((Some(check), remote)) = after {
                    if self.setup_remote().ok().as_ref() == Some(&remote) {
                        if self.setup.results[check as usize] == Some(TestState::Running) {
                            self.setup.recheck[check as usize] = true;
                        } else {
                            self.check_setup(check);
                        }
                    }
                }
                if let Some(made) = key_to_show {
                    self.show_secret(made);
                }
            }
        }
    }

    fn setup_unit_review(&mut self, serial: u64, result: Result<super::unit::UnitReview, String>) {
        let Some(pane) = self.setup.runs.panes.values_mut().find(|pane| pane.serial == serial && pane.previewing())
        else {
            return;
        };
        let mut request = pane.request.clone();
        pane.cancel = None;
        match result {
            Ok(review) => {
                self.setup.runs.panes.remove(&request.id);
                if self.setup_remote().ok().as_ref() == Some(&request.remote) {
                    request.command = request.unit.as_ref().expect("unit review").command(Some(&review));
                    request.review = Some(review);
                    self.show_dialog(Dialog::SetupConfirm(Box::new(request)));
                }
            }
            Err(error) => {
                pane.append(vec![error]);
                pane.finished = Some(("Preview failed".into(), Level::Bad));
            }
        }
    }

    pub(crate) fn wheel_setup_output(&mut self, x: f32, y: f32, dy: f32) -> bool {
        if !self.view.contains(x, y) {
            return false;
        }
        let Some(pane) = self.setup.runs.panes.values_mut().find(|pane| pane.expanded && pane.view.contains(x, y))
        else {
            return false;
        };
        if pane.max_scroll <= 0.0 {
            return false;
        }
        let next = (pane.offset - dy).clamp(0.0, pane.max_scroll);
        if next == pane.offset {
            return false;
        }
        pane.offset = next;
        pane.follow = next >= pane.max_scroll;
        true
    }
}

fn same_host(left: &str, right: &str) -> bool {
    fn host(server: &str) -> &str {
        server.rsplit('@').next().unwrap_or(server).trim_matches(['[', ']']).trim_end_matches('.')
    }
    host(left).eq_ignore_ascii_case(host(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_mutations_serialize_across_accounts_on_the_same_host() {
        assert!(same_host("alice@Gateway.LAN.", "bob@gateway.lan"));
        assert!(same_host("alice@[::1]", "bob@::1"));
        assert!(!same_host("alice@one", "alice@two"));
    }
}
