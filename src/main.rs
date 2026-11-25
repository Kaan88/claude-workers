#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::ExitCode;

use kweb_bridge::config::{self, Command, HELP};
use kweb_bridge::{log, secret, server, unit};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let env = |name: &str| std::env::var(name).ok();
    match config::parse(args, &env) {
        Ok(Command::Help) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            println!("kweb-bridge {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Command::Unit(config, given)) => {
            let exe = std::env::current_exe().ok().and_then(|p| std::path::absolute(p).ok());
            let Some(exe) = exe else {
                eprintln!("kweb-bridge: cannot find the path of this program");
                return ExitCode::FAILURE;
            };
            match unit::unit_text(&exe, &given, &config) {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("kweb-bridge: {message}");
                    ExitCode::from(2)
                }
            }
        }
        Ok(Command::Check(config)) => {
            print!("{}", kweb_bridge::ctl::check_text(&config));
            ExitCode::SUCCESS
        }
        Ok(Command::Ctl(sub, args)) => kweb_bridge::ctl::run(&sub, args),
        Ok(Command::Keygen) => match secret::random_hex(32) {
            Ok(key) => {
                println!("{key}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("kweb-bridge: {e}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Serve(config)) => {
            let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(_) => {
                    log::line(format_args!("kweb-bridge: cannot start the async runtime"));
                    return ExitCode::FAILURE;
                }
            };
            match runtime.block_on(server::run(*config)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    log::line(format_args!("kweb-bridge: {message}"));
                    ExitCode::FAILURE
                }
            }
        }
        Err(message) => {
            eprintln!("kweb-bridge: {message}");
            ExitCode::from(2)
        }
    }
}
