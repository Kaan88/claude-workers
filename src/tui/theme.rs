//! How the panel looks: colour only where it means something, and nothing that depends on it.
//!
//! Every state is also a word, the selected row also carries a marker, and the focused part of
//! a tab also carries one in its title. So the no-colour mode (`NO_COLOR` or `--no-color`) loses
//! nothing, and `--ascii` replaces every box and symbol character with a plain one for
//! terminals that cannot show them.

use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub color: bool,
    pub ascii: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Theme { color: true, ascii: false }
    }
}

impl Theme {
    /// From the options and the environment: `NO_COLOR` set to anything but nothing switches
    /// colour off (https://no-color.org), as `--no-color` does.
    pub fn from(no_color: bool, ascii: bool, env: &dyn Fn(&str) -> Option<String>) -> Theme {
        let asked = env("NO_COLOR").is_some_and(|v| !v.is_empty());
        Theme { color: !(no_color || asked), ascii }
    }

    fn fg(&self, color: Color) -> Style {
        if self.color {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    }

    pub fn plain(&self) -> Style {
        Style::new()
    }

    pub fn bold(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// Labels and what matters less.
    pub fn dim(&self) -> Style {
        self.fg(Color::DarkGray)
    }

    pub fn accent(&self) -> Style {
        self.fg(Color::Cyan)
    }

    pub fn good(&self) -> Style {
        self.fg(Color::Green)
    }

    /// A warning: yellow, and bold so that it stands out without colour too.
    pub fn warn(&self) -> Style {
        self.fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }

    pub fn bad(&self) -> Style {
        self.fg(Color::Red).add_modifier(Modifier::BOLD)
    }

    pub fn header(&self) -> Style {
        self.accent().add_modifier(Modifier::BOLD)
    }

    /// The selected row or tab. Without colour it is shown reversed; the marker beside it says
    /// the same where a terminal shows neither.
    pub fn selected(&self) -> Style {
        if self.color {
            Style::new().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    pub fn borders(&self) -> border::Set<'static> {
        if self.ascii {
            border::Set {
                top_left: "+",
                top_right: "+",
                bottom_left: "+",
                bottom_right: "+",
                vertical_left: "|",
                vertical_right: "|",
                horizontal_top: "-",
                horizontal_bottom: "-",
            }
        } else {
            border::PLAIN
        }
    }

    fn pick(&self, fine: &'static str, plain: &'static str) -> &'static str {
        if self.ascii {
            plain
        } else {
            fine
        }
    }

    /// In front of the selected row.
    pub fn marker(&self) -> &'static str {
        self.pick("▶ ", "> ")
    }

    /// Where text was shortened to fit: never cut without it.
    pub fn ellipsis(&self) -> &'static str {
        self.pick("…", "~")
    }

    /// In front of the state word.
    pub fn dot(&self) -> &'static str {
        self.pick("●", "*")
    }

    /// Between things on one line.
    pub fn sep(&self) -> &'static str {
        self.pick("│", "|")
    }

    pub fn more_below(&self) -> &'static str {
        self.pick("↓", "v")
    }

    pub fn more_above(&self) -> &'static str {
        self.pick("↑", "^")
    }

    /// The eight heights of a bar in the activity line, lowest first.
    pub fn bars(&self) -> [&'static str; 8] {
        if self.ascii {
            ["_", "_", ".", ".", ":", ":", "|", "|"]
        } else {
            ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"]
        }
    }
}

/// Text in exactly `width` columns: padded with spaces, or shortened with the ellipsis.
pub fn fit(text: &str, width: usize, theme: &Theme) -> String {
    let count = text.chars().count();
    if count <= width {
        let mut out = String::with_capacity(width);
        out.push_str(text);
        out.extend(std::iter::repeat_n(' ', width - count));
        out
    } else if width == 0 {
        String::new()
    } else {
        let mut out: String = text.chars().take(width - 1).collect();
        out.push_str(theme.ellipsis());
        out
    }
}

/// The same, with the text at the right edge (numbers).
pub fn fit_right(text: &str, width: usize, theme: &Theme) -> String {
    let count = text.chars().count();
    if count <= width {
        format!("{}{text}", " ".repeat(width - count))
    } else {
        fit(text, width, theme)
    }
}

/// Text broken into lines of at most `width` columns, at spaces where there are any. A word
/// longer than a line is broken where the line ends: nothing is dropped.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for word in paragraph.split(' ') {
            let mut word: Vec<char> = word.chars().collect();
            if word.is_empty() {
                continue;
            }
            // A word that fits on a line of its own starts one rather than being broken.
            if used > 0 && used + 1 + word.len() > width && word.len() <= width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            loop {
                let room = if used > 0 { width.saturating_sub(used + 1) } else { width };
                if word.len() <= room {
                    break;
                }
                if room == 0 {
                    lines.push(std::mem::take(&mut line));
                    used = 0;
                    continue;
                }
                // Longer than a whole line: the part that fits stays here, the rest goes on.
                if used > 0 {
                    line.push(' ');
                }
                line.extend(word.drain(..room));
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            if used > 0 {
                line.push(' ');
                used += 1;
            }
            used += word.len();
            line.extend(word);
        }
        lines.push(line);
    }
    lines
}

/// A number made short for a narrow column: 950, 18.2k, 7.9M, 1.2G. Exact below 10000.
pub fn short_number(n: u64) -> String {
    match n {
        n if n < 10_000 => n.to_string(),
        n if n < 1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        n if n < 1_000_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n => format!("{:.1}G", n as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_fitted_with_a_mark_and_wrapped_without_loss() {
        let t = Theme::default();
        assert_eq!(fit("abc", 5, &t), "abc  ");
        assert_eq!(fit("abcdef", 5, &t), "abcd…");
        assert_eq!(fit("abcdef", 5, &Theme { color: false, ascii: true }), "abcd~");
        assert_eq!(fit("abcdef", 0, &t), "");
        assert_eq!(fit_right("42", 5, &t), "   42");
        assert_eq!(fit_right("1234567", 5, &t), "1234…");
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(wrap("a\n\nb", 9), ["a", "", "b"]);
        let long = "x".repeat(25);
        for width in [1, 3, 9, 10, 24, 25, 26] {
            let lines = wrap(&format!("key {long} end"), width);
            assert!(lines.iter().all(|l| l.chars().count() <= width), "{width}: {lines:?}");
            assert_eq!(lines.concat().replace(' ', ""), format!("key{long}end"), "{width}: nothing is lost");
        }
        assert_eq!(short_number(9_999), "9999");
        assert_eq!(short_number(18_234), "18.2k");
        assert_eq!(short_number(7_924_000), "7.9M");
        assert_eq!(short_number(3_000_000_000), "3.0G");
    }

    #[test]
    fn no_colour_means_no_colour_and_ascii_means_ascii() {
        let env =
            |v: Option<&'static str>| move |name: &str| (name == "NO_COLOR").then(|| v.map(str::to_string)).flatten();
        assert!(Theme::from(false, false, &env(None)).color);
        assert!(Theme::from(false, false, &env(Some(""))).color, "an empty NO_COLOR is not set");
        assert!(!Theme::from(false, false, &env(Some("1"))).color);
        assert!(!Theme::from(true, false, &env(None)).color);
        let plain = Theme { color: false, ascii: true };
        for style in
            [plain.dim(), plain.accent(), plain.good(), plain.warn(), plain.bad(), plain.header(), plain.selected()]
        {
            assert_eq!((style.fg, style.bg), (None, None));
        }
        let all = [plain.marker(), plain.ellipsis(), plain.dot(), plain.sep(), plain.more_below(), plain.more_above()];
        assert!(all.iter().chain(plain.bars().iter()).all(|s| s.is_ascii()));
        let b = plain.borders();
        assert!([b.top_left, b.top_right, b.bottom_left, b.bottom_right, b.vertical_left, b.horizontal_top]
            .iter()
            .all(|s| s.is_ascii()));
    }
}
