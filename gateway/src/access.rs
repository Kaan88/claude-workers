//! Cloudflare Access (Zero Trust) in front of the gateway's public hostname: which Access
//! applications cover it, which policies they have, and which of the account's reusable policies
//! there are to choose from.
//!
//! Who may come through the tunnel at all is decided there, by Cloudflare, before the gateway's
//! keys are asked for. This module reads the applications and the reusable policies of the
//! account (`GET accounts/{account}/access/apps`, `.../access/policies`) and changes one thing
//! only: the list of policies of an application whose domains are for the gateway's hostname.
//! That is done as Cloudflare's API takes it: the application is read
//! (`GET .../access/apps/{id}`), saved as it is to a backup file of the operator's own, and sent
//! back whole with `PUT`, with its read-only fields (`id`, `uid`, `aud`, `created_at`,
//! `updated_at`) left out and its `policies` replaced by the chosen reusable policies, by id, in
//! order of precedence; then it is read again and checked. No application or policy is ever made
//! or deleted, no policy's contents are changed, and no other application is touched.
//!
//! Like the custom rules (see `cloudflare`) this runs in the operator's process with the
//! operator's token, through the same [`Transport`]. The token needs Account > Access: Apps and
//! Policies > Read to show them, and > Edit to change an application's policies.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::cloudflare::{clean, Response, Settings, Transport};

/// The most pages of applications or policies read (of 50 each).
const MAX_PAGES: usize = 20;
/// The fields of an application that Cloudflare sets itself and does not take back in a `PUT`.
const READ_ONLY: [&str; 5] = ["id", "uid", "aud", "created_at", "updated_at"];

/// One Access policy, summarized: never anything but names, decisions and the rules' kinds and
/// values (addresses, countries, e-mail domains).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Policy {
    pub id: String,
    pub name: String,
    /// `allow`, `deny`, `bypass` or `non_identity`.
    pub decision: String,
    /// A reusable policy of the account (one that can be chosen for an application), not one
    /// that belongs to a single application.
    pub reusable: bool,
    /// Its place in the application's order (1 first); none in the account's list.
    pub precedence: Option<u64>,
    /// How many applications use it (the account's list only).
    pub app_count: Option<u64>,
    /// The rules, one line each: `everyone`, `ip 203.0.113.0/24`, `country TR`, ...
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub require: Vec<String>,
    /// The policy in a line: its decision and its rules, counted.
    pub summary: String,
    /// Its decision lets in (`allow`, `bypass` or `non_identity`) and it includes someone.
    pub lets_in: bool,
    /// It includes `everyone`.
    pub everyone: bool,
}

/// An Access application whose domains are for the gateway's hostname.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct App {
    pub id: String,
    pub name: String,
    /// `self_hosted`, ...
    pub kind: String,
    /// All its domains (`host/path`), the gateway's and any other.
    pub domains: Vec<String>,
    /// Its policies, in order of precedence.
    pub policies: Vec<Policy>,
}

/// What Access holds for the gateway's hostname.
#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub account: String,
    pub host: String,
    /// The applications whose domains are for the hostname.
    pub apps: Vec<App>,
    /// The account's reusable policies, to choose from.
    pub policies: Vec<Policy>,
    /// What to make of it, in words, when there is something to say (no application covers the
    /// hostname, so Access does not guard it).
    pub note: Option<String>,
}

/// What a change of an application's policies did.
#[derive(Debug, Clone, Serialize)]
pub struct Changed {
    /// The application as Cloudflare holds it afterwards, read back.
    pub app: App,
    /// The file the application was saved to before the change.
    pub backup: String,
    pub note: String,
}

/// How to set up the Access view, for where it is not.
pub const HOW_TO_ENABLE: &str =
    "to see and choose the Cloudflare Access policies give --cloudflare-account <account id> \
     beside the other Cloudflare options (or cloudflare-account in operator.conf)";

/// The account id, or how to give it.
fn account(settings: &Settings) -> Result<&str, String> {
    settings.account.as_deref().ok_or_else(|| HOW_TO_ENABLE.to_string())
}

/// An id from the API as it may stand in a path: letters, digits and `-` (Access ids are UUIDs).
fn id_of(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .map(str::to_string)
}

/// An answer that is not a success, in words that say what to do.
fn refusal(response: &Response, writing: bool, account: &str) -> String {
    let v: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let message = v["errors"][0]["message"].as_str().unwrap_or("");
    let said = if message.is_empty() { String::new() } else { format!(" Cloudflare says: {}", clean(message, 200)) };
    match response.status {
        401 => format!("Cloudflare does not accept the API token (401): it is wrong, expired or revoked.{said}"),
        403 if writing => format!(
            "Cloudflare refused to change the Access application (403): the API token may not edit Access. Give it \
             the permission Account > Access: Apps and Policies > Edit for account {account}.{said}"
        ),
        403 => format!(
            "Cloudflare refused to show the Access applications and policies (403): the API token lacks the \
             permission Account > Access: Apps and Policies > Read for account {account} (or the account id is \
             another account's).{said}"
        ),
        404 => format!("Cloudflare does not know this account or application (404). Check --cloudflare-account.{said}"),
        429 => format!(
            "Cloudflare's rate limit is reached (429). Nothing was changed by this request; wait a few minutes and \
             try again.{said}"
        ),
        status if status >= 500 => format!("Cloudflare's API failed ({status}). Try again later.{said}"),
        status => format!("Cloudflare refused the request ({status}).{said}"),
    }
}

/// Every item of a list the API gives in pages.
fn all_pages(transport: &dyn Transport, settings: &Settings, path: &str) -> Result<Vec<Value>, String> {
    let account = account(settings)?;
    let mut items = Vec::new();
    for page in 1..=MAX_PAGES {
        let response = transport.send(settings, "GET", &format!("{path}?page={page}&per_page=50"), None)?;
        if response.status != 200 {
            return Err(refusal(&response, false, account));
        }
        let v: Value =
            serde_json::from_str(&response.body).map_err(|_| "Cloudflare's answer is not JSON".to_string())?;
        let list = v["result"].as_array().ok_or("Cloudflare's answer holds no list")?;
        items.extend(list.iter().cloned());
        let pages = v["result_info"]["total_pages"].as_u64();
        if pages.map_or(list.len() < 50, |last| page as u64 >= last) {
            return Ok(items);
        }
    }
    Err("Cloudflare returned too many pages to verify the full list".into())
}

/// The host of a domain as Access writes it: `host/path`, perhaps with a scheme or a port.
fn host_of(domain: &str) -> String {
    let rest = domain.split_once("://").map(|(_, rest)| rest).unwrap_or(domain);
    let host = rest.split('/').next().unwrap_or("");
    host.split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// Whether a domain of an application is for `host`: the same host, or a wildcard that covers it.
pub fn covers(domain: &str, host: &str) -> bool {
    let (of, host) = (host_of(domain), host.to_ascii_lowercase());
    match of.strip_prefix("*.") {
        Some(suffix) => host.ends_with(&format!(".{suffix}")),
        None => of == host,
    }
}

/// Every domain of an application: `domain`, `self_hosted_domains` and the public destinations.
fn domains(app: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |d: &str| {
        let d = clean(d, 200);
        if !d.is_empty() && !out.contains(&d) {
            out.push(d);
        }
    };
    if let Some(d) = app["domain"].as_str() {
        add(d);
    }
    for d in app["self_hosted_domains"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        add(d);
    }
    for d in app["destinations"].as_array().into_iter().flatten() {
        if d["type"].as_str().is_none_or(|t| t == "public") {
            if let Some(uri) = d["uri"].as_str() {
                add(uri);
            }
        }
    }
    out
}

/// One rule of a policy in a line.
pub fn rule_text(rule: &Value) -> String {
    let Some((kind, value)) = rule.as_object().and_then(|o| o.iter().next()) else { return "?".into() };
    let field = |name: &str| clean(value[name].as_str().unwrap_or(""), 80);
    match kind.as_str() {
        "everyone" => "everyone".into(),
        "ip" => format!("ip {}", field("ip")),
        "ip_list" => format!("IP list {}", field("id")),
        "geo" => format!("country {}", field("country_code")),
        "email" => format!("e-mail {}", field("email")),
        "email_domain" => format!("e-mail domain {}", field("domain")),
        "email_list" => format!("e-mail list {}", field("id")),
        "group" => format!("group {}", field("id")),
        "service_token" => format!("service token {}", field("token_id")),
        "any_valid_service_token" => "any valid service token".into(),
        "certificate" => "a valid client certificate".into(),
        "common_name" => format!("certificate common name {}", field("common_name")),
        "login_method" => format!("login method {}", field("id")),
        "auth_method" => format!("auth method {}", field("auth_method")),
        "device_posture" => format!("device posture {}", field("integration_uid")),
        other => clean(other, 40),
    }
}

/// A list of rules counted by kind: `10 IP addresses`, `everyone`, `2 countries`.
fn counted(rules: &[Value]) -> String {
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for rule in rules {
        let kind = rule.as_object().and_then(|o| o.keys().next()).cloned().unwrap_or_default();
        match kinds.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((kind, 1)),
        }
    }
    let words = |kind: &str, n: usize| -> String {
        let (one, many) = match kind {
            "everyone" => return "everyone".into(),
            "ip" => ("IP address or range", "IP addresses or ranges"),
            "geo" => ("country", "countries"),
            "email" => ("e-mail address", "e-mail addresses"),
            "email_domain" => ("e-mail domain", "e-mail domains"),
            "service_token" => ("service token", "service tokens"),
            "group" => ("group", "groups"),
            "ip_list" => ("IP list", "IP lists"),
            other => return format!("{n} × {}", clean(other, 40)),
        };
        format!("{n} {}", if n == 1 { one } else { many })
    };
    kinds.iter().map(|(k, n)| words(k, *n)).collect::<Vec<_>>().join(", ")
}

/// A policy as the API gives it, summarized.
fn policy_of(p: &Value) -> Policy {
    let list = |name: &str| p[name].as_array().cloned().unwrap_or_default();
    let (include, exclude, require) = (list("include"), list("exclude"), list("require"));
    let decision = clean(p["decision"].as_str().unwrap_or(""), 20);
    let everyone = include.iter().any(|r| r.get("everyone").is_some());
    let lets_in = matches!(decision.as_str(), "allow" | "bypass" | "non_identity") && !include.is_empty();
    let mut summary = format!("{decision}: {}", if include.is_empty() { "nobody".into() } else { counted(&include) });
    if !require.is_empty() {
        summary += &format!("; requires {}", counted(&require));
    }
    if !exclude.is_empty() {
        summary += &format!("; except {}", counted(&exclude));
    }
    Policy {
        id: id_of(&p["id"]).unwrap_or_default(),
        name: clean(p["name"].as_str().unwrap_or(""), 120),
        reusable: p["reusable"] == true,
        precedence: p["precedence"].as_u64(),
        app_count: p["app_count"].as_u64(),
        include: include.iter().map(rule_text).collect(),
        exclude: exclude.iter().map(rule_text).collect(),
        require: require.iter().map(rule_text).collect(),
        summary,
        lets_in,
        everyone,
        decision,
    }
}

/// An application as the API gives it, with its policies (those the answer holds in full, or the
/// account's reusable ones it names by id), in order of precedence.
fn app_of(app: &Value, reusable: &[Policy]) -> App {
    let mut policies: Vec<Policy> = app["policies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let mut policy = policy_of(p);
            // An answer that names a policy without its rules: the account's list has them.
            if p.get("include").is_none() {
                if let Some(known) = reusable.iter().find(|r| r.id == policy.id) {
                    policy = Policy { precedence: policy.precedence, app_count: None, ..known.clone() };
                }
            }
            policy.app_count = None;
            policy
        })
        .collect();
    policies.sort_by_key(|p| p.precedence.unwrap_or(u64::MAX));
    App {
        id: id_of(&app["id"]).unwrap_or_default(),
        name: clean(app["name"].as_str().unwrap_or(""), 120),
        kind: clean(app["type"].as_str().unwrap_or(""), 40),
        domains: domains(app),
        policies,
    }
}

/// The account's reusable policies.
pub fn policies(transport: &dyn Transport, settings: &Settings) -> Result<Vec<Policy>, String> {
    let path = format!("accounts/{}/access/policies", account(settings)?);
    Ok(all_pages(transport, settings, &path)?.iter().map(policy_of).filter(|p| !p.id.is_empty()).collect())
}

/// What Access holds for the gateway's hostname: the applications that cover it and the account's
/// reusable policies.
pub fn read(transport: &dyn Transport, settings: &Settings) -> Result<View, String> {
    let account = account(settings)?.to_string();
    let reusable = policies(transport, settings)?;
    let apps: Vec<App> = all_pages(transport, settings, &format!("accounts/{account}/access/apps"))?
        .iter()
        .filter(|a| domains(a).iter().any(|d| covers(d, &settings.host)))
        .map(|a| app_of(a, &reusable))
        .filter(|a| !a.id.is_empty())
        .collect();
    let note = apps.is_empty().then(|| {
        format!(
            "no Access application of account {account} covers {}: Cloudflare Access does not guard it, and \
             whoever reaches the hostname reaches the gateway (which still asks for a key)",
            settings.host
        )
    });
    Ok(View { account, host: settings.host.clone(), apps, policies: reusable, note })
}

/// What a change of an application's policies would be, before anything is sent: the
/// application as it is now, the chosen policies in order, and the sentence that asks.
pub struct Plan {
    /// The application as Cloudflare gives it now, whole.
    pub raw: Value,
    pub app: App,
    pub chosen: Vec<Policy>,
    /// What will change, in a sentence (without the warnings).
    pub question: String,
    /// What to look out for, one sentence each.
    pub warnings: Vec<String>,
}

/// Why a change of an application's policies is not planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotPlanned {
    /// The choice is wrong (no policy, an unknown one, an application that is not there).
    Choice(String),
    /// Cloudflare could not be asked, or refused.
    Failed(String),
}

impl NotPlanned {
    pub fn message(self) -> String {
        match self {
            NotPlanned::Choice(m) | NotPlanned::Failed(m) => m,
        }
    }
}

/// The one application of the hostname that `app` names (its id or its name), or the only one
/// there is when it names none.
fn pick<'a>(apps: &'a [App], app: Option<&str>, host: &str) -> Result<&'a App, String> {
    match app {
        Some(name) => {
            let by_id: Vec<&App> = apps.iter().filter(|a| a.id.eq_ignore_ascii_case(name)).collect();
            let by_name: Vec<&App> = apps.iter().filter(|a| a.name.eq_ignore_ascii_case(name)).collect();
            match (by_id.as_slice(), by_name.as_slice()) {
                ([one], _) | ([], [one]) => Ok(one),
                ([], []) => Err(format!("no Access application for {host} is named {}", clean(name, 80))),
                _ => Err(format!("several Access applications for {host} are named {}; give its id", clean(name, 80))),
            }
        }
        None => match apps {
            [one] => Ok(one),
            [] => Err(format!("no Access application covers {host}, so there is none to choose policies for")),
            _ => Err(format!(
                "{} Access applications cover {host}: name one (by its name or id): {}",
                apps.len(),
                apps.iter().map(|a| format!("{} ({})", a.name, a.id)).collect::<Vec<_>>().join(", ")
            )),
        },
    }
}

/// Plans giving an application of the hostname exactly these reusable policies (names or ids),
/// in this order of precedence. Refused: no policy, a policy named twice, one that is not a
/// reusable policy of the account, and an application that is not for the hostname.
pub fn plan(
    transport: &dyn Transport,
    settings: &Settings,
    app: Option<&str>,
    chosen: &[String],
    backups: &Path,
) -> Result<Plan, NotPlanned> {
    use NotPlanned::{Choice, Failed};
    let account = account(settings).map_err(Choice)?.to_string();
    if chosen.is_empty() {
        return Err(Choice(
            "give at least one policy: an Access application without a policy lets nobody in, and the gateway \
             does not leave it so"
                .into(),
        ));
    }
    let view = read(transport, settings).map_err(Failed)?;
    let target = pick(&view.apps, app, &settings.host).map_err(Choice)?;
    // Only an application of the kind that guards the hostname's paths is written.
    if target.kind != "self_hosted" {
        return Err(Choice(format!(
            "the application {} is of the type {}, not self_hosted; only a self-hosted application is changed here",
            target.name,
            if target.kind.is_empty() { "(none)" } else { target.kind.as_str() }
        )));
    }
    // An application that also guards other hosts is changed only when it is named.
    let foreign: Vec<&String> = target.domains.iter().filter(|d| !covers(d, &settings.host)).collect();
    if !foreign.is_empty() && app.is_none() {
        return Err(Choice(format!(
            "the application {} also covers {}, which is not {}: its policies would change there too. Name it \
             (--app, or by its id) to change it all the same",
            target.name,
            foreign.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(", "),
            settings.host
        )));
    }
    let mut picked: Vec<Policy> = Vec::new();
    for name in chosen {
        let by_id: Vec<&Policy> = view.policies.iter().filter(|p| p.id.eq_ignore_ascii_case(name)).collect();
        let by_name: Vec<&Policy> = view.policies.iter().filter(|p| p.name.eq_ignore_ascii_case(name)).collect();
        let policy = match (by_id.as_slice(), by_name.as_slice()) {
            ([one], _) | ([], [one]) => *one,
            ([], []) => {
                return Err(Choice(format!(
                    "{} is not a reusable Access policy of account {account} (they are: {})",
                    clean(name, 80),
                    view.policies.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
                )))
            }
            _ => return Err(Choice(format!("several reusable policies are named {}; give its id", clean(name, 80)))),
        };
        if !policy.reusable {
            return Err(Choice(format!("{} is not a reusable policy and cannot be chosen", policy.name)));
        }
        if picked.iter().any(|p| p.id == policy.id) {
            return Err(Choice(format!("{} is named twice", policy.name)));
        }
        picked.push(policy.clone());
    }
    // The application itself, whole, as it will be sent back.
    let path = format!("accounts/{account}/access/apps/{}", target.id);
    let response = transport.send(settings, "GET", &path, None).map_err(Failed)?;
    if response.status != 200 {
        return Err(Failed(refusal(&response, false, &account)));
    }
    let v: Value =
        serde_json::from_str(&response.body).map_err(|_| Failed("Cloudflare's answer is not JSON".to_string()))?;
    let raw = v["result"].clone();
    if !raw.is_object() || id_of(&raw["id"]).as_deref() != Some(target.id.as_str()) {
        return Err(Failed("Cloudflare's answer is not the application asked for".into()));
    }
    if !domains(&raw).iter().any(|d| covers(d, &settings.host)) {
        return Err(Choice(format!(
            "the application {} is no longer for {}; nothing is changed",
            target.name, settings.host
        )));
    }
    let now = app_of(&raw, &view.policies);
    if now.kind != "self_hosted" {
        return Err(Choice(format!("the application {} is no longer self_hosted; nothing is changed", now.name)));
    }
    if app.is_none() && now.domains.iter().any(|d| !covers(d, &settings.host)) {
        return Err(Choice(format!(
            "the application {} now also covers other hosts; name it to change it all the same",
            now.name
        )));
    }
    let (question, warnings) = question(&now, &picked, settings, backups);
    Ok(Plan { raw, app: now, chosen: picked, question, warnings })
}

/// The confirmation's sentence: exactly what will change, and what to look out for.
fn question(app: &App, chosen: &[Policy], settings: &Settings, backups: &Path) -> (String, Vec<String>) {
    let list = |policies: &[Policy]| -> String {
        if policies.is_empty() {
            return "none".into();
        }
        policies
            .iter()
            .enumerate()
            .map(|(i, p)| format!("{}. {} ({})", i + 1, p.name, p.summary))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let text = format!(
        "Set the policies of the Access application \"{}\" ({}) to: {}? It has now: {}. Only the application's list \
         of policies will be replaced. This request does not edit the other applications. The application as it is \
         now is saved first to a file in {}.",
        app.name,
        app.domains.join(", "),
        list(chosen),
        list(&app.policies),
        backups.display()
    );
    let mut warnings = Vec::new();
    if app.policies.iter().any(|p| !p.reusable) {
        warnings
            .push("This application has policies that cannot be reused. Replacing the list may remove them.".into());
    }
    if !chosen.iter().any(|p| p.lets_in) {
        warnings.push(format!(
            "none of these policies lets anyone in (none is a bypass or allow policy that includes someone), so \
             nobody will get through Access to {}.",
            settings.host
        ));
    }
    for p in chosen.iter().filter(|p| p.everyone && p.decision != "deny") {
        warnings.push(format!(
            "{} includes everyone: that opens {} to every address, and the gateway's keys are then the only guard.",
            p.name, settings.host
        ));
    }
    let foreign: Vec<&str> = app.domains.iter().filter(|d| !covers(d, &settings.host)).map(String::as_str).collect();
    if !foreign.is_empty() {
        warnings.push(format!(
            "the application also covers {}, which is not {}: the change applies there too.",
            foreign.join(", "),
            settings.host
        ));
    }
    (text, warnings)
}

/// Where the backup of an application goes: `access-app-<id>-<UTC time>.json` in `dir`.
fn backup_path(dir: &Path, app: &App) -> PathBuf {
    let stamp: String = crate::log::utc_now().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let id: String = app.id.chars().take(8).collect();
    let random = crate::secret::random_hex(4).unwrap_or_default();
    dir.join(format!("access-app-{id}-{stamp}-{random}.json"))
}

/// Carries out a plan: saves the application to a backup file of the operator's own in
/// `backups`, sends it back with only its policies changed, and reads it again. What comes back
/// is what Cloudflare holds afterwards.
pub fn apply(transport: &dyn Transport, settings: &Settings, plan: &Plan, backups: &Path) -> Result<Changed, String> {
    let account = account(settings)?.to_string();
    let backup = backup_path(backups, &plan.app);
    crate::keys::write_mine_new(&backup, format!("{:#}\n", plan.raw).as_bytes()).map_err(|e| {
        format!("the application could not be saved to {} ({e}); nothing was changed", backup.display())
    })?;
    let mut body = plan.raw.clone();
    if let Some(fields) = body.as_object_mut() {
        for name in READ_ONLY {
            fields.remove(name);
        }
    }
    let wanted: Vec<Value> =
        plan.chosen.iter().enumerate().map(|(i, p)| json!({"id": p.id, "precedence": i + 1})).collect();
    body["policies"] = json!(wanted);
    let path = format!("accounts/{account}/access/apps/{}", plan.app.id);
    let response = transport.send(settings, "PUT", &path, Some(&body.to_string()))?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "{} (the application was saved to {})",
            refusal(&response, true, &account),
            backup.display()
        ));
    }
    let reread = transport.send(settings, "GET", &path, None)?;
    let back = (reread.status == 200)
        .then(|| serde_json::from_str::<Value>(&reread.body).ok())
        .flatten()
        .map(|v| v["result"].clone())
        .filter(Value::is_object)
        .ok_or_else(|| {
            format!(
                "the change was sent and Cloudflare took it, but reading the application back failed (it was saved \
                 to {})",
                backup.display()
            )
        })?;
    let app = app_of(&back, &plan.chosen);
    let holds: Vec<&str> = app.policies.iter().map(|p| p.id.as_str()).collect();
    let asked: Vec<&str> = plan.chosen.iter().map(|p| p.id.as_str()).collect();
    if holds != asked {
        return Err(format!(
            "Cloudflare took the change, but the application now has other policies than were asked for: {} (it \
             was saved to {} before)",
            app.policies.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "),
            backup.display()
        ));
    }
    let note = format!(
        "the Access application \"{}\" now has the policies {}; it was saved before to {}",
        app.name,
        app.policies.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "),
        backup.display()
    );
    Ok(Changed { app, backup: backup.display().to_string(), note })
}

/// The view as lines of text (for `model-gateway access`).
pub fn view_text(view: &View) -> String {
    let mut out = format!("Cloudflare Access for {} (account {}):\n", view.host, view.account);
    if let Some(note) = &view.note {
        out += &format!("{note}\n");
    }
    for app in &view.apps {
        out += &format!(
            "application \"{}\" ({}, {})\n  domains: {}\n",
            app.name,
            app.kind,
            app.id,
            app.domains.join(", ")
        );
        if app.policies.is_empty() {
            out += "  no policy: nobody gets in\n";
        }
        for p in &app.policies {
            out += &format!(
                "  {}. {} [{}] {}{}\n",
                p.precedence.unwrap_or(0),
                p.name,
                if p.reusable { "reusable" } else { "of this application" },
                p.summary,
                if p.include.is_empty() {
                    String::new()
                } else {
                    format!("\n       include: {}", p.include.join(", "))
                }
            );
            if !p.exclude.is_empty() {
                out += &format!("       exclude: {}\n", p.exclude.join(", "));
            }
            if !p.require.is_empty() {
                out += &format!("       require: {}\n", p.require.join(", "));
            }
        }
    }
    out += "reusable policies of the account:\n";
    if view.policies.is_empty() {
        out += "  none\n";
    }
    for p in &view.policies {
        out += &format!(
            "  {} ({}): {}{}\n",
            p.name,
            p.id,
            p.summary,
            p.app_count.map(|n| format!(", used by {n} applications")).unwrap_or_default()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_are_matched_by_their_host() {
        for (domain, host, yes) in [
            ("mcp.kweb.ovh/v1", "mcp.kweb.ovh", true),
            ("mcp.kweb.ovh/v1/*", "MCP.kweb.ovh", true),
            ("https://mcp.kweb.ovh:443/healthz", "mcp.kweb.ovh", true),
            ("*.kweb.ovh", "mcp.kweb.ovh", true),
            ("*.kweb.ovh/v1", "kweb.ovh", false),
            ("mcp.kweb.ovh.evil.example/v1", "mcp.kweb.ovh", false),
            ("other.kweb.ovh/v1", "mcp.kweb.ovh", false),
        ] {
            assert_eq!(covers(domain, host), yes, "{domain} {host}");
        }
    }

    #[test]
    fn policies_are_summarized_by_their_rules() {
        let p = policy_of(&json!({"id": "p-1", "name": "ips", "decision": "bypass", "reusable": true, "app_count": 1,
            "include": [{"ip": {"ip": "203.0.113.9/32"}}, {"ip": {"ip": "198.51.100.0/24"}}],
            "exclude": [{"geo": {"country_code": "XX"}}], "require": []}));
        assert_eq!(p.include, ["ip 203.0.113.9/32", "ip 198.51.100.0/24"]);
        assert_eq!(p.summary, "bypass: 2 IP addresses or ranges; except 1 country");
        assert!(p.lets_in && !p.everyone && p.reusable);
        let open = policy_of(&json!({"id": "p-2", "name": "all", "decision": "bypass", "include": [{"everyone": {}}]}));
        assert!(open.everyone && open.lets_in && open.summary == "bypass: everyone");
        let deny = policy_of(&json!({"id": "p-3", "name": "no", "decision": "deny", "include": [{"everyone": {}}]}));
        assert!(!deny.lets_in);
        let empty = policy_of(&json!({"id": "p-4", "name": "none", "decision": "allow", "include": []}));
        assert!(!empty.lets_in && empty.summary == "allow: nobody");
        assert_eq!(rule_text(&json!({"email_domain": {"domain": "example.org"}})), "e-mail domain example.org");
        assert_eq!(rule_text(&json!({"something_new": {}})), "something_new");
    }
}
