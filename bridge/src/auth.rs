use crate::service::{
    http::{percent_encode, service_api},
    sign_in_status, AcquireOptions, Profile,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, IsTerminal, Read},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

fn valid_provider(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_alphanumeric() {
        return false;
    }
    b.iter()
        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

async fn run_inner(args: &[String]) -> Result<i32, String> {
    let action = args.first().map(String::as_str).unwrap_or("");
    let provider = args.get(1).map(String::as_str);
    let extra = args.get(2..).unwrap_or(&[]);

    let profile = Profile::from_env();

    if action == "prune" && extra.is_empty() {
        let days = provider
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or("Specify a positive number of days.")?;
        let n = profile.prune_archived(days).await.map_err(|e| e.message)?;
        println!("Removed {n} archived worker sessions.");
        return Ok(0);
    }

    let valid_action = matches!(action, "login" | "logout" | "list" | "status" | "key");
    let needs_provider = matches!(action, "login" | "logout" | "key");
    let args_ok = extra.is_empty()
        && valid_action
        && if needs_provider {
            provider.is_some_and(valid_provider)
        } else {
            provider.is_none()
        };
    if !args_ok {
        return Err(
            "Usage: workers-bridge auth list | login PROVIDER | logout PROVIDER | prune DAYS"
                .into(),
        );
    }

    let cwd = profile
        .opencode_db
        .parent()
        .unwrap_or(&profile.root)
        .to_path_buf();
    let lease = profile
        .acquire(AcquireOptions::default())
        .await
        .map_err(|e| e.message)?;

    let res = async {
        let svc = lease.svc.as_ref();
        if action == "status" {
            let rows = profile.integrations(svc, &cwd, Some(&lease)).await?;
            let available = profile
                .available_providers(svc, &cwd, None, Some(&lease))
                .await?;
            let file: Value = fs::read_to_string(&profile.worker_file)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| json!({}));
            let default_agent = env::var("WORKERS_OPENCODE_AGENT")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "deepseek-flash".into());
            let workers = file
                .get("workers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = serde_json::Map::new();
                    m.insert(
                        "default".into(),
                        json!({ "runs": "opencode", "agent": default_agent }),
                    );
                    m
                });

            let agents = match svc {
                Some(ep) => service_api(
                    ep,
                    &format!(
                        "/api/agent?directory={}",
                        percent_encode(&cwd.to_string_lossy())
                    ),
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await?
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
                None => Vec::new(),
            };
            let fallback = match svc {
                Some(ep) => service_api(
                    ep,
                    &format!(
                        "/api/model/default?directory={}",
                        percent_encode(&cwd.to_string_lossy())
                    ),
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .ok()
                .and_then(|v| v.get("data").cloned()),
                None => None,
            };

            let mut names = BTreeSet::new();
            let env_model = env::var("WORKERS_OPENCODE_MODEL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "deepseek/deepseek-flash".into());
            let fb_ref = fallback.as_ref().and_then(|f| {
                let p = f.get("providerID").and_then(Value::as_str)?;
                let id = f.get("id").and_then(Value::as_str)?;
                (!p.is_empty() && !id.is_empty()).then(|| format!("{p}/{id}"))
            });

            for w in workers.values() {
                if w.get("disabled").and_then(Value::as_bool) == Some(true)
                    || w.get("runs").and_then(Value::as_str) != Some("opencode")
                {
                    continue;
                }
                let agent_name = w.get("agent").and_then(Value::as_str).unwrap_or("");
                let live = agents
                    .iter()
                    .find(|a| a.get("id").and_then(Value::as_str) == Some(agent_name))
                    .and_then(|a| a.get("model"))
                    .and_then(|m| {
                        let p = m.get("providerID").and_then(Value::as_str)?;
                        let id = m.get("id").and_then(Value::as_str)?;
                        (!p.is_empty() && !id.is_empty()).then(|| format!("{p}/{id}"))
                    });
                let w_model = w
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let cm = profile.config_model(agent_name);
                let ref_str = w_model
                    .or(live)
                    .or_else(|| (!cm.is_empty()).then_some(cm))
                    .or_else(|| fb_ref.clone())
                    .unwrap_or_else(|| env_model.clone());
                if let Some(prov) = ref_str.split('/').next() {
                    if valid_provider(prov) {
                        names.insert(prov.to_string());
                    }
                }
            }

            let providers: Vec<Value> = names
                .into_iter()
                .map(|id| {
                    let row = rows
                        .iter()
                        .find(|r| r.get("id").and_then(Value::as_str) == Some(id.as_str()));
                    let key = svc.is_some()
                        && row
                            .and_then(|r| r.get("methods"))
                            .and_then(Value::as_array)
                            .is_some_and(|m| {
                                m.iter()
                                    .any(|x| x.get("type").and_then(Value::as_str) == Some("key"))
                            });
                    let stored = row
                        .and_then(|r| r.get("connections"))
                        .and_then(Value::as_array)
                        .is_some_and(|c| {
                            c.iter().any(|x| {
                                x.get("type").and_then(Value::as_str) == Some("credential")
                            })
                        });
                    json!({
                        "id": id,
                        "status": sign_in_status(&rows, &id, Some(&available)),
                        "key": key,
                        "stored": stored,
                    })
                })
                .collect();
            let out = json!({
                "personal": file.get("magicContextInJobs") == Some(&Value::Bool(true)),
                "providers": providers,
            });
            println!("{out}");
            return Ok(0);
        }

        if action == "key" {
            let Some(ep) = svc else {
                return Err("Use login for interactive key entry.".into());
            };
            if io::stdin().is_terminal() {
                return Err("Use login for interactive key entry.".into());
            }
            let mut buf = Vec::new();
            let mut limited = io::stdin().take(65537);
            limited
                .read_to_end(&mut buf)
                .map_err(|_| "Could not read key.")?;
            let res = if buf.len() > 65536 {
                Err("Key is too long.".into())
            } else if buf.is_empty() {
                Err("Empty key.".into())
            } else {
                let key_str = String::from_utf8(buf.clone()).map_err(|_| "Invalid UTF-8 key.")?;
                let prov = provider.unwrap_or("");
                let r = service_api(
                    ep,
                    &format!(
                        "/api/integration/{}/connect/key?directory={}",
                        percent_encode(prov),
                        percent_encode(&cwd.to_string_lossy())
                    ),
                    "POST",
                    Some(&json!({ "key": key_str })),
                    Duration::from_secs(8),
                )
                .await
                .map(|_| 0);
                drop(key_str);
                r
            };
            buf.fill(0);
            return res;
        }

        let mut cmd_args = vec!["auth".to_string(), action.to_string()];
        if let Some(p) = provider {
            cmd_args.push(p.to_string());
        }
        cmd_args.extend(Profile::target_args(svc));

        let mut cmd = Command::new(&profile.exe);
        cmd.args(&cmd_args)
            .current_dir(&cwd)
            .env_clear()
            .envs(profile.environment(svc, &cwd, svc.is_none()))
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn opencode auth: {e}"))?;
        let child_pid = child.id().unwrap_or(0);
        let child_birth = (child_pid > 0)
            .then(|| {
                workers_core::identity::process_birth(child_pid)
                    .ok()
                    .flatten()
            })
            .flatten();
        if svc.is_none() && child_pid > 0 {
            if let Err(e) = lease.bind_client(child_pid) {
                if let Some(ref b) = child_birth {
                    workers_core::identity::kill_verified_tree(child_pid, b);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                if child.try_wait().ok().flatten().is_none() {
                    lease.abandon();
                }
                return Err(format!(
                    "Failed to bind auth client to lease: {}",
                    e.message
                ));
            }
        }
        match tokio::time::timeout(Duration::from_secs(600), child.wait()).await {
            Ok(Ok(status)) => Ok(status.code().unwrap_or(1)),
            Ok(Err(e)) => {
                if child.try_wait().ok().flatten().is_none() {
                    if let Some(ref b) = child_birth {
                        workers_core::identity::kill_verified_tree(child_pid, b);
                    }
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                    if svc.is_none() && child.try_wait().ok().flatten().is_none() {
                        lease.abandon();
                    }
                }
                Err(format!("Auth command failed: {e}"))
            }
            Err(_) => {
                if let Some(ref b) = child_birth {
                    workers_core::identity::kill_verified_tree(child_pid, b);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                if svc.is_none() && child.try_wait().ok().flatten().is_none() {
                    lease.abandon();
                }
                Err("Auth command timed out.".to_string())
            }
        }
    }
    .await;

    lease.release();
    res
}

pub async fn run_auth_cli(args: &[String]) -> i32 {
    match run_inner(args).await {
        Ok(code) => code,
        Err(_) => {
            let unmig = Profile::from_env().unmigrated();
            if !unmig.is_empty() {
                eprintln!("{unmig}");
            } else {
                eprintln!(
                    "Worker sign-in command failed. Check the worker configuration and service. Usage: node bridge-auth.mjs list | login PROVIDER | logout PROVIDER | prune DAYS"
                );
            }
            1
        }
    }
}
