//! The window: the toolkit's host (`mdshared_ui::host`, one window, its own loop) around the
//! app. It passes the pointer and the keys to the text fields, the Settings form and the hits of
//! the last frame; it runs every job of the app on a thread of its own and hands the answer back
//! as a message, so the window never waits; and every few seconds it asks the app to read the
//! status again.

use std::path::PathBuf;

use mdshared_ui::chrome::{self, WinButton};
use mdshared_ui::cursor::Cursor;
use mdshared_ui::gfx::{Painter, Rect};
use mdshared_ui::host::{App as HostApp, Button, Cx, Event};
use mdshared_ui::keys::KeyName;
use mdshared_ui::palette::Outcome as FindOutcome;
use mdshared_ui::settings::{Outcome, Value};
use mdshared_ui::submenu::{self, Cascade};
use mdshared_ui::textfield::{ContextAction, FieldOutcome};
use mdshared_ui::theme::{DARK, LIGHT};
use mdshared_ui::{platform, seltext, window};

use crate::app::{Act, App, Dialog, FieldId, Page, TICK};
use crate::settings::{BROWSE, UPDATES_AT_START};
use crate::setup::{RunEvent, TextId};
use crate::update;
use crate::work::{self, Done};

const TICK_TIMER: &str = "tick";
const FORM_SCROLL: &str = "form-scroll";
const FIND_TEXT: &str = "find-text";

pub enum Msg {
    Done(Box<Done>),
    Local(Box<crate::studio::Reply>),
    SetupRun { serial: u64, event: RunEvent },
    KeyFile(PathBuf),
    Update(Box<update::Msg>),
}

pub struct Window {
    pub app: App,
    /// The Settings form's edit menu (right click in a text row).
    menu: Option<Cascade<ContextAction>>,
    pointer: Option<(f32, f32)>,
}

impl Window {
    pub fn new(app: App) -> Window {
        Window { app, menu: None, pointer: None }
    }

    /// Starts the jobs the app asked for, each on a thread of its own.
    fn flush(&mut self, cx: &mut Cx<'_, Msg>) {
        if self.app.take_local_exit() {
            self.app.clear_dialog_clipboard();
            cx.exit();
            return;
        }
        for task in self.app.take_local_jobs() {
            let proxy = cx.proxy();
            std::thread::spawn(move || proxy.send(Msg::Local(Box::new(task()))));
        }
        for o in self.app.take_jobs() {
            let proxy = cx.proxy();
            std::thread::spawn(move || {
                let result = work::run(&o.gateway, &o.job);
                proxy.send(Msg::Done(Box::new(Done { gen: o.gen, origin: o.origin, job: o.job, result })));
            });
        }
        for task in self.app.take_setup_runs() {
            let proxy = cx.proxy();
            let serial = task.serial;
            std::thread::spawn(move || {
                task.run(|event| {
                    proxy.send(Msg::SetupRun { serial, event });
                })
            });
        }
        for task in self.app.take_update_tasks() {
            let proxy = cx.proxy();
            std::thread::spawn(move || proxy.send(Msg::Update(Box::new(task.run(&update::fetch)))));
        }
        if let Some(at) = self.app.next_deadline() {
            cx.wake_at(at);
        }
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<Act> {
        self.app.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, a)| a.clone())
    }

    fn form_input(&self, cx: &mut Cx<'_, Msg>) {
        let cursor = self
            .pointer
            .filter(|_| self.menu.is_none() && self.app.page == Page::Settings && self.app.dialog.is_none())
            .and_then(|(x, y)| self.app.settings.form.pointer_cursor_at(x, y));
        if let Some(c) = cursor {
            cx.set_cursor(c);
        }
        if let Some(at) = self.app.settings.form.text_scroll_deadline() {
            cx.timer_at(FORM_SCROLL, at);
        } else {
            cx.cancel_timer(FORM_SCROLL);
        }
    }

    fn form_outcome(&mut self, cx: &mut Cx<'_, Msg>, out: Outcome) {
        match out {
            Outcome::Changed { id: UPDATES_AT_START, value: Value::Bool(on) } => self.app.set_updates_at_start(on),
            Outcome::Changed { .. } => self.app.settings.edited(&self.app.conf),
            Outcome::Action(BROWSE) => {
                let proxy = cx.proxy();
                let start = PathBuf::from(self.app.settings.values().key_file);
                let start = start.parent().filter(|d| d.is_dir()).map(PathBuf::from).or_else(|| {
                    std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".ssh")).filter(|d| d.is_dir())
                });
                platform::pick_files_async(start.as_deref(), "Private keys", &["*"], move |files| {
                    if let Some(f) = files.into_iter().next() {
                        proxy.send(Msg::KeyFile(f));
                    }
                });
            }
            Outcome::Action(id) => self.app.settings_action(id),
            _ => {}
        }
    }

    fn menu_result(&mut self, outcome: submenu::Outcome<ContextAction>) -> Outcome {
        match outcome {
            submenu::Outcome::Chosen(action) => {
                self.menu = None;
                let out = self.app.settings.form.apply_context_action(action);
                if matches!(out, Outcome::None) {
                    Outcome::Redraw
                } else {
                    out
                }
            }
            submenu::Outcome::Close | submenu::Outcome::Outside => {
                self.menu = None;
                Outcome::Redraw
            }
            submenu::Outcome::Changed => Outcome::Redraw,
            _ => Outcome::None,
        }
    }

    /// The Settings page's form takes the event when it is its own; true when it did.
    fn form_event(&mut self, cx: &mut Cx<'_, Msg>, event: &Event) -> bool {
        if self.app.page != Page::Settings || self.app.dialog.is_some() {
            return false;
        }
        let r = self.app.settings_rect;
        let now = cx.now();
        let mods = cx.mods();
        let scale = cx.scale();
        let inside = |x: f32, y: f32| r.contains(x, y);
        let out = match event {
            Event::PointerMove { x, y } => {
                if let Some(menu) = &mut self.menu {
                    if menu.pointer(*x, *y, now) {
                        Outcome::Redraw
                    } else {
                        Outcome::None
                    }
                } else if inside(*x, *y) {
                    let Some(gfx) = cx.gfx() else { return false };
                    let out = self.app.settings.form.pointer_motion((*x, *y), mods, now, gfx);
                    // The sidebar's hover still has to go.
                    if self.app.hover.take().is_some() {
                        cx.request_redraw_all();
                    }
                    cx.set_cursor(Cursor::Default);
                    out
                } else {
                    return false;
                }
            }
            Event::Press { x, y, button, clicks } => {
                if let Some(menu) = &mut self.menu {
                    if *button == Button::Left {
                        let out = menu.click(*x, *y);
                        self.menu_result(out)
                    } else {
                        self.menu = None;
                        Outcome::Redraw
                    }
                } else if !inside(*x, *y) {
                    return false;
                } else if *button == Button::Right {
                    self.menu = self
                        .app
                        .settings
                        .form
                        .context_menu(Some((*x, *y)))
                        .map(|items| Cascade::at(items.into_iter().map(Into::into).collect(), *x, *y));
                    Outcome::Redraw
                } else if *button == Button::Left {
                    let Some(gfx) = cx.gfx() else { return false };
                    self.app.settings.form.pointer_press((*x, *y), mods, (*clicks).min(3) as u8, now, gfx, scale)
                } else {
                    return false;
                }
            }
            Event::Release { x, y, button: Button::Left } if self.menu.is_none() => {
                let Some(gfx) = cx.gfx() else { return false };
                let out = self.app.settings.form.pointer_release((*x, *y), now, gfx);
                if matches!(out, Outcome::None | Outcome::Unused) && !inside(*x, *y) {
                    return false;
                }
                out
            }
            Event::Wheel { dy, .. } if self.menu.is_none() => match self.pointer {
                // The host says up is positive; the form takes positive towards the end.
                Some((x, y)) if inside(x, y) && self.app.settings.form.wheel(x, y, -*dy) => Outcome::Redraw,
                Some((x, y)) if inside(x, y) => Outcome::None,
                _ => return false,
            },
            Event::Key(key) => {
                let name = key.name.clone().unwrap_or(KeyName::Char('\0'));
                if let Some(menu) = &mut self.menu {
                    let out = menu.key(&name);
                    self.menu_result(out)
                } else {
                    let out = self.app.settings.form.key(&name, key.mods, key.text.as_deref());
                    if matches!(out, Outcome::Unused) {
                        return false;
                    }
                    out
                }
            }
            Event::Text(text) if self.menu.is_none() => {
                self.app.settings.form.key(&KeyName::Char('\0'), Default::default(), Some(text))
            }
            Event::Preedit(preedit) if self.menu.is_none() => {
                self.app.settings.form.set_preedit(preedit.clone());
                Outcome::Redraw
            }
            _ => return false,
        };
        let taken = !matches!(out, Outcome::Unused);
        self.form_outcome(cx, out);
        self.form_input(cx);
        cx.request_redraw_all();
        taken
    }

    /// The text field with the keyboard, or the one under a press, takes the event when it is
    /// its own; true when it did.
    fn field_event(&mut self, cx: &mut Cx<'_, Msg>, event: &Event) -> bool {
        if let Some(id) = self.app.focus {
            let r = self.app.field_rects.get(&id).copied().unwrap_or_default();
            if let Some(f) = self.app.fields.get_mut(&id) {
                let out = f.field.on_event(cx, &mut f.input, r, true, event);
                if out.taken() {
                    if out == FieldOutcome::Edited {
                        self.app.local_field_edited(id);
                        cx.request_redraw_all();
                    }
                    return true;
                }
            }
        }
        if let Event::Press { x, y, button, .. } = event {
            if let Some(Act::Field(id)) = self.hit_at(*x, *y) {
                let r = self.app.field_rects.get(&id).copied().unwrap_or_default();
                if let Some(f) = self.app.fields.get_mut(&id) {
                    let out = f.field.on_event(cx, &mut f.input, r, false, event);
                    if out.taken() || *button == Button::Left {
                        self.app.focus = Some(id);
                        self.app.studio.area_focus = None;
                        cx.request_redraw_all();
                        return true;
                    }
                }
            }
        }
        false
    }

    fn area_event(&mut self, cx: &mut Cx<'_, Msg>, event: &Event) -> bool {
        let point = match event {
            Event::Press { x, y, .. } => Some((*x, *y)),
            _ => self.pointer,
        };
        let area = point.and_then(|(x, y)| match self.hit_at(x, y) {
            Some(Act::StudioArea(n)) => Some(n),
            _ => None,
        });
        if matches!(event, Event::Press { .. }) {
            self.app.studio.keyboard = None;
            self.app.studio.area_focus = area;
            if area.is_some() {
                self.app.focus = None;
            }
        }
        let Some(n) = self.app.studio.area_focus.or(area) else { return false };
        let Some(&rect) = self.app.studio.area_rects.get(&n) else { return false };
        let Some(text) = self.app.studio.areas.get_mut(&n) else { return false };
        let outcome = text.on_event(cx, rect, self.app.studio.area_focus == Some(n), event);
        if outcome == mdshared_ui::textarea::Outcome::Edited {
            self.app.local_field_edited(FieldId::Studio(n));
        }
        if outcome.redraw() {
            cx.request_redraw_all();
        }
        outcome.taken()
    }

    /// Enter and Escape: a dialog's answers, and Enter in an address field presses its button.
    fn answer_key(&mut self, key: &KeyName, repeat: bool) -> bool {
        match key {
            KeyName::Escape if self.app.dialog.is_some() => {
                if !matches!(self.app.dialog, Some(Dialog::NewKey { busy: true, .. })) {
                    self.app.close_dialog();
                }
                true
            }
            KeyName::Escape if self.app.focus.is_some() => {
                self.app.focus = None;
                true
            }
            KeyName::Tab | KeyName::Left | KeyName::Right if self.app.confirmation_open() => {
                if !repeat {
                    self.app.confirm_yes_focused = !self.app.confirm_yes_focused;
                }
                true
            }
            KeyName::Enter if self.app.confirmation_open() => {
                if !repeat {
                    self.app.activate(self.app.confirmation_answer());
                }
                true
            }
            KeyName::Enter if self.app.dialog.is_some() => {
                self.app.activate(Act::DialogYes);
                true
            }
            KeyName::Enter => match self.app.focus {
                Some(FieldId::BlockAddress) => {
                    self.app.activate(Act::BlockTyped);
                    true
                }
                Some(FieldId::AllowAddress) => {
                    self.app.activate(Act::AllowTyped);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn find_event(&mut self, cx: &mut Cx<'_, Msg>, event: &Event) -> bool {
        let Some(find) = &mut self.app.find else { return false };
        let now = cx.now();
        let mods = cx.mods();
        let outcome = match event {
            Event::Key(key) => {
                let fallback = KeyName::Char('\0');
                let name = key.name.as_ref().unwrap_or(&fallback);
                cx.gfx().map_or(FindOutcome::None, |gfx| find.key_with_menu(name, key.mods, key.text.as_deref(), gfx))
            }
            Event::Text(text) => find.key(&KeyName::Char('\0'), Default::default(), Some(text)),
            Event::Preedit(preedit) => {
                find.set_preedit(preedit.clone());
                FindOutcome::Redraw
            }
            Event::Press { x, y, button, clicks } => cx.gfx().map_or(FindOutcome::None, |gfx| match button {
                Button::Left => find.pointer_press((*x, *y), mods, u8::try_from(*clicks).unwrap_or(u8::MAX), now, gfx),
                Button::Right => find.secondary_press((*x, *y), now, gfx),
                _ => FindOutcome::None,
            }),
            Event::PointerMove { x, y } => {
                let redraw = cx.gfx().is_some_and(|gfx| find.pointer_motion((*x, *y), now, gfx));
                cx.set_cursor(find.cursor_at((*x, *y)).unwrap_or(Cursor::Default));
                if redraw {
                    FindOutcome::Redraw
                } else {
                    FindOutcome::None
                }
            }
            Event::Release { x, y, button: Button::Left } => {
                cx.gfx().map_or(FindOutcome::None, |gfx| find.pointer_release((*x, *y), now, gfx))
            }
            Event::Wheel { dy, .. } if self.pointer.is_some_and(|(x, y)| find.contains(x, y)) => {
                // The host reports positive wheel deltas upward.
                if find.wheel(-*dy) {
                    FindOutcome::Redraw
                } else {
                    FindOutcome::None
                }
            }
            Event::Wake(_) | Event::Resize { .. } => return false,
            _ => FindOutcome::None,
        };
        let deadline = find.text_deadline();
        match outcome {
            FindOutcome::Chosen(id) => {
                self.app.find = None;
                self.app.choose_find_result(id);
            }
            FindOutcome::Closed => self.app.find = None,
            _ => {}
        }
        if let Some(at) = deadline.filter(|_| self.app.find.is_some()) {
            cx.timer_at(FIND_TEXT, at);
        } else {
            cx.cancel_timer(FIND_TEXT);
        }
        if !matches!(outcome, FindOutcome::None | FindOutcome::Unused) {
            cx.request_redraw_all();
        }
        true
    }

    fn setup_text_event(&mut self, cx: &mut Cx<'_, Msg>, event: &Event) -> bool {
        if self.app.page != Page::Setup || self.app.dialog.is_some() {
            return false;
        }
        let hit = match event {
            Event::Press { x, y, button: Button::Left, .. } => self.hit_at(*x, *y),
            _ => None,
        };
        let setup = &mut self.app.setup;
        let taken = match event {
            Event::Press { x, y, button: Button::Left, clicks } => {
                let Some(Act::SetupText(id)) = hit else {
                    setup.selected = None;
                    return false;
                };
                let mods = cx.mods();
                let was_selected = setup.selected == Some(id);
                setup.selected = Some(id);
                setup.selecting = true;
                let Some(block) = setup.text_block(id) else { return false };
                if !was_selected && !mods.shift {
                    block.text.clear_selection();
                }
                block.text.press(
                    &block.lines,
                    x - block.rect.x,
                    y - block.rect.y,
                    mods,
                    u8::try_from(*clicks).unwrap_or(u8::MAX),
                );
                true
            }
            Event::PointerMove { x, y } if setup.selecting => {
                if let Some(block) = setup.selected.and_then(|id| setup.text_block(id)) {
                    block.text.drag(&block.lines, x - block.rect.x, y - block.rect.y);
                }
                true
            }
            Event::Release { button: Button::Left, .. } if setup.selecting => {
                if let Some(block) = setup.selected.and_then(|id| setup.text_block(id)) {
                    block.text.release();
                }
                setup.selecting = false;
                true
            }
            Event::Key(key) if setup.selected.is_some() => {
                if let Some(name) = &key.name {
                    if *name == KeyName::Escape {
                        setup.selected = None;
                    } else if let Some(block) = setup.selected.and_then(|id| setup.text_block(id)) {
                        if let Some(seltext::Action::Copy(text)) = block.text.key(name, key.mods) {
                            let copied = platform::set_clipboard_text(&text);
                            if matches!(setup.selected, Some(TextId::Output(_))) {
                                self.app.toast(
                                    if copied { "Output copied." } else { "Could not copy the output." },
                                    if copied { crate::ui::Level::Good } else { crate::ui::Level::Bad },
                                );
                            } else {
                                self.app.setup_copy_notice(copied);
                            }
                        }
                    }
                }
                true
            }
            _ => false,
        };
        if taken {
            cx.request_redraw_all();
        }
        taken
    }

    fn release(&mut self, cx: &mut Cx<'_, Msg>, x: f32, y: f32) {
        self.app.scroll_drag = None;
        let Some(act) = self.app.pressed.take() else { return };
        if self.hit_at(x, y) != Some(act.clone()) {
            return;
        }
        match act {
            Act::Caption(WinButton::Close) => {
                if self.app.request_local_exit() {
                    self.app.clear_dialog_clipboard();
                    cx.exit();
                }
            }
            Act::Caption(WinButton::Max) => cx.toggle_maximize(),
            Act::Caption(WinButton::Min) => cx.minimize(),
            Act::Title
            | Act::Scrollbar
            | Act::RailScrollbar
            | Act::StudioArea(_)
            | Act::StudioScrollbar
            | Act::Field(_)
            | Act::SetupText(_)
            | Act::SetupOutputScroll(_)
            | Act::SetupUnavailable(_) => {}
            act => self.app.activate(act),
        }
    }
}

impl HostApp for Window {
    type Message = Msg;

    fn start(&mut self, cx: &mut Cx<'_, Msg>) {
        self.app.now = cx.now();
        cx.timer_at(TICK_TIMER, cx.now() + TICK);
        self.app.start_updates();
        self.flush(cx);
    }

    fn event(&mut self, cx: &mut Cx<'_, Msg>, event: Event) {
        self.app.now = cx.now();
        match &event {
            Event::Theme { dark } => {
                self.app.pal = if *dark { DARK } else { LIGHT };
                cx.set_dark(*dark);
                cx.request_redraw_all();
                return;
            }
            Event::CloseRequested => {
                if self.app.request_local_exit() {
                    self.app.clear_dialog_clipboard();
                    cx.exit();
                } else {
                    cx.request_redraw_all();
                }
                return;
            }
            Event::Focus(false) | Event::PressLost { .. } | Event::Scale(_) => {
                self.app.pressed = None;
                self.app.scroll_drag = None;
                self.app.setup.selecting = false;
                if let Some(block) = self.app.setup.selected.and_then(|id| self.app.setup.text_block(id)) {
                    block.text.release();
                }
                self.app.settings.form.cancel();
                self.app.settings.form.cancel_text_pointer();
                self.menu = None;
                if let Some(find) = &mut self.app.find {
                    find.cancel();
                }
                for f in self.app.fields.values_mut() {
                    f.input.cancel();
                }
                cx.request_redraw_all();
            }
            Event::PointerMove { x, y } => self.pointer = Some((*x, *y)),
            Event::PointerLeave => {
                self.pointer = None;
                if self.app.hover.take().is_some() {
                    cx.request_redraw_all();
                }
            }
            _ => {}
        }
        if let Event::Key(key) = &event {
            if key.name.as_ref().is_some_and(|name| self.app.local_key(name, key.mods, key.repeat)) {
                self.flush(cx);
                cx.request_redraw_all();
                return;
            }
            if key.name == Some(KeyName::Char('s'))
                && key.mods.ctrl
                && !key.mods.alt
                && self.app.review_local_shortcut()
            {
                self.flush(cx);
                cx.request_redraw_all();
                return;
            }
            if key.name == Some(KeyName::Char('k'))
                && key.mods.ctrl
                && !key.mods.alt
                && !key.mods.shift
                && !key.mods.control
                && self.app.dialog.is_none()
            {
                self.menu = None;
                self.app.settings.form.cancel_text_pointer();
                if let Some(f) = self.app.focus.and_then(|id| self.app.fields.get_mut(&id)) {
                    f.input.cancel();
                }
                self.app.open_find();
                cx.request_redraw_all();
                return;
            }
        }
        if self.find_event(cx, &event)
            || self.form_event(cx, &event)
            || self.setup_text_event(cx, &event)
            || self.area_event(cx, &event)
            || self.field_event(cx, &event)
        {
            self.flush(cx);
            return;
        }
        match event {
            Event::PointerMove { x, y } => {
                if let Some((start_y, start)) = self.app.scroll_drag {
                    match self.app.pressed {
                        Some(Act::RailScrollbar) => self.app.drag_rail(start_y, start, y),
                        Some(Act::SetupOutputScroll(id)) => self.app.drag_setup_output(id, start_y, start, y),
                        Some(Act::StudioScrollbar) => self.app.drag_studio_scroll(start_y, start, y),
                        _ => self.app.drag_scroll(start_y, start, y),
                    }
                    cx.request_redraw_all();
                }
                let hover = self.hit_at(x, y);
                cx.set_cursor(match &hover {
                    Some(Act::Field(_) | Act::SetupText(_) | Act::StudioArea(_)) => Cursor::Text,
                    _ => Cursor::Default,
                });
                if hover != self.app.hover {
                    self.app.hover = hover;
                    cx.request_redraw_all();
                }
            }
            Event::Press { x, y, button: Button::Left, clicks } => {
                let act =
                    self.hit_at(x, y).filter(|act| *act != Act::DialogYes || self.app.can_confirm_pointer(clicks));
                if self.app.focus.is_some() {
                    self.app.focus = None;
                }
                match &act {
                    Some(Act::Title) if clicks == 2 => cx.title_double_click(),
                    Some(Act::Title) => cx.drag_window(),
                    Some(Act::RailScrollbar) => self.app.scroll_drag = Some((y, self.app.rail_scroll)),
                    Some(Act::StudioScrollbar) => self.app.scroll_drag = Some((y, self.app.studio_scroll_offset())),
                    Some(Act::SetupOutputScroll(id)) => {
                        self.app.scroll_drag = Some((y, self.app.setup_output_offset(*id)))
                    }
                    Some(Act::Scrollbar) => {
                        self.app.scroll_drag = Some((y, self.app.scroll[self.app.page.index()]));
                    }
                    _ => {}
                }
                self.app.pressed = act;
                cx.request_redraw_all();
            }
            Event::Release { x, y, button: Button::Left } => {
                self.release(cx, x, y);
                cx.request_redraw_all();
            }
            Event::Wheel { dy, .. } => {
                if matches!(self.app.dialog, Some(Dialog::Local))
                    && self.pointer.is_some_and(|(x, y)| self.app.studio.modal_view.contains(x, y))
                {
                    self.app.scroll_studio_dialog(dy);
                    cx.request_redraw_all();
                } else if matches!(self.app.dialog, Some(Dialog::SetupConfirm(_)))
                    && self.pointer.is_some_and(|(x, y)| self.app.setup.confirm_view.contains(x, y))
                {
                    let setup = &mut self.app.setup;
                    setup.confirm_scroll = (setup.confirm_scroll - dy).clamp(0.0, setup.confirm_max_scroll);
                    cx.request_redraw_all();
                } else if self.app.dialog.is_none()
                    && self.app.page == Page::Setup
                    && self.pointer.is_some_and(|(x, y)| self.app.wheel_setup_output(x, y, dy))
                {
                    cx.request_redraw_all();
                } else if self.app.dialog.is_none()
                    && self.pointer.is_some_and(|(x, y)| self.app.rail_view.contains(x, y))
                {
                    self.app.wheel_rail(dy);
                    cx.request_redraw_all();
                } else if self.app.dialog.is_none()
                    && self.app.page != Page::Settings
                    && self.pointer.is_some_and(|(x, y)| self.app.view.contains(x, y))
                {
                    self.app.wheel(dy);
                    cx.request_redraw_all();
                }
            }
            Event::Key(key) => {
                if let Some(name) = &key.name {
                    if self.answer_key(name, key.repeat) {
                        cx.request_redraw_all();
                    }
                }
            }
            Event::Wake(_) => {
                self.app.tick_toasts();
                cx.request_redraw_all();
            }
            Event::Resize { .. } => cx.request_redraw_all(),
            _ => {}
        }
        self.flush(cx);
    }

    fn timer_fired(&mut self, cx: &mut Cx<'_, Msg>, name: &str) {
        self.app.now = cx.now();
        if name == TICK_TIMER {
            self.app.tick();
            cx.timer_at(TICK_TIMER, cx.now() + TICK);
            cx.request_redraw_all();
        } else if name == FIND_TEXT {
            if let (Some(find), Some(gfx)) = (&mut self.app.find, cx.gfx()) {
                if find.tick_text(self.app.now, gfx) {
                    cx.request_redraw_all();
                }
                if let Some(at) = find.text_deadline() {
                    cx.timer_at(FIND_TEXT, at);
                }
            }
        } else if name == FORM_SCROLL {
            let now = cx.now();
            if let Some(gfx) = cx.gfx() {
                if self.app.settings.form.tick_text_scroll(now, gfx) {
                    cx.request_redraw_all();
                }
            }
            self.form_input(cx);
        } else if let Some(n) = self.app.studio.area_focus {
            if let (Some(area), Some(text)) = (self.app.studio.area_rects.get(&n), self.app.studio.areas.get_mut(&n)) {
                text.on_timer(cx, *area, name);
            }
        } else if let Some(id) = self.app.focus {
            let r = self.app.field_rects.get(&id).copied().unwrap_or_default();
            if let Some(f) = self.app.fields.get_mut(&id) {
                f.field.on_timer(cx, &mut f.input, r, name);
            }
        }
        self.flush(cx);
    }

    fn message(&mut self, cx: &mut Cx<'_, Msg>, message: Msg) {
        self.app.now = cx.now();
        match message {
            Msg::Done(done) => self.app.done(*done),
            Msg::Local(reply) => self.app.local_done(*reply),
            Msg::SetupRun { serial, event } => self.app.setup_run_event(serial, event),
            Msg::KeyFile(path) => self.app.key_file_chosen(path),
            Msg::Update(msg) => {
                if let Some(setup) = self.app.update_done(*msg) {
                    let started = setup.start();
                    let running = started.is_ok();
                    self.app.setup_started(started);
                    // With edits to save, the app asks first; the setup waits for it to close.
                    if running && self.app.request_local_exit() {
                        self.app.clear_dialog_clipboard();
                        cx.exit();
                        return;
                    }
                }
            }
        }
        self.flush(cx);
        cx.request_redraw_all();
    }

    fn draw(&mut self, cx: &mut Cx<'_, Msg>, p: &mut Painter, _damage: Rect) {
        let (w, h) = cx.size();
        self.app.now = cx.now();
        self.app.paint(p, w, h, cx.focused(), cx.maximized());
        let whole = Rect::new(0.0, 0.0, w, h);
        let pal = self.app.pal;
        if let Some(id) = self.app.focus.filter(|_| self.app.find.is_none()) {
            if let Some(f) = self.app.fields.get_mut(&id) {
                f.input.draw_menu(p, &pal, whole);
            }
        }
        if let Some(menu) = &mut self.menu {
            menu.draw_in(p, &pal, whole);
        }
        // Snap layouts over the maximize button, less the resize band at the top.
        let mut max = chrome::win_button_rect(w, 1);
        if !cx.maximized() {
            max.y += window::EDGE;
            max.h -= window::EDGE;
        }
        cx.set_maximize_button(Some(max));
        if self.app.page == Page::Settings && self.app.find.is_none() {
            self.form_input(cx);
        }
    }
}
