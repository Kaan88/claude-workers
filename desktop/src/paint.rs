//! The window's frame: the title row with the state of the gateway and the caption buttons, the
//! sidebar of pages, the page in its scrolled view with a scrollbar, a dialog over it all, and
//! the toasts. The pages themselves are in `pages`; this draws around them.
//!
//! Drawing needs no window: [`App::paint`] takes a painter and the size, so the screenshots paint
//! the same frames into a bitmap.

use mdshared_ui::chrome::{self, WinButton};
use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::controls::field::{self, Look as FieldLook};
use mdshared_ui::gfx::{mix, Face, Painter, Rect};
use mdshared_ui::notice::{self, UpdateBarState};
use mdshared_ui::overlay::{self, Toast as RichToast};
use mdshared_ui::{glyph, scroll};

use crate::app::{Act, App, Dialog, FieldId, Page, ROUTES};
use crate::ui::{self, ink, Level, Ui};
use crate::update;

pub const TITLE_H: f32 = chrome::TITLE_H;
pub const SIDEBAR_W: f32 = 212.0;
pub const PAD: f32 = 32.0;
pub const MAX_W: f32 = 1120.0;
pub const NAV_H: f32 = 35.0;

/// The app's mark: an arch over a road, our own drawing on the toolkit's 16 grid.
pub const MARK: &str = "M4 13.5V8.5a4 4 0 0 1 8 0v5M2 13.5h12M8 13.5v-2.5";
const RAIL_TOP_PAD: f32 = 8.0;
const RAIL_GROUP_H: f32 = 25.0;
const RAIL_CONTENT_H: f32 = RAIL_TOP_PAD + Page::GROUPS.len() as f32 * RAIL_GROUP_H + Page::ALL.len() as f32 * NAV_H;

pub fn page_icon(page: Page) -> &'static str {
    match page {
        Page::Home => MARK,
        Page::Overview => glyph::TREEMAP,
        Page::Activity => glyph::CLOCK,
        Page::Log => glyph::DOC,
        Page::Keys => glyph::KEY,
        Page::Usage => glyph::TABLE,
        Page::Diagnostics => "M1 8H4L6 2L10 14L12 8H15",
        Page::Limits => glyph::SLIDERS,
        Page::Access => glyph::SHIELD,
        Page::Models => glyph::SYSTEM,
        Page::Agents => glyph::SPARK,
        Page::Configuration => glyph::CODE,
        Page::Workers => glyph::BOX,
        Page::Bridge => glyph::LINK,
        Page::Setup => glyph::DOWNLOAD,
        Page::Settings => glyph::GEAR,
    }
}

/// Draws the common title bar over the window background, with room left for dragging.
pub fn title_bar(ui: &mut Ui, p: &mut Painter, w: f32, maximized: bool, chips: &[(impl AsRef<str>, Level)]) {
    let pal = ui.pal;
    let mark = Rect::new(14.0, 10.0, 20.0, 20.0);
    p.rbox(mark, 5.0, pal.accent);
    p.icon(MARK, 14.0, mark.cx(), mark.cy(), pal.on_accent);
    p.text(Face::Semibold, 13.0, 44.0, TITLE_H / 2.0, "Claude Workers", pal.text, 150.0);
    let room = chrome::win_button_rect(w, 2).x - chrome::DRAG_MIN;
    let mut x = 162.0;
    for (text, level) in chips {
        let text = text.as_ref();
        if x + ui::chip_width(p, text) > room {
            break;
        }
        x += ui::chip(p, &pal, x, TITLE_H / 2.0, text, *level) + 6.0;
    }
    for (n, b) in [WinButton::Close, WinButton::Max, WinButton::Min].into_iter().enumerate() {
        let r = chrome::win_button_rect(w, n);
        let act = Act::Caption(b);
        let hovered = ui.hover.as_ref() == Some(&act);
        chrome::draw_win_button(p, &pal, b, r, maximized, hovered, hovered && ui.pressed.as_ref() == Some(&act));
        ui.hit(r, act);
    }
}

/// Draws one rail item, optionally recording its pointer target.
pub fn nav_row(ui: &mut Ui, p: &mut Painter, y: f32, label: &str, icon: &str, chosen: bool, act: Option<Act>) {
    let pal = ui.pal;
    let r = Rect::new(8.0, y, SIDEBAR_W - 16.0, NAV_H - 2.0);
    let hovered = act.is_some() && ui.hover == act;
    if chosen {
        p.rbox(r, 6.0, if hovered { mix(pal.on, pal.text, 0.04) } else { pal.on });
        p.rbox(Rect::new(r.x, r.cy() - 8.0, 3.0, 16.0), 1.5, pal.accent);
    } else if hovered {
        p.rbox(r, 6.0, if ui.pressed == act { pal.press } else { pal.hover });
    }
    p.icon(icon, 16.0, r.x + 22.0, r.cy(), if chosen { pal.accent } else { pal.muted });
    let face = if chosen { Face::Semibold } else { Face::Ui };
    p.text(face, 13.5, r.x + 42.0, r.cy(), label, pal.text, r.w - 50.0);
    if let Some(act) = act {
        ui.hit(r, act);
    }
}

fn rail_rows() -> impl Iterator<Item = (f32, &'static str, Option<Page>)> {
    Page::GROUPS
        .iter()
        .flat_map(|&(group, pages)| {
            std::iter::once((group, None)).chain(pages.iter().map(|&page| (page.label(), Some(page))))
        })
        .scan(RAIL_TOP_PAD, |y, (label, page)| {
            let row = (*y, label, page);
            *y += if page.is_some() { NAV_H } else { RAIL_GROUP_H };
            Some(row)
        })
}

pub fn grouped_rail(ui: &mut Ui, p: &mut Painter, view: Rect, offset: f32, selected: Page) {
    let previous = std::mem::replace(&mut ui.clip, view);
    let clip = p.clip(view);
    for (top, label, page) in rail_rows() {
        let y = view.y + top - offset;
        if let Some(page) = page {
            nav_row(ui, p, y, label, page_icon(page), selected == page, Some(Act::Nav(page)));
        } else {
            p.text(Face::Semibold, 12.0, 22.0, y + 14.0, label, ui.pal.muted, SIDEBAR_W - 44.0);
        }
    }
    p.restore(clip);
    ui.clip = previous;
}

pub fn rail_find(ui: &mut Ui, p: &mut Painter, y: f32) {
    nav_row(ui, p, y, "Find…", glyph::SEARCH, false, Some(Act::Find));
    p.text(Face::Ui, 12.0, 148.0, y + 18.0, "Ctrl+K", ui.pal.muted, 54.0);
}

pub fn rail_status(ui: &Ui, p: &mut Painter, foot: f32, word: &str, level: Level, target: &str) {
    let pal = ui.pal;
    p.fill(Rect::new(16.0, foot - 10.0, SIDEBAR_W - 32.0, p.px()), pal.line);
    let dot = Rect::new(18.0, foot + 6.0, 8.0, 8.0);
    p.rbox(dot, 4.0, ink(&pal, level));
    p.text(Face::Semibold, 12.0, 34.0, foot + 10.0, word, pal.text, SIDEBAR_W - 50.0);
    p.text(Face::Ui, 12.0, 18.0, foot + 30.0, target, pal.muted, SIDEBAR_W - 34.0);
}

/// The page surface, rounded where it meets the title row and the rail.
pub fn page_surface(ui: &Ui, p: &mut Painter, view: Rect) {
    p.frame(Rect::new(view.x, view.y, view.w + 16.0, view.h + 16.0), 8.0, ui.pal.page, ui.pal.line);
}

impl App {
    /// Paints the whole window, `w` by `h` logical px, and records where every control is.
    pub fn paint(&mut self, p: &mut Painter, w: f32, h: f32, focused: bool, maximized: bool) {
        let pal = self.pal;
        let whole = Rect::new(0.0, 0.0, w, h);
        p.fill(whole, pal.title);
        let mut ui = Ui::new(pal, self.hover.clone(), self.pressed.clone(), whole);
        self.field_rects.clear();
        self.studio.area_rects.clear();
        ui.hit(Rect::new(0.0, 0.0, w, TITLE_H), Act::Title);
        title_bar(&mut ui, p, w, maximized, &self.title_chips());
        self.paint_sidebar(&mut ui, p, h);

        let bar_h = if self.show_local_bar() { 58.0 } else { 0.0 };
        let top = TITLE_H + self.paint_update_bar(&mut ui, p, w);
        let view = Rect::new(SIDEBAR_W, top, (w - SIDEBAR_W).max(0.0), (h - top - bar_h).max(0.0));
        self.view = view;
        page_surface(&ui, p, view);
        if self.page == Page::Settings {
            self.paint_settings(&mut ui, p, view, focused);
        } else {
            self.paint_scrolled(&mut ui, p, view, focused);
        }
        if bar_h > 0.0 {
            ui.clip = whole;
            self.paint_local_bar(&mut ui, p, Rect::new(view.x, view.bottom(), view.w, bar_h));
        }

        if self.dialog.is_none() && self.find.is_none() {
            if let Some(act @ Act::SetupUnavailable(_)) = self.hover.as_ref() {
                if let Some((rect, _)) = ui.hits.iter().find(|(_, hit)| hit == act) {
                    overlay::Bubble::tip(p, crate::setup::SSH_RUN_HINT, *rect, w, h).draw(p, &pal);
                }
            }
        }
        self.paint_toasts(&mut ui, p, w, h);
        if self.dialog.is_some() {
            // Only the dialog (and the caption buttons) answer while it is open.
            ui.hits.retain(|(_, a)| matches!(a, Act::Caption(_)));
            overlay::draw_backdrop(p, &pal, w, h);
            ui.clip = whole;
            self.field_rects.clear();
            self.studio.area_rects.clear();
            if matches!(self.dialog, Some(Dialog::Local)) {
                self.paint_studio_dialog(&mut ui, p, w, h, focused);
            } else {
                self.paint_dialog(&mut ui, p, w, h, focused);
            }
        }
        if focused {
            if let Some(keyboard) = self.studio.keyboard.as_ref().filter(|a| matches!(a, Act::Studio(_))) {
                if let Some((r, _)) = ui.hits.iter().rev().find(|(_, a)| a == keyboard) {
                    let pixel = p.px();
                    for edge in [
                        Rect::new(r.x, r.y, r.w, pixel),
                        Rect::new(r.x, r.bottom() - pixel, r.w, pixel),
                        Rect::new(r.x, r.y, pixel, r.h),
                        Rect::new(r.right() - pixel, r.y, pixel, r.h),
                    ] {
                        p.fill(edge, pal.accent);
                    }
                }
            }
        }
        if let Some(find) = &mut self.find {
            overlay::draw_backdrop(p, &pal, w, h);
            find.draw(p, &pal, whole, TITLE_H, focused);
            ui.hits.clear();
        }
        self.hits = ui.hits;
    }

    /// The bar that offers a newer version, under the title row; the height it takes.
    fn paint_update_bar(&self, ui: &mut Ui, p: &mut Painter, w: f32) -> f32 {
        let Some(stage) = self.update.updates.bar() else { return 0.0 };
        let hovered = |act: Act| ui.hover.as_ref() == Some(&act);
        let state = UpdateBarState {
            go_hovered: hovered(Act::UpdateGo),
            go_pressed: ui.pressed == Some(Act::UpdateGo),
            close_hovered: hovered(Act::UpdateDismiss),
            ..UpdateBarState::default()
        };
        let bar = Rect::new(SIDEBAR_W, TITLE_H, (w - SIDEBAR_W).max(0.0), update::BAR_H);
        let hits = notice::draw_update_bar(p, &ui.pal, bar, &update::APP, stage, state);
        for (rect, act) in [(hits.go, Act::UpdateGo), (hits.close, Act::UpdateDismiss)] {
            if let Some(rect) = rect {
                ui.hit(rect, act);
            }
        }
        update::BAR_H
    }

    fn paint_scrolled(&mut self, ui: &mut Ui, p: &mut Painter, view: Rect, focused: bool) {
        let pal = self.pal;
        let i = self.page.index();
        let x = view.x + PAD;
        let cw = (view.w - 2.0 * PAD).clamp(200.0, MAX_W);
        let hits_before = ui.hits.len();
        let rects_before = self.field_rects.clone();
        for pass in 0..2 {
            let max = (self.content_h - view.h).max(0.0);
            if self.page == Page::Log && self.log_to_end {
                self.scroll[i] = max;
            }
            self.scroll[i] = self.scroll[i].clamp(0.0, max);
            let used = self.scroll[i];
            let clip = p.clip(view);
            ui.clip = view;
            p.fill(Rect::new(view.x + 1.0, view.y + 1.0, view.w, view.h), pal.page);
            let top = view.y + 22.0 - used;
            let end = self.paint_page(ui, p, x, top, cw, focused);
            p.restore(clip);
            self.content_h = end - top + 36.0;
            let max = (self.content_h - view.h).max(0.0);
            let settled = self.scroll[i].clamp(0.0, max);
            let follow = self.page == Page::Log && self.log_to_end && (settled - max).abs() > 0.5;
            if pass == 0 && ((settled - used).abs() > 0.5 || follow) {
                // The content's height changed under the scroll: draw once more where it is now.
                ui.hits.truncate(hits_before);
                self.field_rects = rects_before.clone();
                self.scroll[i] = if follow { max } else { settled };
                continue;
            }
            break;
        }
        if self.page == Page::Log {
            self.log_to_end = false;
        }
        ui.clip = Rect::new(0.0, 0.0, view.right(), view.bottom());
        if let Some((track, thumb)) = scroll::scrollbar(view, self.content_h, view.h, self.scroll[i]) {
            let active = self.scroll_drag.is_some() || self.hover == Some(Act::Scrollbar);
            scroll::draw_scrollbar(p, &pal, track, thumb, active);
            ui.hit(track, Act::Scrollbar);
        }
    }

    /// The thumb's place for a drag of the scrollbar to `y`.
    pub fn drag_scroll(&mut self, start_y: f32, start_scroll: f32, y: f32) {
        let i = self.page.index();
        if let Some((track, thumb)) = scroll::scrollbar(self.view, self.content_h, self.view.h, start_scroll) {
            let to = scroll::offset_for_thumb(track, thumb.h, thumb.y + (y - start_y), self.content_h, self.view.h);
            self.scroll[i] = to;
        }
    }

    /// Scrolls the page by a wheel's turn.
    pub fn wheel(&mut self, dy: f32) {
        let i = self.page.index();
        let max = (self.content_h - self.view.h).max(0.0);
        self.scroll[i] = (self.scroll[i] - dy).clamp(0.0, max);
        if self.page == Page::Log && dy > 0.0 {
            // Scrolling up stops following; the check box says so.
            self.follow = false;
        }
    }

    /// The title row's chips: the link's state, then what the gateway reports.
    pub fn title_chips(&self) -> Vec<(String, Level)> {
        if !matches!(
            self.page,
            Page::Overview | Page::Access | Page::Keys | Page::Usage | Page::Diagnostics | Page::Limits | Page::Log
        ) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(g) = self.running() {
            if g.public.configured {
                out.push((
                    format!("public {}", if g.public.on { "ON" } else { "OFF" }),
                    if g.public.on { Level::Good } else { Level::Warn },
                ));
            }
            out.push((
                format!("runs {} of {}", g.slots.in_use, g.slots.max),
                if g.slots.free == 0 { Level::Warn } else { Level::Plain },
            ));
            if g.waiting_for_tools > 0 {
                out.push((format!("{} waiting for tools", g.waiting_for_tools), Level::Plain));
            }
            if g.locked_addresses > 0 {
                out.push((format!("{} locked out", g.locked_addresses), Level::Bad));
            }
            if g.version_note.is_some() {
                out.push(("another version".into(), Level::Warn));
            }
            // Last: where there is no room for every chip, the warnings stay.
            if g.idle > 0 {
                out.push((format!("{} idle", g.idle), Level::Plain));
            }
        }
        out
    }

    fn paint_sidebar(&mut self, ui: &mut Ui, p: &mut Painter, h: f32) {
        let find_y = h - 107.0;
        let view = Rect::new(0.0, TITLE_H, SIDEBAR_W, (find_y - TITLE_H).max(0.0));
        let resized = self.rail_view.h != view.h;
        self.rail_view = view;
        if std::mem::take(&mut self.reveal_rail_page) || resized {
            if let Some((top, _, _)) = rail_rows().find(|&(_, _, page)| page == Some(self.page)) {
                self.rail_scroll = self.rail_scroll.min(top).max(top + NAV_H - view.h);
            }
        }
        self.wheel_rail(0.0);
        grouped_rail(ui, p, view, self.rail_scroll, self.page);
        if let Some((track, thumb)) = scroll::scrollbar(view, RAIL_CONTENT_H, view.h, self.rail_scroll) {
            let active = self.hover == Some(Act::RailScrollbar) || self.pressed == Some(Act::RailScrollbar);
            scroll::draw_scrollbar(p, &ui.pal, track, thumb, active);
            ui.hit(track, Act::RailScrollbar);
        }
        rail_find(ui, p, find_y);
        let (word, level) = self.conn_words();
        rail_status(ui, p, h - 58.0, &format!("Gateway: {word}"), level, &self.target_words());
        ui.hit(Rect::new(0.0, h - 65.0, SIDEBAR_W, 65.0), Act::Nav(Page::Overview));
    }

    pub fn wheel_rail(&mut self, dy: f32) {
        self.rail_scroll = (self.rail_scroll - dy).clamp(0.0, (RAIL_CONTENT_H - self.rail_view.h).max(0.0));
    }

    pub fn drag_rail(&mut self, start_y: f32, start_scroll: f32, y: f32) {
        let view = self.rail_view;
        if let Some((track, thumb)) = scroll::scrollbar(view, RAIL_CONTENT_H, view.h, start_scroll) {
            self.rail_scroll = scroll::offset_for_thumb(track, thumb.h, thumb.y + y - start_y, RAIL_CONTENT_H, view.h);
        }
    }

    /// A text field of a page or a dialog in `r`, recorded for the pointer.
    pub fn paint_field(&mut self, ui: &mut Ui, p: &mut Painter, id: FieldId, r: Rect, focused: bool) {
        let pal = self.pal;
        let has = self.focus == Some(id);
        if let Some(f) = self.fields.get_mut(&id) {
            let look = FieldLook { focused: has && focused, ..FieldLook::default() };
            field::draw(p, &pal, r, &mut f.field, look, has && focused);
        }
        self.field_rects.insert(id, r);
        ui.hit(r, Act::Field(id));
    }

    fn paint_toasts(&mut self, ui: &mut Ui, p: &mut Painter, w: f32, h: f32) {
        let pal = self.pal;
        let mut bottom = h - 20.0;
        let cx = SIDEBAR_W + (w - SIDEBAR_W) / 2.0;
        for i in (0..self.toasts.len()).rev() {
            let t = &self.toasts[i];
            let glyph = match t.level {
                Level::Bad | Level::Warn => glyph::WARN,
                Level::Good => glyph::CHECK,
                Level::Plain => glyph::INFO,
            };
            let rich = RichToast::new(t.text.clone()).glyph(glyph).closable(true);
            let placed = rich.place(p, cx, bottom, (w - SIDEBAR_W - 64.0).min(720.0));
            placed.draw(p, &pal, None);
            if let Some(g) = placed.glyph_rect() {
                // The mark takes the level's colour, so an error reads as one at a glance.
                p.fill_a(g, pal.popup, 1.0);
                p.icon(glyph, 16.0, g.cx(), g.cy(), ink(&pal, t.level));
            }
            let b = placed.bounds();
            ui.hit(b, Act::Toast(i));
            bottom = b.y - 8.0;
        }
    }

    fn key_field(&mut self, ui: &mut Ui, p: &mut Painter, id: FieldId, r: Rect, focused: bool) {
        if id == FieldId::KeyModels {
            let width = 100.0;
            ui.button_in(
                p,
                Rect::new(r.right() - width, r.y, width, r.h),
                "Choose...",
                Kind::Secondary,
                Some(Act::ChooseModels),
            );
            self.paint_field(ui, p, id, Rect::new(r.x, r.y, r.w - width - 8.0, r.h), focused);
        } else {
            self.paint_field(ui, p, id, r, focused);
        }
    }

    fn paint_dialog(&mut self, ui: &mut Ui, p: &mut Painter, w: f32, h: f32, focused: bool) {
        let pal = self.pal;
        let Some(dialog) = self.dialog.clone() else { return };
        let width: f32 = match dialog {
            Dialog::NewKey { picker: Some(_), .. } => 800.0,
            Dialog::SetupConfirm(_) | Dialog::Secret { .. } => 720.0,
            _ => 520.0,
        };
        let (command_body, unit_summary) = match &dialog {
            Dialog::SetupConfirm(request) => match &request.review {
                Some(review) if !review.diff().is_empty() => {
                    (format!("{}\n\nCommand\n{}", review.diff(), request.command), review.summary())
                }
                Some(review) => (request.command.clone(), review.summary()),
                None => (request.command.clone(), ""),
            },
            _ => (String::new(), ""),
        };
        let cw = width.min(w - 48.0);
        let inner = cw - 2.0 * overlay::DIALOG_PAD;
        let summary_h =
            if unit_summary.is_empty() { 0.0 } else { p.paragraph_height(Face::Ui, 13.5, inner, unit_summary) + 12.0 };
        // The body's height first, so the card is as tall as what it holds.
        let (title, body_h, yes, yes_kind, yes_on): (String, f32, String, Kind, bool) = match &dialog {
            Dialog::Local => unreachable!("local dialogs have their own painter"),
            Dialog::Confirm { job, title, text, warnings, yes, .. } => {
                let mut bh = p.paragraph_height(Face::Ui, 13.5, inner, text);
                for warning in warnings {
                    bh += 12.0 + p.paragraph_height(Face::Ui, 13.0, inner - 24.0, warning) + 16.0;
                }
                if matches!(job, crate::work::Job::RotateKey { days: None, .. }) {
                    bh += 16.0 + 20.0 + 34.0 + 22.0;
                }
                (title.clone(), bh, yes.clone(), Kind::Destructive, true)
            }
            Dialog::SetupConfirm(request) => {
                let code_h = p.paragraph_height_wrapped(
                    Face::Mono,
                    12.5,
                    inner - 24.0,
                    &command_body,
                    mdshared_ui::gfx::Wrap::Anywhere,
                );
                let height = summary_h + (code_h + 20.0).min((h - 190.0 - summary_h).max(40.0));
                let yes = if request.id.interactive() { "Open in terminal" } else { "Run command" };
                (format!("Run on {}?", request.remote.host), height, yes.into(), Kind::Destructive, true)
            }
            Dialog::NewKey { picker: Some(picker), .. } => (
                "Choose models for this key".into(),
                356.0,
                "Apply selection".into(),
                Kind::Primary,
                picker.value().is_some(),
            ),
            Dialog::NewKey { edit, error, busy, .. } => {
                let mut bh = 4.0 * 62.0 + 26.0 + 30.0 + 8.0;
                if edit.is_some() {
                    // The line under the title, two fields and the expiry instead of four fields.
                    bh = p.paragraph_height(Face::Ui, 12.5, inner, EDIT_TEXT) + 10.0 + 3.0 * 62.0 + 26.0 + 30.0 + 8.0;
                }
                bh += 36.0;
                if let Some(e) = error {
                    bh += 10.0 + p.paragraph_height(Face::Ui, 13.0, inner, e);
                }
                let (title, yes) = match (edit, busy) {
                    (None, false) => ("New key".to_string(), "Make the key"),
                    (None, true) => ("New key".to_string(), "Making it ..."),
                    (Some((_, label)), false) => (format!("Edit the key {label}"), "Save the limits"),
                    (Some((_, label)), true) => (format!("Edit the key {label}"), "Asking ..."),
                };
                (title, bh, yes.into(), Kind::Primary, !busy)
            }
            Dialog::Secret { made, .. } => {
                let bh = p.paragraph_height(Face::Ui, 13.5, inner, SECRET_TEXT)
                    + 20.0
                    + 76.0
                    + 30.0
                    + p.paragraph_height(Face::Ui, 12.5, inner, &made.note);
                (format!("New key for {}", made.label), bh, "Close".into(), Kind::Secondary, true)
            }
        };
        let ch = overlay::DIALOG_PAD + 34.0 + body_h + 12.0 + overlay::DIALOG_FOOTER;
        let card = overlay::dialog_card(cw, ch, w, h);
        let footer = overlay::draw_dialog_card(p, &pal, card);
        let x = card.x + overlay::DIALOG_PAD;
        let mut y = card.y + overlay::DIALOG_PAD;
        p.text(Face::Semibold, 17.0, x, y + 10.0, &title, pal.text, inner);
        y += 34.0;
        let body_clip = p.clip(Rect::new(card.x, y - 4.0, card.w, (footer.y - y + 4.0).max(0.0)));
        match &dialog {
            Dialog::Local => unreachable!("local dialogs have their own painter"),
            Dialog::Confirm { job, text, warnings, .. } => {
                y += ui::para(p, x, y, inner, text, 13.5, pal.text);
                for warning in warnings {
                    y += 12.0;
                    let wh = p.paragraph_height(Face::Ui, 13.0, inner - 24.0, warning) + 16.0;
                    p.rbox(Rect::new(x, y, inner, wh), 6.0, ui::tint(&pal, Level::Warn));
                    p.paragraph(Face::Ui, 13.0, x + 12.0, y + 8.0, inner - 24.0, warning, ink(&pal, Level::Warn));
                    y += wh;
                }
                if matches!(job, crate::work::Job::RotateKey { days: None, .. }) {
                    y += 16.0;
                    p.text(
                        Face::Semibold,
                        12.5,
                        x,
                        y + 8.0,
                        "New expiry in days (empty: keep the one it has)",
                        pal.text,
                        inner,
                    );
                    y += 20.0;
                    self.paint_field(ui, p, FieldId::RotateDays, Rect::new(x, y, 220.0, 32.0), focused);
                }
            }
            Dialog::SetupConfirm(_) => {
                if summary_h > 0.0 {
                    ui::para(p, x, y, inner, unit_summary, 13.5, pal.text);
                    y += summary_h;
                }
                let viewport = Rect::new(x, y, inner, body_h - summary_h);
                p.frame(viewport, 6.0, pal.field, pal.line);
                let text_w = inner - 24.0;
                let full = p.paragraph_height_wrapped(
                    Face::Mono,
                    12.5,
                    text_w,
                    &command_body,
                    mdshared_ui::gfx::Wrap::Anywhere,
                );
                let view = Rect::new(x + 10.0, y + 10.0, inner - 14.0, viewport.h - 20.0);
                self.setup.confirm_view = view;
                self.setup.confirm_max_scroll = (full - view.h).max(0.0);
                self.setup.confirm_scroll = self.setup.confirm_scroll.clamp(0.0, self.setup.confirm_max_scroll);
                let clip = p.clip(view);
                p.paragraph_wrapped(
                    Face::Mono,
                    12.5,
                    view.x,
                    view.y - self.setup.confirm_scroll,
                    text_w,
                    &command_body,
                    pal.text,
                    mdshared_ui::gfx::Wrap::Anywhere,
                );
                p.restore(clip);
                if let Some((track, thumb)) = scroll::scrollbar(view, full, view.h, self.setup.confirm_scroll) {
                    scroll::draw_scrollbar(p, &pal, track, thumb, false);
                }
            }
            Dialog::NewKey { picker: Some(picker), .. } => picker.paint(ui, p, x, y, inner),
            Dialog::NewKey { edit: Some(_), routes, expiry, error, mode, .. } => {
                y += ui::para(p, x, y, inner, EDIT_TEXT, 12.5, pal.muted) + 10.0;
                for (id, label, help) in [
                    (FieldId::KeyMaxRuns, "Runs at once", "Empty: the gateway's default. 1 to 1024."),
                    (FieldId::KeyModels, "Models", "Choose or enter names separated by commas. Empty: all."),
                ] {
                    p.text(Face::Semibold, 12.5, x, y + 8.0, label, pal.text, 180.0);
                    p.text(Face::Ui, 12.0, x + 150.0, y + 8.0, help, pal.muted, inner - 150.0);
                    self.key_field(ui, p, id, Rect::new(x, y + 20.0, inner, 32.0), focused);
                    y += 62.0;
                }
                p.text(Face::Semibold, 12.5, x, y + 8.0, "Expiry", pal.text, 180.0);
                let sel = ui.selector(p, x, y + 22.0, &["Keep it", "Never", "In days"], *expiry, Act::Expiry);
                if *expiry == 2 {
                    let fx = sel.right() + 12.0;
                    self.paint_field(ui, p, FieldId::KeyExpires, Rect::new(fx, y + 20.0, 120.0, 32.0), focused);
                    p.text(Face::Ui, 12.0, fx + 128.0, y + 36.0, "days from now", pal.muted, 120.0);
                }
                y += 62.0;
                p.text(Face::Semibold, 12.5, x, y + 14.0, "Claude mode", pal.text, 125.0);
                ui.selector(
                    p,
                    x + 128.0,
                    y,
                    &["Gateway default", "Interactive CLI", "Print JSON"],
                    *mode,
                    Act::KeyMode,
                );
                y += 36.0;
                p.text(Face::Semibold, 12.5, x, y + 8.0, "Routes (none ticked: all)", pal.text, inner);
                y += 26.0;
                let mut rx = x - 6.0;
                for (i, route) in ROUTES.iter().enumerate() {
                    rx += ui.checkbox(p, rx, y, route, routes[i], Some(Act::Route(i))).w + 10.0;
                }
                y += 38.0;
                if let Some(e) = error {
                    y += 10.0;
                    ui::para(p, x, y, inner, e, 13.0, ink(&pal, Level::Bad));
                }
            }
            Dialog::NewKey { routes, error, mode, .. } => {
                let rows = [
                    (FieldId::KeyLabel, "Label", "Who or what the key is for: letters, digits, spaces, . _ - @"),
                    (FieldId::KeyExpires, "Expires after (days)", "Empty: never. 1 to 3650."),
                    (FieldId::KeyMaxRuns, "Runs at once", "Empty: the gateway's default. 1 to 1024."),
                    (FieldId::KeyModels, "Models", "Choose or enter names separated by commas. Empty: all."),
                ];
                for (id, label, help) in rows {
                    p.text(Face::Semibold, 12.5, x, y + 8.0, label, pal.text, 180.0);
                    p.text(Face::Ui, 12.0, x + 150.0, y + 8.0, help, pal.muted, inner - 150.0);
                    self.key_field(ui, p, id, Rect::new(x, y + 20.0, inner, 32.0), focused);
                    y += 62.0;
                }
                p.text(Face::Semibold, 12.5, x, y + 14.0, "Claude mode", pal.text, 125.0);
                ui.selector(
                    p,
                    x + 128.0,
                    y,
                    &["Gateway default", "Interactive CLI", "Print JSON"],
                    *mode,
                    Act::KeyMode,
                );
                y += 36.0;
                p.text(Face::Semibold, 12.5, x, y + 8.0, "Routes (none ticked: all)", pal.text, inner);
                y += 26.0;
                let mut rx = x - 6.0;
                for (i, route) in ROUTES.iter().enumerate() {
                    rx += ui.checkbox(p, rx, y, route, routes[i], Some(Act::Route(i))).w + 10.0;
                }
                y += 38.0;
                if let Some(e) = error {
                    y += 10.0;
                    ui::para(p, x, y, inner, e, 13.0, ink(&pal, Level::Bad));
                }
            }
            Dialog::Secret { made, copied, revealed } => {
                y += ui::para(p, x, y, inner, SECRET_TEXT, 13.5, pal.text) + 20.0;
                let bx = Rect::new(x, y, inner, 36.0);
                p.frame(bx, 6.0, pal.field, pal.line);
                let key = if *revealed {
                    made.key.as_str()
                } else {
                    "kweb_••••••••_••••••••••••••••"
                };
                p.text(Face::Mono, 12.5, bx.x + 10.0, bx.cy(), key, pal.text, bx.w - 20.0);
                let label = if *revealed { "Hide" } else { "Reveal" };
                let reveal = ui.button(p, x, y + 42.0, label, Kind::Secondary, Some(Act::RevealSecret));
                ui.button(p, reveal.right() + 8.0, y + 42.0, "Copy", Kind::Primary, Some(Act::CopySecret));
                y += 76.0;
                let said = match copied {
                    None => String::new(),
                    Some(true) => "Copied to the clipboard.".into(),
                    Some(false) => "Could not copy the key. Try Copy again.".into(),
                };
                p.text(Face::Ui, 12.5, x, y + 12.0, &said, ink(&pal, Level::Good), inner);
                y += 30.0;
                ui::para(p, x, y, inner, &made.note, 12.5, pal.muted);
            }
        }
        p.restore(body_clip);
        // The footer: No (or Cancel) and the answer.
        let mut bx = footer.right() - overlay::DIALOG_PAD;
        let by = footer.y + (footer.h - button::HEIGHT) / 2.0;
        let yw = button::width(p, &yes, yes_kind);
        bx -= yw;
        let yes_rect = Rect::new(bx, by, yw, button::HEIGHT);
        if focused && self.confirmation_open() && self.confirm_yes_focused {
            p.rbox(yes_rect.inset(-2.0), 6.0, pal.accent);
        }
        ui.button_in(p, yes_rect, &yes, yes_kind, yes_on.then_some(Act::DialogYes));
        let no = match &dialog {
            Dialog::Local => unreachable!("local dialogs have their own painter"),
            Dialog::Confirm { .. } => Some("No, leave it"),
            Dialog::NewKey { .. } | Dialog::SetupConfirm(_) => Some("Cancel"),
            Dialog::Secret { .. } => None,
        };
        if let Some(no) = no {
            let nw = button::width(p, no, Kind::Secondary);
            bx -= nw + 8.0;
            let no_rect = Rect::new(bx, by, nw, button::HEIGHT);
            if focused && self.confirmation_open() && !self.confirm_yes_focused {
                p.rbox(no_rect.inset(-2.0), 6.0, pal.accent);
            }
            ui.button_in(p, no_rect, no, Kind::Secondary, Some(Act::DialogNo));
        }
    }
}

const EDIT_TEXT: &str = "From the key's next request on; runs it started keep theirs. The key, its label and id stay.";

const SECRET_TEXT: &str =
    "Reveal or copy the key now. Paste it before closing this dialog, which clears the app's copy from the clipboard.";
