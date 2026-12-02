//! What each tab shows.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::Frame;
use serde_json::Value;

use super::app::{
    n, s, via, Conn, Focus, Hits, ListId, Mode, GROUPS, KEYS, LOG, OVERVIEW, RUNS, SETTINGS, TUNNEL, USAGE,
};
use super::draw::{chip, col, flow, foot, list, panel, render, state_word, wrapped, Chip, Col, Ctx, List};
use super::theme::{short_number, wrap};
use crate::cloudflare::Rule;
use crate::ctl::{ago, duration};

pub fn draw(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    match c.app.tab {
        OVERVIEW => overview(f, area, c),
        RUNS => runs(f, area, c, hits),
        KEYS => keys(f, area, c, hits),
        USAGE => usage(f, area, c, hits),
        TUNNEL => tunnel(f, area, c, hits),
        SETTINGS => settings(f, area, c, hits),
        _ => log(f, area, c),
    }
}

/// What a tab that needs the gateway shows while none answers: what is the matter, what to do
/// about it, and that the panel goes on asking. Never an empty screen.
fn disconnected(f: &mut Frame, area: Rect, c: &Ctx, tab_note: &str) {
    let (app, theme) = (c.app, c.theme);
    let width = (area.width as usize).saturating_sub(4).max(1);
    let host = app.remote.as_deref();
    let (title, style, mut text): (&str, Style, Vec<String>) = match &app.conn {
        Conn::Connecting | Conn::Up => (
            "Connecting",
            theme.warn(),
            vec![match host {
                Some(host) => format!("Asking the gateway on {host} (through ssh) ..."),
                None => "Asking the gateway ...".to_string(),
            }],
        ),
        Conn::NotRunning(why) => (
            "The gateway is not running",
            theme.bad(),
            match host {
                Some(host) => vec![
                    format!("ssh reaches {host}, but no gateway answers there: {why}."),
                    format!(
                        "Start it on {host}, for example: systemctl --user start model-gateway . If it runs with \
                         another state directory, give the panel --remote-state-dir <that directory>."
                    ),
                ],
                None => vec![
                    format!("No gateway answers for the state directory {} ({why}).", c.info.state_dir),
                    "Start it: systemctl --user start model-gateway (as a service), or model-gateway --config \
                     ~/.config/model-gateway/gateway.conf in another terminal. If it runs with another state \
                     directory, start the panel with the same --state-dir."
                        .to_string(),
                ],
            },
        ),
        Conn::Unreachable(why) => (
            "The gateway's machine cannot be reached",
            theme.bad(),
            vec![why.trim_start_matches(crate::remote::PREFIX).to_string()],
        ),
        Conn::Refused(why) => (
            "The admin channel refused the panel",
            theme.bad(),
            vec![
                format!("Something is there, but it does not let this panel in: {why}."),
                "The panel must run as the same user as the gateway and with the same --state-dir: the channel's \
                 token is read from admin.json in that directory, which only that user may read."
                    .to_string(),
            ],
        ),
    };
    if !matches!(app.conn, Conn::Connecting | Conn::Up) {
        text.push(match host {
            Some(_) => {
                "The panel asks again by itself, with a growing wait between tries (up to 15 s) while ssh does not \
                        get through, and this screen fills in when the gateway answers."
                    .to_string()
            }
            None => "The panel asks again by itself every second, and this screen fills in when the gateway answers."
                .to_string(),
        });
    }
    if !tab_note.is_empty() {
        text.push(tab_note.to_string());
    }
    let mut lines = Vec::new();
    for (i, paragraph) in text.iter().enumerate() {
        if i > 0 {
            lines.push(Line::from(""));
        }
        lines.extend(wrapped(paragraph, width, if i == 0 { style } else { theme.plain() }));
    }
    render(f, area, Some(panel(theme, title.to_string(), false).border_style(style)), lines, theme);
}

fn files_note(c: &Ctx) -> &'static str {
    if c.app.remote.is_some() {
        ""
    } else {
        "Meanwhile the Keys tab (3) and the Usage tab (4) work from their files."
    }
}

fn join(v: &Value) -> String {
    v.as_object()
        .map(|m| m.iter().map(|(k, c)| format!("{k} {c}")).collect::<Vec<_>>().join(", "))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "none".to_string())
}

/// The activity line: one bar per status answer (about a second), the last ones that fit.
fn activity(c: &Ctx, width: usize) -> Line<'static> {
    let (app, theme) = (c.app, c.theme);
    let label = "activity ";
    let rates = match app.rates() {
        Some((requests, errors)) => format!("  {requests:.0} requests/min, {errors:.0} errors/min"),
        None => "  rates after a few seconds of watching".to_string(),
    };
    let room = width.saturating_sub(label.len() + rates.chars().count()).min(60);
    let values = app.activity(room);
    let top = values.iter().copied().max().unwrap_or(0).max(1);
    let bars = theme.bars();
    let graph: String = values
        .iter()
        .map(|v| if *v == 0 { bars[0] } else { bars[(1 + (*v * 6).div_ceil(top) as usize).min(7)] })
        .collect();
    Line::from(vec![
        Span::styled(label, theme.dim()),
        Span::styled(graph, theme.accent()),
        Span::styled(rates, theme.dim()),
    ])
}

/// The service's facts in groups, each group on as many lines as the width asks for.
fn service_lines(c: &Ctx, width: usize) -> Vec<Line<'static>> {
    let (app, theme) = (c.app, c.theme);
    let st = &app.status;
    let stats = &st["stats"];
    let warn_if = |count: u64, style: Style| if count > 0 { style } else { theme.plain() };
    let (word, style) = state_word(c);
    let mut groups: Vec<Vec<Chip>> = Vec::new();
    let state = if st["draining"] == true {
        format!("{} {word}: new runs are refused, follow-ups go on", theme.dot())
    } else {
        format!("{} {word}", theme.dot())
    };
    groups.push(vec![
        chip("", state, style),
        chip("version ", s(&st["version"]), theme.plain()),
        chip("pid ", n(&st["pid"]).to_string(), theme.plain()),
        chip("listen ", s(&st["listen"]), theme.accent()),
    ]);
    let (configured, on, public_runs, refused) = app.tunnel();
    let proxies: Vec<&str> =
        st["public"]["trusted_proxies"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    groups.push(match (configured, on) {
        (false, _) => {
            vec![chip("public access ", format!("not configured ({})", crate::public::NOT_CONFIGURED), theme.dim())]
        }
        (true, true) => vec![
            chip("public access ", "ON", theme.good().patch(theme.bold())),
            chip("through ", proxies.join(", "), theme.plain()),
            chip("public runs ", public_runs.to_string(), theme.plain()),
        ],
        (true, false) => vec![
            chip("public access ", "OFF", theme.bad()),
            chip("through ", proxies.join(", "), theme.plain()),
            chip("refused since the switch ", refused.to_string(), theme.plain()),
            chip("public runs still going ", public_runs.to_string(), warn_if(public_runs, theme.warn())),
        ],
    });
    let max = n(&st["slots"]["max"]);
    let used = max.saturating_sub(n(&st["slots"]["free"]));
    let waiting = n(&st["parked"]);
    let longest = app.runs().iter().filter_map(|r| r["parked_secs"].as_u64()).max();
    let locked = n(&st["locked_addresses"]);
    let keys = &st["keys"];
    groups.push(vec![
        chip(
            "runs ",
            format!("{used} of {max} in use"),
            if max > 0 && used >= max { theme.warn() } else { theme.plain() },
        ),
        chip(
            "waiting for tool results ",
            match longest {
                Some(longest) if waiting > 0 => format!("{waiting} (longest {})", duration(longest)),
                _ => waiting.to_string(),
            },
            warn_if(waiting, theme.warn()),
        ),
        chip("locked-out addresses ", locked.to_string(), warn_if(locked, theme.bad())),
        if keys["required"] == true {
            chip(
                "keys ",
                format!("required: {} named, {} unnamed", n(&keys["named_live"]), n(&keys["unnamed"])),
                theme.plain(),
            )
        } else {
            chip("keys ", "not asked (loopback only)", theme.warn())
        },
    ]);
    let errors: u64 = stats["errors"].as_object().map(|m| m.values().map(n).sum()).unwrap_or(0);
    groups.push(vec![
        chip("requests ", n(&stats["requests"]).to_string(), theme.plain()),
        chip("runs started ", n(&stats["runs_started"]).to_string(), theme.plain()),
        chip("busy (429) ", n(&stats["busy_429"]).to_string(), warn_if(n(&stats["busy_429"]), theme.warn())),
        if errors == 0 {
            chip("errors ", "none", theme.good())
        } else {
            chip("errors ", format!("{errors}: {}", join(&stats["errors"])), theme.bad())
        },
    ]);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(note) = app.version_note() {
        lines.extend(wrapped(&note, width, theme.warn()));
    }
    for group in groups {
        lines.extend(flow(group, width, theme));
    }
    lines.push(activity(c, width));
    lines
}

fn run_cols() -> Vec<Col> {
    vec![
        col("run", 8),
        col("age", 6).right(),
        col("waiting", 7).right(),
        col("via", 6),
        col("key", 8).flex(),
        col("model", 8).flex(),
        col("route", 9),
        col("protocol", 9).drop(1),
        col("tools", 5).right().drop(3),
        col("msgs", 5).right().drop(2),
    ]
}

fn run_row(c: &Ctx, r: &Value) -> Vec<(String, Style)> {
    let theme = c.theme;
    let public = r["public"] == true;
    let count = |name: &str| r[name].as_u64().map(|v| v.to_string()).unwrap_or_default();
    vec![
        (s(&r["id"]).to_string(), theme.dim()),
        (duration(n(&r["age_secs"])), theme.plain()),
        (
            r["parked_secs"].as_u64().map(duration).unwrap_or_else(|| "-".into()),
            if r["parked_secs"].is_u64() { theme.warn() } else { theme.dim() },
        ),
        (via(r).to_string(), if public { theme.accent() } else { theme.dim() }),
        (s(&r["key"]).to_string(), theme.plain()),
        (s(&r["model"]).to_string(), theme.plain()),
        (s(&r["route"]).to_string(), theme.dim()),
        (s(&r["protocol"]).to_string(), theme.dim()),
        (count("tools"), theme.dim()),
        (count("msgs"), theme.dim()),
    ]
}

fn overview(f: &mut Frame, area: Rect, c: &Ctx) {
    let (app, theme) = (c.app, c.theme);
    if !app.up() {
        return disconnected(f, area, c, files_note(c));
    }
    let width = (area.width as usize).saturating_sub(4).max(1);
    let service = service_lines(c, width);
    let stats = &app.status["stats"];
    // The counts have a place of their own when the window is tall; otherwise `s` shows them.
    let models: Vec<String> = stats["runs_by_model"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| format!("{} {}", s(&m["name"]), n(&m["runs"])))
        .collect();
    let counts = flow(
        vec![
            chip("why runs ended: ", join(&stats["run_ends"]), theme.plain()),
            chip("runs by model: ", if models.is_empty() { "none".into() } else { models.join(", ") }, theme.plain()),
        ],
        width,
        theme,
    );
    let tall = area.height >= 26;
    let service_rows = (service.len() as u16 + 2).min(area.height.saturating_sub(5).max(3));
    let counts_rows = if tall { counts.len() as u16 + 2 } else { 0 };
    let [top, middle, bottom] =
        Layout::vertical([Constraint::Length(service_rows), Constraint::Min(0), Constraint::Length(counts_rows)])
            .areas(area);
    render(f, top, Some(panel(theme, "Service".into(), false)), service, theme);
    let rows: Vec<Vec<(String, Style)>> = app.runs().iter().map(|r| run_row(c, r)).collect();
    let mut unused = Hits::default();
    list(
        f,
        middle,
        c,
        &mut unused,
        List {
            title: format!("Runs in progress ({})", rows.len()),
            focused: false,
            head: Vec::new(),
            cols: run_cols(),
            rows,
            selected: None,
            empty: "No run is in progress.".into(),
            more: " (2 Runs shows all)",
            id: None,
        },
    );
    if tall {
        render(f, bottom, Some(panel(theme, "Counts since the start".into(), false)), counts, theme);
    }
}

/// What a list's title says of its filter.
fn filter_note(filter: &str, shown: usize, all: usize, typing: bool) -> String {
    if typing {
        format!(", filter: {filter}_ ({shown} of {all})")
    } else if filter.is_empty() {
        String::new()
    } else {
        format!(", filter: {filter} ({shown} of {all}; esc clears)")
    }
}

fn runs(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let app = c.app;
    if !app.up() {
        return disconnected(f, area, c, "");
    }
    let view = app.runs_view();
    let all = app.runs().len();
    let typing = matches!(app.mode, Mode::Filter);
    let title = format!("Runs ({all}){}", filter_note(&app.runs_filter, view.len(), all, typing));
    list(
        f,
        area,
        c,
        hits,
        List {
            title,
            focused: false,
            head: Vec::new(),
            cols: run_cols(),
            rows: view.iter().map(|r| run_row(c, r)).collect(),
            selected: Some(app.run_sel),
            empty: if all == 0 {
                "No run is in progress.".into()
            } else {
                "No run matches the filter (esc clears it).".into()
            },
            more: "",
            id: Some(ListId::Runs),
        },
    );
}

fn keys(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    let width = (area.width as usize).saturating_sub(4).max(1);
    let st = &app.status;
    // Whose keys these are, and what the running gateway makes of them.
    let place = match (&app.remote, st["keys"]["file"].as_str()) {
        (Some(host), Some(file)) => format!("The keys file of the gateway on {host}: {file}"),
        (Some(host), None) => format!("The keys of the gateway on {host}"),
        (None, _) => format!("The keys file {}", c.info.keys_path),
    };
    let mut head = wrapped(&place, width, theme.dim());
    if app.up() && st["keys"]["file"].is_null() {
        head.extend(wrapped(
            "The running gateway was started without --keys and does not use a keys file.",
            width,
            theme.warn(),
        ));
    }
    if let Some(error) = &app.keys_error {
        head.extend(wrapped(&format!("The keys cannot be read: {error}"), width, theme.bad()));
    }
    if app.remote.is_some() && !app.up() {
        head.extend(wrapped(
            "No gateway answers: the keys of a gateway on another machine are read through it.",
            width,
            theme.bad(),
        ));
    }
    let view = app.keys_view();
    let all = app.keys.len();
    let typing = matches!(app.mode, Mode::Filter);
    let rows: Vec<Vec<(String, Style)>> = view
        .iter()
        .map(|k| {
            let state = k.state();
            let gone = state.starts_with("revoked") || state.starts_with("expired");
            let style = if gone { theme.dim() } else { theme.plain() };
            let state_style = if gone {
                theme.dim()
            } else if state == "live" {
                theme.good()
            } else {
                theme.warn()
            };
            vec![
                (k.id.clone(), theme.dim()),
                (k.label.clone(), style),
                (state, state_style),
                (crate::ctl::date(k.created), theme.dim()),
                (k.limits(), style),
            ]
        })
        .collect();
    list(
        f,
        area,
        c,
        hits,
        List {
            title: format!("Keys ({all}){}", filter_note(&app.keys_filter, view.len(), all, typing)),
            focused: false,
            head,
            cols: vec![
                col("id", 8),
                col("label", 12).flex(),
                col("state", 18),
                col("made", 10).drop(1),
                col("its own limits", 14).flex(),
            ],
            rows,
            selected: Some(app.key_sel),
            empty: if all == 0 {
                "No named keys yet. n makes one. A gateway uses the file when it is started with --keys <file>; a key \
                 without --max-runs may have half of the gateway's runs at once."
                    .into()
            } else {
                "No key matches the filter (esc clears it).".into()
            },
            more: "",
            id: Some(ListId::Keys),
        },
    );
}

fn usage(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    let (group, _) = GROUPS[app.group.min(GROUPS.len() - 1)];
    let from = match (app.usage_live, &app.remote) {
        (true, _) => "live",
        (false, None) => "from the usage file",
        (false, Some(_)) => "not known (no gateway answers)",
    };
    // Exact numbers where there is room for them, short ones (18.2k) where there is not; enter shows them exactly.
    let exact = area.width >= 110;
    let number = |v: &Value| if exact { n(v).to_string() } else { short_number(n(v)) };
    let rows: Vec<Vec<(String, Style)>> = app
        .usage_rows()
        .iter()
        .enumerate()
        .map(|(i, (name, counts))| {
            let errors = n(&counts["errors"]);
            let style = if i == 0 { theme.bold() } else { theme.plain() };
            vec![
                (name.clone(), style),
                (number(&counts["requests"]), style),
                (number(&counts["runs"]), style),
                (number(&counts["errors"]), if errors > 0 { theme.bad() } else { theme.dim() }),
                (number(&counts["input"]), style),
                (number(&counts["output"]), style),
                (number(&counts["cache_read"]), theme.dim()),
                (duration(n(&counts["millis"]) / 1000), style),
            ]
        })
        .collect();
    let w = if exact { 11 } else { 7 };
    list(
        f,
        area,
        c,
        hits,
        List {
            title: format!("Usage {group}, the last {} days (UTC), {from}", app.days),
            focused: false,
            head: Vec::new(),
            cols: vec![
                col(group, 12).flex(),
                col("requests", 8).right(),
                col("runs", 6).right(),
                col("errors", 6).right(),
                col("input", w).right(),
                col("output", w).right(),
                col("cached", w).right(),
                col("time", 7).right(),
            ],
            rows,
            selected: Some(app.usage_sel),
            empty: String::new(),
            more: "",
            id: Some(ListId::Usage),
        },
    );
}

/// The Tunnel tab's first panel: the public switch, and Cloudflare in a line or two.
fn tunnel_lines(c: &Ctx, width: usize) -> Vec<Line<'static>> {
    let (app, theme) = (c.app, c.theme);
    let mut lines = Vec::new();
    if app.up() {
        let (configured, on, runs, refused) = app.tunnel();
        let proxies: Vec<&str> = app.status["public"]["trusted_proxies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let chips = match (configured, on) {
            (false, _) => vec![chip(
                "public access ",
                format!("{}: the switch (p) would do nothing", crate::public::NOT_CONFIGURED),
                theme.dim(),
            )],
            (true, true) => vec![
                chip("public access ", "ON", theme.good().patch(theme.bold())),
                chip("requests through ", format!("{} are let in", proxies.join(", ")), theme.plain()),
                chip("public runs now ", runs.to_string(), theme.plain()),
            ],
            (true, false) => vec![
                chip("public access ", "OFF", theme.bad()),
                chip("requests through ", format!("{} are refused", proxies.join(", ")), theme.plain()),
                chip("refused since the switch ", refused.to_string(), theme.plain()),
                chip("public runs still going ", runs.to_string(), if runs > 0 { theme.warn() } else { theme.plain() }),
            ],
        };
        lines.extend(flow(chips, width, theme));
    } else {
        let (word, style) = state_word(c);
        lines.extend(flow(
            vec![chip("public access ", format!("not known: the gateway is {word}"), style)],
            width,
            theme,
        ));
    }
    match &app.cf_settings {
        None => lines.extend(flow(vec![chip("Cloudflare ", app.cf_note.clone(), theme.dim())], width, theme)),
        Some(settings) => {
            let state = match (&app.cf.snapshot, &app.cf.error, app.cf.busy) {
                (_, _, true) => chip("", "asking Cloudflare ...", theme.warn()),
                (Some(snapshot), ..) => match &snapshot.rule {
                    Rule::Edited { .. } => chip("", "the gateway's rule was changed by hand", theme.bad()),
                    _ => chip(
                        "blocked ",
                        format!(
                            "{}; {} other rule{} in the zone, never touched",
                            snapshot.nets().len(),
                            snapshot.others,
                            if snapshot.others == 1 { "" } else { "s" }
                        ),
                        theme.plain(),
                    ),
                },
                (None, Some(_), _) => chip("", "could not be read (see below; r reads again)", theme.bad()),
                (None, None, _) => chip("", "not read yet", theme.dim()),
            };
            lines.extend(flow(
                vec![
                    chip("Cloudflare ", format!("zone {} for {}", settings.zone, settings.host), theme.plain()),
                    state,
                ],
                width,
                theme,
            ));
        }
    }
    lines
}

fn tunnel(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    let width = (area.width as usize).saturating_sub(4).max(1);
    let head = tunnel_lines(c, width);
    let head_rows = (head.len() as u16 + 2).min(area.height.saturating_sub(8).max(3));
    let [top, rest] = Layout::vertical([Constraint::Length(head_rows), Constraint::Min(0)]).areas(area);
    render(f, top, Some(panel(theme, "Public access (through the tunnel)".into(), false)), head, theme);
    // Side by side where there is the width for it; otherwise the recent addresses above the blocked ones.
    let [recent_area, blocked_area] = if area.width >= 120 {
        Layout::horizontal([Constraint::Percentage(64), Constraint::Percentage(36)]).areas(rest)
    } else {
        Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(rest)
    };
    let typing = matches!(app.mode, Mode::Filter);
    // Recent addresses.
    let view = app.recent_view();
    let all = app.recent_all().len();
    let now = n(&app.recent["now"]);
    let rows: Vec<Vec<(String, Style)>> = view
        .iter()
        .map(|r| {
            let state = app.address_state(r);
            let key = s(&r["key"]);
            let let_in = r["denied"] == 0 && !["no key", "wrong key", "locked out", "public off"].contains(&key);
            vec![
                (s(&r["address"]).to_string(), theme.plain()),
                (n(&r["count"]).to_string(), theme.plain()),
                (n(&r["denied"]).to_string(), if n(&r["denied"]) > 0 { theme.warn() } else { theme.dim() }),
                (ago(now, n(&r["last"])), theme.plain()),
                (key.to_string(), if let_in { theme.plain() } else { theme.warn() }),
                (state.clone(), if state.is_empty() { theme.dim() } else { theme.bad() }),
            ]
        })
        .collect();
    let empty = match (&app.recent_error, app.up(), app.recent["configured"] == false) {
        (Some(error), ..) => error.clone(),
        (None, false, _) => "No gateway answers: the addresses are kept by the running gateway, in memory only.".into(),
        (None, true, true) => {
            format!("{}: no request is public, so there is nobody to show.", crate::public::NOT_CONFIGURED)
        }
        (None, true, false) if all > 0 => "No address matches the filter (esc clears it).".into(),
        (None, true, false) if app.recent.is_null() => "Asking the gateway ...".into(),
        (None, true, false) => "No public request has come through the trusted proxy since the gateway started.".into(),
    };
    let focus = app.focus;
    list(
        f,
        recent_area,
        c,
        hits,
        List {
            title: format!(
                "Recent public addresses ({all}; in memory only, the last {}){}",
                n(&app.recent["max"]).max(crate::recent::MAX as u64),
                if focus == Focus::Recent {
                    filter_note(&app.recent_filter, view.len(), all, typing)
                } else {
                    String::new()
                }
            ),
            focused: focus == Focus::Recent,
            head: Vec::new(),
            cols: vec![
                col("address", 15).flex(),
                col("requests", 8).right(),
                col("refused", 7).right(),
                col("last", 6).right(),
                col("key shown", 9).flex(),
                col("state", 14),
            ],
            rows,
            selected: Some(app.recent_sel),
            empty,
            more: "",
            id: Some(ListId::Recent),
        },
    );
    // Blocked at Cloudflare.
    let blocked = app.blocked_view();
    let all = app.cf.snapshot.as_ref().map(|s| s.nets().len()).unwrap_or(0);
    let inner = (blocked_area.width as usize).saturating_sub(4).max(1);
    let mut head: Vec<Line<'static>> = Vec::new();
    let mut empty = String::new();
    match (&app.cf_settings, &app.cf.snapshot, &app.cf.error) {
        (None, ..) => empty = format!("Blocking is not set up: {}", app.cf_note),
        (Some(_), Some(snapshot), _) => match &snapshot.rule {
            Rule::Edited { expression, why, .. } => {
                head.extend(wrapped(
                    &format!(
                        "The gateway's rule at Cloudflare was changed by hand and is not overwritten: {why}. Its \
                         expression: {expression} . Mend or delete it in the dashboard, or block an address (b, a): \
                         that replaces it, after asking twice."
                    ),
                    inner,
                    theme.bad(),
                ));
            }
            _ if all == 0 => empty = "No address is blocked at Cloudflare: the gateway has no rule there. b blocks the selected recent address, a one that you type.".into(),
            _ => empty = "No blocked address matches the filter (esc clears it).".into(),
        },
        (Some(_), None, Some(error)) => head.extend(wrapped(error, inner, theme.bad())),
        (Some(_), None, None) => empty = "Asking Cloudflare ...".into(),
    }
    let rows: Vec<Vec<(String, Style)>> = blocked
        .iter()
        .map(|net| {
            let seen = app
                .recent_all()
                .iter()
                .filter(|r| crate::cloudflare::Net::parse(s(&r["address"])).is_ok_and(|a| net.contains(&a)))
                .count();
            vec![
                (net.to_string(), theme.plain()),
                (if seen > 0 { format!("{seen} recent") } else { String::new() }, theme.dim()),
            ]
        })
        .collect();
    let rows = if head.is_empty() { rows } else { Vec::new() };
    let empty = if head.is_empty() { empty } else { String::new() };
    list(
        f,
        blocked_area,
        c,
        hits,
        List {
            title: format!(
                "Blocked at Cloudflare ({all}){}",
                if focus == Focus::Blocked {
                    filter_note(&app.blocked_filter, blocked.len(), all, typing)
                } else {
                    String::new()
                }
            ),
            focused: focus == Focus::Blocked,
            head,
            cols: vec![col("address or network", 18).flex(), col("seen here", 9).drop(1)],
            rows,
            selected: Some(app.blocked_sel),
            empty,
            more: "",
            id: Some(ListId::Blocked),
        },
    );
}

fn settings(f: &mut Frame, area: Rect, c: &Ctx, hits: &mut Hits) {
    let (app, theme) = (c.app, c.theme);
    if !app.up() {
        return disconnected(f, area, c, "The limits are changed in a running gateway.");
    }
    let st = &app.status;
    let [left, right] = if area.width >= 72 {
        Layout::horizontal([Constraint::Length(40), Constraint::Min(0)]).areas(area)
    } else {
        Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(area)
    };
    let rows: Vec<Vec<(String, Style)>> = app
        .live_limits()
        .into_iter()
        .map(|(name, value)| vec![(name, theme.accent()), (value, theme.bold())])
        .collect();
    list(
        f,
        left,
        c,
        hits,
        List {
            title: "Live limits (seconds for times)".into(),
            focused: false,
            head: Vec::new(),
            cols: vec![col("limit", 22).flex(), col("value", 8).flex()],
            rows,
            selected: Some(app.limit_sel),
            empty: "This gateway names no limit that can be changed while it runs.".into(),
            more: "",
            id: Some(ListId::Limits),
        },
    );
    let width = (right.width as usize).saturating_sub(4).max(1);
    let t = &app.selftest;
    let test = if app.selftest_running {
        chip("self-test ", "running, up to two minutes ...", theme.warn())
    } else if t.is_null() {
        chip("self-test ", "not run (t: text, T: with a tool round)", theme.dim())
    } else if t["pass"] == true {
        chip(
            "self-test ",
            format!("passed with {} in {} ms ({})", s(&t["model"]), n(&t["millis"]), s(&t["why"])),
            theme.good(),
        )
    } else {
        chip(
            "self-test ",
            format!("FAILED with {} in {} ms ({})", s(&t["model"]), n(&t["millis"]), s(&t["why"])),
            theme.bad(),
        )
    };
    let draining = st["draining"] == true;
    let groups = vec![
        vec![chip("new runs ", if draining { "refused (draining; d takes them again)" } else { "taken (d drains)" }, if draining { theme.warn() } else { theme.good() })],
        vec![chip("CLI ", s(&st["config"]["claude"]), theme.plain())],
        vec![chip("login ", s(&st["config"]["credential"]), theme.plain())],
        vec![chip("CLI version ", app.health["cli_version"].as_str().unwrap_or("not asked (v asks)").to_string(), theme.plain())],
        vec![test],
        vec![chip("keys file ", st["keys"]["file"].as_str().unwrap_or("none (no --keys)").to_string(), theme.plain())],
        vec![chip("state dir ", s(&st["state_dir"]), theme.plain())],
        vec![chip("", "i shows the whole config and how clients connect. The other limits (sizes, addresses, keys, lockout) need a restart.", theme.dim())],
    ];
    let mut lines = Vec::new();
    for group in groups {
        lines.extend(flow(group, width, theme));
    }
    let rows = right.height.saturating_sub(2) as usize;
    let block = panel(theme, "Gateway".into(), false);
    let cut = lines.len() > rows;
    lines.truncate(rows);
    let block = if cut { foot(block, theme, format!("{} more: i shows it all", theme.more_below())) } else { block };
    render(f, right, Some(block), lines, theme);
}

/// A log line's style: trouble stands out, a warning less so.
fn log_style(c: &Ctx, text: &str) -> Style {
    let lower = text.to_ascii_lowercase();
    if ["error", "failed", "refused", "locked out", "panicked"].iter().any(|w| lower.contains(w)) {
        c.theme.bad()
    } else if ["warn", " 429", "busy", "draining", "timeout", "timed out", "cancel"].iter().any(|w| lower.contains(w)) {
        c.theme.warn()
    } else {
        c.theme.plain()
    }
}

fn log(f: &mut Frame, area: Rect, c: &Ctx) {
    let (app, theme) = (c.app, c.theme);
    if !app.up() && app.logs.is_empty() {
        return disconnected(f, area, c, "The log comes from the running gateway (its last 1000 lines).");
    }
    let width = (area.width as usize).saturating_sub(4).max(1);
    let rows = area.height.saturating_sub(2) as usize;
    let view = app.log_view();
    let end = view.len().saturating_sub(app.log_back);
    // Long lines are wrapped, their later parts set in; the newest line shown is at the bottom.
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut first = end;
    while first > 0 && lines.len() < rows {
        first -= 1;
        let text = view[first];
        let style = log_style(c, text);
        let mut parts = Vec::new();
        for (i, part) in wrap(text, width.saturating_sub(2).max(1)).into_iter().enumerate() {
            if i == 0 {
                // The time is quiet, the rest in the line's own style.
                match part.split_once(' ') {
                    Some((time, rest)) => parts.push(Line::from(vec![
                        Span::styled(time.to_string(), theme.dim()),
                        Span::styled(format!(" {rest}"), style),
                    ])),
                    None => parts.push(Line::from(Span::styled(part, style))),
                }
            } else {
                parts.push(Line::from(Span::styled(format!("  {part}"), style)));
            }
        }
        parts.extend(lines);
        lines = parts;
    }
    // The oldest line shown may have more parts than there is room for: its end is what is kept.
    if lines.len() > rows {
        lines.drain(..lines.len() - rows);
    }
    let typing = matches!(app.mode, Mode::Filter);
    let all = app.logs.len();
    let place =
        if app.log_back == 0 { "following".to_string() } else { format!("{} lines up; f follows", app.log_back) };
    let title = format!("Log ({place}){}", filter_note(&app.log_filter, view.len(), all, typing));
    let mut notes = Vec::new();
    if first > 0 {
        notes.push(format!("{} {first} older", theme.more_above()));
    }
    if app.log_back > 0 {
        notes.push(format!("{} {} newer", theme.more_below(), app.log_back));
    }
    if view.is_empty() {
        let text = if all == 0 { "No log line yet." } else { "No log line matches the filter (esc clears it)." };
        lines = wrapped(text, width, theme.dim());
    }
    render(f, area, Some(foot(panel(theme, title, false), theme, notes.join("  "))), lines, theme);
}

// The tab numbers are used by the texts above; keep them in step with the tabs' order.
const _: () = assert!(KEYS == 2 && USAGE == 3 && RUNS == 1 && SETTINGS == 5 && TUNNEL == 4 && LOG == 6);
