use crate::{
    config::{Catalog, CatalogAgent, CatalogModel},
    service::{
        http::{
            direct_http_json, parse_loopback_port, percent_encode, probe_local_http, service_api,
            ServiceEndpoint,
        },
        run_bounded_standalone_output, sign_in_status, AcquireOptions, Profile, ServiceError,
        ServiceLease,
    },
    state::now_ms,
};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Duration,
};
use tokio::process::Command;
use workers_core::{
    identity::{owns_port, process_birth},
    paths::home_path,
};

#[derive(Debug, Clone)]
pub enum OcMode {
    Worker,
    Owner,
    Standalone,
    Endpoint(ServiceEndpoint),
}

impl OcMode {
    pub fn from_service_mode(mode: Option<&str>) -> Self {
        match mode {
            Some("worker") => Self::Worker,
            Some("standalone") => Self::Standalone,
            _ => Self::Owner,
        }
    }
}

fn local_host_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:localhost\.?$|127\.|10\.|192\.168\.|172\.(?:1[6-9]|2\d|3[01])\.|\[?::1\]?$|[^.]+$|.*\.local$)",
        )
        .expect("valid local host regex")
    })
}

pub fn ref_of(m: &Value) -> String {
    let p = m.get("providerID").and_then(Value::as_str).unwrap_or("");
    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
    format!("{p}/{id}")
}

pub fn is_free_model(m: &Value) -> bool {
    if m.get("providerID").and_then(Value::as_str) != Some("opencode") {
        return false;
    }
    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
    if id.len() >= 5 && id.as_bytes()[id.len() - 5..].eq_ignore_ascii_case(b"-free") {
        return true;
    }
    let cost = m
        .get("cost")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    cost.iter().all(|c| {
        let inp = c.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let out = c.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        inp == 0.0 && out == 0.0
    })
}

pub fn base_url_of(m: &Value, configured: &HashMap<String, String>) -> Option<String> {
    if let Some(u) = m
        .get("settings")
        .and_then(|s| s.get("baseURL"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(u.to_string());
    }
    let prov = m.get("providerID").and_then(Value::as_str)?;
    configured.get(prov).cloned()
}

fn extract_hostname(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with('[') {
        host_port.find(']').map(|i| &host_port[..=i])
    } else {
        Some(host_port.split(':').next().unwrap_or(""))
    }
}

pub fn is_local_model(m: &Value, configured: &HashMap<String, String>) -> bool {
    let Some(u) = base_url_of(m, configured) else {
        return false;
    };
    let Some(host) = extract_hostname(&u) else {
        return false;
    };
    !host.is_empty() && local_host_re().is_match(host)
}

/// Checks whether an OpenCode agent requires approval for both edits and shell commands
/// (last matching rule with `resource == "*"` wins). Matches `server.mjs:guardedAgent`.
pub fn guarded_agent(a: &Value) -> bool {
    let rules = a
        .get("permissions")
        .or_else(|| a.get("permission"))
        .and_then(Value::as_array);
    let Some(rules) = rules else {
        return false;
    };
    let last_for = |action: &str| {
        rules.iter().rev().find(|r| {
            let act = r.get("action").and_then(Value::as_str);
            let res = r.get("resource").and_then(Value::as_str);
            (act == Some(action) || act == Some("*")) && res == Some("*")
        })
    };
    ["edit", "shell"].iter().all(|action| {
        last_for(action).is_some_and(|r| r.get("effect").and_then(Value::as_str) != Some("allow"))
    })
}

fn service_file_path() -> PathBuf {
    if let Ok(p) = env::var("OPENCODE_SERVICE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let state_home = env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path().join(".local").join("state"));
    state_home.join("opencode").join("service.json")
}

/// Reads and verifies the personal OpenCode background service endpoint.
/// Matches `server.mjs:ownerEndpoint`.
pub fn owner_endpoint() -> Option<ServiceEndpoint> {
    let text = fs::read_to_string(service_file_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let pid = v.get("pid").and_then(Value::as_u64)? as u32;
    let url = v.get("url").and_then(Value::as_str)?.to_string();
    let password = v.get("password").and_then(Value::as_str)?.to_string();
    if password.is_empty() {
        return None;
    }
    let port = parse_loopback_port(&url)?;
    if !owns_port(pid, port, None) {
        return None;
    }
    let birth = process_birth(pid).ok()??;
    Some(ServiceEndpoint {
        pid,
        url,
        password,
        birth,
    })
}

fn service_route(op: &str, params: &[String]) -> Option<(&'static str, String)> {
    let mut map: HashMap<&str, &str> = HashMap::new();
    for p in params {
        if let Some((k, v)) = p.split_once('=') {
            map.insert(k, v);
        }
    }
    match op {
        "session.active" => Some(("GET", "/api/session/active".into())),
        "session.interrupt" => {
            let sid = map.get("sessionID").copied().unwrap_or("");
            Some((
                "POST",
                format!("/api/session/{}/interrupt", percent_encode(sid)),
            ))
        }
        "session.message.list" => {
            let sid = map.get("sessionID").copied().unwrap_or("");
            let mut qs: Vec<String> = Vec::new();
            for p in params {
                if let Some((k, v)) = p.split_once('=') {
                    if k != "sessionID" {
                        qs.push(format!("{}={}", percent_encode(k), percent_encode(v)));
                    }
                }
            }
            Some((
                "GET",
                format!(
                    "/api/session/{}/message?{}",
                    percent_encode(sid),
                    qs.join("&")
                ),
            ))
        }
        _ => None,
    }
}

async fn oc_service(
    op: &str,
    params: &[String],
    timeout: Duration,
) -> Result<Option<Value>, String> {
    let Some((method, path)) = service_route(op, params) else {
        return Ok(None);
    };
    let Some(svc) = owner_endpoint() else {
        return Ok(None);
    };
    let resp = direct_http_json(&svc, method, &path, timeout).await?;
    if matches!(resp.status, 401 | 403 | 404 | 405) {
        return Ok(None);
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("OpenCode's service answered {}", resp.status));
    }
    let j: Value = serde_json::from_slice(&resp.body)
        .map_err(|_| "Invalid JSON from OpenCode service.".to_string())?;
    let data = j.get("data").cloned().unwrap_or(j);
    Ok(Some(data))
}

pub async fn oc_cli(
    exe: &str,
    op: &str,
    params: &[String],
    timeout: Duration,
    svc: Option<Option<&ServiceEndpoint>>,
    lease: Option<&ServiceLease>,
    profile: &Profile,
) -> Result<Value, String> {
    let mut args = vec!["api".to_string(), op.to_string()];
    for p in params {
        args.push("--param".into());
        args.push(p.clone());
    }
    if let Some(svc_opt) = svc {
        args.extend(Profile::target_args(svc_opt));
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cmd = Command::new(exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(svc_opt) = svc {
        cmd.env_clear()
            .envs(profile.environment(svc_opt, &cwd, svc_opt.is_none()));
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_bounded_standalone_output(
        &mut cmd,
        timeout,
        lease,
        &format!("opencode api {op} timed out"),
        &format!("opencode api {op} failed"),
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "opencode api {op} exited {}",
            out.status.code().unwrap_or(1)
        ));
    }
    let j: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("opencode api {op} invalid JSON: {e}"))?;
    Ok(j.get("data").cloned().unwrap_or(j))
}

pub async fn oc_api(
    exe: &str,
    op: &str,
    params: &[String],
    timeout: Duration,
    mode: &OcMode,
    profile: &Profile,
) -> Result<Value, String> {
    match mode {
        OcMode::Standalone => Err("A private fallback run has no shared session API.".into()),
        OcMode::Endpoint(ep) => {
            if let Some((method, path)) = service_route(op, params) {
                let res = service_api(ep, &path, method, None, timeout).await?;
                return Ok(res.get("data").cloned().unwrap_or(res));
            }
            oc_cli(exe, op, params, timeout, Some(Some(ep)), None, profile).await
        }
        OcMode::Worker => {
            let lease = profile
                .acquire(AcquireOptions::default())
                .await
                .map_err(|e| e.message)?;
            let res = async {
                if lease.svc.is_none() && op.starts_with("session.") {
                    return Err("Worker session service is unavailable.".into());
                }
                if let (Some(ep), Some((method, path))) =
                    (lease.svc.as_ref(), service_route(op, params))
                {
                    let r = service_api(ep, &path, method, None, timeout).await?;
                    return Ok(r.get("data").cloned().unwrap_or(r));
                }
                oc_cli(
                    exe,
                    op,
                    params,
                    timeout,
                    Some(lease.svc.as_ref()),
                    Some(&lease),
                    profile,
                )
                .await
            }
            .await;
            lease.release();
            res
        }
        OcMode::Owner => {
            if let Some(direct) = oc_service(op, params, timeout).await? {
                return Ok(direct);
            }
            oc_cli(exe, op, params, timeout, None, None, profile).await
        }
    }
}

pub async fn active_sessions(exe: &str, mode: &OcMode, profile: &Profile) -> Option<Vec<String>> {
    let act = oc_api(
        exe,
        "session.active",
        &[],
        Duration::from_secs(8),
        mode,
        profile,
    )
    .await
    .ok()?;
    if let Some(arr) = act.as_array() {
        let list: Vec<String> = arr
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .or_else(|| x.get("sessionID").and_then(Value::as_str))
                    .or_else(|| x.get("id").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .collect();
        return Some(list);
    }
    act.as_object().map(|m| m.keys().cloned().collect())
}

pub async fn session_busy(
    exe: &str,
    session: &str,
    mode: &OcMode,
    profile: &Profile,
) -> Option<bool> {
    active_sessions(exe, mode, profile)
        .await
        .map(|list| list.iter().any(|id| id == session))
}

static USE_LEGACY_MESSAGES_OP: AtomicBool = AtomicBool::new(false);

pub async fn session_messages(
    exe: &str,
    session: &str,
    mode: &OcMode,
    profile: &Profile,
) -> Result<Value, String> {
    let params = vec![
        format!("sessionID={session}"),
        "limit=3".into(),
        "order=desc".into(),
        "type=assistant".into(),
    ];
    let first = if USE_LEGACY_MESSAGES_OP.load(Ordering::Relaxed) {
        "session.messages"
    } else {
        "session.message.list"
    };
    match oc_api(exe, first, &params, Duration::from_secs(8), mode, profile).await {
        Ok(v) => Ok(v),
        Err(e) => {
            let lower = e.to_ascii_lowercase();
            if !lower.contains("not found") && !lower.contains("unknown operation") {
                return Err(e);
            }
            let alt = if first == "session.messages" {
                USE_LEGACY_MESSAGES_OP.store(false, Ordering::Relaxed);
                "session.message.list"
            } else {
                USE_LEGACY_MESSAGES_OP.store(true, Ordering::Relaxed);
                "session.messages"
            };
            oc_api(exe, alt, &params, Duration::from_secs(8), mode, profile).await
        }
    }
}

pub async fn stop_session(
    exe: &str,
    session: &str,
    mode: &OcMode,
    profile: &Profile,
) -> (Option<bool>, Option<bool>) {
    let interrupted = oc_api(
        exe,
        "session.interrupt",
        &[format!("sessionID={session}")],
        Duration::from_secs(8),
        mode,
        profile,
    )
    .await
    .ok()
    .map(|v| {
        v.get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });

    let mut busy = None;
    for i in 0..4 {
        tokio::time::sleep(Duration::from_millis(if i > 0 { 1500 } else { 400 })).await;
        busy = session_busy(exe, session, mode, profile).await;
        if busy != Some(true) {
            break;
        }
    }
    (interrupted, busy)
}

/// Checks if a worker OpenCode provider needs sign-in. Matches `server.mjs:missingSignIn`.
pub async fn missing_sign_in(
    profile: &Profile,
    svc: Option<&ServiceEndpoint>,
    model: &str,
    cwd: &Path,
    effort: Option<&str>,
    cached_free: Option<bool>,
    lease: Option<&ServiceLease>,
) -> Result<String, String> {
    if !model.contains('/') {
        return Ok(String::new());
    }
    let models = profile.listed_models(svc, cwd, lease).await?;
    profile.record_model_limits(&models);
    let current = models
        .iter()
        .find(|entry| ref_of(entry).eq_ignore_ascii_case(model));
    let Some(current) = current else {
        return Ok(format!(
            "Model \"{model}\" is missing from the OpenCode worker catalog. The worker config copy may be stale. It refreshes for new jobs as soon as the current OpenCode workers finish."
        ));
    };
    let disabled = current.get("enabled") == Some(&Value::Bool(false))
        || current
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty() && t != "chat")
        || current
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s != "active" && s != "beta");
    if disabled {
        return Ok(format!(
            "Model \"{model}\" is unavailable for OpenCode workers."
        ));
    }
    if let (Some(eff), Some(_)) = (effort.filter(|s| !s.is_empty()), svc) {
        let levels: Vec<String> = current
            .get("variants")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !levels.iter().any(|l| l == eff) {
            return Ok(if levels.is_empty() {
                format!("{model} has no effort levels; leave `effort` out")
            } else {
                format!(
                    "{model} has effort levels {}; \"{eff}\" is not one of them",
                    levels.join(", ")
                )
            });
        }
    }
    let provider = current
        .get("providerID")
        .and_then(Value::as_str)
        .unwrap_or("");
    let free = if svc.is_some() {
        is_free_model(current)
    } else {
        cached_free.unwrap_or(false)
    };
    if is_local_model(current, &profile.provider_base_urls(cwd)) || free {
        return Ok(String::new());
    }
    let rows = profile.integrations(svc, cwd, lease).await?;
    let available = profile
        .available_providers(svc, cwd, Some(&models), lease)
        .await?;
    let status = sign_in_status(&rows, provider, Some(&available));
    let listed_in_rows = rows
        .iter()
        .any(|r| r.get("id").and_then(Value::as_str) == Some(provider));
    if status != "Missing"
        && status != "Sign in again"
        && (svc.is_some() || available.get(provider) == Some(&true) || listed_in_rows)
    {
        return Ok(String::new());
    }
    let helper_cmd = env::current_exe()
        .ok()
        .and_then(|exe_path| {
            let mut cur = exe_path.parent();
            for _ in 0..4 {
                if let Some(dir) = cur {
                    let cand = dir.join("bridge-auth.mjs");
                    if cand.exists() {
                        return Some(format!("node \"{}\"", cand.display()));
                    }
                    cur = dir.parent();
                }
            }
            None
        })
        .or_else(|| {
            let cand = env::current_dir().ok()?.join("bridge-auth.mjs");
            cand.exists()
                .then(|| format!("node \"{}\"", cand.display()))
        })
        .unwrap_or_else(|| {
            let self_exe = env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "workers-bridge".into());
            format!("\"{self_exe}\" auth")
        });
    Ok(format!(
        "Worker provider \"{provider}\" {}. Sign in for workers in Claude Workers › Workers, or run: {helper_cmd} login {provider}",
        if status == "Sign in again" {
            "needs a fresh sign-in"
        } else {
            "has no sign-in"
        }
    ))
}

/// Fetches the live OpenCode model & agent catalog. Matches `server.mjs:fetchCatalog`.
pub async fn fetch_catalog(
    exe: &str,
    personal: bool,
    wait_for_config: bool,
    profile: &Profile,
) -> Result<Catalog, ServiceError> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_str = cwd.to_string_lossy().into_owned();

    let (models_val, agents_val, def_val, configured) = if personal {
        let mode = OcMode::Owner;
        let (m, a, d) = tokio::join!(
            oc_api(
                exe,
                "model.list",
                &[],
                Duration::from_secs(20),
                &mode,
                profile
            ),
            oc_api(
                exe,
                "agent.list",
                &[],
                Duration::from_secs(20),
                &mode,
                profile
            ),
            oc_api(
                exe,
                "model.default",
                &[],
                Duration::from_secs(20),
                &mode,
                profile
            ),
        );
        (
            m.map_err(ServiceError::msg)?,
            a.map_err(ServiceError::msg)?,
            d.ok(),
            HashMap::new(),
        )
    } else {
        let lease = profile
            .acquire(AcquireOptions {
                wait_for_config,
                ..Default::default()
            })
            .await?;
        let res = async {
            if let Some(ref ep) = lease.svc {
                profile.warm(ep, &cwd).await.map_err(ServiceError::msg)?;
            }
            let ask = |op: &'static str, path: &'static str| {
                let lease_ref = &lease;
                let cwd_s = cwd_str.clone();
                async move {
                    if let Some(ep) = lease_ref.svc.as_ref() {
                        let r = service_api(
                            ep,
                            &format!("{path}?directory={}", percent_encode(&cwd_s)),
                            "GET",
                            None,
                            Duration::from_secs(20),
                        )
                        .await
                        .map_err(ServiceError::msg)?;
                        Ok(r.get("data").cloned().unwrap_or(r))
                    } else {
                        // Each concurrent standalone DB client gets its own child-bearing private
                        // lease so its PID/birth stays protected until exit is confirmed.
                        let helper_lease = lease_ref.fork_private_child()?;
                        let res = oc_cli(
                            exe,
                            op,
                            &[format!("directory={cwd_s}")],
                            Duration::from_secs(20),
                            Some(None),
                            Some(&helper_lease),
                            profile,
                        )
                        .await
                        .map_err(ServiceError::msg);
                        helper_lease.release();
                        res
                    }
                }
            };
            let (m, a, d) = tokio::join!(
                ask("model.list", "/api/model"),
                ask("agent.list", "/api/agent"),
                ask("model.default", "/api/model/default"),
            );
            Ok::<_, ServiceError>((m?, a?, d.ok(), profile.provider_base_urls(&cwd)))
        }
        .await;
        lease.release();
        res?
    };

    let models_arr = models_val.as_array().cloned().unwrap_or_default();
    let agents_arr = agents_val.as_array().cloned().unwrap_or_default();
    profile.record_model_limits(&models_arr);

    let mut all_order: Vec<String> = Vec::new();
    let mut all_map: HashMap<String, CatalogModel> = HashMap::new();
    let mut bases: HashMap<String, String> = HashMap::new();

    for m in &models_arr {
        if m.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        if let Some(t) = m.get("type").and_then(Value::as_str) {
            if !t.is_empty() && t != "chat" {
                continue;
            }
        }
        if let Some(st) = m.get("status").and_then(Value::as_str) {
            if !st.is_empty() && st != "active" && st != "beta" {
                continue;
            }
        }
        let r = ref_of(m);
        let provider = m
            .get("providerID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = m
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let efforts = m
            .get("variants")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let local = is_local_model(m, &configured);
        if !all_map.contains_key(&r) {
            all_order.push(r.clone());
        }
        if local {
            if let Some(b) = base_url_of(m, &configured) {
                bases.insert(r.clone(), b.trim_end_matches('/').to_string());
            }
        }
        let context = m
            .get("limit")
            .and_then(|l| l.get("context"))
            .and_then(workers_core::json_compat::js_positive_safe_int)
            .unwrap_or(0);
        all_map.insert(
            r.clone(),
            CatalogModel {
                model_ref: r,
                provider,
                id,
                efforts,
                free: is_free_model(m),
                local,
                offline: false,
                context,
            },
        );
    }

    // Probe local servers in parallel (1.5s timeout each).
    let unique_bases: Vec<String> = bases
        .values()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut probe_tasks = Vec::with_capacity(unique_bases.len());
    for b in unique_bases {
        probe_tasks.push(tokio::spawn(async move {
            let up = probe_local_http(&b, Duration::from_millis(1500)).await;
            (b, up)
        }));
    }
    let mut up_map: HashMap<String, bool> = HashMap::new();
    for handle in probe_tasks {
        if let Ok((b, up)) = handle.await {
            up_map.insert(b, up);
        }
    }
    for (r, b) in bases {
        if let Some(cm) = all_map.get_mut(&r) {
            cm.offline = !up_map.get(&b).copied().unwrap_or(false);
        }
    }

    let models: Vec<CatalogModel> = all_order
        .into_iter()
        .filter_map(|r| all_map.remove(&r))
        .collect();

    let default_model = def_val.as_ref().and_then(|d| {
        let p = d.get("providerID").and_then(Value::as_str)?;
        let id = d.get("id").and_then(Value::as_str)?;
        (!p.is_empty() && !id.is_empty()).then(|| format!("{p}/{id}"))
    });

    let agents: Vec<CatalogAgent> = agents_arr
        .iter()
        .map(|a| {
            let name = a
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let hidden = a.get("hidden").and_then(Value::as_bool).unwrap_or(false);
            let mode = a
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = if let Some(m) = a.get("model") {
                if let Some(id) = m
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let prov = m.get("providerID").and_then(Value::as_str).unwrap_or("");
                    let variant = m
                        .get("variant")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    match variant {
                        Some(v) => format!("{prov}/{id}#{v}"),
                        None => format!("{prov}/{id}"),
                    }
                } else if let Some(ref dm) = default_model {
                    format!("{dm} (default)")
                } else {
                    "default model".into()
                }
            } else if let Some(ref dm) = default_model {
                format!("{dm} (default)")
            } else {
                "default model".into()
            };
            let raw_desc = a.get("description").and_then(Value::as_str).unwrap_or("");
            let first_sentence = first_sentence_slice(raw_desc);
            let description: String = first_sentence.chars().take(90).collect();
            CatalogAgent {
                name,
                hidden,
                mode,
                guarded: Some(guarded_agent(a)),
                model,
                description,
            }
        })
        .collect();

    Ok(Catalog {
        at: now_ms(),
        models,
        agents,
        default_model,
    })
}

/// Matches JS `(a.description || "").split(/(?<=\.)\s/)[0]`.
fn first_sentence_slice(s: &str) -> &str {
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'.' && bytes[i + 1].is_ascii_whitespace() {
            return &s[..=i];
        }
    }
    s
}
