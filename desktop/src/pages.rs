//! The gateway pages.
//! Each draws from `(x, top)` down in a column `w` wide and says where it ended, so the frame
//! (`paint`) can scroll it; Settings is the toolkit's inline settings form, which scrolls itself.

use mdshared_app::fmt::{count, date};
use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::gfx::{Face, Painter, Rect};
use model_gateway::ctl::duration;
use model_gateway::panel::{AccessPolicy, Conn, RuleView, Run};

use crate::app::{sentence, Act, App, FieldId, Page, DAYS, GROUPS};
use crate::paint::PAD;
use crate::ui::{self, ink, Cell, Col, Level, Ui, TILE_H};
use crate::work::Job;

mod diagnostics;

const GAP: f32 = 22.0;
const LOG_LINE: f32 = 18.0;

impl App {
    /// Draws the open page (not Settings); the y where it ended.
    pub fn paint_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32, focused: bool) -> f32 {
        match self.page {
            Page::Overview => self.overview(ui, p, x, top, w),
            Page::Activity => self.activity_page(ui, p, x, top, w, focused),
            Page::Keys => self.keys_page(ui, p, x, top, w),
            Page::Usage => self.usage_page(ui, p, x, top, w),
            Page::Diagnostics => self.diagnostics_page(ui, p, x, top, w),
            Page::Access => self.access_page(ui, p, x, top, w, focused),
            Page::Limits => self.limits_page(ui, p, x, top, w, focused),
            Page::Log => self.log_page(ui, p, x, top, w, focused),
            Page::Settings => top,
            Page::Setup => self.paint_setup(ui, p, Rect::new(x, top, w, 0.0), focused),
            _ => self.paint_studio_page(ui, p, Rect::new(x, top, w, 0.0), focused),
        }
    }

    /// The page's title and a line under it; the y below them.
    fn head(&self, p: &mut Painter, x: f32, y: f32, w: f32, title: &str, sub: &str) -> f32 {
        ui::page_head(p, &self.pal, x, y, w, title, sub)
    }

    /// Why the gateway's data is not there, when it is not: the settings, connecting, not
    /// running, unreachable, refused. The height used (none while it answers).
    fn state_banner(&self, ui: &mut Ui, p: &mut Painter, x: f32, y: f32, w: f32) -> f32 {
        let open = Some(("Open Settings", Act::GoSettings));
        let (level, text, button) = if let Some(e) = &self.conf_error {
            (Level::Bad, format!("The settings cannot be used: {}", sentence(e)), open)
        } else {
            match &self.status {
                None => (Level::Plain, format!("Connecting to the gateway {} ...", self.target_words()), None),
                Some(s) if s.conn == Conn::Up => return 0.0,
                Some(s) => {
                    let problem = sentence(s.problem.as_deref().unwrap_or(""));
                    let unset = if self.conf.exists {
                        String::new()
                    } else {
                        " Nothing is set up yet: the app looks for a gateway on this computer. Open Settings to point it at your server."
                            .to_string()
                    };
                    match s.conn {
                        Conn::NotRunning => {
                            let start = if self.location.as_ref().is_some_and(|l| l.remote.is_some()) {
                                " Start it there (model-gateway, or its systemd unit), or check the server in Settings."
                            } else {
                                " Start it on this computer with model-gateway, or point the app at your server in Settings."
                            };
                            let start = if unset.is_empty() { start } else { "" };
                            (Level::Bad, format!("{problem}{unset}{start}"), open)
                        }
                        Conn::Unreachable => {
                            (Level::Bad, format!("The gateway's machine cannot be reached. {problem}"), open)
                        }
                        _ => (Level::Bad, format!("Something answered but refused the panel. {problem}"), open),
                    }
                }
            }
        };
        ui::notice(ui, p, x, y, w, level, &text, button) + GAP
    }

    fn busy(&self, job: &Job) -> bool {
        self.is_busy(job)
    }

    fn tiles(&self, p: &mut Painter, x: f32, y: f32, w: f32, tiles: &[(&str, String, String, Level)]) -> f32 {
        let cols = if w >= 760.0 { 4 } else { 2 };
        let gap = 12.0;
        let tw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        for (i, (label, value, sub, level)) in tiles.iter().enumerate() {
            let (c, r) = (i % cols, i / cols);
            let tr = Rect::new(x + c as f32 * (tw + gap), y + r as f32 * (TILE_H + gap), tw, TILE_H);
            ui::tile(p, &self.pal, tr, label, value, sub, *level);
        }
        tiles.len().div_ceil(cols) as f32 * (TILE_H + gap) + 8.0
    }

    // ---- Overview ----

    fn overview(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32) -> f32 {
        let pal = self.pal;
        let mut y = self.head(p, x, top, w, "Server status", &format!("Gateway {}", self.target_words()));
        if self.conf_error.is_some()
            || self.status.as_ref().is_some_and(|s| s.conn != Conn::Up)
            || (self.status.is_none() && !self.conf.exists)
        {
            let details = self.conf_error.as_deref().or_else(|| self.status.as_ref()?.problem.as_deref());
            let details = details.map_or_else(|| "Install a gateway or connect to one in Settings.".into(), sentence);
            let label = Page::Setup.label();
            let bw = button::width(p, label, Kind::Secondary);
            let text_w = w - bw - 48.0;
            let height = 52.0 + p.paragraph_height(Face::Ui, 13.0, text_w, &details);
            ui::card(p, &pal, Rect::new(x, y, w, height));
            p.text(Face::Semibold, 14.5, x + 16.0, y + 23.0, "No gateway yet", pal.text, text_w);
            ui::para(p, x + 16.0, y + 38.0, text_w, &details, 13.0, pal.muted);
            ui.button(p, x + w - 16.0 - bw, y + 20.0, label, Kind::Secondary, Some(Act::Nav(Page::Setup)));
            return y + height;
        }
        y += self.state_banner(ui, p, x, y, w);
        let Some(g) = self.running().cloned() else { return y };
        let label = "Test route";
        let bw = button::width(p, label, Kind::Secondary);
        ui.button(p, x + w - bw, top + 2.0, label, Kind::Secondary, Some(self.overview_test_action()));
        if let Some(note) = &g.version_note {
            y += ui::notice(ui, p, x, y, w, Level::Warn, &sentence(note), None) + GAP;
        }
        let public = if !g.public.configured {
            ("Nothing public".to_string(), "no trusted proxy".to_string(), Level::Plain)
        } else if g.public.on {
            ("On".into(), format!("{} public runs now", g.public.runs), Level::Good)
        } else {
            ("Off".into(), format!("{} refused since the switch", count(g.public.refused)), Level::Warn)
        };
        let errors: u64 = g.errors.values().sum();
        let tiles = [
            (
                "State",
                if g.draining { "Draining".to_string() } else { "Up".to_string() },
                format!("for {}, version {}", duration(g.uptime_secs), g.version),
                if g.draining { Level::Warn } else { Level::Good },
            ),
            (
                "Runs in use",
                format!("{} of {}", g.slots.in_use, g.slots.max),
                format!("{} at most per key without a limit", g.slots.per_key_default),
                if g.slots.free == 0 { Level::Warn } else { Level::Plain },
            ),
            (
                "Waiting for tool results",
                count(g.waiting_for_tools),
                "runs parked for their client".into(),
                Level::Plain,
            ),
            ("Idle", count(g.idle), "finished, kept for the next message".into(), Level::Plain),
            (
                "Requests",
                count(g.requests),
                format!("{} runs, {} busy (429), {} errors", count(g.runs_started), count(g.busy_429), count(errors)),
                Level::Plain,
            ),
            ("Public access", public.0, public.1, public.2),
            (
                "Locked-out addresses",
                count(g.locked_addresses),
                "after too many wrong keys".into(),
                if g.locked_addresses > 0 { Level::Bad } else { Level::Plain },
            ),
            (
                "Keys",
                if g.keys.required { format!("{} named", count(g.keys.named_live)) } else { "None needed".into() },
                if g.keys.unnamed > 0 { format!("{} unnamed", g.keys.unnamed) } else { "live named keys".into() },
                Level::Plain,
            ),
            ("Address", g.listen.clone(), format!("process {}", g.pid), Level::Plain),
        ];
        y += self.tiles(p, x, y, w, &tiles);
        // What can be done from here.
        let mut bx = x;
        let drain = Job::Drain { on: !g.draining, plan: None };
        let busy = self.busy(&drain);
        let label = if g.draining { "Stop draining" } else { "Drain (refuse new runs)" };
        bx += ui.button(p, bx, y, label, Kind::Secondary, (!busy).then_some(Act::Drain(!g.draining))).w + 8.0;
        let end_busy = self.busy_any(|j| matches!(j, Job::EndWaiting { id: None, .. }));
        let end = (g.waiting_for_tools + g.idle > 0 && !end_busy).then_some(Act::EndAll);
        bx += ui.button(p, bx, y, "End all waiting and idle runs", Kind::Secondary, end).w + 8.0;
        ui.button(p, bx, y, "View activity", Kind::Subtle, Some(Act::GoRuns));
        y += button::HEIGHT + GAP;

        y += ui::heading(p, &pal, x, y, "Runs in progress");
        y += self.runs_table(ui, p, x, y, w, &g.runs, false) + GAP;

        y += ui::heading(p, &pal, x, y, "Errors since the start");
        let text = if g.errors.is_empty() {
            "None.".to_string()
        } else {
            g.errors.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")
        };
        y += ui::para(p, x, y, w, &text, 13.0, if g.errors.is_empty() { pal.muted } else { pal.text }) + GAP;

        y += ui::heading(p, &pal, x, y, "Models");
        y += ui::para(p, x, y, w, &g.models.join(", "), 13.0, pal.text) + GAP;

        if let Some(d) = &g.discovery {
            y += ui::heading(p, &pal, x, y, "Model discovery");
            let busy = self.busy_any(|j| matches!(j, Job::Discovery { .. }));
            let action = |name| (!busy).then(|| Act::Discovery(name, String::new(), String::new()));
            if d.enabled {
                let label = if d.scanning { "Checking..." } else { "Check now" };
                let refresh = if d.scanning { None } else { action("refresh") };
                let bw = ui.button(p, x, y, label, Kind::Secondary, refresh).w;
                ui.button(p, x + bw + 8.0, y, "Pause hourly checks", Kind::Subtle, action("pause"));
                y += button::HEIGHT + 8.0;
                if let Some(t) = d.checked {
                    let note = format!("Last check: {} {:02}:{:02} UTC. New models need approval.",
                        date(t as i64, 0), t / 3600 % 24, t / 60 % 60);
                    y += ui::para(p, x, y, w, &note, 13.0, pal.muted) + 8.0;
                }
                if !d.failed.is_empty() {
                    let note = format!("Could not read: {}. Existing routes are unchanged.", d.failed.join(", "));
                    y += ui::para(p, x, y, w, &note, 13.0, pal.text) + 8.0;
                }
                let mut suggestions = Vec::new();
                for (provider, ids) in &d.candidates {
                    for id in ids {
                        let approve =
                            (!busy && !d.scanning).then(|| Act::Discovery("approve", provider.clone(), id.clone()));
                        suggestions.push(vec![
                            Cell::Text(provider.clone()),
                            Cell::Mono(id.clone()),
                            Cell::Buttons(vec![("Approve".into(), Kind::Secondary, approve)]),
                        ]);
                    }
                }
                let cols = [Col::fixed("Provider", 120.0), Col::new("Available model", 1.0), Col::fixed("", 110.0)];
                let empty = if d.scanning || d.checked.is_none() {
                    "Checking providers..."
                } else {
                    "No suggestions available."
                };
                y += ui::table(ui, p, x, y, w, &cols, suggestions, empty) + GAP;
            } else {
                ui.button(p, x, y, "Enable hourly model checks", Kind::Secondary, action("enable"));
                y += button::HEIGHT + GAP;
            }
        }

        y += ui::heading(p, &pal, x, y, "The gateway");
        let c = &g.config;
        let codex = match &c.codex {
            Some(codex) => format!("{codex} for {}", c.codex_models.join(", ")),
            None => "none".into(),
        };
        let rows = [
            ("Address", g.listen.clone()),
            ("Version", g.version.clone()),
            ("Process", g.pid.to_string()),
            ("CLI", c.cli.clone()),
            ("Login", c.credential.clone()),
            ("Codex", codex),
            (
                "Trusted proxies",
                if c.trusted_proxies.is_empty() { "none".into() } else { c.trusted_proxies.join(", ") },
            ),
            ("CORS", if c.cors_origins.is_empty() { "off".into() } else { c.cors_origins.join(", ") }),
            ("State directory", c.state_dir.clone()),
            ("Keys file", g.keys.file.clone().unwrap_or_default()),
        ];
        y += ui::pairs(p, &pal, x, y, w, &rows) + GAP;

        let lh = ui::heading(p, &pal, x, y, "Limits");
        let lw = Ui::small_button_w(p, "Change the limits");
        ui.small_button(p, x + w - lw, y + 11.0, "Change the limits", Kind::Subtle, Some(Act::GoLimits));
        y += lh;
        let rows: Vec<Vec<Cell>> = g
            .limits
            .iter()
            .map(|(k, v)| {
                let value = match v {
                    serde_json::Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                vec![
                    Cell::Mono(k.clone()),
                    Cell::Text(value),
                    Cell::Muted(if g.live_limits.contains(k) { "yes".into() } else { String::new() }),
                ]
            })
            .collect();
        let cols = [Col::new("Limit", 1.2), Col::new("Now", 1.0), Col::new("Changes while running", 1.0)];
        y += ui::table(ui, p, x, y, w, &cols, rows, "No limits reported.");
        y
    }

    /// The runs, with End and Cancel buttons when `actions`; its height.
    #[allow(clippy::too_many_arguments)] // a drawing call: a place, a width and what to draw
    fn runs_table(&self, ui: &mut Ui, p: &mut Painter, x: f32, y: f32, w: f32, runs: &[Run], actions: bool) -> f32 {
        let mut cols = vec![
            Col::fixed("Run", 88.0),
            Col::fixed("Age", 64.0),
            Col::new("Now", 1.1),
            Col::new("Came", 0.8),
            Col::new("Key", 1.0),
            Col::new("Model", 1.0),
            Col::new("Route", 1.3),
            Col::new("Request", 2.0),
        ];
        if actions {
            cols.push(Col::fixed("", 136.0));
        }
        let rows = runs
            .iter()
            .map(|r| {
                let mut row = vec![
                    Cell::Mono(r.id.clone()),
                    Cell::Text(duration(r.age_secs)),
                    match r.waiting_secs {
                        None => Cell::Chips(vec![("working".into(), Level::Good)]),
                        Some(s) if r.idle => Cell::Chips(vec![(format!("idle {}", duration(s)), Level::Plain)]),
                        Some(s) => Cell::Chips(vec![(format!("waiting {}", duration(s)), Level::Warn)]),
                    },
                    if r.public {
                        Cell::Chips(vec![("tunnel".into(), Level::Warn)])
                    } else {
                        Cell::Muted("direct".into())
                    },
                    Cell::Text(r.key.clone()),
                    Cell::Text(r.model.clone()),
                    Cell::Text(format!("{} ({})", r.route, r.protocol)),
                    Cell::Muted(format!(
                        "tools {}, images {}, messages {}{}",
                        r.tools,
                        r.images,
                        r.msgs,
                        if r.stream { ", streamed" } else { "" }
                    )),
                ];
                if actions {
                    let mut buttons = Vec::new();
                    if r.waiting_secs.is_some() {
                        let busy = self.busy(&Job::EndWaiting { id: Some(r.id.clone()), plan: None });
                        buttons.push(("End".to_string(), Kind::Secondary, (!busy).then(|| Act::EndRun(r.id.clone()))));
                    }
                    let busy = self.busy(&Job::CancelRun { id: r.id.clone(), plan: None });
                    buttons.push((
                        "Cancel".to_string(),
                        Kind::Destructive,
                        (!busy).then(|| Act::CancelRun(r.id.clone())),
                    ));
                    row.push(Cell::Buttons(buttons));
                }
                row
            })
            .collect();
        ui::table(ui, p, x, y, w, &cols, rows, "No run is in progress.")
    }

    // ---- Runs ----

    fn activity_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32, focused: bool) -> f32 {
        let subtitle = if self.activity_source == 0 {
            "The runs in progress, read every few seconds. Never their content."
        } else {
            "Jobs reported by the Claude Workers bridge"
        };
        let y = self.head(p, x, top, w, "Activity", subtitle);
        let tabs = ui.selector(p, x, y, &["Gateway runs", "Worker jobs"], self.activity_source, Act::ActivitySource);
        let y = tabs.bottom() + 14.0;
        if self.activity_source != 0 {
            return y + ui::notice(
                ui,
                p,
                x,
                y,
                w,
                Level::Plain,
                "Worker jobs appear here once the bridge is connected.",
                None,
            );
        }
        self.runs_page(ui, p, x, y, w, focused)
    }

    fn runs_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, mut y: f32, w: f32, focused: bool) -> f32 {
        let fw = 340.0_f32.min(w * 0.45);
        self.paint_field(ui, p, FieldId::RunsFilter, Rect::new(x, y, fw, button::HEIGHT), focused);
        let mut bx = x + fw + 12.0;
        let waiting = self.running().is_some_and(|g| g.waiting_for_tools + g.idle > 0);
        let end_busy = self.busy_any(|j| matches!(j, Job::EndWaiting { id: None, .. }));
        bx += ui
            .button(p, bx, y, "End all waiting and idle runs", Kind::Secondary, (waiting && !end_busy).then_some(Act::EndAll))
            .w
            + 8.0;
        ui.button(p, bx, y, "Refresh", Kind::Subtle, Some(Act::Refresh));
        y += button::HEIGHT + GAP;
        y += self.state_banner(ui, p, x, y, w);
        let Some(g) = self.running().cloned() else { return y };
        let words = self.field_text(FieldId::RunsFilter).to_lowercase();
        let runs: Vec<Run> = g
            .runs
            .into_iter()
            .filter(|r| {
                words.is_empty()
                    || [
                        &r.id,
                        &r.key,
                        &r.model,
                        &r.route,
                        &r.protocol,
                        &(if r.public { "tunnel" } else { "direct" }).to_string(),
                    ]
                    .iter()
                    .any(|f| f.to_lowercase().contains(&words))
            })
            .collect();
        y + self.runs_table(ui, p, x, y, w, &runs, true)
    }

    // ---- Keys ----

    fn keys_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32) -> f32 {
        let pal = self.pal;
        let mut y =
            self.head(p, x, top, w, "Keys", "The named keys clients send. A new key is shown once, when it is made.");
        let mut bx = x;
        bx += ui.button(p, bx, y, "New key...", Kind::Primary, Some(Act::NewKey)).w + 8.0;
        let prune_busy = self.busy_any(|j| matches!(j, Job::PruneKeys { .. }));
        let any_revoked = self.keys.data.as_ref().is_some_and(|k| k.keys.iter().any(|k| !k.live));
        bx +=
            ui.button(
                p,
                bx,
                y,
                "Remove the revoked keys",
                Kind::Secondary,
                (any_revoked && !prune_busy).then_some(Act::PruneKeys),
            )
            .w + 8.0;
        ui.button(p, bx, y, "Refresh", Kind::Subtle, Some(Act::Refresh));
        y += button::HEIGHT + GAP;
        if let Some(e) = &self.keys.error {
            return y + ui::notice(ui, p, x, y, w, Level::Bad, &sentence(&e.message), None);
        }
        let Some(list) = self.keys.data.clone() else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Reading the keys ...", pal.muted, w);
            return y + 24.0;
        };
        let place = if list.from_gateway {
            format!("Kept by the gateway on the other machine, in {}.", list.file.as_deref().unwrap_or("its keys file"))
        } else {
            format!("Kept in {}.", list.file.as_deref().unwrap_or("the keys file"))
        };
        y += ui::para(p, x, y, w, &place, 13.0, pal.muted) + 10.0;
        let cols = [
            Col::fixed("Id", 96.0),
            Col::new("Label", 1.2),
            Col::new("State", 1.5),
            Col::fixed("Made", 104.0),
            Col::new("Limits", 2.0),
            Col::fixed("", 212.0),
        ];
        let rows = list
            .keys
            .iter()
            .map(|k| {
                let level = if !k.live {
                    Level::Plain
                } else if k.state.starts_with("expired") {
                    Level::Bad
                } else {
                    Level::Good
                };
                let mut buttons = Vec::new();
                if k.live {
                    let eb = self.busy_any(|j| matches!(j, Job::UpdateKey { edit, .. } if edit.name == k.id));
                    buttons.push(("Edit".to_string(), Kind::Secondary, (!eb).then(|| Act::EditKey(k.id.clone()))));
                    let rb = self.busy_any(|j| matches!(j, Job::RotateKey { name, .. } if *name == k.id));
                    buttons.push(("Rotate".to_string(), Kind::Secondary, (!rb).then(|| Act::RotateKey(k.id.clone()))));
                    let vb = self.busy_any(|j| matches!(j, Job::RevokeKey { name, .. } if *name == k.id));
                    buttons.push((
                        "Revoke".to_string(),
                        Kind::Destructive,
                        (!vb).then(|| Act::RevokeKey(k.id.clone())),
                    ));
                }
                vec![
                    Cell::Mono(k.id.clone()),
                    Cell::Text(k.label.clone()),
                    Cell::Chips(vec![(k.state.clone(), level)]),
                    Cell::Text(date(k.created as i64, 0)),
                    Cell::Muted(if k.limits.is_empty() { "none of its own".into() } else { k.limits.clone() }),
                    Cell::Buttons(buttons),
                ]
            })
            .collect();
        y + ui::table(ui, p, x, y, w, &cols, rows, "No keys yet. New key... makes one.")
    }

    // ---- Usage ----

    fn usage_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32) -> f32 {
        let pal = self.pal;
        let mut y = self.head(p, x, top, w, "Usage", "Requests, runs and tokens counted by the gateway (UTC days).");
        let labels: Vec<&str> = DAYS.iter().map(|(_, l)| *l).collect();
        p.text(Face::Semibold, 12.5, x, y + 14.0, "Period", pal.muted, 60.0);
        let r = ui.selector(p, x + 56.0, y, &labels, self.usage_days, Act::UsageDays);
        let mut gx = r.right() + 24.0;
        let room = x + w - gx;
        let wide = room > 470.0;
        if !wide {
            y += 40.0;
            gx = x;
        }
        p.text(Face::Semibold, 12.5, gx, y + 14.0, "Rows", pal.muted, 50.0);
        let g = ui.selector(p, gx + if wide { 44.0 } else { 56.0 }, y, &GROUPS, self.usage_group, Act::UsageGroup);
        ui.button(p, g.right() + 16.0, y - 2.0, "Refresh", Kind::Subtle, Some(Act::Refresh));
        y += 28.0 + GAP;
        if let Some(e) = &self.usage.error {
            return y + ui::notice(ui, p, x, y, w, Level::Bad, &sentence(&e.message), None);
        }
        let Some(u) = self.usage.data.clone() else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Reading the usage ...", pal.muted, w);
            return y + 24.0;
        };
        let from = if u.live { "From the running gateway." } else { "From the usage file: no gateway answers." };
        let note = format!("{from} Reuse shows the share of input tokens read from cache.");
        y += ui::para(p, x, y, w, &note, 13.0, pal.muted) + 10.0;
        let cols = [
            Col::new("", 1.7),
            Col::num("Reqs", 0.8),
            Col::num("Runs", 0.7),
            Col::num("Errors", 0.7),
            Col::num("Input", 1.0),
            Col::num("Output", 1.0),
            Col::num("Cached", 1.0),
            Col::num("Written", 1.0),
            Col::num("Reuse", 0.9),
            Col::num("Time", 0.8),
        ];
        let row = |name: String, c: &model_gateway::panel::Counts, total: bool| -> Vec<Cell> {
            let cell = |t: String| if total { Cell::Strong(t) } else { Cell::Text(t) };
            vec![
                cell(name),
                cell(count(c.requests)),
                cell(count(c.runs)),
                cell(count(c.errors)),
                cell(count(c.input)),
                cell(count(c.output)),
                cell(count(c.cache_read)),
                cell(count(c.cache_creation)),
                cell(model_gateway::usage::cache_reuse_text(c.input, c.cache_read, c.cache_creation)),
                cell(duration(c.millis / 1000)),
            ]
        };
        let group = match self.usage_group {
            0 => &u.by_key,
            1 => &u.by_model,
            2 => &u.by_route,
            3 => &u.by_day,
            _ => &u.by_hour,
        };
        let mut rows = vec![row("Total".into(), &u.total, true)];
        rows.extend(group.iter().map(|r| row(r.name.clone(), &r.counts, false)));
        y + ui::table(ui, p, x, y, w, &cols, rows, "Nothing counted.")
    }

    // ---- Access ----

    fn access_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32, focused: bool) -> f32 {
        let pal = self.pal;
        let mut y = self.head(
            p,
            x,
            top,
            w,
            "Access",
            "Who may come through the tunnel: the switch, the recent visitors, the lists at Cloudflare and Cloudflare Access.",
        );

        // The tunnel switch.
        y += ui::heading(p, &pal, x, y, "Public access (the tunnel switch)");
        match self.running().cloned() {
            None => y += self.state_banner(ui, p, x, y, w),
            Some(g) if !g.public.configured => {
                y += ui::notice(
                    ui,
                    p,
                    x,
                    y,
                    w,
                    Level::Plain,
                    "No trusted proxy is configured: nothing is public, so the switch has no effect.",
                    None,
                ) + GAP;
            }
            Some(g) => {
                let pb = g.public;
                let h = 92.0;
                ui::card(p, &pal, Rect::new(x, y, w, h));
                let busy = self.busy_any(|j| matches!(j, Job::SetPublic { .. }));
                ui.switch(p, x + 16.0, y + 24.0, pb.on, (!busy).then_some(Act::Public(!pb.on)));
                let (word, level) = if pb.on { ("ON", Level::Good) } else { ("OFF", Level::Warn) };
                let cw = ui.chip(p, x + 68.0, y + 24.0, word, level);
                let proxies = pb.trusted_proxies.join(", ");
                let text = if pb.on {
                    format!("Requests through {proxies} are let in; {} public runs now.", pb.runs)
                } else {
                    format!(
                        "Requests through {proxies} are refused: {} since the switch; {} public runs still going.",
                        count(pb.refused),
                        pb.runs
                    )
                };
                p.text(Face::Ui, 13.0, x + 76.0 + cw, y + 24.0, &text, pal.text, w - 92.0 - cw);
                let cancel = self.cancel_public;
                ui.checkbox(
                    p,
                    x + 10.0,
                    y + 50.0,
                    "When switching off, also cancel the runs that came in through the tunnel",
                    cancel,
                    Some(Act::CancelPublic),
                );
                y += h + GAP;
            }
        }

        // Who came lately.
        y += ui::heading(p, &pal, x, y, "Recent visitors through the tunnel");
        y += ui::para(
            p,
            x,
            y,
            w,
            "The client addresses of the last public requests, kept in the gateway's memory only.",
            13.0,
            pal.muted,
        ) + 10.0;
        let can_change = self.location.as_ref().is_some_and(|l| l.cloudflare.is_some());
        if let Some(e) = &self.recent.error {
            y += ui::notice(ui, p, x, y, w, Level::Bad, &sentence(&e.message), None) + GAP;
        } else if let Some(r) = self.recent.data.clone() {
            if let Some(note) = &r.note {
                y += ui::para(p, x, y, w, &sentence(note), 13.0, pal.muted) + 10.0;
            }
            if !r.visitors.is_empty() {
                let cols = [
                    Col::new("Address", 1.4),
                    Col::num("Requests", 0.7),
                    Col::num("Refused", 0.7),
                    Col::new("Last", 0.8),
                    Col::new("Last key", 1.0),
                    Col::new("State", 2.2),
                    Col::fixed("", 136.0),
                ];
                let changing =
                    |a: &str| self.busy_any(|j| matches!(j, Job::ChangeList { address, .. } if address == a));
                let rows = r
                    .visitors
                    .iter()
                    .map(|v| {
                        let mut chips = Vec::new();
                        if v.locked {
                            chips.push(("locked out".to_string(), Level::Bad));
                        }
                        if let Some(b) = &v.blocked_by {
                            chips.push((format!("blocked by {b}"), Level::Bad));
                        }
                        if let Some(a) = &v.allowed_by {
                            chips.push((format!("allowed by {a}"), Level::Good));
                        }
                        if v.outside_allow_list {
                            chips.push(("not on the allow list".to_string(), Level::Warn));
                        }
                        if v.proxy {
                            chips.push(("the proxy itself".to_string(), Level::Plain));
                        }
                        let usable = !v.proxy && can_change && !changing(&v.address);
                        let mut buttons = Vec::new();
                        if v.blocked_by.is_none() {
                            buttons.push((
                                "Block".to_string(),
                                Kind::Destructive,
                                usable.then(|| Act::Block(v.address.clone())),
                            ));
                        }
                        if v.allowed_by.is_none() {
                            buttons.push((
                                "Allow".to_string(),
                                Kind::Secondary,
                                usable.then(|| Act::Allow(v.address.clone())),
                            ));
                        }
                        vec![
                            Cell::Mono(v.address.clone()),
                            Cell::Text(count(v.count)),
                            Cell::Text(count(v.denied)),
                            Cell::Text(format!("{} ago", duration(r.now.saturating_sub(v.last)))),
                            Cell::Text(v.key.clone()),
                            Cell::Chips(chips),
                            Cell::Buttons(buttons),
                        ]
                    })
                    .collect();
                y += ui::table(ui, p, x, y, w, &cols, rows, "") + GAP;
            } else {
                y += 6.0;
            }
        } else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Asking the gateway ...", pal.muted, w);
            y += 24.0 + GAP;
        }

        // The two lists at Cloudflare.
        y += ui::heading(p, &pal, x, y, "Addresses at Cloudflare");
        y += ui::para(
            p,
            x,
            y,
            w,
            "Two rules of the gateway's own among the zone's custom rules: a block list, and an allow list that refuses every address not on it. No other rule is touched.",
            13.0,
            pal.muted,
        ) + 10.0;
        let not_set_up =
            self.firewall.error.as_ref().is_some_and(|e| e.kind == model_gateway::panel::ErrorKind::NotSetUp);
        if let Some(e) = &self.firewall.error {
            let level = if not_set_up { Level::Warn } else { Level::Bad };
            let button = not_set_up.then_some(("Open Settings", Act::GoSettings));
            y += ui::notice(ui, p, x, y, w, level, &sentence(&e.message), button) + GAP;
        } else if let Some(f) = self.firewall.data.clone() {
            y += ui::para(
                p,
                x,
                y,
                w,
                &format!(
                    "Zone {}, host {}; the zone's {} other custom rules are never touched.",
                    f.zone, f.host, f.other_rules
                ),
                13.0,
                pal.muted,
            ) + 12.0;
            p.text(Face::Semibold, 13.0, x, y + 9.0, "Blocked", pal.text, w);
            y += 26.0;
            y += self.rule_table(ui, p, x, y, w, &f.block, true) + 16.0;
            p.text(Face::Semibold, 13.0, x, y + 9.0, "Allowed (the allow list)", pal.text, w);
            y += 26.0;
            y += self.rule_table(ui, p, x, y, w, &f.allow, false) + 16.0;
        } else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Reading Cloudflare ...", pal.muted, w);
            y += 30.0;
        }
        if !not_set_up {
            let fw = 300.0_f32.min(w * 0.4);
            let changing = self.busy_any(|j| matches!(j, Job::ChangeList { .. }));
            for (id, label, word, act, kind) in [
                (FieldId::BlockAddress, "Block an address", "Block", Act::BlockTyped, Kind::Destructive),
                (FieldId::AllowAddress, "Allow an address", "Allow", Act::AllowTyped, Kind::Secondary),
            ] {
                p.text(Face::Ui, 13.0, x, y + button::HEIGHT / 2.0, label, pal.text, 130.0);
                self.paint_field(ui, p, id, Rect::new(x + 136.0, y, fw, button::HEIGHT), focused);
                ui.button(p, x + 148.0 + fw, y, word, kind, (!changing).then_some(act));
                y += button::HEIGHT + 10.0;
            }
            ui.button(p, x, y + 4.0, "Read Cloudflare again", Kind::Subtle, Some(Act::ReadCloudflare));
            y += button::HEIGHT + 4.0 + GAP;
        }

        // Cloudflare Access.
        y += ui::heading(p, &pal, x, y, "Cloudflare Access");
        y + self.access_section(ui, p, x, y, w)
    }

    /// One of the gateway's rules at Cloudflare as a table, or what to make of a rule changed by
    /// hand; its height.
    #[allow(clippy::too_many_arguments)] // a drawing call: a place, a width and what to draw
    fn rule_table(&self, ui: &mut Ui, p: &mut Painter, x: f32, y: f32, w: f32, rule: &RuleView, block: bool) -> f32 {
        if rule.state == "edited" {
            let text = format!(
                "The gateway's {} rule was changed by hand and is not overwritten: {}. Its expression: {}",
                if block { "block" } else { "allow" },
                rule.why.as_deref().unwrap_or(""),
                rule.expression.as_deref().unwrap_or("")
            );
            let button = block.then_some(("Replace it with a block of the address typed below", Act::ReplaceRule));
            return ui::notice(ui, p, x, y, w, Level::Warn, &text, button);
        }
        let cols = [Col::new("Address", 1.0), Col::fixed("", 120.0)];
        let rows = rule
            .addresses
            .iter()
            .map(|a| {
                let busy = self.busy_any(|j| matches!(j, Job::ChangeList { address, .. } if address == a));
                let act = if block { Act::Unblock(a.clone()) } else { Act::Disallow(a.clone()) };
                vec![
                    Cell::Mono(a.clone()),
                    Cell::Buttons(vec![(
                        if block { "Unblock".into() } else { "Remove".into() },
                        Kind::Secondary,
                        (!busy).then_some(act),
                    )]),
                ]
            })
            .collect();
        let empty = if block {
            "Nothing is blocked."
        } else {
            "No allow list: every address may come (as far as Access and the keys let it)."
        };
        ui::table(ui, p, x, y, w, &cols, rows, empty)
    }

    /// The Access applications of the hostname with the account's reusable policies to choose
    /// from; its height.
    fn access_section(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, y0: f32, w: f32) -> f32 {
        let pal = self.pal;
        let mut y = y0;
        if let Some(e) = &self.access.error {
            let not_set_up = e.kind == model_gateway::panel::ErrorKind::NotSetUp;
            let level = if not_set_up { Level::Warn } else { Level::Bad };
            let button = not_set_up.then_some(("Open Settings", Act::GoSettings));
            return ui::notice(ui, p, x, y, w, level, &sentence(&e.message), button);
        }
        let Some(a) = self.access.data.clone() else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Reading Cloudflare Access ...", pal.muted, w);
            return 24.0;
        };
        let backups =
            self.location.as_ref().and_then(|l| l.backup_dir.clone()).unwrap_or_else(|| "the settings folder".into());
        y += ui::para(
            p,
            x,
            y,
            w,
            &format!(
                "Who may come through the tunnel at all is decided by Cloudflare Access, before the gateway asks for a key. Only an application's list of policies is ever changed here; the application is saved to {backups} first."
            ),
            13.0,
            pal.muted,
        ) + 12.0;
        if let Some(note) = &a.note {
            y += ui::notice(ui, p, x, y, w, Level::Warn, &sentence(note), None) + 12.0;
        }
        for app in &a.apps {
            let chosen = self.chosen_for(&app.id);
            let changed = self.chosen.contains_key(&app.id);
            let by_id = |id: &str| a.policies.iter().find(|p| p.id == id);
            let mut order: Vec<&AccessPolicy> = chosen.iter().filter_map(|id| by_id(id)).collect();
            order.extend(a.policies.iter().filter(|p| !chosen.contains(&p.id)));

            // The application.
            let now = if app.policies.is_empty() {
                "none".to_string()
            } else {
                app.policies.iter().map(|p| format!("{} ({})", p.name, p.decision)).collect::<Vec<_>>().join(", ")
            };
            let lines = [
                format!("{}, {}", app.kind, app.id),
                format!("Domains: {}", app.domains.join(", ")),
                format!("Policies now: {now}"),
            ];
            let head_h = 40.0 + lines.len() as f32 * 20.0 + 10.0;
            ui::card(p, &pal, Rect::new(x, y, w, head_h));
            p.text(
                Face::Semibold,
                15.0,
                x + 16.0,
                y + 22.0,
                &format!("Application \"{}\"", app.name),
                pal.text,
                w - 32.0,
            );
            for (i, line) in lines.iter().enumerate() {
                let color = if i == 0 { pal.muted } else { pal.text };
                p.text(Face::Ui, 13.0, x + 16.0, y + 48.0 + i as f32 * 20.0, line, color, w - 32.0);
            }
            y += head_h + 10.0;
            if app.policies.iter().any(|p| !p.reusable) {
                y += ui::notice(
                    ui,
                    p,
                    x,
                    y,
                    w,
                    Level::Warn,
                    "Some of its policies belong to this application alone; saving a choice here replaces them with reusable ones.",
                    None,
                ) + 10.0;
            }
            p.text(
                Face::Semibold,
                13.0,
                x,
                y + 10.0,
                "Reusable policies of the account: tick the ones it should have, in order",
                pal.text,
                w,
            );
            y += 28.0;
            for policy in order {
                let on = chosen.contains(&policy.id);
                let at = chosen.iter().position(|id| *id == policy.id);
                let mut rules = vec![if policy.include.is_empty() {
                    "include: nobody".to_string()
                } else {
                    format!("include: {}", policy.include.join(", "))
                }];
                if !policy.exclude.is_empty() {
                    rules.push(format!("exclude: {}", policy.exclude.join(", ")));
                }
                if !policy.require.is_empty() {
                    rules.push(format!("require: {}", policy.require.join(", ")));
                }
                let used = policy.app_count.map(|n| format!("; used by {n} applications")).unwrap_or_default();
                let h = 30.0 + 20.0 + rules.len() as f32 * 18.0 + 12.0;
                let r = Rect::new(x, y, w, h);
                p.frame(r, 8.0, if on { ui::tint(&pal, Level::Plain) } else { ui::card_fill(&pal) }, pal.line);
                let label = policy.name.clone();
                let cb = ui.checkbox(
                    p,
                    x + 8.0,
                    y + 6.0,
                    &label,
                    on,
                    Some(Act::Policy { app: app.id.clone(), id: policy.id.clone() }),
                );
                let mut cx = cb.right() + 8.0;
                let level = if policy.decision == "deny" {
                    Level::Bad
                } else if policy.everyone {
                    Level::Warn
                } else {
                    Level::Good
                };
                cx += ui.chip(p, cx, y + 20.0, &policy.decision, level) + 6.0;
                if let Some(at) = at {
                    ui.chip(p, cx, y + 20.0, &format!("precedence {}", at + 1), Level::Plain);
                }
                let tx = x + 40.0;
                let tw = w - 40.0 - 150.0;
                p.text(Face::Ui, 12.5, tx, y + 44.0, &format!("{}{used}", policy.summary), pal.muted, tw);
                for (i, line) in rules.iter().enumerate() {
                    p.text(Face::Mono, 12.0, tx, y + 63.0 + i as f32 * 18.0, line, pal.muted, tw);
                }
                if let Some(at) = at {
                    let ids = (app.id.clone(), policy.id.clone());
                    let up = (at > 0).then(|| Act::PolicyUp { app: ids.0.clone(), id: ids.1.clone() });
                    let down =
                        (at + 1 < chosen.len()).then(|| Act::PolicyDown { app: ids.0.clone(), id: ids.1.clone() });
                    let dw = Ui::small_button_w(p, "Down");
                    let uw = Ui::small_button_w(p, "Up");
                    ui.small_button(p, r.right() - 12.0 - dw, r.cy(), "Down", Kind::Secondary, down);
                    ui.small_button(p, r.right() - 18.0 - dw - uw, r.cy(), "Up", Kind::Secondary, up);
                }
                y += h + 8.0;
            }
            y += 6.0;
            let saving = self.busy_any(|j| matches!(j, Job::SetAccess { app: id, .. } if *id == app.id));
            let sw = ui
                .button(
                    p,
                    x,
                    y,
                    "Save the policies of this application",
                    Kind::Primary,
                    (!saving).then(|| Act::SaveAccess(app.id.clone())),
                )
                .w;
            ui.button(
                p,
                x + sw + 8.0,
                y,
                "Undo my changes",
                Kind::Secondary,
                changed.then(|| Act::UndoAccess(app.id.clone())),
            );
            if changed {
                p.text(
                    Face::Ui,
                    12.5,
                    x + sw + 16.0 + 150.0,
                    y + 16.0,
                    "Not saved yet.",
                    ink(&pal, Level::Warn),
                    200.0,
                );
            }
            y += button::HEIGHT + GAP;
        }
        y - y0
    }

    // ---- Limits ----

    fn limits_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32, focused: bool) -> f32 {
        use model_gateway::limits::Kind as LimitKind;
        let pal = self.pal;
        let mut y = self.head(
            p,
            x,
            top,
            w,
            "Mode & limits",
            "The gateway's own limits. A live one changes at once; runs in progress keep the limits they started with.",
        );
        if self.running().is_none() {
            y += self.state_banner(ui, p, x, y, w);
        }
        if let Some(e) = &self.limits.error {
            return y + ui::notice(ui, p, x, y, w, Level::Bad, &sentence(&e.message), None);
        }
        let Some(view) = self.limits.data.clone() else {
            p.text(Face::Ui, 13.0, x, y + 10.0, "Asking the gateway ...", pal.muted, w);
            return y + 24.0;
        };

        // Where a change is kept.
        let text = match &view.config_file {
            Some(file) => format!(
                "The gateway reads its options from {file} when it starts. A change saved there lasts after a restart; one that is not lasts until the gateway stops."
            ),
            None => "The gateway was started without --config, so there is no file to save a change in: a change lasts until it stops. The README's \"Limits that outlast a restart\" says how to move the limits into a file.".to_string(),
        };
        let tw = w - 32.0;
        let th = p.paragraph_height(Face::Ui, 13.0, tw, &text);
        let note_h =
            view.note.as_ref().map(|n| p.paragraph_height(Face::Ui, 12.5, tw, &sentence(n)) + 8.0).unwrap_or(0.0);
        let card_h = 44.0 + th + note_h + 44.0;
        ui::card(p, &pal, Rect::new(x, y, w, card_h));
        p.text(Face::Semibold, 14.0, x + 16.0, y + 22.0, "Lasting after a restart", pal.text, tw);
        let mut cy = y + 40.0;
        cy += ui::para(p, x + 16.0, cy, tw, &text, 13.0, pal.muted);
        if let Some(note) = &view.note {
            cy += 6.0;
            cy += ui::para(p, x + 16.0, cy, tw, &sentence(note), 12.5, ink(&pal, Level::Warn)) + 2.0;
        }
        cy += 8.0;
        let has_file = view.config_file.is_some();
        let saving = self.saving_limits();
        let cb = ui.checkbox(
            p,
            x + 10.0,
            cy,
            "Save each change to the config file too",
            saving,
            has_file.then_some(Act::LimitsSaveEach),
        );
        let busy_all = self.busy_any(|j| matches!(j, Job::SaveLimits { .. }));
        let sw = Ui::small_button_w(p, "Save all live limits now");
        ui.small_button(
            p,
            cb.right() + 16.0,
            cy + 14.0,
            "Save all live limits now",
            Kind::Secondary,
            (has_file && !busy_all).then_some(Act::LimitsSaveAll),
        );
        ui.small_button(p, cb.right() + 24.0 + sw, cy + 14.0, "Refresh", Kind::Subtle, Some(Act::Refresh));
        y += card_h + GAP;

        // Every limit: what it is, its value, and a control to change a live one.
        let control_x = x + w - 330.0;
        for (i, l) in view.limits.iter().enumerate() {
            let claude = l.name == "claude-mode";
            let expanded = claude || l.kind == LimitKind::Pattern;
            let row_h = if expanded {
                76.0 + p.paragraph_height(Face::Ui, 12.0, w - 32.0, &l.help)
            } else {
                64.0
            };
            let r = Rect::new(x, y, w, row_h);
            ui::card(p, &pal, r);
            let left_w = control_x - x - 150.0;
            let label = if claude { "Claude mode" } else { &l.name };
            p.text(
                Face::Mono,
                13.0,
                x + 16.0,
                y + 20.0,
                label,
                pal.text,
                if expanded { w - 32.0 } else { left_w },
            );
            let mut chip_x = x + 16.0 + p.measure(Face::Mono, 13.0, label) + 10.0;
            if l.live {
                chip_x += ui.chip(p, chip_x, y + 20.0, "live", Level::Good) + 6.0;
            } else {
                chip_x += ui.chip(p, chip_x, y + 20.0, "at restart", Level::Plain) + 6.0;
            }
            if l.on_command_line {
                ui.chip(p, chip_x, y + 20.0, "on the command line", Level::Warn);
            }
            if expanded {
                ui::para(p, x + 16.0, y + 68.0, w - 32.0, &l.help, 12.0, pal.muted);
            } else {
                p.text(
                    Face::Ui,
                    12.0,
                    x + 16.0,
                    y + 44.0,
                    &l.help,
                    pal.muted,
                    left_w,
                );
            }
            // The value now.
            let now = match l.kind {
                LimitKind::Seconds => {
                    format!("{} s ({})", l.value, duration(l.value.parse().unwrap_or(0)))
                }
                LimitKind::Number if !l.unit.is_empty() => format!("{} {}", l.value, l.unit),
                _ => l.value.clone(),
            };
            let cy = if expanded { y + 47.0 } else { y + row_h / 2.0 };
            p.text_right(Face::Semibold, 13.0, control_x - 20.0, cy, &now, pal.text);
            if !l.live {
                p.text(
                    Face::Ui,
                    12.5,
                    control_x,
                    y + row_h / 2.0,
                    "changes at restart",
                    pal.muted,
                    300.0,
                );
                y += row_h + 8.0;
                continue;
            }
            let picked = self.limit_value(&l.name).unwrap_or_default();
            match l.kind {
                LimitKind::Pattern | LimitKind::Number | LimitKind::Seconds => {
                    let id = FieldId::Limit(i as u8);
                    self.paint_field(
                        ui,
                        p,
                        id,
                        Rect::new(control_x, cy - 16.0, 150.0, 32.0),
                        focused,
                    );
                    let unit = if l.kind == LimitKind::Seconds {
                        "seconds"
                    } else {
                        l.unit.as_str()
                    };
                    p.text(Face::Ui, 12.5, control_x + 158.0, cy, unit, pal.muted, 80.0);
                }
                LimitKind::Switch => {
                    let on = picked == "on";
                    let next = if on { "off" } else { "on" };
                    let t = ui.switch(
                        p,
                        control_x,
                        cy,
                        on,
                        Some(Act::LimitPick(l.name.clone(), next.to_string())),
                    );
                    p.text(
                        Face::Ui,
                        13.0,
                        t.right() + 10.0,
                        cy,
                        &picked,
                        pal.text,
                        60.0,
                    );
                }
                LimitKind::Choice => {
                    let labels: Vec<&str> = l
                        .options
                        .iter()
                        .map(|s| match (claude, s.as_str()) {
                            (true, "json") => "Print JSON",
                            (true, "cli") => "Interactive CLI",
                            (_, text) => text,
                        })
                        .collect();
                    let chosen = l.options.iter().position(|o| *o == picked).unwrap_or(0);
                    let options = l.options.clone();
                    let name = l.name.clone();
                    ui.selector(p, control_x, cy - 14.0, &labels, chosen, move |k| {
                        Act::LimitPick(name.clone(), options.get(k).cloned().unwrap_or_default())
                    });
                }
            }
            let changed = picked.trim() != l.value;
            let busy =
                self.busy_any(|j| matches!(j, Job::SetLimit { name, .. } if *name == l.name));
            let aw = Ui::small_button_w(p, "Apply");
            ui.small_button(
                p,
                x + w - 16.0 - aw,
                cy,
                "Apply",
                Kind::Primary,
                (changed && !busy).then(|| Act::LimitApply(l.name.clone())),
            );
            y += row_h + 8.0;
        }
        y
    }

    // ---- Log ----

    fn log_page(&mut self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32, focused: bool) -> f32 {
        let pal = self.pal;
        let mut y = self.head(p, x, top, w, "Log", "The gateway's own log, newest at the end.");
        let fw = 340.0_f32.min(w * 0.45);
        self.paint_field(ui, p, FieldId::LogFilter, Rect::new(x, y, fw, button::HEIGHT), focused);
        let follow = self.follow;
        let cb = ui.checkbox(p, x + fw + 10.0, y + 2.0, "Follow new lines", follow, Some(Act::LogFollow));
        ui.button(p, cb.right() + 10.0, y, "Refresh", Kind::Subtle, Some(Act::Refresh));
        y += button::HEIGHT + GAP;
        if let Some(e) = &self.log_error {
            y += ui::notice(ui, p, x, y, w, Level::Bad, &sentence(e), None) + GAP;
        } else if self.running().is_none() {
            y += self.state_banner(ui, p, x, y, w);
        }
        let words = self.field_text(FieldId::LogFilter).to_lowercase();
        let lines: Vec<&String> =
            self.log.iter().filter(|l| words.is_empty() || l.to_lowercase().contains(&words)).collect();
        let h = (lines.len() as f32 * LOG_LINE + 24.0).max(60.0);
        let r = Rect::new(x, y, w, h);
        ui::card(p, &pal, r);
        if lines.is_empty() {
            let said = if self.log.is_empty() { "No log lines yet." } else { "No line has those words." };
            p.text(Face::Ui, 13.0, x + 16.0, y + 30.0, said, pal.muted, w - 32.0);
        }
        // Only the lines in view are drawn.
        let view = ui.clip;
        let first = (((view.y - y - 12.0) / LOG_LINE).floor().max(0.0)) as usize;
        let last = ((((view.bottom() - y - 12.0) / LOG_LINE).ceil()).max(0.0) as usize).min(lines.len());
        for (i, line) in lines.iter().enumerate().take(last).skip(first) {
            let ly = y + 12.0 + i as f32 * LOG_LINE + LOG_LINE / 2.0;
            p.text(Face::Mono, 12.0, x + 14.0, ly, line, pal.text, w - 28.0);
        }
        y + h
    }

    // ---- Settings ----

    pub fn paint_settings(&mut self, ui: &mut Ui, p: &mut Painter, view: Rect, focused: bool) {
        let pal = self.pal;
        let x = view.x + PAD;
        p.text(Face::Semibold, 24.0, x, view.y + 38.0, "Settings", pal.text, view.w - 2.0 * PAD);
        p.text(
            Face::Ui,
            13.0,
            x,
            view.y + 66.0,
            "The operator's settings, shared with the command line.",
            pal.muted,
            view.w - 2.0 * PAD,
        );
        let setup = Page::Setup.label();
        let bw = button::width(p, setup, Kind::Secondary);
        ui.button(p, view.right() - PAD - bw, view.y + 24.0, setup, Kind::Secondary, Some(Act::Nav(Page::Setup)));
        let r = Rect::new(x, view.y + 88.0, (view.w - PAD - 8.0).max(0.0), (view.h - 92.0).max(0.0));
        self.settings_rect = r;
        let clip = p.clip(Rect::new(view.x + 1.0, r.y, view.w - 1.0, r.h));
        self.settings.form.draw(p, &pal, r, focused && self.dialog.is_none());
        p.restore(clip);
    }
}
