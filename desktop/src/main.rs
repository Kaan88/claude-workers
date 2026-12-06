//! Claude Workers can also operate the gateway named by this computer's operator settings
//! (`%APPDATA%\model-gateway\operator.conf`, shared with the command line).

#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::time::Instant;

use mdshared_ui::host::{self, Config};
use mdshared_ui::platform;
use mdshared_ui::theme::{DARK, LIGHT};
use model_gateway_desktop::app::{App, Page};
use model_gateway_desktop::conf;
use model_gateway_desktop::window::Window;

fn main() {
    let env = |name: &str| std::env::var(name).ok();
    let path = conf::default_path(&env).unwrap_or_else(|| PathBuf::from("operator.conf"));
    let dark = platform::system_is_dark();
    let mut app = App::new(path, if dark { DARK } else { LIGHT }, Instant::now());
    app.show(Page::Bridge);
    let config = Config::new("Claude Workers")
        .size(1180.0, 780.0)
        .min_size(880.0, 560.0)
        .app_id("ClaudeWorkers.Desktop")
        .dark(dark)
        .background_from_env();
    if host::run(config, Window::new(app)).is_err() {
        std::process::exit(1);
    }
}
