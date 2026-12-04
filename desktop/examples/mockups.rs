//! Headless mockups of the merged app. All data is illustrative.
//!
//! `cargo run --locked --example mockups -- <output directory>`

use std::error::Error;
use std::path::PathBuf;

use mdshared_text::Bitmap;
use mdshared_ui::combo::{self, ComboBox};
use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::controls::field::{self, FramedField};
use mdshared_ui::gfx::{Face, Gfx, Painter, Rect};
use mdshared_ui::theme::{Palette, DARK, LIGHT};
use mdshared_ui::{glyph, overlay};
use model_gateway_desktop::app::{Act, Page};
use model_gateway_desktop::paint::{self, NAV_H, PAD, SIDEBAR_W, TITLE_H};
use model_gateway_desktop::ui::{self, Cell, Col, Level, Ui};

use Kind::{Primary, Secondary, Subtle};
use Level::{Bad, Good, Plain, Warn};

const W: f32 = 1240.0;
const H: f32 = 820.0;
const X: f32 = SIDEBAR_W + PAD;
const RIGHT: f32 = W - PAD;
const CW: f32 = RIGHT - X;
const GAP: f32 = 22.0;
const SERVER: &str = "operator@192.168.1.3";
const URL: &str = "http://192.168.1.3:18090/v1";
const TARGET: &str = "home-gateway/gpt-6.2-sol";
const PROVIDER: &str = "home-gateway";
const WORKER: &str = "gateway-reviewer";
const AGENT: &str = "review-sol";
const OPENCODE_FILE: &str = "~/.config/opencode/opencode.json";
const WORKERS_FILE: &str = "~/.config/claude-workers/workers.json";

// Ui uses the presence of an action to paint enabled controls. The empty hit clip in
// main() discards all hit targets, and the example has no event or job dispatcher.
const ENABLED: Option<Act> = Some(Act::Refresh);
type Button = (&'static str, Kind, bool);

struct Scene<'p, 'bmp> {
    p: &'p mut Painter<'bmp>,
    ui: Ui,
    pal: Palette,
}

impl Scene<'_, '_> {
    fn frame(&mut self, selected: &str) {
        self.p.fill(Rect::new(0.0, 0.0, W, H), self.pal.title);
        paint::title_bar(
            &mut self.ui,
            self.p,
            W,
            false,
            &[("Connected", Good), ("public OFF", Warn), ("runs 2 of 8", Plain), ("1 waiting for tools", Plain)],
        );
        let pages: &[(&str, &[(&str, &str)])] = &[
            (
                "Monitor",
                &[
                    ("Overview", paint::page_icon(Page::Overview)),
                    ("Activity", paint::page_icon(Page::Runs)),
                    ("Log", paint::page_icon(Page::Log)),
                ],
            ),
            (
                "Gateway",
                &[
                    ("Keys", paint::page_icon(Page::Keys)),
                    ("Usage", paint::page_icon(Page::Usage)),
                    ("Limits", paint::page_icon(Page::Limits)),
                    ("Access", paint::page_icon(Page::Access)),
                ],
            ),
            (
                "OpenCode",
                &[
                    ("Models & providers", glyph::SYSTEM),
                    ("Agents", glyph::FUNCTIONS),
                    ("Configuration", glyph::SLIDERS),
                ],
            ),
            ("Claude Workers", &[("Workers", glyph::TASK), ("Bridge", glyph::LINK)]),
            ("Application", &[("Settings", paint::page_icon(Page::Settings))]),
        ];
        let mut y = TITLE_H + 10.0;
        for (group, items) in pages {
            self.muted(22.0, y + 9.0, 174.0, group);
            y += 21.0;
            for (label, icon) in *items {
                paint::nav_row(&mut self.ui, self.p, y, label, icon, *label == selected, None);
                y += NAV_H;
            }
            y += 12.0;
        }
        let find_y = H - 107.0;
        paint::nav_row(&mut self.ui, self.p, find_y, "Find…", glyph::SEARCH, false, None);
        self.muted(134.0, find_y + 17.0, 64.0, "Ctrl+K");
        paint::rail_status(&self.ui, self.p, H - 58.0, "Connected", Good, "192.168.1.3");
        paint::page_surface(&self.ui, self.p, Rect::new(SIDEBAR_W, TITLE_H, W - SIDEBAR_W, H - TITLE_H));
    }

    fn head(&mut self, title: &str, subtitle: &str, actions: &[Button]) -> f32 {
        let top = TITLE_H + 22.0;
        self.right_buttons(RIGHT, top + 2.0, actions);
        ui::page_head(self.p, &self.pal, X, top, CW, title, subtitle)
    }

    fn text(&mut self, x: f32, cy: f32, w: f32, text: &str) {
        self.p.text(Face::Ui, 13.0, x, cy, text, self.pal.text, w);
    }

    fn mono(&mut self, x: f32, cy: f32, w: f32, text: &str) {
        self.p.text(Face::Mono, 12.5, x, cy, text, self.pal.text, w);
    }

    fn muted(&mut self, x: f32, cy: f32, w: f32, text: &str) {
        self.p.text(Face::Ui, 12.5, x, cy, text, self.pal.muted, w);
    }

    fn section(&mut self, x: f32, y: f32, label: &str) -> f32 {
        y + ui::heading(self.p, &self.pal, x, y, label)
    }

    fn expander(&mut self, x: f32, y: f32, label: &str, expanded: bool) -> f32 {
        let icon = if expanded { glyph::DOWN } else { glyph::RIGHT };
        self.p.icon(icon, 14.0, x + 7.0, y + 11.0, self.pal.muted);
        self.section(x + 22.0, y, label)
    }

    fn card(&mut self, r: Rect) {
        ui::card(self.p, &self.pal, r);
    }

    fn buttons(&mut self, mut x: f32, y: f32, actions: &[Button]) {
        for &(label, kind, enabled) in actions {
            let r = self.ui.button(self.p, x, y, label, kind, enabled.then_some(Act::Refresh));
            x = r.right() + 8.0;
        }
    }

    fn right_buttons(&mut self, mut right: f32, y: f32, actions: &[Button]) {
        for &(label, kind, enabled) in actions.iter().rev() {
            let w = button::width(self.p, label, kind);
            let r = Rect::new(right - w, y, w, button::HEIGHT);
            self.ui.button_in(self.p, r, label, kind, enabled.then_some(Act::Refresh));
            right = r.x - 8.0;
        }
    }

    fn table(&mut self, x: f32, y: f32, w: f32, cols: &[Col], rows: Vec<Vec<Cell>>, selected: Option<usize>) -> f32 {
        y + ui::table_with_selection(&mut self.ui, self.p, Rect::new(x, y, w, 0.0), cols, rows, "", selected)
    }

    fn pairs(&mut self, x: f32, y: f32, w: f32, rows: &[(&str, &str)]) -> f32 {
        let rows = rows.iter().map(|&(label, value)| {
            let face = if value.starts_with(['~', '/']) || value == TARGET { Face::Mono } else { Face::Ui };
            (label, value, face)
        });
        y + ui::pairs_with_faces(self.p, &self.pal, Rect::new(x, y, w, 0.0), rows)
    }

    fn segments(&mut self, x: f32, y: f32, labels: &[&str], on: usize) {
        self.ui.selector(self.p, x, y, labels, on, Act::Expiry);
    }

    fn field(&mut self, r: Rect, value: &str, placeholder: &str, mono: bool) {
        let mut field = FramedField::new().with_placeholder(placeholder);
        if mono {
            field = field.with_face(Face::Mono);
        }
        field.field_mut().set_text(value);
        field::draw(self.p, &self.pal, r, &mut field, field::Look::default(), false);
    }

    fn picker(&mut self, x: f32, y: f32, w: f32, value: &str) {
        let mut combo = ComboBox::new([value]).with_text(value);
        combo::draw_combo(self.p, &self.pal, Rect::new(x, y, w, 32.0), &mut combo, combo::Look::default(), false);
    }

    fn filter(&mut self, x: f32, y: f32, value: &str) {
        self.text(x, y + 16.0, 46.0, "Filter");
        self.field(Rect::new(x + 48.0, y, 180.0, 32.0), value, "", false);
    }

    fn notice(&mut self, x: f32, y: f32, w: f32, message: &str, level: Level) -> f32 {
        y + ui::notice(&mut self.ui, self.p, x, y, w, level, message, None)
    }

    fn overview(&mut self) {
        let y = self.head(
            "Overview",
            "The gateway at 192.168.1.3 and the workers on this PC",
            &[("Refresh", Subtle, true)],
        );
        let tiles = [
            ("Gateway", "Up · 2d", "SSH connection available", Good),
            ("Runs in use", "2 of 8", "2 at most per key without a limit", Plain),
            ("Waiting for tools", "1", "runs parked for their client", Plain),
            ("Public access", "Off", "0 public runs now", Plain),
            ("Requests", "1,284", "1,018 runs, 12 errors", Plain),
            ("Keys", "3 live", "6 named keys", Plain),
            ("Worker bridge", "Registered", "last checked 14:29", Good),
            ("OpenCode", "Configuration loaded", "3 configured providers", Good),
        ];
        let gap = 12.0;
        let tw = (CW - gap * 3.0) / 4.0;
        for (i, (label, value, sub, level)) in tiles.into_iter().enumerate() {
            let r = Rect::new(
                X + i.rem_euclid(4) as f32 * (tw + gap),
                y + (i / 4) as f32 * (ui::TILE_H + gap),
                tw,
                ui::TILE_H,
            );
            ui::tile(self.p, &self.pal, r, label, value, sub, level);
        }
        let y = self.notice(
            X,
            y + ui::TILE_H * 2.0 + gap + GAP,
            CW,
            "Claude login reached a usage limit · observed 14:32",
            Warn,
        ) + GAP;
        self.card(Rect::new(X, y, CW, 88.0));
        self.section(X + 16.0, y + 13.0, "Route on this PC");
        self.mono(X + 16.0, y + 55.0, CW - 32.0, "gateway-reviewer → review-sol → home-gateway/gpt-6.2-sol");
        self.buttons(
            X,
            y + 104.0,
            &[("Connect to OpenCode", Primary, true), ("Test route", Secondary, true), ("View activity", Subtle, true)],
        );
        let details_y = y + 104.0 + button::HEIGHT + GAP;
        self.card(Rect::new(X, details_y, CW, 52.0));
        self.section(X + 16.0, details_y + 15.0, "Gateway details ▸");
        self.muted(X + 166.0, details_y + 26.0, 350.0, "Runtime, transport, errors, limits");
    }

    fn activity(&mut self) {
        let y = self.head("Activity", "Gateway runs and jobs reported by the worker bridge", &[]);
        self.segments(X, y, &["Gateway runs", "Worker jobs"], 1);
        self.filter(X, y + 44.0, "");
        self.right_buttons(RIGHT, y + 44.0, &[("Refresh", Secondary, true)]);
        let rows = [
            ("job_k3x_2-review", WORKER, "running", Good, "12s", "gpt-6.2-sol", "Claude Code"),
            ("job_k3x_1-docs", "deepseek-flash", "done", Good, "4m", "deepseek-flash", "Claude Desktop"),
            ("job_k2z_9-scan", "cc-haiku", "queued", Warn, "4s", "haiku", "Claude Code"),
        ];
        let y = self.table(
            X,
            y + 90.0,
            CW,
            &[
                Col::fixed("Job", 144.0),
                Col::fixed("Worker", 141.0),
                Col::fixed("State", 83.0),
                Col::num("Age", 0.7),
                Col::new("Model", 1.8),
                Col::new("Owner", 1.7),
                Col::fixed("Actions", 164.0),
            ],
            rows.into_iter()
                .map(|(id, worker, state, level, age, model, owner)| {
                    let actions = if state == "done" {
                        row_buttons(&["Details"])
                    } else {
                        row_buttons(&["Details", "Cancel job"])
                    };
                    vec![mono(id), txt(worker), status(state, level), txt(age), mono(model), txt(owner), actions]
                })
                .collect(),
            Some(0),
        );
        let y = self.section(X, y + GAP, "Selected job");
        self.pairs(
            X,
            y,
            CW,
            &[
                ("Pool", "OpenCode"),
                ("Service mode", "Separate worker service"),
                ("Progress", "Worker started · running inference"),
            ],
        );
    }

    fn keys(&mut self) {
        let y = self.head("Keys", "The named keys clients send to the gateway", &[]);
        self.buttons(
            X,
            y,
            &[("New key", Primary, true), ("Remove revoked", Secondary, true), ("Refresh", Subtle, true)],
        );
        self.filter(RIGHT - 228.0, y, "");
        let sample = [
            ("4e81aa03", "opencode", "Live", Good, "04 Dec", "2 runs · chat · 9 models"),
            ("c6c731ab", "deepseek-harness", "Live", Good, "01 Dec", "1 run · chat · sonnet"),
            ("d12a6cb1", "classcompass", "Live", Good, "30 Nov", "2 runs · chat, responses"),
            ("7b295c8d", "kweb", "Expired", Warn, "25 Nov", "All routes · all models"),
            ("227a1b9e", "opencode_laptop", "Revoked", Bad, "20 Nov", "1 run · chat · 2 models"),
            ("603ce10f", "craftanything", "Revoked", Bad, "18 Nov", "All routes · all models"),
        ];
        let y = self.table(
            X,
            y + 46.0,
            CW,
            &[
                Col::fixed("ID", 135.0),
                Col::new("Label", 1.05),
                Col::fixed("State", 118.0),
                Col::fixed("Created", 126.0),
                Col::new("Limits", 1.6),
                Col::fixed("Actions", 90.0),
            ],
            sample
                .into_iter()
                .map(|(id, label, state, level, created, limits)| {
                    vec![mono(id), txt(label), status(state, level), txt(created), txt(limits), row_buttons(&["…"])]
                })
                .collect(),
            Some(0),
        );
        let y = self.section(X, y + GAP, "Selected key · opencode");
        let y = self.pairs(
            X,
            y,
            CW,
            &[
                ("Consumers", "OpenCode provider home-gateway, worker gateway-reviewer"),
                ("Expiry", "90 days · 04 Mar 2027"),
                ("Routes", "chat"),
                (
                    "Models",
                    "default, haiku, sonnet, opus, fable, gpt-6.2-sol, gpt-6.1-terra, gpt-6.2-astra, gpt-6-luna",
                ),
            ],
        );
        self.buttons(X, y + 12.0, &[("View usage", Secondary, true), ("Open provider", Subtle, true)]);
    }

    fn models(&mut self) {
        let y = self.head(
            "Models & providers",
            "Gateway catalog and configured OpenCode providers",
            &[("Connect to OpenCode", Primary, true), ("Add provider", Secondary, true)],
        );
        self.text(X, y + 16.0, 93.0, "Default model");
        self.picker(X + 96.0, y, 241.0, "Let OpenCode choose");
        self.filter(RIGHT - 228.0, y, "");
        let top = y + button::HEIGHT + 18.0;
        let y = self.expander(X, top, "Gateway catalog", true);
        self.muted(X + 170.0, top + 11.0, 630.0, "Owner measurements · discovered 14:32");
        let y = self.table(
            X,
            y,
            CW,
            &[
                Col::new("ID", 1.35),
                Col::new("Backend", 1.4),
                Col::num("Measured context", 1.1),
                Col::num("Output", 0.9),
                Col::new("Configured", 0.85),
            ],
            MODELS
                .iter()
                .map(|m| {
                    let configured = if m.configured { status("Yes", Good) } else { txt("No") };
                    vec![mono(m.id), txt(m.backend), txt(m.context), txt(m.output), configured]
                })
                .collect(),
            None,
        );

        let header = y + 18.0;
        self.expander(X, header, "Home gateway", true);
        self.mono(X + 142.0, header + 11.0, 355.0, "home-gateway · http://192.168.1.3:18090/v1");
        self.ui.chip(self.p, X + 485.0, header + 11.0, "Reachable · 14:32", Good);
        self.right_buttons(
            RIGHT,
            header - 4.0,
            &[("Sync models", Secondary, true), ("Add model", Secondary, true), ("…", Secondary, true)],
        );
        self.muted(X + 22.0, header + 32.0, 500.0, "Key opencode");
        self.table(
            X,
            header + 46.0,
            CW,
            &[
                Col::new("Model", 1.4),
                Col::num("Context", 1.0),
                Col::num("Output", 0.7),
                Col::fixed("Enabled", 85.0),
                Col::fixed("Use as default", 106.0),
                Col::fixed("Actions", 221.0),
            ],
            MODELS
                .iter()
                .rev()
                .filter(|m| m.configured)
                .map(|m| {
                    vec![
                        mono(m.id),
                        txt(m.context),
                        txt(m.output),
                        Cell::Switch(true, ENABLED),
                        Cell::Radio(false, ENABLED),
                        row_buttons(&["Edit", "Test", "Create agent"]),
                    ]
                })
                .collect(),
            None,
        );
    }

    fn agents(&mut self) {
        let y = self.head(
            "Agents",
            "Named OpenCode agents and the workers that use them",
            &[("New agent", Primary, true), ("Import from OpenCode", Secondary, true)],
        );
        self.text(X, y + 16.0, 93.0, "Default agent");
        self.picker(X + 96.0, y, 241.0, "OpenCode default (build)");
        self.filter(RIGHT - 228.0, y, "");
        let sample = [
            (AGENT, TARGET, "Subagent", "Blocked", WORKER),
            ("deepseek-flash", "deepseek/deepseek-flash", "Both", "Ask first", "deepseek-flash"),
            ("gpt-6.2-astra", "openai/gpt-6.2-astra", "Both", "Ask first", "—"),
        ];
        let y = self.table(
            X,
            y + 46.0,
            CW,
            &[
                Col::fixed("Agent", 134.0),
                Col::new("Model", 1.0),
                Col::fixed("Mode", 89.0),
                Col::fixed("Edits", 84.0),
                Col::fixed("Offered as", 145.0),
                Col::fixed("Enabled", 74.0),
                Col::fixed("Actions", 99.0),
            ],
            sample
                .into_iter()
                .map(|(name, model, mode, edits, worker)| {
                    vec![
                        mono(name),
                        mono(model),
                        txt(mode),
                        txt(edits),
                        txt(worker),
                        Cell::Switch(true, ENABLED),
                        row_buttons(&["Edit", "…"]),
                    ]
                })
                .collect(),
            Some(0),
        );
        let y = self.section(X, y + GAP, "Selected agent · review-sol");
        let y = self.pairs(
            X,
            y,
            CW,
            &[
                ("Description", "Reviews code and reports findings"),
                ("Visibility", "Visible"),
                ("Effort", "Model default"),
                ("Permissions", "Edits, shell and further delegation blocked"),
                ("Worker", WORKER),
            ],
        );
        self.buttons(
            X,
            y + 12.0,
            &[("Edit", Secondary, true), ("Test subagent", Secondary, true), ("Open worker", Subtle, true)],
        );
    }

    fn configuration(&mut self) {
        let y = self.head("Configuration", "OpenCode settings for this PC", &[]);
        self.segments(X, y, &["Context", "All settings", "Raw JSON"], 0);
        let y = self.section(X, y + 50.0, "Context management");
        self.card(Rect::new(X, y, CW, 120.0));
        self.segments(X + 16.0, y + 14.0, &["Native compaction", "Magic Context"], 0);
        self.text(X + 16.0, y + 65.0, 166.0, "Native compaction");
        self.ui.chip(self.p, X + 186.0, y + 65.0, "Automatic · On", Good);
        self.text(X + 16.0, y + 94.0, 166.0, "Magic Context plugin");
        self.muted(X + 186.0, y + 94.0, 385.0, "Absent from the plugin list");
        self.mono(X + 500.0, y + 28.0, CW - 516.0, OPENCODE_FILE);

        let y = self.section(X, y + 120.0 + GAP, "Worker service");
        self.card(Rect::new(X, y, CW, 112.0));
        self.segments(X + 16.0, y + 14.0, &["Separate worker service", "Personal OpenCode"], 0);
        self.mono(X + 500.0, y + 28.0, CW - 516.0, WORKERS_FILE);
        self.text(X + 16.0, y + 66.0, CW - 32.0, "New worker jobs use the separate OpenCode service and its sign-ins.");
        self.muted(X + 16.0, y + 90.0, CW - 32.0, "Existing sessions keep their original profile.");
        self.buttons(
            X,
            y + 112.0 + GAP,
            &[("Reload OpenCode", Secondary, true), ("Restart OpenCode", Secondary, true)],
        );
    }

    fn workers(&mut self) {
        let y = self.head(
            "Workers",
            "The workers Claude can run from this PC",
            &[("New worker", Primary, true), ("Add starter set", Secondary, true)],
        );
        self.text(X, y + 16.0, 93.0, "Default worker");
        self.picker(X + 96.0, y, 241.0, "First OpenCode worker");
        self.filter(RIGHT - 228.0, y, "");
        let sample = [
            (WORKER, "OpenCode agent", TARGET, "Server Codex"),
            ("cc-reviewer", "Claude Code", "opus", "Local Claude"),
            ("deepseek-flash", "OpenCode agent", "deepseek/deepseek-flash", "DeepSeek key"),
            ("gpt-6.2-astra", "Codex CLI", "gpt-6.2-astra", "Local ChatGPT"),
        ];
        let y = self.table(
            X,
            y + 46.0,
            CW,
            &[
                Col::fixed("Worker", 142.0),
                Col::fixed("Runs", 131.0),
                Col::new("Effective target", 1.0),
                Col::fixed("Account", 127.0),
                Col::fixed("Enabled", 81.0),
                Col::fixed("Actions", 180.0),
            ],
            sample
                .into_iter()
                .map(|(worker, runner, target, account)| {
                    vec![
                        mono(worker),
                        txt(runner),
                        mono(target),
                        txt(account),
                        Cell::Switch(true, ENABLED),
                        row_buttons(&["Edit", "Test worker", "…"]),
                    ]
                })
                .collect(),
            Some(0),
        );
        let top = y + GAP;
        let y = self.section(X, top, "Selected worker · gateway-reviewer");
        self.right_buttons(RIGHT, top - 8.0, &[("Open agent", Subtle, true)]);
        let y = self.pairs(
            X,
            y,
            CW,
            &[
                ("Account source", "Server Codex · home-gateway via key opencode"),
                ("File edits", "Never"),
                ("Description", "Reviews code through the review-sol OpenCode agent"),
                ("Effort", "Agent default"),
            ],
        );
        let top = y + GAP;
        let y = self.expander(X, top, "Worker sign-ins", true);
        self.muted(X + 148.0, top + 11.0, 345.0, "Separate worker service · checked 14:29");
        self.right_buttons(RIGHT, top - 8.0, &[("Check sign-ins", Secondary, true)]);
        self.table(
            X,
            y,
            CW,
            &[
                Col::new("Provider", 1.0),
                Col::fixed("Status", 138.0),
                Col::new("Credential", 1.4),
                Col::fixed("Actions", 211.0),
            ],
            vec![
                vec![
                    mono(PROVIDER),
                    status("Configured", Plain),
                    txt("Managed gateway key · opencode"),
                    row_buttons(&["View key"]),
                ],
                vec![
                    mono("deepseek"),
                    status("Key saved", Good),
                    txt("Worker API key"),
                    row_buttons(&["Enter API key", "Sign out"]),
                ],
            ],
            None,
        );
        let footer_y = H - 58.0;
        self.p.fill(Rect::new(SIDEBAR_W + 1.0, footer_y, W - SIDEBAR_W - 1.0, H - footer_y), self.pal.bar);
        self.p.fill(Rect::new(SIDEBAR_W + 1.0, footer_y, W - SIDEBAR_W - 1.0, self.p.px()), self.pal.line);
        self.text(X, footer_y + 29.0, 278.0, "2 local files changed");
        self.right_buttons(RIGHT, footer_y + 13.0, &[("Discard", Secondary, true), ("Review & save", Primary, true)]);
    }

    fn bridge(&mut self) {
        let y = self.head("Bridge", "Installed · workers · last checked 14:29", &[("Check again", Secondary, true)]);
        let y = self.section(X, y, "Installation");
        let y = self.pairs(
            X,
            y,
            CW,
            &[
                ("Installed version", "4.0.0"),
                ("Latest version", "4.0.0 · up to date"),
                ("Folder", "~/.claude/mcp-servers/workers"),
            ],
        );
        let y = self.section(X, y + GAP, "Registration");
        let y = self.checks(y, &["Claude Code", "Claude Desktop"], "Registered");
        let y = self.section(X, y + GAP, "Dependencies");
        let y = self.checks(y, &["Node.js", "Claude Code CLI", "OpenCode", "Codex CLI"], "Found");
        let y = self.section(X, y + GAP, "Setup");
        self.card(Rect::new(X, y, CW, 96.0));
        self.mono(
            X + 16.0,
            y + 29.0,
            CW - 198.0,
            "https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.ps1",
        );
        self.muted(
            X + 16.0,
            y + 64.0,
            CW - 198.0,
            "Setup opens in a terminal. After it finishes, restart Claude Desktop and start a new Claude Code session.",
        );
        self.right_buttons(RIGHT - 16.0, y + 14.0, &[("Run setup again", Secondary, true)]);
    }

    fn checks(&mut self, y: f32, labels: &[&str], state: &str) -> f32 {
        self.card(Rect::new(X, y, CW, 58.0));
        let width = (CW - 32.0) / labels.len() as f32;
        for (i, label) in labels.iter().enumerate() {
            let x = X + 16.0 + i as f32 * width;
            self.text(x, y + 29.0, 121.0, label);
            self.p.icon(glyph::CHECK, 14.0, x + 131.0, y + 29.0, ui::ink(&self.pal, Good));
            self.p.text(Face::Ui, 12.5, x + 144.0, y + 29.0, state, ui::ink(&self.pal, Good), width - 144.0);
        }
        y + 58.0
    }

    fn settings(&mut self) {
        let y = self.head("Settings", "Operator connection and Cloudflare settings", &[]);
        self.segments(X, y, &["Connection", "Files & recovery"], 0);
        let y = self.section(X, y + 49.0, "Gateway");
        let y = self.settings_fields(
            y,
            &[
                ("Server", SERVER, true, None),
                ("SSH key file", "~/.ssh/id_ed25519", true, Some("Browse")),
                ("Remote command", "model-gateway", true, None),
                ("Inference URL", URL, true, None),
            ],
        );
        let y = self.section(X, y + GAP, "Cloudflare");
        let y = self.settings_fields(
            y,
            &[
                ("Account ID", "71a49142de994ac7b589a12dad825aa0", true, None),
                ("Zone ID", "9d56c014e6054483a617d3a9f6eb490e", true, None),
                ("Public hostname", "gateway.example.org", true, None),
                ("API token", "Saved", false, Some("Replace")),
            ],
        );
        let y = self.section(X, y + GAP, "Tests");
        self.buttons(
            X,
            y,
            &[("Test SSH", Secondary, true), ("Test rules", Secondary, true), ("Test Access", Secondary, true)],
        );
        self.right_buttons(RIGHT, y, &[("Undo edits", Secondary, false), ("Save settings", Primary, false)]);
    }

    fn settings_fields(&mut self, y: f32, rows: &[(&str, &str, bool, Option<&str>)]) -> f32 {
        let h = rows.len() as f32 * 46.0 + 16.0;
        self.card(Rect::new(X, y, CW, h));
        for (i, &(label, value, mono, action)) in rows.iter().enumerate() {
            let fy = y + 15.0 + i as f32 * 46.0;
            self.text(X + 16.0, fy + 16.0, 160.0, label);
            let field = Rect::new(X + 186.0, fy, 456.0, 32.0);
            if label == "API token" {
                self.ui.chip(self.p, field.x, field.cy(), value, Good);
            } else {
                self.field(field, value, "", mono);
            }
            if let Some(action) = action {
                let x = if label == "API token" { field.x + 72.0 } else { field.right() + 8.0 };
                self.ui.button(self.p, x, fy, action, Secondary, ENABLED);
            }
        }
        y + h
    }

    fn dialog(&mut self, title: &str, w: f32, h: f32, actions: &[Button], body: impl FnOnce(&mut Self, Rect)) {
        overlay::draw_backdrop(self.p, &self.pal, W, H);
        let card = overlay::dialog_card(w, h, W, H);
        let footer = overlay::draw_dialog_card(self.p, &self.pal, card);
        let pad = overlay::DIALOG_PAD;
        let x = card.x + pad;
        let y = card.y + pad;
        let inner = card.w - 2.0 * pad;
        self.p.text(Face::Semibold, 17.0, x, y + 10.0, title, self.pal.text, inner);
        let area = Rect::new(x, y + 34.0, inner, footer.y - (y + 34.0));
        let clip = self.p.clip(Rect::new(card.x, area.y - 4.0, card.w, area.h + 4.0));
        body(self, area);
        self.p.restore(clip);
        self.right_buttons(footer.right() - pad, footer.cy() - button::HEIGHT / 2.0, actions);
    }

    fn steps(&mut self, x: f32, y: f32, current: usize) -> f32 {
        let mut left = x;
        for (i, label) in ["Target", "Models", "Access", "Review"].into_iter().enumerate() {
            if i > 0 {
                self.p.icon(glyph::RIGHT, 14.0, left + 9.0, y + 14.0, self.pal.muted);
                left += 22.0;
            }
            let w = self.p.measure(Face::Semibold, 12.5, label).ceil() + 26.0;
            let r = Rect::new(left, y, w, 28.0);
            let color = if i == current {
                self.p.rbox(r, 6.0, self.pal.accent);
                self.pal.on_accent
            } else {
                self.pal.muted
            };
            self.p.text_center(Face::Semibold, 12.5, r, label, color);
            left = r.right();
        }
        y + 42.0
    }

    fn connect_models(&mut self) {
        self.dialog(
            "Connect to OpenCode",
            716.0,
            646.0,
            &[("Back", Secondary, true), ("Cancel", Secondary, true), ("Next", Primary, true)],
            |s, r| {
                let y = s.steps(r.x, r.y, 1);
                s.text(r.x, y + 15.0, 380.0, "Choose models to add or update in Home gateway.");
                s.right_buttons(r.right(), y, &[("Select all verified", Secondary, true), ("Clear", Subtle, true)]);
                let rows = MODELS
                    .iter()
                    .map(|m| {
                        let source =
                            if m.output == "Unset" { "Owner · ChatGPT login" } else { "Owner · Claude login" };
                        vec![Cell::Check(true, ENABLED), mono(m.id), txt(m.context), txt(m.output), txt(source)]
                    })
                    .collect();
                let y = s.table(
                    r.x,
                    y + 44.0,
                    r.w,
                    &[
                        Col::fixed("", 34.0),
                        Col::new("Model", 1.2),
                        Col::num("Context", 0.9),
                        Col::num("Output", 0.73),
                        Col::new("Source", 1.48),
                    ],
                    rows,
                    None,
                );
                s.muted(r.x, y + 18.0, r.w, "9 selected · context and output are token counts");
            },
        );
    }

    fn connect_review(&mut self) {
        self.dialog(
            "Connect to OpenCode",
            752.0,
            618.0,
            &[("Back", Secondary, true), ("Cancel", Secondary, true), ("Create key and connect", Primary, true)],
            |s, r| {
                let y = s.steps(r.x, r.y, 3);
                s.text(r.x, y + 11.0, r.w, "Update Home gateway and offer review-sol to Claude Workers.");
                let y = s.section(r.x, y + 32.0, "Files to write");
                let y = s.pairs(
                    r.x,
                    y,
                    r.w,
                    &[
                        ("OpenCode config", OPENCODE_FILE),
                        ("Workers list", WORKERS_FILE),
                        ("Gateway key record", "/home/operator/.config/model-gateway/keys.json"),
                    ],
                );
                let y = s.section(r.x, y + 15.0, "Key to create");
                s.card(Rect::new(r.x, y, r.w, 79.0));
                s.text(r.x + 16.0, y + 21.0, r.w - 32.0, "opencode · 2 runs · chat · 9 models · 90 days");
                s.muted(r.x + 16.0, y + 51.0, 145.0, "Credential destination");
                s.mono(
                    r.x + 164.0,
                    y + 51.0,
                    r.w - 180.0,
                    r"C:\Users\kaank\AppData\Local\ModelGateway\credentials\4e81aa03.key",
                );
                let y = s.section(r.x, y + 94.0, "Consumers");
                let y = s.pairs(
                    r.x,
                    y,
                    r.w,
                    &[("OpenCode provider", PROVIDER), ("Worker", "gateway-reviewer · separate worker service")],
                );
                s.muted(r.x, y + 16.0, r.w, "Inference endpoint");
                s.mono(r.x + 113.0, y + 16.0, r.w - 113.0, URL);
            },
        );
    }

    fn route_result(&mut self) {
        self.dialog(
            "Test route",
            752.0,
            640.0,
            &[("View job", Secondary, true), ("View run", Secondary, true), ("Close", Primary, true)],
            |s, r| {
                let result = "Passed · 2.3s";
                let width = ui::chip_width(s.p, result);
                s.ui.chip(s.p, r.right() - width, r.y + 14.0, result, Good);
                s.text(r.x, r.y + 14.0, 65.0, "Path");
                s.segments(r.x + 75.0, r.y, &["Gateway API", "OpenCode subagent", "Claude worker"], 2);
                s.text(r.x, r.y + 56.0, 65.0, "Target");
                s.picker(r.x + 75.0, r.y + 40.0, 258.0, WORKER);
                s.muted(r.x + 352.0, r.y + 56.0, 280.0, "Account · Server Codex");
                let y = s.pairs(
                    r.x,
                    r.y + 84.0,
                    r.w,
                    &[
                        ("Expected model", TARGET),
                        ("Prompt", "Reply with exactly OK."),
                        ("Test directory", "~/.config/claude-workers/tests/empty"),
                        ("Timeout", "60 s"),
                    ],
                );
                let y = s.section(r.x, y + 16.0, "Observed stages");
                let stages = [
                    ("Bridge list", "14:32:12.042", "42 ms"),
                    ("Worker started", "14:32:12.186", "186 ms"),
                    ("OpenCode resolved home-gateway/gpt-6.2-sol", "14:32:12.419", "419 ms"),
                    ("Gateway run 8a21ce04", "14:32:12.581", "581 ms"),
                    ("Reply \"OK\"", "14:32:14.304", "2.3 s"),
                ];
                s.table(
                    r.x,
                    y,
                    r.w,
                    &[
                        Col::new("Stage", 1.0),
                        Col::fixed("Observed", 118.0),
                        Col::num("Elapsed", 0.33),
                        Col::fixed("Result", 94.0),
                    ],
                    stages
                        .into_iter()
                        .map(|(stage, time, elapsed)| {
                            vec![txt(stage), mono(time), txt(elapsed), status("✓ Passed", Good)]
                        })
                        .collect(),
                    None,
                );
            },
        );
    }
}

struct Model {
    id: &'static str,
    backend: &'static str,
    context: &'static str,
    output: &'static str,
    configured: bool,
}

const fn claude(id: &'static str, configured: bool) -> Model {
    Model { id, backend: "Claude Code", context: "1,000,000", output: "128,000", configured }
}

const fn codex(id: &'static str, context: &'static str, configured: bool) -> Model {
    Model { id, backend: "Codex · ChatGPT login", context, output: "Unset", configured }
}

const MODELS: &[Model] = &[
    Model { backend: "Claude · Sonnet 5.5", ..claude("default", false) },
    claude("haiku", false),
    claude("sonnet", true),
    claude("opus", true),
    claude("fable", false),
    codex("gpt-6.2-sol", "500,000", true),
    codex("gpt-6.1-terra", "500,000", false),
    codex("gpt-6.2-astra", "272,000", false),
    codex("gpt-6-luna", "272,000", false),
];

fn txt(text: &str) -> Cell {
    Cell::Text(text.into())
}

fn mono(text: &str) -> Cell {
    Cell::Mono(text.into())
}

fn status(text: &str, level: Level) -> Cell {
    Cell::Chips(vec![(text.into(), level)])
}

fn row_buttons(labels: &[&str]) -> Cell {
    Cell::Buttons(labels.iter().map(|&label| (label.into(), Secondary, ENABLED)).collect())
}

#[derive(Clone, Copy)]
enum Screen {
    Overview,
    Activity,
    Keys,
    Models,
    Agents,
    Configuration,
    Workers,
    Bridge,
    ConnectModels,
    ConnectReview,
    RouteResult,
    Settings,
}

impl Screen {
    fn paint(self, s: &mut Scene<'_, '_>) {
        s.frame(match self {
            Self::Overview | Self::RouteResult => "Overview",
            Self::Activity => "Activity",
            Self::Keys => "Keys",
            Self::Models | Self::ConnectModels | Self::ConnectReview => "Models & providers",
            Self::Agents => "Agents",
            Self::Configuration => "Configuration",
            Self::Workers => "Workers",
            Self::Bridge => "Bridge",
            Self::Settings => "Settings",
        });
        match self {
            Self::Overview | Self::RouteResult => s.overview(),
            Self::Activity => s.activity(),
            Self::Keys => s.keys(),
            Self::Models | Self::ConnectModels | Self::ConnectReview => s.models(),
            Self::Agents => s.agents(),
            Self::Configuration => s.configuration(),
            Self::Workers => s.workers(),
            Self::Bridge => s.bridge(),
            Self::Settings => s.settings(),
        }
        match self {
            Self::ConnectModels => s.connect_models(),
            Self::ConnectReview => s.connect_review(),
            Self::RouteResult => s.route_result(),
            _ => {}
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let out = match (args.next(), args.next()) {
        (Some(path), None) => PathBuf::from(path),
        _ => return Err("Usage: cargo run --locked --example mockups -- <output directory>".into()),
    };
    std::fs::create_dir_all(&out)?;
    let mut gfx = Gfx::new();
    for (name, screen, pal) in [
        ("01-overview", Screen::Overview, LIGHT),
        ("01-overview-dark", Screen::Overview, DARK),
        ("02-activity-worker-jobs", Screen::Activity, LIGHT),
        ("03-keys", Screen::Keys, LIGHT),
        ("04-models-providers", Screen::Models, LIGHT),
        ("05-agents", Screen::Agents, LIGHT),
        ("06-configuration-context", Screen::Configuration, LIGHT),
        ("07-workers", Screen::Workers, LIGHT),
        ("08-bridge", Screen::Bridge, LIGHT),
        ("09-connect-models-step", Screen::ConnectModels, LIGHT),
        ("10-connect-review-step", Screen::ConnectReview, LIGHT),
        ("11-test-route-result", Screen::RouteResult, LIGHT),
        ("12-settings", Screen::Settings, LIGHT),
    ] {
        let mut bitmap = Bitmap::new(W as u32, H as u32);
        {
            let mut painter = Painter::new(&mut bitmap, &mut gfx, 1.0);
            screen.paint(&mut Scene { p: &mut painter, ui: Ui::new(pal, None, None, Rect::default()), pal });
        }
        let path = out.join(format!("{name}.png"));
        bitmap.write_png(&path)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
