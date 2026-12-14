//! The drawing pieces the pages are made of, over the toolkit's widgets: buttons
//! (`controls::button`), check boxes (`controls::checkbox`), switches (`toggle`), selectors
//! (`segments`) and the painter, plus a few shapes of this app's own (status chips, cards, a
//! table, stat tiles).
//!
//! Drawing a frame also records where each control is: [`Ui::hit`] keeps `(rectangle, action)`
//! pairs, and the window finds what is under the pointer by looking them up, the last one drawn
//! first. A control drawn without an action is disabled. Nothing here remembers a layout from
//! one frame to the next.

use mdshared_ui::controls::button::{self, Kind, Look};
use mdshared_ui::controls::checkbox::{self, State};
use mdshared_ui::controls::radio::{self, OptionItem, RadioGroup};
use mdshared_ui::controls::ChoiceLook;
use mdshared_ui::gfx::{mix, rgb, Face, Painter, Rect, Rgb};
use mdshared_ui::segments;
use mdshared_ui::theme::Palette;
use mdshared_ui::toggle::{self, Toggle};

use crate::app::Act;

/// How a status reads: good, a warning, bad, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Plain,
    Good,
    Warn,
    Bad,
}

/// The ink of a level on the palette: a green the palette does not have, its warning amber and
/// its danger red, each dark enough to read on a light page and light enough on a dark one.
pub fn ink(pal: &Palette, level: Level) -> Rgb {
    match (level, pal.dark) {
        (Level::Plain, _) => pal.muted,
        (Level::Good, false) => rgb(0x0e7a0d),
        (Level::Good, true) => rgb(0x6ccb5f),
        (Level::Warn, false) => rgb(0x9a5b00),
        (Level::Warn, true) => pal.warn,
        (Level::Bad, false) => rgb(0xc42b1c),
        (Level::Bad, true) => rgb(0xff99a4),
    }
}

/// The fill behind a level's ink.
pub fn tint(pal: &Palette, level: Level) -> Rgb {
    match level {
        Level::Plain => mix(pal.page, pal.text, 0.07),
        _ => mix(pal.page, ink(pal, level), if pal.dark { 0.18 } else { 0.11 }),
    }
}

/// The fill of a card: the field colour on a light palette, the bar colour on a dark one, as the
/// toolkit's inline settings cards.
pub fn card_fill(pal: &Palette) -> Rgb {
    if pal.dark {
        pal.bar
    } else {
        pal.field
    }
}

/// The rectangle both have in common, if any.
pub fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// One frame's drawing state: the palette, what the pointer is over and holds, and the hits
/// recorded so far.
pub struct Ui {
    pub pal: Palette,
    pub hits: Vec<(Rect, Act)>,
    pub hover: Option<Act>,
    pub pressed: Option<Act>,
    /// Hits are cut to this rectangle (the scrolled page's viewport).
    pub clip: Rect,
}

/// A table column: its heading, its share of the width (or a fixed width when `fixed`), and
/// whether its cells are numbers (right-aligned).
#[derive(Clone, Copy)]
pub struct Col {
    pub label: &'static str,
    pub w: f32,
    pub fixed: bool,
    pub num: bool,
}

impl Col {
    pub const fn new(label: &'static str, w: f32) -> Col {
        Col { label, w, fixed: false, num: false }
    }
    pub const fn num(label: &'static str, w: f32) -> Col {
        Col { label, w, fixed: false, num: true }
    }
    pub const fn fixed(label: &'static str, w: f32) -> Col {
        Col { label, w, fixed: true, num: false }
    }
}

/// One cell of a table row.
pub enum Cell {
    Text(String),
    /// Semibold: a total.
    Strong(String),
    Muted(String),
    Mono(String),
    MonoDetail(String, String),
    Link(String, Option<Act>),
    Chips(Vec<(String, Level)>),
    /// Buttons, each with its action (none: disabled).
    Buttons(Vec<(String, Kind, Option<Act>)>),
    Check(bool, Option<Act>),
    Switch(bool, Option<Act>),
    Radio(bool, Option<Act>),
}

pub const ROW_H: f32 = 38.0;
const HEAD_H: f32 = 32.0;
const CELL_PAD: f32 = 12.0;
pub const SMALL_H: f32 = 28.0;
/// The room after a number, before the next column.
const NUM_GAP: f32 = 22.0;

impl Ui {
    pub fn new(pal: Palette, hover: Option<Act>, pressed: Option<Act>, clip: Rect) -> Ui {
        Ui { pal, hits: Vec::new(), hover, pressed, clip }
    }

    /// Records a control: `act` happens when it is pressed and let go over it.
    pub fn hit(&mut self, r: Rect, act: Act) {
        if let Some(r) = intersect(r, self.clip) {
            self.hits.push((r, act));
        }
    }

    fn look(&self, act: &Option<Act>) -> Look {
        let hovered = act.is_some() && self.hover == *act;
        Look { hovered, pressed: hovered && self.pressed == *act, disabled: act.is_none(), ..Look::default() }
    }

    /// A push button of the toolkit at `(x, y)`, its width from its label; returns its rectangle.
    pub fn button(&mut self, p: &mut Painter, x: f32, y: f32, label: &str, kind: Kind, act: Option<Act>) -> Rect {
        let r = button::button_rect(p, x, y, label, kind);
        self.button_in(p, r, label, kind, act);
        r
    }

    /// A push button in a rectangle the caller chose.
    pub fn button_in(&mut self, p: &mut Painter, r: Rect, label: &str, kind: Kind, act: Option<Act>) {
        let look = self.look(&act);
        button::draw(p, &self.pal, r, label, kind, look);
        if let Some(act) = act {
            self.hit(r, act);
        }
    }

    /// A small button for a table row: 28 high.
    pub fn small_button(
        &mut self,
        p: &mut Painter,
        x: f32,
        cy: f32,
        label: &str,
        kind: Kind,
        act: Option<Act>,
    ) -> Rect {
        let w = (p.measure(Face::Ui, 12.5, label) + 20.0).round();
        let r = Rect::new(x, (cy - SMALL_H / 2.0).round(), w, SMALL_H);
        self.button_in(p, r, label, kind, act);
        r
    }

    pub fn small_button_w(p: &mut Painter, label: &str) -> f32 {
        (p.measure(Face::Ui, 12.5, label) + 20.0).round()
    }

    /// A check box with its label; returns its rectangle.
    pub fn checkbox(&mut self, p: &mut Painter, x: f32, y: f32, label: &str, on: bool, act: Option<Act>) -> Rect {
        let w = checkbox::width(p, label);
        let r = Rect::new(x, y, w, 28.0);
        let hovered = act.is_some() && self.hover == act;
        let look = ChoiceLook {
            hovered,
            pressed: hovered && self.pressed == act,
            disabled: act.is_none(),
            ..ChoiceLook::default()
        };
        let state = if on { State::Checked } else { State::Unchecked };
        checkbox::draw(p, &self.pal, r, label, state, look);
        if let Some(act) = act {
            self.hit(r, act);
        }
        r
    }

    /// A switch of the toolkit; returns its rectangle.
    pub fn switch(&mut self, p: &mut Painter, x: f32, cy: f32, on: bool, act: Option<Act>) -> Rect {
        let r = Rect::new(x, (cy - toggle::TOGGLE_H / 2.0).round(), toggle::TOGGLE_W, toggle::TOGGLE_H);
        let hovered = act.is_some() && self.hover == act;
        let look = toggle::Look {
            hovered,
            pressed: hovered && self.pressed == act,
            disabled: act.is_none(),
            ..toggle::Look::default()
        };
        toggle::draw_toggle(p, &self.pal, r, &Toggle::new(on), look);
        if let Some(act) = act {
            self.hit(r.inset(-4.0), act);
        }
        r
    }

    /// A row of options of which one is chosen (the toolkit's selector); `act` makes the action
    /// of option `i`. Returns the bar's rectangle.
    pub fn selector(
        &mut self,
        p: &mut Painter,
        x: f32,
        y: f32,
        labels: &[&str],
        chosen: usize,
        act: impl Fn(usize) -> Act,
    ) -> Rect {
        let w = segments::bar_width(p, labels);
        let r = Rect::new(x, y, w, segments::SEGMENT_H);
        let hovered = (0..labels.len()).find(|i| self.hover.as_ref() == Some(&act(*i)));
        let rects = segments::draw_selector(p, &self.pal, r, labels, Some(chosen), hovered);
        for (i, s) in rects.into_iter().enumerate() {
            self.hit(s, act(i));
        }
        r
    }

    /// A status chip at `(x, cy)`; returns its width.
    pub fn chip(&mut self, p: &mut Painter, x: f32, cy: f32, text: &str, level: Level) -> f32 {
        chip(p, &self.pal, x, cy, text, level)
    }
}

/// A status chip: the level's ink on its tint, in a pill. Returns its width.
pub fn chip(p: &mut Painter, pal: &Palette, x: f32, cy: f32, text: &str, level: Level) -> f32 {
    let w = (p.measure(Face::Semibold, 11.5, text) + 16.0).round();
    let r = Rect::new(x, (cy - 10.0).round(), w, 20.0);
    p.rbox(r, 10.0, tint(pal, level));
    let color = if level == Level::Plain { pal.text } else { ink(pal, level) };
    p.text(Face::Semibold, 11.5, x + 8.0, r.cy(), text, color, w);
    w
}

pub fn chip_width(p: &mut Painter, text: &str) -> f32 {
    (p.measure(Face::Semibold, 11.5, text) + 16.0).round()
}

/// A card: the page's raised surface with a hairline edge.
pub fn card(p: &mut Painter, pal: &Palette, r: Rect) {
    p.frame(r, 8.0, card_fill(pal), pal.line);
}

/// A section heading at `y` (its top); returns the height it took.
pub fn heading(p: &mut Painter, pal: &Palette, x: f32, y: f32, text: &str) -> f32 {
    p.text(Face::Semibold, 14.5, x, y + 11.0, text, pal.text, f32::INFINITY);
    30.0
}

/// The page title and subtitle. Returns the y below them.
pub fn page_head(p: &mut Painter, pal: &Palette, x: f32, y: f32, w: f32, title: &str, sub: &str) -> f32 {
    p.text(Face::Semibold, 24.0, x, y + 16.0, title, pal.text, w);
    if sub.is_empty() {
        return y + 50.0;
    }
    p.text(Face::Ui, 13.0, x, y + 44.0, sub, pal.muted, w);
    y + 70.0
}

/// A wrapped paragraph; returns its height.
pub fn para(p: &mut Painter, x: f32, y: f32, w: f32, text: &str, size: f32, color: Rgb) -> f32 {
    p.paragraph(Face::Ui, size, x, y, w, text, color)
}

/// A notice: a tinted band with the level's mark, wrapped text, and an optional button at its
/// right. Returns its height.
#[allow(clippy::too_many_arguments)] // a drawing call: a place, a width and what to draw
pub fn notice(
    ui: &mut Ui,
    p: &mut Painter,
    x: f32,
    y: f32,
    w: f32,
    level: Level,
    text: &str,
    button: Option<(&str, Act)>,
) -> f32 {
    let pal = ui.pal;
    let bw = button.as_ref().map(|(l, _)| button::width(p, l, Kind::Secondary) + 12.0).unwrap_or(0.0);
    let tw = (w - 48.0 - bw).max(60.0);
    let th = p.paragraph_height(Face::Ui, 13.0, tw, text);
    let h = (th + 24.0).max(48.0);
    let r = Rect::new(x, y, w, h);
    p.rbox(r, 8.0, tint(&pal, level));
    let glyph = match level {
        Level::Good => mdshared_ui::glyph::CHECK,
        Level::Plain => mdshared_ui::glyph::INFO,
        _ => mdshared_ui::glyph::WARN,
    };
    p.icon(glyph, 16.0, x + 22.0, y + 23.0, ink(&pal, level));
    let color = if level == Level::Plain { pal.text } else { mix(pal.text, ink(&pal, level), 0.35) };
    p.paragraph(Face::Ui, 13.0, x + 40.0, y + (h - th) / 2.0, tw, text, color);
    if let Some((label, act)) = button {
        let bx = r.right() - bw;
        ui.button(p, bx, (y + (h - button::HEIGHT) / 2.0).round(), label, Kind::Secondary, Some(act));
    }
    h
}

/// A table in a card: the headings, then a row per entry, or `empty` when there is none.
/// Returns its height.
#[allow(clippy::too_many_arguments)] // a drawing call: a place, a width and what to draw
pub fn table(
    ui: &mut Ui,
    p: &mut Painter,
    x: f32,
    y: f32,
    w: f32,
    cols: &[Col],
    rows: Vec<Vec<Cell>>,
    empty: &str,
) -> f32 {
    table_with_selection(ui, p, Rect::new(x, y, w, 0.0), cols, rows, empty, None)
}

/// A table with an optional selected row. The rectangle supplies the origin and width.
pub fn table_with_selection(
    ui: &mut Ui,
    p: &mut Painter,
    bounds: Rect,
    cols: &[Col],
    rows: Vec<Vec<Cell>>,
    empty: &str,
    selected: Option<usize>,
) -> f32 {
    let Rect { x, y, w, .. } = bounds;
    let pal = ui.pal;
    if rows.is_empty() {
        let h = 52.0;
        card(p, &pal, Rect::new(x, y, w, h));
        p.text(Face::Ui, 13.0, x + 16.0, y + h / 2.0, empty, pal.muted, w - 32.0);
        return h;
    }
    let h = HEAD_H + rows.len() as f32 * ROW_H;
    card(p, &pal, Rect::new(x, y, w, h));
    // The widths: fixed columns first, the rest shared by weight.
    let fixed: f32 = cols.iter().filter(|c| c.fixed).map(|c| c.w).sum();
    let weights: f32 = cols.iter().filter(|c| !c.fixed).map(|c| c.w).sum::<f32>().max(0.001);
    let free = (w - fixed - 2.0 * CELL_PAD).max(0.0);
    let widths: Vec<f32> = cols.iter().map(|c| if c.fixed { c.w } else { free * c.w / weights }).collect();
    let mut cx = x + CELL_PAD;
    for (c, cw) in cols.iter().zip(&widths) {
        if c.num {
            p.text_right(Face::Semibold, 12.0, cx + cw - NUM_GAP, y + HEAD_H / 2.0, c.label, pal.muted);
        } else {
            p.text(Face::Semibold, 12.0, cx, y + HEAD_H / 2.0, c.label, pal.muted, cw - 8.0);
        }
        cx += cw;
    }
    let px = p.px();
    for (i, row) in rows.into_iter().enumerate() {
        let ry = y + HEAD_H + i as f32 * ROW_H;
        if selected == Some(i) {
            p.rbox(Rect::new(x + 2.0, ry + 1.0, w - 4.0, ROW_H - 2.0), 5.0, pal.on);
            p.rbox(Rect::new(x + 2.0, ry + 11.0, 3.0, 16.0), 1.5, pal.accent);
        }
        p.fill(Rect::new(x + 1.0, ry, w - 2.0, px), pal.line);
        let cy = ry + ROW_H / 2.0;
        let mut cx = x + CELL_PAD;
        for ((cell, c), cw) in row.into_iter().zip(cols).zip(&widths) {
            let room = cw - 8.0;
            match cell {
                Cell::Text(t) if c.num => {
                    p.text_right(Face::Ui, 13.0, cx + cw - NUM_GAP, cy, &t, pal.text);
                }
                Cell::Strong(t) if c.num => {
                    p.text_right(Face::Semibold, 13.0, cx + cw - NUM_GAP, cy, &t, pal.text);
                }
                Cell::Strong(t) => {
                    p.text(Face::Semibold, 13.0, cx, cy, &t, pal.text, room);
                }
                Cell::Text(t) => {
                    p.text(Face::Ui, 13.0, cx, cy, &t, pal.text, room);
                }
                Cell::Muted(t) => {
                    p.text(Face::Ui, 12.5, cx, cy, &t, pal.muted, room);
                }
                Cell::Mono(t) => {
                    p.text(Face::Mono, 12.5, cx, cy, &t, pal.text, room);
                }
                Cell::MonoDetail(title, detail) => {
                    p.text(Face::Mono, 12.5, cx, cy - 8.0, &title, pal.text, room);
                    p.text(Face::Ui, 11.5, cx, cy + 8.0, &detail, pal.muted, room);
                }
                Cell::Link(label, action) => {
                    p.text(Face::Ui, 13.0, cx, cy, &label, if action.is_some() { pal.accent } else { pal.muted }, room);
                    if let Some(action) = action {
                        let width = p.measure(Face::Ui, 13.0, &label).min(room);
                        ui.hit(Rect::new(cx - 4.0, ry + 3.0, width + 8.0, ROW_H - 6.0), action);
                    }
                }
                Cell::Chips(chips) => {
                    let mut at = cx;
                    for (t, level) in chips {
                        let cwid = chip_width(p, &t);
                        if at + cwid > cx + room {
                            break;
                        }
                        at += ui.chip(p, at, cy, &t, level) + 6.0;
                    }
                }
                Cell::Buttons(buttons) => {
                    let mut at = cx;
                    for (label, kind, act) in buttons {
                        at += ui.small_button(p, at, cy, &label, kind, act).w + 6.0;
                    }
                }
                Cell::Check(on, act) => {
                    ui.checkbox(p, cx - 6.0, cy - 14.0, "", on, act);
                }
                Cell::Switch(on, act) => {
                    ui.switch(p, cx, cy, on, act);
                }
                Cell::Radio(on, act) => {
                    let r = Rect::new(cx - 6.0, cy - radio::ROW_H / 2.0, radio::option_width(p, ""), radio::ROW_H);
                    let items = [OptionItem { label: "", disabled: act.is_none() }];
                    let group = RadioGroup::new(on.then_some(0));
                    let hovered = (act.is_some() && ui.hover == act).then_some(0);
                    radio::draw(p, &pal, r, &items, &group, hovered, ChoiceLook::default());
                    if let Some(act) = act {
                        ui.hit(r, act);
                    }
                }
            }
            cx += cw;
        }
    }
    h
}

/// Label and value pairs in a card, one a row. Returns its height.
pub fn pairs(p: &mut Painter, pal: &Palette, x: f32, y: f32, w: f32, rows: &[(&str, String)]) -> f32 {
    pairs_with_faces(
        p,
        pal,
        Rect::new(x, y, w, 0.0),
        rows.iter().map(|(label, value)| (*label, value.as_str(), Face::Ui)),
    )
}

/// Label and value pairs with a face for each value, for example monospace for paths.
pub fn pairs_with_faces<'a>(
    p: &mut Painter,
    pal: &Palette,
    bounds: Rect,
    rows: impl Iterator<Item = (&'a str, &'a str, Face)>,
) -> f32 {
    let Rect { x, y, w, .. } = bounds;
    let rows: Vec<_> = rows.filter(|(_, value, _)| !value.is_empty()).collect();
    let line = 30.0;
    let h = rows.len() as f32 * line + 12.0;
    card(p, pal, Rect::new(x, y, w, h));
    let label_w = 170.0_f32.min(w * 0.35);
    for (i, (label, value, face)) in rows.into_iter().enumerate() {
        let cy = y + 6.0 + line * (i as f32 + 0.5);
        p.text(Face::Ui, 13.0, x + 16.0, cy, label, pal.muted, label_w - 8.0);
        let size = if matches!(face, Face::Mono) { 12.5 } else { 13.0 };
        p.text(face, size, x + 16.0 + label_w, cy, value, pal.text, w - label_w - 32.0);
    }
    h
}

/// A dashboard tile: a label, a value and a line under it. The caller chose the rectangle.
pub fn tile(p: &mut Painter, pal: &Palette, r: Rect, label: &str, value: &str, sub: &str, level: Level) {
    card(p, pal, r);
    p.text(Face::Ui, 12.0, r.x + 16.0, r.y + 22.0, label, pal.muted, r.w - 32.0);
    let color = if level == Level::Plain { pal.text } else { ink(pal, level) };
    p.text(Face::Semibold, 20.0, r.x + 16.0, r.y + 50.0, value, color, r.w - 32.0);
    p.text(Face::Ui, 12.0, r.x + 16.0, r.y + 76.0, sub, pal.muted, r.w - 32.0);
}

pub const TILE_H: f32 = 96.0;
