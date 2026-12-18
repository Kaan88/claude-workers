use serde_json::Value;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use workers_core::identity::{check_match, owns_port, ProcessMatch};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEndpoint {
    pub pid: u32,
    pub url: String,
    pub password: String,
    pub birth: String,
}

pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Percent-encodes a string identically to JavaScript's `encodeURIComponent`.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Parses `http://127.0.0.1:<port>` and returns the port number.
pub fn parse_loopback_port(url: &str) -> Option<u16> {
    let port_str = url.strip_prefix("http://127.0.0.1:")?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port_str.parse::<u16>().ok().filter(|&p| p > 0)
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

fn decode_chunked(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(crlf) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("Incomplete chunked HTTP response.".into());
        };
        let size_line = std::str::from_utf8(&data[pos..pos + crlf])
            .map_err(|_| "Invalid chunked size line.")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16).map_err(|_| "Invalid chunked size hex.")?;
        pos += crlf + 2;
        if size == 0 {
            break;
        }
        if size > data.len().saturating_sub(pos) {
            return Err("Truncated chunked HTTP body.".into());
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size;
        if data.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

pub async fn http_request_on_stream(
    stream: &mut TcpStream,
    host_header: &str,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");

    let io_fut = async {
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("HTTP write failed: {e}"))?;
        if let Some(b) = body {
            stream
                .write_all(b)
                .await
                .map_err(|e| format!("HTTP body write failed: {e}"))?;
        }
        stream
            .flush()
            .await
            .map_err(|e| format!("HTTP flush failed: {e}"))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .map_err(|e| format!("HTTP read failed: {e}"))?;

        let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Err("Worker OpenCode API returned an invalid response.".into());
        };
        let header_text = std::str::from_utf8(&raw[..hdr_end])
            .map_err(|_| "Worker OpenCode API returned an invalid response.")?;
        let mut lines = header_text.split("\r\n");
        let status_line = lines
            .next()
            .ok_or("Worker OpenCode API returned an invalid response.")?;
        let status = status_line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("Worker OpenCode API returned an invalid response.")?;

        let mut is_chunked = false;
        let mut content_length: Option<usize> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    is_chunked = true;
                } else if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse::<usize>().ok();
                }
            }
        }

        let body_slice = &raw[hdr_end + 4..];
        let resp_body = if status == 204 {
            Vec::new()
        } else if is_chunked {
            decode_chunked(body_slice)?
        } else if let Some(len) = content_length {
            body_slice[..body_slice.len().min(len)].to_vec()
        } else {
            body_slice.to_vec()
        };

        Ok(HttpResponse {
            status,
            body: resp_body,
        })
    };

    tokio::time::timeout(timeout, io_fut)
        .await
        .map_err(|_| "Worker OpenCode API request timed out.".to_string())?
}

/// Checks that `pid` holds the server end of our connection from `local_port`. Linux and macOS show
/// a connection as the server's only once it has accepted it, which can be just after our connect
/// returns, so ask again there for up to a second.
async fn owns_connection(
    pid: u32,
    port: u16,
    local_port: u16,
    deadline: tokio::time::Instant,
) -> bool {
    let end = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
    loop {
        if owns_port(pid, port, Some(local_port)) {
            return true;
        }
        if cfg!(windows) || tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Socket-pinned HTTP Basic auth request to a verified worker OpenCode service.
/// Connects first, verifies OS socket ownership + process birth on the EXACT connected socket,
/// and only then sends the `Authorization: Basic` header.
/// Matches `job-service.mjs:api`.
pub async fn service_api(
    svc: &ServiceEndpoint,
    path: &str,
    method: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, String> {
    if svc.password.is_empty() {
        return Err("Worker service listener could not be verified.".into());
    }
    let Some(port) = parse_loopback_port(&svc.url) else {
        return Err("Worker service listener could not be verified.".into());
    };
    if check_match(svc.pid, &svc.birth) != ProcessMatch::Alive {
        return Err("Worker service listener could not be verified.".into());
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = tokio::time::timeout_at(deadline, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| "Worker OpenCode API request timed out.".to_string())?
        .map_err(|e| format!("Worker service connection failed: {e}"))?;

    let local_port = stream
        .local_addr()
        .map_err(|_| "Worker service listener could not be verified.")?
        .port();

    // Authenticate on this exact connection. Checking a listener then opening
    // a second socket would let a port rebound race inherit its Basic header.
    if !owns_connection(svc.pid, port, local_port, deadline).await
        || check_match(svc.pid, &svc.birth) != ProcessMatch::Alive
    {
        return Err("Worker service listener could not be verified.".into());
    }

    let auth = format!(
        "Basic {}",
        encode_base64(format!("opencode:{}", svc.password).as_bytes())
    );
    let headers = [
        ("Authorization", auth),
        ("Content-Type", "application/json".to_string()),
    ];
    let body_bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let resp = http_request_on_stream(
        &mut stream,
        &format!("127.0.0.1:{port}"),
        method,
        path,
        &headers,
        body_bytes.as_deref(),
        remaining.max(Duration::from_millis(50)),
    )
    .await?;

    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "Worker OpenCode API returned HTTP {}.",
            resp.status
        ));
    }
    if resp.status == 204 {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&resp.body)
        .map_err(|_| "Worker OpenCode API returned an invalid response.".into())
}

/// Direct HTTP request to a personal OpenCode service (`ocService`).
/// Connects first and pins the exact connected TCP socket to `(svc.pid, svc.birth)`
/// before sending Basic authentication, matching `service_api`.
pub async fn direct_http_json(
    svc: &ServiceEndpoint,
    method: &str,
    path: &str,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    if svc.password.is_empty() {
        return Err("OpenCode service listener could not be verified.".into());
    }
    let Some(port) = parse_loopback_port(&svc.url) else {
        return Err("Invalid OpenCode service URL.".into());
    };
    if check_match(svc.pid, &svc.birth) != ProcessMatch::Alive {
        return Err("OpenCode service listener could not be verified.".into());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = tokio::time::timeout_at(deadline, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| "OpenCode service request timed out.".to_string())?
        .map_err(|e| format!("OpenCode service connection failed: {e}"))?;
    let local_port = stream
        .local_addr()
        .map_err(|_| "OpenCode service listener could not be verified.")?
        .port();
    if !owns_connection(svc.pid, port, local_port, deadline).await
        || check_match(svc.pid, &svc.birth) != ProcessMatch::Alive
    {
        return Err("OpenCode service listener could not be verified.".into());
    }
    let auth = format!(
        "Basic {}",
        encode_base64(format!("opencode:{}", svc.password).as_bytes())
    );
    let headers = [("Authorization", auth)];
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    http_request_on_stream(
        &mut stream,
        &format!("127.0.0.1:{port}"),
        method,
        path,
        &headers,
        None,
        remaining.max(Duration::from_millis(50)),
    )
    .await
}

/// Probes a local HTTP base URL (`GET <base>/models`) within `timeout`.
/// Any HTTP response means the local server is up (`true`).
pub async fn probe_local_http(base_url: &str, timeout: Duration) -> bool {
    let trimmed = base_url.trim_end_matches('/');
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let (authority, path_prefix) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (host, port) = if let Some(bracket_end) = authority.find(']') {
        if !authority.starts_with('[') || bracket_end < 2 {
            return false;
        }
        let h = &authority[1..bracket_end];
        let p = authority[bracket_end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().unwrap_or(80);
        (h, p)
    } else {
        (authority, 80)
    };
    let path = format!("{path_prefix}/models");
    let fut = async {
        let mut stream = TcpStream::connect((host, port)).await.ok()?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).await.ok()?;
        if n >= 5 && buf.starts_with(b"HTTP/") {
            Some(())
        } else {
            None
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .ok()
        .flatten()
        .is_some()
}
