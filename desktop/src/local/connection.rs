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
}

#[derive(Serialize, Deserialize, Default)]
struct Journal {
    key_id: Option<String>,
    creating: bool,
    connected: bool,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    models: Vec<String>,
}

pub struct ConnectOutcome {
    pub provider: String,
    pub key_id: String,
    pub report: SaveReport,
    pub reused: bool,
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

pub fn credential_path(paths: &LocalPaths, endpoint: &str) -> Result<PathBuf, String> {
    let endpoint = connect_endpoint(endpoint)?;
    let digest = format!("{:x}", Sha256::digest(endpoint.as_str().trim_end_matches('/').as_bytes()));
    let root = paths.local_appdata();
    if !root.is_absolute() {
        return Err("LOCALAPPDATA must be an absolute folder for managed credentials.".into());
    }
    let dir = root.join("ModelGateway").join("credentials");
    if paths.opencode.parent().is_some_and(|parent| dir.starts_with(parent)) {
        return Err("The credential destination must be outside the OpenCode configuration folder.".into());
    }
    Ok(dir.join(format!("opencode-{}.key", &digest[..16])))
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
    super::set_path(&mut config["providers"][&report.id], &["settings", "apiKey"], Some(json!(reference)));
    for id in &models {
        let m = &config["providers"][&report.id]["models"][*id];
        if m["modelID"].as_str().is_some_and(|server| server != *id) {
            return Err(format!("The configured alias {id} sends a different server model. Review its Server model ID before connecting."));
        }
    }
    Ok(report)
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
    mut get: impl FnMut(&str, &BTreeMap<String, String>) -> Result<super::HttpReply, String>,
) -> Result<BTreeSet<String>, String> {
    let mut url = connect_endpoint(endpoint)?;
    let path = format!("{}/models", url.path());
    url.set_path(&path);
    let headers = BTreeMap::from([("Authorization".into(), format!("Bearer {}", secret.trim()))]);
    let mut ids = BTreeSet::new();
    let mut cursor = None::<String>;
    for _ in 0..64 {
        url.set_query(None);
        url.query_pairs_mut().append_pair("limit", "100");
        if let Some(after) = &cursor {
            url.query_pairs_mut().append_pair("after_id", after);
        }
        let reply = get(url.as_str(), &headers)?;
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
    let provider = stage_connection(&mut draft, request)?.id;
    draft.preflight(schema).map_err(|e| e.to_string())?;
    let path = credential_path(draft.paths(), &request.endpoint)?;
    check_destination(draft.paths(), &path)?;
    let journal_path = path.with_extension("json");
    // Establish the destination and its current-user ACL before recording any remote key.
    let mut journal = if safe_file(&journal_path).map_err(|e| e.to_string())? {
        let bytes = fs::read(&journal_path).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|_| "The connection recovery journal could not be read.")?
    } else {
        Journal::default()
    };
    journal.provider = provider.clone();
    journal.models = request.models.clone();
    let save_journal = |journal: &Journal| {
        let bytes = serde_json::to_vec(journal).map_err(|_| "Could not prepare the connection journal.")?;
        super::document::write_private_atomic(&journal_path, &bytes)
            .map_err(|e| format!("Could not save the connection journal: {e}"))
    };
    let listed = gateway.keys().map_err(|e| e.message)?;
    let mut named = listed.keys.iter().filter(|k| k.label == SHARED_KEY && k.live);
    let existing = named.next();
    if named.next().is_some() {
        return Err("Several live keys are named opencode. Review them on Keys before connecting.".into());
    }
    let secret = if !supplied.is_empty() { Some(supplied) } else { existing_secret(&path) };
    let repeated = existing.is_some();
    let secret = if let Some(key) = existing {
        if !permits(key, &request.models) {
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
                expires_days: Some(request.days),
                max_runs: Some(request.runs),
                models: Some(request.models.clone()),
                routes: Some(vec!["chat".into()]),
            })
            .map_err(|e| format!("The key result is uncertain: {}. Review Keys before retrying.", e.message))?;
        Zeroizing::new(made.key)
    };
    let id = key_id(secret.trim()).ok_or("The gateway returned an invalid named key.")?.to_owned();
    if repeated {
        verify_runtime_file_reference(draft.paths(), &path)?;
        check_key_models(request, &id, secret.trim())?;
    }
    if let Err(error) = super::document::write_private_atomic(&path, secret.trim().as_bytes()) {
        return Err(ConnectFailure {
            message: format!("Key {id} is active, but its protected credential could not be saved: {error}"),
            key_id: Some(id),
            recovery: Some(secret),
        });
    }
    journal.key_id = Some(id.clone());
    journal.creating = false;
    save_journal(&journal).map_err(|message| ConnectFailure { message, key_id: Some(id.clone()), recovery: None })?;
    if !repeated {
        check_key_models(request, &id, secret.trim())?;
    }
    let report = draft.save(schema).map_err(|e| ConnectFailure {
        message: e.to_string(),
        key_id: Some(id.clone()),
        recovery: None,
    })?;
    journal.connected = true;
    let _ = save_journal(&journal);
    Ok((draft, ConnectOutcome { provider, key_id: id, report, reused: repeated }))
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

fn check_key_models(request: &ConnectRequest, id: &str, secret: &str) -> Result<(), ConnectFailure> {
    let fail = |message| ConnectFailure { message, key_id: Some(id.into()), recovery: None };
    let listing = gateway_listing(&request.endpoint, secret).map_err(fail)?;
    if request.models.iter().any(|m| !listing.contains(m)) {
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

pub fn reusable_provider_secret(draft: &LocalDraft, request: &ConnectRequest) -> Option<Zeroizing<String>> {
    let mut preview = draft.clone();
    let provider = stage_connection(&mut preview, request).ok()?.id;
    let key = draft.opencode()["providers"][provider]["settings"]["apiKey"].as_str()?;
    super::discovery::resolve_provider_key(key).ok().filter(|s| key_id(s.trim()).is_some())
}

/// Restores the provider that preceded a managed connection. The post-connection file
/// revision guards dependants added after the connection and the adopted provider's fields.
pub fn stage_connection_undo(
    current: &mut LocalDraft,
    connected: &LocalDraft,
    previous: Option<&Value>,
    provider: &str,
) -> Result<(), String> {
    if [super::LocalFile::OpenCode, super::LocalFile::Workers].into_iter().any(|file| {
        current.is_changed(file)
            || current.snapshot(file).map(|file| &file.revision) != connected.snapshot(file).map(|file| &file.revision)
    }) {
        return Err(
            "OpenCode changed after connecting. Review the provider and its dependants before undoing the connection."
                .into(),
        );
    }
    let path = super::field_pointer("/providers", provider);
    if let Some(previous) = previous {
        current.set_schema_field(&path, previous.clone())
    } else {
        current.remove_schema_field(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
