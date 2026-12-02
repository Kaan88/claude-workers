//! `model-gateway systemd-unit [OPTIONS]`: a systemd user unit that serves with these options.
//!
//! The options are checked as for serving (the key file is read, the bind rules apply), then put
//! into `ExecStart` as given, with the paths of `--key-file`, `--keys`, `--state-dir`, `--config`
//! `--claude` and `--codex` made absolute. The unit is only printed; installing it is left to the owner.

use std::ffi::OsString;
use std::path::Path;

use crate::config::Config;

/// One argument as systemd's `ExecStart` reads it: `%` and `$` doubled, quoted when needed.
pub fn quote(arg: &str) -> Result<String, String> {
    if arg.contains(['\n', '\r']) {
        return Err("an argument holds a line break, which a unit file cannot carry".into());
    }
    let escaped = arg.replace('%', "%%").replace('$', "$$");
    let plain = !escaped.is_empty() && escaped.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-:=,@+".contains(&b));
    Ok(if plain { escaped } else { format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\"")) })
}

fn absolute(path: &OsString) -> Result<String, String> {
    let path = std::path::absolute(Path::new(path)).map_err(|_| "a path cannot be made absolute".to_string())?;
    path.into_os_string().into_string().map_err(|_| "a path is not valid text".to_string())
}

/// What the unit says it is.
pub const DESCRIPTION: &str = "model-gateway: the Claude Code and Codex CLIs behind the OpenAI and Anthropic APIs";

/// The unit's text. `exe` is this program; `given` the options after `systemd-unit`.
pub fn unit_text(exe: &Path, given: &[OsString], config: &Config) -> Result<String, String> {
    if config.key_from_env {
        return Err("the key comes from MODEL_GATEWAY_KEY, which the unit would not carry; use --key-file".into());
    }
    if !config.claude.is_absolute() {
        return Err("give --claude as an absolute path (a user unit's PATH does not reach ~/.local/bin)".into());
    }
    if config.codex.as_ref().is_some_and(|codex| !codex.is_absolute()) {
        return Err("give --codex as an absolute path (a user unit's PATH does not reach ~/.local/bin)".into());
    }
    let exe = exe.to_str().ok_or("the path of model-gateway is not valid text")?;
    let mut exec = vec![quote(exe)?];
    let mut it = given.iter();
    while let Some(arg) = it.next() {
        let flag = arg.to_str().ok_or("an argument is not valid text")?;
        exec.push(quote(flag)?);
        if matches!(flag, "--key-file" | "--config" | "--claude" | "--codex" | "--keys" | "--state-dir") {
            let value = it.next().ok_or("an option has no value")?;
            exec.push(quote(&absolute(value)?)?);
        }
    }
    Ok(format!(
        "\
# model-gateway as a systemd user service. To install:
#   mkdir -p ~/.config/systemd/user
#   model-gateway systemd-unit <options> > ~/.config/systemd/user/model-gateway.service
#   systemctl --user daemon-reload && systemctl --user enable --now model-gateway
#   loginctl enable-linger \"$USER\"   # to run without a login session
[Unit]
Description={description}
After=network-online.target

[Service]
Type=exec
ExecStart={exec}
# Also covers an address that is not up yet at boot.
Restart=on-failure
RestartSec=5
# Every CLI run is a child of this service; stopping the service ends them all.
KillMode=control-group
TimeoutStopSec=30
NoNewPrivileges=yes
# ANTHROPIC_API_KEY=... may go in this file (chmod 600) instead of using the CLI's login.
EnvironmentFile=-%h/.config/model-gateway/env

[Install]
WantedBy=default.target
",
        description = DESCRIPTION,
        exec = exec.join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, Command};

    #[test]
    fn quotes_for_systemd() {
        assert_eq!(quote("--port").unwrap(), "--port");
        assert_eq!(quote("/opt/model gateway/x").unwrap(), "\"/opt/model gateway/x\"");
        assert_eq!(quote("50%$").unwrap(), "\"50%%$$\"");
        assert_eq!(quote("a\"b").unwrap(), "\"a\\\"b\"");
        assert_eq!(quote("").unwrap(), "\"\"");
        assert!(quote("a\nb").is_err());
    }

    #[test]
    fn writes_exec_start_from_the_options() {
        let claude = std::env::temp_dir().join("claude");
        let claude = claude.to_str().unwrap();
        let given: Vec<OsString> = ["--port", "18090", "--claude", claude, "--model", "x-1"].map(OsString::from).into();
        let state = |n: &str| (n == "XDG_STATE_HOME" || n == "LOCALAPPDATA").then(|| "/state".to_string());
        let Ok(Command::Serve(cfg)) = parse(given.clone(), &state) else { panic!() };
        let text = unit_text(Path::new("/opt/model-gateway"), &given, &cfg).unwrap();
        let exec = text.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
        assert!(exec.starts_with("ExecStart=/opt/model-gateway --port 18090 --claude "), "{exec}");
        assert!(exec.ends_with("--model x-1"), "{exec}");
        assert!(text.contains("WantedBy=default.target"));
        assert!(text.contains(&format!("Description={DESCRIPTION}\n")));
        assert!(text.contains("EnvironmentFile=-%h/.config/model-gateway/env\n"));

        let relative: Vec<OsString> = ["--claude", "claude"].map(OsString::from).into();
        let Ok(Command::Serve(cfg)) = parse(relative.clone(), &state) else { panic!() };
        assert!(unit_text(Path::new("/opt/model-gateway"), &relative, &cfg).is_err());

        let key = "0123456789abcdef0123456789abcdef";
        let env = |name: &str| if name == "MODEL_GATEWAY_KEY" { Some(key.to_string()) } else { state(name) };
        let Ok(Command::Serve(cfg)) = parse(given.clone(), &env) else { panic!() };
        let err = unit_text(Path::new("/opt/model-gateway"), &given, &cfg).unwrap_err();
        assert!(!err.contains(key));
    }
}
