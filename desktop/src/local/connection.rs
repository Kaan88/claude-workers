//! Connect a reviewed gateway endpoint to the local OpenCode draft.
use super::{write_gateway_provider, ConfigSchema, GatewayProvider, LocalDraft, LocalPaths, SaveReport};
use model_gateway::panel::{Gateway, Key, NewKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use zeroize::Zeroizing;

pub const SHARED_KEY: &str = "opencode";
static CONNECT: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct ConnectRequest {
    pub endpoint: String,
    pub provider_id: Option<String>,
    pub provider_name: String,
    pub models: Vec<String>,
    pub runs: u64,
    pub days: u64,
    pub replace_credential: bool,
    pub approved_origin: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ConnectionReceipt {
    pub key_id: Option<String>,
    pub key_label: String,
    pub gateway: String,
    pub endpoint: String,
    pub created: bool,
    creating: bool,
    connected: bool,
    pub provider: String,
    config_path: PathBuf,
    baseline: Option<PathBuf>,
    baseline_revision: Option<String>,
    restore_provider: bool,
    revisions: [String; 2],
    credential_digest: Option<String>,
    undo_target_revision: Option<String>,
    pub revocation_pending: bool,
}

pub struct ConnectOutcome {
    pub provider: String,
    pub key_id: String,
    pub report: SaveReport,
    pub reused: bool,
    pub receipt: Box<ConnectionReceipt>,
}

pub struct ConnectFailure {
    pub message: String,
    pub key_id: Option<String>,
    pub recovery: Option<Zeroizing<String>>,
}

impl From<String> for ConnectFailure {
    fn from(message: String) -> Self {
        Self { message, key_id: None, recovery: None }
    }
}

impl From<&str> for ConnectFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

pub fn client_endpoint(listen: &str, remote: Option<&str>) -> String {
    let Ok(mut url) = super::discovery::http_url(listen) else {
        return String::new();
    };
    if matches!(url.host_str(), Some("0.0.0.0" | "[::]" | "127.0.0.1" | "[::1]" | "localhost")) {
        if let Some(host) = remote.map(|name| name.rsplit('@').next().unwrap_or(name)) {
            let _ = url.set_host(Some(host));
        }
    }
    url.as_str().trim_end_matches('/').into()
}

fn admin_inference_endpoint(listen: &str, remote: Option<&str>) -> String {
    let Ok(mut endpoint) = super::discovery::http_url(listen) else { return String::new() };
    if let Some(host) = remote.and_then(|remote| remote.rsplit('@').next()) {
        if endpoint.set_host(Some(host)).is_err() {
            return String::new();
        }
    }
    endpoint.to_string()
}

pub fn requires_origin_approval(endpoint: &str, listen: &str, remote: Option<&str>) -> bool {
    !super::same_origin(endpoint, &admin_inference_endpoint(listen, remote))
}

fn checked_gateway(gateway: &Gateway, request: &ConnectRequest) -> Result<String, String> {
    let location = gateway.location();
    let running = gateway.status().gateway.ok_or("The gateway did not report its inference address.")?;
    if requires_origin_approval(&request.endpoint, &running.listen, location.remote.as_deref())
        && !request.approved_origin.as_deref().is_some_and(|origin| super::same_origin(origin, &request.endpoint))
    {
        return Err("Confirm this inference origin in Review before sending a gateway credential.".into());
    }
    Ok(gateway_identity(&location))
}

pub fn gateway_identity(location: &model_gateway::panel::Location) -> String {
    format!(
        "{} | {}",
        location.remote.as_deref().or(location.state_dir.as_deref()).unwrap_or("local"),
        location.keys_file.as_deref().unwrap_or("default keys")
    )
}

pub fn credential_path(paths: &LocalPaths, endpoint: &str) -> Result<PathBuf, String> {
    let name = credential_name(endpoint)?;
    let root = paths.local_appdata();
    if !root.is_absolute() {
        return Err("LOCALAPPDATA must be an absolute folder for managed credentials.".into());
    }
    let dir = root.join("ModelGateway").join("credentials");
    if paths.opencode.parent().is_some_and(|parent| dir.starts_with(parent)) {
        return Err("The credential destination must be outside the OpenCode configuration folder.".into());
    }
    Ok(dir.join(name))
}

fn credential_name(endpoint: &str) -> Result<String, String> {
    let endpoint = connect_endpoint(endpoint)?;
    let digest = secret_digest(endpoint.as_str().trim_end_matches('/').as_bytes());
    Ok(format!("opencode-{}.key", &digest[..16]))
}

pub(super) fn check_managed_origin(endpoint: &str, path: &Path) -> Result<(), String> {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let mut ancestors = path.ancestors().skip(1);
    let managed = name.starts_with("opencode-")
        && name.ends_with(".key")
        && ancestors.next().and_then(Path::file_name).is_some_and(|s| s.eq_ignore_ascii_case("credentials"))
        && ancestors.next().and_then(Path::file_name).is_some_and(|s| s.eq_ignore_ascii_case("ModelGateway"));
    if managed {
        let recorded = read_receipt(path)?.map(|receipt| receipt.endpoint).filter(|endpoint| !endpoint.is_empty());
        let accepted = recorded.map_or_else(
            || {
                credential_name(endpoint).is_ok_and(|expected| {
                    name == expected
                        || name
                            .strip_suffix("-previous.key")
                            .zip(expected.strip_suffix(".key"))
                            .is_some_and(|(a, b)| a == b)
                })
            },
            |reviewed| super::same_origin(endpoint, &reviewed),
        );
        if !accepted {
            return Err("This managed credential was reviewed for a different inference origin.".into());
        }
    }
    Ok(())
}

pub fn credential_ref(path: &Path) -> Result<String, String> {
    let path = path.to_str().ok_or("The credential file path must be text.")?.replace('\\', "/");
    if path.contains(['{', '}']) {
        return Err("The credential path cannot contain braces.".into());
    }
    Ok(format!("{{file:{path}}}"))
}

fn connect_endpoint(endpoint: &str) -> Result<url::Url, String> {
    let mut endpoint = super::discovery::http_url(endpoint)?;
    if endpoint.query().is_some() || endpoint.fragment().is_some() {
        return Err("The gateway inference endpoint cannot contain a query or fragment.".into());
    }
    let path = endpoint.path().trim_end_matches('/').to_owned();
    if !path.ends_with("/v1") {
        return Err("Enter the gateway inference URL ending in /v1.".into());
    }
    endpoint.set_path(&path);
    Ok(endpoint)
}

pub fn stage_connection(
    draft: &mut LocalDraft,
    request: &ConnectRequest,
) -> Result<super::GatewayProviderReport, String> {
    if request.models.is_empty() {
        return Err("Select at least one model.".into());
    }
    if !(1..=1024).contains(&request.runs) || !(1..=3650).contains(&request.days) {
        return Err("Choose 1–1024 runs and 1–3650 days.".into());
    }
    let endpoint = connect_endpoint(&request.endpoint)?;
    if let Some(id) = &request.provider_id {
        if let Some(current) = draft.opencode()["providers"].get(id) {
            if !super::same_endpoint(current["settings"]["baseURL"].as_str().unwrap_or(""), endpoint.as_str()) {
                return Err("A provider with this ID points to a different endpoint.".into());
            }
        }
    }
    let path = credential_path(draft.paths(), endpoint.as_str())?;
    let reference = credential_ref(&path)?;
    let models: Vec<_> = request.models.iter().map(String::as_str).collect();
    let keep = keeps_provider_key(draft, request);
    let current_key = adopted_provider(draft, request).and_then(|(_, p)| provider_key(p)).map(str::to_owned);
    let config = draft.opencode_mut();
    let report = write_gateway_provider(
        config,
        GatewayProvider {
            url: endpoint.as_str(),
            id: request.provider_id.as_deref(),
            display_name: &request.provider_name,
            key_reference: &reference,
            model_ids: &models,
        },
    )?;
    let provider = &mut config["providers"][&report.id];
    let credential = if request.replace_credential {
        super::clear_provider_credentials(provider);
        Some(reference)
    } else if keep {
        current_key.map(|key| if key.trim().starts_with("kweb_") { reference } else { key })
    } else {
        Some(reference)
    };
    super::set_path(provider, &["apiKey"], None);
    super::set_path(provider, &["settings", "apiKey"], credential.map(Value::from));
    for id in &models {
        let m = &config["providers"][&report.id]["models"][*id];
        if m["modelID"].as_str().is_some_and(|server| server != *id) {
            return Err(format!("The configured alias {id} sends a different server model. Review its Server model ID before connecting."));
        }
    }
    Ok(report)
}

fn adopted_provider<'a>(draft: &'a LocalDraft, request: &ConnectRequest) -> Option<(&'a String, &'a Value)> {
    super::config::entries(&draft.opencode()["providers"]).find(|(id, provider)| {
        request.provider_id.as_deref().is_none_or(|explicit| explicit == *id)
            && super::same_endpoint(provider["settings"]["baseURL"].as_str().unwrap_or(""), &request.endpoint)
    })
}

fn provider_key(provider: &Value) -> Option<&str> {
    provider["settings"]["apiKey"].as_str().or_else(|| provider["apiKey"].as_str()).filter(|s| !s.trim().is_empty())
}

pub fn keeps_provider_key(draft: &LocalDraft, request: &ConnectRequest) -> bool {
    !request.replace_credential
        && adopted_provider(draft, request).is_some_and(|(_, p)| {
            provider_key(p).is_some()
                || [&p["headers"], &p["settings"]["headers"]]
                    .into_iter()
                    .flat_map(super::config::entries)
                    .any(|(name, _)| !super::model_edits::non_credential_header(name))
        })
}

pub fn connection_scope(draft: &LocalDraft, request: &ConnectRequest) -> (Vec<String>, Vec<super::RefChange>) {
    let mut models: BTreeSet<_> = request.models.iter().cloned().collect();
    let mut references = Vec::new();
    if request.replace_credential {
        if let Some((id, provider)) = adopted_provider(draft, request) {
            references = super::model_references(draft, id, None);
            let default = super::default_model(draft.opencode());
            if default.provider == *id {
                references.extend(
                    super::config::entries(&draft.opencode()["agents"])
                        .filter(|(_, agent)| super::ModelRef::parse(&agent["model"]).base().is_empty())
                        .map(|(name, _)| super::RefChange {
                            owner: format!("Agent {name} (default model)"),
                            target: default.clone(),
                        }),
                );
            }
            for (name, worker) in super::config::entries(&draft.workers()["workers"]) {
                if super::WorkerRuns::of(worker) == Some(super::WorkerRuns::OpenCode)
                    && worker["model"].as_str().is_none_or(str::is_empty)
                {
                    let route = super::resolve_worker_route(draft.opencode(), worker, None);
                    let target = super::ModelRef::parse(&json!(route.model));
                    if target.provider == *id {
                        references.push(super::RefChange { owner: format!("Worker {name}"), target });
                    }
                }
            }
            for reference in &references {
                let alias = &reference.target.model;
                models.insert(provider["models"][alias]["modelID"].as_str().unwrap_or(alias).into());
            }
        }
    }
    (models.into_iter().collect(), references)
}

fn safe_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("path is not a regular credential file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn key_id(secret: &str) -> Option<&str> {
    let (id, suffix) = secret.strip_prefix("kweb_")?.split_once('_')?;
    (id.len() == 8 && suffix.len() == 64 && id.bytes().chain(suffix.bytes()).all(|b| b.is_ascii_hexdigit()))
        .then_some(id)
}

fn existing_secret(path: &Path) -> Option<Zeroizing<String>> {
    use std::io::Read;
    if !safe_file(path).ok()? {
        return None;
    }
    let mut secret = Zeroizing::new(String::new());
    fs::File::open(path).ok()?.take(1024).read_to_string(&mut secret).ok()?;
    (!secret.trim().is_empty()).then_some(secret)
}

pub(super) fn permits(key: &Key, models: &[String]) -> bool {
    key.live
        && key.expires.is_none_or(|expires| expires > model_gateway::keys::now())
        && key.routes.as_ref().is_none_or(|routes| routes.iter().any(|r| r == "chat"))
        && key.models.as_ref().is_none_or(|allowed| models.iter().all(|m| allowed.contains(m)))
}

pub fn gateway_listing(endpoint: &str, secret: &str) -> Result<BTreeSet<String>, String> {
    gateway_listing_with(endpoint, secret, |url, headers| super::http_get(url, headers, Some(7000)))
}

fn gateway_listing_with(
    endpoint: &str,
    secret: &str,
    get: impl FnMut(&str, &BTreeMap<String, String>) -> Result<super::HttpReply, String>,
) -> Result<BTreeSet<String>, String> {
    let headers = BTreeMap::from([("Authorization".into(), format!("Bearer {}", secret.trim()))]);
    gateway_listing_with_headers(endpoint, &headers, get)
}

fn gateway_listing_with_headers(
    endpoint: &str,
    headers: &BTreeMap<String, String>,
    mut get: impl FnMut(&str, &BTreeMap<String, String>) -> Result<super::HttpReply, String>,
) -> Result<BTreeSet<String>, String> {
    let mut url = connect_endpoint(endpoint)?;
    let path = format!("{}/models", url.path());
    url.set_path(&path);
    let mut ids = BTreeSet::new();
    let mut cursor = None::<String>;
    for _ in 0..64 {
        url.set_query(None);
        url.query_pairs_mut().append_pair("limit", "100");
        if let Some(after) = &cursor {
            url.query_pairs_mut().append_pair("after_id", after);
        }
        let reply = get(url.as_str(), headers)?;
        if !(200..300).contains(&reply.status) {
            return Err(format!("Gateway model discovery returned HTTP {}.", reply.status));
        }
        let body: serde_json::Value =
            serde_json::from_str(&reply.body).map_err(|_| "The gateway model listing was not JSON.")?;
        let models = body["data"].as_array().ok_or("The gateway response did not contain a model list.")?;
        ids.extend(models.iter().filter_map(|m| m["id"].as_str().map(str::to_owned)));
        if body["has_more"] != true {
            return Ok(ids);
        }
        let after = body["last_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("The gateway did not supply a model page cursor.")?;
        if cursor.as_deref() == Some(after) {
            return Err("The gateway repeated a model page cursor.".into());
        }
        cursor = Some(after.into());
    }
    Err("Gateway model discovery exceeded the page limit.".into())
}

pub fn provision_connection(
    mut draft: LocalDraft,
    schema: &ConfigSchema,
    gateway: &Gateway,
    request: &ConnectRequest,
    supplied: Zeroizing<String>,
) -> Result<(LocalDraft, ConnectOutcome), ConnectFailure> {
    let _guard = CONNECT.try_lock().map_err(|_| "A gateway connection is already in progress.")?;
    let keep = keeps_provider_key(&draft, request);
    let (scope, _) = connection_scope(&draft, request);
    let current_provider = adopted_provider(&draft, request).map(|(_, provider)| provider.clone());
    let identity = checked_gateway(gateway, request)?;
    let provider = stage_connection(&mut draft, request)?.id;
    draft.preflight(schema).map_err(|e| e.to_string())?;
    let path = credential_path(draft.paths(), &request.endpoint)?;
    check_destination(draft.paths(), &path)?;
    let mut journal = read_receipt(&path)?.unwrap_or_default();
    if !journal.gateway.is_empty() && journal.gateway != identity {
        return Err("The managed credential belongs to a different gateway administrator connection.".into());
    }
    if journal.revocation_pending || journal.undo_target_revision.is_some() {
        return Err("Finish the pending connection undo before reconnecting this endpoint.".into());
    }
    if journal.connected && journal.revisions != snapshot_revisions(&draft) {
        // This is a later connection review, after other configuration changes.
        // If it reuses the old key, undo must leave it available to the older provider.
        journal.created = false;
        journal.connected = false;
    }
    journal.gateway = identity;
    journal.endpoint = request.endpoint.clone();
    journal.key_label = SHARED_KEY.into();
    journal.provider = provider.clone();
    journal.config_path = draft.paths().opencode.clone();
    let save_journal = |journal: &ConnectionReceipt| write_receipt(&path, journal);
    if let Some(current) = current_provider.as_ref().filter(|_| keep) {
        let headers = super::discovery::headers(current)?;
        if !headers.keys().any(|name| !super::model_edits::non_credential_header(name)) {
            return Err(
                "The existing provider credential is unavailable. Review it or choose Replace current credential."
                    .into(),
            );
        }
        let bearer = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
            .and_then(|(_, value)| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        let id = key_id(bearer).unwrap_or_default().to_owned();
        let listing = gateway_listing_with_headers(&request.endpoint, &headers, |url, headers| {
            super::http_get(url, headers, Some(7000))
        })?;
        if !scope.iter().all(|model| listing.contains(model)) {
            return Err("The current credential did not list every selected model.".into());
        }
        if provider_key(current).is_some_and(|reference| reference.trim().starts_with("kweb_")) {
            verify_runtime_file_reference(draft.paths(), &path)?;
            super::document::write_private_atomic(&path, bearer.as_bytes())
                .map_err(|e| format!("Could not protect the existing gateway credential: {e}"))?;
            journal.credential_digest = Some(secret_digest(bearer.as_bytes()));
        } else if provider_key(current) != Some(credential_ref(&path)?.as_str()) {
            journal.credential_digest = None;
        } else if journal.credential_digest.is_none() {
            journal.credential_digest = existing_secret(&path).map(|secret| secret_digest(secret.as_bytes()));
        }
        journal.key_label = if id.is_empty() {
            String::new()
        } else {
            gateway
                .keys()
                .ok()
                .and_then(|keys| keys.keys.into_iter().find(|key| key.id == id))
                .map(|key| key.label)
                .unwrap_or_else(|| {
                    if journal.created && journal.key_id.as_deref() == Some(id.as_str()) {
                        SHARED_KEY.into()
                    } else {
                        String::new()
                    }
                })
        };
        journal.created &= journal.key_id.as_deref() == Some(id.as_str());
        journal.key_id = (!id.is_empty()).then_some(id.clone());
        return finish_connection(draft, schema, provider, id, &path, journal);
    }
    let listed = gateway.keys().map_err(|e| e.message)?;
    let mut named = listed.keys.iter().filter(|k| k.label == SHARED_KEY && k.live);
    let existing = named.next();
    if named.next().is_some() {
        return Err("Several live keys are named opencode. Review them on Keys before connecting.".into());
    }
    let secret = if !supplied.is_empty() { Some(supplied) } else { existing_secret(&path) };
    let repeated = existing.is_some();
    let secret = if let Some(key) = existing {
        if !permits(key, &scope) {
            return Err(format!("The existing opencode key ({}) is expired or lacks the selected models or chat scope. Review its limits on Keys.",key.id).into());
        }
        let secret = secret.filter(|s| key_id(s.trim()) == Some(key.id.as_str())).ok_or_else(|| ConnectFailure {
            message: format!("Enter the existing opencode key ({}) to reuse it.", key.id),
            key_id: Some(key.id.clone()),
            recovery: None,
        })?;
        secret
    } else {
        if !supplied_secret_is_empty(&secret) {
            return Err("The supplied credential does not match an active opencode key on this gateway.".into());
        }
        if journal.creating && journal.key_id.is_none() {
            return Err(
                "A previous key creation did not return a record. Review the gateway’s Keys before trying again."
                    .into(),
            );
        }
        if !safe_file(&path).map_err(|e| e.to_string())? {
            super::document::write_private_atomic(&path, b"")
                .map_err(|e| format!("Could not reserve the protected credential file: {e}"))?;
        }
        verify_runtime_file_reference(draft.paths(), &path)?;
        journal.creating = true;
        journal.connected = false;
        save_journal(&journal)?;
        let made = gateway
            .create_key(&NewKey {
                label: SHARED_KEY.into(),
                claude_mode: Default::default(),
                expires_days: Some(request.days),
                max_runs: Some(request.runs),
                models: Some(scope.clone()),
                routes: Some(vec!["chat".into()]),
            })
            .map_err(|e| format!("The key result is uncertain: {}. Review Keys before retrying.", e.message))?;
        Zeroizing::new(made.key)
    };
    let id = key_id(secret.trim()).ok_or("The gateway returned an invalid named key.")?.to_owned();
    journal.record_key(&id, repeated);
    journal.key_id = Some(id.clone());
    journal.creating = false;
    journal.credential_digest = Some(secret_digest(secret.trim().as_bytes()));
    save_journal(&journal).map_err(|message| ConnectFailure {
        message,
        key_id: Some(id.clone()),
        recovery: Some(Zeroizing::new(secret.to_string())),
    })?;
    if repeated {
        verify_runtime_file_reference(draft.paths(), &path)?;
        check_key_models(request, &scope, &id, secret.trim())?;
    }
    if let Err(error) = super::document::write_private_atomic(&path, secret.trim().as_bytes()) {
        return Err(ConnectFailure {
            message: format!("Key {id} is active, but its protected credential could not be saved: {error}"),
            key_id: Some(id),
            recovery: Some(secret),
        });
    }
    if !repeated {
        check_key_models(request, &scope, &id, secret.trim())?;
    }
    finish_connection(draft, schema, provider, id, &path, journal)
}

fn finish_connection(
    mut draft: LocalDraft,
    schema: &ConfigSchema,
    provider: String,
    id: String,
    path: &Path,
    mut journal: ConnectionReceipt,
) -> Result<(LocalDraft, ConnectOutcome), ConnectFailure> {
    let was_changed = draft.is_changed(super::LocalFile::OpenCode);
    let previous_revision = snapshot_revisions(&draft)[0].clone();
    let report = draft.save(schema).map_err(|e| ConnectFailure {
        message: e.to_string(),
        key_id: Some(id.clone()),
        recovery: None,
    })?;
    if !journal.connected {
        journal.baseline = report.opencode.as_ref().and_then(|file| file.backup.clone());
        journal.baseline_revision = journal.baseline.as_ref().map(|_| previous_revision);
        journal.restore_provider = was_changed;
    }
    journal.revisions = snapshot_revisions(&draft);
    journal.connected = true;
    write_receipt(path, &journal).map_err(|message| ConnectFailure {
        message,
        key_id: Some(id.clone()),
        recovery: None,
    })?;
    Ok((draft, ConnectOutcome { provider, key_id: id, report, reused: !journal.created, receipt: Box::new(journal) }))
}

fn check_destination(paths: &LocalPaths, path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("The credential destination has no parent folder.")?;
    fs::create_dir_all(parent).map_err(|e| format!("Could not prepare the protected credential folder: {e}"))?;
    let destination = fs::canonicalize(parent).map_err(|e| format!("Could not verify the credential folder: {e}"))?;
    if let Some(source) = paths.opencode.parent().and_then(|dir| fs::canonicalize(dir).ok()) {
        if destination.starts_with(source) {
            return Err("The credential destination resolves inside the OpenCode configuration folder.".into());
        }
    }
    safe_file(path).map_err(|e| format!("Could not verify the credential destination: {e}"))?;
    Ok(())
}

fn read_receipt(path: &Path) -> Result<Option<ConnectionReceipt>, String> {
    let journal = path.with_extension("json");
    if !safe_file(&journal).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let bytes = fs::read(journal).map_err(|e| format!("Could not read the connection receipt: {e}"))?;
    serde_json::from_slice(&bytes).map(Some).map_err(|_| "The connection recovery receipt could not be read.".into())
}

fn write_receipt(path: &Path, receipt: &ConnectionReceipt) -> Result<(), String> {
    let bytes = serde_json::to_vec(receipt).map_err(|_| "Could not encode the connection receipt.")?;
    super::document::write_private_atomic(&path.with_extension("json"), &bytes)
        .map_err(|e| format!("Could not save the connection receipt: {e}"))
}

fn secret_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl ConnectionReceipt {
    fn record_key(&mut self, id: &str, reused: bool) {
        self.created = !reused || self.created && self.key_id.as_deref() == Some(id);
        self.key_id = Some(id.into());
    }
}

pub fn saved_connection(paths: &LocalPaths, identity: &str) -> Option<ConnectionReceipt> {
    let root = paths.local_appdata();
    if !root.is_absolute() {
        return None;
    }
    let mut receipts: Vec<_> = fs::read_dir(root.join("ModelGateway/credentials"))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| read_receipt(&entry.path()).ok().flatten())
        .filter(|receipt| {
            receipt.gateway == identity
                && receipt.config_path == paths.opencode
                && (receipt.connected || receipt.created)
        })
        .collect();
    receipts.sort_by_key(|receipt| {
        (!receipt.revocation_pending, receipt.undo_target_revision.is_none(), !receipt.created, !receipt.connected)
    });
    receipts.into_iter().next()
}

fn snapshot_revisions(draft: &LocalDraft) -> [String; 2] {
    [super::LocalFile::OpenCode, super::LocalFile::Workers]
        .map(|file| draft.snapshot(file).map(|snapshot| snapshot.revision.clone()).unwrap_or_default())
}

pub fn review_connection_undo(draft: &mut LocalDraft, receipt: &ConnectionReceipt) -> Result<(), String> {
    stage_receipt_undo(draft, receipt).map(|_| ())
}

type PriorCredential = (PathBuf, Zeroizing<String>);

fn stage_receipt_undo(draft: &mut LocalDraft, receipt: &ConnectionReceipt) -> Result<Option<PriorCredential>, String> {
    if receipt.revocation_pending || !receipt.connected || !receipt.restore_provider {
        return Ok(None);
    }
    let revisions = snapshot_revisions(draft);
    if receipt.undo_target_revision.as_deref() == Some(revisions[0].as_str()) && revisions[1] == receipt.revisions[1] {
        // A previous attempt committed the reviewed restore before it could record revocation.
        return Ok(None);
    }
    if revisions != receipt.revisions {
        return Err("The local configuration changed after connecting. Review the provider and its dependants before undoing it.".into());
    }
    let mut previous = match &receipt.baseline {
        Some(path) => {
            if path.parent() != draft.paths().opencode.parent() || !safe_file(path).map_err(|e| e.to_string())? {
                return Err("The backup of the provider baseline could not be verified.".into());
            }
            let raw = Zeroizing::new(fs::read_to_string(path).map_err(|_| "Could not read the provider baseline.")?);
            if receipt.baseline_revision.as_ref().is_some_and(|hash| *hash != secret_digest(raw.as_bytes())) {
                return Err("The provider backup changed after the connection was saved.".into());
            }
            super::decode_jsonc(&raw)?["providers"].get(&receipt.provider).cloned()
        }
        None => None,
    };
    let prior = if let Some(provider) = &mut previous {
        restore_literal_reference(draft.paths(), receipt, provider)?
    } else {
        None
    };
    let field = super::field_pointer("/providers", &receipt.provider);
    match previous {
        Some(old) => draft.set_schema_field(&field, old),
        None => draft.remove_schema_field(&field),
    }?;
    Ok(prior)
}

fn restore_literal_reference(
    paths: &LocalPaths,
    receipt: &ConnectionReceipt,
    provider: &mut Value,
) -> Result<Option<PriorCredential>, String> {
    let Some(key) = provider_key(provider).map(str::trim).filter(|key| key.starts_with("kweb_")) else {
        return Ok(None);
    };
    let path = credential_path(paths, &receipt.endpoint)?;
    let digest = secret_digest(key.as_bytes());
    let (path, prior) = if !receipt.created && receipt.credential_digest.as_deref() == Some(digest.as_str()) {
        (path, None)
    } else {
        let recovered = path.with_file_name(format!(
            "{}-previous.key",
            path.file_stem().and_then(|name| name.to_str()).ok_or("Invalid credential destination.")?
        ));
        (recovered.clone(), Some((recovered, Zeroizing::new(key.to_owned()))))
    };
    super::set_path(provider, &["apiKey"], None);
    super::set_path(provider, &["settings", "apiKey"], Some(json!(credential_ref(&path)?)));
    Ok(prior)
}

fn delete_matching_credential(path: &Path, receipt: &ConnectionReceipt) -> Result<(), String> {
    if let Some(digest) = receipt.credential_digest.as_deref() {
        remove_credential_if_identical(path, digest)
            .map_err(|e| format!("Could not remove the revoked credential: {e}"))?;
    }
    Ok(())
}

#[cfg(windows)]
fn remove_credential_if_identical(path: &Path, digest: &str) -> io::Result<()> {
    use std::{
        io::Read,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
    };
    use windows_sys::Win32::{
        Foundation::GENERIC_READ,
        Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        },
    };
    // Keep the same handle from the digest check through deletion, excluding
    // writers and renames for that entire interval.
    let file = match fs::OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(());
    }
    let mut contents = Zeroizing::new(Vec::new());
    (&file).take(1025).read_to_end(&mut contents)?;
    if secret_digest(&contents) == digest {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: The file handle is live and the buffer points to an initialized
        // FILE_DISPOSITION_INFO with the matching buffer size.
        let success = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&disposition).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn remove_credential_if_identical(path: &Path, digest: &str) -> io::Result<()> {
    if existing_secret(path).is_some_and(|secret| secret_digest(secret.as_bytes()) == digest) {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn undo_connection(
    mut draft: LocalDraft,
    schema: &ConfigSchema,
    gateway: &Gateway,
    receipt: ConnectionReceipt,
) -> Result<(LocalDraft, Option<String>), String> {
    let _guard = CONNECT.try_lock().map_err(|_| "A gateway connection is already in progress.")?;
    if receipt.gateway != gateway_identity(&gateway.location()) {
        return Err("Connect to the gateway recorded in the receipt before undoing the connection.".into());
    }
    let path = credential_path(draft.paths(), &receipt.endpoint)?;
    let mut current = read_receipt(&path)?.ok_or("The connection receipt is missing.")?;
    if current.gateway != receipt.gateway
        || current.key_id != receipt.key_id
        || current.revocation_pending != receipt.revocation_pending
        || current.undo_target_revision != receipt.undo_target_revision
        || current.revisions != receipt.revisions
        || current.config_path != draft.paths().opencode
    {
        return Err("The connection receipt changed. Review the connection again.".into());
    }
    if draft.changed_on_disk()? {
        return Err("A local file changed on disk. Reload and inspect the connection before undoing it.".into());
    }
    let prior = stage_receipt_undo(&mut draft, &current)?;
    if !current.revocation_pending {
        if current.created && draft.is_changed(super::LocalFile::OpenCode) {
            current.undo_target_revision =
                Some(draft.planned_opencode_revision(schema).map_err(|error| error.to_string())?);
            write_receipt(&path, &current)?;
        }
        if let Some((file, secret)) = prior {
            check_destination(draft.paths(), &file)?;
            if existing_secret(&file).is_some_and(|existing| *existing != *secret) {
                return Err("An earlier provider credential already exists at the recovery destination with different contents.".into());
            }
            super::document::write_private_atomic(&file, secret.as_bytes())
                .map_err(|error| format!("Could not restore the protected provider credential: {error}"))?;
        }
        draft.save(schema).map_err(|error| error.to_string())?;
    }
    if let Some(id) = current.key_id.as_deref().filter(|_| current.created) {
        current.revocation_pending = true;
        write_receipt(&path, &current)?;
        let revoke = gateway.keys().map_err(|error| error.message).and_then(|list| {
            match list.keys.iter().find(|key| key.id == id) {
                Some(key) if key.live && key.label == current.key_label => {
                    gateway.revoke_key(id, true).map(|_| ()).map_err(|error| error.message)
                }
                Some(key) if key.live => Err("The gateway key label changed.".into()),
                _ => Ok(()),
            }
        });
        if let Err(error) = revoke {
            return Ok((draft, Some(error)));
        }
        if let Err(error) = delete_matching_credential(&path, &current) {
            return Ok((draft, Some(error)));
        }
    }
    fs::remove_file(path.with_extension("json"))
        .map_err(|e| format!("Could not remove the completed connection receipt: {e}"))?;
    Ok((draft, None))
}

pub fn rotate_gateway_key(
    gateway: &Gateway,
    name: &str,
    days: Option<u64>,
    plan: Option<&str>,
) -> Result<model_gateway::panel::MadeKey, model_gateway::panel::Error> {
    let _guard = CONNECT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut made = gateway.rotate_key_planned(name, days, plan)?;
    if made.label == SHARED_KEY {
        let paths = LocalPaths::resolve();
        let identity = gateway_identity(&gateway.location());
        match update_rotated_credential(&paths, &identity, name, &made.key) {
            Ok(true) => made.note.push_str(" The managed credential file was updated."),
            Ok(false) => {}
            Err(error) => made.note.push_str(&format!(" {error}")),
        }
    }
    Ok(made)
}

fn update_rotated_credential(paths: &LocalPaths, identity: &str, old: &str, new: &str) -> Result<bool, String> {
    let mut binding = saved_connection(paths, identity)
        .filter(|r| r.key_id.as_deref() == Some(old) && !r.revocation_pending && r.credential_digest.is_some());
    let path = if let Some(receipt) = &binding {
        Some(credential_path(paths, &receipt.endpoint)?)
    } else {
        // Earlier versions recorded only the key ID. Verify the saved provider
        // references the managed file for the same endpoint before updating it.
        let config = super::config_read(paths, super::LocalFile::OpenCode)?;
        let config = super::decode_jsonc(&config.raw)?;
        let found = super::config::entries(&config["providers"]).find_map(|(_, provider)| {
            let endpoint = provider["settings"]["baseURL"].as_str()?;
            let path = credential_path(paths, endpoint).ok()?;
            if provider_key(provider) != Some(credential_ref(&path).ok()?.as_str()) {
                return None;
            }
            let receipt = read_receipt(&path).ok().flatten()?;
            if receipt.key_id.as_deref() != Some(old)
                || !receipt.gateway.is_empty() && receipt.gateway != identity
                || receipt.revocation_pending
            {
                return None;
            }
            binding = Some(receipt);
            Some(path)
        });
        found
    };
    let Some(path) = path else {
        return Ok(false);
    };
    let unchanged = |error: String| format!("The managed credential file was not updated. {error}");
    check_destination(paths, &path).map_err(unchanged)?;
    let Some(receipt) = &mut binding else {
        return Ok(false);
    };
    replace_rotated_secret(&path, receipt, old, new, super::document::write_private_atomic).map_err(unchanged)?;
    write_receipt(&path, receipt)
        .map_err(|error| format!("The credential file was updated, but its receipt was not. {error}"))?;
    Ok(true)
}

fn replace_rotated_secret(
    path: &Path,
    receipt: &mut ConnectionReceipt,
    old: &str,
    new: &str,
    write: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
) -> Result<(), String> {
    let current = existing_secret(path).ok_or("The managed credential is missing or unreadable.")?;
    if key_id(current.trim()) != Some(old)
        || receipt.credential_digest.as_ref().is_some_and(|hash| *hash != secret_digest(current.as_bytes()))
    {
        return Err("The managed credential changed on disk.".into());
    }
    let id = key_id(new).ok_or("The rotated credential did not have the expected format.")?;
    write(path, new.as_bytes()).map_err(|e| format!("Could not write the protected credential: {e}"))?;
    receipt.key_id = Some(id.into());
    receipt.credential_digest = Some(secret_digest(new.as_bytes()));
    Ok(())
}

fn check_key_models(request: &ConnectRequest, scope: &[String], id: &str, secret: &str) -> Result<(), ConnectFailure> {
    let fail = |message| ConnectFailure { message, key_id: (!id.is_empty()).then(|| id.into()), recovery: None };
    let listing = gateway_listing(&request.endpoint, secret).map_err(fail)?;
    if scope.iter().any(|m| !listing.contains(m)) {
        return Err(fail("The authenticated gateway did not list every selected model.".into()));
    }
    Ok(())
}

fn supplied_secret_is_empty(secret: &Option<Zeroizing<String>>) -> bool {
    secret.as_ref().is_none_or(|v| v.trim().is_empty())
}

/// Asks the installed parser to expand a disposable credential reference in an isolated profile.
fn verify_runtime_file_reference(paths: &LocalPaths, destination: &Path) -> Result<(), String> {
    use std::process::Command;
    let exe = super::opencode_program(paths).ok_or("Install OpenCode before connecting the gateway.")?;
    let parent = destination.parent().ok_or("No credential parent folder.")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let probe = tempfile::Builder::new().prefix("reference-test-").tempdir_in(parent).map_err(|e| e.to_string())?;
    let key = probe.path().join("probe.key");
    const MARKER: &str = "model-gateway-reference-probe";
    super::document::write_private_atomic(&key, MARKER.as_bytes()).map_err(|e| e.to_string())?;
    let config = probe.path().join("opencode.json");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let endpoint = format!("http://{}/v1", listener.local_addr().map_err(|e| e.to_string())?);
    let mut provider = super::new_backend("Probe", &endpoint, Some(&credential_ref(&key)?));
    provider["models"]["probe"] = json!({"name":"Probe","limit":{"context":16384,"output":1024}});
    let value = json!({"providers":{"probe":provider}});
    fs::write(&config, value.to_string()).map_err(|e| e.to_string())?;
    let command = || {
        let mut command = Command::new(&exe);
        command.current_dir(probe.path());
        for var in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "OPENCODE_CONFIG_DIR",
        ] {
            command.env(var, probe.path());
        }
        command
            .env("OPENCODE_CONFIG", &config)
            .env("OPENCODE_DISABLE_AUTOUPDATE", "true")
            .env("OPENCODE_DISABLE_LSP_DOWNLOAD", "true")
            .env("OPENCODE_DISABLE_MODELS_FETCH", "true")
            .env("OPENCODE_SERVICE_FILE", probe.path().join("service.json"))
            .env("OPENCODE_DB", probe.path().join("probe.db"))
            .env("PWD", probe.path())
            .env_remove("OPENCODE_CONFIG_CONTENT")
            .env_remove("OPENCODE_PASSWORD")
            .env_remove("OPENCODE_SESSION_ID")
            .env_remove("OPENCODE_SERVER_PASSWORD")
            .env_remove("OPENCODE_SERVER_URL");
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if ["_API_KEY", "_AUTH_TOKEN", "_ACCESS_TOKEN"].iter().any(|suffix| name.ends_with(suffix)) {
                command.env_remove(key);
            }
        }
        command
    };
    let verified =
        opencode_cli::run(command(), &["debug", "config"], Duration::from_secs(5)).ok().is_some_and(|output| {
            serde_json::from_str::<serde_json::Value>(&output).ok().is_some_and(|config| {
                config["providers"]["probe"]["settings"]["apiKey"] == MARKER
                    || config["provider"]["probe"]["options"]["apiKey"] == MARKER
            })
        });
    if !verified && !probe_bearer(listener, command(), MARKER) {
        return Err("Secure key references could not be verified for this OpenCode version.".into());
    }
    Ok(())
}

/// Native builds without `debug config` can demonstrate substitution against a loopback-only
/// fixture. The request starts a standalone session with a synthetic key and no user config.
fn probe_bearer(listener: std::net::TcpListener, command: std::process::Command, marker: &str) -> bool {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        sync::atomic::{AtomicBool, Ordering},
        time::Instant,
    };
    let confirmed = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let timeout = Duration::from_secs(12);
    let expected = format!("Bearer {marker}");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + timeout;
            while !finished.load(Ordering::Acquire) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stream.set_nonblocking(false).is_err()
                            || stream.set_read_timeout(Some(Duration::from_secs(1))).is_err()
                        {
                            continue;
                        }
                        let mut reader = BufReader::new(&stream).take(16 * 1024);
                        let mut line = String::new();
                        let mut found = false;
                        while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                            found |= line.split_once(':').is_some_and(|(name, value)| {
                                name.eq_ignore_ascii_case("authorization") && value.trim() == expected
                            });
                            line.clear();
                        }
                        let _ = stream
                            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        if found {
                            confirmed.store(true, Ordering::Release);
                            return;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => return,
                }
            }
        });
        let _ = opencode_cli::run_prompt(
            command,
            "probe/probe",
            &["--standalone", "--format", "json"],
            "Reply with exactly OK.",
            timeout,
            || confirmed.load(Ordering::Acquire),
        );
        finished.store(true, Ordering::Release);
    });
    confirmed.load(Ordering::Acquire)
}

pub fn reusable_provider_secret(
    draft: &LocalDraft,
    request: &ConnectRequest,
    expected: &str,
) -> Option<Zeroizing<String>> {
    let mut preview = draft.clone();
    let provider = stage_connection(&mut preview, request).ok()?.id;
    let key = draft.opencode()["providers"][provider]["settings"]["apiKey"].as_str()?;
    super::discovery::resolve_provider_origin_key(&request.endpoint, key)
        .ok()
        .filter(|s| key_id(s.trim()) == Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_for_fixture(folder: &Path) -> LocalPaths {
        LocalPaths::from_env(folder.join("home"), |name| {
            (name == "LOCALAPPDATA").then(|| folder.join("local").into_os_string())
        })
    }

    fn request() -> ConnectRequest {
        ConnectRequest {
            endpoint: "http://127.0.0.1:18090/v1".into(),
            provider_id: None,
            provider_name: "Home gateway".into(),
            models: vec!["gpt-6.2-sol".into()],
            runs: 2,
            days: 90,
            replace_credential: false,
            approved_origin: None,
        }
    }

    #[test]
    fn adoption_keeps_current_credential_and_replacement_includes_effective_references() {
        let folder = tempfile::tempdir().unwrap();
        let mut draft = LocalDraft::open(paths_for_fixture(folder.path())).unwrap();
        *draft.opencode_mut() = json!({
            "model":"local/sonnet", "small_model":"local/haiku",
            "providers":{"local":{
                "settings":{"baseURL":request().endpoint,"apiKey":"{env:FIXTURE_KEY}"},
                "models":{"my-opus":{"modelID":"opus"}}
            }},
            "agents":{"review":{"model":"local/my-opus"}}
        });
        *draft.workers_mut() = json!({"workers":{
            "inherited":{"runs":"opencode","agent":"review"},
            "explicit":{"runs":"opencode","agent":"review","model":"local/fable"}
        }});
        let mut request = request();
        assert!(keeps_provider_key(&draft, &request));
        let mut adopted = draft.clone();
        assert_eq!(stage_connection(&mut adopted, &request).unwrap().id, "local");
        assert_eq!(adopted.opencode()["providers"]["local"]["settings"]["apiKey"], "{env:FIXTURE_KEY}");
        assert_eq!(connection_scope(&draft, &request).0, ["gpt-6.2-sol"]);
        request.replace_credential = true;
        let (models, refs) = connection_scope(&draft, &request);
        assert_eq!(models, ["fable", "gpt-6.2-sol", "haiku", "opus", "sonnet"]);
        let names: Vec<_> = refs.iter().map(|r| r.owner.as_str()).collect();
        assert_eq!(
            names,
            ["OpenCode model", "OpenCode small_model", "Agent review", "Worker explicit override", "Worker inherited"]
        );
    }

    #[test]
    fn adoption_preserves_header_only_credentials() {
        let folder = tempfile::tempdir().unwrap();
        let mut draft = LocalDraft::open(paths_for_fixture(folder.path())).unwrap();
        let request = request();
        let provider = super::super::new_backend("Existing", &request.endpoint, None);
        draft.opencode_mut()["providers"] = json!({"local":provider});
        draft.opencode_mut()["providers"]["local"]["headers"]["X-Api-Key"] = json!("{env:FIXTURE_KEY}");
        assert!(keeps_provider_key(&draft, &request));
        stage_connection(&mut draft, &request).unwrap();
        let provider = &draft.opencode()["providers"]["local"];
        assert_eq!(provider["headers"]["X-Api-Key"], "{env:FIXTURE_KEY}");
        assert!(provider["settings"]["apiKey"].is_null());
    }

    #[test]
    fn bearer_origin_requires_the_ssh_host_and_port_or_review() {
        let listen = "http://0.0.0.0:18090/v1";
        for endpoint in
            ["http://fixture.example:18091/v1", "https://fixture.example:18090/v1", "http://127.0.0.1:18090/v1"]
        {
            assert!(requires_origin_approval(endpoint, listen, Some("owner@fixture.example")));
        }
        assert!(!requires_origin_approval("http://fixture.example:18090/v1", listen, Some("owner@fixture.example")));
        assert!(requires_origin_approval(
            "http://different.example:18090/v1",
            "http://different.example:18090/v1",
            Some("owner@fixture.example")
        ));
    }

    #[test]
    fn connection_receipt_survives_retry_and_revocation_only_removes_identical_bytes() {
        let folder = tempfile::tempdir().unwrap();
        let paths = paths_for_fixture(folder.path());
        let endpoint = request().endpoint;
        let path = credential_path(&paths, &endpoint).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let secret = format!("kweb_81234567_{}", "a".repeat(64));
        let mut receipt = ConnectionReceipt {
            gateway: "fixture | default keys".into(),
            endpoint: endpoint.clone(),
            key_label: SHARED_KEY.into(),
            provider: "local".into(),
            config_path: paths.opencode.clone(),
            credential_digest: Some(secret_digest(secret.as_bytes())),
            ..Default::default()
        };
        receipt.record_key("81234567", false);
        write_receipt(&path, &receipt).unwrap();
        let mut reopened = saved_connection(&paths, &receipt.gateway).unwrap();
        reopened.record_key("81234567", true);
        assert!(reopened.created);
        reopened.revocation_pending = true;
        write_receipt(&path, &reopened).unwrap();
        let reloaded = saved_connection(&paths, &receipt.gateway).unwrap();
        assert!(reloaded.revocation_pending);
        assert_eq!(reloaded.key_label, SHARED_KEY);
        assert!(!fs::read_to_string(path.with_extension("json")).unwrap().contains(&secret));
        assert!(check_managed_origin("http://127.0.0.1:18091/v1", &path).is_err());
        assert!(check_managed_origin(&endpoint, &path).is_ok());
        fs::write(&path, format!("{secret}\n")).unwrap();
        delete_matching_credential(&path, &reloaded).unwrap();
        assert!(path.exists());
        fs::write(&path, secret).unwrap();
        delete_matching_credential(&path, &reloaded).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn persisted_provider_baseline_restores_a_reference_without_reinstating_a_literal_key() {
        let folder = tempfile::tempdir().unwrap();
        let paths = paths_for_fixture(folder.path());
        fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
        let endpoint = request().endpoint;
        let credential = credential_path(&paths, &endpoint).unwrap();
        let baseline = paths.opencode.with_extension("backup");
        let old = format!("kweb_81234567_{}", "a".repeat(64));
        let before = super::super::new_backend("Existing", &endpoint, Some(&old));
        fs::write(&baseline, json!({"providers":{"local":before}}).to_string()).unwrap();
        let connected = super::super::new_backend("Updated", &endpoint, Some(&credential_ref(&credential).unwrap()));
        fs::write(&paths.opencode, json!({"providers":{"local":connected}}).to_string()).unwrap();
        let mut draft = LocalDraft::open(paths.clone()).unwrap();
        let receipt = ConnectionReceipt {
            created: true,
            connected: true,
            restore_provider: true,
            endpoint,
            provider: "local".into(),
            baseline: Some(baseline),
            revisions: snapshot_revisions(&draft),
            ..Default::default()
        };
        let (recovery, secret) = stage_receipt_undo(&mut draft, &receipt).unwrap().unwrap();
        assert_ne!(recovery, credential);
        assert_eq!(*secret, old);
        let restored = &draft.opencode()["providers"]["local"];
        assert_eq!(restored["name"], "Existing");
        assert_eq!(restored["settings"]["apiKey"], credential_ref(&recovery).unwrap());
        assert!(draft.preflight(&ConfigSchema::bundled().unwrap()).is_ok());
        assert!(check_managed_origin("http://127.0.0.1:18091/v1", &recovery).is_err());
    }

    #[test]
    fn undo_resumes_after_a_restart_between_the_provider_save_and_revocation() {
        let _serial = super::super::document::SAVE_TEST.lock().unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let paths = paths_for_fixture(fixture.path());
        let endpoint = request().endpoint;
        let path = credential_path(&paths, &endpoint).unwrap();
        fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
        let baseline = paths.opencode.with_extension("backup");
        let before = json!({"providers":{"local":super::super::new_backend("Existing", &endpoint, None)}});
        fs::write(&baseline, before.to_string()).unwrap();
        let connected = json!({"providers":{"local":super::super::new_backend("Connected", &endpoint, Some(&credential_ref(&path).unwrap()))}});
        fs::write(&paths.opencode, connected.to_string()).unwrap();
        let mut draft = LocalDraft::open(paths.clone()).unwrap();
        let schema = ConfigSchema::bundled().unwrap();
        let mut receipt = ConnectionReceipt {
            gateway: "fixture | default keys".into(),
            key_id: Some("81234567".into()),
            created: true,
            connected: true,
            restore_provider: true,
            endpoint,
            provider: "local".into(),
            config_path: paths.opencode.clone(),
            baseline: Some(baseline.clone()),
            baseline_revision: Some(secret_digest(before.to_string().as_bytes())),
            revisions: snapshot_revisions(&draft),
            ..Default::default()
        };
        review_connection_undo(&mut draft, &receipt).unwrap();
        receipt.undo_target_revision = Some(draft.planned_opencode_revision(&schema).unwrap());
        write_receipt(&path, &receipt).unwrap();
        draft.save(&schema).unwrap();
        let mut reopened = LocalDraft::open(paths.clone()).unwrap();
        let receipt = saved_connection(&paths, &receipt.gateway).unwrap();
        review_connection_undo(&mut reopened, &receipt).unwrap();
        assert!(!reopened.is_changed(super::super::LocalFile::OpenCode));
        assert_eq!(reopened.opencode()["providers"]["local"]["name"], "Existing");
        fs::write(&paths.opencode, connected.to_string()).unwrap();
        fs::write(&baseline, "{}").unwrap();
        let mut stale = LocalDraft::open(paths).unwrap();
        assert!(review_connection_undo(&mut stale, &receipt).unwrap_err().contains("backup changed"));
    }

    #[test]
    fn rotation_replaces_managed_content_atomically_and_preserves_new_key_on_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fixture.key");
        let old = format!("kweb_81234567_{}", "a".repeat(64));
        let new = format!("kweb_91234567_{}", "b".repeat(64));
        fs::write(&file, &old).unwrap();
        let mut receipt = ConnectionReceipt {
            key_id: Some("81234567".into()),
            credential_digest: Some(secret_digest(old.as_bytes())),
            ..Default::default()
        };
        let error = replace_rotated_secret(&file, &mut receipt, "81234567", &new, |_, _| {
            Err(io::Error::other("fixture write failure"))
        })
        .unwrap_err();
        assert!(error.contains("fixture write failure"));
        assert_eq!(fs::read_to_string(&file).unwrap(), old);
        assert_eq!(receipt.key_id.as_deref(), Some("81234567"));
        replace_rotated_secret(&file, &mut receipt, "81234567", &new, super::super::document::write_private_atomic)
            .unwrap();
        assert_eq!(receipt.key_id.as_deref(), Some("91234567"));
        assert_eq!(fs::read_to_string(file).unwrap(), new);
    }
    #[test]
    fn adopting_a_provider_stages_the_shared_reference_and_known_limits() {
        let folder = tempfile::tempdir().unwrap();
        let paths = LocalPaths::from_env(folder.path().join("home"), |name| {
            (name == "LOCALAPPDATA").then(|| folder.path().join("local").into_os_string())
        });
        let mut draft = LocalDraft::open(paths).unwrap();
        draft.opencode_mut()["providers"] = json!({"local":super::super::new_backend("Existing","http://127.0.0.1:18090/v1/",Some("{env:EXISTING_KEY}"))});
        let requested = ConnectRequest {
            endpoint: "http://127.0.0.1:18090/v1".into(),
            provider_id: None,
            provider_name: "Home gateway".into(),
            models: vec!["gpt-6.2-sol".into()],
            runs: 2,
            days: 90,
            replace_credential: true,
            approved_origin: None,
        };
        let report = stage_connection(&mut draft, &requested).unwrap();
        assert!(report.adopted);
        assert_eq!(report.id, "local");
        let provider = &draft.opencode()["providers"]["local"];
        assert_eq!(provider["models"]["gpt-6.2-sol"]["limit"], json!({"context":500000,"output":128000}));
        assert!(provider["settings"]["apiKey"].as_str().unwrap().contains("/ModelGateway/credentials/opencode-"));
        assert!(draft.opencode()["providers"].get("home-gateway").is_none());
    }
    #[test]
    fn discovery_paginates_at_the_reviewed_origin() {
        let mut n = 0;
        let models = gateway_listing_with("http://127.0.0.1:8000/v1", "fixture-key", |url, headers| {
            assert!(url.starts_with("http://127.0.0.1:8000/v1/models?"));
            assert_eq!(headers["Authorization"], "Bearer fixture-key");
            n += 1;
            let body = if n == 1 {
                r#"{"data":[{"id":"sonnet"}],"has_more":true,"last_id":"sonnet"}"#
            } else {
                assert!(url.ends_with("after_id=sonnet"));
                r#"{"data":[{"id":"gpt-6.2-sol"}],"has_more":false}"#
            };
            Ok(super::super::HttpReply { status: 200, body: body.into() })
        })
        .unwrap();
        assert_eq!(models, BTreeSet::from(["sonnet".into(), "gpt-6.2-sol".into()]));
    }
}
