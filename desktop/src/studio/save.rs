use super::{Action, Edit, Form, RawDestination, Reply, Row};
use crate::app::{App, Page};
use crate::local::{LocalDraft, LocalFile, SaveError, SaveIssue, SaveReport};
use crate::ui::{Level, Ui};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Painter, Rect},
};
use std::collections::BTreeSet;

const FILES: [LocalFile; 2] = [LocalFile::OpenCode, LocalFile::Workers];

impl App {
    fn changed_files(&self) -> usize {
        let Some(d) = &self.studio.draft else { return 0 };
        let config_changed = self.raw_dirty() || d.is_changed(LocalFile::OpenCode);
        usize::from(config_changed) + usize::from(d.is_changed(LocalFile::Workers))
    }

    pub fn show_local_bar(&self) -> bool {
        self.local_dirty() || self.studio.save_busy
    }

    pub fn paint_local_bar(&self, ui: &mut Ui, p: &mut Painter, r: Rect) {
        let pal = ui.pal;
        p.fill(r, pal.bar);
        p.fill(Rect::new(r.x, r.y, r.w, p.px()), pal.line);
        let mut v = super::view::View { ui, p, x: r.x + 32.0, y: r.y + 12.0, w: r.w - 64.0, focused: false };
        let busy = self.studio.save_busy;
        let conflict = self.studio.external.is_some() || self.studio.external_error.is_some();
        let action = if conflict { Action::CompareDisk } else { Action::ReviewSave };
        let edge = v.right_buttons(
            v.y,
            &[
                ("Discard", Kind::Secondary, (!busy).then_some(Action::DiscardDraft)),
                (
                    if busy {
                        "Saving…"
                    } else if conflict {
                        "Compare latest"
                    } else {
                        "Review & save"
                    },
                    Kind::Primary,
                    (!busy).then_some(action),
                ),
            ],
        );
        let count = self.changed_files();
        let label = if conflict {
            "Local files changed on disk".into()
        } else if count == 1 {
            "1 local file changed".into()
        } else {
            format!("{count} local files changed")
        };
        v.p.text(Face::Ui, 13.0, v.x, r.cy(), &label, pal.text, edge - v.x - 16.0);
    }

    pub(super) fn save_action(&mut self, action: Action) -> Result<(), String> {
        match action {
            Action::ReviewSave => {
                if self.studio.save_busy || !self.local_dirty() {
                    return Ok(());
                }
                if self.raw_dirty() {
                    self.prompt_raw(RawDestination::Save);
                    return Ok(());
                }
                let d = self.studio.draft.clone().ok_or("Load configuration first.")?;
                let schema = self.studio.schema.clone().ok_or("The schema is unavailable.")?;
                self.begin_form();
                let rows = review_rows(&d);
                let mut form = Form::new("Review & save", Edit::ReviewSave, "Save", rows);
                form.allowed = false;
                self.open_form(form);
                self.studio.preview_gen += 1;
                let generation = self.studio.preview_gen;
                self.studio
                    .tasks
                    .push(Box::new(move || Reply::Preflight(generation, d.preflight(&schema).map(|_| ()))));
            }
            Action::DiscardDraft => {
                if self.studio.save_busy {
                    return Ok(());
                }
                let rows = self.draft_file_rows("Discard the staged changes and load the files from disk.");
                self.begin_form();
                self.open_form(Form::new("Discard local changes", Edit::DiscardDraft, "Discard", rows));
            }
            Action::CompareDisk => {
                if self.studio.save_busy {
                    return Ok(());
                }
                self.apply_raw()?;
                if let Some(latest) = self.studio.external.clone() {
                    self.conflict_form(&latest);
                } else {
                    self.studio.compare_pending = true;
                    self.check_local_files();
                    if let Some(error) = self.studio.external_error.clone() {
                        self.toast(error, Level::Bad);
                    }
                }
            }
            Action::UndoPartialSave => {
                let undo = self.studio.undo_save.as_ref().ok_or("There is no completed save step to undo.")?;
                let mut rows=vec![Row::Text("Restore the OpenCode values from before the partial save. The unfinished worker draft will be discarded.".into())];
                rows.extend(review_rows(undo));
                self.begin_form();
                self.open_form(Form::new("Undo completed changes", Edit::UndoPartialSave, "Restore OpenCode", rows));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub fn local_tick(&mut self) {
        if self.page == Page::Workers {
            self.refresh_worker_quotas();
        }
        if self.studio.draft.is_some() && (super::is_local_page(self.page) || self.local_dirty()) {
            self.check_local_files();
        }
    }

    fn check_local_files(&mut self) {
        if self.studio.watching || self.studio.save_busy {
            return;
        }
        let Some(stamp) = self.studio.draft.as_ref().map(LocalDraft::disk_stamp) else {
            return;
        };
        self.studio.watching = true;
        let base_gens = self.studio.disk_gen;
        self.studio.tasks.push(Box::new(move || Reply::Disk(base_gens, stamp.refresh())));
    }

    pub(super) fn disk_done(&mut self, generation: u64, result: Result<Option<LocalDraft>, String>) {
        self.studio.watching = false;
        let comparison = std::mem::take(&mut self.studio.compare_pending);
        if generation != self.studio.disk_gen || self.studio.save_busy {
            return;
        }
        match result {
            Ok(Some(latest)) => {
                self.studio.external_error = None;
                if comparison {
                    self.studio.external = Some(latest.clone());
                    self.conflict_form(&latest);
                } else if self.local_dirty() || self.dialog.is_some() {
                    self.studio.external = Some(latest);
                } else {
                    self.install_draft(latest);
                    self.toast("Reloaded local files after an external edit.", Level::Plain);
                }
            }
            Ok(None) => {
                self.studio.external_error = None;
                self.studio.external = None;
            }
            Err(error) => self.studio.external_error = Some(error),
        }
    }

    pub(super) fn install_draft(&mut self, draft: LocalDraft) {
        self.studio.draft = Some(draft);
        self.studio.disk_gen += 1;
        self.studio.external = None;
        self.studio.external_error = None;
        self.studio.raw = None;
        if self.studio.config_tab == 2 {
            self.refresh_raw();
        }
    }

    fn conflict_form(&mut self, latest: &LocalDraft) {
        let Some(draft) = &self.studio.draft else { return };
        let (_, conflicts) = draft.rebase(latest.clone(), &BTreeSet::new());
        let mut rows =
            vec![Row::Text("Local files changed outside the app. Uncontested draft changes will be kept.".into())];
        if conflicts.is_empty() {
            rows.push(Row::Text("The on-disk changes affect different fields.".into()));
        } else {
            rows.push(Row::Text(
                "Select Use draft value for each conflict you want to overwrite. Unchecked fields keep the disk value."
                    .into(),
            ));
            for (i, (file, change)) in conflicts.into_iter().enumerate() {
                rows.push(Row::Heading(format!("{} · {}", file_label(file), change.path)));
                rows.push(Row::Changes(change.details));
                rows.push(Row::Check("Use draft value".into(), i));
            }
        }
        self.begin_form();
        self.studio.rebase_snapshot = Some(latest.clone());
        self.open_form(Form::new("Compare latest", Edit::Rebase, "Apply conflict choices", rows));
    }

    pub(super) fn submit_save_form(&mut self, form: &Form) -> Result<(), String> {
        match form.edit {
            Edit::ReviewSave | Edit::UndoPartialSave => {
                if !form.allowed || self.studio.save_busy {
                    return Ok(());
                }
                let d = (if matches!(form.edit, Edit::UndoPartialSave) {
                    self.studio.undo_save.clone()
                } else {
                    self.studio.draft.clone()
                })
                .ok_or("Load configuration first.")?;
                self.queue_local_save(d)?;
            }
            Edit::DiscardDraft => {
                if self.studio.save_busy {
                    return Ok(());
                }
                let paths = self.draft_mut()?.paths().clone();
                self.studio.save_busy = true;
                self.studio.tasks.push(Box::new(move || Reply::Discarded(LocalDraft::open(paths))));
            }
            Edit::Rebase => {
                let latest = self.studio.rebase_snapshot.take().ok_or("The latest disk copy is unavailable.")?;
                let (next, _) = self.draft_mut()?.rebase(latest, &form.marked);
                self.install_draft(next);
                self.toast("Conflict choices applied. Review the remaining changes before saving.", Level::Good);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn queue_local_save(&mut self, mut draft: LocalDraft) -> Result<(), String> {
        let schema = self.studio.schema.clone().ok_or("The schema is unavailable.")?;
        self.studio.save_busy = true;
        self.studio.tasks.push(Box::new(move || {
            let result = draft.save(&schema);
            Reply::Saved(draft, result)
        }));
        Ok(())
    }

    pub(super) fn preflight_done(&mut self, generation: u64, result: Result<(), SaveError>) {
        if generation != self.studio.preview_gen {
            return;
        }
        if let Some(form) = self.studio.form.as_mut().filter(|f| matches!(f.edit, Edit::ReviewSave)) {
            form.allowed = result.is_ok();
            if let Err(error) = result {
                form.error = Some(error.to_string());
                if matches!(error.issue, SaveIssue::Conflict) {
                    form.rows.push(Row::Buttons(vec![("Compare latest", Action::CompareDisk)]));
                }
            }
        }
    }

    pub(super) fn save_done(&mut self, draft: LocalDraft, result: Result<SaveReport, SaveError>) {
        self.studio.save_busy = false;
        self.studio.undo_save = result
            .as_ref()
            .err()
            .filter(|e| e.completed.opencode.is_some())
            .and_then(|_| self.studio.draft.as_ref().map(|earlier| earlier.undo_saved_opencode(draft.clone())));
        self.install_draft(draft);
        match result {
            Ok(report) => {
                self.studio.restart_required |= report.restart_required;
                self.studio.auth = None;
                self.close_studio_dialog();
                self.toast("Local changes saved.", Level::Good);
                if self.studio.exit_after_save {
                    self.studio.exit_ready = true;
                }
            }
            Err(error) => {
                self.studio.restart_required |= error.completed.restart_required;
                let mut rows = vec![Row::Text(error.to_string())];
                if error.completed.opencode.is_some() {
                    rows.push(Row::Text("OpenCode saved. The worker list still needs saving.".into()));
                }
                let (label, action) = if matches!(error.issue, SaveIssue::Conflict) {
                    ("Compare latest", Action::CompareDisk)
                } else {
                    ("Review remaining changes", Action::ReviewSave)
                };
                let mut buttons = vec![(label, action)];
                if self.studio.undo_save.is_some() {
                    buttons.push(("Undo completed changes", Action::UndoPartialSave));
                }
                rows.push(Row::Buttons(buttons));
                self.open_form(Form::new("Save needs attention", Edit::ProviderMenu, "", rows));
                self.check_local_files();
            }
        }
    }

    pub(super) fn discard_done(&mut self, result: Result<LocalDraft, String>) {
        self.studio.save_busy = false;
        match result {
            Ok(draft) => {
                self.install_draft(draft);
                self.close_studio_dialog();
                if self.studio.exit_after_save {
                    self.studio.exit_ready = true;
                }
            }
            Err(error) => {
                self.studio.exit_after_save = false;
                self.close_studio_dialog();
                self.toast(error, Level::Bad);
            }
        }
    }

    fn draft_file_rows(&self, description: &str) -> Vec<Row> {
        let mut rows = vec![Row::Text(description.into())];
        if let Some(d) = &self.studio.draft {
            for file in FILES {
                if d.is_changed(file) || (file == LocalFile::OpenCode && self.raw_dirty()) {
                    if let Some(path) = d.snapshot(file) {
                        rows.push(Row::Text(path.path.display().to_string()));
                    }
                }
            }
        }
        rows
    }

    pub fn request_local_exit(&mut self) -> bool {
        if self.studio.save_busy {
            return false;
        }
        if self.studio.route.progress.is_some() || self.studio.form.as_ref().is_some_and(|form| form.modified) {
            if self.studio.exit_after_route
                || self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::ExitPrompt))
            {
                return false;
            }
            let running = self.studio.route.progress.is_some();
            self.studio.suspended_form = self.studio.form.take();
            self.studio.suspended_picker = self.studio.picker.take();
            self.open_form(Form::new(
                if running { "A route test is running" } else { "Unapplied form edits" },
                Edit::ExitPrompt,
                "",
                vec![
                    Row::Text(if running {
                        "Close Claude Workers after the test has cancelled its jobs and sessions.".into()
                    } else {
                        "Apply the open form before closing to keep its edits.".into()
                    }),
                    Row::Buttons(vec![if running {
                        ("Cancel test and exit", Action::ExitTest)
                    } else {
                        ("Discard form and close", Action::ExitForm)
                    }]),
                ],
            ));
            return false;
        }
        if !self.local_dirty() {
            return true;
        }
        let mut rows = self.draft_file_rows("Review or discard the draft before closing Claude Workers.");
        rows.push(Row::Buttons(vec![("Discard draft", Action::ExitDiscard), ("Review & save", Action::ExitSave)]));
        self.begin_form();
        self.open_form(Form::new("Unsaved local changes", Edit::ExitPrompt, "", rows));
        false
    }

    pub fn take_local_exit(&mut self) -> bool {
        std::mem::take(&mut self.studio.exit_ready)
    }

    pub(super) fn review_for_exit(&mut self, save: bool) -> Result<(), String> {
        self.studio.exit_after_save = true;
        self.save_action(if save { Action::ReviewSave } else { Action::DiscardDraft })
    }

    pub fn review_local_shortcut(&mut self) -> bool {
        if !super::is_local_page(self.page) || !self.local_dirty() || self.find.is_some() || self.dialog.is_some() {
            return false;
        }
        self.studio_action(Action::ReviewSave);
        true
    }

    pub(super) fn show_external_notice(&self, v: &mut super::view::View) {
        if self.studio.external.is_some() || self.studio.external_error.is_some() {
            if !self.local_dirty() && self.page == Page::Bridge {
                return;
            }
            let text = self.studio.external_error.as_deref().unwrap_or("A local file changed outside the app.");
            v.notice(text, Level::Warn, Some(("Compare latest", Action::CompareDisk)));
        }
    }
}

fn file_label(file: LocalFile) -> &'static str {
    if file == LocalFile::OpenCode {
        "OpenCode configuration"
    } else {
        "Workers list"
    }
}

fn review_rows(d: &LocalDraft) -> Vec<Row> {
    let mut rows = vec![];
    for file in FILES.into_iter().filter(|f| d.is_changed(*f)) {
        let path = &d.snapshot(file).expect("editable file").path;
        rows.push(Row::Heading(
            path.file_name().and_then(std::ffi::OsStr::to_str).unwrap_or(file_label(file)).to_owned(),
        ));
        rows.push(Row::Text(path.display().to_string()));
        let changes = d.review_changes(file);
        if changes.is_empty() {
            rows.push(Row::Text("Write the current list in its displayed order.".into()));
        } else {
            rows.push(Row::Changes(changes));
        }
    }
    rows
}
