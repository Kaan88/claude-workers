//! Read-only setup checks, run by the desktop work dispatcher.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use model_gateway::panel::{Error, ErrorKind, Gateway};
use model_gateway::remote::Remote;

use crate::settings::{ssh_test_result, TestState};
use crate::work::Reply;

use super::{
    pipes::read_available,
    run::{ssh_invocation, SshChild},
    shell_path, shell_word, Endpoint,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Binary(Remote),
    Keys(Remote, String),
    Service(Remote, Endpoint),
    Connection,
}

impl Probe {
    pub fn run(&self, gateway: &Gateway) -> Result<Reply, Error> {
        self.read(gateway).map(Reply::Setup).map_err(|message| Error::new(ErrorKind::Failed, message))
    }

    fn read(&self, gateway: &Gateway) -> Result<String, String> {
        match self {
            Self::Binary(remote) => {
                let command = match &remote.command {
                    Some(binary) => format!("{binary} --version"),
                    None => "model-gateway --version || ~/.local/bin/model-gateway --version".into(),
                };
                let (code, output) = ssh(remote, &command)?;
                if code != 0 {
                    return Err("model-gateway was not found. Check its installation path in Settings.".into());
                }
                let version = output.lines().find_map(|line| line.trim().strip_prefix("model-gateway "));
                let version = version
                    .filter(|v| {
                        !v.is_empty()
                            && v.len() <= 64
                            && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
                    })
                    .ok_or("The server did not report a model-gateway version.")?;
                Ok(format!("model-gateway {version} found."))
            }
            Self::Keys(remote, path) => {
                let file = shell_path(path);
                let binary = remote.command.as_deref().unwrap_or("model-gateway");
                let list = format!("keys list --local --keys {file} --json");
                let command = if remote.command.is_some() {
                    format!("{binary} {list}")
                } else {
                    format!("if command -v model-gateway >/dev/null 2>&1; then model-gateway {list}; else ~/.local/bin/model-gateway {list}; fi")
                };
                let (code, output) = ssh(remote, &format!("test -f {file} || exit 3; {command}"))?;
                if code == 3 {
                    return Err(format!("The keys file {path} does not exist yet."));
                }
                if code != 0 {
                    return Err(format!("The keys file exists, but model-gateway could not read {path}."));
                }
                let keys: Vec<serde_json::Value> = serde_json::from_str(output.trim())
                    .map_err(|_| "model-gateway did not return a named key list.")?;
                if !has_live_opencode(&keys, model_gateway::keys::now()) {
                    return Err(format!("{path} exists, but it has no live opencode key."));
                }
                let word = if keys.len() == 1 { "named key" } else { "named keys" };
                Ok(format!("{path} exists and contains {} {word}. The opencode key is live.", keys.len()))
            }
            Self::Service(remote, endpoint) => {
                let url = format!("http://{}/health", endpoint.authority());
                let command = format!(
                    "systemctl --user is-active model-gateway; curl --disable --noproxy '*' --silent \
                     --max-time 8 --output /dev/null --write-out '%{{http_code}}\\n' {}",
                    shell_word(&url)
                );
                let (_, output) = ssh(remote, &command)?;
                let mut lines = output.lines().rev();
                let health = lines.next().and_then(|s| s.parse::<u16>().ok()).filter(|&n| n != 0);
                let state = lines.next().map(str::trim);
                let service = match state {
                    Some("active") => "Service active",
                    Some("inactive") => "Service inactive",
                    Some("failed") => "Service failed",
                    _ => "Service could not be confirmed active",
                };
                let health_result = health.map_or_else(|| "no HTTP response".into(), |n| format!("HTTP {n}"));
                let message = format!("{service} · {url} returned {health_result}.");
                if state == Some("active") && health == Some(204) {
                    Ok(message)
                } else {
                    Err(message)
                }
            }
            Self::Connection if !gateway.is_remote() => Err("Set a remote Server in Settings first.".into()),
            Self::Connection => match ssh_test_result(&gateway.status()) {
                TestState::Passed(message) => Ok(message),
                TestState::Failed(message) => Err(message),
                _ => unreachable!(),
            },
        }
    }
}

/// Preserve the relay's SSH program and its exact SSH arguments up to and including the host.
/// The remaining arguments belong to the remote command and are replaced by the fixed probe.
pub(super) fn ssh(remote: &Remote, command: &str) -> Result<(i32, String), String> {
    let (program, args) = ssh_invocation(remote, false)?;
    let mut process = Command::new(program);
    process.args(args).arg(command).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x0800_0000);
    }
    let mut child = SshChild(process.spawn().map_err(|e| format!("Could not start SSH: {e}"))?);
    let mut stdout = child.0.stdout.take();
    let mut bytes = Vec::new();
    let mut buf = [0; 16384];
    let deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < deadline {
        if let Some(pipe) = &mut stdout {
            match read_available(pipe, &mut buf).map_err(|e| format!("Could not read SSH output: {e}"))? {
                Some(0) => stdout = None,
                Some(n) => {
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.len() > 4 * 1024 * 1024 {
                        return Err("The SSH response exceeded the setup check's output limit.".into());
                    }
                }
                None => {}
            }
        }
        if let Some(status) = child.0.try_wait().map_err(|e| format!("Could not read the SSH process status: {e}"))? {
            let code = status.code().unwrap_or(-1);
            if code == 255 {
                return Err(format!(
                    "SSH could not reach or sign in to {}. Check Settings and the host key.",
                    remote.host
                ));
            }
            if stdout.is_none() {
                return Ok((code, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Err(format!("The SSH check on {} timed out.", remote.host))
}

fn has_live_opencode(keys: &[serde_json::Value], now: u64) -> bool {
    keys.iter().any(|key| {
        key["label"].as_str() == Some("opencode")
            && key.get("revoked").is_some_and(serde_json::Value::is_null)
            && key
                .get("expires")
                .is_some_and(|expires| expires.is_null() || expires.as_u64().is_some_and(|at| at > now))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_named_key_must_be_live_opencode() {
        for key in [
            json!({"label":"other","expires":null,"revoked":null}),
            json!({"label":"opencode","expires":10,"revoked":null}),
            json!({"label":"opencode","expires":100,"revoked":1}),
            json!({"label":"opencode"}),
        ] {
            assert!(!has_live_opencode(&[key], 10));
        }
        assert!(has_live_opencode(&[json!({"label":"opencode","expires":11,"revoked":null})], 10));
        assert!(has_live_opencode(&[json!({"label":"opencode","expires":null,"revoked":null})], 10));
    }
}
