//! The panel's plain data: what its calls return, serializable as the web panel's JSON. None of
//! it holds content, an existing key, a hash or a token; the one secret that ever appears is a
//! new key, in the [`MadeKey`] of the call that made it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::usage::{DiagnosticEvent, Diagnostics};

fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Whether the gateway answers, in a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conn {
    /// It answers.
    Up,
    /// Nothing runs with that state directory (on the far machine, for a remote one).
    NotRunning,
    /// ssh does not get to the gateway's machine.
    Unreachable,
    /// Something is there but does not let the panel in (another user's gateway, an admin file
    /// that others can read, a far side that is not `model-gateway admin-stdio`).
    Refused,
}

/// The status of the gateway: [`Conn`], and what it reports when it answers.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub conn: Conn,
    /// Why it is not up, in words.
    pub problem: Option<String>,
    pub gateway: Option<Running>,
}

/// A running gateway as it reports itself.
#[derive(Debug, Clone, Serialize)]
pub struct Running {
    pub version: String,
    /// Set when the gateway is of another version than this panel: what to make of it.
    pub version_note: Option<String>,
    pub pid: u64,
    /// `http://<address>:<port>/v1`.
    pub listen: String,
    pub uptime_secs: u64,
    /// New runs are refused while it drains.
    pub draining: bool,
    pub slots: Slots,
    /// Runs parked until the client sends its tool results. A gateway older than `idle` counts
    /// the idle ones here too.
    pub waiting_for_tools: u64,
    /// Runs whose answer is complete, kept for their session's next turn.
    pub idle: u64,
    pub requests: u64,
    pub runs_started: u64,
    pub busy_429: u64,
    /// Errors by kind since the start.
    pub errors: BTreeMap<String, u64>,
    /// Why runs ended, by reason.
    pub run_ends: BTreeMap<String, u64>,
    /// Absent on older gateways.
    pub diagnostics: Option<Diagnostics>,
    pub locked_addresses: u64,
    pub models: Vec<String>,
    pub discovery: Option<Discovery>,
    pub keys: KeyCounts,
    pub public: Public,
    pub runs: Vec<Run>,
    /// The limits as they are now, by option name.
    pub limits: BTreeMap<String, Value>,
    /// The limits that may change while it runs.
    pub live_limits: Vec<String>,
    pub config: GatewayConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Discovery {
    pub enabled: bool,
    pub scanning: bool,
    pub checked: Option<u64>,
    pub failed: Vec<String>,
    pub candidates: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Slots {
    pub max: u64,
    pub free: u64,
    pub in_use: u64,
    /// What a key without a `--max-runs` of its own may have at once.
    pub per_key_default: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct KeyCounts {
    /// Whether a key is required at all (a loopback gateway may go without).
    pub required: bool,
    /// Keys of `--key-file` (or the environment).
    pub unnamed: u64,
    /// Named keys that are live (not revoked, not expired).
    pub named_live: u64,
    /// The keys file the gateway was started with, if any.
    pub file: Option<String>,
}

/// What the gateway was started with, as far as it is not a secret.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u64,
    pub state_dir: String,
    pub trusted_proxies: Vec<String>,
    pub cors_origins: Vec<String>,
    pub cli: String,
    /// How the CLI is signed in, in words.
    pub credential: String,
    pub codex: Option<String>,
    pub codex_models: Vec<String>,
    pub agy: Option<String>,
    pub agy_models: Vec<String>,
    pub claude_aliases: std::collections::BTreeMap<String, String>,
}

/// One run in progress: never its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Run {
    /// Eight characters.
    pub id: String,
    pub model: String,
    pub route: String,
    pub protocol: String,
    /// The label of the key it came with.
    pub key: String,
    pub age_secs: u64,
    /// How long it has waited for the client's tool results, or been idle; none while it works.
    pub waiting_secs: Option<u64>,
    /// Its answer is complete and it is kept for its session's next turn.
    pub idle: bool,
    /// It came through the tunnel (a trusted proxy).
    pub public: bool,
    /// The request that started it, in numbers.
    pub tools: u64,
    pub images: u64,
    pub stream: bool,
    pub msgs: u64,
    pub sys: u64,
    pub fmt: bool,
}

impl Run {
    pub(crate) fn of(r: &Value) -> Run {
        Run {
            id: s(&r["id"]),
            model: s(&r["model"]),
            route: s(&r["route"]),
            protocol: s(&r["protocol"]),
            key: s(&r["key"]),
            age_secs: n(&r["age_secs"]),
            waiting_secs: r["parked_secs"].as_u64(),
            idle: r["idle"] == true,
            public: r["public"] == true,
            tools: n(&r["tools"]),
            images: n(&r["images"]),
            stream: r["stream"] == true,
            msgs: n(&r["msgs"]),
            sys: n(&r["sys"]),
            fmt: r["fmt"] == true,
        }
    }
}

/// The tunnel switch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Public {
    /// There is a trusted proxy, so there are public requests at all. Without one the switch has
    /// no effect.
    pub configured: bool,
    pub on: bool,
    pub trusted_proxies: Vec<String>,
    /// Public requests refused since the switch was last changed.
    pub refused: u64,
    /// Runs in progress that came in public.
    pub runs: u64,
}

impl Public {
    pub(crate) fn of(p: &Value) -> Public {
        Public {
            configured: p["configured"] == true,
            on: p["on"] == true,
            trusted_proxies: strings(&p["trusted_proxies"]),
            refused: n(&p["refused"]),
            runs: n(&p["runs"]),
        }
    }
}

/// What a switch of public access did.
#[derive(Debug, Clone, Serialize)]
pub struct PublicChange {
    pub public: Public,
    /// Public runs that were cancelled with it.
    pub cancelled: u64,
    /// What happened, in a sentence.
    pub note: String,
}

impl Running {
    pub(crate) fn of(v: &Value) -> Running {
        let theirs = s(&v["version"]);
        let ours = env!("CARGO_PKG_VERSION");
        let version_note = (theirs != ours).then(|| {
            format!(
                "the gateway is version {theirs}, this panel {ours}: what one of them does not know is shown as \
                 missing or refused, not guessed. Use the panel that came with the gateway"
            )
        });
        let counts = |v: &Value| -> BTreeMap<String, u64> {
            v.as_object().map(|m| m.iter().map(|(k, c)| (k.clone(), n(c))).collect()).unwrap_or_default()
        };
        let max = n(&v["slots"]["max"]);
        let free = n(&v["slots"]["free"]);
        let c = &v["config"];
        Running {
            version: theirs,
            version_note,
            pid: n(&v["pid"]),
            listen: s(&v["listen"]),
            uptime_secs: n(&v["stats"]["uptime_secs"]),
            draining: v["draining"] == true,
            slots: Slots {
                max,
                free,
                in_use: v["slots"]["in_use"].as_u64().unwrap_or_else(|| max.saturating_sub(free)),
                per_key_default: n(&v["slots"]["per_key_default"]),
            },
            waiting_for_tools: n(&v["parked"]).saturating_sub(n(&v["idle"])),
            idle: n(&v["idle"]),
            requests: n(&v["stats"]["requests"]),
            runs_started: n(&v["stats"]["runs_started"]),
            busy_429: n(&v["stats"]["busy_429"]),
            errors: counts(&v["stats"]["errors"]),
            run_ends: counts(&v["stats"]["run_ends"]),
            diagnostics: serde_json::from_value(v["diagnostics"].clone()).ok(),
            locked_addresses: n(&v["locked_addresses"]),
            models: strings(&v["models"]),
            discovery: serde_json::from_value(v["discovery"].clone()).ok(),
            keys: KeyCounts {
                required: v["keys"]["required"] == true,
                unnamed: n(&v["keys"]["unnamed"]),
                named_live: n(&v["keys"]["named_live"]),
                file: v["keys"]["file"].as_str().map(str::to_string),
            },
            public: Public::of(&v["public"]),
            runs: v["runs"].as_array().into_iter().flatten().map(Run::of).collect(),
            limits: v["limits"]
                .as_object()
                .map(|m| m.iter().map(|(k, x)| (k.clone(), x.clone())).collect())
                .unwrap_or_default(),
            live_limits: strings(&v["live_limits"]),
            config: GatewayConfig {
                host: s(&c["host"]),
                port: n(&c["port"]),
                state_dir: s(&v["state_dir"]),
                trusted_proxies: strings(&c["trusted_proxies"]),
                cors_origins: strings(&c["cors_origins"]),
                cli: s(&c["claude"]),
                credential: s(&c["credential"]),
                codex: c["codex"].as_str().map(str::to_string),
                codex_models: strings(&c["codex_models"]),
                agy: c["agy"].as_str().map(str::to_string),
                agy_models: strings(&c["agy_models"]),
                claude_aliases: serde_json::from_value(c["claude_aliases"].clone()).unwrap_or_default(),
            },
        }
    }
}

/// A named key as the panel shows it: never the key, its hash or its salt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Key {
    pub claude_mode: crate::keys::KeyMode,
    /// Eight hex digits.
    pub id: String,
    pub label: String,
    /// Unix seconds.
    pub created: u64,
    pub expires: Option<u64>,
    pub revoked: Option<u64>,
    pub max_runs: Option<u64>,
    pub models: Option<Vec<String>>,
    pub routes: Option<Vec<String>>,
    /// `live`, `expires <date>`, `expired <date>` or `revoked <date>`.
    pub state: String,
    /// Its own limits in words; empty when it has none.
    pub limits: String,
    /// Not revoked (it may still have expired: see `state`).
    pub live: bool,
}

impl Key {
    /// From what `ctl::key_json` gives.
    pub(crate) fn of(k: &Value) -> Key {
        let list = |name: &str| k[name].as_array().map(|_| strings(&k[name]));
        let (expires, revoked) = (k["expires"].as_u64(), k["revoked"].as_u64());
        let (max_runs, models, routes) = (k["max_runs"].as_u64(), list("models"), list("routes"));
        let claude_mode: crate::keys::KeyMode = serde_json::from_value(k["claude_mode"].clone()).unwrap_or_default();
        let mut limits = crate::ctl::key_limits(max_runs, models.as_deref(), routes.as_deref());
        if claude_mode != crate::keys::KeyMode::Inherit {
            if !limits.is_empty() {
                limits.push_str("; ");
            }
            limits += &format!("Claude {}", claude_mode.as_str());
        }
        Key {
            claude_mode,
            id: s(&k["id"]),
            label: s(&k["label"]),
            created: n(&k["created"]),
            state: crate::ctl::key_state(expires, revoked),
            limits,
            live: revoked.is_none(),
            expires,
            revoked,
            max_runs,
            models,
            routes,
        }
    }
}

/// The keys file.
#[derive(Debug, Clone, Serialize)]
pub struct KeyList {
    /// The file, as the side that read it names it.
    pub file: Option<String>,
    /// Read by the gateway on another machine (its own file), not from a file here.
    pub from_gateway: bool,
    pub keys: Vec<Key>,
}

/// A new key: a label and, as `keys new` takes them, its own limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NewKey {
    pub claude_mode: crate::keys::KeyMode,
    pub label: String,
    /// Days from now, 1 to 3650.
    pub expires_days: Option<u64>,
    /// 1 to 1024.
    pub max_runs: Option<u64>,
    pub models: Option<Vec<String>>,
    /// Of `chat`, `responses`, `completions`, `messages`.
    pub routes: Option<Vec<String>>,
}

/// A key just made or rotated. The key is here once and nowhere else: show it, then let it go.
#[derive(Debug, Clone, Serialize)]
pub struct MadeKey {
    pub key: String,
    pub label: String,
    pub expires: Option<u64>,
    /// Where it is kept (as a hash) and whether the gateway has it already, in words.
    pub note: String,
}

/// A key revoked, or keys pruned.
#[derive(Debug, Clone, Serialize)]
pub struct KeyChange {
    pub note: String,
}

/// The usage counts of one row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub requests: u64,
    pub runs: u64,
    pub errors: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub millis: u64,
}

impl Counts {
    fn of(c: &Value) -> Counts {
        Counts {
            requests: n(&c["requests"]),
            runs: n(&c["runs"]),
            errors: n(&c["errors"]),
            input: n(&c["input"]),
            output: n(&c["output"]),
            cache_read: n(&c["cache_read"]),
            cache_creation: n(&c["cache_creation"]),
            millis: n(&c["millis"]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageRow {
    pub name: String,
    #[serde(flatten)]
    pub counts: Counts,
}

/// The usage of the last days (UTC): the total and the tables. The table by hour is always the
/// last 24 hours.
#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    /// From the running gateway; otherwise from the usage file (no gateway answers).
    pub live: bool,
    pub days: u64,
    pub total: Counts,
    pub by_key: Vec<UsageRow>,
    pub by_model: Vec<UsageRow>,
    pub by_route: Vec<UsageRow>,
    pub by_day: Vec<UsageRow>,
    pub by_hour: Vec<UsageRow>,
}

impl Usage {
    pub(crate) fn of(u: &Value, live: bool) -> Usage {
        let rows = |name: &str| -> Vec<UsageRow> {
            u[name]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| UsageRow { name: s(&r["name"]), counts: Counts::of(r) })
                .collect()
        };
        Usage {
            live,
            days: n(&u["days"]),
            total: Counts::of(&u["total"]),
            by_key: rows("by_key"),
            by_model: rows("by_model"),
            by_route: rows("by_route"),
            by_day: rows("by_day"),
            by_hour: rows("by_hour"),
        }
    }
}

/// The client addresses of the last public requests, most recent first.
#[derive(Debug, Clone, Serialize)]
pub struct Recent {
    /// There is a trusted proxy; without one nothing is public and the list stays empty.
    pub configured: bool,
    /// How many addresses the gateway remembers.
    pub max: u64,
    /// The gateway's clock, Unix seconds.
    pub now: u64,
    pub visitors: Vec<Visitor>,
    /// Why the list is empty, or what to make of it, in words.
    pub note: Option<String>,
}

/// One address of the recent public requests (an IPv6 /64 counts as one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Visitor {
    pub address: String,
    pub count: u64,
    /// Refused for their key (401).
    pub denied: u64,
    pub first: u64,
    pub last: u64,
    /// What the last request showed for a key: a label, or `no key`, `wrong key`, `locked out`,
    /// `public off`, `not asked`.
    pub key: String,
    /// Locked out by the gateway now.
    pub locked: bool,
    /// The trusted proxy's own address: it named no client, and blocking it would do nothing.
    pub proxy: bool,
    /// The entry of the block list at Cloudflare that covers it, as last read.
    pub blocked_by: Option<String>,
    /// The entry of the allow list at Cloudflare that covers it, as last read.
    pub allowed_by: Option<String>,
    /// There is an allow list at Cloudflare (as last read) and it does not cover this address:
    /// it is refused there.
    pub outside_allow_list: bool,
}

/// Lines of the gateway's log, numbered; only those after the number asked for.
#[derive(Debug, Clone, Serialize)]
pub struct LogLines {
    pub lines: Vec<LogLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLine {
    pub n: u64,
    pub text: String,
}

/// The gateway's rule at Cloudflare.
#[derive(Debug, Clone, Serialize)]
pub struct RuleView {
    /// `none` (nothing listed), `ours` (as the gateway writes it) or `edited` (changed by hand:
    /// shown, not overwritten unless that is said).
    pub state: &'static str,
    pub addresses: Vec<String>,
    /// For an edited rule: its expression and why it is not the gateway's.
    pub expression: Option<String>,
    pub why: Option<String>,
}

impl RuleView {
    pub(crate) fn of(rule: &crate::cloudflare::Rule) -> RuleView {
        use crate::cloudflare::Rule;
        match rule {
            Rule::None => RuleView { state: "none", addresses: Vec::new(), expression: None, why: None },
            Rule::Ours { nets, .. } => RuleView {
                state: "ours",
                addresses: nets.iter().map(ToString::to_string).collect(),
                expression: None,
                why: None,
            },
            Rule::Edited { expression, why, .. } => RuleView {
                state: "edited",
                addresses: Vec::new(),
                expression: Some(expression.clone()),
                why: Some(why.clone()),
            },
        }
    }
}

/// What the zone holds of the gateway's at Cloudflare, read from there.
#[derive(Debug, Clone, Serialize)]
pub struct Firewall {
    pub zone: String,
    pub host: String,
    /// The addresses that are blocked.
    pub block: RuleView,
    /// The addresses that alone are let through; with none, every address may come.
    pub allow: RuleView,
    /// The zone's custom rules that are neither of the gateway's two: never touched.
    pub other_rules: usize,
    /// What the last change did, in words; none for a plain read.
    pub note: Option<String>,
}

/// Where the panel points.
#[derive(Debug, Clone, Serialize)]
pub struct Location {
    /// `[user@]host` of a gateway on another machine, reached through ssh.
    pub remote: Option<String>,
    /// This machine's state directory (a local gateway).
    pub state_dir: Option<String>,
    /// The keys file named for the panel; none: the one the running gateway uses, or the default.
    pub keys_file: Option<String>,
    pub cloudflare: Option<CloudflareInfo>,
    /// Why Cloudflare is not set up, or how to set it up.
    pub cloudflare_note: Option<String>,
    /// Where an Access application is saved before its policies are changed.
    pub backup_dir: Option<String>,
    /// This panel's version.
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudflareInfo {
    pub zone: String,
    pub host: String,
    /// The account, for Cloudflare Access; none when it is not given.
    pub account: Option<String>,
    /// The API's base URL (Cloudflare's own unless a test names another).
    pub api: String,
}

/// One limit of the gateway as the panels show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LimitInfo {
    /// The option's name without the dashes (`max-runs`).
    pub name: String,
    /// Its value now, as the command line writes it (`8`, `on`, `request`).
    pub value: String,
    /// It can be changed while the gateway runs; the others change only at a restart.
    pub live: bool,
    pub kind: crate::limits::Kind,
    /// What a number counts (`runs`, `bytes`, `seconds`); empty for a switch or a choice.
    pub unit: String,
    pub min: u64,
    pub max: u64,
    /// The words of a switch or a choice.
    pub options: Vec<String>,
    /// What it does, in a line.
    pub help: String,
    /// The gateway's command line names it: that wins over the config file at a restart.
    pub on_command_line: bool,
}

/// The gateway's limits.
#[derive(Debug, Clone, Serialize)]
pub struct LimitsView {
    pub limits: Vec<LimitInfo>,
    /// The gateway's config file (`--config`), where a change can be saved to last; none when it
    /// was started without one.
    pub config_file: Option<String>,
    /// What to make of it, in words, when there is something to say.
    pub note: Option<String>,
}

/// What a change of a limit did.
#[derive(Debug, Clone, Serialize)]
pub struct LimitChange {
    pub name: String,
    pub value: String,
    /// The config file it was saved to; none when it was not saved.
    pub saved_to: Option<String>,
    pub note: String,
}

/// A key's own limits as they are to be after a change (what the Edit dialog sends): each one
/// as given, `None` for none of its own. The expiry is kept unless `expires_days` or
/// `never_expires` says otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyEdit {
    pub claude_mode: Option<crate::keys::KeyMode>,
    /// The key, by id or label.
    pub name: String,
    pub max_runs: Option<u64>,
    pub models: Option<Vec<String>>,
    pub routes: Option<Vec<String>>,
    /// A new expiry, days from now (1 to 3650).
    pub expires_days: Option<u64>,
    /// It never expires.
    pub never_expires: bool,
}
