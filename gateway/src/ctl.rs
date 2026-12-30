//! The operator's commands: `model-gateway status`, `usage`, `keys ...`, `public`, `recent`,
//! `blocked`, `block`, `unblock`, `allowed`, `allow`, `disallow`, `access`, `web`, `admin-stdio`
//! and `migrate`.
//!
//! `status` asks the running gateway over the admin channel (with `--remote`, the gateway of
//! another machine, through ssh: see `remote`). `blocked`, `block`, `unblock`, `allowed`,
//! `allow` and `disallow` talk to Cloudflare from this process (see `cloudflare`); the gateway
//! has no part in them. `keys` works on the keys file directly (a running gateway reads it again within seconds, and is asked to at once when it
//! answers), so keys can be made before the gateway first starts. `usage` asks the running
//! gateway and reads the usage file when none runs.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{json, Value};

use crate::admin::Client;
use crate::config::{default_keys_path, default_state_dir};
use crate::keys::{self, KeyFile, KeyOptions, KeyRecord, ROUTES};
use crate::usage::History;

/// The options every operator command takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opts {
    pub key_mode: Option<keys::KeyMode>,
    pub state_dir: Option<PathBuf>,
    pub keys: Option<PathBuf>,
    pub json: bool,
    /// `public off --cancel`: also end the runs that came in public.
    pub cancel: bool,
    pub days: Option<usize>,
    pub expires_days: Option<u64>,
    pub max_runs: Option<usize>,
    pub models: Option<Vec<String>>,
    pub routes: Option<Vec<String>>,
    /// `keys set`: the key limits taken away (`--max-runs default`, `--models all`,
    /// `--routes all`, `--expires never`), by option name without the dashes.
    pub unset: Vec<String>,
    /// The words that are not options (a keys subcommand and its label).
    pub words: Vec<String>,
    /// `--remote [user@]host`: the gateway is on another machine, reached through ssh (see `remote`).
    pub remote: Option<String>,
    pub remote_command: Option<String>,
    pub remote_state_dir: Option<String>,
    pub ssh_options: Vec<String>,
    pub ssh_program: Option<PathBuf>,
    /// `--local`: this machine's gateway after all, whatever the config file says.
    pub local: bool,
    /// `block` and `unblock`: do not ask.
    pub yes: bool,
    /// `limits set`: also save the live limits to the gateway's config file.
    pub save: bool,
    /// `block`: replace the gateway's rule at Cloudflare when someone changed it by hand.
    pub overwrite: bool,
    /// Where the Cloudflare API token is read from, the zone, the gateway's public hostname,
    /// and (for tests) another base URL than Cloudflare's.
    pub cf_token_file: Option<PathBuf>,
    pub cf_zone: Option<String>,
    pub cf_host: Option<String>,
    pub cf_api: Option<String>,
    /// The Cloudflare account, for the Access view (`model-gateway access`).
    pub cf_account: Option<String>,
    /// `access policies`: the Access application to change, by name or id.
    pub app: Option<String>,
    /// The folder of the operator's config file (the one named with `--config`, or the default
    /// one): where backups of what is changed at Cloudflare Access go. Not an option.
    pub operator_dir: Option<PathBuf>,
    /// The words and options as given on the command line, without the config file's (for
    /// `web systemd-unit`, which puts them into the unit). Not an option.
    pub given: Vec<String>,
    /// `web`: the address and port to listen on, whether every address (or a public one) may be
    /// meant, the host names it may be reached by, and how long a session lives without use and
    /// in all, in seconds.
    pub listen: Option<String>,
    pub listen_any: bool,
    pub allow_hosts: Vec<String>,
    pub session_idle: Option<u64>,
    pub session_most: Option<u64>,
}

fn list_of(v: String) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

pub fn parse_opts(args: Vec<OsString>) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let arg = arg.into_string().map_err(|_| "an argument is not valid text".to_string())?;
        let mut value = |name: &str| -> Result<String, String> {
            it.next().and_then(|v| v.into_string().ok()).ok_or(format!("{name} needs a value"))
        };
        let number = |v: String, name: &str| v.parse::<u64>().map_err(|_| format!("{name} must be a number"));
        match arg.as_str() {
            "--state-dir" => o.state_dir = Some(PathBuf::from(value("--state-dir")?)),
            "--keys" => o.keys = Some(PathBuf::from(value("--keys")?)),
            "--json" => o.json = true,
            "--cancel" => o.cancel = true,
            "--days" => o.days = Some(number(value("--days")?, "--days")?.clamp(1, 400) as usize),
            "--expires" => {
                let v = value("--expires")?;
                if v == "never" {
                    o.unset.push("expires".into());
                    continue;
                }
                let days = number(v, "--expires")?;
                if !(1..=3650).contains(&days) {
                    return Err("--expires is 1 to 3650 days".into());
                }
                o.expires_days = Some(days);
            }
            "--max-runs" => {
                let v = value("--max-runs")?;
                if v == "default" {
                    o.unset.push("max-runs".into());
                    continue;
                }
                let runs = number(v, "--max-runs")?;
                if !(1..=1024).contains(&runs) {
                    return Err("--max-runs is 1 to 1024".into());
                }
                o.max_runs = Some(runs as usize);
            }
            "--claude-mode" => {
                o.key_mode = Some(
                    serde_json::from_value(json!(value("--claude-mode")?))
                        .map_err(|_| "--claude-mode is inherit, cli or json")?,
                );
            }
            "--models" => match value("--models")?.as_str() {
                "all" => o.unset.push("models".into()),
                v => o.models = Some(list_of(v.to_string())),
            },
            "--routes" => match value("--routes")?.as_str() {
                "all" => o.unset.push("routes".into()),
                v => o.routes = Some(list_of(v.to_string())),
            },
            "--remote" => o.remote = Some(value("--remote")?),
            "--remote-command" => o.remote_command = Some(value("--remote-command")?),
            "--remote-state-dir" => o.remote_state_dir = Some(value("--remote-state-dir")?),
            "--ssh-option" => o.ssh_options.push(value("--ssh-option")?),
            "--ssh-program" => o.ssh_program = Some(PathBuf::from(value("--ssh-program")?)),
            "--local" => o.local = true,
            "--yes" => o.yes = true,
            "--save" => o.save = true,
            "--overwrite" => o.overwrite = true,
            "--cloudflare-token-file" => o.cf_token_file = Some(PathBuf::from(value("--cloudflare-token-file")?)),
            "--cloudflare-zone" => o.cf_zone = Some(value("--cloudflare-zone")?),
            "--cloudflare-host" => o.cf_host = Some(value("--cloudflare-host")?),
            "--cloudflare-api" => o.cf_api = Some(value("--cloudflare-api")?),
            "--cloudflare-account" => o.cf_account = Some(value("--cloudflare-account")?),
            "--app" => o.app = Some(value("--app")?),
            "--listen" => o.listen = Some(value("--listen")?),
            "--listen-any" => o.listen_any = true,
            "--allow-host" => o.allow_hosts.push(value("--allow-host")?),
            "--session-idle" => o.session_idle = Some(number(value("--session-idle")?, "--session-idle")?.max(1)),
            "--session-max" => o.session_most = Some(number(value("--session-max")?, "--session-max")?.max(1)),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag} (see --help)")),
            word => o.words.push(word.to_string()),
        }
    }
    if o.local {
        o.remote = None;
    }
    Ok(o)
}

/// The names an operator's config file may hold: the options that say where the gateway is and
/// where Cloudflare is, never one that does something.
const CONFIG_NAMES: [&str; 12] = [
    "state-dir",
    "keys",
    "remote",
    "remote-command",
    "remote-state-dir",
    "ssh-option",
    "ssh-program",
    "cloudflare-token-file",
    "cloudflare-zone",
    "cloudflare-host",
    "cloudflare-api",
    "cloudflare-account",
];
/// What the terminal panel took, which is gone: still read, so that a file written for it keeps
/// working, and left aside.
const CONFIG_GONE: [&str; 3] = ["no-color", "ascii", "no-mouse"];

/// Where the operator's config file is when `--config` names none: `operator.conf` beside the
/// keys file (`~/.config/model-gateway/operator.conf`, `%APPDATA%\model-gateway\operator.conf`).
pub fn default_operator_config(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    default_keys_path(env).map(|keys| keys.with_file_name("operator.conf"))
}

/// The operator's config file as arguments, in its order: one `name = value` per line, the long
/// option names without the dashes, `#` for a comment line. Errors name the line, never its text.
pub fn read_operator_config(path: &std::path::Path) -> Result<Vec<OsString>, String> {
    let what = format!("the operator config file {}", path.display());
    let meta = std::fs::metadata(path).map_err(|_| format!("{what} cannot be read"))?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Err(format!("{what} is not a file of at most 64 KiB"));
    }
    let text = std::fs::read_to_string(path).map_err(|_| format!("{what} cannot be read (is it UTF-8?)"))?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let n = n + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(format!("line {n} of {what} is not `name = value`"));
        };
        let (name, value) = (name.trim(), value.trim());
        if CONFIG_GONE.contains(&name) {
            continue;
        } else if CONFIG_NAMES.contains(&name) && !value.is_empty() {
            out.push(OsString::from(format!("--{name}")));
            out.push(OsString::from(value));
        } else if CONFIG_NAMES.contains(&name) {
            return Err(format!("line {n} of {what} has no value"));
        } else {
            return Err(format!(
                "line {n} of {what} names something that cannot be set there (it takes: {})",
                CONFIG_NAMES.join(", ")
            ));
        }
    }
    Ok(out)
}

/// The folder of the operator's config file: the one `--config` names, or the default one.
pub fn operator_dir(args: &[OsString], env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let named = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let file = named.or_else(|| default_operator_config(env))?;
    let file = std::path::absolute(&file).unwrap_or(file);
    file.parent().map(std::path::Path::to_path_buf)
}

/// The arguments of an operator command with the config file's in front of them, so that the
/// command line comes after and wins. `--config <file>` names the file; without it the default
/// one is read when it is there.
pub fn with_config(args: Vec<OsString>, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<OsString>, String> {
    let mut named: Option<PathBuf> = None;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--config" {
            let path = it.next().ok_or("--config needs a value")?;
            if named.replace(PathBuf::from(path)).is_some() {
                return Err("--config may be given once".into());
            }
        } else {
            rest.push(arg);
        }
    }
    let file = match named {
        Some(path) => Some(path),
        None => default_operator_config(env).filter(|path| path.is_file()),
    };
    let mut all = match file {
        Some(path) => read_operator_config(&path)?,
        None => Vec::new(),
    };
    all.extend(rest);
    Ok(all)
}

impl Opts {
    /// The gateway this command talks to: the one named with `--remote`, or this machine's.
    pub fn link(&self) -> Result<crate::remote::Link, String> {
        match self.remote_target()? {
            Some(remote) => Ok(crate::remote::Link::remote(remote)),
            None => Ok(crate::remote::Link::local(&self.state_dir()?)),
        }
    }

    /// The remote gateway, when one is named; its options are a mistake without it.
    pub fn remote_target(&self) -> Result<Option<crate::remote::Remote>, String> {
        let Some(host) = &self.remote else {
            let alone = [
                ("--remote-command", self.remote_command.is_some()),
                ("--remote-state-dir", self.remote_state_dir.is_some()),
            ];
            return match alone.iter().find(|(_, given)| *given && !self.local) {
                Some((flag, _)) => Err(format!("{flag} goes with --remote")),
                None => Ok(None),
            };
        };
        let remote = crate::remote::Remote {
            host: host.clone(),
            command: self.remote_command.clone(),
            state_dir: self.remote_state_dir.clone(),
            options: self.ssh_options.clone(),
            program: self.ssh_program.clone(),
        };
        // Refused here, before anything is started, when it is not plain.
        remote.ssh_args()?;
        Ok(Some(remote))
    }

    pub fn state_dir(&self) -> Result<PathBuf, String> {
        let env = |name: &str| std::env::var(name).ok();
        self.state_dir.clone().or_else(|| default_state_dir(&env)).ok_or("give --state-dir".into())
    }

    pub fn keys_path(&self) -> Result<PathBuf, String> {
        let env = |name: &str| std::env::var(name).ok();
        self.keys.clone().or_else(|| default_keys_path(&env)).ok_or("give --keys".into())
    }
}

/// Runs an operator command; what it prints goes to standard output, errors to standard error.
pub fn run(sub: &str, args: Vec<OsString>) -> ExitCode {
    // `migrate` has options of its own (see `migrate`).
    let migrate = (sub == "migrate").then(|| crate::migrate::command(args.clone()));
    let result = migrate.unwrap_or_else(|| {
        let env = |name: &str| std::env::var(name).ok();
        // The far end of `--remote` is always this machine's gateway: no config file sends it on.
        let dir = operator_dir(&args, &env);
        let given: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let args = if sub == "admin-stdio" { Ok(args) } else { with_config(args, &env) };
        use crate::cloudflare::{Curl, List};
        let opts = args.and_then(parse_opts).map(|o| Opts { operator_dir: dir, given, ..o });
        opts.and_then(|o| match sub {
            "status" => status(&o),
            "usage" => usage(&o),
            "keys" => keys(&o),
            "limits" => limits(&o),
            "public" => public(&o),
            "recent" => recent(&o),
            "blocked" => listed(&o, List::Block, &Curl::default()),
            "block" => change_list(&o, List::Block, true, &Curl::default()),
            "unblock" => change_list(&o, List::Block, false, &Curl::default()),
            "allowed" => listed(&o, List::Allow, &Curl::default()),
            "allow" => change_list(&o, List::Allow, true, &Curl::default()),
            "disallow" => change_list(&o, List::Allow, false, &Curl::default()),
            "access" => access(&o, &Curl::default()),
            "web" => crate::web::run(&o),
            "admin-stdio" => admin_stdio(&o),
            _ => Err("unknown command".into()),
        })
    });
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("model-gateway: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `model-gateway check`: the config the options make, with no secret in it.
pub fn check_text(c: &crate::config::Config) -> String {
    let l = &c.limits;
    let credential = match &c.credential {
        Some(crate::config::Credential::ApiKey(_)) => "ANTHROPIC_API_KEY given to the gateway",
        Some(crate::config::Credential::OauthToken(_)) => "CLAUDE_CODE_OAUTH_TOKEN given to the gateway",
        None => "the CLI's own login of this user",
    };
    let keys = match (&c.keys_path, c.keys.len()) {
        (None, 0) => "none (loopback only)".to_string(),
        (path, n) => format!(
            "{n} unnamed{}",
            path.as_ref().map(|p| format!(", named keys from {}", p.display())).unwrap_or_default()
        ),
    };
    format!(
        "The options are valid.\n\
         listen        http://{}:{}/v1 (MCP on 127.0.0.1:{})\n\
         keys          {keys}\n\
         state dir     {}\n\
         claude        {}\n\
         login         {credential}\n\
         codex         {}\n\
         agy           {}\n\
         models        {}\n\
         legacy effort {}\n\
         cors          {}\n\
         proxies       {}\n\
         limits        max-runs {} max-body {} max-messages {} max-tools {} max-calls {} max-rounds {}\n\
         \x20             max-system {} max-schema {} max-images {} output-tokens {} ignore-max-tokens-from {}\n\
         \x20             followup-timeout {}s session-idle-timeout {}s codex-session-idle-timeout {}s agy-session-idle-timeout {}s run-timeout {}s heartbeat {}s auth-failures {} lockout {}s\n\
         client note   {}\n\
         claude-mode   {}\n\
         thinking      {}\n",
        c.host,
        c.port,
        if c.mcp_port == 0 { "any port".to_string() } else { c.mcp_port.to_string() },
        c.state_dir.display(),
        c.claude.display(),
        match &c.codex {
            Some(codex) => format!(
                "{} for {} (its own login, `codex login` as this user)",
                codex.display(),
                c.codex_models.join(", ")
            ),
            None => "none (no --codex): no Codex model is offered".to_string(),
        },
        match &c.agy {
            Some(agy) =>
                format!("{} for {} (its own login, `agy login` as this user)", agy.display(), c.agy_models.join(", ")),
            None => "none (no --agy-model): no Antigravity model is offered".to_string(),
        },
        c.models.join(", "),
        c.effort.as_deref().unwrap_or("the CLI's default"),
        if c.cors_origins.is_empty() { "off".to_string() } else { c.cors_origins.join(", ") },
        if c.trusted_proxies.is_empty() {
            "none".to_string()
        } else {
            c.trusted_proxies.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
        },
        l.max_runs,
        l.max_body,
        l.max_messages,
        l.max_tools,
        l.max_calls,
        l.max_rounds,
        l.max_system,
        l.max_schema,
        l.max_images,
        l.output_tokens,
        l.ignore_max_tokens_from,
        l.followup_timeout.as_secs(),
        l.claude_idle_timeout.as_secs(),
        l.codex_idle_timeout.as_secs(),
        l.agy_idle_timeout.as_secs(),
        l.run_timeout.as_secs(),
        l.heartbeat.as_secs(),
        l.auth_failures,
        l.lockout.as_secs(),
        if l.client_note {
            "on (requests with tools are told that the tools run on the client's machine)"
        } else {
            "off"
        },
        l.claude_mode.as_str(),
        match l.thinking {
            crate::config::ThinkingMode::Request => {
                "request (honor Claude thinking budgets and explicit off)"
            }
            crate::config::ThinkingMode::Always => "always (delegate budgets to Claude; honor explicit off)",
        },
    )
}

pub fn duration(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s}s"),
        s if s < 7200 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d{:02}h", s / 86_400, (s % 86_400) / 3600),
    }
}

/// The status as lines of text.
pub fn status_text(v: &Value) -> String {
    let n = |p: &str| v.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or("").to_string();
    let mut out = format!(
        "model-gateway {} (pid {}), up {}, {}\n",
        s("/version"),
        n("/pid"),
        duration(n("/stats/uptime_secs")),
        s("/listen")
    );
    let draining = if v["draining"] == true { ", DRAINING" } else { "" };
    out += &format!(
        "runs {} of {} slots in use, {} waiting for tool results, {} idle{draining}\n",
        v.pointer("/slots/in_use")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| n("/slots/max").saturating_sub(n("/slots/free"))),
        n("/slots/max"),
        n("/parked").saturating_sub(n("/idle")),
        n("/idle")
    );
    out += &format!(
        "requests {}, runs started {}, busy (429) {}, locked-out addresses {}\n",
        n("/stats/requests"),
        n("/stats/runs_started"),
        n("/stats/busy_429"),
        n("/locked_addresses")
    );
    let keys = &v["keys"];
    out += &format!(
        "keys: {}; {} unnamed, {} named live{}\n",
        if keys["required"] == true { "required" } else { "none (loopback only)" },
        keys["unnamed"].as_u64().unwrap_or(0),
        keys["named_live"].as_u64().unwrap_or(0),
        keys["file"].as_str().map(|f| format!(" in {f}")).unwrap_or_default()
    );
    if v["public"].is_object() {
        out += &public_text(&v["public"]);
    }
    if let Some(codex) = v.pointer("/config/codex").and_then(Value::as_str) {
        let models: Vec<&str> =
            v["config"]["codex_models"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        out += &format!("codex: {codex} serves {}\n", models.join(", "));
    }
    if let Some(agy) = v.pointer("/config/agy").and_then(Value::as_str) {
        let models: Vec<&str> =
            v["config"]["agy_models"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        out += &format!("agy: {agy} serves {}\n", models.join(", "));
    }
    for run in v["runs"].as_array().into_iter().flatten() {
        let word = if run["idle"] == true { "idle" } else { "waiting" };
        let waiting = run["parked_secs"].as_u64().map(|p| format!(", {word} {}", duration(p))).unwrap_or_default();
        // The request that started it, in numbers (a gateway older than these fields sends none).
        let facts = match (run["tools"].as_u64(), run["msgs"].as_u64()) {
            (Some(tools), Some(msgs)) => {
                let yes = |name: &str| if run[name] == true { "yes" } else { "no" };
                format!(
                    "; tools={tools} images={} stream={} msgs={msgs} sys={} fmt={}",
                    run["images"].as_u64().unwrap_or(0),
                    yes("stream"),
                    run["sys"].as_u64().unwrap_or(0),
                    yes("fmt")
                )
            }
            _ => String::new(),
        };
        out += &format!(
            "  run {} {} {} {} key {}, age {}{waiting}{facts}\n",
            run["id"].as_str().unwrap_or(""),
            run["model"].as_str().unwrap_or(""),
            run["route"].as_str().unwrap_or(""),
            run["protocol"].as_str().unwrap_or(""),
            run["key"].as_str().unwrap_or(""),
            duration(run["age_secs"].as_u64().unwrap_or(0)),
        );
    }
    if let Some(errors) = v["stats"]["errors"].as_object().filter(|e| !e.is_empty()) {
        let list: Vec<String> = errors.iter().map(|(k, c)| format!("{k} {c}")).collect();
        out += &format!("errors: {}\n", list.join(", "));
    }
    out
}

/// The tunnel switch as a line of text, from the status' `public` object.
pub fn public_text(p: &Value) -> String {
    let on = p["on"] == true;
    let word = if on { "ON" } else { "OFF" };
    if p["configured"] != true {
        return format!("tunnel: {word}, but {} (the switch has no effect)\n", crate::public::NOT_CONFIGURED);
    }
    let proxies: Vec<&str> = p["trusted_proxies"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let through = proxies.join(", ");
    let runs = p["runs"].as_u64().unwrap_or(0);
    if on {
        format!("tunnel: ON, public requests (through {through}) are let in; {runs} public runs now\n")
    } else {
        format!(
            "tunnel: OFF, public requests (through {through}) are refused: {} since the switch; {runs} public runs \
             still going\n",
            p["refused"].as_u64().unwrap_or(0)
        )
    }
}

/// `model-gateway public [status|on|off] [--cancel]`: the tunnel switch. A running gateway is asked
/// over the admin channel and switches at once. When none runs, the file in the state directory
/// is read or written (under the lock a running gateway would hold), for the next start.
fn public(o: &Opts) -> Result<String, String> {
    let dir = if o.remote.is_some() { PathBuf::new() } else { o.state_dir()? };
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    let set = match words.as_slice() {
        [] | ["status"] => None,
        ["on"] => Some(true),
        ["off"] => Some(false),
        _ => return Err("public takes: status, on, off [--cancel]".into()),
    };
    if o.cancel && set != Some(false) {
        return Err("--cancel goes with `public off`".into());
    }
    let request = match set {
        None => json!({"cmd": "public"}),
        Some(on) => json!({"cmd": "set_public", "on": on, "cancel_public": o.cancel}),
    };
    // A gateway on another machine is asked and nothing else: its file is not here to work on.
    let answer = match o.remote_target()? {
        Some(remote) => Ok(crate::remote::Link::remote(remote).call(request)?),
        None => Client::new(&dir).and_then(|c| c.call(request)),
    };
    match answer {
        Ok(v) if o.json => Ok(format!("{:#}\n", v["public"])),
        Ok(v) => {
            let mut text = public_text(&v["public"]);
            if let Some(n) = v["cancelled"].as_u64().filter(|_| o.cancel) {
                text += &format!("{n} public runs were cancelled\n");
            }
            Ok(text)
        }
        Err(_) => {
            // No gateway answers. If one holds the directory all the same, the file is its own.
            let _lock = keys::lock_file(&dir.join("gateway.lock"), None)?.ok_or(
                "a gateway is running with this state directory but does not answer on its admin channel; \
                 nothing was changed",
            )?;
            let path = dir.join(crate::public::FILE);
            if let Some(on) = set {
                crate::public::write(&path, on).map_err(|_| "the public-access file cannot be written".to_string())?;
            }
            let (on, broken) = match crate::public::read(&path) {
                Ok(on) => (on, ""),
                Err(crate::public::Unreadable) => (
                    false,
                    " (the file cannot be read, which counts as off; `public on` or `public off` writes it anew)",
                ),
            };
            if o.json {
                return Ok(format!("{:#}\n", json!({"on": on, "running": false})));
            }
            let word = if on { "ON" } else { "OFF" };
            let cancel = if o.cancel { "No gateway runs, so there are no runs to cancel.\n" } else { "" };
            Ok(format!(
                "tunnel: {word}{broken}\nNo gateway answers; this is the state the next start takes from {}.\n{cancel}",
                path.display()
            ))
        }
    }
}

fn status(o: &Opts) -> Result<String, String> {
    let v = o.link()?.call(json!({"cmd": "status"}))?;
    Ok(if o.json { format!("{v:#}\n") } else { status_text(&v) })
}

/// A planned change of the panel's core from the command line: the question (and its warnings)
/// on standard error, then the change when it is answered y, or at once with `--yes`. None when
/// it was answered otherwise.
fn planned<T>(o: &Opts, call: impl Fn(Option<&str>) -> crate::panel::Result<T>) -> Result<Option<T>, String> {
    let e = match call(None) {
        Ok(v) => return Ok(Some(v)),
        Err(e) if e.kind == crate::panel::ErrorKind::Confirm => e,
        Err(e) => return Err(e.message),
    };
    eprintln!("{}", e.message);
    for w in &e.warnings {
        eprintln!("WARNING: {w}");
    }
    if !o.yes {
        eprint!("Type y and Enter to do it; anything else leaves it: ");
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Ok(None);
        }
    }
    call(e.plan.as_deref()).map(Some).map_err(|e| e.message)
}

/// `model-gateway limits [list | set <name> <value> [--save] | save]`: the running gateway's
/// limits, one changed while it runs, or all saved to its config file (`--config`) so that they
/// outlast a restart.
fn limits(o: &Opts) -> Result<String, String> {
    let env = |name: &str| std::env::var(name).ok();
    let gw = crate::panel::Gateway::from_opts(o, &env)?;
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    let left = "left as it was: nothing was changed
"
    .to_string();
    match words.as_slice() {
        [] | ["list"] => {
            let view = gw.limits().map_err(|e| e.message)?;
            if o.json {
                return Ok(format!(
                    "{:#}
",
                    json!(view)
                ));
            }
            let mut out = String::new();
            for l in &view.limits {
                let unit = if l.unit.is_empty() || l.kind != crate::limits::Kind::Number { "" } else { &l.unit };
                let when = if l.live { "live" } else { "at restart" };
                let flag = if l.on_command_line { ", on the command line" } else { "" };
                out += &format!(
                    "{:<24} {:>12} {:<8} {when}{flag}
",
                    l.name, l.value, unit
                );
            }
            out += &match &view.config_file {
                Some(f) => format!(
                    "config file: {f} (`limits save` or `limits set ... --save` writes there)
"
                ),
                None => "no config file: the gateway was started without --config, so a change lasts until it stops
"
                .to_string(),
            };
            if let Some(note) = &view.note {
                out += &format!(
                    "{note}
"
                );
            }
            Ok(out)
        }
        ["set", name, value] => Ok(match planned(o, |plan| gw.set_limit_planned(name, value, o.save, plan))? {
            Some(c) => {
                c.note
                    + "
"
            }
            None => left,
        }),
        ["save"] => Ok(match planned(o, |plan| gw.save_limits_planned(plan))? {
            Some(c) => {
                c.note
                    + "
"
            }
            None => left,
        }),
        _ => Err("limits takes: list, set <name> <value> [--save] [--yes], save [--yes]".into()),
    }
}

/// `model-gateway admin-stdio`: the far end of `--remote` (see `remote`).
fn admin_stdio(o: &Opts) -> Result<String, String> {
    if o.remote.is_some() || !o.words.is_empty() {
        return Err("admin-stdio takes only --state-dir".into());
    }
    crate::remote::stdio(&o.state_dir()?).map(|()| String::new())
}

/// How long ago a time was, for a list: `12s`, `5m`, `3h04m`.
pub fn ago(now: u64, then: u64) -> String {
    duration(now.saturating_sub(then))
}

/// The table of recent public addresses as lines of text.
pub fn recent_text(v: &Value) -> String {
    let rows = v["recent"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if v["configured"] != true {
        return format!("{}: no request is public, so there are no addresses to show\n", crate::public::NOT_CONFIGURED);
    }
    if rows.is_empty() {
        return "no public request has come through the trusted proxy since the gateway started\n".to_string();
    }
    let now = v["now"].as_u64().unwrap_or(0);
    let mut out = format!(
        "{} addresses of public requests since the gateway started (it remembers the last {}), most recent first\n",
        rows.len(),
        v["max"].as_u64().unwrap_or(0)
    );
    for r in rows {
        let mut notes = Vec::new();
        if r["locked"] == true {
            notes.push("LOCKED OUT");
        }
        if r["proxy"] == true {
            notes.push("the proxy itself: it named no client");
        }
        out += &format!(
            "  {:<24} {:>6} requests, {:>4} refused, last {:>6} ago, {}{}\n",
            r["address"].as_str().unwrap_or(""),
            r["count"].as_u64().unwrap_or(0),
            r["denied"].as_u64().unwrap_or(0),
            ago(now, r["last"].as_u64().unwrap_or(0)),
            r["key"].as_str().unwrap_or(""),
            if notes.is_empty() { String::new() } else { format!("  ({})", notes.join("; ")) }
        );
    }
    out
}

/// The Cloudflare settings of a command that cannot do without them.
fn cloudflare_settings(o: &Opts) -> Result<crate::cloudflare::Settings, String> {
    let env = |name: &str| std::env::var(name).ok();
    crate::cloudflare::settings(o, &env)?
        .ok_or_else(|| format!("Cloudflare is not set up: {}", crate::cloudflare::HOW_TO_ENABLE))
}

/// `model-gateway blocked [--json]` and `allowed [--json]`: a list of the gateway's at
/// Cloudflare, read from there.
fn listed(
    o: &Opts,
    list: crate::cloudflare::List,
    transport: &dyn crate::cloudflare::Transport,
) -> Result<String, String> {
    use crate::cloudflare::{List, Rule};
    if !o.words.is_empty() {
        return Err(match list {
            List::Block => "blocked takes no word (see block <address> and unblock <address>)",
            List::Allow => "allowed takes no word (see allow <address> and disallow <address>)",
        }
        .into());
    }
    let settings = cloudflare_settings(o)?;
    let snapshot = crate::cloudflare::read(transport, &settings)?;
    if !o.json {
        return Ok(crate::cloudflare::snapshot_text(&snapshot, list, &settings));
    }
    let addresses: Vec<String> = snapshot.nets(list).iter().map(|n| n.to_string()).collect();
    let mut v = json!({"addresses": addresses, "other_rules": snapshot.others, "rule": match snapshot.rule(list) {
        Rule::None => "none",
        Rule::Ours { .. } => "ours",
        Rule::Edited { .. } => "edited",
    }});
    if let Rule::Edited { expression, why, .. } = snapshot.rule(list) {
        v["expression"] = json!(expression);
        v["why"] = json!(why);
    }
    Ok(format!("{v:#}\n"))
}

/// `model-gateway block <address>`, `unblock`, `allow` and `disallow`: says exactly what will
/// change at Cloudflare and asks (on standard error, so the answer on standard output stays clean
/// for a script); `--yes` does not ask. Afterwards the rule is read back and what Cloudflare now
/// holds is printed.
fn change_list(
    o: &Opts,
    list: crate::cloudflare::List,
    add: bool,
    transport: &dyn crate::cloudflare::Transport,
) -> Result<String, String> {
    use crate::cloudflare::{change, plan, read, sentence, snapshot_text, List, Net, Rule};
    let (word, done) = match (list, add) {
        (List::Block, true) => ("block", "blocked"),
        (List::Block, false) => ("unblock", "unblocked"),
        (List::Allow, true) => ("allow", "allowed"),
        (List::Allow, false) => ("disallow", "took out of the allowed addresses"),
    };
    let [address] = o.words.as_slice() else {
        return Err(format!("{word} takes one address: an IPv4 or IPv6 address or a CIDR"));
    };
    if o.overwrite && !add {
        return Err(format!("--overwrite goes with {}", if list == List::Block { "block" } else { "allow" }));
    }
    let net = Net::parse(address)?;
    let settings = cloudflare_settings(o)?;
    let before = read(transport, &settings)?;
    let after = plan(&before, list, net, add, o.overwrite, &settings.host).map_err(|e| {
        if add && matches!(before.rule(list), Rule::Edited { .. }) {
            format!("{e} (`{word} <address> --overwrite`)")
        } else {
            e
        }
    })?;
    if !o.yes {
        eprintln!("{}", sentence(&before, list, net, add, &after, &settings));
        eprint!("Type y and Enter to do it; anything else leaves it: ");
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Ok("left as it was: nothing was changed at Cloudflare\n".to_string());
        }
    }
    let now = change(transport, &settings, list, net, add, o.overwrite)?;
    Ok(format!("{done} {net}. Cloudflare now holds:\n{}", snapshot_text(&now, list, &settings)))
}

/// `model-gateway access [--json]`: the Cloudflare Access applications of the gateway's hostname
/// and the account's reusable policies. `access policies <name|id>... [--app <name|id>]`: gives
/// that application exactly these reusable policies, in this order, after saying what will change
/// and asking (`--yes` does not ask); the application is saved to a backup file first.
fn access(o: &Opts, transport: &dyn crate::cloudflare::Transport) -> Result<String, String> {
    let settings = cloudflare_settings(o)?;
    if settings.account.is_none() {
        return Err(format!("Cloudflare Access is not set up: {}", crate::access::HOW_TO_ENABLE));
    }
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["show"] => {
            if o.app.is_some() || o.yes {
                return Err("--app and --yes go with `access policies`".into());
            }
            let view = crate::access::read(transport, &settings)?;
            Ok(if o.json { format!("{:#}\n", json!(view)) } else { crate::access::view_text(&view) })
        }
        ["policies", chosen @ ..] => {
            let backups =
                o.operator_dir.clone().ok_or("cannot find the folder of the operator's config file for the backup")?;
            let chosen: Vec<String> = chosen.iter().map(|c| c.to_string()).collect();
            let plan = crate::access::plan(transport, &settings, o.app.as_deref(), &chosen, &backups)
                .map_err(crate::access::NotPlanned::message)?;
            if !o.yes {
                eprintln!("{}", plan.question);
                for warning in &plan.warnings {
                    eprintln!("WARNING: {warning}");
                }
                eprint!("Type y and Enter to do it; anything else leaves it: ");
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if !matches!(answer.trim(), "y" | "Y" | "yes") {
                    return Ok("left as it was: nothing was changed at Cloudflare\n".to_string());
                }
            }
            let changed = crate::access::apply(transport, &settings, &plan, &backups)?;
            Ok(format!("{}\n", changed.note))
        }
        _ => Err("access takes: show [--json], or policies <name|id>... [--app <name|id>] [--yes]".into()),
    }
}

/// `model-gateway recent [--json]`: who came through the tunnel lately.
fn recent(o: &Opts) -> Result<String, String> {
    let v = o.link()?.call(json!({"cmd": "recent"}))?;
    Ok(if o.json { format!("{:#}\n", v["recent"]) } else { recent_text(&v) })
}

/// The usage of the running gateway, or of the file when none runs.
pub fn usage_value(state_dir: &std::path::Path, days: usize) -> (Value, bool) {
    if let Ok(v) = Client::new(state_dir).and_then(|c| c.call(json!({"cmd": "usage", "days": days}))) {
        return (v["usage"].clone(), true);
    }
    let (history, _) = History::load(&state_dir.join("usage.json"));
    (history.summary(days, keys::now()), false)
}

pub fn usage_text(u: &Value) -> String {
    let mut out = match u["days"].as_u64() {
        Some(1) => "today (UTC)\n".to_string(),
        Some(days) => format!("the last {days} days (UTC)\n"),
        None => String::new(),
    };
    let line = |name: &str, c: &Value| {
        let n = |k: &str| c[k].as_u64().unwrap_or(0);
        format!(
            "  {name:<24} {:>7} req {:>6} runs {:>5} err {:>10} in {:>9} out {:>10} cached {:>6} reuse {:>8}s\n",
            n("requests"),
            n("runs"),
            n("errors"),
            n("input"),
            n("output"),
            n("cache_read"),
            crate::usage::cache_reuse_text(n("input"), n("cache_read"), n("cache_creation")),
            n("millis") / 1000
        )
    };
    out += &line("total", &u["total"]);
    for (title, key) in [
        ("by key", "by_key"),
        ("by model", "by_model"),
        ("by route", "by_route"),
        ("by day", "by_day"),
        ("by hour, the last 24 hours", "by_hour"),
    ] {
        out += &format!("{title}\n");
        for row in u[key].as_array().into_iter().flatten() {
            out += &line(row["name"].as_str().unwrap_or(""), row);
        }
    }
    out
}

fn usage(o: &Opts) -> Result<String, String> {
    let days = o.days.unwrap_or(14);
    let (u, live) = match o.remote_target()? {
        // The usage file of a gateway on another machine is not here to read.
        Some(remote) => {
            let v = crate::remote::Link::remote(remote).call(json!({"cmd": "usage", "days": days}))?;
            (v["usage"].clone(), true)
        }
        None => usage_value(&o.state_dir()?, days),
    };
    if o.json {
        return Ok(format!("{u:#}\n"));
    }
    let from = if live { "from the running gateway" } else { "from the usage file (no gateway answers)" };
    Ok(format!("usage {from}\n{}", usage_text(&u)))
}

pub fn date(secs: u64) -> String {
    crate::log::utc(secs)[..10].to_string()
}

pub fn key_line(k: &KeyRecord) -> String {
    key_line_from(
        &k.id,
        &k.label,
        k.created,
        k.expires,
        k.revoked,
        k.max_runs.map(|n| n as u64),
        k.models.clone(),
        k.routes.clone(),
        k.claude_mode.as_str(),
    )
}

/// What a key is now: `live`, `expires <date>`, `expired <date>` or `revoked <date>`.
pub fn key_state(expires: Option<u64>, revoked: Option<u64>) -> String {
    match (revoked, expires) {
        (Some(r), _) => format!("revoked {}", date(r)),
        (None, Some(e)) if e <= crate::keys::now() => format!("expired {}", date(e)),
        (None, Some(e)) => format!("expires {}", date(e)),
        (None, None) => "live".to_string(),
    }
}

/// A key's own limits in words; empty when it has none.
pub fn key_limits(max_runs: Option<u64>, models: Option<&[String]>, routes: Option<&[String]>) -> String {
    let limits = [
        max_runs.map(|n| format!("max {n} runs")),
        models.map(|m| format!("models {}", m.join(","))),
        routes.map(|r| format!("routes {}", r.join(","))),
    ];
    limits.into_iter().flatten().collect::<Vec<_>>().join("; ")
}

#[allow(clippy::too_many_arguments)]
fn key_line_from(
    id: &str,
    label: &str,
    created: u64,
    expires: Option<u64>,
    revoked: Option<u64>,
    max_runs: Option<u64>,
    models: Option<Vec<String>>,
    routes: Option<Vec<String>>,
    mode: &str,
) -> String {
    let mut limits = key_limits(max_runs, models.as_deref(), routes.as_deref());
    if mode != "inherit" {
        if !limits.is_empty() {
            limits.push_str("; ");
        }
        limits += &format!("Claude {mode}");
    }
    format!(
        "{id}  {label:<24} made {}  {}{}",
        date(created),
        key_state(expires, revoked),
        if limits.is_empty() { String::new() } else { format!("  ({limits})") }
    )
}

/// Asks a running gateway to read the keys file now; quiet when none runs.
fn tell_gateway(o: &Opts) -> &'static str {
    let Ok(dir) = o.state_dir() else { return "" };
    match Client::new(&dir).and_then(|c| c.call(json!({"cmd": "reload"}))) {
        Ok(_) => "The running gateway has read the keys file again.\n",
        Err(_) => "No gateway answered; a running one reads the keys file again within seconds.\n",
    }
}

fn shown_once(key: &crate::secret::Secret, label: &str, path: &std::path::Path) -> String {
    format!(
        "{}\n\nThis is the key for \"{label}\". It is shown only now and kept only as a hash in\n{}.\nStart the gateway with --keys {} to use it.\n",
        key.expose(),
        path.display(),
        path.display()
    )
}

/// The options of a new key, checked as far as they can be before the file is touched.
pub fn key_options(o: &Opts) -> Result<KeyOptions, String> {
    if let Some(name) = o.unset.first() {
        return Err(format!("--{name} {} is for `keys set`", unset_word(name)));
    }
    if let Some(routes) = &o.routes {
        if routes.iter().any(|r| !ROUTES.contains(&r.as_str())) {
            return Err("routes are chat, responses, completions and messages".into());
        }
    }
    Ok(KeyOptions {
        claude_mode: o.key_mode.unwrap_or_default(),
        expires: o.expires_days.map(|d| keys::now() + d * 86_400),
        max_runs: o.max_runs,
        models: o.models.clone(),
        routes: o.routes.clone(),
    })
}

/// Options that mean something only when a key is made; given with another command they are a
/// mistake that must not pass in silence (`revoke phone --expires 1` revokes, it does not delay).
fn no_key_options(o: &Opts, allow_expires: bool) -> Result<(), String> {
    if let Some(name) = o.unset.first() {
        return Err(format!("--{name} {} is for `keys set`", unset_word(name)));
    }
    let given = [
        ("--expires", o.expires_days.is_some() && !allow_expires),
        ("--max-runs", o.max_runs.is_some()),
        ("--models", o.models.is_some()),
        ("--routes", o.routes.is_some()),
        ("--claude-mode", o.key_mode.is_some()),
    ];
    match given.iter().find(|(_, set)| *set) {
        Some((flag, _)) => Err(format!("{flag} is for `keys new`")),
        None => Ok(()),
    }
}

/// A key as the list shows it: the hash and the salt stay in the file.
pub fn key_json(k: &KeyRecord) -> Value {
    json!({"id": k.id, "label": k.label, "created": k.created, "expires": k.expires,
        "revoked": k.revoked, "max_runs": k.max_runs, "models": k.models, "routes": k.routes, "claude_mode": k.claude_mode})
}

/// A key's line from what `key_json` gives (the list of a gateway on another machine).
pub fn key_line_of(k: &Value) -> String {
    let list = |name: &str| -> Option<Vec<String>> {
        k[name].as_array().map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
    };
    key_line_from(
        k["id"].as_str().unwrap_or(""),
        k["label"].as_str().unwrap_or(""),
        k["created"].as_u64().unwrap_or(0),
        k["expires"].as_u64(),
        k["revoked"].as_u64(),
        k["max_runs"].as_u64(),
        list("models"),
        list("routes"),
        k["claude_mode"].as_str().unwrap_or("inherit"),
    )
}

/// The word that takes a key limit away (`--max-runs default`).
fn unset_word(name: &str) -> &'static str {
    match name {
        "max-runs" => "default",
        "expires" => "never",
        _ => "all",
    }
}

/// `keys set`: the key's limits after the change, from its limits now (`max_runs`, `models`,
/// `routes`) and the options given; what is not given stays as it is.
fn key_set_limits(
    o: &Opts,
    now: (Option<usize>, Option<Vec<String>>, Option<Vec<String>>),
) -> Result<keys::KeyLimits, String> {
    let unset = |name: &str| o.unset.iter().any(|u| u == name);
    let given = o.max_runs.is_some() || o.models.is_some() || o.routes.is_some() || o.expires_days.is_some();
    if !given && o.key_mode.is_none() && o.unset.is_empty() {
        return Err("keys set takes --max-runs <n|default>, --models <a,b|all>, --routes <r,s|all> or \
                    --expires <days|never> or --claude-mode <inherit|cli|json>"
            .into());
    }
    if let Some(routes) = &o.routes {
        if routes.iter().any(|r| !ROUTES.contains(&r.as_str())) {
            return Err("routes are chat, responses, completions and messages".into());
        }
    }
    let pick = |name: &str, given: Option<Vec<String>>, now: Option<Vec<String>>| {
        if unset(name) {
            None
        } else {
            given.or(now)
        }
    };
    Ok(keys::KeyLimits {
        claude_mode: o.key_mode,
        max_runs: if unset("max-runs") { None } else { o.max_runs.or(now.0) },
        models: pick("models", o.models.clone(), now.1),
        routes: pick("routes", o.routes.clone(), now.2),
        expires: match (unset("expires"), o.expires_days) {
            (true, _) => keys::Expiry::Never,
            (false, Some(d)) => keys::Expiry::At(keys::now() + d * 86_400),
            (false, None) => keys::Expiry::Keep,
        },
    })
}

/// Makes a key from "label [--expires D] [--max-runs N] [--models a,b] [--routes r,s]", the
/// line the panel takes and the admin channel carries.
pub fn new_key(path: &std::path::Path, line: &str) -> Result<(crate::secret::Secret, String), String> {
    let o = parse_opts(line.split_whitespace().map(Into::into).collect())?;
    let [label] = o.words.as_slice() else {
        return Err("give one label (no spaces), then any options".into());
    };
    let options = key_options(&o)?;
    // Under the file's lock, like every change to it (see `keys::update`).
    let (secret, record) = keys::update(path, |file| file.generate(label, options))?;
    Ok((secret, record.label))
}

/// The keys commands for a gateway on another machine: the same words, carried out by that
/// gateway on its own keys file (the one it was started with) and answered over the channel.
fn keys_remote(o: &Opts, remote: crate::remote::Remote) -> Result<String, String> {
    let host = remote.host.clone();
    let link = crate::remote::Link::remote(remote);
    if o.keys.is_some() {
        return Err(
            "--keys names a file on this machine; with --remote the far gateway works on its own keys file".into()
        );
    }
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    let shown = |key: &str, label: &str| {
        format!(
            "{key}\n\nThis is the key for \"{label}\". It is shown only now and kept only as a hash in the keys file \
             of the gateway on {host}, which uses it from now on.\n"
        )
    };
    match words.as_slice() {
        ["list"] | [] => {
            no_key_options(o, false)?;
            let v = link.call(json!({"cmd": "keys"}))?;
            let list = v["keys"].as_array().cloned().unwrap_or_default();
            if o.json {
                return Ok(format!("{:#}\n", json!(list)));
            }
            if list.is_empty() {
                return Ok(format!("no keys in {} on {host}\n", v["file"].as_str().unwrap_or("the keys file")));
            }
            Ok(list.iter().map(|k| key_line_of(k) + "\n").collect())
        }
        ["new", label] => {
            // Checked here as well, so a mistake is said before anything crosses.
            key_options(o)?;
            let mut line = label.to_string();
            let mut add = |flag: &str, value: Option<String>| {
                if let Some(value) = value {
                    line += &format!(" {flag} {value}");
                }
            };
            add("--expires", o.expires_days.map(|d| d.to_string()));
            add("--max-runs", o.max_runs.map(|n| n.to_string()));
            add("--models", o.models.as_ref().map(|m| m.join(",")));
            add("--routes", o.routes.as_ref().map(|r| r.join(",")));
            add("--claude-mode", o.key_mode.map(|m| m.as_str().into()));
            if label.split_whitespace().count() != 1 {
                return Err("give one label (no spaces), then any options".into());
            }
            let v = link.call(json!({"cmd": "key_new", "line": line}))?;
            Ok(shown(v["key"].as_str().unwrap_or(""), v["label"].as_str().unwrap_or(label)))
        }
        ["revoke", name] => {
            no_key_options(o, false)?;
            let v = link.call(json!({"cmd": "key_revoke", "name": name}))?;
            Ok(format!(
                "revoked {} ({}); its runs go on, its next request is refused\n",
                v["label"].as_str().unwrap_or(""),
                v["id"].as_str().unwrap_or("")
            ))
        }
        ["rotate", name] => {
            no_key_options(o, true)?;
            let v = link.call(json!({"cmd": "key_rotate", "name": name, "expires_days": o.expires_days}))?;
            let until = match v["expires"].as_u64() {
                Some(e) => format!("The new key expires {}.\n", date(e)),
                None => String::new(),
            };
            Ok(shown(v["key"].as_str().unwrap_or(""), v["label"].as_str().unwrap_or(name))
                + "The old key is revoked.\n"
                + &until)
        }
        ["set", name] => {
            let v = link.call(json!({"cmd": "keys"}))?;
            let list = v["keys"].as_array().cloned().unwrap_or_default();
            let live = |k: &&Value| k["revoked"].is_null();
            let k = list
                .iter()
                .filter(live)
                .find(|k| k["id"] == *name)
                .or_else(|| list.iter().filter(live).find(|k| k["label"] == *name))
                .ok_or("no live key has this label or id")?;
            let names = |field: &str| -> Option<Vec<String>> {
                k[field].as_array().map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
            };
            let now = (k["max_runs"].as_u64().map(|n| n as usize), names("models"), names("routes"));
            let limits = key_set_limits(o, now)?;
            let expires = match limits.expires {
                keys::Expiry::Never => json!("never"),
                keys::Expiry::At(_) => json!(o.expires_days),
                keys::Expiry::Keep => json!("keep"),
            };
            let cmd = if limits.claude_mode.is_some() { "key_set_mode" } else { "key_set" };
            let v = link.call(
                json!({"cmd": cmd, "claude_mode":limits.claude_mode,"name": k["id"], "max_runs": limits.max_runs,
                "models": limits.models, "routes": limits.routes, "expires": expires}),
            )?;
            Ok(format!("{}\nits next request is held to these limits; runs it started keep theirs\n", key_line_of(&v)))
        }
        ["prune"] => {
            no_key_options(o, false)?;
            let v = link.call(json!({"cmd": "key_prune"}))?;
            Ok(format!(
                "removed {} revoked keys from {} on {host}\n",
                v["removed"].as_u64().unwrap_or(0),
                v["file"].as_str().unwrap_or("the keys file")
            ))
        }
        _ => Err("keys takes: list, new <label>, set <label|id> [limits], revoke <label|id>, rotate <label|id> \
                 [--expires <days>], prune"
            .into()),
    }
}

fn keys(o: &Opts) -> Result<String, String> {
    if let Some(remote) = o.remote_target()? {
        return keys_remote(o, remote);
    }
    let path = o.keys_path()?;
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] | [] => {
            no_key_options(o, false)?;
            let file = KeyFile::load(&path)?;
            if o.json {
                let list: Vec<Value> = file.keys.iter().map(key_json).collect();
                return Ok(format!("{:#}\n", json!(list)));
            }
            if file.keys.is_empty() {
                return Ok(format!("no keys in {}\n", path.display()));
            }
            Ok(file.keys.iter().map(|k| key_line(k) + "\n").collect())
        }
        // Every change is made under the file's lock, on the file as it is at that moment.
        ["new", label] => {
            let options = key_options(o)?;
            let (key, _) = keys::update(&path, |file| file.generate(label, options))?;
            Ok(shown_once(&key, label, &path) + tell_gateway(o))
        }
        ["revoke", name] => {
            no_key_options(o, false)?;
            let record = keys::update(&path, |file| file.revoke(name))?;
            Ok(format!(
                "revoked {} ({}); its runs go on, its next request is refused\n{}",
                record.label,
                record.id,
                tell_gateway(o)
            ))
        }
        ["rotate", name] => {
            no_key_options(o, true)?;
            let expires = o.expires_days.map(|d| keys::now() + d * 86_400);
            let (key, record) = keys::update(&path, |file| file.rotate(name, expires))?;
            let until = match record.expires {
                Some(e) => format!("The new key expires {}.\n", date(e)),
                None => String::new(),
            };
            Ok(shown_once(&key, &record.label, &path) + "The old key is revoked.\n" + &until + tell_gateway(o))
        }
        ["set", name] => {
            // On the file as it is under the lock: the limits not given stay as they are there.
            let record = keys::update(&path, |file| {
                let now = file
                    .keys
                    .iter()
                    .find(|k| k.revoked.is_none() && k.id == *name)
                    .or_else(|| file.keys.iter().find(|k| k.revoked.is_none() && k.label == *name))
                    .map(|k| (k.max_runs, k.models.clone(), k.routes.clone()))
                    .ok_or("no live key has this label or id")?;
                let limits = key_set_limits(o, now)?;
                file.set_limits(name, &limits)
            })?;
            Ok(format!(
                "{}\nits next request is held to these limits; runs it started keep theirs\n{}",
                key_line(&record),
                tell_gateway(o)
            ))
        }
        ["prune"] => {
            no_key_options(o, false)?;
            let removed = keys::update(&path, |file| Ok(file.prune()))?;
            Ok(format!("removed {removed} revoked keys from {}\n{}", path.display(), tell_gateway(o)))
        }
        _ => Err("keys takes: list, new <label>, set <label|id> [limits], revoke <label|id>, rotate <label|id> \
                 [--expires <days>], prune"
            .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(list: &[&str]) -> Opts {
        parse_opts(list.iter().map(OsString::from).collect()).unwrap()
    }

    #[test]
    fn parses_the_operator_options() {
        let o = opts(&[
            "new",
            "phone",
            "--expires",
            "30",
            "--max-runs",
            "2",
            "--models",
            "haiku, sonnet",
            "--routes",
            "messages",
            "--json",
        ]);
        assert_eq!(o.words, ["new", "phone"]);
        assert_eq!(o.expires_days, Some(30));
        assert_eq!(o.models, Some(vec!["haiku".to_string(), "sonnet".to_string()]));
        assert!(o.json);
        assert!(parse_opts(vec!["--expires".into(), "0".into()]).is_err());
        assert!(parse_opts(vec!["--bogus".into()]).is_err());
    }

    #[test]
    fn keys_commands_work_on_the_file() {
        let dir = std::env::temp_dir().join(format!("gateway-ctl-{}", crate::secret::random_hex(6).unwrap()));
        let keys = dir.join("keys.json");
        let state = dir.join("state");
        let base = |words: &[&str]| {
            let mut o = opts(words);
            o.keys = Some(keys.clone());
            o.state_dir = Some(state.clone());
            o
        };
        let made = super::keys(&base(&["new", "phone", "--max-runs", "1"])).unwrap();
        let key = made.lines().next().unwrap().to_string();
        assert!(key.starts_with("kweb_"));
        assert!(made.contains("No gateway answered"));
        let file = KeyFile::load(&keys).unwrap();
        assert!(matches!(file.check(key.as_bytes(), crate::keys::now()), crate::keys::Check::Valid(_)));
        let list = super::keys(&base(&["list"])).unwrap();
        assert!(list.contains("phone") && list.contains("max 1 runs") && !list.contains(&key));
        let json = super::keys(&base(&["list", "--json"])).unwrap();
        assert!(!json.contains("hash") && !json.contains("salt"));
        assert!(parse_opts(vec!["--claude-mode".into(), "auto".into()]).is_err());
        assert!(super::keys(&base(&["set", "phone", "--claude-mode", "json"])).unwrap().contains("Claude json"));
        assert!(super::keys(&base(&["list"])).unwrap().contains("max 1 runs; Claude json"));
        assert!(!super::keys(&base(&["set", "phone", "--claude-mode", "inherit"])).unwrap().contains("Claude json"));
        let rotated = super::keys(&base(&["rotate", "phone"])).unwrap();
        let new_key = rotated.lines().next().unwrap().to_string();
        assert_ne!(new_key, key);
        // Options of a new key given to another command are refused, and nothing is changed.
        assert!(super::keys(&base(&["revoke", "phone", "--expires", "3"])).unwrap_err().contains("keys new"));
        assert!(super::keys(&base(&["rotate", "phone", "--max-runs", "3"])).is_err());
        assert!(parse_opts(vec!["--max-runs".into(), "0".into()]).is_err());
        let with_expiry = super::keys(&base(&["rotate", "phone", "--expires", "30"])).unwrap();
        assert!(with_expiry.contains("The new key expires 20"), "{with_expiry}");
        assert!(super::keys(&base(&["revoke", "phone"])).unwrap().contains("revoked phone"));
        assert!(super::keys(&base(&["revoke", "phone"])).is_err());
        // Three keys of that label were revoked by now; pruning takes them out.
        assert!(super::keys(&base(&["prune"])).unwrap().starts_with("removed 3 revoked keys"));
        assert!(super::keys(&base(&["list"])).unwrap().starts_with("no keys in"));
        assert!(super::keys(&base(&["new", "key-file"])).is_err(), "one of the gateway's own names");
        assert!(super::keys(&base(&["new", "x", "--routes", "admin"])).is_err());
        assert!(super::keys(&base(&["frobnicate"])).is_err());
        // Usage with no gateway reads the (missing) file: zeros.
        let (u, live) = usage_value(&state, 7);
        assert!(!live);
        assert_eq!(u["total"]["requests"], 0);
        assert!(usage_text(&u).contains("total"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_tunnel_switch_works_on_the_file_when_no_gateway_runs() {
        let dir = std::env::temp_dir().join(format!("gateway-ctl-public-{}", crate::secret::random_hex(6).unwrap()));
        let base = |words: &[&str]| {
            let mut o = opts(words);
            o.state_dir = Some(dir.clone());
            o
        };
        // Nothing yet: on.
        let status = super::public(&base(&[])).unwrap();
        assert!(status.starts_with("tunnel: ON\n") && status.contains("No gateway answers"), "{status}");
        assert!(!dir.join(crate::public::FILE).exists(), "asking writes nothing");
        // Off is written for the next start, and read back.
        let off = super::public(&base(&["off", "--cancel"])).unwrap();
        assert!(off.starts_with("tunnel: OFF\n") && off.contains("no runs to cancel"), "{off}");
        assert_eq!(crate::public::read(&dir.join(crate::public::FILE)), Ok(false));
        assert!(super::public(&base(&["status"])).unwrap().starts_with("tunnel: OFF"));
        assert_eq!(
            super::public(&base(&["status", "--json"])).unwrap().replace([' ', '\n'], ""),
            r#"{"on":false,"running":false}"#
        );
        assert!(super::public(&base(&["on"])).unwrap().starts_with("tunnel: ON"));
        assert_eq!(crate::public::read(&dir.join(crate::public::FILE)), Ok(true));
        // A file that cannot be read counts as off, and says how to mend it.
        std::fs::write(dir.join(crate::public::FILE), "{").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join(crate::public::FILE), std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let broken = super::public(&base(&[])).unwrap();
        assert!(broken.starts_with("tunnel: OFF (the file cannot be read"), "{broken}");
        // Mistakes change nothing.
        assert!(super::public(&base(&["on", "--cancel"])).unwrap_err().contains("public off"));
        assert!(super::public(&base(&["maybe"])).is_err());
        assert_eq!(crate::public::read(&dir.join(crate::public::FILE)), Err(crate::public::Unreadable));
        // A gateway that holds the directory but does not answer: its file is left alone.
        let held = keys::lock_file(&dir.join("gateway.lock"), None).unwrap().unwrap();
        assert!(super::public(&base(&["on"])).unwrap_err().contains("nothing was changed"));
        assert_eq!(crate::public::read(&dir.join(crate::public::FILE)), Err(crate::public::Unreadable));
        drop(held);
        assert!(super::public(&base(&["on"])).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_tunnel_line_says_what_is_so() {
        let p = |on: bool, proxies: Value, refused: u64, runs: u64| {
            let configured = !proxies.as_array().unwrap().is_empty();
            public_text(
                &json!({"on": on, "configured": configured, "trusted_proxies": proxies, "refused": refused, "runs": runs}),
            )
        };
        assert_eq!(
            p(true, json!(["172.21.0.2"]), 0, 2),
            "tunnel: ON, public requests (through 172.21.0.2) are let in; 2 public runs now\n"
        );
        let off = p(false, json!(["172.21.0.2", "::1"]), 7, 1);
        assert!(
            off.starts_with("tunnel: OFF, public requests (through 172.21.0.2, ::1) are refused: 7 since"),
            "{off}"
        );
        for on in [true, false] {
            let none = p(on, json!([]), 0, 0);
            assert!(none.contains("no trusted proxy configured, nothing is public"), "{none}");
            assert!(none.contains("no effect"));
        }
    }

    #[test]
    fn status_text_shows_occupied_slots_even_above_a_lowered_limit() {
        let v = json!({"slots": {"max": 2, "free": 0, "in_use": 3}});
        assert!(status_text(&v).contains("3 of 2 slots in use"));
    }

    #[test]
    fn status_text_names_runs_without_content() {
        let v = json!({"version": "1", "pid": 7, "listen": "http://127.0.0.1:1/v1", "draining": true,
            "slots": {"max": 4, "free": 1}, "parked": 2, "idle": 1, "locked_addresses": 0,
            "stats": {"uptime_secs": 3700, "requests": 5, "runs_started": 2, "busy_429": 1, "errors": {"invalid_api_key": 3}},
            "keys": {"required": true, "unnamed": 1, "named_live": 2, "file": "/k.json"},
            "runs": [{"id": "abcd1234", "model": "haiku", "route": "messages", "protocol": "anthropic",
                "key": "phone", "age_secs": 30, "parked_secs": 5},
                {"id": "12ab34cd", "model": "haiku", "route": "chat", "protocol": "openai",
                "key": "desk", "age_secs": 90, "parked_secs": 60, "idle": true},
                {"id": "ef015678", "model": "opus", "route": "chat", "protocol": "openai", "key": "app",
                "age_secs": 2, "parked_secs": null, "public": true, "tools": 3, "images": 1, "stream": true,
                "msgs": 41, "sys": 18234, "fmt": false}]});
        let text = status_text(&v);
        assert!(text.contains("up 61m"));
        assert!(text.contains("3 of 4 slots in use, 1 waiting for tool results, 1 idle"), "{text}");
        assert!(text.contains("run 12ab34cd haiku chat openai key desk, age 90s, idle 60s\n"), "{text}");
        assert!(text.contains("DRAINING"));
        assert!(text.contains("run abcd1234 haiku messages anthropic key phone, age 30s, waiting 5s\n"));
        assert!(
            text.contains(
                "run ef015678 opus chat openai key app, age 2s; tools=3 images=1 stream=yes msgs=41 sys=18234 fmt=no\n"
            ),
            "{text}"
        );
        assert!(text.contains("invalid_api_key 3"));
    }
}
