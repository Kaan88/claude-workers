//! `model-gateway tui`: the operator's panel.
//!
//! It talks to a running gateway only over the admin channel (the same one `status` uses; with
//! `--remote` the same channel of a gateway on another machine, through ssh) and works on this
//! machine's keys and usage files directly, so the Keys and Usage tabs work when no gateway
//! runs. Nothing it shows holds content: runs are named by id, model, route and key label, and
//! a new key is shown once, in a popup that only enter or esc closes (and not in its first
//! moment, so a key that was already on its way to the terminal cannot close it), and is dropped
//! when the popup closes. Everything that changes something, costs a model call, makes a key or
//! changes Cloudflare asks first, in a sentence that says what will happen, and only `y` does it.
//!
//! The parts:
//! - `app`: the state and what a key, a click or an answer does to it. No terminal, no drawing.
//! - `work`: the calls to the gateway, the keys file and Cloudflare. They run on short-lived
//!   threads and come back as replies, so the screen never waits.
//! - `draw` and `tabs`: drawing, from the state alone. `theme`: colours and symbols, and the
//!   modes without them.
//! - here: the terminal and the loop that ties them together.

pub mod app;
pub mod draw;
pub mod tabs;
pub mod theme;
pub mod work;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use ratatui::crossterm::execute;

use crate::cloudflare;
use crate::ctl::Opts;
use app::{App, Hits, Key, Mouse};
use theme::Theme;
use work::{Backend, Reply};

fn map_key(code: KeyCode, modifiers: KeyModifiers) -> Option<Key> {
    Some(match code {
        KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => Key::Quit,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        _ => return None,
    })
}

fn map_mouse(kind: MouseEventKind, column: u16, row: u16) -> Option<Mouse> {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => Some(Mouse::Click(column, row)),
        MouseEventKind::ScrollUp => Some(Mouse::WheelUp(column, row)),
        MouseEventKind::ScrollDown => Some(Mouse::WheelDown(column, row)),
        _ => None,
    }
}

/// Gives the terminal back when the panel ends, however it ends: the mouse to the terminal,
/// the screen and the keyboard as they were.
struct Screen {
    mouse: bool,
}

impl Screen {
    fn set_mouse(&mut self, on: bool) {
        if on == self.mouse {
            return;
        }
        let done = if on {
            execute!(std::io::stdout(), EnableMouseCapture)
        } else {
            execute!(std::io::stdout(), DisableMouseCapture)
        };
        // A terminal that cannot report the mouse is no trouble: the keyboard does everything.
        if done.is_ok() {
            self.mouse = on;
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.set_mouse(false);
        ratatui::restore();
    }
}

/// Runs the panel until the operator quits.
pub fn run(o: &Opts) -> Result<String, String> {
    if !o.words.is_empty() {
        return Err("tui takes options only (see --help)".into());
    }
    let env = |name: &str| std::env::var(name).ok();
    let theme = Theme::from(o.no_color, o.ascii, &env);
    let remote = o.remote_target()?;
    if remote.is_some() && o.keys.is_some() {
        return Err(
            "--keys names a file on this machine; with --remote the far gateway works on its own keys file".into()
        );
    }
    let explicit_keys = o.keys.is_some();
    let (state_dir, keys_path) = match &remote {
        Some(_) => (None, PathBuf::new()),
        None => (Some(o.state_dir()?), o.keys_path()?),
    };
    // Blocking at Cloudflare is an extra: when it is not set up, or set up wrongly, the panel
    // says so on the Tunnel tab and everything else works.
    let (cf_settings, cf_note) = match cloudflare::settings(o, &env) {
        Ok(Some(settings)) => (Some(settings), String::new()),
        Ok(None) => (None, cloudflare::HOW_TO_ENABLE.to_string()),
        Err(e) => (None, e),
    };
    let link = Arc::new(o.link()?);
    // A machine that ssh cannot get into is said here, in plain words, while the terminal is
    // still the shell's: ssh must not ask, and the panel cannot answer for it.
    if let Some(host) = link.host() {
        eprintln!("model-gateway: connecting to {host} through ssh ...");
        link.connect()?;
    }
    let mut backend = Backend {
        link: link.clone(),
        state_dir: state_dir.clone(),
        keys_path,
        cloudflare: cf_settings.clone(),
        transport: Arc::new(cloudflare::Curl::default()),
    };
    let mut app = App { remote: link.host().map(str::to_string), cf_settings, cf_note, ..App::default() };
    let mut info = draw::Info {
        state_dir: state_dir.map(|d| d.display().to_string()).unwrap_or_default(),
        keys_path: backend.keys_path.display().to_string(),
    };
    let (tx, rx) = mpsc::channel::<Reply>();
    let mut terminal = ratatui::try_init().map_err(|_| "cannot open the terminal".to_string())?;
    let mut screen = Screen { mouse: false };
    let mut hits = Hits::default();
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    let mut last_slow = Instant::now() - Duration::from_secs(60);
    let result = loop {
        if !explicit_keys && !backend.remote() {
            // Manage the file the running gateway uses.
            if let Some(file) = app.status["keys"]["file"].as_str() {
                backend.keys_path = PathBuf::from(file);
                info.keys_path = file.to_string();
            }
        }
        let mut jobs = Vec::new();
        if last_poll.elapsed() >= Duration::from_secs(1) {
            let slow = last_slow.elapsed() >= Duration::from_secs(10);
            if slow {
                last_slow = Instant::now();
            }
            last_poll = Instant::now();
            jobs.extend(app.poll(slow));
        }
        while let Ok(reply) = rx.try_recv() {
            jobs.extend(app.apply(reply));
        }
        // While a new key is shown the mouse belongs to the terminal, so the key can be marked.
        screen.set_mouse(!o.no_mouse && app.mouse_wanted());
        // Only what changed is written to the terminal, so nothing flickers.
        if terminal.draw(|f| draw::draw(f, &app, &info, &theme, &mut hits)).is_err() {
            break Err("cannot draw on the terminal".to_string());
        }
        match event::poll(Duration::from_millis(150)) {
            Ok(true) => {
                // Everything that has come in by now, so a turned wheel does not lag behind.
                loop {
                    match event::read() {
                        // Windows also reports releases.
                        Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                            if let Some(key) = map_key(k.code, k.modifiers) {
                                jobs.extend(app.on_key(key));
                            }
                        }
                        Ok(Event::Mouse(m)) => {
                            if let Some(mouse) = map_mouse(m.kind, m.column, m.row) {
                                jobs.extend(app.on_mouse(mouse, &hits));
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    if !matches!(event::poll(Duration::ZERO), Ok(true)) {
                        break;
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break Err("cannot read the terminal".to_string()),
        }
        for job in jobs {
            let (tx, backend) = (tx.clone(), backend.clone());
            std::thread::spawn(move || {
                let _ = tx.send(work::work(&backend, job));
            });
        }
        if app.quit {
            break Ok(String::new());
        }
    };
    drop(screen);
    // The ssh session of a remote gateway ends with the panel.
    link.close();
    result
}
