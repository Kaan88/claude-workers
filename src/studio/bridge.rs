use super::view::View;
use super::{Action, Edit, Form, Reply, Row};
use crate::app::App;
use crate::local::{self, BridgeStatus, LocalPaths};
use crate::ui::{self, Level};
use mdshared_ui::{
    controls::button::Kind,
    gfx::{Face, Rect},
};

impl App {
    pub(super) fn paint_bridge(&self, v: &mut View) {
        let check = (!self.studio.bridge_busy).then_some(Action::CheckBridge);
        let state = self.studio.bridge.as_ref();
        let subtitle = if self.studio.bridge_started {
            "Setup is running in a terminal"
        } else {
            match state {
                Some(b) if b.installed => "Installed · workers",
                Some(_) => "Bridge is not installed on this PC",
                None => "Installation, registration, and runtime checks",
            }
        };
        v.head(
            "Bridge",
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
        let pal = v.ui.pal;
        v.heading("Installation");
        let latest = match (&b.version, &b.latest) {
            (Some(version), Some(latest)) if version == latest => format!("{latest} · up to date"),
            (_, Some(latest)) => format!("{latest} · available"),
            _ => "Latest version unknown".into(),
        };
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
                ("Latest version", latest.as_str(), Face::Ui),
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
        v.heading("Dependencies");
        self.bridge_facts(
            v,
            &[("Node.js", b.node), ("Claude Code CLI", b.claude), ("OpenCode", b.opencode), ("Codex CLI", b.codex)],
            "Found",
            "Missing",
        );
        v.heading("Setup");
        let height = if v.w < 740.0 { 120.0 } else { 96.0 };
        ui::card(v.p, &pal, Rect::new(v.x, v.y, v.w, height));
        let narrow = v.w < 740.0;
        let label = b.setup_label();
        let y = v.y + 14.0;
        let x = v.right_buttons(
            y + if narrow { 35.0 } else { 0.0 },
            &[(
                &label,
                if b.installed { Kind::Secondary } else { Kind::Primary },
                (!self.studio.bridge_started).then_some(Action::BridgeSetup),
            )],
        );
        v.p.text(
            Face::Mono,
            12.5,
            v.x + 16.0,
            y + 16.0,
            local::bridge_setup_source(),
            pal.text,
            if narrow { v.w - 32.0 } else { x - v.x - 26.0 },
        );
        let text =
            "Setup opens in a terminal. After it finishes, restart Claude Desktop and start a new Claude Code session.";
        v.p.paragraph(Face::Ui, 13.0, v.x + 16.0, v.y + if narrow { 87.0 } else { 58.0 }, v.w - 32.0, text, pal.muted);
        v.y += height + 18.0;
        self.runtime_buttons(v);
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
        if self.studio.bridge_busy {
            return;
        }
        self.studio.bridge_busy = true;
        self.studio.tasks.push(Box::new(|| Reply::Bridge(local::bridge_status(&LocalPaths::resolve(), true))));
    }

    pub(super) fn bridge_action(&mut self, a: Action) -> Result<(), String> {
        match a {
            Action::CheckBridge => self.check_bridge(),
            Action::BridgeSetup => {
                self.can_setup_bridge()?;
                let b = self.studio.bridge.as_ref().ok_or("Check the bridge installation first.")?;
                let mut rows=vec![Row::Text(format!("Setup source · {}",local::bridge_setup_source())),
                    Row::Text(format!("Installation folder · {}",b.dir.display())),
                    Row::Text("Setup edits ~/.config/opencode/opencode.json. It backs up the file and adds or updates the deepseek-flash agent. It may run one short DeepSeek test request.".into()),
                    Row::Text("After setup finishes, restart Claude Desktop and start a new Claude Code session.".into())];
                if let Some(path) = &b.unmigrated {
                    rows.push(Row::Text(format!("Setup migrates {} when earlier jobs have finished.", path.display())));
                }
                let label = b.setup_label();
                self.begin_form();
                self.open_form(Form::new(label, Edit::BridgeSetup, "Open setup terminal", rows));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn can_setup_bridge(&self) -> Result<(), String> {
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
