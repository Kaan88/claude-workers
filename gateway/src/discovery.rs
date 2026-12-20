//! Opt-in operator discovery. Probes produce suggestions only. Routes are append-only
//! while serving, so a parked request can never change providers underneath its tools.
use crate::{
    config::{valid_model_name, Config},
    openai::ModelLimits,
    state::State,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    process::Stdio,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::{io::AsyncReadExt, sync::Notify, time::timeout};

const FILE: &str = "approved-models.json";
const PERIOD: Duration = Duration::from_secs(3600);
const MAX: usize = 256;
type Entries = BTreeMap<String, ModelLimits>;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    enabled: bool,
    approved: BTreeMap<String, String>,
}

#[derive(Default)]
struct Control {
    policy: Option<Policy>,
    baseline: BTreeMap<String, String>,
    scanning: bool,
    checked: Option<u64>,
    candidates: BTreeMap<String, Entries>,
    failed: Vec<String>,
}

pub(crate) struct Catalog {
    routes: RwLock<Arc<Config>>,
    control: Mutex<Control>,
    wake: Notify,
}

fn available(c: &Config, provider: &str) -> bool {
    match provider {
        "Claude" => true,
        "Codex" => c.codex.is_some(),
        "Antigravity" => c.agy.is_some(),
        _ => false,
    }
}

fn insert(c: &mut Config, provider: &str, id: &str, limits: ModelLimits) {
    let at = match provider {
        "Codex" => {
            c.codex_models.push(id.into());
            c.models.len() - c.agy_models.len()
        }
        "Antigravity" => {
            c.agy_models.push(id.into());
            c.models.len()
        }
        _ => c.models.len() - c.codex_models.len() - c.agy_models.len(),
    };
    c.models.insert(at, id.into());
    c.model_limits.insert(id.into(), limits);
}

pub(crate) fn restore(c: &mut Config) -> Result<Option<Policy>, String> {
    let path = c.state_dir.join(FILE);
    let bytes = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("cannot read {FILE}")),
        Ok(bytes) => bytes,
    };
    let policy: Policy = serde_json::from_slice(&bytes).map_err(|_| format!("invalid {FILE}"))?;
    if policy.approved.len() > MAX * 3 {
        return Err(format!("too many entries in {FILE}"));
    }
    for (id, provider) in &policy.approved {
        if !valid_model_name(id) || !matches!(provider.as_str(), "Claude" | "Codex" | "Antigravity") {
            return Err(format!("invalid route in {FILE}"));
        }
        if available(c, provider) && !c.models.contains(id) {
            insert(c, provider, id, ModelLimits::default());
        }
    }
    Ok(Some(policy))
}

impl Catalog {
    pub fn new(config: &Config) -> Self {
        Self { routes: RwLock::new(Arc::new(config.clone())), control: Mutex::default(), wake: Notify::new() }
    }

    pub fn routing(&self) -> Arc<Config> {
        self.routes.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn view(&self) -> serde_json::Value {
        let ctl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let candidates: BTreeMap<_, Vec<_>> =
            ctl.candidates.iter().map(|(provider, models)| (provider, models.keys().collect())).collect();
        serde_json::json!({"enabled":ctl.policy.as_ref().is_some_and(|p|p.enabled),
            "scanning":ctl.scanning,"checked":ctl.checked,"failed":ctl.failed,"candidates":candidates})
    }

    pub fn change(&self, action: &str, provider: &str, model: &str) -> Result<(), &'static str> {
        let mut ctl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.routing();
        let mut policy =
            ctl.policy.clone().unwrap_or_else(|| Policy { enabled: false, approved: ctl.baseline.clone() });
        let mut next = None;
        match action {
            "enable" if !policy.enabled => policy.enabled = true,
            "pause" if policy.enabled => policy.enabled = false,
            "refresh" if policy.enabled && !ctl.scanning => {
                self.wake.notify_one();
                return Ok(());
            }
            "approve" if policy.enabled && !ctl.scanning => {
                let limits = ctl
                    .candidates
                    .get(provider)
                    .and_then(|ids| ids.get(model))
                    .ok_or("model is not a current suggestion")?;
                if !available(&current, provider)
                    || !valid_model_name(model)
                    || current.models.iter().any(|id| id == model)
                {
                    return Err("invalid or already registered model");
                }
                if policy.approved.len() >= MAX * 3 {
                    return Err("approved model limit reached");
                }
                policy.approved.insert(model.into(), provider.into());
                let mut config = (*current).clone();
                insert(&mut config, provider, model, *limits);
                next = Some(config);
            }
            _ => return Err("discovery state changed or scan in progress; refresh the panel"),
        }
        let bytes = serde_json::to_vec_pretty(&policy).map_err(|_| "cannot encode approvals")?;
        crate::keys::write_mine(&current.state_dir.join(FILE), &bytes)
            .map_err(|_| "cannot save approved-models.json")?;
        ctl.policy = Some(policy);
        if let Some(config) = next {
            *self.routes.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(config);
            for ids in ctl.candidates.values_mut() {
                ids.remove(model);
            }
        } else {
            ctl.candidates.clear();
            ctl.failed.clear();
            ctl.checked = None;
            self.wake.notify_one();
        }
        Ok(())
    }
}

pub(crate) fn start(state: &Arc<State>, policy: Option<Policy>, explicit: Vec<String>) {
    let mut ctl = state.discovery.control.lock().unwrap_or_else(|e| e.into_inner());
    ctl.policy = policy;
    ctl.baseline =
        state.config.models.iter().filter(|m| !explicit.contains(m)).map(|m| (m.clone(), "Claude".into())).collect();
    drop(ctl);
    let state = state.clone();
    tokio::spawn(async move {
        let mut shutdown = state.shutdown.clone();
        loop {
            tokio::select! {
                _=shutdown.changed()=>break,
                _=scan(&state)=>{}
            }
            tokio::select! {
                _=shutdown.changed()=>break,
                _=state.discovery.wake.notified()=>{},
                _=tokio::time::sleep(PERIOD)=>{}
            }
        }
    });
}

async fn scan(state: &State) {
    let cat = &state.discovery;
    {
        let mut ctl = cat.control.lock().unwrap_or_else(|e| e.into_inner());
        if !ctl.policy.as_ref().is_some_and(|p| p.enabled) {
            return;
        }
        ctl.scanning = true;
    }
    let (claude, codex, agy) = tokio::join!(claude(state), codex(state), timeout(Duration::from_secs(20), agy(state)));
    let mut ctl = cat.control.lock().unwrap_or_else(|e| e.into_inner());
    ctl.scanning = false;
    if !ctl.policy.as_ref().is_some_and(|p| p.enabled) {
        return;
    }
    let current = cat.routing();
    ctl.failed.clear();
    ctl.candidates.clear();
    for (provider, result) in [("Claude", claude), ("Codex", codex), ("Antigravity", agy.ok().flatten())] {
        if !available(&current, provider) {
            continue;
        }
        if let Some(mut ids) = result.filter(|ids| !ids.is_empty() && ids.len() <= MAX) {
            ids.retain(|id, _| !current.models.contains(id));
            ctl.candidates.insert(provider.into(), ids);
        } else {
            ctl.failed.push(provider.into());
        }
    }
    ctl.checked = Some(crate::keys::now());
}

async fn claude(state: &State) -> Option<Entries> {
    let mut c = state.config.clone();
    c.models.clear();
    c.codex_models.clear();
    c.agy_models.clear();
    c.model_limits.clear();
    crate::claude_catalog::load(&mut c, &state.child_env, true).await;
    Some(
        c.models
            .into_iter()
            .map(|id| {
                let limits = c.model_limits.remove(&id).unwrap_or_default();
                (id, limits)
            })
            .collect(),
    )
}

async fn codex(state: &State) -> Option<Entries> {
    let path = state.config.codex.as_ref()?;
    let dir = crate::cli::RunDir::create(&crate::secret::random_hex(16).ok()?).ok()?;
    let raw = crate::run::codex_catalog(path, &state.codex_env, &dir.work).await.ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    Some(
        v["models"]
            .as_array()?
            .iter()
            .filter(|e| e["visibility"] != "hide")
            .filter_map(|e| {
                let slug = e["slug"].as_str().filter(|s| valid_model_name(s))?;
                Some((slug.into(), crate::codex::catalog_limits(e)))
            })
            .collect(),
    )
}

async fn agy(state: &State) -> Option<Entries> {
    let path = state.config.agy.as_ref()?;
    let dir = crate::cli::RunDir::create(&crate::secret::random_hex(16).ok()?).ok()?;
    let mut cmd = tokio::process::Command::new(path);
    cmd.arg("models")
        .current_dir(&dir.work)
        .env_clear()
        .envs(state.agy_env.iter().cloned())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().ok()?;
    let mut bytes = Vec::new();
    child.stdout.take()?.take(1024 * 1024).read_to_end(&mut bytes).await.ok()?;
    if bytes.len() >= 1024 * 1024 || !child.wait().await.ok()?.success() {
        return None;
    }
    Some(agy_ids(std::str::from_utf8(&bytes).ok()?))
}

fn agy_ids(text: &str) -> Entries {
    let mut ids = Entries::new();
    for line in text.lines() {
        let Some((id, _)) = line.split_once('\t') else { continue };
        if !valid_model_name(id) {
            continue;
        }
        ids.insert(id.into(), ModelLimits::default());
        if let Some((family, effort)) = id.rsplit_once('-') {
            if crate::agy::EFFORTS.contains(&effort) && valid_model_name(family) {
                ids.insert(family.into(), ModelLimits::default());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_routes_survive_restart_and_explicit_routes_win() {
        let mut cfg = crate::state::tests::config();
        cfg.state_dir = std::env::temp_dir().join(crate::secret::random_hex(16).unwrap());
        cfg.agy = Some("fixture".into());
        let cat = Catalog::new(&cfg);
        cat.change("enable", "", "").unwrap();
        cat.control.lock().unwrap().candidates.insert("Antigravity".into(), agy_ids("gemini-helium-low\tHelium"));
        cat.change("approve", "Antigravity", "gemini-helium").unwrap();
        let mut restarted = cfg.clone();
        assert!(restore(&mut restarted).unwrap().unwrap().enabled);
        assert!(restarted.is_agy("gemini-helium"));
        assert!(!restarted.is_agy("gemini-helium-low"));
        cfg.models.push("gemini-helium".into());
        restore(&mut cfg).unwrap();
        assert!(!cfg.is_agy("gemini-helium"));
        std::fs::write(cfg.state_dir.join(FILE), b"invalid").unwrap();
        assert!(restore(&mut cfg).is_err());
        std::fs::remove_dir_all(cfg.state_dir).unwrap();
    }
}
