pub mod http;
pub mod supervisor;

use crate::{
    config::{
        effective_max_context, find_opencode, owner_model_context, resolve_path, worker_settings,
    },
    state::{now_ms, parse_node_json, random_uuid},
};
use http::{percent_encode, service_api, ServiceEndpoint};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    future::Future,
    net::TcpListener,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use workers_core::{
    identity::{
        check_match, kill_verified_tree, legacy_bridge, legacy_worker, process_birth, ProcessMatch,
    },
    jsonc::{decode_jsonc, is_secret_key_name, provider_secrets, without_magic, Sha256},
    lock::atomic_write_retry,
    paths::home_path,
};

/// Runs a short-lived standalone subprocess with a bounded timeout, binding its PID to `lease`
/// when running in standalone mode (`lease.svc.is_none()`). On timeout, terminates the process
/// tree and waits up to 3s for confirmed exit; if termination cannot be confirmed while holding
/// a standalone lease, abandons the lease so the child's PID stays on disk protecting `jobs.db`.
pub async fn run_bounded_standalone_output(
    cmd: &mut Command,
    timeout: Duration,
    lease: Option<&ServiceLease>,
    timeout_msg: &str,
    spawn_prefix: &str,
) -> Result<std::process::Output, String> {
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("{spawn_prefix}: {e}"))?;
    let child_pid = child.id().unwrap_or(0);
    let child_birth = (child_pid > 0)
        .then(|| process_birth(child_pid).ok().flatten())
        .flatten();
    if let Some(l) = lease {
        if l.svc.is_none() && child_pid > 0 {
            if let Err(e) = l.bind_client(child_pid) {
                if let Some(ref b) = child_birth {
                    kill_verified_tree(child_pid, b);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                if child.try_wait().ok().flatten().is_none() {
                    l.abandon();
                }
                return Err(format!(
                    "{spawn_prefix}: failed to bind standalone child to lease: {}",
                    e.message
                ));
            }
        }
    }
    let stdout_task = child.stdout.take().map(|mut s| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
            buf
        })
    });
    let stderr_task = child.stderr.take().map(|mut s| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
            buf
        })
    });

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            let stdout = match stdout_task {
                Some(h) => tokio::time::timeout(Duration::from_secs(1), h)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let stderr = match stderr_task {
                Some(h) => tokio::time::timeout(Duration::from_secs(1), h)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        Ok(Err(e)) => {
            if let Some(h) = stdout_task {
                h.abort();
            }
            if let Some(h) = stderr_task {
                h.abort();
            }
            if child.try_wait().ok().flatten().is_none() {
                if let Some(ref b) = child_birth {
                    kill_verified_tree(child_pid, b);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                if child.try_wait().ok().flatten().is_none() {
                    if let Some(l) = lease {
                        if l.svc.is_none() {
                            l.abandon();
                        }
                    }
                }
            }
            Err(format!("{spawn_prefix}: {e}"))
        }
        Err(_) => {
            if let Some(ref b) = child_birth {
                kill_verified_tree(child_pid, b);
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            if child.try_wait().ok().flatten().is_none() {
                if let Some(l) = lease {
                    if l.svc.is_none() {
                        l.abandon();
                    }
                }
            }
            if let Some(h) = stdout_task {
                h.abort();
            }
            if let Some(h) = stderr_task {
                h.abort();
            }
            Err(timeout_msg.to_string())
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl ServiceError {
    pub fn msg(m: impl Into<String>) -> Self {
        Self {
            code: None,
            message: m.into(),
        }
    }
    pub fn coded(code: &'static str, m: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: m.into(),
        }
    }
}

impl From<String> for ServiceError {
    fn from(message: String) -> Self {
        Self::msg(message)
    }
}

impl From<&str> for ServiceError {
    fn from(message: &str) -> Self {
        Self::msg(message)
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConfigDrain {
    pub fallbacks: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub hash: String,
    #[serde(default)]
    pub files: Vec<String>,
    pub pid: Option<u32>,
    #[serde(default)]
    pub birth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default)]
    pub launch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopping: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_drain: Option<ConfigDrain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capped_models: Option<BTreeMap<String, u64>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdmissionTicket {
    pid: u32,
    birth: String,
    ticket: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Registration {
    pid: u32,
    url: String,
    password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseChild {
    pid: u32,
    birth: String,
}

impl LeaseChild {
    fn may_run(&self) -> bool {
        // Binding failed before a birth stamp could be established. A PID
        // alone cannot authorize termination, but absence proves it is gone.
        if self.birth.is_empty() {
            return !matches!(process_birth(self.pid), Ok(None));
        }
        check_match(self.pid, &self.birth) != ProcessMatch::Dead
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseRecord {
    pid: Option<u32>,
    birth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<LeaseChild>,
}

pub struct Snapshot {
    pub files: BTreeMap<String, Vec<u8>>,
    pub hash: String,
    pub capped_models: BTreeMap<String, u64>,
}

#[derive(Clone)]
pub struct Profile {
    pub home: PathBuf,
    pub home_overridden: bool,
    pub root: PathBuf,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub xdg_state_home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub opencode_db: PathBuf,
    pub registration: PathBuf,
    pub contract: PathBuf,
    pub manifest: PathBuf,
    pub model_limits_file: PathBuf,
    pub leases: PathBuf,
    pub admission: PathBuf,
    pub worker_file: PathBuf,
    pub exe: String,
}

fn configured_agent_model<'a>(cfg: &'a Value, name: &str) -> Option<&'a Value> {
    ["agents", "agent"].into_iter().find_map(|container| {
        cfg.get(container)?
            .get(name)?
            .get("model")
            .filter(|v| !model_ref_string(Some(v)).is_empty())
    })
}

pub(crate) fn model_ref_string(r: Option<&Value>) -> String {
    match r {
        Some(Value::String(s)) => s.split('#').next().unwrap_or("").trim().to_string(),
        Some(Value::Object(obj)) => {
            let pid = obj.get("providerID").and_then(Value::as_str).unwrap_or("");
            let id = obj
                .get("id")
                .or_else(|| obj.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !pid.is_empty() && !id.is_empty() {
                format!("{pid}/{id}")
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

/// Ports `job-service.mjs:resolveOpenCodeCaps`.
pub fn resolve_opencode_caps(
    cfg: &Value,
    workers_raw: &Value,
    known_limits: &HashMap<String, u64>,
) -> Vec<(String, u64)> {
    let settings = worker_settings(workers_raw);
    let mut order: Vec<String> = Vec::new();
    let mut by_lower: HashMap<String, (String, u64)> = HashMap::new();
    for w in &settings.workers {
        if w.runs != workers_core::workers::WorkerRuns::OpenCode {
            continue;
        }
        let cap = effective_max_context(Some(w), settings.max_context);
        if cap == 0 {
            continue;
        }
        let ref_str = if !w.model.is_empty() {
            w.model.clone()
        } else {
            let from_agent = configured_agent_model(cfg, &w.agent);
            let m = model_ref_string(from_agent);
            if !m.is_empty() {
                m
            } else {
                model_ref_string(cfg.get("model"))
            }
        };
        if ref_str.is_empty() || !ref_str.contains('/') {
            continue;
        }
        let key = ref_str.to_ascii_lowercase();
        let win = owner_model_context(cfg, &ref_str).or_else(|| known_limits.get(&key).copied());
        let Some(w_ctx) = win else {
            continue;
        };
        if w_ctx <= cap {
            continue;
        }
        match by_lower.get_mut(&key) {
            Some((_, existing_cap)) => {
                if cap < *existing_cap {
                    *existing_cap = cap;
                }
            }
            None => {
                order.push(key.clone());
                by_lower.insert(key, (ref_str, cap));
            }
        }
    }
    order
        .into_iter()
        .filter_map(|k| by_lower.remove(&k))
        .collect()
}

/// Ports `job-service.mjs:workerOpenCodeConfig`.
pub fn worker_opencode_config(config: &Value, model_caps: &[(String, u64)]) -> Option<Value> {
    let entries: Vec<(&str, u64)> = model_caps
        .iter()
        .filter(|(r, c)| r.find('/').is_some_and(|idx| idx > 0) && *c > 0)
        .map(|(r, c)| (r.as_str(), *c))
        .collect();
    let lean = without_magic(config);
    if lean.is_none() && entries.is_empty() {
        return None;
    }
    let mut doc = match lean {
        Some(v) => v,
        None => {
            let mut cloned = config.as_object().cloned().unwrap_or_default();
            let mut compaction = cloned
                .get("compaction")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            compaction.insert("auto".into(), Value::Bool(true));
            cloned.insert("compaction".into(), Value::Object(compaction));
            Value::Object(cloned)
        }
    };
    let Some(doc_obj) = doc.as_object_mut() else {
        return Some(doc);
    };
    for (ref_str, cap) in entries {
        let Some((provider, id)) = ref_str.split_once('/') else {
            continue;
        };
        let has_singular = doc_obj
            .get("provider")
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(provider));
        let has_plural = doc_obj
            .get("providers")
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(provider));
        let key = if has_singular && !has_plural {
            "provider"
        } else {
            "providers"
        };
        let mut container = doc_obj
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut prov = container
            .get(provider)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut models = prov
            .get("models")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut model = models
            .get(id)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut limit = model
            .get("limit")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        limit.insert("context".into(), json!(cap));
        if limit
            .get("input")
            .and_then(Value::as_f64)
            .is_some_and(|v| v > cap as f64)
        {
            limit.insert("input".into(), json!(cap));
        }
        if limit
            .get("output")
            .and_then(Value::as_f64)
            .is_some_and(|v| v > cap as f64)
        {
            limit.insert("output".into(), json!(cap));
        }
        model.insert("limit".into(), Value::Object(limit));
        models.insert(id.to_string(), Value::Object(model));
        prov.insert("models".into(), Value::Object(models));
        container.insert(provider.to_string(), Value::Object(prov));
        doc_obj.insert(key.to_string(), Value::Object(container));
    }
    Some(doc)
}

fn self_birth_cached() -> Result<String, ServiceError> {
    static CELL: OnceLock<String> = OnceLock::new();
    if let Some(s) = CELL.get() {
        return Ok(s.clone());
    }
    let stamp = process_birth(std::process::id())
        .map_err(|e| ServiceError::msg(format!("Cannot verify worker process creation time: {e}")))?
        .ok_or_else(|| ServiceError::msg("Cannot verify worker process creation time."))?;
    let _ = CELL.set(stamp.clone());
    Ok(stamp)
}

/// Prefer the system ICU collator when available. Ordering can vary across
/// operating systems and ICU versions. A generation belongs to one installation.
pub fn icu_locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    #[cfg(windows)]
    if let Some(ord) = windows_icu_strcoll(a, b) {
        return ord;
    }
    icu_locale_cmp_fallback(a, b)
}

#[cfg(windows)]
fn windows_icu_strcoll(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    use std::ffi::c_void;

    type UcolOpen = unsafe extern "C" fn(*const i8, *mut i32) -> *mut c_void;
    type UcolStrcoll = unsafe extern "C" fn(*const c_void, *const u16, i32, *const u16, i32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(
            h_module: *mut c_void,
            lp_proc_name: *const std::ffi::c_char,
        ) -> *const c_void;
    }

    struct IcuCollator {
        coll: *mut c_void,
        strcoll: UcolStrcoll,
    }
    // SAFETY: `coll` is only accessed while holding the enclosing `StdMutex`.
    unsafe impl Send for IcuCollator {}

    static COLLATOR: OnceLock<Option<StdMutex<IcuCollator>>> = OnceLock::new();
    let lock = COLLATOR
        .get_or_init(|| unsafe {
            let name: Vec<u16> = "icu.dll\0".encode_utf16().collect();
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x00000800;
            let module = LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if module.is_null() {
                return None;
            }
            let open_ptr = GetProcAddress(module, c"ucol_open".as_ptr());
            let strcoll_ptr = GetProcAddress(module, c"ucol_strcoll".as_ptr());
            if open_ptr.is_null() || strcoll_ptr.is_null() {
                return None;
            }
            let ucol_open: UcolOpen = std::mem::transmute(open_ptr);
            let ucol_strcoll: UcolStrcoll = std::mem::transmute(strcoll_ptr);
            let mut status: i32 = 0;
            let coll = ucol_open(std::ptr::null(), &mut status);
            if coll.is_null() || status > 0 {
                return None;
            }
            Some(StdMutex::new(IcuCollator {
                coll,
                strcoll: ucol_strcoll,
            }))
        })
        .as_ref()?;

    let a16: Vec<u16> = a.encode_utf16().collect();
    let b16: Vec<u16> = b.encode_utf16().collect();
    let a_len = i32::try_from(a16.len()).ok()?;
    let b_len = i32::try_from(b16.len()).ok()?;
    let guard = lock.lock().ok()?;
    let cmp = unsafe { (guard.strcoll)(guard.coll, a16.as_ptr(), a_len, b16.as_ptr(), b_len) };
    Some(cmp.cmp(&0))
}

fn icu_locale_cmp_fallback(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    const ASCII_PRIMARY: &[u8] =
        b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";

    fn primary_key(ch: char) -> (u8, u32) {
        if ch.is_ascii() {
            let lower = (ch as u8).to_ascii_lowercase();
            if let Some(pos) = ASCII_PRIMARY.iter().position(|&x| x == lower) {
                return (1, pos as u32);
            }
            return (0, u32::from(lower));
        }
        let folded = ch.to_lowercase().next().unwrap_or(ch);
        (2, u32::from(folded))
    }

    fn tertiary_key(ch: char) -> u8 {
        if ch.is_uppercase() {
            1
        } else {
            0
        }
    }

    let mut ia = a.chars();
    let mut ib = b.chars();
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                let ord = primary_key(ca).cmp(&primary_key(cb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (None, None) => break,
        }
    }

    for (ca, cb) in a.chars().zip(b.chars()) {
        let ord = tertiary_key(ca).cmp(&tertiary_key(cb));
        if ord != Ordering::Equal {
            return ord;
        }
    }

    a.cmp(b)
}

fn skip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(auth\.json|service(?:-[\w-]+)?\.json|node_modules|\.git)$|\.(bak|backup)|\.lock(?:$|\.(?:guard|claim)-)|\.(db|sqlite)(-wal|-shm)?$",
        )
        .expect("valid skip regex")
    })
}

fn strip_secret_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(_API_KEY|_AUTH_TOKEN|_ACCESS_TOKEN)$|^WORKERS_PROVIDER_")
            .expect("valid secret env regex")
    })
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if !rest.starts_with("UNC\\") {
                return PathBuf::from(rest);
            }
        }
    }
    p
}

/// Canonicalizes a path even when leaf components do not exist yet.
/// Matches `job-service.mjs:canonical`.
pub fn canonical_path(file: &Path) -> Result<PathBuf, ServiceError> {
    match fs::canonicalize(file) {
        Ok(p) => return Ok(strip_verbatim(p)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(strip_verbatim(resolve_path(file)));
        }
        Err(e) => return Err(ServiceError::msg(format!("Worker profile path error: {e}"))),
    }
    let Some(parent) = file.parent() else {
        return Err(ServiceError::msg("Worker profile drive is unavailable."));
    };
    if parent == file || parent.as_os_str().is_empty() {
        return Err(ServiceError::msg("Worker profile drive is unavailable."));
    }
    let base = file
        .file_name()
        .ok_or_else(|| ServiceError::msg("Worker profile path error."))?;
    Ok(canonical_path(parent)?.join(base))
}

/// Returns true if `file` is equal to or inside `dir`.
/// Matches `job-service.mjs:inside`.
pub fn inside_dir(dir: &Path, file: &Path) -> bool {
    let dir_comps: Vec<Component<'_>> = dir.components().collect();
    let file_comps: Vec<Component<'_>> = file.components().collect();
    if file_comps.len() < dir_comps.len() {
        return false;
    }
    #[cfg(windows)]
    {
        dir_comps.iter().zip(file_comps.iter()).all(|(a, b)| {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        })
    }
    #[cfg(not(windows))]
    {
        dir_comps == file_comps[..dir_comps.len()]
    }
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ServiceError> {
    let mut text = serde_json::to_string(value)
        .map_err(|e| ServiceError::msg(format!("JSON serialize error: {e}")))?;
    text.push('\n');
    atomic_write_retry(path, text.as_bytes())
        .map_err(|e| ServiceError::msg(format!("Could not write {}: {e}", path.display())))
}

fn active_sessions(response: &Value) -> Result<std::collections::BTreeSet<String>, ServiceError> {
    let invalid = || ServiceError::msg("Cannot verify active OpenCode sessions");
    match &response["data"] {
        Value::Object(map) => Ok(map.keys().cloned().collect()),
        Value::Array(rows) => rows
            .iter()
            .map(|row| {
                row.as_str()
                    .or_else(|| row["sessionID"].as_str())
                    .or_else(|| row["id"].as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(invalid)
            })
            .collect(),
        _ => Err(invalid()),
    }
}

#[test]
fn active_sessions_accepts_both_protocols_and_rejects_unknown_status() {
    let ids = active_sessions(&json!({"data":{"ses_a":{},"ses_b":{}}})).unwrap();
    assert_eq!(
        ids,
        active_sessions(&json!({"data":["ses_a",{"sessionID":"ses_b"}]})).unwrap()
    );
    assert!(active_sessions(&json!({"data":[{}]})).is_err());
    assert!(active_sessions(&json!({})).is_err());
}

// Older releases used mkdir with the user's umask. Do not adopt an existing
// group-writable tree: another group member might have populated it. Keep the
// replacement stable even if the old directory is subsequently removed.
pub(crate) fn service_root(home: &Path) -> PathBuf {
    let root = home.join("job-service");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let private = home.join("job-service-private");
        if private.symlink_metadata().is_ok() {
            return private;
        }
        if root.symlink_metadata().is_ok_and(|m| {
            m.is_dir()
                && m.uid() == rustix::process::geteuid().as_raw()
                && m.mode() & 0o022 == 0o020
        }) {
            eprintln!("Using {} for new OpenCode jobs; the group-writable database in {} is left untouched.",private.display(),root.display());
            return private;
        }
    }
    root
}

impl Profile {
    pub fn from_env() -> Self {
        let user_home = home_path();
        let env_non_empty = |k: &str| env::var(k).ok().filter(|v| !v.is_empty());

        let workers_home_env = env_non_empty("WORKERS_HOME");
        let home_overridden = workers_home_env.is_some();
        let home = resolve_path(
            &workers_home_env
                .map(PathBuf::from)
                .unwrap_or_else(|| user_home.join(".config").join("claude-workers")),
        );
        let root = service_root(&home);
        let dst = resolve_path(
            &env_non_empty("WORKERS_OPENCODE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("config")),
        );
        let xdg_state_home = root.join("state");
        let xdg_data_home = root.join("data");
        let opencode_db = root.join("jobs.db");
        let src = resolve_path(
            &env_non_empty("OPENCODE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    env_non_empty("XDG_CONFIG_HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| user_home.join(".config"))
                        .join("opencode")
                }),
        );
        let registration = xdg_state_home.join("opencode").join("service.json");
        let contract = home.join("job-service.json");
        let manifest = root.join("generation.json");
        let model_limits_file = root.join("model-limits.json");
        let leases = root.join("clients");
        let admission = root.join("admission");
        let worker_file = resolve_path(
            &env_non_empty("WORKERS_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("workers.json")),
        );
        let exe = find_opencode(&user_home);

        Self {
            home,
            home_overridden,
            root,
            src,
            dst,
            xdg_state_home,
            xdg_data_home,
            opencode_db,
            registration,
            contract,
            manifest,
            model_limits_file,
            leases,
            admission,
            worker_file,
            exe,
        }
    }

    pub fn unmigrated(&self) -> String {
        if self.home_overridden || self.home.exists() {
            return String::new();
        }
        let old = home_path().join(".config").join("opencode-bridge");
        if old.exists() {
            format!(
                "Pre-4.0 settings remain in {}. Back them up and migrate them manually to {} before running workers. See docs/bridge.md, Renamed in 4.0.0.",
                old.display(),
                self.home.display()
            )
        } else {
            String::new()
        }
    }

    pub fn read_manifest(&self) -> Result<Option<Manifest>, ServiceError> {
        match fs::read_to_string(&self.manifest) {
            Ok(text) => serde_json::from_str::<Manifest>(&text)
                .map(Some)
                .map_err(|_| ServiceError::msg("Invalid worker profile file: generation.json")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(ServiceError::msg(
                "Invalid worker profile file: generation.json",
            )),
        }
    }

    pub fn write_manifest(&self, gen: &Manifest) -> Result<(), ServiceError> {
        atomic_json(&self.manifest, gen)
    }

    fn registered(&self) -> Option<Registration> {
        let text = fs::read_to_string(&self.registration).ok()?;
        serde_json::from_str::<Registration>(&text).ok()
    }

    pub fn endpoint_for(&self, gen: &Manifest, port: u16) -> Option<ServiceEndpoint> {
        let r = self.registered()?;
        let birth = gen.birth.as_ref()?;
        if Some(r.pid) == gen.pid && r.url == format!("http://127.0.0.1:{port}") {
            Some(ServiceEndpoint {
                pid: r.pid,
                url: r.url,
                password: r.password,
                birth: birth.clone(),
            })
        } else {
            None
        }
    }

    fn endpoint(&self, gen: &Manifest) -> Option<ServiceEndpoint> {
        let port = gen.port?;
        self.endpoint_for(gen, port)
    }

    pub fn source_model_context(&self, r: &str) -> Option<u64> {
        for name in ["opencode.json", "opencode.jsonc"] {
            let file = self.src.join(name);
            let Ok(text) = fs::read_to_string(file) else {
                continue;
            };
            if let Ok(cfg) = decode_jsonc(&text) {
                if let Some(ctx) = owner_model_context(&cfg, r) {
                    return Some(ctx);
                }
            }
        }
        None
    }

    pub fn known_model_limits(&self) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        let Ok(raw) = fs::read_to_string(&self.model_limits_file) else {
            return out;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return out;
        };
        for (k, v) in map {
            if let Some(c) = workers_core::json_compat::js_positive_safe_int(&v) {
                out.insert(k.to_ascii_lowercase(), c);
            }
        }
        out
    }

    pub fn active_capped_models(&self) -> BTreeMap<String, u64> {
        self.read_manifest()
            .ok()
            .flatten()
            .and_then(|m| m.capped_models)
            .unwrap_or_default()
    }

    pub fn record_model_limits(&self, models: &[Value]) -> bool {
        if models.is_empty() {
            return false;
        }
        let mut known = self.known_model_limits();
        let capped = self.active_capped_models();
        let mut changed = false;
        for m in models {
            let pid = m.get("providerID").and_then(Value::as_str).unwrap_or("");
            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
            if pid.is_empty() || id.is_empty() {
                continue;
            }
            let Some(ctx) = m
                .get("limit")
                .and_then(|l| l.get("context"))
                .and_then(workers_core::json_compat::js_positive_safe_int)
            else {
                continue;
            };
            let key = format!("{pid}/{id}").to_ascii_lowercase();
            if capped.get(&key) == Some(&ctx) {
                continue;
            }
            if known.get(&key) != Some(&ctx) {
                known.insert(key, ctx);
                changed = true;
            }
        }
        if changed {
            if self.secure_root().is_err() {
                return false;
            }
            let sorted: BTreeMap<String, u64> = known.into_iter().collect();
            let _ = atomic_json(&self.model_limits_file, &sorted);
        }
        changed
    }

    pub fn needs_cap_refresh(&self, r: &str, cap: u64) -> bool {
        if cap == 0 || !r.contains('/') {
            return false;
        }
        let key = r.to_ascii_lowercase();
        let win = self
            .source_model_context(r)
            .or_else(|| self.known_model_limits().get(&key).copied());
        let Some(w) = win else {
            return false;
        };
        if w <= cap {
            return false;
        }
        let active = self.active_capped_models().get(&key).copied();
        !active.is_some_and(|a| a > 0 && a <= cap)
    }

    fn read_workers_raw(&self) -> Value {
        fs::read_to_string(&self.worker_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    }

    pub fn snapshot(&self) -> Result<Snapshot, ServiceError> {
        let mut files = BTreeMap::new();
        let mut digest = Sha256::new();
        let header = json!([
            self.src.to_string_lossy().as_ref(),
            self.dst.to_string_lossy().as_ref()
        ])
        .to_string();
        digest.update(header.as_bytes());
        let workers_raw = self.read_workers_raw();
        let known_limits = self.known_model_limits();
        let mut capped_models: BTreeMap<String, u64> = BTreeMap::new();
        let mut saw_config = false;

        let canon_root = canonical_path(&self.root)?;
        let canon_dst = canonical_path(&self.dst)?;

        #[allow(clippy::too_many_arguments)]
        fn walk(
            dir: &Path,
            prefix: &str,
            parents: &HashSet<PathBuf>,
            canon_root: &Path,
            canon_dst: &Path,
            workers_raw: &Value,
            known_limits: &HashMap<String, u64>,
            capped_models: &mut BTreeMap<String, u64>,
            saw_config: &mut bool,
            files: &mut BTreeMap<String, Vec<u8>>,
            digest: &mut Sha256,
        ) -> Result<(), ServiceError> {
            let real = canonical_path(dir)?;
            if parents.contains(&real)
                || [canon_root, canon_dst]
                    .iter()
                    .any(|p| inside_dir(p, &real) || (!prefix.is_empty() && inside_dir(&real, p)))
            {
                return Ok(());
            }
            let mut next_parents = parents.clone();
            next_parents.insert(real);

            let mut entries: Vec<_> = fs::read_dir(dir)
                .map_err(|e| ServiceError::msg(format!("Could not read config dir: {e}")))?
                .flatten()
                .collect();
            entries.sort_by(|a, b| {
                icu_locale_cmp(
                    &a.file_name().to_string_lossy(),
                    &b.file_name().to_string_lossy(),
                )
            });

            for e in entries {
                let fname = e.file_name().to_string_lossy().into_owned();
                if skip_re().is_match(&fname) {
                    continue;
                }
                let name = if prefix.is_empty() {
                    fname.clone()
                } else {
                    format!("{prefix}{}{fname}", std::path::MAIN_SEPARATOR)
                };
                let file = e.path();
                let Ok(ft) = e.file_type() else {
                    continue;
                };
                let is_symlink = ft.is_symlink();
                let meta = if is_symlink {
                    match fs::metadata(&file) {
                        Ok(m) => m,
                        Err(_) => continue,
                    }
                } else {
                    match e.metadata() {
                        Ok(m) => m,
                        Err(_) => continue,
                    }
                };
                if is_symlink {
                    if let Ok(target) = canonical_path(&file) {
                        let base = target
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if skip_re().is_match(&base)
                            || [canon_root, canon_dst]
                                .iter()
                                .any(|d| inside_dir(d, &target))
                        {
                            continue;
                        }
                    }
                }
                if meta.is_dir() {
                    walk(
                        &file,
                        &name,
                        &next_parents,
                        canon_root,
                        canon_dst,
                        workers_raw,
                        known_limits,
                        capped_models,
                        saw_config,
                        files,
                        digest,
                    )?;
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let mut bytes = fs::read(&file)
                    .map_err(|err| ServiceError::msg(format!("Could not read {name}: {err}")))?;
                if name == "opencode.json" || name == "opencode.jsonc" {
                    *saw_config = true;
                    let text = String::from_utf8_lossy(&bytes);
                    let cfg = decode_jsonc(&text).map_err(|_| {
                        ServiceError::msg(format!("Could not parse {name} for workers."))
                    })?;
                    let cfg = workers_core::json_compat::normalize_js_json_value(&cfg);
                    let caps = resolve_opencode_caps(&cfg, workers_raw, known_limits);
                    for (r, cap) in &caps {
                        capped_models.insert(r.to_ascii_lowercase(), *cap);
                    }
                    let transformed = worker_opencode_config(&cfg, &caps);
                    let changed_cfg = transformed.is_some();
                    let mut doc = workers_core::json_compat::normalize_js_json_value(
                        &transformed.unwrap_or(cfg),
                    );
                    let values = provider_secrets(&mut doc, &name);
                    let vals_json =
                        serde_json::to_string(&Value::Object(values.clone())).unwrap_or_default();
                    digest.update(vals_json.as_bytes());
                    if changed_cfg || !values.is_empty() {
                        let mut pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
                        pretty.push('\n');
                        bytes = pretty.into_bytes();
                    }
                }
                let meta_json = json!([name, bytes.len()]).to_string();
                digest.update(meta_json.as_bytes());
                digest.update(&bytes);
                files.insert(name, bytes);
            }
            Ok(())
        }

        if self.src.exists() {
            walk(
                &self.src,
                "",
                &HashSet::new(),
                &canon_root,
                &canon_dst,
                &workers_raw,
                &known_limits,
                &mut capped_models,
                &mut saw_config,
                &mut files,
                &mut digest,
            )?;
        }
        if !saw_config {
            let empty_cfg = json!({});
            let caps = resolve_opencode_caps(&empty_cfg, &workers_raw, &known_limits);
            if !caps.is_empty() {
                for (r, cap) in &caps {
                    capped_models.insert(r.to_ascii_lowercase(), *cap);
                }
                if let Some(doc) = worker_opencode_config(&empty_cfg, &caps) {
                    let doc = workers_core::json_compat::normalize_js_json_value(&doc);
                    let mut pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
                    pretty.push('\n');
                    let bytes = pretty.into_bytes();
                    let meta_json = json!(["opencode.json", bytes.len()]).to_string();
                    digest.update(meta_json.as_bytes());
                    digest.update(&bytes);
                    files.insert("opencode.json".into(), bytes);
                }
            }
        }
        Ok(Snapshot {
            files,
            hash: digest.finalize_hex(),
            capped_models,
        })
    }

    fn install(&self, snap: &Snapshot, previous: Option<&Manifest>) -> Result<(), ServiceError> {
        fs::create_dir_all(&self.dst)
            .map_err(|e| ServiceError::msg(format!("Could not create worker config dir: {e}")))?;
        let canon_dst = canonical_path(&self.dst)?;
        if let Some(prev) = previous {
            for name in &prev.files {
                if !snap.files.contains_key(name) && !skip_re().is_match(name) {
                    let target = self.dst.join(name);
                    if let Some(parent) = target.parent() {
                        if canonical_path(parent).is_ok_and(|cp| inside_dir(&canon_dst, &cp)) {
                            let _ = fs::remove_file(&target);
                        }
                    }
                }
            }
        }
        for (name, bytes) in &snap.files {
            let file = self.dst.join(name);
            let parent = file.parent().unwrap_or(&self.dst);
            if !inside_dir(&canon_dst, &canonical_path(parent)?) {
                return Err(ServiceError::msg(
                    "Unexpected link in the generated worker config.",
                ));
            }
            fs::create_dir_all(parent).map_err(|e| {
                ServiceError::msg(format!("Could not create worker config subdir: {e}"))
            })?;
            atomic_write_retry(&file, bytes).map_err(|e| {
                ServiceError::msg(format!("Could not write worker config {name}: {e}"))
            })?;
        }
        Ok(())
    }

    pub fn install_generation(
        &self,
        snap: &Snapshot,
        previous: Option<&Manifest>,
    ) -> Result<Manifest, ServiceError> {
        self.install(snap, previous)?;
        let gen = Manifest {
            hash: snap.hash.clone(),
            files: snap.files.keys().cloned().collect(),
            pid: None,
            birth: None,
            port: None,
            launch: None,
            requested: None,
            spawning: None,
            stopping: None,
            private_since: None,
            config_drain: None,
            capped_models: Some(snap.capped_models.clone()),
            extra: Map::new(),
        };
        self.write_manifest(&gen)?;
        Ok(gen)
    }

    pub fn environment(
        &self,
        svc: Option<&ServiceEndpoint>,
        cwd: &Path,
        load_keys: bool,
    ) -> HashMap<String, String> {
        let mut env_map: HashMap<String, String> = env::vars().collect();
        env_map.insert(
            "OPENCODE_CONFIG_DIR".into(),
            self.dst.to_string_lossy().into_owned(),
        );
        env_map.insert(
            "XDG_STATE_HOME".into(),
            self.xdg_state_home.to_string_lossy().into_owned(),
        );
        env_map.insert(
            "XDG_DATA_HOME".into(),
            self.xdg_data_home.to_string_lossy().into_owned(),
        );
        env_map.insert(
            "OPENCODE_DB".into(),
            self.opencode_db.to_string_lossy().into_owned(),
        );
        env_map.insert("PWD".into(), cwd.to_string_lossy().into_owned());

        for key in [
            "OPENCODE_PASSWORD",
            "OPENCODE_SERVER_PASSWORD",
            "OPENCODE_SESSION_ID",
            "OPENCODE_CONFIG",
            "OPENCODE_CONFIG_CONTENT",
        ] {
            env_map.remove(key);
        }
        if svc.is_some() || !load_keys {
            let re = strip_secret_env_re();
            env_map.retain(|k, _| !re.is_match(k));
        }
        if let Some(s) = svc {
            env_map.insert("OPENCODE_PASSWORD".into(), s.password.clone());
        }
        if load_keys {
            for name in ["opencode.json", "opencode.jsonc"] {
                let file = self.src.join(name);
                if let Ok(text) = fs::read_to_string(&file) {
                    if let Ok(mut cfg) = decode_jsonc(&text) {
                        let secrets = provider_secrets(&mut cfg, name);
                        for (k, v) in secrets {
                            if let Some(s) = v.as_str() {
                                env_map.insert(k, s.to_string());
                            }
                        }
                    }
                }
            }
        }
        env_map
    }

    pub fn target_args(svc: Option<&ServiceEndpoint>) -> Vec<String> {
        match svc {
            Some(s) => vec!["--server".into(), s.url.clone()],
            None => vec!["--standalone".into()],
        }
    }

    fn secure_root(&self) -> Result<(), ServiceError> {
        #[cfg(unix)]
        let result = crate::config::private_dir(&self.root, true);
        #[cfg(not(unix))]
        let result = fs::create_dir_all(&self.root);
        result.map_err(|e|ServiceError::msg(format!("Cannot secure worker service directory {}: {e}. Verify ownership and contents; Unix requires a private directory (chmod 700).", self.root.display())))
    }

    /// Lamport's bakery cross-process lock in `root/admission`.
    pub async fn locked<T, F, Fut>(&self, action: F) -> Result<T, ServiceError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, ServiceError>>,
    {
        let id = random_uuid();
        self.secure_root()?;
        fs::create_dir_all(&self.admission)
            .map_err(|e| ServiceError::msg(format!("Could not create admission dir: {e}")))?;
        let file = self.admission.join(&id);
        let mut ticket = AdmissionTicket {
            pid: std::process::id(),
            birth: self_birth_cached()?,
            ticket: 0,
        };

        let read_peers = || -> Result<Vec<(String, AdmissionTicket)>, ServiceError> {
            let mut out = Vec::new();
            let entries = fs::read_dir(&self.admission)
                .map_err(|e| ServiceError::msg(format!("Could not read admission dir: {e}")))?;
            for entry in entries {
                let entry = entry.map_err(|e| {
                    ServiceError::msg(format!("Could not read admission entry: {e}"))
                })?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == id || name.ends_with(".tmp") {
                    continue;
                }
                let p = entry.path();
                let text = match fs::read_to_string(&p) {
                    Ok(t) => t,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => {
                        return Err(ServiceError::msg(format!(
                            "Invalid worker profile file: {name}"
                        )));
                    }
                };
                let rec = serde_json::from_str::<AdmissionTicket>(&text).map_err(|_| {
                    ServiceError::msg(format!("Invalid worker profile file: {name}"))
                })?;
                match check_match(rec.pid, &rec.birth) {
                    ProcessMatch::Alive => out.push((name, rec)),
                    ProcessMatch::Dead => {
                        let _ = fs::remove_file(&p);
                    }
                    ProcessMatch::Unknown => {
                        return Err(ServiceError::msg(format!(
                            "Cannot verify worker process creation time for admission ticket {name} (PID {}).",
                            rec.pid
                        )));
                    }
                }
            }
            Ok(out)
        };

        atomic_json(&file, &ticket)?;
        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _guard = Guard(file.clone());

        let max_ticket = read_peers()?
            .iter()
            .map(|(_, r)| r.ticket)
            .max()
            .unwrap_or(0);
        ticket.ticket = max_ticket.saturating_add(1);
        atomic_json(&file, &ticket)?;

        let until = now_ms() + 120_000;
        loop {
            let blocked = read_peers()?.iter().any(|(name, r)| {
                r.ticket == 0
                    || r.ticket < ticket.ticket
                    || (r.ticket == ticket.ticket && name.as_str() < id.as_str())
            });
            if !blocked {
                break;
            }
            if now_ms() > until {
                return Err(ServiceError::msg(
                    "Worker profile is blocked by another coordinator.",
                ));
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }

        action().await
    }

    pub async fn healthy(&self, svc: &ServiceEndpoint, timeout: Duration) -> bool {
        service_api(svc, "/api/info", "GET", None, timeout)
            .await
            .ok()
            .and_then(|v| v.get("pid").and_then(Value::as_u64))
            .is_some_and(|p| p == u64::from(svc.pid))
    }

    pub fn publish(&self, svc: Option<&ServiceEndpoint>) {
        let value = json!({
            "version": 1,
            "env": {
                "OPENCODE_CONFIG_DIR": self.dst.to_string_lossy().as_ref(),
                "XDG_STATE_HOME": self.xdg_state_home.to_string_lossy().as_ref(),
                "XDG_DATA_HOME": self.xdg_data_home.to_string_lossy().as_ref(),
                "OPENCODE_DB": self.opencode_db.to_string_lossy().as_ref(),
            },
            "registration": self.registration.to_string_lossy().as_ref(),
            "sourceConfig": self.src.to_string_lossy().as_ref(),
            "workers": self.worker_file.to_string_lossy().as_ref(),
            "address": svc.map(|s| Value::String(s.url.clone())).unwrap_or(Value::Null),
        });
        let last = fs::read_to_string(&self.contract)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if last.as_ref() != Some(&value) {
            let _ = atomic_json(&self.contract, &value);
        }
    }

    pub async fn interrupt(svc: &ServiceEndpoint, id: &str) -> Result<Value, String> {
        service_api(
            svc,
            &format!("/api/session/{}/interrupt", percent_encode(id)),
            "POST",
            None,
            Duration::from_secs(8),
        )
        .await
    }

    pub async fn readers(
        &self,
        svc: Option<&ServiceEndpoint>,
    ) -> Result<Vec<String>, ServiceError> {
        retry_retirements(&self.leases);
        let mut clients = Vec::new();
        let mut held: HashSet<String> = HashSet::new();
        let mut stale: Vec<(PathBuf, Option<LeaseRecord>)> = Vec::new();

        let entries = match fs::read_dir(&self.leases) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(clients),
            Err(e) => {
                return Err(ServiceError::msg(format!(
                    "Cannot enumerate worker lease directory {}: {e}",
                    self.leases.display()
                )));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|e| {
                ServiceError::msg(format!(
                    "Cannot read entry in worker lease directory {}: {e}",
                    self.leases.display()
                ))
            })?;
            let f = entry.file_name().to_string_lossy().into_owned();
            if f.ends_with(".tmp") {
                continue;
            }
            let file = entry.path();
            let text = match fs::read_to_string(&file) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    clients.push(f);
                    continue;
                }
            };
            let rec: Option<LeaseRecord> = parse_node_json(&text).ok();
            if rec.is_none() && !text.trim().is_empty() {
                clients.push(f);
                continue;
            }
            let pid = f
                .split('-')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if text.trim().is_empty() && legacy_bridge(pid) {
                return Err(ServiceError::msg(format!(
                    "An older bridge (3.4.0, process {pid}) is still using the worker profile. Close or restart the Claude session that runs it, then retry."
                )));
            }
            // Fail closed: both Alive and Unknown protect the lease from abandonment or interrupt.
            let owner_active = rec
                .as_ref()
                .and_then(|r| r.pid.map(|p| (p, r.birth.as_str())))
                .is_some_and(|(p, b)| check_match(p, b) != ProcessMatch::Dead);
            let child_active = (svc.is_none() || f.ends_with("-private"))
                && rec
                    .as_ref()
                    .and_then(|r| r.child.as_ref())
                    .is_some_and(LeaseChild::may_run);
            if owner_active || child_active {
                clients.push(f);
                if let Some(ses) = rec.and_then(|r| r.session) {
                    held.insert(ses);
                }
                continue;
            }
            stale.push((file, rec));
        }

        for (file, rec) in stale {
            let has_session_or_title = rec
                .as_ref()
                .is_some_and(|r| r.session.is_some() || r.title.is_some());
            let already_held = rec
                .as_ref()
                .and_then(|r| r.session.as_deref())
                .is_some_and(|s| held.contains(s));
            // Acquisition has already ruled out an alive or unverifiable service
            // before passing None. There is then no server-side session to interrupt.
            // Live/unknown children were protected above, including service clients.
            if let Some(svc) = svc.filter(|_| has_session_or_title && !already_held) {
                let rec = rec.expect("checked");
                let active = service_api(
                    svc,
                    "/api/session/active",
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .map_err(ServiceError::msg)?;
                let active_map = active_sessions(&active)?;
                let mut session = rec.session.clone();
                if session.is_none() {
                    if let Some(ref title) = rec.title {
                        for id in &active_map {
                            if held.contains(id) {
                                continue;
                            }
                            if let Ok(info) = service_api(
                                svc,
                                &format!("/api/session/{}", percent_encode(id)),
                                "GET",
                                None,
                                Duration::from_secs(8),
                            )
                            .await
                            {
                                if info
                                    .get("data")
                                    .and_then(|d| d.get("title"))
                                    .and_then(Value::as_str)
                                    == Some(title.as_str())
                                {
                                    session = Some(id.clone());
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(ref ses) = session {
                    if active_map.contains(ses) {
                        Self::interrupt(svc, ses).await.map_err(ServiceError::msg)?;
                        let end = now_ms() + 5000;
                        loop {
                            let cur = service_api(
                                svc,
                                "/api/session/active",
                                "GET",
                                None,
                                Duration::from_secs(8),
                            )
                            .await
                            .map_err(ServiceError::msg)?;
                            let still = active_sessions(&cur)?.contains(ses);
                            if !still {
                                break;
                            }
                            if now_ms() > end {
                                return Err(ServiceError::msg(
                                    "Worker service is blocked by a previous session still stopping.",
                                ));
                            }
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                    } else if rec.child.as_ref().is_some_and(LeaseChild::may_run) {
                        if let Some(name) = file.file_name() {
                            clients.push(name.to_string_lossy().into_owned());
                        }
                        continue;
                    }
                } else if rec.child.as_ref().is_some_and(LeaseChild::may_run) {
                    if let Some(name) = file.file_name() {
                        clients.push(name.to_string_lossy().into_owned());
                    }
                    continue;
                }
            }
            remove_lease(&file)
                .map_err(|e| ServiceError::msg(format!("Cannot retire {}: {e}", file.display())))?;
        }

        Ok(clients)
    }

    pub async fn stop_idle(
        &self,
        svc: &ServiceEndpoint,
        gen: &mut Manifest,
    ) -> Result<bool, ServiceError> {
        let active = service_api(
            svc,
            "/api/session/active",
            "GET",
            None,
            Duration::from_secs(8),
        )
        .await
        .map_err(ServiceError::msg)?;
        if !active_sessions(&active)?.is_empty() {
            return Ok(false);
        }
        gen.stopping = Some(now_ms());
        self.write_manifest(gen)?;

        let mut cmd = Command::new(&self.exe);
        cmd.args(["service", "stop"])
            .current_dir(&self.root)
            .env_clear()
            .envs(self.environment(None, &self.root, false))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let status = tokio::time::timeout(Duration::from_secs(12), cmd.status())
            .await
            .map_err(|_| ServiceError::msg("Timed out stopping worker service."))?
            .map_err(|e| ServiceError::msg(format!("Could not stop worker service: {e}")))?;
        if !status.success() {
            return Err(ServiceError::msg("opencode service stop exited non-zero."));
        }

        let end = now_ms() + 3000;
        while check_match(svc.pid, &svc.birth) != ProcessMatch::Dead && now_ms() < end {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if check_match(svc.pid, &svc.birth) != ProcessMatch::Dead {
            return Ok(false);
        }
        self.forget(gen)?;
        Ok(true)
    }

    pub fn forget(&self, gen: &mut Manifest) -> Result<(), ServiceError> {
        gen.pid = None;
        gen.birth = None;
        gen.stopping = None;
        self.write_manifest(gen)
    }

    pub async fn refresh_after_release(&self, svc: &ServiceEndpoint) {
        let has_drain = self
            .read_manifest()
            .ok()
            .flatten()
            .and_then(|m| m.config_drain)
            .is_some();
        if !has_drain {
            return;
        }
        let _ = self
            .locked(|| async {
                let Some(mut gen) = self.read_manifest()? else {
                    return Ok(());
                };
                if gen.config_drain.is_none()
                    || gen.stopping.is_some()
                    || gen.pid != Some(svc.pid)
                    || gen.birth.as_deref() != Some(svc.birth.as_str())
                    || check_match(svc.pid, &svc.birth) != ProcessMatch::Alive
                    || !self.readers(Some(svc)).await?.is_empty()
                {
                    return Ok(());
                }
                let snap = self.snapshot()?;
                if gen.hash != snap.hash && self.stop_idle(svc, &mut gen).await? {
                    self.publish(None);
                    self.install_generation(&snap, Some(&gen))?;
                }
                Ok(())
            })
            .await;
    }

    pub fn defines_in_snapshot(snap: &Snapshot, kind: &str, name: &str) -> bool {
        if kind == "agent" {
            for folder in ["agent", "agents"] {
                let key = format!("{folder}{}{name}.md", std::path::MAIN_SEPARATOR);
                if snap.files.contains_key(&key) {
                    return true;
                }
            }
        }
        for file in ["opencode.json", "opencode.jsonc"] {
            let Some(bytes) = snap.files.get(file) else {
                continue;
            };
            let Ok(cfg) = decode_jsonc(&String::from_utf8_lossy(bytes)) else {
                continue;
            };
            if kind == "agent" {
                let found = ["agent", "agents"].iter().any(|k| {
                    cfg.get(*k)
                        .and_then(Value::as_object)
                        .is_some_and(|m| m.contains_key(name))
                });
                if found {
                    return true;
                }
            }
            if kind == "model" {
                if let Some((prov, model_id)) = name.split_once('/') {
                    if !prov.is_empty() {
                        let provider = cfg
                            .get("providers")
                            .and_then(|p| p.get(prov))
                            .or_else(|| cfg.get("provider").and_then(|p| p.get(prov)));
                        if provider
                            .and_then(|p| p.get("models"))
                            .and_then(Value::as_object)
                            .is_some_and(|m| m.contains_key(model_id))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    async fn config_blocker(
        &self,
        svc: &ServiceEndpoint,
        snap: &Snapshot,
        job: &ConfigJob<'_>,
    ) -> Result<String, String> {
        self.warm(svc, &job.cwd).await?;
        let resp = service_api(
            svc,
            &format!(
                "/api/agent?directory={}",
                percent_encode(&job.cwd.to_string_lossy())
            ),
            "GET",
            None,
            Duration::from_secs(8),
        )
        .await?;
        let agents = resp
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let agent_name = (job.pick_agent)(&agents);
        let current = agents
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(agent_name.as_str()));
        let missing = |kind: &str, name: &str| {
            format!(
                "Waiting for the updated config: {kind} \"{name}\" {}.",
                if Self::defines_in_snapshot(snap, kind, name) {
                    "is defined in the updated source but is missing from the current OpenCode service"
                } else {
                    "is missing from the current OpenCode service"
                }
            )
        };
        let Some(current) = current else {
            return Ok(missing("agent", &agent_name));
        };
        let model_from_agent = current.get("model").and_then(|m| {
            let p = m.get("providerID").and_then(Value::as_str)?;
            let id = m.get("id").and_then(Value::as_str)?;
            if !p.is_empty() && !id.is_empty() {
                Some(format!("{p}/{id}"))
            } else {
                None
            }
        });
        let r = job
            .model
            .clone()
            .filter(|s| !s.is_empty())
            .or(model_from_agent)
            .or_else(|| {
                let cm = self.config_model(&agent_name);
                (!cm.is_empty()).then_some(cm)
            })
            .unwrap_or_else(|| job.default_model.clone());
        if r.contains('/') {
            let listed = self.listed_models(Some(svc), &job.cwd, None).await?;
            let exists = listed.iter().any(|entry| {
                let p = entry
                    .get("providerID")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
                format!("{p}/{id}").eq_ignore_ascii_case(&r)
            });
            if !exists {
                return Ok(missing("model", &r));
            }
        }
        Ok(String::new())
    }

    pub async fn acquire(&self, opts: AcquireOptions<'_>) -> Result<ServiceLease, ServiceError> {
        let old = self.unmigrated();
        if !old.is_empty() {
            return Err(ServiceError::msg(old));
        }
        let drain_wait: u64 = env::var("WORKERS_CONFIG_DRAIN_WAIT_MS")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n as u64)
            .unwrap_or(120_000);
        let fallback_limit: u32 = 3;
        let deadline = now_ms() + 150_000;
        let chain_ms: u64 = env::var("WORKERS_OPENCODE_STANDALONE_CHAIN_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(600_000);

        let drain_message =
            "Waiting for OpenCode workers to finish so the worker service can load the updated config.";
        let previous_config_note =
            "using the previous OpenCode config; the update loads once running OpenCode jobs finish";

        let mut attempted = false;
        let mut waited: u32 = 0;
        let mut stops: u32 = 0;
        let mut queued = false;
        let mut drain_started: Option<u64> = None;
        let mut checked: Option<(u32, String, String, String)> = None;
        let mut waiting_message = String::new();
        let mut wait_deadline: Option<u64> = None;
        let mut private_wait_started: Option<u64> = None;
        let private_wait_limit: u64 = env::var("WORKERS_OPENCODE_PRIVATE_WAIT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(150_000);

        loop {
            if opts.cancelled.as_ref().is_some_and(|f| f()) {
                return Err(ServiceError::msg(
                    "Cancelled while waiting for the worker service.",
                ));
            }

            let step = self
                .locked(|| async {
                    if let Some(wd) = wait_deadline {
                        if now_ms() >= wd {
                            let msg = if waiting_message.is_empty() {
                                drain_message.to_string()
                            } else {
                                waiting_message.clone()
                            };
                            return Err(ServiceError::coded("WORKER_CONFIG_TIMEOUT", msg));
                        }
                    }

                    let user_opencode = home_path().join(".config").join("opencode");
                    let dest_canon = canonical_path(&self.dst)?;
                    let root_canon = canonical_path(&self.root)?;
                    for source in [&self.src, &user_opencode] {
                        let source_canon = canonical_path(source)?;
                        if inside_dir(&source_canon, &dest_canon)
                            || inside_dir(&dest_canon, &source_canon)
                            || inside_dir(&source_canon, &root_canon)
                        {
                            return Err(ServiceError::msg(
                                "The worker profile and personal config directories must be separate.",
                            ));
                        }
                    }

                    fs::create_dir_all(&self.leases).map_err(|e| {
                        ServiceError::msg(format!("Could not create leases dir: {e}"))
                    })?;

                    let mut gen = self.read_manifest()?;
                    let mut svc: Option<ServiceEndpoint> = None;
                    let mut note = String::new();
                    let mut previous_config = false;

                    if gen.as_ref().is_some_and(|g| g.spawning == Some(true)) {
                        return Err(ServiceError::msg(
                            "Worker launch was interrupted before ownership was recorded. Verify the worker service is stopped before resetting its generation.",
                        ));
                    }
                    if let Some(g) = gen.as_mut() {
                        if g.launch.is_some() {
                            if now_ms().saturating_sub(g.requested.unwrap_or(0)) < 30_000 {
                                return Ok(None);
                            }
                            g.launch = None;
                            self.write_manifest(g)?;
                            attempted = true;
                        }
                    }

                    let gen_status = gen
                        .as_ref()
                        .and_then(|g| g.pid.zip(g.birth.as_deref()))
                        .map(|(p, b)| check_match(p, b))
                        .unwrap_or(ProcessMatch::Dead);

                    match gen_status {
                        ProcessMatch::Unknown => {
                            let blocking_pid = gen.as_ref().and_then(|g| g.pid).unwrap_or(0);
                            return Err(ServiceError::msg(format!(
                                "Cannot verify worker process creation time for service manifest (PID {blocking_pid})."
                            )));
                        }
                        ProcessMatch::Alive => {
                            let g = gen.as_mut().expect("checked");
                            if let Some(stopping_at) = g.stopping {
                                if now_ms().saturating_sub(stopping_at) < 15_000 {
                                    return Ok(None);
                                }
                                g.stopping = None;
                                self.write_manifest(g)?;
                            }
                            let ep = self.endpoint(g);
                            let is_ok = match &ep {
                                Some(e) => {
                                    self.healthy(
                                        e,
                                        Duration::from_millis(if waited > 0 { 6000 } else { 1500 }),
                                    )
                                    .await
                                }
                                None => false,
                            };
                            if !is_ok {
                                waited += 1;
                                if now_ms() < deadline {
                                    return Ok(None);
                                }
                                return Err(ServiceError::msg(
                                    "Worker service is alive but not responding; jobs.db is reserved. Its supervisor ends a service that stays silent; retry in a few minutes.",
                                ));
                            }
                            svc = ep;
                        }
                        ProcessMatch::Dead => {
                            if let Some(g) = gen.as_mut() {
                                if g.birth.is_none() {
                                    if let (Some(r), Some(port)) = (self.registered(), g.port) {
                                        if r.url == format!("http://127.0.0.1:{port}")
                                            && legacy_worker(r.pid, port)
                                        {
                                            return Err(ServiceError::msg(format!(
                                                "A worker service that this bridge did not start is running unsupervised (process {}, port {}), most likely left by an older bridge (3.4.0). Close or restart every Claude session that still runs the old bridge, end that process, then retry.",
                                                r.pid, port
                                            )));
                                        }
                                    }
                                }
                                if g.pid.is_some() || g.stopping.is_some() {
                                    self.forget(g)?;
                                }
                            }
                        }
                    }

                    let clients = self.readers(svc.as_ref()).await?;
                    let snap = match self.snapshot() {
                        Ok(s) => Some(s),
                        Err(e) => {
                            if gen.is_none() {
                                return Err(e);
                            }
                            note = "Worker config could not be refreshed; using its last installed copy.".into();
                            None
                        }
                    };

                    let mut wait_for_drain = |message: &str,
                                              can_fallback: bool,
                                              drain_started: &mut Option<u64>|
                     -> Result<Option<ServiceLease>, ServiceError> {
                        if !opts.wait_for_config {
                            return Err(ServiceError::coded("WORKER_CONFIG_DRAINING", message));
                        }
                        drain_started.get_or_insert_with(now_ms);
                        wait_deadline = if can_fallback {
                            None
                        } else {
                            opts.config_job.as_ref().map(|cj| cj.deadline)
                        };
                        if waiting_message != message {
                            waiting_message = message.to_string();
                            if let Some(ref w) = opts.waiting {
                                w(message);
                            }
                        }
                        if let Some(wd) = wait_deadline {
                            if now_ms() >= wd {
                                return Err(ServiceError::coded("WORKER_CONFIG_TIMEOUT", message));
                            }
                        }
                        queued = true;
                        Ok(None)
                    };

                    if let Some(ref snap) = snap {
                        let hash_differs = gen.as_ref().is_none_or(|g| g.hash != snap.hash);
                        if hash_differs && !(svc.is_some() && opts.continuing) {
                            if svc.is_some() {
                                if let Some(g) = gen.as_mut() {
                                    if g.config_drain.is_none() {
                                        g.config_drain = Some(ConfigDrain { fallbacks: 0 });
                                        self.write_manifest(g)?;
                                    }
                                }
                            }
                            if let Some(ref ep) = svc.clone() {
                                if clients.is_empty() {
                                    if stops >= 2 {
                                        return Err(ServiceError::msg(
                                            "The idle worker service did not stop for a config refresh. Retry once it has stopped.",
                                        ));
                                    }
                                    let g = gen.as_mut().expect("manifest");
                                    match self.stop_idle(ep, g).await {
                                        Ok(true) => {
                                            svc = None;
                                        }
                                        Ok(false) => {
                                            if g.stopping.is_some() {
                                                stops += 1;
                                                return wait_for_drain(drain_message, false, &mut drain_started);
                                            }
                                        }
                                        Err(_) => {
                                            if g.stopping.is_none() {
                                                return Err(ServiceError::msg(
                                                    "Could not verify that the OpenCode worker service is idle for a config refresh.",
                                                ));
                                            }
                                            stops += 1;
                                            return wait_for_drain(drain_message, false, &mut drain_started);
                                        }
                                    }
                                }
                            }
                            if let Some(ref ep) = svc {
                                let Some(ref cj) = opts.config_job else {
                                    return wait_for_drain(drain_message, false, &mut drain_started);
                                };
                                if !opts.wait_for_config {
                                    return wait_for_drain(drain_message, false, &mut drain_started);
                                }
                                let ds = *drain_started.get_or_insert_with(now_ms);
                                let need_check = checked.as_ref().is_none_or(|(p, b, h, _)| {
                                    *p != ep.pid || b != &ep.birth || h != &snap.hash
                                });
                                if need_check {
                                    match self.config_blocker(ep, snap, cj).await {
                                        Ok(msg) => {
                                            checked = Some((
                                                ep.pid,
                                                ep.birth.clone(),
                                                snap.hash.clone(),
                                                msg,
                                            ));
                                        }
                                        Err(_) => {
                                            return wait_for_drain(
                                                "Waiting for the updated config; the current OpenCode catalog could not be verified.",
                                                false,
                                                &mut drain_started,
                                            );
                                        }
                                    }
                                }
                                if let Some((_, _, _, ref msg)) = checked {
                                    if !msg.is_empty() {
                                        return wait_for_drain(msg, false, &mut drain_started);
                                    }
                                }
                                let fallbacks = gen
                                    .as_ref()
                                    .and_then(|g| g.config_drain.as_ref())
                                    .map(|d| d.fallbacks)
                                    .unwrap_or(0);
                                if fallbacks >= fallback_limit {
                                    return wait_for_drain(
                                        "Waiting for OpenCode workers to finish; the previous config has reached its fallback limit.",
                                        false,
                                        &mut drain_started,
                                    );
                                }
                                if now_ms().saturating_sub(ds) < drain_wait {
                                    return wait_for_drain(drain_message, true, &mut drain_started);
                                }
                                previous_config = true;
                                note = previous_config_note.into();
                            } else if clients.iter().any(|f| f.ends_with("-private")) {
                                let private_clients: Vec<&str> = clients
                                    .iter()
                                    .filter(|f| f.ends_with("-private"))
                                    .map(String::as_str)
                                    .collect();
                                let started = *private_wait_started.get_or_insert_with(now_ms);
                                if now_ms().saturating_sub(started) >= private_wait_limit {
                                    return Err(ServiceError::msg(format!(
                                        "Timed out waiting for standalone worker leases ({}) to finish so that the worker service can start.",
                                        private_clients.join(", ")
                                    )));
                                }
                                return wait_for_drain(drain_message, false, &mut drain_started);
                            }
                        }
                    }

                    if svc.is_none() {
                        if let Some(ref snap) = snap {
                            if gen.as_ref().is_none_or(|g| g.hash != snap.hash) {
                                gen = Some(self.install_generation(snap, gen.as_ref())?);
                            }
                        }
                        let private_clients: Vec<&String> =
                            clients.iter().filter(|f| f.ends_with("-private")).collect();
                        let has_private = !private_clients.is_empty();
                        if has_private {
                            let ps = gen.as_ref().and_then(|g| g.private_since).unwrap_or(0);
                            if now_ms().saturating_sub(ps) >= chain_ms {
                                let started = *private_wait_started.get_or_insert_with(now_ms);
                                if now_ms().saturating_sub(started) >= private_wait_limit {
                                    let names: Vec<&str> =
                                        private_clients.iter().map(|s| s.as_str()).collect();
                                    return Err(ServiceError::msg(format!(
                                        "Timed out waiting for standalone worker leases ({}) to finish so that the worker service can start.",
                                        names.join(", ")
                                    )));
                                }
                                queued = true;
                                if let Some(ref w) = opts.waiting {
                                    w("Waiting for standalone workers to finish so that the worker service can start.");
                                }
                                return Ok(None);
                            }
                            note = "Worker service is unavailable while standalone workers run; using standalone for this job.".into();
                        } else if !attempted {
                            attempted = true;
                            let g = gen.as_mut().ok_or_else(|| {
                                ServiceError::msg(
                                    "Cannot establish ownership of the worker service profile.",
                                )
                            })?;
                            let port = TcpListener::bind("127.0.0.1:0")
                                .and_then(|l| l.local_addr())
                                .map(|a| a.port())
                                .map_err(|e| {
                                    ServiceError::msg(format!("Cannot allocate service port: {e}"))
                                })?;
                            let token = random_uuid();
                            g.port = Some(port);
                            g.launch = Some(token.clone());
                            g.requested = Some(now_ms());
                            self.write_manifest(g)?;

                            let mut launch_env: HashMap<String, String> = env::vars().collect();
                            launch_env.remove("OPENCODE_PASSWORD");
                            launch_env.remove("OPENCODE_SERVER_PASSWORD");
                            let self_exe = env::current_exe().map_err(|e| {
                                ServiceError::msg(format!("Cannot find bridge executable: {e}"))
                            })?;
                            match supervisor::launch_independent_supervisor(
                                &self_exe,
                                &token,
                                &self.root,
                                &launch_env,
                            )
                            .await
                            {
                                Ok(()) => return Ok(None),
                                Err(_) => {
                                    g.launch = None;
                                    self.write_manifest(g)?;
                                }
                            }
                        }
                        if note.is_empty() {
                            note =
                                "Worker service failed to start; using standalone for this job."
                                    .into();
                        }
                        if !has_private {
                            if let Some(g) = gen.as_mut() {
                                g.private_since = Some(now_ms());
                                self.write_manifest(g)?;
                            }
                        }
                    }

                    let g = gen.as_mut().ok_or_else(|| {
                        ServiceError::msg(
                            "Cannot establish ownership of the worker service profile.",
                        )
                    })?;
                    self.publish(svc.as_ref());
                    let suffix = if svc.is_some() { "service" } else { "private" };
                    let lease_file = self
                        .leases
                        .join(format!("{}-{}-{suffix}", std::process::id(), random_uuid()));
                    let rec = LeaseRecord {
                        pid: Some(std::process::id()),
                        birth: self_birth_cached()?,
                        session: None,
                        title: None,
                        child: None,
                    };
                    if previous_config {
                        if let Some(ref mut cd) = g.config_drain {
                            cd.fallbacks += 1;
                            self.write_manifest(g)?;
                        }
                    }
                    atomic_json(&lease_file, &rec)?;

                    Ok(Some(ServiceLease {
                        profile: self.clone(),
                        svc,
                        note,
                        previous_config,
                        file: lease_file,
                        inner: Arc::new(StdMutex::new(LeaseInner {
                            rec,
                            abandoned: false,
                            released: false,
                        })),
                    }))
                })
                .await?;

            if let Some(lease) = step {
                if queued {
                    if let Some(ref w) = opts.waiting {
                        w("");
                    }
                }
                return Ok(lease);
            }

            let wait_ms = if queued {
                let until_fallback = match (opts.config_job.as_ref(), drain_started) {
                    (Some(_), Some(ds)) => {
                        let rem = (ds + drain_wait).saturating_sub(now_ms());
                        if rem > 0 {
                            rem
                        } else {
                            u64::MAX
                        }
                    }
                    _ => u64::MAX,
                };
                let until_timeout = match wait_deadline {
                    Some(wd) => wd.saturating_sub(now_ms()).max(1),
                    None => u64::MAX,
                };
                1000u64.min(until_fallback).min(until_timeout)
            } else {
                200
            };
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    }

    pub async fn warm(&self, svc: &ServiceEndpoint, cwd: &Path) -> Result<(), String> {
        let until = now_ms() + 5000;
        let path = format!(
            "/api/plugin?directory={}",
            percent_encode(&cwd.to_string_lossy())
        );
        while now_ms() < until {
            let res = service_api(svc, &path, "GET", None, Duration::from_secs(8)).await?;
            let len = res
                .get("data")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            if len > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    pub async fn integrations(
        &self,
        svc: Option<&ServiceEndpoint>,
        cwd: &Path,
        lease: Option<&ServiceLease>,
    ) -> Result<Vec<Value>, String> {
        if let Some(ep) = svc {
            self.warm(ep, cwd).await?;
            let res = service_api(
                ep,
                &format!(
                    "/api/integration?directory={}",
                    percent_encode(&cwd.to_string_lossy())
                ),
                "GET",
                None,
                Duration::from_secs(8),
            )
            .await?;
            return Ok(res
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default());
        }
        let mut cmd = Command::new(&self.exe);
        cmd.args(["auth", "list", "--format", "json", "--standalone"])
            .current_dir(cwd)
            .env_clear()
            .envs(self.environment(None, cwd, true))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = run_bounded_standalone_output(
            &mut cmd,
            Duration::from_secs(15),
            lease,
            "Timed out listing OpenCode integrations.",
            "Could not list OpenCode integrations",
        )
        .await?;
        let val: Value = serde_json::from_slice(&out.stdout)
            .map_err(|_| "Invalid JSON from opencode auth list.".to_string())?;
        let arr = val
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr)
    }

    pub fn provider_configs(&self, cwd: &Path) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for dir in [&self.dst, cwd, &cwd.join(".opencode")] {
            for name in ["opencode.json", "opencode.jsonc"] {
                let Ok(text) = fs::read_to_string(dir.join(name)) else {
                    continue;
                };
                let Ok(cfg) = decode_jsonc(&text) else {
                    continue;
                };
                let mut merged = Map::new();
                for k in ["providers", "provider"] {
                    if let Some(m) = cfg.get(k).and_then(Value::as_object) {
                        for (id, entry) in m {
                            merged.insert(id.clone(), entry.clone());
                        }
                    }
                }
                for (id, entry) in merged {
                    out.push((id, entry));
                }
            }
        }
        out
    }

    pub fn provider_base_urls(&self, cwd: &Path) -> HashMap<String, String> {
        let mut bases = HashMap::new();
        for (id, entry) in self.provider_configs(cwd) {
            let base = entry
                .get("settings")
                .and_then(|s| s.get("baseURL"))
                .and_then(Value::as_str)
                .or_else(|| {
                    entry
                        .get("options")
                        .and_then(|o| o.get("baseURL"))
                        .and_then(Value::as_str)
                })
                .or_else(|| entry.get("baseURL").and_then(Value::as_str))
                .or_else(|| entry.get("api").and_then(Value::as_str));
            if let Some(b) = base.filter(|s| !s.is_empty()) {
                bases.insert(id, b.to_string());
            }
        }
        bases
    }

    pub async fn listed_models(
        &self,
        svc: Option<&ServiceEndpoint>,
        cwd: &Path,
        lease: Option<&ServiceLease>,
    ) -> Result<Vec<Value>, String> {
        if let Some(ep) = svc {
            let res = service_api(
                ep,
                &format!(
                    "/api/model?directory={}",
                    percent_encode(&cwd.to_string_lossy())
                ),
                "GET",
                None,
                Duration::from_secs(8),
            )
            .await?;
            return Ok(res
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default());
        }
        let mut cmd = Command::new(&self.exe);
        cmd.args(["models", "--standalone"])
            .current_dir(cwd)
            .env_clear()
            .envs(self.environment(None, cwd, true))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = run_bounded_standalone_output(
            &mut cmd,
            Duration::from_secs(20),
            lease,
            "Timed out listing OpenCode models.",
            "Could not list OpenCode models",
        )
        .await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut models = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((prov, id)) = trimmed.split_once('/') {
                if !prov.is_empty()
                    && !id.is_empty()
                    && !prov.chars().any(char::is_whitespace)
                    && !id.chars().any(char::is_whitespace)
                {
                    models.push(json!({ "providerID": prov, "id": id }));
                }
            }
        }
        Ok(models)
    }

    pub async fn available_providers(
        &self,
        svc: Option<&ServiceEndpoint>,
        cwd: &Path,
        models: Option<&[Value]>,
        lease: Option<&ServiceLease>,
    ) -> Result<HashMap<String, bool>, String> {
        let owned;
        let list = match models {
            Some(m) => m,
            None => {
                owned = self.listed_models(svc, cwd, lease).await?;
                &owned
            }
        };
        let listed: HashSet<&str> = list
            .iter()
            .filter_map(|m| m.get("providerID").and_then(Value::as_str))
            .collect();
        let env_map: HashMap<String, String> = env::vars().collect();
        let mut found = HashMap::new();
        for (id, entry) in self.provider_configs(cwd) {
            if let Some(state) = config_sign_in(&entry, &env_map) {
                if listed.contains(id.as_str()) {
                    found.insert(id, state);
                }
            }
        }
        Ok(found)
    }

    pub fn config_model(&self, agent: &str) -> String {
        let mut model: Option<Value> = None;
        let mut agent_model: Option<Value> = None;
        for name in ["opencode.json", "opencode.jsonc"] {
            let file = self.dst.join(name);
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let Ok(cfg) = decode_jsonc(&text) else {
                continue;
            };
            if let Some(m) = cfg.get("model") {
                if !m.is_null() {
                    model = Some(m.clone());
                }
            }
            let am = configured_agent_model(&cfg, agent);
            if let Some(m) = am {
                if !m.is_null() {
                    agent_model = Some(m.clone());
                }
            }
        }
        let chosen = agent_model.or(model);
        let raw = match chosen {
            Some(Value::String(s)) => s,
            Some(Value::Object(m)) => {
                let p = m.get("providerID").and_then(Value::as_str).unwrap_or("");
                let id = m
                    .get("id")
                    .or_else(|| m.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !p.is_empty() && !id.is_empty() {
                    format!("{p}/{id}")
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        raw.split('#').next().unwrap_or("").to_string()
    }

    pub async fn prune_archived(&self, days: i64) -> Result<usize, ServiceError> {
        if days < 1 {
            return Err(ServiceError::msg("Specify a positive number of days."));
        }
        let age = (days as u64)
            .checked_mul(86_400_000)
            .ok_or_else(|| ServiceError::msg("Prune interval too large"))?;
        let lease = self.acquire(AcquireOptions::default()).await?;
        let res = self
            .locked(|| async {
                let Some(ref svc) = lease.svc else {
                    return Err(ServiceError::msg("Prune needs an idle worker service."));
                };
                if self.readers(Some(svc)).await?.len() != 1 {
                    return Err(ServiceError::msg("Prune needs an idle worker service."));
                }
                let active = service_api(
                    svc,
                    "/api/session/active",
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .map_err(ServiceError::msg)?;
                if !active_sessions(&active)?.is_empty() {
                    return Err(ServiceError::msg("Prune needs an idle worker service."));
                }
                let rows = service_api(
                    svc,
                    "/api/session?archived=true&order=asc&limit=100",
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .map_err(ServiceError::msg)?;
                let list = rows
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let cutoff = now_ms().saturating_sub(age);
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                let mut n = 0usize;
                for s in list {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    let archived = s
                        .get("time")
                        .and_then(|t| t.get("archived"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let updated = s
                        .get("time")
                        .and_then(|t| t.get("updated"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if archived == 0 || updated == 0 || !(updated < cutoff && archived < cutoff) {
                        continue;
                    }
                    let Some(id) = s.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let enc = percent_encode(id);
                    let children = service_api(
                        svc,
                        &format!("/api/session?parentID={enc}&limit=1"),
                        "GET",
                        None,
                        Duration::from_secs(8),
                    )
                    .await
                    .map_err(ServiceError::msg)?;
                    if children
                        .get("data")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        continue;
                    }
                    service_api(
                        svc,
                        &format!("/api/session/{enc}"),
                        "DELETE",
                        None,
                        Duration::from_secs(8),
                    )
                    .await
                    .map_err(ServiceError::msg)?;
                    n += 1;
                }
                Ok(n)
            })
            .await;
        lease.release();
        res
    }
}

pub type PickAgentFn<'a> = Box<dyn Fn(&[Value]) -> String + Send + Sync + 'a>;
pub type WaitingFn<'a> = Box<dyn Fn(&str) + Send + Sync + 'a>;

pub struct ConfigJob<'a> {
    pub cwd: PathBuf,
    pub pick_agent: PickAgentFn<'a>,
    pub model: Option<String>,
    pub default_model: String,
    pub deadline: u64,
}

pub struct AcquireOptions<'a> {
    pub cancelled: Option<Box<dyn Fn() -> bool + Send + Sync + 'a>>,
    pub waiting: Option<WaitingFn<'a>>,
    pub wait_for_config: bool,
    pub continuing: bool,
    pub config_job: Option<ConfigJob<'a>>,
}

impl Default for AcquireOptions<'_> {
    fn default() -> Self {
        Self {
            cancelled: None,
            waiting: None,
            wait_for_config: true,
            continuing: false,
            config_job: None,
        }
    }
}

struct LeaseInner {
    rec: LeaseRecord,
    abandoned: bool,
    released: bool,
}

// A failed removal must not strand a live bridge PID on disk forever. Fall
// back to a durable abandoned record and retry transient failures at admission.
static RETIREMENTS: StdMutex<BTreeMap<PathBuf, LeaseRecord>> = StdMutex::new(BTreeMap::new());

fn remove_lease(file: &Path) -> std::io::Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn retire_lease(file: &Path, rec: &LeaseRecord) {
    let mut abandoned = rec.clone();
    abandoned.pid = None;
    if let Err(e) = atomic_json(file, &abandoned) {
        eprintln!(
            "Cannot abandon worker lease, will retry on admission: {}",
            e.message
        );
        RETIREMENTS
            .lock()
            .unwrap()
            .insert(file.to_owned(), abandoned);
    }
}

fn retry_retirements(dir: &Path) {
    RETIREMENTS.lock().unwrap().retain(|path, rec| {
        if path.parent() != Some(dir) {
            return true;
        }
        !matches!(path.try_exists(), Ok(false)) && atomic_json(path, rec).is_err()
    });
}

pub struct ServiceLease {
    profile: Profile,
    pub svc: Option<ServiceEndpoint>,
    pub note: String,
    pub previous_config: bool,
    file: PathBuf,
    inner: Arc<StdMutex<LeaseInner>>,
}

impl ServiceLease {
    pub fn track(&self, session: &str) -> Result<(), ServiceError> {
        if self.svc.is_none() || session.is_empty() {
            return Ok(());
        }
        let mut g = self.inner.lock().unwrap();
        if g.rec.session.as_deref() != Some(session) {
            g.rec.session = Some(session.to_string());
            atomic_json(&self.file, &g.rec)?;
        }
        Ok(())
    }

    pub fn starting(&self, title: &str, session: Option<&str>) -> Result<(), ServiceError> {
        if self.svc.is_none() {
            return Ok(());
        }
        let mut g = self.inner.lock().unwrap();
        g.rec.title = Some(title.to_string());
        g.rec.session = session.filter(|s| !s.is_empty()).map(str::to_string);
        atomic_json(&self.file, &g.rec)
    }

    pub fn bind_client(&self, pid: u32) -> Result<(), ServiceError> {
        let mut g = self.inner.lock().unwrap();
        if g.released || g.abandoned {
            return Err(ServiceError::msg("Inactive worker client lease."));
        }
        let birth = process_birth(pid);
        // Replace any previous reconnect identity even on a lookup error.
        g.rec.child = Some(LeaseChild {
            pid,
            birth: birth
                .as_ref()
                .ok()
                .and_then(|s| s.clone())
                .unwrap_or_default(),
        });
        atomic_json(&self.file, &g.rec)?;
        birth.map(|_| ()).map_err(|e| {
            ServiceError::msg(format!(
                "Cannot verify worker client process creation time: {e}"
            ))
        })
    }

    /// Creates a sibling private lease file for a concurrently-running standalone child process
    /// (such as concurrent catalog helpers) so each child carries its own PID/birth on disk and
    /// can independently be abandoned if termination cannot be confirmed.
    pub fn fork_private_child(&self) -> Result<ServiceLease, ServiceError> {
        if self.svc.is_some() {
            return Err(ServiceError::msg(
                "Cannot fork a private child lease from a shared-service lease.",
            ));
        }
        let base = {
            let g = self.inner.lock().unwrap();
            if g.released || g.abandoned {
                return Err(ServiceError::msg(
                    "Cannot fork a child lease from an inactive lease.",
                ));
            }
            LeaseRecord {
                pid: g.rec.pid,
                birth: g.rec.birth.clone(),
                session: None,
                title: None,
                child: None,
            }
        };
        let lease_file =
            self.profile
                .leases
                .join(format!("{}-{}-private", std::process::id(), random_uuid()));
        atomic_json(&lease_file, &base)?;
        Ok(ServiceLease {
            profile: self.profile.clone(),
            svc: None,
            note: self.note.clone(),
            previous_config: self.previous_config,
            file: lease_file,
            inner: Arc::new(StdMutex::new(LeaseInner {
                rec: base,
                abandoned: false,
                released: false,
            })),
        })
    }

    pub fn abandon(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.released || g.abandoned {
            return;
        }
        g.abandoned = true;
        retire_lease(&self.file, &g.rec);
    }

    fn retire(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.released || g.abandoned {
            return false;
        }
        g.released = true;
        // Also covers cancellation of a helper future before wait() resolves.
        if self.svc.is_none() && g.rec.child.as_ref().is_some_and(LeaseChild::may_run) {
            retire_lease(&self.file, &g.rec);
            return false;
        }
        if let Err(e) = remove_lease(&self.file) {
            eprintln!("Cannot remove {}: {e}", self.file.display());
            retire_lease(&self.file, &g.rec);
            return false;
        }
        true
    }

    pub fn release(&self) {
        if !self.retire() {
            return;
        }
        let should_refresh = self.svc.clone();
        if let Some(svc) = should_refresh {
            let profile = self.profile.clone();
            tokio::spawn(async move {
                profile.refresh_after_release(&svc).await;
            });
        }
    }
}

impl Drop for ServiceLease {
    fn drop(&mut self) {
        self.retire();
    }
}

/// Ports `job-service.mjs:configSignIn`.
pub fn config_sign_in(entry: &Value, env_map: &HashMap<String, String>) -> Option<bool> {
    let mut keys = Vec::new();
    fn visit(v: &Value, keys: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map {
                    if let Value::String(s) = val {
                        if is_secret_key_name(k) {
                            keys.push(s.clone());
                            continue;
                        }
                    }
                    visit(val, keys);
                }
            }
            Value::Array(arr) => {
                for val in arr {
                    visit(val, keys);
                }
            }
            _ => {}
        }
    }
    visit(entry, &mut keys);
    if !keys.is_empty() {
        let all_ok = keys.iter().all(|v| {
            if let Some(var) = v.strip_prefix("{env:").and_then(|s| s.strip_suffix('}')) {
                if !var.contains('}') {
                    return var.starts_with("WORKERS_PROVIDER_")
                        || env_map.get(var).is_some_and(|val| !val.is_empty());
                }
            }
            !v.is_empty()
        });
        return Some(all_ok);
    }
    let has_base = entry
        .get("options")
        .and_then(|o| o.get("baseURL"))
        .or_else(|| entry.get("api"))
        .is_some_and(Value::is_string);
    if has_base {
        Some(true)
    } else {
        None
    }
}

/// Ports `job-service.mjs:signInStatus`.
pub fn sign_in_status(
    rows: &[Value],
    provider: &str,
    available: Option<&HashMap<String, bool>>,
) -> &'static str {
    let row = rows
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(provider));
    let conns = row
        .and_then(|r| r.get("connections"))
        .and_then(Value::as_array);
    if conns.is_some_and(|arr| {
        arr.iter()
            .any(|c| c.get("type").and_then(Value::as_str) == Some("env"))
    }) {
        return "Signed in via environment";
    }
    let selected = conns.and_then(|arr| {
        arr.iter()
            .find(|c| c.get("type").and_then(Value::as_str) == Some("credential"))
    });
    if let Some(sel) = selected {
        if sel
            .get("status")
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            == Some("needs_auth")
        {
            return "Sign in again";
        }
        return "Signed in";
    }
    if let Some(avail) = available.and_then(|m| m.get(provider)) {
        return if *avail {
            "No sign-in required"
        } else {
            "Missing"
        };
    }
    let has_methods = row
        .and_then(|r| r.get("methods"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_conns = conns.is_some_and(|a| !a.is_empty());
    if has_methods || has_conns || matches!(provider, "openai" | "deepseek" | "anthropic") {
        return "Missing";
    }
    "No sign-in required"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener as TokioTcpListener;

    fn test_profile(base: &Path) -> Profile {
        let home = base.join("worker");
        let root = home.join("job-service");
        let src = base.join("src");
        let dst = root.join("config");
        let xdg_state_home = root.join("state");
        let xdg_data_home = root.join("data");
        let opencode_db = root.join("jobs.db");
        Profile {
            registration: xdg_state_home.join("opencode").join("service.json"),
            contract: home.join("job-service.json"),
            manifest: root.join("generation.json"),
            model_limits_file: root.join("model-limits.json"),
            leases: root.join("clients"),
            admission: root.join("admission"),
            worker_file: home.join("workers.json"),
            home,
            home_overridden: true,
            root,
            src,
            dst,
            xdg_state_home,
            xdg_data_home,
            opencode_db,
            exe: "opencode".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_group_writable_service_gets_private_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut profile = test_profile(dir.path());
        let old = profile.root.clone();
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("jobs.db"), "original").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(profile.secure_root().is_err());
        fs::set_permissions(&old, fs::Permissions::from_mode(0o775)).unwrap();
        profile.root = service_root(&profile.home);
        assert_ne!(profile.root, old);
        profile.secure_root().unwrap();
        assert_eq!(
            fs::metadata(&profile.root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::read(old.join("jobs.db")).unwrap(), b"original");
        assert_eq!(service_root(&profile.home), profile.root);
    }

    #[tokio::test]
    async fn lamport_bakery_serializes_contenders_and_drops_stale_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let profile = test_profile(dir.path());
        fs::create_dir_all(&profile.admission).unwrap();

        // Plant a stale ticket with a bogus birth stamp for our own PID.
        atomic_json(
            &profile
                .admission
                .join("00000000-0000-0000-0000-000000000001"),
            &AdmissionTicket {
                pid: std::process::id(),
                birth: "dead-incarnation".into(),
                ticket: 1,
            },
        )
        .unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = profile.clone();
            let act = active.clone();
            let mx = max_seen.clone();
            handles.push(tokio::spawn(async move {
                p.locked(|| async {
                    let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                    mx.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    act.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
        assert!(
            !profile
                .admission
                .join("00000000-0000-0000-0000-000000000001")
                .exists(),
            "stale ticket must be removed"
        );
    }

    #[test]
    fn config_sign_in_and_status_match_coordination_spec() {
        let empty = HashMap::new();
        assert_eq!(config_sign_in(&json!({"models":{"x":{}}}), &empty), None);
        assert_eq!(
            config_sign_in(&json!({"options":{"timeout":1}}), &empty),
            None
        );
        assert_eq!(
            config_sign_in(
                &json!({"options":{"baseURL":"http://127.0.0.1:9/v1"}}),
                &empty
            ),
            Some(true)
        );
        assert_eq!(
            config_sign_in(
                &json!({"options":{"apiKey":"{env:WORKERS_PROVIDER_abc}"}}),
                &empty
            ),
            Some(true)
        );
        assert_eq!(
            config_sign_in(
                &json!({"options":{"baseURL":"https://x.invalid","apiKey":"{env:UNSET_SCRATCH_KEY}"}}),
                &empty
            ),
            Some(false)
        );
        let mut with_key = HashMap::new();
        with_key.insert("SET_KEY".into(), "v".into());
        assert_eq!(
            config_sign_in(
                &json!({"options":{"headers":{"Authorization":"{env:SET_KEY}"}}}),
                &with_key
            ),
            Some(true)
        );

        assert_eq!(
            sign_in_status(
                &[json!({"id":"deepseek","connections":[{"type":"env"}]})],
                "deepseek",
                None
            ),
            "Signed in via environment"
        );
        let mut avail = HashMap::new();
        avail.insert("deepseek".into(), true);
        assert_eq!(
            sign_in_status(
                &[json!({"id":"deepseek","connections":[]})],
                "deepseek",
                Some(&avail)
            ),
            "No sign-in required"
        );
        avail.insert("lan".into(), false);
        assert_eq!(sign_in_status(&[], "lan", Some(&avail)), "Missing");
        assert_eq!(
            sign_in_status(
                &[json!({"id":"fake","methods":[{"type":"key"}],"connections":[]})],
                "fake",
                Some(&avail)
            ),
            "Missing"
        );
    }

    #[tokio::test]
    async fn socket_pinned_api_never_sends_basic_auth_to_unrelated_listener() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let req_clone = requests.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 256];
                if sock.read(&mut buf).await.unwrap_or(0) > 0 {
                    req_clone.fetch_add(1, Ordering::SeqCst);
                }
                let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\n\r\n").await;
            }
        });

        let fake_ep = ServiceEndpoint {
            pid: std::process::id().wrapping_add(999_999),
            url: format!("http://127.0.0.1:{port}"),
            password: "secret".into(),
            birth: "wrong".into(),
        };
        let err = service_api(&fake_ep, "/api/info", "GET", None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(err.contains("verified"), "got: {err}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    #[tokio::test]
    async fn env_handover_serves_once_for_exact_token() {
        let mut map = HashMap::new();
        map.insert("SECRET_API_KEY".into(), "s3cret".into());
        let offer = supervisor::offer_environment(map, Duration::from_secs(5))
            .await
            .unwrap();

        // Wrong token gets rejected.
        {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", offer.port))
                .await
                .unwrap();
            s.write_all(format!("{}\n", "0".repeat(64)).as_bytes())
                .await
                .unwrap();
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp).await;
            assert!(resp.is_empty());
        }

        // Right token gets the env map once.
        {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", offer.port))
                .await
                .unwrap();
            s.write_all(format!("{}\n", offer.token).as_bytes())
                .await
                .unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.unwrap();
            let parsed: HashMap<String, String> = serde_json::from_slice(&resp).unwrap();
            assert_eq!(
                parsed.get("SECRET_API_KEY").map(String::as_str),
                Some("s3cret")
            );
        }
        assert!(offer.taken.await.unwrap());
    }

    #[test]
    fn mixed_agent_containers_resolve_per_agent() {
        let cfg = json!({"agents":{"other":{}},"agent":{"build":{"model":"vendor/m"}}});
        let workers =
            json!({"maxContext":80000,"workers":{"oc":{"runs":"opencode","agent":"build"}}});
        assert_eq!(
            resolve_opencode_caps(
                &cfg,
                &workers,
                &HashMap::from([("vendor/m".into(), 100000)])
            ),
            vec![("vendor/m".into(), 80000)]
        );
    }

    #[test]
    fn snapshot_strips_magic_extracts_secrets_and_defines_in_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let profile = test_profile(dir.path());
        fs::create_dir_all(profile.src.join("agents")).unwrap();
        fs::write(profile.src.join("agents").join("my-agent.md"), "agent body").unwrap();
        fs::write(
            profile.src.join("opencode.json"),
            r#"{
              "plugins": ["@cortexkit/opencode-magic-context", "keep"],
              "provider": {
                "custom": {
                  "options": { "apiKey": "sk-literal" },
                  "models": { "fast": {} }
                }
              }
            }"#,
        )
        .unwrap();

        let snap = profile.snapshot().unwrap();
        assert!(Profile::defines_in_snapshot(&snap, "agent", "my-agent"));
        assert!(!Profile::defines_in_snapshot(&snap, "agent", "missing"));
        assert!(Profile::defines_in_snapshot(&snap, "model", "custom/fast"));
        assert!(!Profile::defines_in_snapshot(
            &snap,
            "model",
            "custom/other"
        ));

        let written = String::from_utf8(snap.files["opencode.json"].clone()).unwrap();
        assert!(
            !written.contains("sk-literal"),
            "literal key must not appear in snapshot"
        );
        assert!(
            !written.contains("magic-context"),
            "magic-context must be stripped"
        );
        assert!(written.contains("{env:WORKERS_PROVIDER_"));
    }

    #[tokio::test]
    async fn unreadable_or_corrupt_admission_ticket_propagates_error() {
        let dir = tempfile::tempdir().unwrap();
        let profile = test_profile(dir.path());
        fs::create_dir_all(&profile.admission).unwrap();
        let bad = profile.admission.join("corrupt-peer");
        fs::write(&bad, "{not valid json").unwrap();

        let err = profile
            .locked(|| async { Ok::<(), ServiceError>(()) })
            .await
            .unwrap_err();
        assert!(
            err.message.contains("Invalid worker profile file"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            bad.exists(),
            "corrupt admission ticket must not be discarded"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn unknown_identity_fails_closed_in_admission_readers_and_acquire() {
        if process_birth(4).is_ok() {
            return; // an elevated account, as on CI runners, can read the System process
        }
        let dir = tempfile::tempdir().unwrap();
        let profile = test_profile(dir.path());
        fs::create_dir_all(&profile.admission).unwrap();
        fs::create_dir_all(&profile.leases).unwrap();

        // 1. Admission ticket owned by unverifiable PID 4 must fail closed and NOT be deleted.
        let peer_ticket = profile.admission.join("peer-sys");
        fs::write(
            &peer_ticket,
            r#"{"pid":4,"birth":"639000000000000000","ticket":1}"#,
        )
        .unwrap();
        let err = profile
            .locked(|| async { Ok::<(), ServiceError>(()) })
            .await
            .unwrap_err();
        assert!(
            err.message.contains("Cannot verify"),
            "expected verification error, got: {}",
            err.message
        );
        assert!(
            peer_ticket.exists(),
            "unverifiable peer admission ticket must not be discarded"
        );
        fs::remove_file(&peer_ticket).unwrap();

        // 2. Lease owned by unverifiable PID 4 must be kept in `clients` (never marked stale).
        let lease_file = profile.leases.join("4-abc-service");
        fs::write(
            &lease_file,
            r#"{"pid":4,"birth":"639000000000000000","session":"ses_1"}"#,
        )
        .unwrap();
        let clients = profile.readers(None).await.unwrap();
        assert!(
            clients.iter().any(|c| c == "4-abc-service"),
            "unverifiable lease must be kept as active client: {clients:?}"
        );
        assert!(
            lease_file.exists(),
            "unverifiable lease file must not be removed"
        );
        fs::remove_file(&lease_file).unwrap();

        // 3. Manifest referencing unverifiable PID 4 must fail closed and NOT forget generation.
        let gen = Manifest {
            hash: "abc".into(),
            pid: Some(4),
            birth: Some("639000000000000000".into()),
            port: Some(41234),
            ..Default::default()
        };
        profile.write_manifest(&gen).unwrap();
        let err = profile
            .acquire(AcquireOptions::default())
            .await
            .err()
            .expect("acquire must fail closed on unknown service pid");
        assert!(
            err.message.contains("Cannot verify"),
            "expected verification error, got: {}",
            err.message
        );
        let after = profile.read_manifest().unwrap().unwrap();
        assert_eq!(
            after.pid,
            Some(4),
            "manifest must not be forgotten when service identity is unknown"
        );
    }

    #[test]
    fn lease_update_failures_are_propagated() {
        let dir = tempfile::tempdir().unwrap();
        let profile = test_profile(dir.path());
        // Target an existing directory so atomic_json cannot replace it with a file.
        let blocked_path = dir.path().join("blocked-lease-dir");
        fs::create_dir_all(&blocked_path).unwrap();
        let lease = ServiceLease {
            profile,
            svc: Some(ServiceEndpoint {
                pid: std::process::id(),
                url: "http://127.0.0.1:1".into(),
                password: "p".into(),
                birth: "1".into(),
            }),
            note: String::new(),
            previous_config: false,
            file: blocked_path,
            inner: Arc::new(StdMutex::new(LeaseInner {
                rec: LeaseRecord {
                    pid: Some(std::process::id()),
                    birth: "1".into(),
                    title: None,
                    session: None,
                    child: None,
                },
                abandoned: false,
                released: false,
            })),
        };
        assert!(lease.starting("claude-delegate j1", None).is_err());
        assert!(lease.track("ses_1").is_err());
        assert!(lease.bind_client(std::process::id()).is_err());
    }

    #[tokio::test]
    async fn personal_direct_http_pins_socket_and_never_sends_auth_to_unrelated_listener() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let req_clone = requests.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 256];
                if sock.read(&mut buf).await.unwrap_or(0) > 0 {
                    req_clone.fetch_add(1, Ordering::SeqCst);
                }
                let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\n\r\n").await;
            }
        });

        let fake_ep = ServiceEndpoint {
            pid: std::process::id().wrapping_add(999_999),
            url: format!("http://127.0.0.1:{port}"),
            password: "personal-secret".into(),
            birth: "wrong".into(),
        };
        let err = http::direct_http_json(
            &fake_ep,
            "GET",
            "/api/session/active",
            Duration::from_secs(2),
        )
        .await
        .expect_err("must reject unverified personal service listener");
        assert!(err.contains("verified"), "got: {err}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    #[test]
    fn icu_locale_cmp_and_snapshot_hash_preserve_legacy_order() {
        let mut names = vec![
            "agent-foo.md",
            "agent_foo.md",
            "agent.foo.md",
            "Agent.md",
            "agent.md",
            "a-b.md",
            "A_b.md",
            "AA",
            "Aa",
            "aA",
            "aa",
        ];
        names.sort_by(|a, b| icu_locale_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "A_b.md",
                "a-b.md",
                "aa",
                "aA",
                "Aa",
                "AA",
                "agent_foo.md",
                "agent-foo.md",
                "agent.foo.md",
                "agent.md",
                "Agent.md",
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("agents")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(src.join("agents").join("agent_foo.md"), "underscore\n").unwrap();
        fs::write(src.join("agents").join("agent-foo.md"), "hyphen\n").unwrap();
        fs::write(src.join("agents").join("agent.foo.md"), "dot\n").unwrap();
        fs::write(src.join("agents").join("A_beta.md"), "upper-underscore\n").unwrap();
        fs::write(src.join("agents").join("a-beta.md"), "lower-hyphen\n").unwrap();
        fs::write(src.join("opencode.json"), r#"{"model":"openai/gpt-5"}"#).unwrap();

        // The digest includes the run-specific source and destination. Feed the
        // legacy traversal order explicitly so a collation change fails this test.
        let mut expected = Sha256::new();
        expected.update(
            json!([src, home.join("job-service").join("config")])
                .to_string()
                .as_bytes(),
        );
        for name in [
            "A_beta.md",
            "a-beta.md",
            "agent_foo.md",
            "agent-foo.md",
            "agent.foo.md",
            "opencode.json",
        ] {
            let path = if name == "opencode.json" {
                expected.update(b"{}");
                PathBuf::from(name)
            } else {
                Path::new("agents").join(name)
            };
            let bytes = fs::read(src.join(&path)).unwrap();
            expected.update(json!([path, bytes.len()]).to_string().as_bytes());
            expected.update(&bytes);
        }

        let root = home.join("job-service");
        let dst = root.join("config");
        let xdg_state_home = root.join("state");
        let xdg_data_home = root.join("data");
        let profile = Profile {
            exe: dir
                .path()
                .join("no-opencode.exe")
                .to_string_lossy()
                .into_owned(),
            home: home.clone(),
            home_overridden: true,
            root: root.clone(),
            src: src.clone(),
            dst,
            registration: xdg_state_home.join("opencode").join("service.json"),
            contract: home.join("job-service.json"),
            manifest: root.join("generation.json"),
            model_limits_file: root.join("model-limits.json"),
            leases: root.join("clients"),
            admission: root.join("admission"),
            worker_file: home.join("workers.json"),
            xdg_state_home,
            xdg_data_home,
            opencode_db: root.join("jobs.db"),
        };
        let rust_hash = profile.snapshot().unwrap().hash;
        assert_eq!(
            rust_hash,
            expected.finalize_hex(),
            "config hash must retain the legacy traversal order"
        );
    }

    #[tokio::test]
    async fn readers_fails_closed_when_lease_dir_cannot_be_enumerated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("job-service");
        fs::create_dir_all(&root).unwrap();
        // Put a regular file where the leases directory should be so read_dir returns a non-NotFound error.
        let leases_file = root.join("clients");
        fs::write(&leases_file, "not a directory").unwrap();

        let profile = Profile {
            exe: String::new(),
            home: dir.path().to_path_buf(),
            home_overridden: true,
            root: root.clone(),
            src: dir.path().join("src"),
            dst: root.join("config"),
            registration: root.join("service.json"),
            contract: dir.path().join("job-service.json"),
            manifest: root.join("generation.json"),
            model_limits_file: root.join("model-limits.json"),
            leases: leases_file,
            admission: root.join("admission"),
            worker_file: dir.path().join("workers.json"),
            xdg_state_home: root.join("state"),
            xdg_data_home: root.join("data"),
            opencode_db: root.join("jobs.db"),
        };
        let err = profile
            .readers(None)
            .await
            .expect_err("non-NotFound lease directory read_dir error must fail closed");
        assert!(err
            .message
            .contains("Cannot enumerate worker lease directory"));
    }

    #[tokio::test]
    async fn bounded_standalone_output_kills_hanging_child_on_timeout() {
        let mut cmd = Command::new("node");
        cmd.args(["-e", "setTimeout(() => {}, 30000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let start = std::time::Instant::now();
        let err = run_bounded_standalone_output(
            &mut cmd,
            Duration::from_millis(150),
            None,
            "helper timed out",
            "spawn failed",
        )
        .await
        .expect_err("hanging child must time out");
        assert_eq!(err, "helper timed out");
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "bounded timeout + kill must return promptly"
        );
    }

    #[tokio::test]
    async fn fork_private_child_creates_independent_child_bearing_leases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("job-service");
        let leases_dir = root.join("clients");
        fs::create_dir_all(&leases_dir).unwrap();
        let profile = Profile {
            home: dir.path().to_path_buf(),
            home_overridden: true,
            exe: "opencode".into(),
            root: root.clone(),
            src: dir.path().join("src"),
            dst: root.join("config"),
            registration: root.join("state/opencode/service.json"),
            contract: dir.path().join("job-service.json"),
            manifest: root.join("generation.json"),
            model_limits_file: root.join("model-limits.json"),
            leases: leases_dir.clone(),
            admission: root.join("admission"),
            worker_file: dir.path().join("workers.json"),
            xdg_state_home: root.join("state"),
            xdg_data_home: root.join("data"),
            opencode_db: root.join("jobs.db"),
        };
        let parent_file = leases_dir.join("parent-private");
        let base = LeaseRecord {
            pid: Some(std::process::id()),
            birth: process_birth(std::process::id())
                .unwrap()
                .unwrap_or_else(|| "1".into()),
            session: None,
            title: None,
            child: None,
        };
        atomic_json(&parent_file, &base).unwrap();
        let parent = ServiceLease {
            profile,
            svc: None,
            note: String::new(),
            previous_config: false,
            file: parent_file.clone(),
            inner: Arc::new(StdMutex::new(LeaseInner {
                rec: base,
                abandoned: false,
                released: false,
            })),
        };

        let pending = parent.fork_private_child().unwrap();
        let pending_path = pending.file.clone();
        pending.bind_client(std::process::id()).unwrap();
        drop(pending);
        let old = leases_dir.join("stale-service");
        fs::write(&old, r#"{"pid":null,"birth":"1","session":"stale"}"#).unwrap();
        let clients = parent.profile.readers(None).await.unwrap();
        assert!(!old.exists());
        assert!(clients.iter().any(|name| pending_path.ends_with(name)));
        let child1 = parent.fork_private_child().unwrap();
        let child2 = parent.fork_private_child().unwrap();
        assert_ne!(child1.file, child2.file);
        assert_ne!(child1.file, parent_file);
        child1.bind_client(std::process::id()).unwrap();
        child1.abandon();
        child1.release();
        child2.release();
        parent.release();

        // child1 was abandoned so its lease file stays on disk with child PID/birth intact and pid=null.
        assert!(
            child1.file.exists(),
            "abandoned child lease must remain on disk"
        );
        let raw: Value = serde_json::from_str(&fs::read_to_string(&child1.file).unwrap()).unwrap();
        assert!(raw["pid"].is_null());
        assert_eq!(
            raw["child"]["pid"].as_u64(),
            Some(u64::from(std::process::id()))
        );
        assert!(
            !child2.file.exists(),
            "released child lease must be removed"
        );
        assert!(
            !parent_file.exists(),
            "released parent lease must be removed"
        );
    }
}
