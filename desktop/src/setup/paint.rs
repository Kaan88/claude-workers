//! The setup cards and their independently scrollable output panes.

use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::gfx::{Face, Painter, Rect, Wrap};
use mdshared_ui::{scroll, seltext};

use super::activity::Pane;
use super::{App, CommandId, TextBlock, TextId, SSH_RUN_HINT};
use crate::app::{Act, Page};
use crate::settings::TestState;
use crate::ui::{self, ink, Level, Ui};

const CODE_SIZE: f32 = 12.5;
const MUSL_LABEL: &str = "Or build on this PC (needs the Linux musl target)";
const OUTPUT_VIEW_H: f32 = 102.0;
const OUTPUT_HEADER_H: f32 = 34.0;
const OUTPUT_FOOTER_H: f32 = 30.0;

struct BlockLayout {
    id: CommandId,
    code: Rect,
    running: bool,
}

impl TextBlock {
    fn draw(&mut self, ui: &mut Ui, p: &mut Painter, id: TextId, selected: bool, focused: bool) {
        if ui::intersect(self.rect, ui.clip).is_none() {
            return;
        }
        self.lines = seltext::lines(p, &ui.pal, self.rect.w, Face::Mono, CODE_SIZE, &self.text);
        if selected {
            self.text.set_lines(&self.lines);
        }
        seltext::draw(p, &ui.pal, self.rect, Face::Mono, CODE_SIZE, &self.text, selected && focused);
        ui.hit(self.rect, Act::SetupText(id));
    }
}

impl Pane {
    fn height(&self) -> f32 {
        OUTPUT_HEADER_H + if self.expanded { OUTPUT_VIEW_H + OUTPUT_FOOTER_H } else { 0.0 }
    }

    fn draw(&mut self, ui: &mut Ui, p: &mut Painter, area: Rect, id: CommandId, target: &str, focus: (bool, bool)) {
        let pal = ui.pal;
        let (status, level) = self.label(target);
        p.frame(area, 5.0, pal.page, pal.line);
        let label = if self.expanded { "Hide output" } else { "Show output" };
        let toggle_x = area.right() - Ui::small_button_w(p, label) - 6.0;
        let cy = area.y + OUTPUT_HEADER_H / 2.0;
        let mut text_right = area.right() - 12.0;
        if !id.interactive() || !self.output.text.text().is_empty() {
            ui.small_button(p, toggle_x, cy, label, Kind::Subtle, Some(Act::SetupToggleOutput(id)));
            text_right = toggle_x;
        }
        if self.running() && !self.previewing() && !id.interactive() {
            let stop_x = toggle_x - Ui::small_button_w(p, "Stop") - 6.0;
            ui.small_button(p, stop_x, cy, "Stop", Kind::Secondary, (!self.stopping()).then_some(Act::SetupStop(id)));
            text_right = stop_x;
        }
        let left = area.x + 12.0;
        if !self.expanded {
            p.text(Face::Ui, 13.0, left, cy, &status, ink(&pal, level), text_right - left - 8.0);
            self.view = Rect::default();
            return;
        }
        p.text(Face::Semibold, 12.5, left, cy, "Output", pal.text, text_right - left - 8.0);
        let view = Rect::new(left, area.y + OUTPUT_HEADER_H, area.w - 24.0, OUTPUT_VIEW_H);
        self.view = view;
        let text_w = view.w - 16.0;
        let full = p.paragraph_height_wrapped(Face::Mono, CODE_SIZE, text_w, self.output.text.text(), Wrap::Anywhere);
        self.max_scroll = (full - view.h).max(0.0);
        self.offset = if self.follow { self.max_scroll } else { self.offset.clamp(0.0, self.max_scroll) };
        self.output.rect = Rect::new(view.x, view.y - self.offset, text_w, full);
        if let Some(visible) = ui::intersect(view, ui.clip) {
            let clip = p.clip(visible);
            let outside = std::mem::replace(&mut ui.clip, visible);
            self.output.draw(ui, p, TextId::Output(id), focus.0, focus.1);
            if let Some((track, thumb)) = scroll::scrollbar(view, full, view.h, self.offset) {
                let act = Act::SetupOutputScroll(id);
                scroll::draw_scrollbar(
                    p,
                    &pal,
                    track,
                    thumb,
                    ui.hover.as_ref() == Some(&act) || ui.pressed.as_ref() == Some(&act),
                );
                ui.hit(track, act);
            }
            ui.clip = outside;
            p.restore(clip);
        }
        p.text(Face::Ui, 13.0, left, view.bottom() + 14.0, &status, ink(&pal, level), view.w);
    }
}

impl App {
    pub(crate) fn setup_output_offset(&self, id: CommandId) -> f32 {
        self.setup.runs.panes.get(&id).map_or(0.0, |pane| pane.offset)
    }

    pub(crate) fn drag_setup_output(&mut self, id: CommandId, start_y: f32, start: f32, y: f32) {
        if let Some(pane) = self.setup.runs.panes.get_mut(&id) {
            let view = pane.view;
            let full = view.h + pane.max_scroll;
            if let Some((track, thumb)) = scroll::scrollbar(view, full, view.h, start) {
                pane.offset = scroll::offset_for_thumb(track, thumb.h, thumb.y + y - start_y, full, view.h);
                pane.follow = pane.offset >= pane.max_scroll;
            }
        }
    }

    pub(crate) fn paint_setup(&mut self, ui: &mut Ui, p: &mut Painter, area: Rect, focused: bool) -> f32 {
        let target = self.setup_target();
        self.setup.update(target.clone());
        let pal = self.pal;
        let Rect { x, y, w, .. } = area;
        let ssh_ready = target.ssh_configured();
        let subtitle = if ssh_ready { "Install Model Gateway on a Linux server" } else { SSH_RUN_HINT };
        let mut top = ui::page_head(p, &pal, x, y, w, Page::Setup.label(), subtitle);
        let settings_w = button::width(p, "Open Settings", Kind::Secondary);
        ui.button(p, area.right() - settings_w, y + 2.0, "Open Settings", Kind::Secondary, Some(Act::GoSettings));
        let mut index = 0;
        let copy_w = Ui::small_button_w(p, "Copy");
        let run_w = Ui::small_button_w(p, "Running…");
        let terminal_w = Ui::small_button_w(p, "Open in terminal");
        let selected = self.setup.selected;
        for (i, step) in target.steps().into_iter().enumerate() {
            let left = x + 16.0;
            let inner_w = w - 32.0;
            let mut bottom = top + 38.0 + p.paragraph_height(Face::Ui, 13.0, inner_w, step.explanation) + 10.0;
            let mut layouts = Vec::new();
            let starts = index;
            for cmd in step.commands {
                let id = cmd.id;
                if id.copy_only() {
                    bottom += 24.0;
                }
                if self.setup.commands.len() <= index {
                    self.setup.commands.push(TextBlock::new(&cmd.text));
                }
                let pane = self.setup.runs.panes.get(&id);
                let running = pane.is_some_and(Pane::running);
                let button_w = if id.copy_only() {
                    0.0
                } else if id.interactive() {
                    terminal_w + 5.0
                } else {
                    run_w + 5.0
                };
                let cmd_w = inner_w - copy_w - button_w - 26.0;
                let block = &mut self.setup.commands[index];
                let h = p.paragraph_height_wrapped(Face::Mono, CODE_SIZE, cmd_w, block.text.text(), Wrap::Anywhere);
                block.rect = Rect::new(left + 10.0, bottom + 7.0, cmd_w, h);
                let code = Rect::new(left, bottom, inner_w, (h + 14.0).max(32.0));
                layouts.push(BlockLayout { id, code, running });
                bottom = code.bottom() + 6.0 + pane.map_or(0.0, |pane| pane.height() + 6.0);
                index += 1;
            }
            let result = step.check.and_then(|check| self.setup.results[check as usize].as_ref());
            let status = match result {
                Some(TestState::Running) => Some(("Checking…".to_string(), Level::Plain)),
                Some(TestState::Passed(message)) => Some((format!("Passed · {message}"), Level::Good)),
                Some(TestState::Failed(message)) => Some((format!("Failed · {message}"), Level::Bad)),
                _ => None,
            };
            let status_h =
                status.as_ref().map_or(0.0, |(text, _)| p.paragraph_height(Face::Ui, 13.0, inner_w, text) + 8.0);
            ui::card(p, &pal, Rect::new(x, top, w, bottom - top + status_h + 8.0));
            p.text(
                Face::Semibold,
                14.5,
                left,
                top + 22.0,
                &format!("{}. {}", i + 1, step.title),
                pal.text,
                inner_w - 85.0,
            );
            if let Some(check) = step.check {
                let check_w = Ui::small_button_w(p, "Check");
                ui.small_button(
                    p,
                    area.right() - 16.0 - check_w,
                    top + 22.0,
                    "Check",
                    Kind::Secondary,
                    (result != Some(&TestState::Running)).then_some(Act::SetupCheck(check)),
                );
            }
            ui::para(p, left, top + 38.0, inner_w, step.explanation, 13.0, pal.muted);
            for (idx, layout) in (starts..index).zip(layouts) {
                let BlockLayout { id, code, running } = layout;
                if id.copy_only() {
                    p.text(Face::Semibold, 12.5, left, code.y - 13.0, MUSL_LABEL, pal.text, inner_w);
                }
                p.frame(code, 5.0, pal.page, pal.line);
                let text_id = TextId::Command(idx);
                self.setup.commands[idx].draw(ui, p, text_id, selected == Some(text_id), focused);
                let copy_x = code.right() - copy_w - 4.0;
                ui.small_button(p, copy_x, code.y + 16.0, "Copy", Kind::Subtle, Some(Act::CopySetup(idx)));
                if !id.copy_only() {
                    let tty = id.interactive();
                    let bw = if tty { terminal_w.max(run_w) } else { run_w };
                    let label = if running {
                        "Running…"
                    } else if tty {
                        "Open in terminal"
                    } else {
                        "Run"
                    };
                    let r = Rect::new(copy_x - bw - 5.0, code.y + 2.0, bw, ui::SMALL_H);
                    ui.button_in(p, r, label, Kind::Secondary, (ssh_ready && !running).then_some(Act::SetupRun(id)));
                    if !ssh_ready && !running {
                        ui.hit(r, Act::SetupUnavailable(id));
                    }
                }
                if let Some(pane) = self.setup.runs.panes.get_mut(&id) {
                    let panel = Rect::new(left, code.bottom() + 6.0, inner_w, pane.height());
                    pane.draw(ui, p, panel, id, &target.server, (selected == Some(TextId::Output(id)), focused));
                }
            }
            if let Some((text, level)) = status {
                ui::para(p, left, bottom, inner_w, &text, 13.0, ink(&pal, level));
            }
            top = bottom + status_h + 30.0;
        }
        top
    }
}
