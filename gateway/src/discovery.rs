//! Opt-in operator discovery. Probes produce suggestions only. Routes are append-only
//! while serving, so a parked request can never change providers underneath its tools.
use crate::{
    config::{valid_model_name, Config},
    openai::ModelLimits,
    state::State,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    upstream: BTreeMap<String, String>,
}

#[derive(Default)]
struct Control {
    policy: Option<Policy>,
    baseline: BTreeMap<String, String>,
    scanning: bool,
    checked: Option<u64>,
    candidates: BTreeMap<String, Entries>,
    targets: BTreeMap<(String, String), String>,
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

// Keep the incumbent's public ID and permissions. Qualify only the competing route.
pub(crate) fn public_id(c: &Config, provider: &str, id: &str) -> Option<String> {
    if !c.models.iter().any(|m| m == id) {
        return Some(id.into());
    }
    let prefix = match provider {
        "Claude" if c.is_agy(id) || c.is_codex(id) => "claude",
        "Antigravity" if !c.is_agy(id) => "agy",
        _ => return None,
    };
    let name = format!("{prefix}:{id}");
    (valid_model_name(&name) && !c.models.contains(&name)).then_some(name)
}

pub(crate) fn insert(c: &mut Config, provider: &str, id: &str, limits: ModelLimits) {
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
            if let Some(raw) = policy.upstream.get(id) {
                let prefix = match provider.as_str() {
                    "Claude" => "claude:",
                    "Antigravity" => "agy:",
                    _ => return Err(format!("invalid provider in {FILE}")),
                };
                if !valid_model_name(raw) || id.strip_prefix(prefix) != Some(raw.as_str()) {
                    return Err(format!("invalid upstream model in {FILE}"));
                }
                c.upstream_models.insert(id.clone(), raw.clone());
            }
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
        let mut policy = ctl.policy.clone().unwrap_or_else(|| Policy {
            enabled: false,
            approved: ctl.baseline.clone(),
            upstream: current
                .upstream_models
                .iter()
                .filter(|(id, _)| ctl.baseline.contains_key(*id))
                .map(|(id, raw)| (id.clone(), raw.clone()))
                .collect(),
        });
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
                if let Some(raw) = ctl.targets.get(&(provider.into(), model.into())) {
                    policy.upstream.insert(model.into(), raw.clone());
                    config.upstream_models.insert(model.into(), raw.clone());
                }
                insert(&mut config, provider, model, *limits);
                crate::codex::offer_tiers(&mut config, model, |name| {
                    ctl.candidates.get("Codex").is_some_and(|ids| ids.contains_key(name))
                });
                next = Some(config);
            }
            _ => return Err("discovery state changed or scan in progress; refresh the panel"),
        }
        let bytes = serde_json::to_vec_pretty(&policy).map_err(|_| "cannot encode approvals")?;
        crate::keys::write_mine(&current.state_dir.join(FILE), &bytes)
            .map_err(|_| "cannot save approved-models.json")?;
        ctl.policy = Some(policy);
        if let Some(config) = next {
            for ids in ctl.candidates.values_mut() {
                ids.retain(|id, _| !config.models.contains(id));
            }
            *self.routes.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(config);
        } else {
            ctl.candidates.clear();
            ctl.failed.clear();
            ctl.checked = None;
            self.wake.notify_one();
        }
        Ok(())
    }
}

/// `unconfirmed`: the Claude models whose window Claude Code has not told since this start.
pub(crate) fn start(
    state: &Arc<State>,
    policy: Option<Policy>,
    explicit: Vec<String>,
    mut unconfirmed: BTreeSet<String>,
) {
    let mut ctl = state.discovery.control.lock().unwrap_or_else(|e| e.into_inner());
    ctl.policy = policy;
    ctl.baseline = state
        .config
        .models
        .iter()
        // The faster Codex versions are generated anew at each start.
        .filter(|m| !explicit.contains(m) && !state.config.codex_tiers.contains_key(*m))
        .map(|m| (m.clone(), "Claude".into()))
        .collect();
    drop(ctl);
    let state = state.clone();
    tokio::spawn(async move {
        let mut shutdown = state.shutdown.clone();
        let mut asked: Option<tokio::time::Instant> = None;
        loop {
            // A scan someone asked for does not wait for windows that were asked for just now.
            let due = asked.is_none_or(|at| at.elapsed() >= PERIOD);
            if due {
                asked = Some(tokio::time::Instant::now());
            }
            tokio::select! {
                _=shutdown.changed()=>break,
                _=async { if due { windows(&state, &mut unconfirmed).await } scan(&state).await }=>{}
            }
            tokio::select! {
                _=shutdown.changed()=>break,
                _=state.discovery.wake.notified()=>{},
                _=tokio::time::sleep(PERIOD)=>{}
            }
        }
    });
}

/// Asks for the windows still unconfirmed and offers those that come. The rest wait for the next round.
async fn windows(state: &State, unconfirmed: &mut BTreeSet<String>) {
    if unconfirmed.is_empty() {
        return;
    }
    let cat = &state.discovery;
    let mut asked = (*cat.routing()).clone();
    let known = asked.models.iter().filter(|m| !unconfirmed.contains(*m)).cloned().collect();
    let round = crate::claude_catalog::Round::Beside(&known);
    let left = crate::claude_catalog::load(&mut asked, &state.child_env, false, round).await;
    // Restricting the file to the user runs programs on Windows.
    let copy = asked.clone();
    let _ = tokio::task::spawn_blocking(move || crate::claude_catalog::save_windows(&copy)).await;
    {
        let _ctl = cat.control.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = (*cat.routing()).clone();
        for model in unconfirmed.difference(&left) {
            if let Some(limits) = asked.model_limits.get(model) {
                next.model_limits.insert(model.clone(), *limits);
            }
        }
        *cat.routes.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
    }
    unconfirmed.retain(|m| left.contains(m));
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
    let ((claude, aliases), codex, agy) =
        tokio::join!(claude(state), codex(state), timeout(Duration::from_secs(20), agy(state)));
    let mut ctl = cat.control.lock().unwrap_or_else(|e| e.into_inner());
    ctl.scanning = false;
    if !ctl.policy.as_ref().is_some_and(|p| p.enabled) {
        return;
    }
    let current = cat.routing();
    if claude.as_ref().is_some_and(|ids| !ids.is_empty()) {
        let mut refreshed = (*current).clone();
        refreshed.claude_aliases = aliases;
        *cat.routes.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(refreshed);
    }
    ctl.targets.clear();
    ctl.failed.clear();
    ctl.candidates.clear();
    for (provider, result) in [("Claude", claude), ("Codex", codex), ("Antigravity", agy.ok().flatten())] {
        if !available(&current, provider) {
            continue;
        }
        if let Some(ids) = result.filter(|ids| !ids.is_empty() && ids.len() <= MAX) {
            suggest(&mut ctl, &current, provider, ids);
        } else {
            ctl.failed.push(provider.into());
        }
    }
    ctl.checked = Some(crate::keys::now());
}

fn suggest(ctl: &mut Control, current: &Config, provider: &str, ids: Entries) {
    let mut suggestions = Entries::new();
    for (id, limits) in &ids {
        let Some(name) = public_id(current, provider, id) else { continue };
        if &name != id {
            if ids.contains_key(&name) {
                continue;
            }
            ctl.targets.insert((provider.into(), name.clone()), id.clone());
        }
        suggestions.insert(name, *limits);
    }
    ctl.candidates.insert(provider.into(), suggestions);
}

async fn claude(state: &State) -> (Option<Entries>, BTreeMap<String, String>) {
    let mut c = state.config.clone();
    c.models.clear();
    c.codex_models.clear();
    c.agy_models.clear();
    c.model_limits.clear();
    c.upstream_models.clear();
    c.codex_tiers.clear();
    c.claude_aliases.clear();
    let none = BTreeSet::new();
    let round = crate::claude_catalog::Round::Beside(&none);
    crate::claude_catalog::load(&mut c, &state.child_env, true, round).await;
    (
        Some(
            c.models
                .into_iter()
                .map(|id| {
                    let limits = c.model_limits.remove(&id).unwrap_or_default();
                    (id, limits)
                })
                .collect(),
        ),
        c.claude_aliases,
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
    fn faster_versions_stand_right_after_their_model() {
        let mut cfg = crate::state::tests::config();
        cfg.codex = Some("fixture".into());
        let limits = crate::codex::catalog_limits(&serde_json::json!({
            "service_tiers":[{"id":"priority"},{"id":"ultrafast"}]
        }));
        for model in ["gpt-a", "gpt-b"] {
            insert(&mut cfg, "Codex", model, limits);
        }
        for model in ["gpt-a", "gpt-b"] {
            crate::codex::offer_tiers(&mut cfg, model, |_| false);
        }
        let wanted = ["gpt-a", "gpt-a-fast", "gpt-a-ultrafast", "gpt-b", "gpt-b-fast", "gpt-b-ultrafast"];
        for list in [&cfg.models, &cfg.codex_models] {
            let listed: Vec<_> = list.iter().filter(|m| wanted.contains(&m.as_str())).collect();
            assert_eq!(listed, wanted);
        }
    }

    #[test]
    fn approving_a_codex_model_keeps_native_slugs_and_only_saves_approved_routes() {
        let mut cfg = crate::state::tests::config();
        cfg.state_dir = std::env::temp_dir().join(crate::secret::random_hex(16).unwrap());
        cfg.codex = Some("fixture".into());
        let base = "gpt-test";
        let native = "gpt-test-fast";
        let tier = "gpt-test-ultrafast";
        let limits = crate::codex::catalog_limits(&serde_json::json!({
            "service_tiers":[{"id":"priority"},{"id":"ultrafast"}]
        }));
        let cat = Catalog::new(&cfg);
        cat.change("enable", "", "").unwrap();
        suggest(
            &mut cat.control.lock().unwrap(),
            &cfg,
            "Codex",
            [(base.into(), limits), (native.into(), ModelLimits::default())].into(),
        );
        assert!(!cat.routing().is_codex(base));
        cat.change("approve", "Codex", base).unwrap();
        assert!(!cat.routing().is_codex(native));
        assert_eq!(cat.routing().codex_tiers[tier], "ultrafast");
        cat.change("approve", "Codex", native).unwrap();
        let policy = restore(&mut cfg).unwrap().unwrap();
        assert!(cfg.is_codex(base) && cfg.is_codex(native));
        assert!(!policy.approved.contains_key(tier) && !policy.upstream.contains_key(tier));
        cfg.model_limits.insert(base.into(), limits);
        crate::codex::offer_tiers(&mut cfg, base, |_| false);
        assert_eq!(cfg.codex_tiers, cat.routing().codex_tiers);
        assert!(!cfg.upstream_models.contains_key(native));
        std::fs::remove_dir_all(cfg.state_dir).unwrap();
    }

    #[test]
    fn overlapping_routes_require_approval_and_keep_their_targets_across_restart() {
        let mut cfg = crate::state::tests::config();
        cfg.state_dir = std::env::temp_dir().join(crate::secret::random_hex(16).unwrap());
        cfg.agy = Some("fixture".into());
        let opus = "claude-opus-5-5";
        let sonnet = "claude-sonnet-5-5";
        insert(&mut cfg, "Claude", sonnet, Default::default());
        insert(&mut cfg, "Antigravity", opus, Default::default());
        let cat = Catalog::new(&cfg);
        cat.change("enable", "", "").unwrap();
        for (provider, raw, public) in
            [("Claude", opus, "claude:claude-opus-5-5"), ("Antigravity", sonnet, "agy:claude-sonnet-5-5")]
        {
            suggest(
                &mut cat.control.lock().unwrap(),
                &cat.routing(),
                provider,
                [(raw.into(), Default::default())].into(),
            );
            assert!(!cat.routing().models.contains(&public.into()));
            assert!(cat.change("approve", provider, raw).is_err());
            cat.change("approve", provider, public).unwrap();
            assert_eq!(cat.routing().upstream_models[public], raw);
            assert_eq!(cat.routing().is_agy(public), provider == "Antigravity");
            assert!(public_id(&cat.routing(), provider, raw).is_none());
        }
        restore(&mut cfg).unwrap();
        assert_eq!(cfg.upstream_models, cat.routing().upstream_models);
        assert!(cfg.is_agy(opus) && !cfg.is_agy(sonnet));
        std::fs::remove_dir_all(cfg.state_dir).unwrap();
    }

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
