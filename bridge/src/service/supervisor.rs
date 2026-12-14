use super::{http::service_api, Profile};
use crate::state::{now_ms, random_hex};
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fs,
    path::Path,
    process::Stdio,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::oneshot,
};
use workers_core::identity::{check_match, kill_verified_tree, process_birth, ProcessMatch};

#[cfg_attr(not(windows), allow(dead_code))] // the env handover runs only on Windows
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(windows)]
fn quote_win_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in s.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..backslashes * 2 {
                out.push('\\');
            }
            backslashes = 0;
            out.push_str("\\\"");
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(windows)]
fn is_sys_env_key(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "path" | "systemroot" | "windir" | "temp" | "tmp" | "home" | "userprofile" | "psmodulepath"
    )
}

#[cfg_attr(not(windows), allow(dead_code))] // the env handover runs only on Windows
pub struct EnvOffer {
    pub port: u16,
    pub token: String,
    pub taken: oneshot::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg_attr(not(windows), allow(dead_code))] // the env handover runs only on Windows
impl EnvOffer {
    pub fn close(self) {
        self.task.abort();
    }
}

#[cfg_attr(not(windows), allow(dead_code))] // the env handover runs only on Windows
/// Offers `env` once over loopback TCP for a one-time 64-char hex token.
/// Matches `process-identity.mjs:offerEnvironment`.
pub async fn offer_environment(
    env_map: HashMap<String, String>,
    timeout: Duration,
) -> Result<EnvOffer, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Cannot bind env handover socket: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Cannot read env handover port: {e}"))?
        .port();
    let token = random_hex(32);
    let expected = token.clone();
    let payload = serde_json::to_vec(&env_map).unwrap_or_else(|_| b"{}".to_vec());
    let (tx, rx) = oneshot::channel::<bool>();

    let task = tokio::spawn(async move {
        let mut tx = Some(tx);
        let fut = async {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::with_capacity(expected.len() + 4);
                let mut chunk = [0u8; 128];
                let mut matched = false;
                while buf.len() <= expected.len() + 2 {
                    match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut chunk))
                        .await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.ends_with(b"\n") {
                                let trimmed = String::from_utf8_lossy(&buf);
                                let sent = trimmed.trim().as_bytes();
                                if constant_time_eq(sent, expected.as_bytes()) {
                                    matched = true;
                                }
                                break;
                            }
                        }
                    }
                }
                if matched {
                    let ok =
                        socket.write_all(&payload).await.is_ok() && socket.shutdown().await.is_ok();
                    if let Some(sender) = tx.take() {
                        let _ = sender.send(ok);
                    }
                    break;
                }
            }
        };
        if tokio::time::timeout(timeout, fut).await.is_err() {
            if let Some(sender) = tx.take() {
                let _ = sender.send(false);
            }
        }
    });

    Ok(EnvOffer {
        port,
        token,
        taken: rx,
        task,
    })
}

/// Receives the launching bridge's environment over loopback and replaces `std::env`.
/// Matches `process-identity.mjs:takeEnvironment`.
pub async fn take_environment(port: u16, token: &str) -> Result<(), String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("Cannot connect to env handover: {e}"))?;
    stream
        .write_all(format!("{token}\n").as_bytes())
        .await
        .map_err(|e| format!("Cannot send env token: {e}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|e| format!("Cannot read env handover: {e}"))?;
    let map: HashMap<String, String> =
        serde_json::from_slice(&raw).map_err(|e| format!("Invalid env handover JSON: {e}"))?;

    let existing: Vec<String> = env::vars().map(|(k, _)| k).collect();
    for k in existing {
        env::remove_var(k);
    }
    for (k, v) in map {
        env::set_var(k, v);
    }
    Ok(())
}

/// Launches the independent `workers-bridge supervise <token>` process outside any host
/// kill-on-close Job Object.
/// On Windows: tries `CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW | DETACHED_PROCESS` first;
/// if the host Job Object disallows breakaway, falls back to `Win32_Process.Create` via WMI
/// with loopback environment handover (identical to `process-identity.mjs:independentNode`).
#[cfg(windows)]
pub async fn launch_independent_supervisor(
    exe: &Path,
    launch_token: &str,
    cwd: &Path,
    env_map: &HashMap<String, String>,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    // Fast path: native Win32 breakaway (zero PowerShell overhead).
    let mut direct = std::process::Command::new(exe);
    direct
        .args(["supervise", launch_token])
        .current_dir(cwd)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW | DETACHED_PROCESS);
    if direct.spawn().is_ok() {
        return Ok(());
    }

    // Fallback: WMI Win32_Process.Create runs in WMI's process tree, outside the calling
    // host's kill-on-close Job Object. Hand over the real env over loopback.
    let offer = offer_environment(env_map.clone(), Duration::from_secs(20)).await?;
    let port_str = offer.port.to_string();
    let token_str = offer.token.clone();

    let cmdline = [
        exe.to_string_lossy().into_owned(),
        "supervise".into(),
        launch_token.to_string(),
        port_str,
        token_str,
    ]
    .iter()
    .map(|s| quote_win_arg(s))
    .collect::<Vec<_>>()
    .join(" ");

    let mut parts = vec![cmdline, cwd.to_string_lossy().into_owned()];
    for (k, v) in env::vars() {
        if is_sys_env_key(&k) {
            parts.push(format!("{k}={v}"));
        }
    }
    let stdin_payload = parts.join("\0");

    let sys_root = env::var("SystemRoot")
        .or_else(|_| env::var("windir"))
        .unwrap_or_else(|_| r"C:\Windows".into());
    let ps = Path::new(&sys_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let code = "$ErrorActionPreference='Stop';[Console]::InputEncoding=[Text.UTF8Encoding]::new($false);$p=[Console]::In.ReadToEnd().Split([char]0);$s=([wmiclass]'Win32_ProcessStartup').CreateInstance();$s.ShowWindow=0;$s.EnvironmentVariables=[string[]]($p[2..($p.Length-1)]);$r=([wmiclass]'Win32_Process').Create($p[0],$p[1],$s);if($r.ReturnValue -ne 0){exit 1}";

    let mut cmd = Command::new(ps);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", code])
        .env_clear()
        .envs(env::vars().filter(|(k, _)| is_sys_env_key(k)))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let result = async {
        let mut child = cmd
            .spawn()
            .map_err(|_| "Cannot launch independent worker service.".to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_payload.as_bytes()).await;
            drop(stdin);
        }
        let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .map_err(|_| "Cannot launch independent worker service.".to_string())?
            .map_err(|_| "Cannot launch independent worker service.".to_string())?;
        if !status.success() {
            return Err("Cannot launch independent worker service.".into());
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        offer.close();
        return Err(e);
    }

    let taken = offer.taken.await.unwrap_or(false);
    offer.task.abort();
    if !taken {
        return Err("Cannot launch independent worker service.".into());
    }
    Ok(())
}

#[cfg(not(windows))]
pub async fn launch_independent_supervisor(
    exe: &Path,
    launch_token: &str,
    cwd: &Path,
    env_map: &HashMap<String, String>,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["supervise", launch_token])
        .current_dir(cwd)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd.spawn()
        .map(|_| ())
        .map_err(|_| "Cannot launch independent worker service.".into())
}

async fn ended(child: &mut Option<Child>, tree: bool, birth: Option<&str>) -> bool {
    let Some(c) = child.as_mut() else {
        return true;
    };
    if matches!(c.try_wait(), Ok(Some(_))) {
        return true;
    }
    let Some(pid) = c.id() else {
        return true;
    };
    if tree {
        let verified_killed = birth.is_some_and(|b| kill_verified_tree(pid, b));
        if !verified_killed {
            let _ = c.start_kill();
        }
    } else {
        let _ = c.start_kill();
    }
    matches!(
        tokio::time::timeout(Duration::from_secs(5), c.wait()).await,
        Ok(Ok(_))
    ) || matches!(c.try_wait(), Ok(Some(_)))
}

fn leases_mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Entry point for `workers-bridge supervise <launch_token> [<env_port> <env_token>]`.
/// Exact port of `supervisor.mjs` + `job-service.mjs:supervise`.
pub async fn run_supervisor(
    launch_token: &str,
    env_port: Option<u16>,
    env_token: Option<&str>,
) -> Result<(), String> {
    if let (Some(port), Some(token)) = (env_port, env_token) {
        take_environment(port, token).await?;
    }

    let profile = Profile::from_env();
    let mut child: Option<Child> = None;
    let mut owned_pid: Option<u32> = None;
    let mut owned_birth: Option<String> = None;
    let mut owned_port: Option<u16> = None;

    profile
        .locked(|| async {
            let Some(mut gen) = profile.read_manifest()? else {
                return Ok(());
            };
            if gen.launch.as_deref() != Some(launch_token) {
                return Ok(());
            }
            gen.spawning = Some(true);
            profile.write_manifest(&gen)?;

            let port_str = gen
                .port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "0".to_string());
            let mut env_map = profile.environment(None, &profile.root, true);
            env_map.insert("WORKERS_INSIDE_WORKER".into(), "the worker service".into());

            let spawn_res = {
                let mut cmd = Command::new(&profile.exe);
                cmd.args([
                    "serve",
                    "--service",
                    "--hostname",
                    "127.0.0.1",
                    "--port",
                    &port_str,
                ])
                .current_dir(&profile.root)
                .env_clear()
                .envs(&env_map)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
                #[cfg(windows)]
                {
                    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                cmd.spawn()
                    .map_err(|e| format!("spawn opencode serve: {e}"))
            };

            match spawn_res {
                Ok(c) => {
                    let pid = c.id();
                    let birth = pid.and_then(|p| process_birth(p).ok().flatten());
                    if let (Some(p), Some(b)) = (pid, birth) {
                        gen.pid = Some(p);
                        gen.birth = Some(b.clone());
                        owned_pid = Some(p);
                        owned_birth = Some(b);
                        owned_port = gen.port;
                        child = Some(c);
                    } else {
                        let mut tmp = Some(c);
                        if !ended(&mut tmp, false, None).await {
                            return Err("Failed to record spawned worker service identity.".into());
                        }
                        gen.pid = None;
                        gen.birth = None;
                    }
                }
                Err(_) => {
                    gen.pid = None;
                    gen.birth = None;
                }
            }
            gen.launch = None;
            gen.spawning = None;
            profile.write_manifest(&gen)?;
            Ok(())
        })
        .await
        .map_err(|e| e.message)?;

    let (Some(pid), Some(birth_stamp), Some(port)) = (owned_pid, owned_birth, owned_port) else {
        return Ok(());
    };
    let Some(mut child) = child else {
        return Ok(());
    };

    let idle_ms = env::var("WORKERS_OPENCODE_SERVICE_IDLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(600_000);
    let hung_ms = env::var("WORKERS_OPENCODE_SERVICE_HUNG_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(90_000);

    let mut idle_since: Option<u64> = Some(now_ms());
    let mut deaf: Option<u64> = None;
    let mut answered = false;
    let shutdown = crate::installer_shutdown();
    tokio::pin!(shutdown);
    let mut draining = false;

    loop {
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        let step_ms = if draining {
            500
        } else {
            (if deaf.is_some() { 10_000 } else { 30_000 }).min(idle_ms)
        };
        enum WaitTick {
            Exited,
            WaitErr,
            Tick,
        }
        let tick_evt = tokio::select! {
            res = child.wait() => if res.is_ok() { WaitTick::Exited } else { WaitTick::WaitErr },
            _ = &mut shutdown, if !draining => {
                draining = true;
                WaitTick::Tick
            }
            _ = tokio::time::sleep(Duration::from_millis(step_ms)) => WaitTick::Tick,
        };
        match tick_evt {
            WaitTick::Exited => break,
            WaitTick::WaitErr => {
                if matches!(child.try_wait(), Ok(Some(_)))
                    || check_match(pid, &birth_stamp) == ProcessMatch::Dead
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            WaitTick::Tick => {}
        }

        let mut should_kill_hung = false;
        let tick_res = profile
            .locked(|| async {
                let Some(mut cur) = profile.read_manifest()? else {
                    return Ok(());
                };
                if cur.pid != Some(pid) || cur.birth.as_deref() != Some(birth_stamp.as_str()) {
                    return Ok(());
                }
                if check_match(pid, &birth_stamp) != ProcessMatch::Alive {
                    return Ok(());
                }
                let svc = profile.endpoint_for(&cur, port);
                let is_healthy = match &svc {
                    Some(ep) => {
                        profile
                            .healthy(ep, Duration::from_millis(hung_ms.min(5000)))
                            .await
                    }
                    None => false,
                };
                if !is_healthy {
                    idle_since = None;
                    let d = *deaf.get_or_insert_with(now_ms);
                    let limit = hung_ms.saturating_mul(if answered { 1 } else { 3 });
                    if now_ms().saturating_sub(d) >= limit {
                        should_kill_hung = true;
                    }
                    return Ok(());
                }
                let svc = svc.expect("healthy implies endpoint");
                deaf = None;
                answered = true;

                let has_readers = !profile.readers(Some(&svc)).await?.is_empty();
                // Skip only the idle timer. Keep the profile lock and reader,
                // active-session and confirmed-exit checks during setup.
                if draining {
                    if !has_readers && profile.stop_idle(&svc, &mut cur).await? {
                        profile.publish(None);
                    }
                    return Ok(());
                }
                let active_count = service_api(
                    &svc,
                    "/api/session/active",
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .ok()
                .and_then(|v| v.get("data").and_then(Value::as_object).map(|m| m.len()))
                .unwrap_or(0);
                if has_readers || active_count > 0 {
                    idle_since = None;
                } else {
                    if cur.config_drain.is_some() && cur.stopping.is_none() {
                        if let Ok(snap) = profile.snapshot() {
                            if snap.hash != cur.hash && profile.stop_idle(&svc, &mut cur).await? {
                                profile.publish(None);
                                profile.install_generation(&snap, Some(&cur))?;
                                return Ok(());
                            }
                        }
                    }
                    let since = *idle_since.get_or_insert_with(now_ms);
                    let last_touch = since.max(leases_mtime_ms(&profile.leases));
                    if now_ms().saturating_sub(last_touch) >= idle_ms
                        && profile.stop_idle(&svc, &mut cur).await?
                    {
                        profile.publish(None);
                    }
                }
                Ok(())
            })
            .await;

        if tick_res.is_err() {
            idle_since = None;
        }
        if should_kill_hung {
            let mut opt = Some(child);
            let _ = ended(&mut opt, true, Some(&birth_stamp)).await;
            child = opt.expect("child");
        }
    }

    let _ = profile
        .locked(|| async {
            if let Ok(Some(mut cur)) = profile.read_manifest() {
                if cur.pid == Some(pid) && cur.birth.as_deref() == Some(birth_stamp.as_str()) {
                    let _ = profile.forget(&mut cur);
                    profile.publish(None);
                }
            }
            Ok(())
        })
        .await;

    Ok(())
}
