//! The operator's commands: `model-gateway status`, `usage`, `keys ...`, `tui` and `migrate`.
//!
//! `status` asks the running gateway over the admin channel. `keys` works on the keys file
//! directly (a running gateway reads it again within seconds, and is asked to at once when it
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
    /// The words that are not options (a keys subcommand and its label).
    pub words: Vec<String>,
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
                let days = number(value("--expires")?, "--expires")?;
                if !(1..=3650).contains(&days) {
                    return Err("--expires is 1 to 3650 days".into());
                }
                o.expires_days = Some(days);
            }
            "--max-runs" => {
                let runs = number(value("--max-runs")?, "--max-runs")?;
                if !(1..=1024).contains(&runs) {
                    return Err("--max-runs is 1 to 1024".into());
                }
                o.max_runs = Some(runs as usize);
            }
            "--models" => o.models = Some(list_of(value("--models")?)),
            "--routes" => o.routes = Some(list_of(value("--routes")?)),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag} (see --help)")),
            word => o.words.push(word.to_string()),
        }
    }
    Ok(o)
}

impl Opts {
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
        parse_opts(args).and_then(|o| match sub {
            "status" => status(&o),
            "usage" => usage(&o),
            "keys" => keys(&o),
            "public" => public(&o),
            "tui" => crate::tui::run(&o),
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
         models        {}\n\
         effort        {}\n\
         cors          {}\n\
         proxies       {}\n\
         limits        max-runs {} max-body {} max-messages {} max-tools {} max-calls {} max-rounds {}\n\
         \x20             max-system {} max-schema {} max-images {} output-tokens {} ignore-max-tokens-from {}\n\
         \x20             followup-timeout {}s run-timeout {}s heartbeat {}s auth-failures {} lockout {}s\n\
         client note   {}\n\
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
        l.run_timeout.as_secs(),
        l.heartbeat.as_secs(),
        l.auth_failures,
        l.lockout.as_secs(),
        if l.client_note {
            "on (requests with tools are told that the tools run on the client's machine)"
        } else {
            "off"
        },
        match l.thinking {
            crate::config::ThinkingMode::Request => {
                "request (a Claude run thinks when its request asks for thinking or for an effort above low)"
            }
            crate::config::ThinkingMode::Always => "always (the Claude CLI thinks before every answer)",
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
        "runs {} of {} slots in use, {} waiting for tool results{draining}\n",
        n("/slots/max").saturating_sub(n("/slots/free")),
        n("/slots/max"),
        n("/parked")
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
    for run in v["runs"].as_array().into_iter().flatten() {
        let waiting = run["parked_secs"].as_u64().map(|p| format!(", waiting {}", duration(p))).unwrap_or_default();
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
    let dir = o.state_dir()?;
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
    match Client::new(&dir).and_then(|c| c.call(request)) {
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
    let v = Client::new(&o.state_dir()?)?.call(json!({"cmd": "status"}))?;
    Ok(if o.json { format!("{v:#}\n") } else { status_text(&v) })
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
            "  {name:<24} {:>7} req {:>6} runs {:>5} err {:>10} in {:>9} out {:>10} cached {:>8}s\n",
            n("requests"),
            n("runs"),
            n("errors"),
            n("input"),
            n("output"),
            n("cache_read"),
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
    let (u, live) = usage_value(&o.state_dir()?, o.days.unwrap_or(14));
    if o.json {
        return Ok(format!("{u:#}\n"));
    }
    let from = if live { "from the running gateway" } else { "from the usage file (no gateway answers)" };
    Ok(format!("usage {from}\n{}", usage_text(&u)))
}

fn date(secs: u64) -> String {
    crate::log::utc(secs)[..10].to_string()
}

pub fn key_line(k: &KeyRecord) -> String {
    let state = match (k.revoked, k.expires) {
        (Some(r), _) => format!("revoked {}", date(r)),
        (None, Some(e)) if e <= crate::keys::now() => format!("expired {}", date(e)),
        (None, Some(e)) => format!("expires {}", date(e)),
        (None, None) => "live".to_string(),
    };
    let limits = [
        k.max_runs.map(|n| format!("max {n} runs")),
        k.models.as_ref().map(|m| format!("models {}", m.join(","))),
        k.routes.as_ref().map(|r| format!("routes {}", r.join(","))),
    ];
    let limits: Vec<String> = limits.into_iter().flatten().collect();
    format!(
        "{}  {:<24} made {}  {}{}",
        k.id,
        k.label,
        date(k.created),
        state,
        if limits.is_empty() { String::new() } else { format!("  ({})", limits.join("; ")) }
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
    if let Some(routes) = &o.routes {
        if routes.iter().any(|r| !ROUTES.contains(&r.as_str())) {
            return Err("routes are chat, responses, completions and messages".into());
        }
    }
    Ok(KeyOptions {
        expires: o.expires_days.map(|d| keys::now() + d * 86_400),
        max_runs: o.max_runs,
        models: o.models.clone(),
        routes: o.routes.clone(),
    })
}

/// Options that mean something only when a key is made; given with another command they are a
/// mistake that must not pass in silence (`revoke phone --expires 1` revokes, it does not delay).
fn no_key_options(o: &Opts, allow_expires: bool) -> Result<(), String> {
    let given = [
        ("--expires", o.expires_days.is_some() && !allow_expires),
        ("--max-runs", o.max_runs.is_some()),
        ("--models", o.models.is_some()),
        ("--routes", o.routes.is_some()),
    ];
    match given.iter().find(|(_, set)| *set) {
        Some((flag, _)) => Err(format!("{flag} is for `keys new`")),
        None => Ok(()),
    }
}

fn keys(o: &Opts) -> Result<String, String> {
    let path = o.keys_path()?;
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["list"] | [] => {
            no_key_options(o, false)?;
            let file = KeyFile::load(&path)?;
            if o.json {
                // The hashes and salts stay in the file.
                let list: Vec<Value> = file
                    .keys
                    .iter()
                    .map(|k| {
                        json!({"id": k.id, "label": k.label, "created": k.created, "expires": k.expires,
                            "revoked": k.revoked, "max_runs": k.max_runs, "models": k.models, "routes": k.routes})
                    })
                    .collect();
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
        ["prune"] => {
            no_key_options(o, false)?;
            let removed = keys::update(&path, |file| Ok(file.prune()))?;
            Ok(format!("removed {removed} revoked keys from {}\n{}", path.display(), tell_gateway(o)))
        }
        _ => {
            Err("keys takes: list, new <label>, revoke <label|id>, rotate <label|id> [--expires <days>], prune".into())
        }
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
    fn status_text_names_runs_without_content() {
        let v = json!({"version": "1", "pid": 7, "listen": "http://127.0.0.1:1/v1", "draining": true,
            "slots": {"max": 2, "free": 1}, "parked": 1, "locked_addresses": 0,
            "stats": {"uptime_secs": 3700, "requests": 5, "runs_started": 2, "busy_429": 1, "errors": {"invalid_api_key": 3}},
            "keys": {"required": true, "unnamed": 1, "named_live": 2, "file": "/k.json"},
            "runs": [{"id": "abcd1234", "model": "haiku", "route": "messages", "protocol": "anthropic",
                "key": "phone", "age_secs": 30, "parked_secs": 5},
                {"id": "ef015678", "model": "opus", "route": "chat", "protocol": "openai", "key": "app",
                "age_secs": 2, "parked_secs": null, "public": true, "tools": 3, "images": 1, "stream": true,
                "msgs": 41, "sys": 18234, "fmt": false}]});
        let text = status_text(&v);
        assert!(text.contains("up 61m"));
        assert!(text.contains("1 of 2 slots"));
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
