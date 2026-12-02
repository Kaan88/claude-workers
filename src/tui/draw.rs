//! Drawing the panel's frame: the state line, the tabs, the message, the footer of keys that
//! work right now, and whatever lies over the tab in front (a question, an input, the help, the
//! details of a row, a new key).
//!
//! Everything is laid out by the width there is. Text that does not fit is wrapped where there
//! is room below it and otherwise shortened with a visible mark; nothing is cut without one.
//! Drawing changes nothing: it reads the state and fills in [`Hits`], where things are, for the
//! mouse.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};
use ratatui::Frame;

use super::app::{App, Confirm, Conn, Hint, Hits, Input, Key, Level, ListId, Mode, GLOBAL, TABS};
use super::tabs;
use super::theme::{fit, fit_right, wrap, Theme};
use crate::ctl::duration;
use crate::secret::Secret;

/// What the drawing code is told besides the state: names of places, for the texts.
#[derive(Debug, Clone, Default)]
pub struct Info {
    /// This machine's state directory; empty for a gateway on another machine.
    pub state_dir: String,
    /// The keys file the panel works on (this machine's).
    pub keys_path: String,
}

/// Everything a drawing function needs.
pub struct Ctx<'a> {
    pub app: &'a App,
    pub info: &'a Info,
    pub theme: &'a Theme,
}

fn width_of(text: &str) -> usize {
    text.chars().count()
}

/// Lines as they may be drawn in `width` columns: one that is longer is shortened and ends with
/// the mark. Everything the panel draws goes through here, so even a line that some text made
/// longer than was planned for is never cut without a sign.
pub fn marked(lines: Vec<Line<'static>>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| {
            if line.width() <= width {
                return line;
            }
            let mut room = width.saturating_sub(1);
            let mut spans = Vec::new();
            for span in line.spans {
                let count = span.content.chars().count();
                if count <= room {
                    room -= count;
                    spans.push(span);
                } else {
                    let part: String = span.content.chars().take(room).collect();
                    spans.push(Span::styled(part, span.style));
                    break;
                }
            }
            if width > 0 {
                spans.push(Span::styled(theme.ellipsis(), theme.warn()));
            }
            Line::from(spans)
        })
        .collect()
}

/// Draws lines in an area, in a block when one is given.
pub fn render(f: &mut Frame, area: Rect, block: Option<Block<'static>>, lines: Vec<Line<'static>>, theme: &Theme) {
    match block {
        Some(block) => {
            let width = block.inner(area).width as usize;
            f.render_widget(Paragraph::new(marked(lines, width, theme)).block(block), area);
        }
        None => f.render_widget(Paragraph::new(marked(lines, area.width as usize, theme)), area),
    }
}

/// A framed area: a quiet border (the accent when the keys go to it), a bold title.
pub fn panel(theme: &Theme, title: String, focused: bool) -> Block<'static> {
    let border = if focused { theme.accent() } else { theme.dim() };
    // Without colour the part in front is marked in its title.
    let mark = if focused { theme.marker() } else { "" };
    Block::bordered()
        .border_set(theme.borders())
        .border_style(border)
        .padding(Padding::horizontal(1))
        .title(Line::from(Span::styled(format!(" {mark}{title} "), theme.header())))
}

/// A note in a panel's bottom border, at its right.
pub fn foot(block: Block<'static>, theme: &Theme, note: String) -> Block<'static> {
    if note.is_empty() {
        block
    } else {
        block.title_bottom(Line::from(Span::styled(format!(" {note} "), theme.dim())).right_aligned())
    }
}

/// One thing on a line of facts: a quiet label and its value.
pub struct Chip {
    pub label: String,
    pub value: String,
    pub style: Style,
}

pub fn chip(label: &str, value: impl Into<String>, style: Style) -> Chip {
    Chip { label: label.to_string(), value: value.into(), style }
}

/// Chips on as many lines as the width asks for. A chip that fits on a line is never broken;
/// one that is longer than a line goes on at the next, word by word.
pub fn flow(chips: Vec<Chip>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    let mut end_line = |spans: &mut Vec<Span<'static>>, used: &mut usize| {
        if !spans.is_empty() {
            lines.push(Line::from(std::mem::take(spans)));
        }
        *used = 0;
    };
    for chip in chips {
        let whole = width_of(&chip.label) + width_of(&chip.value);
        let gap = if used > 0 { 3 } else { 0 };
        if used + gap + whole <= width {
            if gap > 0 {
                spans.push(Span::raw("   "));
            }
            spans.push(Span::styled(chip.label, theme.dim()));
            spans.push(Span::styled(chip.value, chip.style));
            used += gap + whole;
            continue;
        }
        end_line(&mut spans, &mut used);
        if whole <= width {
            spans.push(Span::styled(chip.label, theme.dim()));
            spans.push(Span::styled(chip.value, chip.style));
            used = whole;
            continue;
        }
        // Longer than a line: its words, wrapped; the label stays with the first of them.
        let label = width_of(&chip.label);
        let wrapped = wrap(&format!("{}{}", chip.label, chip.value), width);
        let count = wrapped.len();
        for (i, text) in wrapped.into_iter().enumerate() {
            if i == 0 && width_of(&text) >= label {
                let (head, tail): (String, String) =
                    (text.chars().take(label).collect(), text.chars().skip(label).collect());
                spans.push(Span::styled(head, theme.dim()));
                spans.push(Span::styled(tail, chip.style));
            } else {
                spans.push(Span::styled(text.clone(), chip.style));
            }
            used = width_of(&text);
            if i + 1 < count {
                end_line(&mut spans, &mut used);
            }
        }
    }
    end_line(&mut spans, &mut used);
    lines
}

/// Text wrapped to the width, each line in one style.
pub fn wrapped(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap(text, width).into_iter().map(|l| Line::from(Span::styled(l, style))).collect()
}

/// A column of a list.
pub struct Col {
    pub title: &'static str,
    /// Its least width; a flexible column takes its share of what is left over.
    pub min: usize,
    pub flex: bool,
    pub right: bool,
    /// 0 is always shown; of the others the highest number goes first when the width is short.
    pub drop: u8,
}

pub const fn col(title: &'static str, min: usize) -> Col {
    Col { title, min, flex: false, right: false, drop: 0 }
}

impl Col {
    pub const fn flex(mut self) -> Col {
        self.flex = true;
        self
    }
    pub const fn right(mut self) -> Col {
        self.right = true;
        self
    }
    pub const fn drop(mut self, order: u8) -> Col {
        self.drop = order;
        self
    }
}

/// A list in a panel.
pub struct List<'a> {
    pub title: String,
    pub focused: bool,
    /// Lines above the list, inside the panel.
    pub head: Vec<Line<'static>>,
    pub cols: Vec<Col>,
    pub rows: Vec<Vec<(String, Style)>>,
    /// The selected row; none for a list that is only looked at.
    pub selected: Option<usize>,
    /// What stands in the list's place when it is empty.
    pub empty: String,
    /// What the bottom border says when rows are left out below.
    pub more: &'a str,
    pub id: Option<ListId>,
}

/// Draws a list: its columns laid out by the width there is (the least important ones left out
/// when it is short, text that is too long for its column shortened with a mark), the window of
/// rows that holds the selected one, and in the bottom border how many rows there are above and
/// below what is shown.
pub fn list(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits, list: List) {
    let theme = c.theme;
    // A title that is longer than the panel is shortened with the mark, like everything else.
    let room = (area.width as usize).saturating_sub(4 + if list.focused { 2 } else { 0 });
    let title = if width_of(&list.title) > room { fit(&list.title, room, theme) } else { list.title };
    let block = panel(theme, title, list.focused);
    let inner = block.inner(area);
    let width = inner.width as usize;
    let head_rows = list.head.len().min(inner.height as usize);
    let table = Rect { y: inner.y + head_rows as u16, height: inner.height.saturating_sub(head_rows as u16), ..inner };
    let mut lines: Vec<Line<'static>> = list.head.into_iter().take(head_rows).collect();
    let mut note = String::new();
    if list.rows.is_empty() {
        lines.extend(wrapped(&list.empty, width, theme.dim()));
    } else if table.height >= 1 {
        // Which columns fit: the marker's two, each column's least, two between columns.
        let mut shown: Vec<usize> = (0..list.cols.len()).collect();
        let needed = |shown: &[usize]| {
            2 + shown.iter().map(|i| list.cols[*i].min).sum::<usize>() + 2 * shown.len().saturating_sub(1)
        };
        while needed(&shown) > width {
            let Some(worst) =
                shown.iter().copied().filter(|i| list.cols[*i].drop > 0).max_by_key(|i| list.cols[*i].drop)
            else {
                break;
            };
            shown.retain(|i| *i != worst);
        }
        let spare = width.saturating_sub(needed(&shown));
        let flexible = shown.iter().filter(|i| list.cols[**i].flex).count().max(1);
        let widths: Vec<usize> = shown
            .iter()
            .enumerate()
            .map(|(at, i)| {
                let col = &list.cols[*i];
                // What is left over is shared by the flexible columns, the first ones getting the odd columns.
                let nth = shown[..at].iter().filter(|j| list.cols[**j].flex).count();
                col.min + if col.flex { spare / flexible + usize::from(nth < spare % flexible) } else { 0 }
            })
            .collect();
        let cell = |i: usize, w: usize, text: &str| -> String {
            if list.cols[i].right {
                fit_right(text, w, theme)
            } else {
                fit(text, w, theme)
            }
        };
        let mut header = vec![Span::raw("  ")];
        for (at, i) in shown.iter().enumerate() {
            if at > 0 {
                header.push(Span::raw("  "));
            }
            header.push(Span::styled(cell(*i, widths[at], list.cols[*i].title), theme.header()));
        }
        lines.push(Line::from(header));
        let visible = (table.height as usize).saturating_sub(1);
        let total = list.rows.len();
        let sel = list.selected.map(|s| s.min(total - 1));
        let first = match sel {
            Some(s) if visible > 0 && s >= visible => s + 1 - visible,
            _ => 0,
        };
        for (n, row) in list.rows.iter().enumerate().skip(first).take(visible) {
            let chosen = sel == Some(n);
            let mut spans = vec![Span::raw(if chosen { theme.marker() } else { "  " })];
            for (at, i) in shown.iter().enumerate() {
                if at > 0 {
                    spans.push(Span::raw("  "));
                }
                let (text, style) = row.get(*i).cloned().unwrap_or_default();
                spans.push(Span::styled(cell(*i, widths[at], &text), style));
            }
            let y = table.y + 1 + (n - first) as u16;
            let mut line = Line::from(spans);
            if chosen {
                // The whole row, over each cell's own colour.
                line = Line::from(
                    line.spans.into_iter().map(|s| Span::styled(s.content, theme.selected())).collect::<Vec<_>>(),
                );
            }
            if let Some(id) = list.id {
                hits.rows.push((Rect { x: table.x, y, width: table.width, height: 1 }, id, n));
            }
            lines.push(line);
        }
        let below = total.saturating_sub(first + visible);
        if first > 0 || below > 0 {
            let mut parts = Vec::new();
            if first > 0 {
                parts.push(format!("{} {first} above", theme.more_above()));
            }
            if below > 0 {
                parts.push(format!("{} {below} more{}", theme.more_below(), list.more));
            }
            note = parts.join("  ");
        }
    }
    if let Some(id) = list.id {
        hits.lists.push((area, id));
    }
    render(f, area, Some(foot(block, theme, note)), lines, theme);
}

/// The state of the service in a word (and how long it has been up), for the top line.
pub fn state_word(c: &Ctx) -> (String, Style) {
    let (app, theme) = (c.app, c.theme);
    match &app.conn {
        Conn::Connecting => ("CONNECTING".into(), theme.warn()),
        Conn::Up if app.status["draining"] == true => ("DRAINING".into(), theme.warn()),
        Conn::Up => (
            format!("UP {}", duration(app.status["stats"]["uptime_secs"].as_u64().unwrap_or(0))),
            theme.good().patch(theme.bold()),
        ),
        Conn::NotRunning(_) => ("NOT RUNNING".into(), theme.bad()),
        Conn::Unreachable(_) => ("UNREACHABLE".into(), theme.bad()),
        Conn::Refused(_) => ("REFUSED".into(), theme.bad()),
    }
}

fn title_bar(f: &mut Frame, area: Rect, c: &Ctx) {
    let (app, theme) = (c.app, c.theme);
    let width = area.width as usize;
    let name = match &app.remote {
        Some(host) => format!(" model-gateway @ {host}"),
        None => " model-gateway".to_string(),
    };
    let (word, style) = state_word(c);
    let mut chips: Vec<(String, Style)> = vec![(format!("{} {word}", theme.dot()), style)];
    if app.up() {
        let st = &app.status;
        let (configured, on, ..) = app.tunnel();
        chips.push(match (configured, on) {
            (false, _) => ("public n/a".to_string(), theme.dim()),
            (true, true) => ("public ON".to_string(), theme.good()),
            (true, false) => ("public OFF".to_string(), theme.bad()),
        });
        let max = st["slots"]["max"].as_u64().unwrap_or(0);
        let used = max.saturating_sub(st["slots"]["free"].as_u64().unwrap_or(0));
        chips.push((format!("runs {used}/{max}"), if max > 0 && used >= max { theme.warn() } else { theme.plain() }));
        let waiting = st["parked"].as_u64().unwrap_or(0);
        chips.push((format!("waiting {waiting}"), if waiting > 0 { theme.warn() } else { theme.dim() }));
        let locked = st["locked_addresses"].as_u64().unwrap_or(0);
        if locked > 0 {
            chips.push((format!("lockouts {locked}"), theme.bad()));
        }
        if app.version_note().is_some() {
            chips.push(("another version".to_string(), theme.warn()));
        }
    }
    // The name gives way first, then the chips from the right: they are all on the Overview.
    let mut spans = Vec::new();
    let mut used = 0;
    let chips_width: usize = chips.iter().map(|(t, _)| width_of(t) + 2).sum();
    if width_of(&name) + chips_width <= width {
        used = width_of(&name);
        spans.push(Span::styled(name, theme.bold()));
    }
    for (text, style) in chips {
        if used + 2 + width_of(&text) > width {
            break;
        }
        used += 2 + width_of(&text);
        spans.push(Span::raw("  "));
        spans.push(Span::styled(text, style));
    }
    render(f, area, None, vec![Line::from(spans)], theme);
}

fn tab_bar(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    let width = area.width as usize;
    // The names in full, shortened, or (but for the tab in front) only the numbers.
    let label = |i: usize, form: u8| -> String {
        let name = match form {
            0 => TABS[i].to_string(),
            1 => TABS[i].chars().take(3).collect(),
            _ if i == app.tab => TABS[i].to_string(),
            _ => String::new(),
        };
        let text = if name.is_empty() { (i + 1).to_string() } else { format!("{} {name}", i + 1) };
        // The tab in front stands in brackets, so it is found without colour too.
        if i == app.tab {
            format!("[{text}]")
        } else {
            format!(" {text} ")
        }
    };
    let total = |form: u8| (0..TABS.len()).map(|i| width_of(&label(i, form)) + 1).sum::<usize>();
    let form = (0..3u8).find(|form| total(*form) <= width).unwrap_or(2);
    let mut spans = Vec::new();
    let mut x = area.x;
    for i in 0..TABS.len() {
        let text = label(i, form);
        let w = width_of(&text) as u16;
        if x + w > area.x + area.width {
            break;
        }
        hits.tabs.push((Rect { x, y: area.y, width: w, height: 1 }, i));
        let style = if i == app.tab { theme.selected() } else { theme.plain() };
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
        x += w + 1;
    }
    render(f, area, None, vec![Line::from(spans)], theme);
}

/// The footer: the keys that work right now, on as many lines as they need (up to three). Should
/// even that not hold them all, the last ones give way to a mark, and `? help` and `q quit` stay:
/// the help lists every key.
fn footer_lines(c: &Ctx, width: usize) -> Vec<Line<'static>> {
    let theme = c.theme;
    let hints = c.app.hints();
    let size = |h: &Hint| width_of(h.key) + 1 + width_of(h.short) + 2;
    let mut lines: Vec<Vec<Hint>> = vec![Vec::new()];
    let mut used = 1;
    for h in &hints {
        if used + size(h) > width.max(1) + 2 && used > 1 {
            lines.push(Vec::new());
            used = 1;
        }
        used += size(h);
        if let Some(line) = lines.last_mut() {
            line.push(*h);
        }
    }
    let dropped = lines.len() > 3;
    if dropped {
        // The last two of all (the help and quit, on a tab) take the place of the third line's end.
        let tail: Vec<Hint> = hints[hints.len().saturating_sub(2)..].to_vec();
        lines.truncate(3);
        let tail_width: usize = tail.iter().map(size).sum::<usize>() + 3;
        while lines[2].iter().map(size).sum::<usize>() + 1 + tail_width > width && !lines[2].is_empty() {
            lines[2].pop();
        }
        lines[2].push(Hint { key: theme.ellipsis(), short: "", long: "", online: false });
        lines[2].extend(tail);
    }
    lines
        .into_iter()
        .map(|hints| {
            let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
            for h in hints {
                spans.push(Span::styled(h.key, theme.header()));
                spans.push(Span::styled(format!(" {}  ", h.short), theme.dim()));
            }
            // The two spaces after the last hint are no part of it.
            if let Some(last) = spans.last_mut() {
                *last = Span::styled(last.content.trim_end().to_string(), last.style);
            }
            Line::from(spans)
        })
        .collect()
}

/// The lines the message takes: what the last action said, or the filter being typed.
fn message_lines(c: &Ctx, width: usize) -> Vec<Line<'static>> {
    let (app, theme) = (c.app, c.theme);
    if matches!(app.mode, Mode::Filter) {
        let text = format!(" filter: {}_", app.filter().unwrap_or(""));
        return vec![Line::from(Span::styled(fit(&text, width, theme), theme.header()))];
    }
    let Some((text, level)) = &app.message else { return vec![Line::from("")] };
    let style = match level {
        Level::Info => theme.bold(),
        Level::Good => theme.good().patch(theme.bold()),
        Level::Bad => theme.bad(),
    };
    // A long message takes the lines it needs, up to six; beyond that it ends with the mark.
    let mut lines = wrap(text, width.saturating_sub(2).max(1));
    if lines.len() > 6 {
        lines.truncate(6);
        let last = fit(&format!("{}{}", lines[5], theme.ellipsis().repeat(2)), width.saturating_sub(2), theme);
        lines[5] = last;
    }
    lines.into_iter().map(|l| Line::from(Span::styled(format!(" {l}"), style))).collect()
}

pub fn draw(f: &mut Frame, app: &App, info: &Info, theme: &Theme, hits: &mut Hits) {
    hits.clear();
    let c = Ctx { app, info, theme };
    let area = f.area();
    let message = message_lines(&c, area.width as usize);
    let footer = footer_lines(&c, area.width as usize);
    // The body keeps at least a few rows; the message and the footer give way before it does.
    let footer_rows = (footer.len() as u16).min(area.height.saturating_sub(8)).max(1);
    let message_rows = (message.len() as u16).min(area.height.saturating_sub(7 + footer_rows)).max(1);
    let [title, tabs_area, body, message_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(message_rows),
        Constraint::Length(footer_rows),
    ])
    .areas(area);
    title_bar(f, title, &c);
    tab_bar(f, tabs_area, &c, hits);
    if body.height > 0 && body.width > 0 {
        tabs::draw(f, body, &c, hits);
    }
    render(f, message_area, None, message, theme);
    render(f, footer_area, None, footer, theme);
    overlay(f, body, &c, hits);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

/// The popup of a new key. The key stands on a line of its own that is never wrapped or cut:
/// when the terminal is too narrow for it, the popup says so and keeps the key until it fits.
/// The popup takes the whole width and has no side borders, so the key's row holds the key and
/// nothing else: marking the line with the mouse takes exactly the key.
fn draw_key(f: &mut Frame, c: &Ctx, area: Rect, secret: &Secret, label: &str) {
    let (app, theme) = (c.app, c.theme);
    let key = secret.expose();
    let needed = key.chars().count() as u16;
    let held = app.shown_at.is_some_and(|at| at.elapsed() < app.hold);
    let close = if held { "(one moment ...)" } else { "enter or esc closes this; no other key does" };
    let more = match app.more_keys.len() {
        0 => String::new(),
        n => format!("  ({n} more to show after this one)"),
    };
    let width = area.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    if area.width >= needed {
        // The key's line is the key and nothing else; it is never wrapped, shortened or marked.
        lines.push(Line::from(Span::styled(key.to_string(), theme.good().patch(theme.bold()))));
        lines.push(Line::from(""));
        lines.extend(wrapped(
            &format!("The key for \"{label}\". Copy it now: it is kept only as a hash and cannot be shown again."),
            width,
            theme.warn(),
        ));
    } else {
        lines.extend(wrapped(
            &format!(
                "The key for \"{label}\" is made and waits here. Make the terminal at least {needed} columns wide to \
                 see it (it would be cut or broken in two as it is)."
            ),
            width,
            theme.plain(),
        ));
    }
    lines.push(Line::from(""));
    lines.extend(wrapped(&format!("{close}{more}"), width, theme.dim()));
    let rect = centered(area, area.width, lines.len() as u16 + 2);
    f.render_widget(Clear, rect);
    let (top, bottom) = (theme.borders().horizontal_top, theme.borders().horizontal_bottom);
    let block = Block::new()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_set(ratatui::symbols::border::Set { horizontal_top: top, horizontal_bottom: bottom, ..theme.borders() })
        .border_style(theme.good())
        .title(Line::from("New key, shown only now").style(theme.good().patch(theme.bold())));
    // Not through `render`: nothing may ever be put on the key's line.
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

/// What a question asks, in a plain sentence that says what will happen.
fn question(what: &Confirm) -> String {
    match what {
        Confirm::Cancel(id) => format!("Cancel run {id}? It ends now; its client gets an error."),
        Confirm::Evict(id) => {
            format!("End run {id} if it waits for tool results? A run that is at work is left alone.")
        }
        Confirm::EvictAll => {
            "End every run that waits for tool results? Runs that are at work are left alone.".to_string()
        }
        Confirm::Drain(true) => "Drain: refuse new runs from now on? Follow-ups of running ones go on.".to_string(),
        Confirm::Drain(false) => "Stop draining and take new runs again?".to_string(),
        Confirm::Revoke(_, label) => {
            format!("Revoke the key \"{label}\"? Its next request is refused; this cannot be undone.")
        }
        Confirm::Rotate(_, label) => {
            format!("Make a new key for \"{label}\" and revoke the old one? Whoever uses the old key is refused from then on.")
        }
        Confirm::SetLimit(name, value) => format!("Set {name} to {value}? It holds for new runs."),
        Confirm::NewKey(line) => format!("Make a new key: {line} ?"),
        Confirm::SelfTest("tools") => {
            "Run the tool self-test? It is a real model call (a tool round) and uses a slot.".to_string()
        }
        Confirm::SelfTest(_) => "Run the text self-test? It is a real model call and uses a slot.".to_string(),
        Confirm::Public(true) => {
            "Switch public access ON: let requests through the trusted proxy (the tunnel) in again?".to_string()
        }
        Confirm::Public(false) => {
            "Switch public access OFF: refuse every request that comes through the trusted proxy (the tunnel)? The LAN \
             and the tunnel itself are not touched."
                .to_string()
        }
        Confirm::CancelPublic(1) => {
            "1 run that came in through the tunnel is still going. What becomes of it?".to_string()
        }
        Confirm::CancelPublic(runs) => {
            format!("{runs} runs that came in through the tunnel are still going. What becomes of them?")
        }
        Confirm::Block { sentence, .. } | Confirm::Unblock { sentence, .. } => sentence.clone(),
        Confirm::Overwrite { net, expression } => format!(
            "Once more, because it cannot be undone from here: replace the rule that was changed by hand? Its \
             expression, {expression} , is lost and the rule will block only {net}."
        ),
    }
}

/// A popup with wrapped lines; when they do not all fit, the last line shown says so.
fn popup(
    f: &mut Frame,
    area: Rect,
    c: &Ctx,
    title: &str,
    border: Style,
    mut lines: Vec<Line<'static>>,
    skip: usize,
) -> Rect {
    let theme = c.theme;
    let width = area.width.min(84).max(area.width.min(20));
    let room = area.height.saturating_sub(2) as usize;
    let skip = skip.min(lines.len().saturating_sub(room));
    let total = lines.len();
    lines.drain(..skip);
    if lines.len() > room && room > 0 {
        lines.truncate(room);
        let left = total - skip - room + 1;
        lines[room - 1] = Line::from(Span::styled(
            format!("{} {left} more lines: down scrolls, or make the window taller", theme.more_below()),
            theme.warn(),
        ));
    }
    let rect = centered(area, width, lines.len() as u16 + 2);
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_set(theme.borders())
        .border_style(border)
        .padding(Padding::horizontal(1))
        .title(Line::from(Span::styled(format!(" {title} "), theme.header())));
    render(f, rect, Some(block), lines, theme);
    rect
}

/// The width of the text inside a popup over `area`.
fn popup_text_width(area: Rect) -> usize {
    (area.width.min(84).max(area.width.min(20)) as usize).saturating_sub(4).max(1)
}

/// `name: value` lines, the value wrapped under itself.
fn pairs(lines: &[(String, String)], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (name, value) in lines {
        let label = format!("{name}: ");
        let indent = width_of(&label).min(width / 2);
        // A long name takes a line of its own, so the value keeps most of the width.
        let (first, rest_width) = if width_of(&label) > width / 2 {
            out.push(Line::from(Span::styled(label.clone(), theme.dim())));
            (" ".repeat(indent), width - indent)
        } else {
            (label.clone(), width - indent)
        };
        for (i, part) in wrap(value, rest_width.max(1)).into_iter().enumerate() {
            let lead = if i == 0 { first.clone() } else { " ".repeat(indent) };
            out.push(Line::from(vec![Span::styled(lead, theme.dim()), Span::raw(part)]));
        }
    }
    out
}

fn help_lines(c: &Ctx, width: usize) -> Vec<Line<'static>> {
    let theme = c.theme;
    let mut out = Vec::new();
    let section = |title: &str, hints: &[Hint], out: &mut Vec<Line<'static>>| {
        out.push(Line::from(Span::styled(title.to_string(), theme.header())));
        for h in hints {
            let key = fit(h.key, 9, theme);
            for (i, part) in wrap(h.long, width.saturating_sub(10).max(1)).into_iter().enumerate() {
                let lead = if i == 0 { key.clone() } else { " ".repeat(9) };
                out.push(Line::from(vec![Span::styled(format!("{lead} "), theme.header()), Span::raw(part)]));
            }
        }
        out.push(Line::from(""));
    };
    section(&format!("On the {} tab", TABS[c.app.tab]), super::app::tab_hints(c.app.tab), &mut out);
    section("On every tab", &GLOBAL, &mut out);
    let notes = "Whatever changes something, costs a model call, makes a key or changes Cloudflare asks first, in a \
                 sentence that says what will happen: y does it; n, esc and enter do not. A new key is shown once; \
                 only enter or esc closes it. Nothing of a request's content is ever shown: the gateway gives the \
                 panel none.";
    out.extend(wrapped(notes, width, theme.dim()));
    out
}

fn overlay(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    if area.width < 4 || area.height < 3 {
        // No room for a popup's frame. (The key popup has none and is drawn all the same.)
        if let Mode::Shown(secret, label) = &app.mode {
            draw_key(f, c, area, secret, label);
        }
        return;
    }
    let width = popup_text_width(area);
    match &app.mode {
        Mode::Normal | Mode::Filter => {}
        Mode::Shown(secret, label) => draw_key(f, c, area, secret, label),
        Mode::Help => {
            let title = format!("Help: {}", TABS[app.tab]);
            popup(f, area, c, &title, theme.accent(), help_lines(c, width), app.help_scroll);
        }
        Mode::Details(title, lines) => {
            popup(f, area, c, title, theme.accent(), pairs(lines, width, theme), 0);
        }
        Mode::Confirm(what) => {
            let mut lines = wrapped(&question(what), width, theme.plain());
            lines.push(Line::from(""));
            let choices: Vec<(Key, &str, String)> = match what {
                Confirm::CancelPublic(_) => vec![
                    (Key::Char('y'), "y", "switch off and cancel them".to_string()),
                    (Key::Char('n'), "n", "switch off and let them finish".to_string()),
                    (Key::Esc, "esc", "leave public access on".to_string()),
                ],
                _ => vec![
                    (Key::Char('y'), "y", "yes, do it".to_string()),
                    (Key::Char('n'), "n", "no, leave it as it is (esc and enter too)".to_string()),
                ],
            };
            let first = lines.len();
            for (_, key, words) in &choices {
                lines.push(Line::from(vec![
                    Span::styled(format!("[{key}]"), theme.header()),
                    Span::raw(format!(" {}", fit(words, width.saturating_sub(key.len() + 3), theme).trim_end())),
                ]));
            }
            let total = lines.len();
            let rect = popup(f, area, c, "Confirm", theme.warn(), lines, 0);
            // Each choice can be clicked, when all of them are shown.
            if rect.height as usize == total + 2 {
                for (i, (key, ..)) in choices.iter().enumerate() {
                    let y = rect.y + 1 + (first + i) as u16;
                    hits.buttons
                        .push((Rect { x: rect.x + 1, y, width: rect.width.saturating_sub(2), height: 1 }, *key));
                }
            }
        }
        Mode::Input(purpose, buffer) => {
            let (title, prompt, then) = match purpose {
                Input::KeyLabel => (
                    "New key",
                    "A label, then any options as `keys new` takes them: label [--expires D] [--max-runs N] [--models a,b] [--routes r,s]".to_string(),
                    "enter: go on (it asks before it makes the key)   esc: leave",
                ),
                Input::Limit(name) => (
                    "Change limit",
                    format!("A new value for {name}. It holds for new runs."),
                    "enter: go on (it asks before it changes)   esc: leave",
                ),
                Input::Address => (
                    "Block an address at Cloudflare",
                    "An IPv4 or IPv6 address or a CIDR, like 203.0.113.9, 203.0.113.0/24 or 2001:db8:1:2::/64".to_string(),
                    "enter: go on (it says what will change and asks)   esc: leave",
                ),
            };
            let mut lines = wrapped(&prompt, width, theme.plain());
            lines.push(Line::from(""));
            // What is typed, its end always in sight.
            let count = buffer.chars().count();
            let room = width.saturating_sub(3).max(1);
            let shown: String = if count > room {
                format!("{}{}", theme.ellipsis(), buffer.chars().skip(count - room + 1).collect::<String>())
            } else {
                buffer.clone()
            };
            lines.push(Line::from(vec![Span::styled("> ", theme.header()), Span::raw(format!("{shown}_"))]));
            lines.push(Line::from(""));
            lines.extend(wrapped(then, width, theme.dim()));
            popup(f, area, c, title, theme.accent(), lines, 0);
        }
    }
}
