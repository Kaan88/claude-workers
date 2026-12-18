use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::gfx::{Face, Painter, Rect, Wrap};
use mdshared_ui::{overlay, scroll};

use crate::app::{Act, App, FieldId, Page};
use crate::ui::{self, Cell, Col, Level, Ui};

use super::{act, matches_filter, Action, Row, FILTER, PICK_FILTER};

pub(super) struct View<'a, 'p> {
    pub ui: &'a mut Ui,
    pub p: &'a mut Painter<'p>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub focused: bool,
}

impl View<'_, '_> {
    pub fn head(&mut self, title: &str, sub: &str, buttons: &[(&str, Kind, Option<Action>)]) {
        let y = self.y;
        self.y = ui::page_head(self.p, &self.ui.pal, self.x, y, self.w, title, sub);
        let width = self.buttons_width(buttons);
        let title_w = self.p.measure(Face::Semibold, 24.0, title);
        if title_w + width + 20.0 <= self.w {
            self.draw_buttons(self.x + self.w - width, y + 2.0, buttons);
        } else {
            self.draw_buttons(self.x, self.y, buttons);
            self.y += 44.0;
        }
    }

    pub(super) fn buttons_width(&mut self, buttons: &[(&str, Kind, Option<Action>)]) -> f32 {
        buttons.iter().map(|(label, kind, _)| button::width(self.p, label, *kind) + 8.0).sum::<f32>() - 8.0
    }

    pub fn draw_buttons(&mut self, mut x: f32, y: f32, buttons: &[(&str, Kind, Option<Action>)]) {
        for (label, kind, action) in buttons {
            x = self.ui.button(self.p, x, y, label, *kind, action.clone().map(act)).right() + 8.0;
        }
    }

    pub fn right_buttons(&mut self, y: f32, buttons: &[(&str, Kind, Option<Action>)]) -> f32 {
        let x = self.x + self.w - self.buttons_width(buttons);
        self.draw_buttons(x, y, buttons);
        x
    }

    pub fn heading(&mut self, value: &str) {
        self.y += ui::heading(self.p, &self.ui.pal, self.x, self.y, value);
    }

    pub fn text(&mut self, value: &str, level: Level) {
        self.y += ui::para(self.p, self.x, self.y, self.w, value, 13.0, ui::ink(&self.ui.pal, level)) + 10.0;
    }

    pub fn notice(&mut self, value: &str, level: Level, button: Option<(&str, Action)>) {
        self.y += ui::notice(
            self.ui,
            self.p,
            self.x,
            self.y,
            self.w,
            level,
            value,
            button.map(|(label, action)| (label, act(action))),
        ) + 14.0;
    }

    pub fn select(&mut self, bounds: Rect, value: &str, action: Action) {
        let id = act(action);
        let pal = self.ui.pal;
        let hovered = self.ui.hover.as_ref() == Some(&id);
        self.p.frame(bounds, 5.0, if hovered { pal.on } else { pal.field }, pal.line);
        self.p.text(Face::Ui, 13.0, bounds.x + 10.0, bounds.cy(), value, pal.text, bounds.w - 32.0);
        self.p.icon(mdshared_ui::glyph::DOWN, 10.0, bounds.right() - 14.0, bounds.cy(), pal.muted);
        self.ui.hit(bounds, id);
    }
}

impl App {
    pub fn paint_studio_page(&mut self, ui: &mut Ui, p: &mut Painter, r: Rect, focused: bool) -> f32 {
        let mut view = View { ui, p, x: r.x, y: r.y, w: r.w, focused };
        if self.page == Page::Bridge {
            self.paint_bridge(&mut view);
        } else if self.studio.draft.is_none() {
            view.head(self.page.label(), "", &[]);
            if let Some(error) = &self.studio.error {
                view.notice(error, Level::Bad, Some(("Try again", Action::Load)));
            } else {
                view.text("Reading local configuration…", Level::Plain);
            }
        } else if self.page == Page::Home {
            self.paint_connections(&mut view);
        } else if self.page == Page::Models {
            self.paint_models(&mut view);
        } else if self.page == Page::Agents {
            self.paint_agents(&mut view);
        } else if self.page == Page::Configuration {
            self.paint_configuration(&mut view);
        } else if self.page == Page::Workers {
            self.paint_workers(&mut view);
        } else {
            view.head(self.page.label(), "", &[]);
        }
        self.show_external_notice(&mut view);
        view.y
    }

    pub(super) fn studio_toolbar(&mut self, view: &mut View, label: &str, value: &str, action: Action) -> String {
        if !self.fields.contains_key(&FieldId::Studio(FILTER)) {
            self.form_input(FILTER, "", false);
        }
        let pal = view.ui.pal;
        let x = view.x;
        let y = view.y;
        let label_w = view.p.measure(Face::Ui, 13.0, label) + 14.0;
        view.p.text(Face::Ui, 13.0, x, y + 16.0, label, pal.text, label_w);
        view.select(Rect::new(x + label_w, y, 241.0_f32.min(view.w - label_w - 242.0), 32.0), value, action);
        let right = x + view.w;
        view.p.text(Face::Ui, 13.0, right - 228.0, y + 16.0, "Filter", pal.text, 44.0);
        self.paint_field(
            view.ui,
            view.p,
            FieldId::Studio(FILTER),
            Rect::new(right - 180.0, y, 180.0, 32.0),
            view.focused,
        );
        view.y += 46.0;
        self.input(FILTER).to_lowercase()
    }

    pub(super) fn no_filter_matches(&self, view: &mut View, filter: &str) {
        view.notice(&format!("No matches for “{filter}”."), Level::Plain, Some(("Clear filter", Action::FilterClear)));
    }

    pub fn paint_studio_dialog(&mut self, ui: &mut Ui, p: &mut Painter, w: f32, h: f32, focused: bool) {
        if self.studio.route.progress.is_some()
            && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(super::Edit::TestRoute))
        {
            self.refresh_route_form();
        }
        self.refresh_agent_form();
        let form_width = if matches!(self.studio.form.as_ref().map(|form| &form.edit), Some(super::Edit::Agent(..))) {
            (w - 140.0).clamp(752.0, 1100.0)
        } else {
            752.0
        };
        let cw = form_width.min(w - 36.0);
        let pad = overlay::DIALOG_PAD;
        let inner = cw - 2.0 * pad;
        let field_filter = self.input(PICK_FILTER).to_lowercase();
        let mut form = self.studio.form.take();
        let mut picker = self.studio.picker.take();
        let (title, measured, offset) = if let Some(picker) = &picker {
            let mut last_group = "";
            let height = 48.0
                + picker
                    .choices
                    .iter()
                    .filter(|c| matches_filter(&field_filter, &[&c.label, &c.value, &c.group]))
                    .map(|c| {
                        let changed = c.group != last_group && !c.group.is_empty();
                        last_group = &c.group;
                        34.0 + if changed { 26.0 } else { 0.0 }
                    })
                    .sum::<f32>();
            (&picker.title, height.max(92.0), picker.scroll)
        } else if let Some(form) = &form {
            let height = form.rows.iter().map(|row| row_height(p, inner, row)).sum::<f32>()
                + form.error.as_ref().map_or(0.0, |error| p.paragraph_height(Face::Ui, 13.0, inner, error) + 14.0);
            (&form.title, height, form.scroll)
        } else {
            return;
        };
        let header_h = pad + 34.0;
        let height = (header_h + measured + 12.0 + overlay::DIALOG_FOOTER).min(h - 52.0);
        let card = overlay::dialog_card(cw, height, w, h);
        let pal = ui.pal;
        let footer = overlay::draw_dialog_card(p, &pal, card);
        p.text(Face::Semibold, 17.0, card.x + pad, card.y + pad + 10.0, title, pal.text, inner);
        let body = Rect::new(card.x, card.y + header_h - 2.0, cw, footer.y - card.y - header_h + 2.0);
        self.studio.modal_view = body;
        self.studio.modal_max_scroll = (measured + 10.0 - body.h).max(0.0);
        let offset = offset.clamp(0.0, self.studio.modal_max_scroll);
        self.studio.modal_scrollbar = scroll::scrollbar(body, measured + 10.0, body.h, offset);
        let clip = p.clip(body);
        ui.clip = body;
        let mut v = View { ui, p, x: card.x + pad, y: card.y + header_h - offset, w: inner, focused };
        let mut yes = "";
        let mut enabled = false;
        let mut back = false;
        if let Some(picker) = &mut picker {
            picker.scroll = offset;
            self.paint_studio_picker(&mut v, &field_filter, &picker.choices);
        } else if let Some(form) = &mut form {
            form.scroll = offset;
            for row in &form.rows {
                self.paint_studio_row(&mut v, form, row);
            }
            if let Some(error) = &form.error {
                v.text(error, Level::Bad);
            }
            yes = form.yes;
            enabled = form.ready(|field| !self.input(field).is_empty());
            back = matches!(form.rows.first(), Some(Row::Steps(step)) if *step > 0);
        }
        v.p.restore(clip);
        v.ui.clip = Rect::new(0.0, 0.0, w, h);
        if let Some((track, thumb)) = self.studio.modal_scrollbar {
            scroll::draw_scrollbar(
                v.p,
                &pal,
                track,
                thumb,
                self.hover == Some(Act::StudioScrollbar) || self.pressed == Some(Act::StudioScrollbar),
            );
            v.ui.hit(track, Act::StudioScrollbar);
        }
        let fy = footer.cy() - button::HEIGHT / 2.0;
        let cancel = match form.as_ref().map(|f| &f.edit) {
            Some(super::Edit::RawPrompt) => "Stay",
            Some(super::Edit::ExitPrompt) => "Cancel",
            _ if yes.is_empty() => "Close",
            _ => "Cancel",
        };
        let route_actions = if matches!(form.as_ref().map(|f| &f.edit), Some(super::Edit::TestRoute)) {
            self.route_footer()
        } else {
            vec![]
        };
        if !route_actions.is_empty() {
            v.right_buttons(fy, &route_actions);
        } else if yes.is_empty() {
            v.right_buttons(
                fy,
                &[(
                    cancel,
                    Kind::Secondary,
                    (!self.studio.save_busy && !self.studio.exit_after_route).then_some(Action::Back),
                )],
            );
        } else {
            let mut buttons = vec![];
            if back {
                buttons.push(("Back", Kind::Secondary, Some(Action::ConnectBack)));
            }
            buttons.push((cancel, Kind::Secondary, Some(Action::Back)));
            buttons.push((yes, Kind::Primary, enabled.then_some(Action::Submit)));
            v.right_buttons(fy, &buttons);
        }
        self.studio.form = form;
        self.studio.picker = picker;
    }

    fn paint_studio_picker(&mut self, view: &mut View, filter: &str, choices: &[super::Choice]) {
        self.paint_field(
            view.ui,
            view.p,
            FieldId::Studio(PICK_FILTER),
            Rect::new(view.x, view.y, view.w, 32.0),
            view.focused,
        );
        view.y += 45.0;
        let mut last_group = "";
        let mut any = false;
        for (i, choice) in choices.iter().enumerate() {
            if !matches_filter(filter, &[&choice.label, &choice.group, &choice.value]) {
                continue;
            }
            any = true;
            if choice.group != last_group && !choice.group.is_empty() {
                view.y += ui::heading(view.p, &view.ui.pal, view.x, view.y, &choice.group) - 4.0;
                last_group = &choice.group;
            }
            let action = act(Action::Pick(i));
            let r = Rect::new(view.x, view.y, view.w, 30.0);
            let pal = view.ui.pal;
            if view.ui.hover.as_ref() == Some(&action) {
                view.p.rbox(r, 5.0, pal.on);
            }
            view.p.text(
                Face::Ui,
                13.0,
                r.x + 8.0,
                r.cy(),
                &choice.label,
                if choice.enabled { pal.text } else { pal.muted },
                r.w - 16.0,
            );
            if choice.enabled {
                view.ui.hit(r, action);
            }
            view.y += 34.0;
        }
        if !any {
            view.text(&format!("No matches for “{filter}”."), Level::Plain);
        }
    }

    fn paint_studio_row(&mut self, view: &mut View, form: &super::Form, row: &Row) {
        let y = view.y;
        let pal = view.ui.pal;
        let label_w = 170.0_f32.min(view.w * 0.30);
        let label = |p: &mut Painter, label: &str| {
            p.text(Face::Ui, 13.0, view.x, y + 16.0, label, pal.text, label_w - 8.0);
        };
        match row {
            Row::Text(value) => {
                view.text(value, Level::Plain);
                return;
            }
            Row::Heading(value) => view.heading(value),
            Row::Input(name, n) => {
                label(view.p, name);
                self.paint_field(
                    view.ui,
                    view.p,
                    FieldId::Studio(*n),
                    Rect::new(view.x + label_w, y, view.w - label_w, 32.0),
                    view.focused,
                );
            }
            Row::Area(name, n, height) => {
                label(view.p, name);
                self.paint_studio_area(view, *n, Rect::new(view.x + label_w, y, view.w - label_w, *height));
            }
            Row::Choice(name, n, choices) => {
                let label_w = label_w.max(view.p.measure(Face::Ui, 13.0, name) + 14.0);
                view.p.text(Face::Ui, 13.0, view.x, y + 16.0, name, pal.text, label_w - 8.0);
                let current = self.input(*n);
                let value = choices.iter().find(|c| c.value == current).map_or(current.as_str(), |c| &c.label);
                view.select(Rect::new(view.x + label_w, y, view.w - label_w, 32.0), value, Action::PickField(*n));
            }
            Row::Toggle(name, n) => {
                let switch = view.ui.switch(view.p, view.x, y + 16.0, form.flag(*n), Some(act(Action::Toggle(*n))));
                view.p.text(Face::Ui, 13.0, switch.right() + 10.0, y + 16.0, name, pal.text, view.w - switch.w - 10.0);
            }
            Row::Disclosure(name, n) => {
                let label = format!("{} {name}", if form.flag(*n) { "▾" } else { "▸" });
                view.draw_buttons(view.x, y, &[(&label, Kind::Secondary, Some(Action::Toggle(*n)))]);
            }
            Row::Check(name, i) => {
                let hit = view.ui.checkbox(view.p, view.x, y, "", form.marked.contains(i), Some(act(Action::Mark(*i))));
                view.p.text(Face::Ui, 13.0, hit.right() + 3.0, y + 14.0, name, pal.text, view.w - hit.w - 6.0);
                view.ui.hit(Rect::new(hit.right(), y, view.w - hit.w, 28.0), act(Action::Mark(*i)));
            }
            Row::Buttons(buttons) => {
                let buttons: Vec<_> =
                    buttons.iter().map(|(label, act)| (*label, Kind::Secondary, Some(act.clone()))).collect();
                view.draw_buttons(view.x, y, &buttons);
            }
            Row::Changes(changes) => {
                let widths = change_columns(view.w);
                let height = changes_height(view.p, view.w, changes);
                ui::card(view.p, &pal, Rect::new(view.x, y, view.w, height));
                let mut left = view.x + 12.0;
                for (caption, width) in ["Field", "On disk", "Proposed"].into_iter().zip(widths) {
                    view.p.text(Face::Ui, 12.0, left, y + 16.0, caption, pal.muted, width - 12.0);
                    left += width;
                }
                let mut top = y + 32.0;
                for change in changes {
                    view.p.fill(Rect::new(view.x, top, view.w, view.p.px()), pal.line);
                    left = view.x + 12.0;
                    let cells = [(Face::Mono, &change.path), (Face::Ui, &change.disk), (Face::Ui, &change.proposed)];
                    for ((face, value), width) in cells.into_iter().zip(widths) {
                        view.p.paragraph_wrapped(
                            face,
                            12.5,
                            left,
                            top + 9.0,
                            width - 12.0,
                            value,
                            pal.text,
                            Wrap::Anywhere,
                        );
                        left += width;
                    }
                    top += change_height(view.p, widths, change);
                }
            }
            Row::Steps(step) => {
                let mut x = view.x;
                for (i, label) in ["Target", "Models", "Access", "Review"].into_iter().enumerate() {
                    let width = view.p.measure(Face::Ui, 13.0, label) + 26.0;
                    let r = Rect::new(x, y, width, 28.0);
                    if i == *step {
                        view.p.rbox(r, 5.0, pal.accent);
                    }
                    view.p.text(
                        Face::Ui,
                        13.0,
                        x + 13.0,
                        r.cy(),
                        label,
                        if i == *step { pal.on_accent } else { pal.text },
                        width,
                    );
                    x += width + 10.0;
                    if i != 3 {
                        view.p.icon(mdshared_ui::glyph::RIGHT, 10.0, x - 4.0, r.cy(), pal.muted);
                    }
                }
            }
            Row::ConnectModels(models) => {
                let cols = [
                    Col::fixed("", 42.0),
                    Col::new("Model", 1.15),
                    Col::num("Context", 0.9),
                    Col::num("Output", 0.78),
                    Col::new("Source", 1.4),
                ];
                ui::table(
                    view.ui,
                    view.p,
                    view.x,
                    y,
                    view.w,
                    &cols,
                    models
                        .iter()
                        .enumerate()
                        .map(|(i, id)| {
                            let l = crate::local::gateway_limits(id);
                            let source = if l.is_none() {
                                "Context unknown"
                            } else if id.starts_with("gpt-") {
                                "Owner · ChatGPT login"
                            } else {
                                "Owner · Claude login"
                            };
                            vec![
                                Cell::Check(form.marked.contains(&i), Some(act(Action::Mark(i)))),
                                Cell::Mono(id.clone()),
                                Cell::Text(
                                    l.map_or("Unknown".into(), |l| crate::local::format_tokens(Some(l.context))),
                                ),
                                Cell::Text(l.map_or("Unset".into(), |l| crate::local::format_tokens(Some(l.output)))),
                                Cell::Text(source.into()),
                            ]
                        })
                        .collect(),
                    "No models reported.",
                );
            }
            Row::SelectionCount(label) => {
                view.p.text(
                    Face::Ui,
                    12.5,
                    view.x,
                    y + 11.0,
                    &format!("{} {label}", form.marked.len()),
                    pal.muted,
                    view.w,
                );
            }
            Row::Link(label, action) => view.draw_buttons(view.x, y, &[(label, Kind::Secondary, Some(action.clone()))]),
            Row::Facts(facts) | Row::PermissionPreview(facts) => {
                let face = if matches!(row, Row::PermissionPreview(_)) { Face::Ui } else { Face::Mono };
                let h = facts_height(view.p, face, view.w, facts);
                ui::card(view.p, &pal, Rect::new(view.x, y, view.w, h));
                let label_w = 170.0_f32.min(view.w * 0.35);
                let available = view.w - label_w - 32.0;
                let mut top = y + 6.0;
                for (title, value) in facts.iter().filter(|(_, text)| !text.is_empty()) {
                    let h = measured_fact(view.p, face, available, value);
                    view.p.text(Face::Ui, 13.0, view.x + 16.0, top + 15.0, title, pal.muted, label_w - 8.0);
                    let text_h = view.p.paragraph_height_wrapped(face, 12.5, available, value, Wrap::Anywhere);
                    view.p.paragraph_wrapped(
                        face,
                        12.5,
                        view.x + 16.0 + label_w,
                        top + (h - text_h) / 2.0,
                        available,
                        value,
                        pal.text,
                        Wrap::Anywhere,
                    );
                    top += h;
                }
            }
            Row::RoutePaths(path, report) => {
                label(view.p, "Path");
                view.ui.selector(view.p, view.x + 75.0, y, &super::routes::PATHS, *path, |n| act(Action::TestPath(n)));
                if let Some(report) = report {
                    let (text, level) = match &report.result {
                        Some(Ok(())) => {
                            let elapsed = report.stages.last().map_or(0, |s| s.elapsed_ms);
                            (format!("Passed · {:.1}s", elapsed as f64 / 1000.0), Level::Good)
                        }
                        Some(Err(_)) => ("Test failed".into(), Level::Bad),
                        None => ("Running…".into(), Level::Plain),
                    };
                    let x = view.x + view.w - ui::chip_width(view.p, &text);
                    view.ui.chip(view.p, x, y + 14.0, &text, level);
                }
            }
            Row::RouteIdentity(target, account) => {
                label(view.p, "Target");
                let left = view.x + 75.0;
                let cut = (view.w * 0.52).max(240.0);
                let bounds = Rect::new(left, y, cut - 75.0, 32.0);
                view.p.frame(bounds, 5.0, pal.field, pal.line);
                view.p.text(Face::Mono, 12.5, left + 10.0, bounds.cy(), target, pal.text, bounds.w - 20.0);
                view.p.text(
                    Face::Ui,
                    13.0,
                    view.x + cut + 18.0,
                    bounds.cy(),
                    &format!("Account · {account}"),
                    pal.muted,
                    view.w - cut - 18.0,
                );
            }
            Row::RouteStages(stages) => {
                let cols = [
                    Col::new("Stage", 2.1),
                    Col::new("Observed (UTC)", 1.0),
                    Col::num("Elapsed", 0.75),
                    Col::fixed("Result", 105.0),
                ];
                ui::table(
                    view.ui,
                    view.p,
                    view.x,
                    y,
                    view.w,
                    &cols,
                    stages
                        .iter()
                        .map(|stage| {
                            vec![
                                Cell::Text(stage.name.clone()),
                                Cell::Mono(stage.observed.clone()),
                                Cell::Text(if stage.elapsed_ms < 1000 {
                                    format!("{} ms", stage.elapsed_ms)
                                } else {
                                    format!("{:.1} s", stage.elapsed_ms as f64 / 1000.0)
                                }),
                                Cell::Chips(vec![(
                                    if stage.passed { "✓ Passed" } else { "Failed" }.into(),
                                    if stage.passed { Level::Good } else { Level::Bad },
                                )]),
                            ]
                        })
                        .collect(),
                    "Waiting for the first observation.",
                );
            }
        }
        view.y = y + row_height(view.p, view.w, row);
    }

    pub(super) fn paint_studio_area(&mut self, view: &mut View, n: u16, bounds: Rect) {
        use mdshared_ui::textarea::{Area, AreaColors};
        let focused = view.focused && self.studio.area_focus == Some(n);
        if let Some(text) = self.studio.areas.get_mut(&n) {
            let pal = view.ui.pal;
            view.p.frame(bounds, 5.0, pal.field, if focused { pal.accent } else { pal.line });
            let area = Area::new(bounds.inset(4.0), Face::Mono, 13.0, view.p.scale);
            text.draw(view.p, area, &AreaColors::from_palette(&pal), focused, focused);
            text.draw_bars(view.p, &pal, area, focused);
            self.studio.area_rects.insert(n, area);
            view.ui.hit(bounds, Act::StudioArea(n));
        }
    }
}

fn row_height(p: &mut Painter, w: f32, row: &Row) -> f32 {
    match row {
        Row::Text(value) => p.paragraph_height(Face::Ui, 13.0, w, value) + 10.0,
        Row::Heading(_) => 30.0,
        Row::Check(..) => 32.0,
        Row::Area(_, _, h) => h + 10.0,
        Row::Changes(changes) => changes_height(p, w, changes) + 10.0,
        Row::Steps(_) => 44.0,
        Row::ConnectModels(models) => {
            if models.is_empty() {
                62.0
            } else {
                42.0 + models.len() as f32 * ui::ROW_H
            }
        }
        Row::SelectionCount(_) => 25.0,
        Row::Facts(facts) => facts_height(p, Face::Mono, w, facts) + 10.0,
        Row::PermissionPreview(facts) => facts_height(p, Face::Ui, w, facts) + 10.0,
        Row::RoutePaths(..) => 42.0,
        Row::RouteIdentity(..) => 42.0,
        Row::RouteStages(stages) => {
            if stages.is_empty() {
                62.0
            } else {
                42.0 + stages.len() as f32 * ui::ROW_H
            }
        }
        _ => 42.0,
    }
}

fn change_columns(width: f32) -> [f32; 3] {
    let width = width - 12.0;
    [width * 0.52, width * 0.24, width * 0.24]
}

fn change_height(p: &mut Painter, widths: [f32; 3], change: &crate::local::FieldDifference) -> f32 {
    [(Face::Mono, &change.path), (Face::Ui, &change.disk), (Face::Ui, &change.proposed)]
        .into_iter()
        .zip(widths)
        .map(|((face, value), width)| p.paragraph_height_wrapped(face, 12.5, width - 12.0, value, Wrap::Anywhere))
        .fold(18.0, f32::max)
        + 18.0
}

fn changes_height(p: &mut Painter, width: f32, changes: &[crate::local::FieldDifference]) -> f32 {
    let widths = change_columns(width);
    32.0 + changes.iter().map(|change| change_height(p, widths, change)).sum::<f32>()
}

fn measured_fact(p: &mut Painter, face: Face, width: f32, value: &str) -> f32 {
    (p.paragraph_height_wrapped(face, 12.5, width, value, Wrap::Anywhere) + 12.0).max(30.0)
}

fn facts_height(p: &mut Painter, face: Face, width: f32, facts: &[(&str, String)]) -> f32 {
    let available = width - 170.0_f32.min(width * 0.35) - 32.0;
    12.0 + facts
        .iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(_, v)| measured_fact(p, face, available, v))
        .sum::<f32>()
}
