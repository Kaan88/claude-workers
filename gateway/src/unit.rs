//! `model-gateway systemd-unit [OPTIONS]`: a systemd user unit that serves with these options.
//!
//! The options are checked as for serving (the key file is read, the bind rules apply), then put
//! into `ExecStart` as given, with the paths of `--key-file`, `--keys`, `--state-dir`, `--config`
//! `--claude` and `--codex` made absolute. The unit is only printed; installing it is left to the owner.
//!
//! With `--limits-in <file>` the limits among the options are not put on `ExecStart`: they are
//! written into that file (merged into it when it exists, every other line kept; readable by the
//! user alone) and `ExecStart` reads it with `--config <file>`. A limit changed while the gateway
//! runs and saved by a panel goes into the same file, and nothing on the command line overrides
//! it at the next start. `model-gateway gateway-conf` does the file's part alone (see
//! [`gateway_conf`]): what a service that runs today with limits as flags is moved over with.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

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

/// Takes `--limits-in <file>` (or, for `gateway-conf`, `--write <file>`) out of the arguments.
pub fn take_file(args: Vec<OsString>, flag: &str) -> Result<(Option<PathBuf>, Vec<OsString>), String> {
    let mut file = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == flag {
            let path = it.next().ok_or(format!("{flag} needs a file"))?;
            if file.replace(PathBuf::from(path)).is_some() {
                return Err(format!("{flag} may be given once"));
            }
        } else {
            rest.push(arg);
        }
    }
    Ok((file, rest))
}

/// Limits as `name = value` pairs, in their order.
pub type Pairs = Vec<(String, String)>;

/// The limits among the options as `name = value` pairs, and the options without them.
pub fn split_limits(given: &[OsString]) -> Result<(Pairs, Vec<OsString>), String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut rest = Vec::new();
    let mut it = given.iter();
    while let Some(arg) = it.next() {
        let flag = arg.to_str().ok_or("an argument is not valid text")?;
        if crate::config::LIMIT_FLAGS.contains(&flag) {
            let value = it.next().and_then(|v| v.to_str()).ok_or("an option has no value")?;
            let name = flag.trim_start_matches('-').to_string();
            // The last one counts, as on the command line.
            pairs.retain(|(n, _)| *n != name);
            pairs.push((name, value.to_string()));
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((pairs, rest))
}

/// The `--config` the options name, if any.
fn config_of(given: &[OsString]) -> Option<&OsString> {
    given.iter().position(|a| a == "--config").and_then(|i| given.get(i + 1))
}

/// `systemd-unit`: the unit's text; with `--limits-in <file>` among `given`, the limits written
/// into that file first and read from it by the unit (see the module's text).
pub fn unit_command(exe: &Path, given: &[OsString], config: &Config) -> Result<String, String> {
    let (file, given) = take_file(given.to_vec(), "--limits-in")?;
    let Some(file) = file else { return unit_text(exe, &given, config) };
    let file = std::path::absolute(&file).map_err(|_| "a path cannot be made absolute".to_string())?;
    let (pairs, mut rest) = split_limits(&given)?;
    match config_of(&rest) {
        Some(named) if std::path::absolute(Path::new(named)).ok().as_deref() != Some(file.as_path()) => {
            return Err("--limits-in and --config name different files; give the same file to both, or leave \
                        --config out"
                .into())
        }
        Some(_) => {}
        None => rest.extend([OsString::from("--config"), file.clone().into_os_string()]),
    }
    let text = unit_text(exe, &rest, config)?;
    crate::limits::save(&file, &pairs)?;
    let names: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    Ok(format!(
        "# The limits ({}) are in {}, which the unit reads with --config; a panel saves the limits it\n\
         # changes while the gateway runs into the same file, so they last after a restart.\n{text}",
        if names.is_empty() { "none given".to_string() } else { names.join(", ") },
        file.display()
    ))
}

/// `model-gateway gateway-conf [--write <file>] <options>`: the limits among the serving options
/// as config file lines. With `--write` they are merged into that file (made when missing,
/// every other line kept, readable by the user alone) and the options to serve with instead are
/// said: the same without the limits, with `--config <file>`.
pub fn gateway_conf(given: &[OsString]) -> Result<String, String> {
    let (file, given) = take_file(given.to_vec(), "--write")?;
    let (pairs, rest) = split_limits(&given)?;
    if pairs.is_empty() {
        return Err("no limit among the options: give the options the gateway serves with now, for example \
                    --max-runs 8 --run-timeout 10800"
            .into());
    }
    let Some(file) = file else {
        return Ok(pairs.iter().map(|(n, v)| format!("{n} = {v}\n")).collect());
    };
    let file = std::path::absolute(&file).map_err(|_| "a path cannot be made absolute".to_string())?;
    if config_of(&rest)
        .is_some_and(|named| std::path::absolute(Path::new(named)).ok().as_deref() != Some(file.as_path()))
    {
        return Err("--write and --config name different files".into());
    }
    crate::limits::save(&file, &pairs)?;
    let mut serve: Vec<String> = rest.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if config_of(&rest).is_none() {
        serve.push("--config".into());
        serve.push(file.display().to_string());
    }
    Ok(format!(
        "wrote {} limits to {}\nserve with these options instead (the limits now come from the file):\n  {}\n",
        pairs.len(),
        file.display(),
        serve.join(" ")
    ))
}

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
    if config.agy.as_ref().is_some_and(|agy| !agy.is_absolute()) {
        return Err("give --agy as an absolute path (a user unit's PATH does not reach ~/.local/bin)".into());
    }
    let exe = exe.to_str().ok_or("the path of model-gateway is not valid text")?;
    let mut exec = vec![quote(exe)?];
    let mut it = given.iter();
    while let Some(arg) = it.next() {
        let flag = arg.to_str().ok_or("an argument is not valid text")?;
        exec.push(quote(flag)?);
        if matches!(flag, "--key-file" | "--config" | "--claude" | "--codex" | "--agy" | "--keys" | "--state-dir") {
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
    fn limits_in_a_file_instead_of_flags() {
        let dir = std::env::temp_dir().join(format!("mg-unit-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gateway.conf");
        std::fs::write(&file, "# mine\nmax-runs = 2\n").unwrap();
        let claude = dir.join("claude");
        let given: Vec<OsString> = [
            "--port",
            "18090",
            "--claude",
            claude.to_str().unwrap(),
            "--max-runs",
            "8",
            "--run-timeout",
            "10800",
            "--max-runs",
            "6",
            "--limits-in",
            file.to_str().unwrap(),
        ]
        .map(OsString::from)
        .into();
        let state = |n: &str| (n == "XDG_STATE_HOME" || n == "LOCALAPPDATA").then(|| "/state".to_string());
        let Ok(Command::Unit(cfg, given)) = parse([vec![OsString::from("systemd-unit")], given].concat(), &state)
        else {
            panic!()
        };
        assert_eq!(cfg.limits.max_runs, 6, "the command line's last word");
        let text = unit_command(Path::new("/opt/model-gateway"), &given, &cfg).unwrap();
        let exec = text.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
        assert!(
            !exec.contains("--max-runs") && !exec.contains("--run-timeout") && !exec.contains("--limits-in"),
            "{exec}"
        );
        assert!(exec.contains("--config ") && exec.contains("gateway.conf"), "{exec}");
        assert!(text.starts_with("# The limits (run-timeout, max-runs) are in "), "{text}");
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(
            written.starts_with("# mine\nmax-runs = 6\n") && written.contains("run-timeout = 10800\n"),
            "{written}"
        );
        // Another --config than the file is refused before anything is written.
        let other: Vec<OsString> =
            ["--claude", claude.to_str().unwrap(), "--config", file.to_str().unwrap(), "--limits-in", "x.conf"]
                .map(OsString::from)
                .into();
        let Ok(Command::Unit(cfg, given)) = parse([vec![OsString::from("systemd-unit")], other].concat(), &state)
        else {
            panic!()
        };
        assert!(unit_command(Path::new("/opt/model-gateway"), &given, &cfg).unwrap_err().contains("different files"));
        assert!(!dir.join("x.conf").exists());

        // gateway-conf: the lines, then the same merged into a file, with the options to serve with.
        let flags: Vec<OsString> =
            ["--port", "18090", "--max-runs", "8", "--heartbeat", "20"].map(OsString::from).into();
        assert_eq!(gateway_conf(&flags).unwrap(), "max-runs = 8\nheartbeat = 20\n");
        let target = dir.join("new.conf");
        let with_write = [flags.clone(), vec!["--write".into(), target.clone().into_os_string()]].concat();
        let said = gateway_conf(&with_write).unwrap();
        assert!(said.contains("wrote 2 limits") && said.contains("--port 18090 --config "), "{said}");
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("max-runs = 8\n") && text.contains("heartbeat = 20\n"), "{text}");
        assert!(gateway_conf(&["--port".into(), "1".into()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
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
