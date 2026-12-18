use super::view::View;
use super::{Action, Edit, Form, Reply, Row};
use crate::app::App;
use crate::local::{self, BridgeStatus, LocalPaths, Prerequisite};
use crate::ui::{self, Level};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Rect},
};

impl App {
    pub(super) fn paint_bridge(&self, v: &mut View) {
        let check = (!self.studio.bridge_busy && self.studio.prerequisite_installing.is_none()).then_some(Action::CheckBridge);
        let state = self.studio.bridge.as_ref();
        let subtitle = if self.studio.bridge_started {
            "Bridge setup is running"
        } else {
            match state {
                Some(b) if b.installed && b.version.is_none() => "Bridge file found · version check failed",
                Some(b) if b.installed && b.accounts.is_err() => "Installed · account check failed",
                Some(b)
                    if b.installed
                        && matches!(&b.accounts, Ok((ready, total)) if ready < total && (*ready > 0 || b.claude_desktop)) =>
                {
                    "Installed · some Claude Code accounts need registration"
                }
                Some(b) if b.installed && !b.claude_code && !b.claude_desktop => "Bridge file found · registration needed",
                Some(b) if b.installed => "Installed · workers",
                Some(_) => "Bridge is not installed on this PC",
                None => "Installation, registration, and runtime checks",
            }
        };
        v.head(
            "Bridge setup",
            subtitle,
            &[(if check.is_some() { "Check again" } else { "Checking…" }, Kind::Secondary, check)],
        );
        let Some(b) = state else {
            v.text("Reading bridge installation…", Level::Plain);
            return;
        };
        if let Some(path) = &b.unmigrated {
            v.notice(
                &format!(
                    "Earlier bridge settings were found at {}. Finish migration before saving the worker list.",
                    path.display()
                ),
                Level::Warn,
                None,
            );
        }
        self.paint_prerequisites(v, b);
        let label = b.setup_label();
        let ready = !self.studio.bridge_started && self.studio.prerequisite_installing.is_none();
        v.heading("Setup");
        if b.git_checkout {
            v.notice("This bridge is a Git checkout. Update it with git pull --ff-only in its folder.", Level::Plain, None);
        }
        let buttons = vec![(label, Kind::Primary, ready.then_some(Action::BridgeSetup))];
        v.right_buttons(v.y, &buttons);
        v.y += 48.0;
        let pal = v.ui.pal;
        v.heading("Installation");
        let bundled = b.bundled_version.as_deref().unwrap_or("Unknown");
        let path =
            self.studio.draft.as_ref().map_or_else(|| b.dir.display().to_string(), |d| d.paths().display_path(&b.dir));
        v.y += ui::pairs_with_faces(
            v.p,
            &pal,
            Rect::new(v.x, v.y, v.w, 0.0),
            [
                (
                    "Installed version",
                    b.version.as_deref().unwrap_or(if b.installed { "Unknown" } else { "Not installed" }),
                    Face::Ui,
                ),
                ("Bundled version", bundled, Face::Ui),
                ("Folder", path.as_str(), Face::Mono),
            ]
            .into_iter(),
        ) + 22.0;
        v.heading("Registration");
        self.bridge_facts(
            v,
            &[("Claude Code", b.claude_code), ("Claude Desktop", b.claude_desktop)],
            "Registered",
            "Unregistered",
        );
        match &b.accounts {
            Ok((ready, total)) => v.text(&format!("Claude Code accounts using this bridge · {ready} of {total}"), if ready == total { Level::Plain } else { Level::Warn }),
            Err(e) => v.notice(e, Level::Warn, None),
        }
        self.runtime_buttons(v);
    }

    fn paint_prerequisites(&self, v: &mut View, b: &BridgeStatus) {
        v.heading("Prerequisites");
        let checks = match &b.prerequisites {
            Ok(checks) => checks,
            Err(error) => {
                v.notice(error, Level::Bad, None);
                return;
            }
        };
        let pal = v.ui.pal;
        let available = !self.studio.bridge_busy && !self.studio.bridge_started && self.studio.prerequisite_installing.is_none();
        for row in checks {
            let item = row.item;
            let running = self.studio.prerequisite_installing == Some(item);
            let failure = self.studio.prerequisite_failures.get(&item);
            let y = v.y;
            let state = if running {
                "Installing…".into()
            } else if row.found {
                if row.version.is_empty() { "Found".into() } else { format!("Found · {}", row.version) }
            } else if failure.is_some() {
                "Failed".into()
            } else {
                "Missing".into()
            };
            ui::card(v.p, &pal, Rect::new(v.x, y, v.w, 58.0));
            let button_x = if row.found {
                v.x + v.w
            } else {
                let label = if running { "Installing…" } else if failure.is_some() { "Retry" } else { "Install" };
                v.right_buttons(
                    y + 12.0,
                    &[(label, Kind::Secondary, available.then_some(Action::InstallPrerequisite(item)))],
                )
            };
            let status_x = v.x + v.w * 0.51;
            let level = if row.found { Level::Good } else if failure.is_some() { Level::Bad } else { Level::Warn };
            v.p.text(Face::Semibold, 14.0, v.x + 16.0, y + 18.0, item.name(), pal.text, status_x - v.x - 28.0);
            v.p.text(Face::Ui, 13.0, status_x, y + 18.0, &state, ui::ink(&pal, level), button_x - status_x - 16.0);
            v.p.text(Face::Ui, 12.0, v.x + 16.0, y + 42.0, item.purpose(), pal.muted, button_x - v.x - 26.0);
            v.y += 66.0;
            if let Some(failure) = failure.filter(|_| !row.found) {
                let download = (!row.url.is_empty()).then_some(("Official download", Action::PrerequisiteDownload(item)));
                v.notice(failure, Level::Bad, download);
            } else if !row.detail.is_empty() && !row.found {
                v.notice(&row.detail, Level::Warn, None);
            }
        }
        v.y += 6.0;
    }

    fn bridge_facts(&self, v: &mut View, facts: &[(&str, bool)], yes: &str, no: &str) {
        let narrow = facts.len() == 4 && v.w < 780.0;
        let columns = if narrow { 2 } else { facts.len() };
        let items = facts.len().div_ceil(columns);
        let h = 28.0 + items as f32 * 30.0;
        let pal = v.ui.pal;
        ui::card(v.p, &pal, Rect::new(v.x, v.y, v.w, h));
        let step = (v.w - 32.0) / columns as f32;
        for (i, (name, ok)) in facts.iter().enumerate() {
            let x = v.x + 16.0 + (i % columns) as f32 * step;
            let y = v.y + 29.0 + (i / columns) as f32 * 30.0;
            let key = if step > 180.0 { 124.0 } else { 98.0 };
            v.p.text(Face::Ui, 13.0, x, y, name, pal.text, key);
            let color = ui::ink(&pal, if *ok { Level::Good } else { Level::Warn });
            if *ok {
                v.p.icon(mdshared_ui::glyph::CHECK, 12.0, x + key + 6.0, y, color);
            }
            v.p.text(Face::Ui, 13.0, x + key + 18.0, y, if *ok { yes } else { no }, color, step - key - 20.0);
        }
        v.y += h + 22.0;
    }

    pub(super) fn check_bridge(&mut self) {
        if self.studio.bridge_busy || self.studio.prerequisite_installing.is_some() {
            return;
        }
        self.studio.bridge_busy = true;
        self.studio.tasks.push(Box::new(|| Reply::Bridge(local::bridge_status(&LocalPaths::resolve()))));
    }

    pub(super) fn bridge_action(&mut self, a: Action) -> Result<(), String> {
        match a {
            Action::CheckBridge => self.check_bridge(),
            Action::InstallPrerequisite(item) => self.start_prerequisite(item)?,
            Action::PrerequisiteDownload(item) => {
                let url = self.studio.bridge.as_ref().and_then(|b| b.prerequisites.as_ref().ok())
                    .and_then(|rows| rows.iter().find(|row| row.item == item))
                    .map(|row| row.url.as_str()).ok_or("Check the prerequisites first.")?;
                local::open_url(url)?;
            }
            Action::BridgeSetup => {
                self.can_setup_bridge()?;
                let b = self.studio.bridge.as_ref().ok_or("Check the bridge installation first.")?;
                let mut rows = vec![
                    Row::Text("Bundled Rust bridge".into()),
                    Row::Text(format!("Installation folder · {}", b.dir.display())),
                    Row::Text("Close Claude Code and Claude Desktop before repairing registration. Worker settings are preserved.".into()),
                    Row::Text("After setup finishes, start a new Claude Code session.".into()),
                ];
                if let Some(path) = &b.unmigrated {
                    rows.push(Row::Text(format!("Manually migrate the old settings in {} before setup. See docs/bridge.md.", path.display())));
                }
                let label = b.setup_label();
                self.begin_form();
                self.open_form(Form::new(label, Edit::BridgeSetup, "Run setup", rows));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn start_prerequisite(&mut self, item: Prerequisite) -> Result<(), String> {
        if self.studio.bridge_busy || self.studio.bridge_started || self.studio.prerequisite_installing.is_some() {
            return Err("Wait for the current setup or check to finish.".into());
        }
        let rows = self.studio.bridge.as_ref().and_then(|b| b.prerequisites.as_ref().ok())
            .ok_or("Check the prerequisites before installing one.")?;
        if !rows.iter().any(|row| row.item == item && !row.found) {
            return Ok(());
        }
        self.studio.prerequisite_installing = Some(item);
        self.studio.tasks.push(Box::new(move || Reply::Prerequisite(item, local::install_prerequisite(item))));
        Ok(())
    }

    pub(super) fn prerequisite_done(&mut self, item: Prerequisite, result: Result<local::PrerequisiteStatus, String>) {
        self.studio.prerequisite_installing = None;
        match result {
            Ok(row) if row.found => {
                self.studio.prerequisite_failures.remove(&item);
                self.toast(format!("{} is ready.", item.name()), Level::Good);
            }
            failure => {
                let detail = match failure {
                    Ok(row) => row.detail,
                    Err(error) => error,
                };
                self.studio.prerequisite_failures.insert(item, detail);
                self.toast(format!("{} setup failed. See the prerequisite for the fix.", item.name()), Level::Bad);
            }
        }
        self.check_bridge();
    }

    fn can_setup_bridge(&self) -> Result<(), String> {
        if self.studio.prerequisite_installing.is_some() {
            return Err("Wait for prerequisite setup to finish.".into());
        }
        if self.local_dirty() || self.studio.save_busy || self.studio.bridge_started {
            return Err("Save or discard local changes before starting bridge setup.".into());
        }
        Ok(())
    }

    pub(super) fn submit_bridge_form(&mut self) -> Result<(), String> {
        self.can_setup_bridge()?;
        let stamp = self.studio.draft.as_ref().ok_or("Load the local configuration first.")?.disk_stamp();
        self.studio.bridge_started = true;
        self.studio.save_busy = true;
        self.studio.tasks.push(Box::new(move || bridge_setup_with(stamp, local::bridge_install)));
        Ok(())
    }

    pub(super) fn setup_bridge_done(
        &mut self,
        result: Result<String, String>,
        latest: Result<local::LocalDraft, String>,
    ) {
        self.studio.save_busy = false;
        self.studio.bridge_started = false;
        self.close_studio_dialog();
        self.disk_done(self.studio.disk_gen, latest.map(Some));
        if let Some(latest) = self.studio.external.take() {
            self.install_draft(latest);
        }
        match result {
            Ok(message) => self.toast(message, Level::Good),
            Err(error) => self.toast(error, Level::Bad),
        }
        self.check_bridge();
    }

    pub(super) fn bridge_done(&mut self, b: BridgeStatus) {
        self.studio.bridge_busy = false;
        if let Ok(rows) = &b.prerequisites {
            for row in rows.iter().filter(|row| row.found) {
                self.studio.prerequisite_failures.remove(&row.item);
            }
        }
        self.studio.unmigrated = b.unmigrated.clone();
        self.studio.bridge = Some(b);
    }
}

fn bridge_setup_with(stamp: local::DraftStamp, install: impl FnOnce() -> Result<String, String>) -> Reply {
    let result = match stamp.refresh() {
        Ok(None) => install(),
        Ok(Some(_)) => Err("The local files changed on disk. Review them before running setup.".into()),
        Err(error) => Err(error),
    };
    Reply::SetupBridge(result, stamp.reload())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn prerequisite_failure_is_kept_for_retry_and_cleared_by_a_successful_check() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().join("operator.conf"), mdshared_ui::theme::LIGHT, std::time::Instant::now());
        let missing = local::PrerequisiteStatus {
            item: Prerequisite::Claude, found: false, version: String::new(), detail: String::new(),
            url: "https://code.claude.com/docs/en/setup#install-on-native-windows".into(),
        };
        let status = |row| BridgeStatus {
            dir: dir.path().into(), installed: true, version: Some("4.5.1".into()), bundled_version: Some("4.5.1".into()),
            git_checkout: false, claude_code: false, claude_desktop: false, accounts: Ok((0, 1)), prerequisites: Ok(vec![row]), unmigrated: None,
        };
        app.bridge_done(status(missing.clone()));
        app.start_prerequisite(Prerequisite::Claude).unwrap();
        assert_eq!(app.studio.prerequisite_installing, Some(Prerequisite::Claude));
        assert!(app.start_prerequisite(Prerequisite::Git).is_err());
        app.take_local_jobs();
        app.prerequisite_done(Prerequisite::Claude, Err("WinGet was not found. Use the official download.".into()));
        app.take_local_jobs();
        app.bridge_done(status(missing.clone()));
        assert!(app.studio.prerequisite_failures[&Prerequisite::Claude].contains("WinGet was not found"));
        app.start_prerequisite(Prerequisite::Claude).unwrap();
        app.take_local_jobs();
        app.bridge_done(status(local::PrerequisiteStatus { found: true, version: "2.1.336".into(), ..missing }));
        assert!(!app.studio.prerequisite_failures.contains_key(&Prerequisite::Claude));
    }

    #[test]
    fn bridge_setup_refuses_dirty_draft_and_reloads_both_files_after_installer_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(dir.path(), dir.path());
        for file in [&paths.opencode, &paths.workers] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "{}").unwrap();
        }
        let mut app = App::new(dir.path().join("operator.conf"), mdshared_ui::theme::LIGHT, std::time::Instant::now());
        let draft = local::LocalDraft::open(paths.clone()).unwrap();
        let stamp = draft.disk_stamp();
        app.studio.draft = Some(draft);
        app.studio.draft.as_mut().unwrap().opencode_mut()["compaction"] = json!({"auto":false});
        assert!(app.submit_bridge_form().is_err());
        assert!(app.take_local_jobs().is_empty());
        let result = bridge_setup_with(stamp, || {
            fs::write(&paths.opencode, r#"{"agents":{"deepseek-flash":{"mode":"all"}}}"#).unwrap();
            fs::write(&paths.workers, r#"{"default":"review","workers":{}}"#).unwrap();
            Err("The installer exited after editing.".into())
        });
        app.studio.draft = Some(local::LocalDraft::open(paths.clone()).unwrap());
        app.local_done(result);
        let reloaded = app.studio.draft.as_ref().unwrap();
        assert!(reloaded.opencode()["agents"]["deepseek-flash"].is_object());
        assert_eq!(reloaded.workers()["default"], "review");
        let stamp = reloaded.disk_stamp();
        fs::write(&paths.workers, "{}").unwrap();
        assert!(matches!(
            bridge_setup_with(stamp, || panic!("external edit must be loaded first")),
            Reply::SetupBridge(Err(_), Ok(_))
        ));
    }
}
