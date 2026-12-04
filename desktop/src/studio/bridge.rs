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
            "Setup started · check again after the terminal finishes"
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
            &[(&label, if b.installed { Kind::Secondary } else { Kind::Primary }, Some(Action::BridgeSetup))],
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
                let b = self.studio.bridge.as_ref().ok_or("Check the bridge installation first.")?;
                let mut rows=vec![Row::Text(format!("Setup source · {}",local::bridge_setup_source())),
                    Row::Text(format!("Installation folder · {}",b.dir.display())),
                    Row::Text("The terminal installs missing dependencies and registers workers with Claude Code and Claude Desktop.".into()),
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

    pub(super) fn submit_bridge_form(&mut self) {
        self.studio.tasks.push(Box::new(|| Reply::SetupBridge(local::bridge_install())));
    }

    pub(super) fn bridge_done(&mut self, b: BridgeStatus) {
        self.studio.bridge_busy = false;
        self.studio.bridge_started = false;
        self.studio.unmigrated = b.unmigrated.clone();
        self.studio.bridge = Some(b);
    }
}
