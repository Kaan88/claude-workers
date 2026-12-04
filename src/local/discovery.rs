use super::catalog::{normalise_listing, ServedModel};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read},
    path::PathBuf,
    time::{Duration, Instant},
};
use url::Url;
use zeroize::Zeroizing;

const MAX_BODY: u64 = 20 * 1024 * 1024;

pub struct HttpReply {
    pub status: u16,
    pub body: String,
}

fn expand_env(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("{env:") {
        let Some(end) = rest[start..].find('}').map(|end| start + end) else { break };
        out.push_str(&rest[..start]);
        out.push_str(&std::env::var(&rest[start + 5..end]).unwrap_or_default());
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

pub(super) fn http_url(url: &str) -> Result<Url, String> {
    if !url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        && !url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        return Err("Use an HTTP(S) URL.".into());
    }
    let parsed = Url::parse(url).map_err(|_| "The server URL is not a valid URL.")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || url.split('/').nth(2).is_some_and(|s| s.contains('@'))
    {
        return Err("Put credentials in the API key field, not in the URL.".into());
    }
    Ok(parsed)
}

pub(super) fn redact_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

enum GetError {
    Invalid(String),
    Request(ureq::Error),
    Body(ureq::Error),
}

impl GetError {
    fn message(&self) -> String {
        match self {
            Self::Invalid(message) => message.clone(),
            // Request/build errors can carry header data. Keep diagnostics to safe categories.
            Self::Request(ureq::Error::Timeout(_)) | Self::Body(ureq::Error::Timeout(_)) => {
                "The request timed out.".into()
            }
            Self::Request(ureq::Error::HostNotFound) => "Could not resolve the server.".into(),
            Self::Request(ureq::Error::Io(e)) => format!("Could not connect: {e}"),
            Self::Request(_) => "The HTTP request failed. Check the URL, TLS and headers.".into(),
            Self::Body(_) => "Could not read the HTTP response within the size limit.".into(),
        }
    }
    fn unreachable(&self) -> bool {
        matches!(
            self,
            Self::Request(ureq::Error::Timeout(_) | ureq::Error::HostNotFound | ureq::Error::Io(_))
                | Self::Body(ureq::Error::Timeout(_))
        )
    }
}

fn get(url: &str, headers: &BTreeMap<String, String>, timeout: Duration) -> Result<HttpReply, GetError> {
    let url = http_url(url).map_err(GetError::Invalid)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let mut request = agent.get(url.as_str());
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let mut response = request.call().map_err(GetError::Request)?;
    Ok(HttpReply {
        status: response.status().as_u16(),
        body: response.body_mut().with_config().limit(MAX_BODY).read_to_string().map_err(GetError::Body)?,
    })
}

/// Bounded HTTP(S) GET with Studio's timeout defaults and no redirects.
pub fn http_get(url: &str, headers: &BTreeMap<String, String>, timeout_ms: Option<u64>) -> Result<HttpReply, String> {
    let headers = headers.iter().map(|(k, v)| (k.clone(), expand_env(v))).collect();
    get(url, &headers, Duration::from_millis(timeout_ms.unwrap_or(10_000).clamp(500, 30_000))).map_err(|e| e.message())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    LmStudio,
    OpenAiCompatible,
}

pub struct BackendListing {
    pub kind: BackendKind,
    pub models: Vec<ServedModel>,
}

#[derive(Debug)]
pub struct DiscoveryError {
    pub message: String,
    pub unreachable: bool,
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for DiscoveryError {}

#[derive(Clone, Debug, Default)]
pub enum BackendProbe {
    #[default]
    NoUrl,
    Online {
        kind: BackendKind,
        served: usize,
        loaded: usize,
    },
    Offline,
}

impl BackendProbe {
    pub fn from_listing(listing: &BackendListing) -> Self {
        Self::Online {
            kind: listing.kind,
            served: listing.models.len(),
            loaded: listing.models.iter().filter(|m| m.loaded == Some(true)).count(),
        }
    }
}

pub fn probe_backend(provider: &serde_json::Value) -> BackendProbe {
    if provider["settings"]["baseURL"].as_str().is_none_or(str::is_empty) {
        return BackendProbe::NoUrl;
    }
    list_backend(provider, Some(2500)).as_ref().map(BackendProbe::from_listing).unwrap_or(BackendProbe::Offline)
}

/// Studio's per-URL 30-second probe cache. Status is fetched only when requested.
#[derive(Default)]
pub struct BackendProbes(HashMap<String, (Instant, BackendProbe)>);

impl BackendProbes {
    pub fn get(&mut self, provider: &serde_json::Value) -> &BackendProbe {
        let url = provider["settings"]["baseURL"].as_str().unwrap_or_default();
        if url.is_empty() {
            return &BackendProbe::NoUrl;
        }
        let entry = self.0.entry(url.into()).or_insert((Instant::now(), BackendProbe::NoUrl));
        if matches!(entry.1, BackendProbe::NoUrl) || entry.0.elapsed() >= Duration::from_secs(30) {
            let result = probe_backend(provider);
            *entry = (Instant::now(), result);
        }
        &entry.1
    }

    pub fn forget(&mut self, url: &str) {
        self.0.remove(url);
    }
}

fn file_api_key(reference: &str) -> Result<Zeroizing<String>, String> {
    use super::paths::{home_path, opencode_config_path};
    const MAX_KEY: u64 = 65536;
    let path = PathBuf::from(reference);
    let path = if let Some(suffix) = reference.strip_prefix("~/").or_else(|| reference.strip_prefix("~\\")) {
        home_path().join(suffix)
    } else if path.is_absolute() {
        path
    } else {
        let config = opencode_config_path(&home_path(), std::env::var_os("OPENCODE_GUI_CONFIG").map(PathBuf::from));
        config.with_file_name(path)
    };
    let unavailable = |_| "Could not read the provider's API key file.".to_owned();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Zeroizing::new(String::new())),
        Err(e) => return Err(unavailable(e)),
    };
    if !file.metadata().map_err(unavailable)?.is_file() {
        return Err("The provider's API key file is not a regular file.".into());
    }
    let mut contents = Zeroizing::new(String::new());
    file.take(MAX_KEY + 1).read_to_string(&mut contents).map_err(unavailable)?;
    if contents.len() as u64 > MAX_KEY {
        return Err("The provider's API key file is too large.".into());
    }
    Ok(contents)
}

pub(super) fn resolve_provider_key(key: &str) -> Result<Zeroizing<String>, String> {
    match key.strip_prefix("{file:").and_then(|path| path.strip_suffix('}')) {
        Some(path) if !path.is_empty() => file_api_key(path),
        _ => Ok(Zeroizing::new(expand_env(key))),
    }
}

pub(super) fn resolve_provider_origin_key(endpoint: &str, key: &str) -> Result<Zeroizing<String>, String> {
    if let Some(file) = key.strip_prefix("{file:").and_then(|path| path.strip_suffix('}')) {
        super::connection::check_managed_origin(endpoint, PathBuf::from(file).as_path())?;
    }
    resolve_provider_key(key)
}

pub(super) fn headers(provider: &serde_json::Value) -> Result<BTreeMap<String, String>, String> {
    let mut headers: BTreeMap<_, _> = [&provider["headers"], &provider["settings"]["headers"]]
        .into_iter()
        .filter_map(serde_json::Value::as_object)
        .flatten()
        .filter_map(|(name, value)| value.as_str().map(|v| (name.clone(), expand_env(v))))
        .collect();
    if let Some(key) =
        provider["settings"]["apiKey"].as_str().or_else(|| provider["apiKey"].as_str()).filter(|key| !key.is_empty())
    {
        let token = resolve_provider_origin_key(provider["settings"]["baseURL"].as_str().unwrap_or(""), key)?;
        if !token.trim().is_empty() {
            headers.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
            headers.insert("Authorization".into(), format!("Bearer {}", token.trim()));
        }
    }
    Ok(headers)
}

fn friendly(host: &str, error: GetError) -> DiscoveryError {
    let unreachable = error.unreachable();
    let message = match &error {
        GetError::Request(ureq::Error::Timeout(_)) | GetError::Body(ureq::Error::Timeout(_)) => {
            format!("No answer from {host}. Is the server running, and does it accept connections from this PC?")
        }
        GetError::Request(ureq::Error::Io(io)) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            format!("{host} refused the connection: nothing is listening on that port.")
        }
        _ if unreachable => format!("Can't reach {host} ({})", error.message()),
        _ => error.message(),
    };
    DiscoveryError { message, unreachable }
}

/// Lists models through LM Studio's native API, then the compatible /models endpoint.
pub fn list_backend(provider: &serde_json::Value, timeout_ms: Option<u64>) -> Result<BackendListing, DiscoveryError> {
    let base = provider["settings"]["baseURL"].as_str().unwrap_or_default();
    let invalid = |message| DiscoveryError { message, unreachable: false };
    if base.is_empty() {
        return Err(invalid("Set the server URL first.".into()));
    }
    let url = http_url(base).map_err(invalid)?;
    list_at(url, &headers(provider).map_err(invalid)?, timeout_ms.unwrap_or(6000))
}

fn list_at(mut url: Url, headers: &BTreeMap<String, String>, ms: u64) -> Result<BackendListing, DiscoveryError> {
    let invalid = |message| DiscoveryError { message, unreachable: false };
    let origin = url.origin().ascii_serialization();
    let host = origin.split_once("://").map_or(origin.as_str(), |(_, h)| h);
    let timeout = Duration::from_millis(ms.clamp(500, 30_000));
    let json = |address: &str| {
        let response = get(address, headers, timeout).map_err(|e| friendly(host, e))?;
        if response.status != 200 {
            return Err(invalid(format!("{host} returned HTTP {}", response.status)));
        }
        serde_json::from_str::<serde_json::Value>(&response.body)
            .map_err(|_| invalid(format!("{host} did not return JSON")))
    };
    match json(&format!("{origin}/api/v0/models")) {
        Ok(body)
            if body["data"].as_array().is_some_and(|rows| {
                rows.iter().any(|m| m.get("state").is_some() || m.get("max_context_length").is_some())
            }) =>
        {
            return Ok(BackendListing { kind: BackendKind::LmStudio, models: normalise_listing(&body, true) });
        }
        Err(e) if e.unreachable => return Err(e),
        _ => {}
    }
    url.set_path(&format!("{}/models", url.path().trim_end_matches('/')));
    url.set_fragment(None);
    Ok(BackendListing { kind: BackendKind::OpenAiCompatible, models: normalise_listing(&json(url.as_str())?, false) })
}

/// Computes Studio's localhost alternative for a non-loopback HTTP(S) URL.
pub fn local_twin(url: &str) -> Option<String> {
    let mut url = http_url(url).ok()?;
    if url.query().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if host == "localhost" || host.starts_with("127.") || host == "[::1]" {
        return None;
    }
    url.set_host(Some("127.0.0.1")).ok()?;
    Some(url.as_str().trim_end_matches('/').into())
}

/// Probes the localhost alternative without the original provider's headers or key.
pub fn find_local_twin(provider: &serde_json::Value) -> Option<String> {
    let twin = local_twin(provider["settings"]["baseURL"].as_str()?)?;
    list_at(http_url(&twin).ok()?, &BTreeMap::new(), 1500).ok()?;
    Some(twin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{self, BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn discovery_falls_back_without_redirecting_and_local_twin_drops_credentials() {
        exercise_backend_probe("fixture-key", || {});
    }

    #[test]
    fn changed_origin_clears_bearer_and_credential_headers_before_discovery() {
        let mut provider = json!({"settings":{
            "baseURL":"http://fiction.example:18090/v1","apiKey":"{env:FIXTURE_KEY}",
            "headers":{"Cookie":"fixture-cookie","X-Custom":"fixture-secret"}
        },"headers":{"Authorization":"Bearer fixture","Accept":"application/json"}});
        assert!(
            !super::super::change_provider_endpoint(&mut provider, "http://fiction.example:18090/other/v1").unwrap()
        );
        assert_eq!(provider["settings"]["apiKey"], "{env:FIXTURE_KEY}");
        assert!(super::super::change_provider_endpoint(&mut provider, "http://127.0.0.1:18090/v1").unwrap());
        assert_eq!(headers(&provider).unwrap(), BTreeMap::from([("Accept".into(), "application/json".into())]));
        assert!(provider["settings"]["apiKey"].is_null());
    }

    #[test]
    fn probe_counts_served_models_and_only_reports_loaded_for_lm_studio() {
        for kind in [BackendKind::LmStudio, BackendKind::OpenAiCompatible] {
            let models = normalise_listing(
                &json!({"data":[{"id":"first","state":"loaded"},{"id":"second","state":"not-loaded"}]}),
                true,
            );
            let status = BackendProbe::from_listing(&BackendListing { kind, models });
            assert!(matches!(status, BackendProbe::Online { served: 2, loaded: 1, .. }));
        }
    }

    #[test]
    fn file_api_keys_are_trimmed_and_used_only_for_the_configured_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("private-path.txt");
        std::fs::write(&key_file, "  fixture-key\r\n").unwrap();
        let reference = format!("{{file:{}}}", key_file.display());
        exercise_backend_probe(&reference, || {
            // The alternate probe still succeeds with an unreadable key file.
            std::fs::write(&key_file, [0xff]).unwrap();
        });
        let provider = json!({"settings":{"baseURL":"http://127.0.0.1:1/v1","apiKey":reference}});
        let error = list_backend(&provider, Some(500)).err().unwrap();
        assert_eq!(error.message, "Could not read the provider's API key file.");
        assert!(!error.unreachable);
    }

    fn exercise_backend_probe(api_key: &str, after_primary: impl FnOnce()) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(6);
            for (path, authenticated) in
                [("/api/v0/models", true), ("/v1/models", true), ("/api/v0/models", false), ("/v1/models", false)]
            {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(e) => panic!("discovery fixture did not receive {path}: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path} ")), "{line}");
                let mut authorization = false;
                let mut custom_header = false;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    authorization |= line.trim_end() == "authorization: bearer fixture-key";
                    custom_header |= line.trim_end() == "x-fixture: original";
                }
                assert_eq!(authorization, authenticated);
                assert_eq!(custom_header, authenticated);
                let (status, headers, body) = if path == "/api/v0/models" {
                    ("302 Found", "Location: /must-not-follow\r\n", "")
                } else {
                    ("200 OK", "Content-Type: application/json\r\n", r#"{"data":[{"id":"fixture"}]}"#)
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let local = format!("http://127.0.0.1:{port}/v1");
        let mut provider = json!({"settings":{"baseURL":local,"apiKey":api_key},"headers":{"X-Fixture":"original"}});
        let result = list_backend(&provider, Some(1500)).unwrap();
        assert_eq!(result.kind, BackendKind::OpenAiCompatible);
        assert_eq!(result.models[0].id, "fixture");
        after_primary();
        provider["settings"]["baseURL"] = format!("http://192.0.2.1:{port}/v1").into();
        assert_eq!(find_local_twin(&provider).as_deref(), Some(local.as_str()));
        server.join().unwrap();
    }
}
