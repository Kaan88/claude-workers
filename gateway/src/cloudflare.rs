//! The gateway's two lists of client addresses at Cloudflare, where the tunnel's requests come
//! from: the addresses that are blocked, and the addresses that alone are let through.
//!
//! The gateway keeps at most two rules of its own among the zone's custom firewall rules (the
//! entrypoint ruleset of the phase `http_request_firewall_custom`), each known by its own fixed
//! description, both with action `block`:
//! - the block list, [`DESCRIPTION`]:
//!   `(http.host eq "<the gateway's public hostname>" and ip.src in {<addresses>})`;
//! - the allow list, [`ALLOW_DESCRIPTION`]:
//!   `(http.host eq "<the gateway's public hostname>" and not ip.src in {<addresses>})`, which
//!   refuses every address that is not on it.
//!
//! Every other rule of the zone belongs to something else and is never read further than its
//! description, never changed and never sent back: a rule is added with POST, changed with PATCH
//! and, when its list becomes empty, removed with DELETE, each on the one rule. The whole ruleset
//! is never written (a PUT would replace the other rules), and a change of one of the two lists
//! never touches the other one.
//!
//! All of this runs in the operator's process (the panel, or the `blocked`, `block`, `unblock`,
//! `allowed`, `allow` and `disallow` commands), with the operator's API token. The serving
//! gateway never holds the token and never talks to Cloudflare.
//!
//! The crate has no HTTPS client, so the calls are made with the system's `curl`. A request is
//! given to it as a config on its standard input (`curl --config -`), so the token is never on
//! a command line; https only, no redirects, a time limit. [`Transport`] stands between the
//! logic and curl, so the tests use a zone of their own making.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::secret::Secret;

/// What the gateway's block rule is known by.
pub const DESCRIPTION: &str = "model-gateway: blocked addresses (managed, do not edit)";
/// What the gateway's allow rule is known by.
pub const ALLOW_DESCRIPTION: &str = "model-gateway: only these addresses are let through (managed, do not edit)";
/// Cloudflare's API.
pub const API: &str = "https://api.cloudflare.com/client/v4";
/// The variable the token may come from instead of a file.
pub const TOKEN_ENV: &str = "MODEL_GATEWAY_CF_TOKEN";
/// The longest expression a custom rule may have, in characters.
pub const MAX_EXPRESSION: usize = 4096;

/// Which of the gateway's two rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum List {
    /// The addresses that are blocked.
    Block,
    /// The addresses that alone are let through; every other one is blocked.
    Allow,
}

impl List {
    /// The rule's description, by which it is found.
    pub fn description(self) -> &'static str {
        match self {
            List::Block => DESCRIPTION,
            List::Allow => ALLOW_DESCRIPTION,
        }
    }

    /// What stands between the hostname and the list in the expression.
    fn test(self) -> &'static str {
        match self {
            List::Block => " and ip.src in {",
            List::Allow => " and not ip.src in {",
        }
    }

    /// The rule in words: `block rule`, `allow rule`.
    pub fn rule_name(self) -> &'static str {
        match self {
            List::Block => "block rule",
            List::Allow => "allow rule",
        }
    }
}

const PHASE: &str = "http_request_firewall_custom";

/// How to switch blocking on, for where it is not: one line.
pub const HOW_TO_ENABLE: &str = "to block addresses at Cloudflare give --cloudflare-zone <zone id>, \
    --cloudflare-host <public hostname> and --cloudflare-token-file <file> (or put them in operator.conf)";

/// An address or a network to block: an IPv4 or IPv6 address, or a CIDR of either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    /// Reads `203.0.113.9`, `203.0.113.0/24`, `2001:db8::1` or `2001:db8:1:2::/64`. The bits
    /// after the prefix are cleared (`203.0.113.9/24` is `203.0.113.0/24`). Refused: what is no
    /// address, this machine, and a network so wide that it would block a large part of the
    /// internet (wider than /16 for IPv4, /32 for IPv6: the widest Cloudflare's own address
    /// rules take).
    pub fn parse(text: &str) -> Result<Net, String> {
        let text = text.trim();
        let bad = || {
            "an address is an IPv4 or IPv6 address or a CIDR, like 203.0.113.9, 203.0.113.0/24 or 2001:db8:1:2::/64"
                .to_string()
        };
        if text.is_empty() || text.len() > 64 {
            return Err(bad());
        }
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => {
                let digits = !prefix.is_empty() && prefix.len() <= 3 && prefix.bytes().all(|b| b.is_ascii_digit());
                (addr, Some(prefix.parse::<u8>().ok().filter(|_| digits).ok_or_else(bad)?))
            }
            None => (text, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| bad())?;
        // A network of IPv4 addresses written inside IPv6 is written as IPv4 or not at all.
        if prefix.is_some() && addr.is_ipv6() && addr.to_canonical().is_ipv4() {
            return Err(bad());
        }
        // An IPv4 address written inside IPv6 is that IPv4 address (as the gateway counts it).
        let addr = if prefix.is_none() { addr.to_canonical() } else { addr };
        let (full, widest) = if addr.is_ipv4() { (32, 16) } else { (128, 32) };
        let prefix = prefix.unwrap_or(full);
        if prefix > full {
            return Err(bad());
        }
        if prefix < widest {
            return Err(format!(
                "/{prefix} is too wide: the widest network that is blocked is /{widest} for {}",
                if addr.is_ipv4() { "IPv4" } else { "IPv6" }
            ));
        }
        let addr = match addr {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(u32::from(v4) & (u32::MAX << (32 - u32::from(prefix))))),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << (128 - u32::from(prefix))))),
        };
        if addr.is_loopback() || addr.is_unspecified() {
            return Err("this machine's own address is never a client at Cloudflare".into());
        }
        Ok(Net { addr, prefix })
    }

    fn full(&self) -> u8 {
        if self.addr.is_ipv4() {
            32
        } else {
            128
        }
    }

    /// Whether every address of `other` is one of this network's.
    pub fn contains(&self, other: &Net) -> bool {
        if self.prefix > other.prefix {
            return false;
        }
        match (self.addr, other.addr) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let mask = u32::MAX << (32 - u32::from(self.prefix));
                u32::from(a) == u32::from(b) & mask
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let mask = u128::MAX << (128 - u32::from(self.prefix));
                u128::from(a) == u128::from(b) & mask
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.prefix == self.full() {
            write!(f, "{}", self.addr)
        } else {
            write!(f, "{}/{}", self.addr, self.prefix)
        }
    }
}

/// A rule's expression for a hostname and a list of addresses.
pub fn expression(list: List, host: &str, nets: &[Net]) -> String {
    let items: Vec<String> = nets.iter().map(Net::to_string).collect();
    format!("(http.host eq \"{host}\"{}{}}})", list.test(), items.join(" "))
}

/// The addresses of an expression the gateway wrote for `host` in the rule of `list`, or why it
/// is not one.
pub fn parse_expression(text: &str, host: &str, list: List) -> Result<Vec<Net>, String> {
    let rest = text.trim().strip_prefix("(http.host eq \"").ok_or("it does not start as the gateway writes it")?;
    let (its_host, rest) = rest.split_once('"').ok_or("its hostname is not closed")?;
    if !its_host.eq_ignore_ascii_case(host) {
        return Err(format!("it is for the hostname {}, not {host}", clean(its_host, 80)));
    }
    let items = rest.strip_prefix(list.test()).and_then(|rest| rest.strip_suffix("})")).ok_or(match list {
        List::Block => "after the hostname it is not `and ip.src in {...})`",
        List::Allow => "after the hostname it is not `and not ip.src in {...})`",
    })?;
    let mut nets = Vec::new();
    for item in items.split_whitespace() {
        nets.push(Net::parse(item).map_err(|_| format!("`{}` in its list is no address", clean(item, 40)))?);
    }
    if nets.is_empty() {
        return Err("its list is empty".into());
    }
    nets.sort();
    nets.dedup();
    Ok(nets)
}

/// Text from outside (Cloudflare's answers, a rule someone edited) as it may be shown: no
/// control characters, bounded.
pub fn clean(text: &str, max: usize) -> String {
    let mut out: String = text.chars().filter(|c| !c.is_control()).take(max).collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}

/// What the Cloudflare calls need.
#[derive(Debug, Clone)]
pub struct Settings {
    pub token: Secret,
    pub zone: String,
    pub host: String,
    /// The account's id, for Cloudflare Access (see `access`); none when it is not given.
    pub account: Option<String>,
    /// The API's base URL, without a slash at its end.
    pub api: String,
}

/// The settings from the operator's options: none when blocking is not set up at all, an error
/// when it is set up in part or wrongly. The token comes from `--cloudflare-token-file` (read
/// as the key file is: refused on Unix when group or others can read it) or, without one, from
/// the environment variable [`TOKEN_ENV`]; never from the command line.
pub fn settings(o: &crate::ctl::Opts, env: &dyn Fn(&str) -> Option<String>) -> Result<Option<Settings>, String> {
    let from_env = env(TOKEN_ENV).filter(|t| !t.trim().is_empty());
    if o.cf_zone.is_none() && o.cf_host.is_none() && o.cf_token_file.is_none() && o.cf_account.is_none() {
        // A token in the environment alone says nothing about which zone: not set up.
        return Ok(None);
    }
    let missing = |what: &str| format!("blocking at Cloudflare is set up in part: {what} is missing ({HOW_TO_ENABLE})");
    let zone = o.cf_zone.clone().ok_or_else(|| missing("--cloudflare-zone"))?.to_ascii_lowercase();
    let host = o.cf_host.clone().ok_or_else(|| missing("--cloudflare-host"))?.to_ascii_lowercase();
    let token = match &o.cf_token_file {
        Some(path) => crate::keys::read_private(path, "the Cloudflare token file", 4096)?
            .ok_or("the Cloudflare token file does not exist")?,
        None => from_env.ok_or_else(|| missing(&format!("--cloudflare-token-file (or the variable {TOKEN_ENV})")))?,
    };
    let token = token.trim().to_string();
    if zone.len() != 32 || !zone.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("--cloudflare-zone is the zone's id: 32 hex digits (the zone's Overview page shows it)".into());
    }
    let account = o.cf_account.as_ref().map(|a| a.to_ascii_lowercase());
    if account.as_ref().is_some_and(|a| a.len() != 32 || !a.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(
            "--cloudflare-account is the account's id: 32 hex digits (the dashboard's URL and Overview show it)".into(),
        );
    }
    let label = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if host.len() > 253 || !host.contains('.') || !host.split('.').all(label) {
        return Err("--cloudflare-host is the gateway's public hostname, like gateway.example.org".into());
    }
    // What a Cloudflare token is made of; anything else is not one and would not go into a
    // header as it is. The message never holds the token.
    if !(20..=400).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
        return Err("the Cloudflare token is not a token (letters, digits, _ - . ; one line)".into());
    }
    let api = match &o.cf_api {
        None => API.to_string(),
        Some(api) => {
            let api = api.trim_end_matches('/').to_string();
            let plain = api.bytes().all(|b| b.is_ascii_alphanumeric() || b":/._-[]".contains(&b));
            // Plain http only to this machine: that is for the tests' own server.
            let local = ["http://127.0.0.1:", "http://[::1]:"].iter().any(|p| api.starts_with(p));
            if !plain || !(api.starts_with("https://") || local) {
                return Err("--cloudflare-api is an https:// URL (plain http only to 127.0.0.1, for tests)".into());
            }
            api
        }
    };
    Ok(Some(Settings { token: Secret::new(token), zone, host, account, api }))
}

/// One answer of the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// How a request gets to the API. An error is one of the transport itself (no curl, no
/// network), in words for the operator; an answer of the API, whatever its status, is `Ok`.
pub trait Transport: Send + Sync {
    fn send(&self, settings: &Settings, method: &str, path: &str, body: Option<&str>) -> Result<Response, String>;
}

/// The system's curl.
#[derive(Debug, Clone)]
pub struct Curl {
    pub program: PathBuf,
}

impl Default for Curl {
    fn default() -> Self {
        Curl { program: PathBuf::from("curl") }
    }
}

/// A value in a curl config file: in double quotes, with `\` and `"` escaped.
fn quoted(value: &str) -> Result<String, String> {
    if value.chars().any(char::is_control) {
        return Err("a value for curl holds a control character".into());
    }
    Ok(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// The config curl reads from its standard input for one request. The token is in here and
/// nowhere else.
pub fn curl_config(settings: &Settings, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    let url = format!("{}/{path}", settings.api);
    // Only https, and no step from https to anything else; the tests' own server on this
    // machine is the one exception.
    let proto = if url.starts_with("https://") { "=https" } else { "=http" };
    let mut config = format!(
        "url = {}\nrequest = {}\nheader = {}\nproto = \"{proto}\"\nproto-redir = \"{proto}\"\nmax-redirs = 0\n\
         fail-with-body\nsilent\nshow-error\nconnect-timeout = 10\nmax-time = 30\nwrite-out = \"\\n%{{http_code}}\"\n",
        quoted(&url)?,
        quoted(method)?,
        quoted(&format!("Authorization: Bearer {}", settings.token.expose()))?,
    );
    if let Some(body) = body {
        config += &format!("header = \"Content-Type: application/json\"\ndata-binary = {}\n", quoted(body)?);
    }
    Ok(config)
}

impl Transport for Curl {
    fn send(&self, settings: &Settings, method: &str, path: &str, body: Option<&str>) -> Result<Response, String> {
        let config = curl_config(settings, method, path, body)?;
        let mut command = Command::new(&self.program);
        // `--disable` first: no curlrc of the user changes what is sent or where.
        command
            .args(["--disable", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!(
                "curl was not found (`{}`): the Cloudflare calls are made with the system's curl. Install curl \
                 (Windows 10 and later and most Linux systems have it) and try again",
                self.program.display()
            ),
            _ => "curl cannot be started".to_string(),
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            // A curl that ends early (an option it does not know) closes the pipe: its exit says why.
            let _ = stdin.write_all(config.as_bytes());
        }
        let out = child.wait_with_output().map_err(|_| "curl did not finish".to_string())?;
        let said = clean(String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or(""), 200);
        let code = out.status.code();
        // 22: an answer with a status of 400 or more; its body is there all the same (--fail-with-body).
        if !matches!(code, Some(0 | 22)) {
            return Err(match code {
                Some(2) => {
                    "this curl is too old for the options the gateway gives it (it needs curl 7.76 or newer)".into()
                }
                Some(5 | 6) => format!("curl cannot find Cloudflare's API in the DNS ({said})"),
                Some(7) => format!("curl cannot connect to Cloudflare's API ({said})"),
                Some(28) => "Cloudflare's API did not answer within 30 s".into(),
                Some(35 | 51 | 58 | 60 | 77) => format!("curl does not trust the API's certificate ({said})"),
                Some(47) => "Cloudflare's API answered with a redirect, which is not followed".into(),
                Some(n) => format!("curl failed with exit code {n} ({said})"),
                None => "curl was ended".into(),
            });
        }
        if out.stdout.len() > 4 << 20 {
            return Err("Cloudflare's answer is larger than 4 MiB".into());
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (body, status) = text.rsplit_once('\n').unwrap_or(("", &text));
        let status: u16 = status.trim().parse().map_err(|_| "curl did not say the answer's status".to_string())?;
        Ok(Response { status, body: body.to_string() })
    }
}

/// One of the gateway's rules in the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    /// There is none: nothing is listed.
    None,
    /// The rule as the gateway writes it.
    Ours { id: String, nets: Vec<Net> },
    /// The rule carries the gateway's description but someone changed it by hand: its
    /// expression is not one the gateway writes (or its action is not `block`, or it is
    /// switched off). It is shown and not overwritten unless the operator says so.
    Edited { id: String, expression: String, why: String },
}

/// What the zone holds, as far as it concerns the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The entrypoint ruleset's id.
    pub ruleset: String,
    /// The block list.
    pub block: Rule,
    /// The allow list.
    pub allow: Rule,
    /// The zone's custom rules that are neither of the gateway's two. Never touched.
    pub others: usize,
}

impl Snapshot {
    pub fn rule(&self, list: List) -> &Rule {
        match list {
            List::Block => &self.block,
            List::Allow => &self.allow,
        }
    }

    /// The addresses of a list now (none when its rule is missing or was edited).
    pub fn nets(&self, list: List) -> &[Net] {
        match self.rule(list) {
            Rule::Ours { nets, .. } => nets,
            _ => &[],
        }
    }
}

/// The first error message of an answer of the API, when it has one.
fn api_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let message = v["errors"][0]["message"].as_str().unwrap_or("");
    if message.is_empty() {
        String::new()
    } else {
        format!(" Cloudflare says: {}", clean(message, 200))
    }
}

/// An answer that is not a success, in words that say what to do. `writing`: the request was
/// one that changes the rule.
fn refusal(response: &Response, writing: bool) -> String {
    let said = api_message(&response.body);
    match response.status {
        401 => format!("Cloudflare does not accept the API token (401): it is wrong, expired or revoked.{said}"),
        403 if writing => format!(
            "Cloudflare refused the change (403): the API token may read the zone's custom rules but not change \
             them. Give the token the permission Zone > Zone WAF > Edit for this zone.{said}"
        ),
        403 => format!(
            "Cloudflare refused to show the zone's custom rules (403): the API token lacks the permission \
             Zone > Zone WAF > Edit for this zone (or the zone id is another zone's).{said}"
        ),
        404 if !writing => format!(
            "the zone has no custom-rules ruleset yet (404), and the gateway does not make one blindly. Make any \
             custom rule once in the Cloudflare dashboard (Security > WAF > Custom rules; it can be deleted \
             again), which creates the ruleset; then try again. (Also check --cloudflare-zone.){said}"
        ),
        404 => {
            format!("the rule or the ruleset is gone (404): someone changed the zone meanwhile. Read it again.{said}")
        }
        429 => format!(
            "Cloudflare's rate limit is reached (429). Nothing was changed by this request; wait a few minutes and \
             try again.{said}"
        ),
        status if status >= 500 => format!("Cloudflare's API failed ({status}). Try again later.{said}"),
        status => format!("Cloudflare refused the request ({status}).{said}"),
    }
}

/// An id from the API as it may stand in a path.
fn id_of(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_string)
}

/// Reads what the zone holds.
pub fn read(transport: &dyn Transport, settings: &Settings) -> Result<Snapshot, String> {
    let path = format!("zones/{}/rulesets/phases/{PHASE}/entrypoint", settings.zone);
    let response = transport.send(settings, "GET", &path, None)?;
    if response.status != 200 {
        return Err(refusal(&response, false));
    }
    let v: Value = serde_json::from_str(&response.body).map_err(|_| "Cloudflare's answer is not JSON".to_string())?;
    let ruleset = id_of(&v["result"]["id"]).ok_or("Cloudflare's answer names no ruleset")?;
    let rules = v["result"]["rules"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let find = |list: List| -> Result<(Rule, usize), String> {
        let ours: Vec<&Value> = rules.iter().filter(|r| r["description"] == list.description()).collect();
        let rule = match ours.as_slice() {
            [] => Rule::None,
            [rule] => {
                let id = id_of(&rule["id"]).ok_or("the gateway's rule has no id in Cloudflare's answer")?;
                let text = rule["expression"].as_str().unwrap_or("");
                let action = rule["action"].as_str().unwrap_or("");
                let edited = |why: String| Rule::Edited { id: id.clone(), expression: clean(text, 600), why };
                match parse_expression(text, &settings.host, list) {
                    _ if action != "block" => edited(format!("its action is `{}`, not `block`", clean(action, 30))),
                    _ if rule["enabled"] == false => edited("it is switched off".to_string()),
                    Ok(nets) => Rule::Ours { id, nets },
                    Err(why) => edited(why),
                }
            }
            _ => {
                return Err(format!(
                    "{} rules of the zone carry the description of the gateway's {} (\"{}\"); it keeps exactly one \
                     and cannot tell which is meant. Delete the extra ones in the Cloudflare dashboard (Security > \
                     WAF > Custom rules)",
                    ours.len(),
                    list.rule_name(),
                    list.description()
                ))
            }
        };
        Ok((rule, ours.len()))
    };
    let (block, blocks) = find(List::Block)?;
    let (allow, allows) = find(List::Allow)?;
    Ok(Snapshot { ruleset, block, allow, others: rules.len() - blocks - allows })
}

/// What adding (`add`) or removing an address would do to a list as it is in `snapshot`: the
/// list after it, or why there is nothing to do. `overwrite`: an edited rule is replaced (only
/// when adding).
pub fn plan(
    snapshot: &Snapshot,
    list: List,
    net: Net,
    add: bool,
    overwrite: bool,
    host: &str,
) -> Result<Vec<Net>, String> {
    let (listed, verb) = match list {
        List::Block => ("blocked", "unblock"),
        List::Allow => ("allowed", "remove"),
    };
    let nets = match snapshot.rule(list) {
        Rule::Edited { .. } if add && overwrite => Vec::new(),
        Rule::Edited { expression, why, .. } => {
            return Err(format!(
                "the gateway's {} at Cloudflare was changed by hand and is not overwritten: {why}. Its expression \
                 is: {expression} . Mend or delete the rule in the dashboard, or add an address and confirm that the \
                 rule is to be replaced",
                list.rule_name()
            ))
        }
        Rule::Ours { nets, .. } => nets.clone(),
        Rule::None => Vec::new(),
    };
    let mut after = nets.clone();
    if add {
        if let Some(by) = nets.iter().find(|n| n.contains(&net)) {
            return Err(if *by == net {
                format!("{net} is {listed} already")
            } else {
                format!("{net} is {listed} already, by {by}")
            });
        }
        // What the new network covers needs no entry of its own any more.
        after.retain(|n| !net.contains(n));
        after.push(net);
        after.sort();
        let length = expression(list, host, &after).chars().count();
        if length > MAX_EXPRESSION {
            return Err(format!(
                "the list is full: with {net} the rule's expression would be {length} characters and Cloudflare \
                 takes {MAX_EXPRESSION}. Take out addresses that are no longer needed, or name a network instead \
                 of its single addresses"
            ));
        }
    } else {
        if !nets.contains(&net) {
            return Err(match nets.iter().find(|n| n.contains(&net)) {
                Some(by) => format!("{net} has no entry of its own: it is {listed} by {by}; {verb} that"),
                None => format!("{net} is not {listed}"),
            });
        }
        after.retain(|n| *n != net);
    }
    Ok(after)
}

/// The confirmation's sentence: exactly what adding or removing an address will change at
/// Cloudflare.
pub fn sentence(snapshot: &Snapshot, list: List, net: Net, add: bool, after: &[Net], settings: &Settings) -> String {
    let (zone, host) = (&settings.zone, &settings.host);
    let count = |n: usize| if n == 1 { "1 address".to_string() } else { format!("{n} addresses") };
    let mut untouched = match snapshot.others {
        0 => String::new(),
        1 => " The zone's 1 other custom rule is not touched.".to_string(),
        n => format!(" The zone's {n} other custom rules are not touched."),
    };
    let other = match list {
        List::Block => List::Allow,
        List::Allow => List::Block,
    };
    if *snapshot.rule(other) != Rule::None {
        untouched += &format!(" The gateway's {} is not touched.", other.rule_name());
    }
    // An address on both lists is kept out: the block rule wins.
    let both = match (list, add) {
        (List::Block, true) if snapshot.nets(List::Allow).iter().any(|n| n.contains(&net)) => {
            " It is on the allow list too; the block rule keeps it out all the same."
        }
        (List::Allow, true) if snapshot.nets(List::Block).iter().any(|n| n.contains(&net)) => {
            " It is on the block list too, which keeps it out all the same."
        }
        _ => "",
    };
    let rule = snapshot.rule(list);
    let text = match (list, rule, add) {
        (List::Block, Rule::None, _) => format!(
            "Block {net} at Cloudflare? This adds one rule to the custom firewall rules of zone {zone}: \
             \"{DESCRIPTION}\", action block, for requests to {host} from {net}."
        ),
        (List::Block, Rule::Edited { expression, .. }, _) => format!(
            "Block {net} at Cloudflare? The gateway's block rule in zone {zone} was changed by hand. This REPLACES \
             its expression, which is now: {expression} , with one that blocks only {net} for {host}, sets its \
             action to block and switches it on."
        ),
        (List::Block, Rule::Ours { nets, .. }, true) => format!(
            "Block {net} at Cloudflare? This changes the gateway's block rule in zone {zone} from {} to {}: \
             requests to {host} from {net} are blocked too.",
            count(nets.len()),
            count(after.len())
        ),
        (List::Block, Rule::Ours { .. }, false) if after.is_empty() => format!(
            "Unblock {net} at Cloudflare? {net} is the last address in the list: this deletes the gateway's block \
             rule from zone {zone}, and nothing is blocked for {host} any more."
        ),
        (List::Block, Rule::Ours { nets, .. }, false) => format!(
            "Unblock {net} at Cloudflare? This changes the gateway's block rule in zone {zone} from {} to {}: \
             requests to {host} from {net} are let through again.",
            count(nets.len()),
            count(after.len())
        ),
        (List::Allow, Rule::None, _) => format!(
            "Allow {net} at Cloudflare, and refuse every other address? This adds one rule to the custom firewall \
             rules of zone {zone}: \"{ALLOW_DESCRIPTION}\", action block, for requests to {host} from every address \
             but {net}. From then on every other address is refused at Cloudflare for {host}, whether Cloudflare \
             Access would let it through (a bypass policy) or not: the zone's custom rules run before Access."
        ),
        (List::Allow, Rule::Edited { expression, .. }, _) => format!(
            "Allow {net} at Cloudflare, and refuse every other address? The gateway's allow rule in zone {zone} was \
             changed by hand. This REPLACES its expression, which is now: {expression} , with one that lets only \
             {net} through to {host} and refuses every other address, sets its action to block and switches it on."
        ),
        (List::Allow, Rule::Ours { nets, .. }, true) => format!(
            "Allow {net} at Cloudflare? This changes the gateway's allow rule in zone {zone} from {} to {}: requests \
             to {host} from {net} are let through too (Cloudflare Access and the keys still apply).",
            count(nets.len()),
            count(after.len())
        ),
        (List::Allow, Rule::Ours { .. }, false) if after.is_empty() => format!(
            "Remove {net}, the last allowed address, at Cloudflare? This deletes the gateway's allow rule from zone \
             {zone}: {host} is open to every address again, as far as Cloudflare Access, the block rule and the \
             keys let it."
        ),
        (List::Allow, Rule::Ours { nets, .. }, false) => format!(
            "Remove {net} from the allowed addresses at Cloudflare? This changes the gateway's allow rule in zone \
             {zone} from {} to {}: requests to {host} from {net} are refused at Cloudflare.",
            count(nets.len()),
            count(after.len())
        ),
    };
    format!("{text}{both}{untouched}")
}

/// Brings the rule of `list` to `after`, starting from `snapshot`: one request on the one rule.
fn write(
    transport: &dyn Transport,
    settings: &Settings,
    snapshot: &Snapshot,
    list: List,
    after: &[Net],
) -> Result<(), String> {
    let rules = format!("zones/{}/rulesets/{}/rules", settings.zone, snapshot.ruleset);
    let body = json!({"description": list.description(), "action": "block", "enabled": true,
        "expression": expression(list, &settings.host, after)})
    .to_string();
    let id = match snapshot.rule(list) {
        Rule::None => None,
        Rule::Ours { id, .. } | Rule::Edited { id, .. } => Some(id),
    };
    let response = match (id, after.is_empty()) {
        (None, true) => return Ok(()),
        (None, false) => transport.send(settings, "POST", &rules, Some(&body))?,
        (Some(id), false) => transport.send(settings, "PATCH", &format!("{rules}/{id}"), Some(&body))?,
        (Some(id), true) => transport.send(settings, "DELETE", &format!("{rules}/{id}"), None)?,
    };
    if !(200..300).contains(&response.status) {
        return Err(refusal(&response, true));
    }
    Ok(())
}

/// Adds an address to a list or removes it: reads the zone, changes the gateway's rule of that
/// list, and reads the zone again. What comes back is what Cloudflare holds after the change,
/// read from it, not what was sent.
pub fn change(
    transport: &dyn Transport,
    settings: &Settings,
    list: List,
    net: Net,
    add: bool,
    overwrite: bool,
) -> Result<Snapshot, String> {
    let before = read(transport, settings)?;
    let after = plan(&before, list, net, add, overwrite, &settings.host)?;
    write(transport, settings, &before, list, &after)?;
    let now = read(transport, settings)
        .map_err(|e| format!("the change was sent and Cloudflare took it, but reading the rule back failed: {e}"))?;
    if now.nets(list) != after.as_slice() || matches!(now.rule(list), Rule::Edited { .. }) {
        let holds: Vec<String> = now.nets(list).iter().map(Net::to_string).collect();
        return Err(format!(
            "Cloudflare took the change, but the rule it holds now is not what was asked for (someone else changed \
             it at the same moment?). It lists: {}",
            if holds.is_empty() { "nothing".to_string() } else { holds.join(" ") }
        ));
    }
    Ok(now)
}

/// What the zone holds of one list, as lines of text (for `model-gateway blocked` and `allowed`).
pub fn snapshot_text(snapshot: &Snapshot, list: List, settings: &Settings) -> String {
    let others = match snapshot.others {
        0 => "The zone has no other custom rule.".to_string(),
        1 => "The zone's 1 other custom rule is not the gateway's and is never touched.".to_string(),
        n => format!("The zone's {n} other custom rules are not the gateway's and are never touched."),
    };
    let (host, zone) = (&settings.host, &settings.zone);
    let addresses = |n: usize| if n == 1 { "1 address".to_string() } else { format!("{n} addresses") };
    match (list, snapshot.rule(list)) {
        (List::Block, Rule::None) => format!(
            "no address is blocked at Cloudflare for {host} (the gateway has no block rule in zone {zone})\n{others}\n"
        ),
        (List::Allow, Rule::None) => format!(
            "no allow list at Cloudflare for {host}: every address may come (the gateway has no allow rule in zone \
             {zone})\n{others}\n"
        ),
        (List::Block, Rule::Ours { nets, .. }) => {
            let mut out = format!("blocked at Cloudflare for {host} (zone {zone}, rule \"{DESCRIPTION}\"):\n");
            for net in nets {
                out += &format!("  {net}\n");
            }
            out + &format!("{} blocked. {others}\n", addresses(nets.len()))
        }
        (List::Allow, Rule::Ours { nets, .. }) => {
            let mut out = format!(
                "only these addresses are let through at Cloudflare for {host} (zone {zone}, rule \
                 \"{ALLOW_DESCRIPTION}\"):\n"
            );
            for net in nets {
                out += &format!("  {net}\n");
            }
            out + &format!("{} allowed; every other address is refused. {others}\n", addresses(nets.len()))
        }
        (_, Rule::Edited { expression, why, .. }) => format!(
            "the gateway's {} in zone {zone} was changed by hand and cannot be read: {why}\nits expression: \
             {expression}\nIt is not overwritten unless you say so (`{} <address> --overwrite`). {others}\n",
            list.rule_name(),
            match list {
                List::Block => "block",
                List::Allow => "allow",
            }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(text: &str) -> Net {
        Net::parse(text).unwrap()
    }

    #[test]
    fn addresses_are_read_checked_and_made_plain() {
        for (given, plain) in [
            ("203.0.113.9", "203.0.113.9"),
            (" 203.0.113.9/32 ", "203.0.113.9"),
            ("203.0.113.9/24", "203.0.113.0/24"),
            ("10.20.0.0/16", "10.20.0.0/16"),
            ("2001:db8:1:2::7", "2001:db8:1:2::7"),
            ("2001:DB8:1:2:ffff::1/64", "2001:db8:1:2::/64"),
            ("2001:db8::/32", "2001:db8::/32"),
            ("2001:db8::1/128", "2001:db8::1"),
            ("::ffff:198.51.100.4", "198.51.100.4"),
        ] {
            assert_eq!(net(given).to_string(), plain, "{given}");
            assert_eq!(net(plain).to_string(), plain, "what is written is read back as it is");
        }
        for bad in [
            "",
            "example.org",
            "203.0.113",
            "203.0.113.9/33",
            "203.0.113.9/",
            "203.0.113.9/8",
            "0.0.0.0/0",
            "::/0",
            "2001:db8::/16",
            "127.0.0.1",
            "::1",
            "0.0.0.0",
            "203.0.113.9 or true",
            "203.0.113.9}",
            "1.2.3.4/+8",
            "1.2.3.4/024x",
            "{1.2.3.4}",
            "1.2.3.4\n5.6.7.8",
            "::ffff:1.2.3.4/120",
        ] {
            assert!(Net::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Net::parse("10.0.0.0/8").unwrap_err().contains("too wide"));
        assert!(net("203.0.113.0/24").contains(&net("203.0.113.9")));
        assert!(net("203.0.113.9").contains(&net("203.0.113.9")));
        assert!(!net("203.0.113.9").contains(&net("203.0.113.0/24")));
        assert!(!net("203.0.113.0/24").contains(&net("203.0.114.9")));
        assert!(net("2001:db8:1:2::/64").contains(&net("2001:db8:1:2:9::1")));
        assert!(!net("2001:db8:1:2::/64").contains(&net("203.0.113.9")));
    }

    #[test]
    fn the_expression_is_written_and_read_back() {
        let nets = vec![net("198.51.100.4"), net("203.0.113.0/24"), net("2001:db8:1:2::/64")];
        let text = expression(List::Block, "gateway.example.org", &nets);
        assert_eq!(
            text,
            "(http.host eq \"gateway.example.org\" and ip.src in {198.51.100.4 203.0.113.0/24 2001:db8:1:2::/64})"
        );
        assert_eq!(parse_expression(&text, "gateway.example.org", List::Block).unwrap(), nets);
        assert_eq!(parse_expression(&text, "Gateway.Example.org", List::Block).unwrap(), nets);
        for (edited, why) in [
            ("(http.host eq \"other.example.org\" and ip.src in {198.51.100.4})", "for the hostname other.example.org"),
            ("(ip.src in {198.51.100.4})", "does not start"),
            ("(http.host eq \"gateway.example.org\" and ip.src in {198.51.100.4}) or true", "after the hostname"),
            ("(http.host eq \"gateway.example.org\" and ip.src in {198.51.100.4 $bad_list})", "is no address"),
            ("(http.host eq \"gateway.example.org\" and ip.src in {})", "empty"),
            ("(http.host eq \"gateway.example.org\" and not ip.src in {198.51.100.4})", "after the hostname"),
            ("", "does not start"),
        ] {
            let said = parse_expression(edited, "gateway.example.org", List::Block).unwrap_err();
            assert!(said.contains(why), "{edited}: {said}");
        }
    }

    fn opts(zone: Option<&str>, host: Option<&str>, file: Option<PathBuf>) -> crate::ctl::Opts {
        crate::ctl::Opts {
            cf_zone: zone.map(str::to_string),
            cf_host: host.map(str::to_string),
            cf_token_file: file,
            ..Default::default()
        }
    }

    const ZONE: &str = "0123456789abcdef0123456789abcdef";
    const TOKEN: &str = "test-token-AbCdEf0123456789_not-real-0000";

    #[test]
    fn the_settings_are_whole_or_not_there() {
        let none = |_: &str| None;
        let token = |name: &str| (name == TOKEN_ENV).then(|| TOKEN.to_string());
        assert!(settings(&opts(None, None, None), &none).unwrap().is_none());
        assert!(settings(&opts(None, None, None), &token).unwrap().is_none(), "a token alone names no zone");
        let s = settings(&opts(Some(ZONE), Some("Gateway.Example.org"), None), &token).unwrap().unwrap();
        assert_eq!((s.zone.as_str(), s.host.as_str(), s.api.as_str()), (ZONE, "gateway.example.org", API));
        assert_eq!(s.token.expose(), TOKEN);
        for (o, said) in [
            (opts(Some(ZONE), None, None), "--cloudflare-host is missing"),
            (opts(None, Some("gateway.example.org"), None), "--cloudflare-zone is missing"),
            (opts(Some("example.org"), Some("gateway.example.org"), None), "32 hex digits"),
            (opts(Some(ZONE), Some("gateway\" or true"), None), "public hostname"),
            (opts(Some(ZONE), Some("localhost"), None), "public hostname"),
            (opts(Some(ZONE), Some("-x.example.org"), None), "public hostname"),
        ] {
            let e = settings(&o, &token).unwrap_err();
            assert!(e.contains(said), "{e}");
        }
        let e = settings(&opts(Some(ZONE), Some("gateway.example.org"), None), &none).unwrap_err();
        assert!(e.contains("--cloudflare-token-file") && e.contains(TOKEN_ENV), "{e}");
        // A token that is not one is refused without being shown.
        for bad in [
            "short",
            "has space in it 0123456789abcdef",
            "line\nbreak0123456789abcdefghij",
            "quote\"0123456789abcdefghijk",
        ] {
            let env = |name: &str| (name == TOKEN_ENV).then(|| bad.to_string());
            let e = settings(&opts(Some(ZONE), Some("gateway.example.org"), None), &env).unwrap_err();
            assert!(e.contains("is not a token") && !e.contains(bad), "{e}");
        }
        // The token file: read as it is written, a missing one said, the file wins over the variable.
        let dir = std::env::temp_dir().join(format!("gateway-cf-{}", crate::secret::random_hex(6).unwrap()));
        let file = dir.join("cf-token");
        let o = opts(Some(ZONE), Some("gateway.example.org"), Some(file.clone()));
        assert!(settings(&o, &token).unwrap_err().contains("does not exist"));
        crate::keys::write_private(&file, b"file-token-AbCdEf0123456789_not-real\n").unwrap();
        assert_eq!(settings(&o, &token).unwrap().unwrap().token.expose(), "file-token-AbCdEf0123456789_not-real");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            let e = settings(&o, &token).unwrap_err();
            assert!(e.contains("open to group or others"), "{e}");
        }
        let _ = std::fs::remove_dir_all(dir);
        // Another base URL: https, or plain http to this machine only.
        for (api, ok) in [
            ("https://api.example.test/client/v4/", true),
            ("http://127.0.0.1:8080/client/v4", true),
            ("http://[::1]:8080", true),
            ("http://api.example.test/client/v4", false),
            ("http://127.0.0.1.example.test:80", false),
            ("https://api.example.test/\"x", false),
            ("ftp://127.0.0.1:1", false),
        ] {
            let mut o = opts(Some(ZONE), Some("gateway.example.org"), None);
            o.cf_api = Some(api.to_string());
            assert_eq!(settings(&o, &token).is_ok(), ok, "{api}");
        }
    }

    #[test]
    fn the_request_for_curl_holds_the_token_only_in_its_config() {
        let s = Settings {
            token: Secret::new(TOKEN.into()),
            zone: ZONE.into(),
            host: "gateway.example.org".into(),
            account: None,
            api: API.into(),
        };
        let body =
            json!({"expression": expression(List::Block, &s.host, &[net("203.0.113.9")]), "description": DESCRIPTION})
                .to_string();
        let config = curl_config(&s, "PATCH", "zones/z/rulesets/r/rules/x", Some(&body)).unwrap();
        let lines: Vec<&str> = config.lines().collect();
        assert_eq!(lines[0], "url = \"https://api.cloudflare.com/client/v4/zones/z/rulesets/r/rules/x\"");
        assert_eq!(lines[1], "request = \"PATCH\"");
        assert_eq!(lines[2], format!("header = \"Authorization: Bearer {TOKEN}\""));
        for line in
            ["proto = \"=https\"", "proto-redir = \"=https\"", "max-redirs = 0", "fail-with-body", "max-time = 30"]
        {
            assert!(lines.contains(&line), "{line}");
        }
        // The body's quotes and backslashes are escaped, so curl reads back exactly the body.
        let data = lines.iter().find_map(|l| l.strip_prefix("data-binary = \"")).unwrap().strip_suffix('"').unwrap();
        let mut back = String::new();
        let mut chars = data.chars();
        while let Some(c) = chars.next() {
            back.push(if c == '\\' { chars.next().unwrap() } else { c });
        }
        assert_eq!(back, body);
        assert!(!config.contains("location"), "redirects are never followed");
        // The tests' own server on this machine is the one place plain http goes to.
        let local = Settings { api: "http://127.0.0.1:9".into(), ..s.clone() };
        assert!(curl_config(&local, "GET", "x", None).unwrap().contains("proto = \"=http\"\n"));
        assert!(curl_config(&s, "GET", "x\ny", None).is_err());
        // A missing curl is its own message.
        let missing = Curl { program: PathBuf::from("no-such-curl-program") };
        let e = missing.send(&s, "GET", "x", None).unwrap_err();
        assert!(e.contains("curl was not found") && !e.contains(TOKEN), "{e}");
        assert!(!format!("{s:?}").contains(TOKEN), "the settings do not show the token");
    }

    #[test]
    fn plans_say_what_changes_and_refuse_what_does_nothing() {
        let s = Settings {
            token: Secret::new(TOKEN.into()),
            zone: ZONE.into(),
            host: "gateway.example.org".into(),
            account: None,
            api: API.into(),
        };
        let snap = |rule: Rule| Snapshot { ruleset: "r1".into(), block: rule, allow: Rule::None, others: 1 };
        let ours = |list: &[&str]| Rule::Ours { id: "x1".into(), nets: list.iter().map(|n| net(n)).collect() };
        let a = net("203.0.113.9");
        // The first address adds the rule.
        let none = snap(Rule::None);
        let after = plan(&none, List::Block, a, true, false, &s.host).unwrap();
        assert_eq!(after, [a]);
        let said = sentence(&none, List::Block, a, true, &after, &s);
        assert!(said.starts_with("Block 203.0.113.9 at Cloudflare? This adds one rule"), "{said}");
        assert!(said.contains(DESCRIPTION) && said.contains(ZONE) && said.contains("gateway.example.org"), "{said}");
        assert!(said.ends_with("The zone's 1 other custom rule is not touched."), "{said}");
        assert!(plan(&none, List::Block, a, false, false, &s.host).unwrap_err().contains("is not blocked"));
        // A second one changes it; a network takes the place of the addresses it covers.
        let one = snap(ours(&["203.0.113.9"]));
        let b = net("198.51.100.4");
        let after = plan(&one, List::Block, b, true, false, &s.host).unwrap();
        assert_eq!(after, [b, a], "kept in order");
        assert!(sentence(&one, List::Block, b, true, &after, &s).contains("from 1 address to 2 addresses"));
        assert_eq!(plan(&one, List::Block, a, true, false, &s.host).unwrap_err(), "203.0.113.9 is blocked already");
        let wide = net("203.0.113.0/24");
        assert_eq!(plan(&one, List::Block, wide, true, false, &s.host).unwrap(), [wide]);
        let covered = snap(ours(&["203.0.113.0/24"]));
        assert_eq!(
            plan(&covered, List::Block, a, true, false, &s.host).unwrap_err(),
            "203.0.113.9 is blocked already, by 203.0.113.0/24"
        );
        let e = plan(&covered, List::Block, a, false, false, &s.host).unwrap_err();
        assert!(e.contains("blocked by 203.0.113.0/24; unblock that"), "{e}");
        // Unblocking the last one deletes the rule, and says so.
        let after = plan(&one, List::Block, a, false, false, &s.host).unwrap();
        assert!(after.is_empty());
        let said = sentence(&one, List::Block, a, false, &after, &s);
        assert!(
            said.starts_with("Unblock 203.0.113.9 at Cloudflare?") && said.contains("deletes the gateway's block rule"),
            "{said}"
        );
        let two = snap(ours(&["198.51.100.4", "203.0.113.9"]));
        let after = plan(&two, List::Block, a, false, false, &s.host).unwrap();
        assert!(sentence(&two, List::Block, a, false, &after, &s).contains("from 2 addresses to 1 address"));
        // A rule changed by hand: shown, refused, and replaced only when that is said.
        let edited = snap(Rule::Edited {
            id: "x1".into(),
            expression: "(ip.src eq 1.2.3.4)".into(),
            why: "it does not start as the gateway writes it".into(),
        });
        for block in [true, false] {
            let e = plan(&edited, List::Block, a, block, false, &s.host).unwrap_err();
            assert!(e.contains("changed by hand") && e.contains("(ip.src eq 1.2.3.4)"), "{e}");
        }
        assert!(plan(&edited, List::Block, a, false, true, &s.host).is_err(), "an unblock never replaces it");
        let after = plan(&edited, List::Block, a, true, true, &s.host).unwrap();
        assert_eq!(after, [a]);
        let said = sentence(&edited, List::Block, a, true, &after, &s);
        assert!(said.contains("REPLACES") && said.contains("(ip.src eq 1.2.3.4)"), "{said}");
        // The list has an end: Cloudflare's limit on an expression.
        let many: Vec<Net> = (0..400u32).map(|n| net(&format!("203.{}.{}.77", n / 250, n % 250))).collect();
        let full = snap(Rule::Ours { id: "x1".into(), nets: many });
        assert!(plan(&full, List::Block, net("198.51.100.200"), true, false, &s.host)
            .unwrap_err()
            .contains("the list is full"));
    }

    #[test]
    fn the_allow_list_is_written_read_and_asked_for_in_its_own_words() {
        let s = Settings {
            token: Secret::new(TOKEN.into()),
            zone: ZONE.into(),
            host: "gateway.example.org".into(),
            account: None,
            api: API.into(),
        };
        let nets = vec![net("198.51.100.4"), net("203.0.113.0/24")];
        let text = expression(List::Allow, &s.host, &nets);
        assert_eq!(text, "(http.host eq \"gateway.example.org\" and not ip.src in {198.51.100.4 203.0.113.0/24})");
        assert_eq!(parse_expression(&text, &s.host, List::Allow).unwrap(), nets);
        // Each rule reads only its own form: a block expression is no allow list, and the other way round.
        assert!(parse_expression(&text, &s.host, List::Block).unwrap_err().contains("and ip.src in"));
        let block = expression(List::Block, &s.host, &nets);
        assert!(parse_expression(&block, &s.host, List::Allow).unwrap_err().contains("and not ip.src in"));
        assert!(parse_expression(&format!("{text} or true"), &s.host, List::Allow).is_err());

        let snap = |block: Rule, allow: Rule| Snapshot { ruleset: "r1".into(), block, allow, others: 2 };
        let ours = |list: &[&str]| Rule::Ours { id: "x1".into(), nets: list.iter().map(|n| net(n)).collect() };
        let a = net("203.0.113.9");
        // The first address: every other address is refused, Access or not.
        let none = snap(Rule::None, Rule::None);
        let after = plan(&none, List::Allow, a, true, false, &s.host).unwrap();
        let said = sentence(&none, List::Allow, a, true, &after, &s);
        assert!(said.starts_with("Allow 203.0.113.9 at Cloudflare, and refuse every other address?"), "{said}");
        assert!(said.contains(ALLOW_DESCRIPTION) && said.contains("every other address is refused at Cloudflare"));
        assert!(said.contains("whether Cloudflare Access would let it through") && said.contains("before Access"));
        assert!(said.ends_with("The zone's 2 other custom rules are not touched."), "{said}");
        // A second one; one on the block list is said to stay out; the block rule is named as untouched.
        let one = snap(ours(&["203.0.113.9"]), ours(&["198.51.100.4"]));
        let after = plan(&one, List::Allow, a, true, false, &s.host).unwrap();
        let said = sentence(&one, List::Allow, a, true, &after, &s);
        assert!(said.contains("from 1 address to 2 addresses") && said.contains("on the block list too"), "{said}");
        assert!(said.ends_with("The gateway's block rule is not touched."), "{said}");
        assert_eq!(
            plan(&one, List::Allow, net("198.51.100.4"), true, false, &s.host).unwrap_err(),
            "198.51.100.4 is allowed already"
        );
        assert_eq!(plan(&one, List::Allow, a, false, false, &s.host).unwrap_err(), "203.0.113.9 is not allowed");
        // The last one out: open again, as far as Access, the block rule and the keys let it.
        let after = plan(&one, List::Allow, net("198.51.100.4"), false, false, &s.host).unwrap();
        let said = sentence(&one, List::Allow, net("198.51.100.4"), false, &after, &s);
        assert!(said.starts_with("Remove 198.51.100.4, the last allowed address, at Cloudflare?"), "{said}");
        assert!(said.contains("is open to every address again"), "{said}");
        let two = snap(Rule::None, ours(&["198.51.100.4", "203.0.113.9"]));
        let after = plan(&two, List::Allow, a, false, false, &s.host).unwrap();
        let said = sentence(&two, List::Allow, a, false, &after, &s);
        assert!(said.contains("from 2 addresses to 1 address") && said.contains("are refused at Cloudflare"), "{said}");
        // A block of an allowed address says that the block wins.
        let after = plan(&two, List::Block, a, true, false, &s.host).unwrap();
        assert!(sentence(&two, List::Block, a, true, &after, &s).contains("on the allow list too"));
        // An edited allow rule is refused, and replaced only when that is said.
        let edited = snap(
            Rule::None,
            Rule::Edited { id: "x2".into(), expression: "(ip.src ne 1.2.3.4)".into(), why: "it does not start".into() },
        );
        assert!(plan(&edited, List::Allow, a, true, false, &s.host).unwrap_err().contains("allow rule"));
        assert!(plan(&edited, List::Block, a, true, false, &s.host).is_ok(), "the block list is another rule");
        let after = plan(&edited, List::Allow, a, true, true, &s.host).unwrap();
        assert!(sentence(&edited, List::Allow, a, true, &after, &s).contains("REPLACES"));
    }
}
