use mdshared_app::fmt::{count, date};
use mdshared_ui::controls::button::{self, Kind};
use mdshared_ui::gfx::Painter;
use model_gateway::ctl::duration;
use model_gateway::panel::{DiagnosticEvent, Diagnostics, Slots};

use super::GAP;
use crate::app::{Act, App, Page};
use crate::ui::{self, Cell, Col, Level, Ui};

impl App {
    pub(super) fn diagnostics_page(&self, ui: &mut Ui, p: &mut Painter, x: f32, top: f32, w: f32) -> f32 {
        let pal = self.pal;
        let sub = format!("Gateway {} · A dash means unavailable.", self.target_words());
        let mut y = self.head(p, x, top, w, Page::Diagnostics.label(), &sub);
        let bw = button::width(p, "Refresh", Kind::Secondary);
        ui.button(p, x + w - bw, top + 2.0, "Refresh", Kind::Secondary, Some(Act::Refresh));
        let banner = self.state_banner(ui, p, x, y, w);
        if banner > 0.0 {
            return y + banner;
        }
        let Some(g) = self.running() else {
            return y + ui::notice(ui, p, x, y, w, Level::Plain, "No gateway status reported.", None);
        };
        let diagnostics = g.diagnostics.as_ref();
        if diagnostics.is_none() {
            let note = "This gateway reports basic status only. Update the gateway for full diagnostics.";
            y += ui::notice(ui, p, x, y, w, Level::Plain, note, None) + GAP;
        }
        y += self.tiles(p, x, y, w, &summary(&g.slots, diagnostics));

        let heading = format!("Counts since gateway start ({} ago)", duration(g.uptime_secs));
        y += ui::heading(p, &pal, x, y, &heading);
        let cols = [Col::fixed("Category", 138.0), Col::new("Reason", 4.0), Col::num("Count", 1.0)];
        let mut rows = Vec::new();
        for (label, counts) in [
            ("HTTP errors", Some(&g.errors)),
            ("Run ends", Some(&g.run_ends)),
            ("Run restarts", diagnostics.map(|d| &d.restarts)),
        ] {
            let Some(counts) = counts else { continue };
            if counts.is_empty() {
                rows.push(vec![Cell::Strong(label.into()), Cell::Muted("None reported".into())]);
            }
            for (i, (reason, n)) in counts.iter().enumerate() {
                let group = if i == 0 { label } else { "" };
                rows.push(vec![Cell::Strong(group.into()), Cell::Text(reason.clone()), Cell::Text(count(*n))]);
            }
        }
        y += ui::table(ui, p, x, y, w, &cols, rows, "No counts reported.");
        let Some(d) = diagnostics else { return y };

        y += GAP;
        y += ui::heading(p, &pal, x, y, "Recent events");
        let note = "Newest first, up to 32 events. One failure can appear as both an HTTP error and a run failure.";
        y += ui::para(p, x, y, w, note, 13.0, pal.muted) + 10.0;
        let cols = [Col::fixed("Time (UTC)", 108.0), Col::fixed("Event", 96.0), Col::new("Reason and details", 1.0)];
        let rows = d.recent.iter().map(event_row).collect();
        y + ui::table(ui, p, x, y, w, &cols, rows, "No recent errors or failed runs.")
    }
}

fn summary(slots: &Slots, diagnostics: Option<&Diagnostics>) -> [(&'static str, String, String, Level); 4] {
    let used = if slots.max == 0 { "—".into() } else { format!("{} of {}", slots.in_use, slots.max) };
    let level = if slots.max > 0 && slots.free == 0 { Level::Warn } else { Level::Plain };
    let peak = diagnostics.map_or_else(|| "—".into(), |d| count(d.peak_slots));
    let reuse = diagnostics.and_then(|d| d.cache_reuse_percent).map_or_else(|| "—".into(), |v| format!("{v:.1}%"));
    let rss = memory(diagnostics.and_then(|d| d.rss_bytes));
    let service = memory(diagnostics.and_then(|d| d.service_bytes));
    [
        ("Slots in use", used, format!("Peak since start: {peak}"), level),
        ("Cache reuse", reuse, "Input tokens since start".into(), Level::Plain),
        ("Gateway RSS", rss, "Excludes workers".into(), Level::Plain),
        ("Linux service memory", service, "Includes child processes".into(), Level::Plain),
    ]
}

fn memory(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else {
        return "—".into();
    };
    let mib = bytes as f64 / 1_048_576.0;
    if mib >= 1024.0 {
        format!("{:.2} GiB", mib / 1024.0)
    } else {
        format!("{mib:.1} MiB")
    }
}

fn event_row(event: &DiagnosticEvent) -> Vec<Cell> {
    let t = event.at;
    let time = format!("{:02}:{:02}:{:02}", t / 3600 % 24, t / 60 % 60, t % 60);
    let (kind, level, detail) = if let Some(status) = event.status {
        let level = if status >= 500 { Level::Bad } else { Level::Warn };
        (format!("HTTP {status}"), level, event.route.clone().unwrap_or_default())
    } else {
        let parts = [
            event.run_id.as_ref().map(|id| format!("Run {id}")),
            event.duration_secs.map(duration),
            event.model.clone(),
        ];
        ("Run failure".into(), Level::Bad, parts.into_iter().flatten().collect::<Vec<_>>().join(" · "))
    };
    vec![
        Cell::MonoDetail(time, date(t as i64, 0)),
        Cell::Chips(vec![(kind, level)]),
        Cell::MonoDetail(event.reason.clone(), detail),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_diagnostics_are_not_zeroes() {
        let slots = Slots { max: 8, in_use: 2, free: 6, ..Slots::default() };
        let old = summary(&slots, None);
        assert_eq!(old[0].1, "2 of 8");
        assert!(old[0].2.ends_with('—'));
        assert!(old[1..].iter().all(|tile| tile.1 == "—"));

        let mut data = Diagnostics {
            peak_slots: 4,
            claude_safety_stops: 0,
            cache_reuse_percent: None,
            rss_bytes: Some(10 * 1024 * 1024),
            service_bytes: None,
            restarts: Default::default(),
            recent: vec![],
        };
        let live = summary(&slots, Some(&data));
        assert_eq!(live[0].2, "Peak since start: 4");
        assert_eq!(live[1].1, "—");
        assert_eq!(live[2].1, "10.0 MiB");
        assert_eq!(live[3].1, "—");
        data.cache_reuse_percent = Some(0.0);
        assert_eq!(summary(&slots, Some(&data))[1].1, "0.0%");
    }

    #[test]
    fn recent_rows_show_utc_and_the_details_for_each_kind() {
        let http = DiagnosticEvent {
            at: 86_400 + 3661,
            reason: "not_found".into(),
            status: Some(404),
            route: Some("(other)".into()),
            run_id: None,
            duration_secs: None,
            model: None,
        };
        let row = event_row(&http);
        assert!(matches!(&row[0], Cell::MonoDetail(time, _) if time == "01:01:01"));
        assert!(matches!(&row[1], Cell::Chips(chips) if chips[0].0 == "HTTP 404"));
        assert!(matches!(&row[2], Cell::MonoDetail(reason, route) if reason == "not_found" && route == "(other)"));

        let run = DiagnosticEvent {
            at: http.at,
            reason: "timeout".into(),
            status: None,
            route: None,
            run_id: Some("12345678".into()),
            duration_secs: Some(42),
            model: Some("test-model".into()),
        };
        let row = event_row(&run);
        assert!(matches!(&row[2], Cell::MonoDetail(_, detail) if detail == "Run 12345678 · 42s · test-model"));
    }
}
